//! Keyboard input encoding: winit `KeyEvent` -> PTY byte sequences.
//!
//! We rely on `KeyEvent.text` for locale-correct printable input and only
//! hand-roll escape sequences for named keys (arrows, function keys, etc.) and
//! modifier combinations (Ctrl-letter control bytes, Alt = ESC prefix).

use std::borrow::Cow;
use std::fmt::Write as _;

use winit::keyboard::{Key, ModifiersState, NamedKey};

/// How macOS Option keys are interpreted for printable key input
/// (config key `macos_option_as_alt`).
///
/// Mirrors `winit::platform::macos::OptionAsAlt` so composed macOS input
/// (dead keys like `Option+e` -> `é`, and symbols like `Option+3` -> `£` or
/// German `Option+8` -> `{`) is preserved unless the user explicitly opts an
/// Option key into sending ESC/Meta sequences.
///
/// Named editing/cursor keys (`Option+ArrowLeft/Right`, `Option+Backspace`)
/// always keep their word-motion / backward-kill-word behaviour regardless of
/// this setting.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum MacosOptionAsAlt {
    /// Both Option keys compose characters natively (default).
    #[default]
    None,
    /// Left Option acts as Alt/Meta; Right Option composes characters.
    OnlyLeft,
    /// Right Option acts as Alt/Meta; Left Option composes characters.
    OnlyRight,
    /// Both Option keys act as Alt/Meta.
    Both,
}

impl MacosOptionAsAlt {
    /// Parse a config value (`none`/`false`/`off`, `left`/`only_left`,
    /// `right`/`only_right`, `both`/`true`/`on`). Case-insensitive.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" | "false" | "off" | "0" => Some(Self::None),
            "left" | "only_left" | "only-left" => Some(Self::OnlyLeft),
            "right" | "only_right" | "only-right" => Some(Self::OnlyRight),
            "both" | "true" | "on" | "1" => Some(Self::Both),
            _ => None,
        }
    }

    /// Canonical config token for this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::OnlyLeft => "left",
            Self::OnlyRight => "right",
            Self::Both => "both",
        }
    }

    /// Convert to winit's macOS window attribute / runtime option enum.
    #[cfg(target_os = "macos")]
    pub fn to_winit(self) -> winit::platform::macos::OptionAsAlt {
        use winit::platform::macos::OptionAsAlt;
        match self {
            Self::None => OptionAsAlt::None,
            Self::OnlyLeft => OptionAsAlt::OnlyLeft,
            Self::OnlyRight => OptionAsAlt::OnlyRight,
            Self::Both => OptionAsAlt::Both,
        }
    }
}

/// Platform and left/right Option state used to decide whether a held
/// `ModifiersState::ALT` should be encoded as terminal Meta/Alt for printable
/// keys or preserved as macOS composed text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct OptionKeyContext {
    pub is_macos: bool,
    pub mode: MacosOptionAsAlt,
    pub lalt_pressed: bool,
    pub ralt_pressed: bool,
}

impl OptionKeyContext {
    /// Build context for the current compilation target.
    pub const fn for_host(mode: MacosOptionAsAlt, lalt_pressed: bool, ralt_pressed: bool) -> Self {
        Self {
            is_macos: cfg!(target_os = "macos"),
            mode,
            lalt_pressed,
            ralt_pressed,
        }
    }

    /// Build an explicit macOS context (useful for cross-platform unit tests).
    pub const fn macos(mode: MacosOptionAsAlt, lalt_pressed: bool, ralt_pressed: bool) -> Self {
        Self {
            is_macos: true,
            mode,
            lalt_pressed,
            ralt_pressed,
        }
    }

    /// Non-macOS context where `ModifiersState::ALT` always acts as Alt.
    pub const fn non_macos() -> Self {
        Self {
            is_macos: false,
            mode: MacosOptionAsAlt::Both,
            lalt_pressed: false,
            ralt_pressed: false,
        }
    }

    /// Whether a held `ModifiersState::ALT` should act as terminal Alt/Meta for
    /// a printable key (as opposed to macOS character composition).
    pub const fn printable_alt_active(self, alt_mod: bool) -> bool {
        if !alt_mod {
            return false;
        }
        if !self.is_macos {
            return true;
        }
        match self.mode {
            MacosOptionAsAlt::None => false,
            MacosOptionAsAlt::Both => true,
            MacosOptionAsAlt::OnlyLeft => self.lalt_pressed,
            MacosOptionAsAlt::OnlyRight => self.ralt_pressed,
        }
    }
}

/// Active kitty keyboard protocol flags (bitfield of TermMode bits 18-22).
///
/// Level 1 = DISAMBIGUATE_ESC_CODES only: modified named keys go as CSI-u.
/// Level 2 adds REPORT_EVENT_TYPES: release + repeat events are forwarded.
/// Level 3 adds REPORT_ALTERNATE_KEYS: base/shifted codepoints appended.
/// Level 4 adds REPORT_ALL_KEYS_AS_ESC: every key (even unmodified) as CSI-u.
/// Level 5 adds REPORT_ASSOCIATED_TEXT: associated text appended as last param.
///
/// We do not import TermMode here to keep input.rs free of alacritty deps;
/// the caller converts TermMode → KittyFlags.
#[derive(Clone, Copy, Default)]
pub struct KittyFlags {
    pub disambiguate: bool,
    pub report_event_types: bool,
    pub report_alternate_keys: bool,
    pub report_all_keys_as_esc: bool,
    pub report_associated_text: bool,
}

impl KittyFlags {
    /// Any kitty protocol bit is active (level >= 1).
    pub fn active(self) -> bool {
        self.disambiguate
    }
}

/// The xterm modifyOtherKeys level (XTMODKEYS, set via `CSI > 4 ; N m`).
///
/// Level 0 (Reset): no special encoding.
/// Level 1 (EnableExceptWellDefined): modified printable keys that are not
///   already covered by traditional Ctrl/Alt encodings get `CSI 27 ; mods ; code ~`.
/// Level 2 (EnableAll): all modified printable keys (and some named keys) use
///   that form.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum ModifyOtherKeys {
    #[default]
    Reset = 0,
    EnableExceptWellDefined = 1,
    EnableAll = 2,
}

/// Encode a key press (or release / repeat when `report_event_types` is set)
/// into the bytes a terminal application expects.
///
/// `app_cursor` reflects DECCKM (terminal application cursor-key mode): when set
/// — and the kitty protocol is not active — arrows/Home/End go out in SS3 form
/// (`ESC O X`) instead of CSI (`ESC [ X`), which is what full-screen apps (vim,
/// less, readline vi-mode, ncurses) expect.
///
/// `kitty` carries all five kitty keyboard protocol flags. When `.active()` is
/// true (DISAMBIGUATE_ESC_CODES set), we encode in kitty CSI-u form as needed.
///
/// `modify_other_keys` is the xterm modifyOtherKeys level. When != Reset,
/// modified printable keys (Ctrl/Alt + letter etc.) that kitty does NOT handle
/// are emitted as `CSI 27 ; mods ; code ~` instead of the traditional encoding.
///
/// Returns `None` for keys that produce no input (pure modifiers, unhandled
/// named keys, key releases when report_event_types is off).
/// Encode a key event into the PTY byte sequence, taking the individual fields
/// it reads from a winit `KeyEvent` (`logical_key`, `text`, press/repeat state)
/// rather than the event itself. This decomposition lets the scripted-input test
/// harness (`app/script.rs`) drive the exact same encoding path even though it
/// cannot construct a winit `KeyEvent` (whose `platform_specific` field is
/// crate-private), guaranteeing synthetic keys encode byte-for-byte like real
/// ones.
#[allow(clippy::too_many_arguments)]
pub fn encode_key_parts(
    logical_key: &Key,
    text: Option<&str>,
    pressed: bool,
    repeat: bool,
    mods: ModifiersState,
    kitty: KittyFlags,
    app_cursor: bool,
    modify_other_keys: ModifyOtherKeys,
) -> Option<Vec<u8>> {
    encode_key_parts_with_option(
        logical_key,
        None,
        text,
        None,
        pressed,
        repeat,
        mods,
        OptionKeyContext::non_macos(),
        kitty,
        app_cursor,
        modify_other_keys,
    )
}

/// Full keyboard encoder supporting macOS `Option`-as-`Alt` policy,
/// `key_without_modifiers` fallback, and `text_with_all_modifiers` (required
/// for macOS `Option+Space` -> U+00A0 NBSP because winit puts ASCII `" "` in
/// `KeyEvent::text` for `NamedKey::Space` and only puts `"\u{00a0}"` in
/// `text_with_all_modifiers()`).
///
/// When `option_ctx.printable_alt_active(mods.alt_key())` is `false` on macOS
/// (and `Ctrl` is not held), printable characters produced while holding Option
/// (such as `Option+b` -> `∫`, German `Option+8` -> `{`, `Option+3` -> `£`, or
/// `Option+Space` -> NBSP) are emitted verbatim without an `ESC` prefix or
/// Kitty Alt modifier bit, and dead keys (`Key::Dead(_)`) return `None` so
/// macOS IME composition completes cleanly. Named editing/navigation keys
/// (`Option+ArrowLeft/Right`, `Option+Backspace`) still honour
/// `ModifiersState::ALT` in every mode, and `Ctrl+Option+<letter>` keeps its
/// Alt modifier consistently with `Ctrl+Option+Space`.
#[allow(clippy::too_many_arguments)]
pub fn encode_key_parts_with_option(
    logical_key: &Key,
    key_without_modifiers: Option<&Key>,
    text: Option<&str>,
    text_with_all_modifiers: Option<&str>,
    pressed: bool,
    repeat: bool,
    mods: ModifiersState,
    option_ctx: OptionKeyContext,
    kitty: KittyFlags,
    app_cursor: bool,
    modify_other_keys: ModifyOtherKeys,
) -> Option<Vec<u8>> {
    // Without REPORT_EVENT_TYPES, only forward key-press (including OS repeat).
    if !pressed && !kitty.report_event_types {
        return None;
    }

    let ctrl = mods.control_key();
    let alt = mods.alt_key();
    let shift = mods.shift_key();
    let super_ = mods.super_key();
    let printable_alt = option_ctx.printable_alt_active(alt);
    // On macOS, holding Ctrl disables Option character composition, so
    // Ctrl+Option+<letter> always preserves the Alt modifier (matching
    // Ctrl+Option+Space). Pure Option+<letter> uses `printable_alt`.
    let effective_printable_alt = printable_alt || (ctrl && alt);

    // Kitty modifier encoding: 1 + shift + alt*2 + ctrl*4 + super*8.
    // 1 is the base (unmodified = 1, shifted = 2, alt = 3, etc.).
    let kitty_mods = 1u8 + (shift as u8) + (alt as u8) * 2 + (ctrl as u8) * 4 + (super_ as u8) * 8;
    let printable_kitty_mods = 1u8
        + (shift as u8)
        + (effective_printable_alt as u8) * 2
        + (ctrl as u8) * 4
        + (super_ as u8) * 8;

    // Kitty event type parameter: 1=press, 2=repeat, 3=release.
    let event_type: u8 = if !pressed {
        3
    } else if repeat {
        2
    } else {
        1
    };

    // Build the kitty CSI-u sequence, optionally with event-type, alternate-keys,
    // and associated-text sub-parameters.
    //
    // Full kitty form: CSI <code> ; <mods> : <event_type> ; <shifted> : <base> ; <text> u
    // (sub-params after ';' are optional trailing params; absent trailing params
    //  with ':' are included only when a higher sub-param is present.)
    let kitty_csi_u = |mods_param: u8, code: u32, text: Option<&str>| -> Vec<u8> {
        // Mods sub-param (always present when any kitty bit is set)
        let mut s = format!("\x1b[{code}");

        // Second parameter group: mods[:event_type]
        if kitty.report_event_types && event_type != 1 {
            // Include event_type only when it carries information (not plain press=1)
            let _ = write!(s, ";{}:{}", mods_param, event_type);
        } else if mods_param != 1 || kitty.report_all_keys_as_esc {
            let _ = write!(s, ";{}", mods_param);
        }
        // else: unmodified and not forcing all-keys form — emit no second param
        // group at all. A bare ";u" (empty second param before the final byte) is
        // NOT valid kitty protocol; the correct unmodified form is "CSI <code> u".

        // Third parameter group: shifted_key[:base_key] (REPORT_ALTERNATE_KEYS).
        // We don't have alternate key codepoints from winit, so the values are
        // empty; but the positional slot must still be emitted whenever
        // REPORT_ALTERNATE_KEYS is active OR the (fourth) text group follows, so the
        // text codepoints land in the correct position rather than the third slot.
        let need_text = kitty.report_associated_text && text.is_some();
        if kitty.report_alternate_keys || need_text {
            s.push(';');
        }

        // Fourth parameter group: associated text Unicode codepoints (REPORT_ASSOCIATED_TEXT)
        if need_text {
            let codepoints: Vec<u32> = text.unwrap().chars().map(|c| c as u32).collect();
            let cp_str: Vec<String> = codepoints.iter().map(|c| c.to_string()).collect();
            let _ = write!(s, ";{}", cp_str.join(":"));
        }

        s.push('u');
        s.into_bytes()
    };

    // macOS Option+Space composes a non-breaking space (U+00A0) when Option is
    // NOT acting as Alt. winit 0.30 puts `" "` in `event.text` for
    // `NamedKey::Space` and places `"\u{00a0}"` in `text_with_all_modifiers()`,
    // so prefer `text_with_all_modifiers` here and let it flow through the
    // printable path instead of being turned into `\x1b `.
    let composed_option_space_text = if option_ctx.is_macos
        && matches!(logical_key, Key::Named(NamedKey::Space))
        && alt
        && !printable_alt
        && !ctrl
        && !super_
    {
        text_with_all_modifiers
            .filter(|s| !s.is_empty())
            .or_else(|| text.filter(|s| !s.is_empty()))
    } else {
        None
    };

    // a) Named keys -> fixed control / CSI sequences.
    if composed_option_space_text.is_none()
        && let Key::Named(named) = logical_key
    {
        let named = *named;

        // Under REPORT_ALL_KEYS_AS_ESC every named key (including unmodified Enter,
        // Backspace etc.) goes as CSI-u so the application can distinguish them
        // from their text output. We also force kitty form for any event_type != 1
        // (repeat/release) when REPORT_EVENT_TYPES is set.
        let force_kitty = kitty.report_all_keys_as_esc || (kitty.report_event_types && !pressed);

        if kitty.active() {
            // Try the named-key kitty form first (modified OR forced).
            let has_mods = kitty_mods != 1;
            if (has_mods || force_kitty)
                && let Some(seq) = kitty_named(
                    named,
                    kitty_mods,
                    event_type,
                    kitty.report_event_types,
                    kitty.report_all_keys_as_esc,
                )
            {
                return Some(seq);
            }
        }

        // For release events under REPORT_EVENT_TYPES (but no kitty form matched),
        // still need to send something for named keys that have a kitty code.
        if kitty.report_event_types && !pressed {
            if let Some(seq) = kitty_named(
                named,
                kitty_mods,
                event_type,
                kitty.report_event_types,
                kitty.report_all_keys_as_esc,
            ) {
                return Some(seq);
            }
            return None; // no kitty form → nothing on release
        }

        // Natural text-editing sequences for modified editing keys, in the
        // non-kitty path only. Under any kitty bit a modified key is emitted as
        // CSI-u by the block above and returns before here, so full-screen apps
        // (vim/helix) still receive the raw modified-key event; these prompt-
        // oriented bytes only apply when no app has negotiated kitty.
        //
        // These match ghostty's shipped default keybinds (verified via
        // `ghostty +list-keybinds --default`) so word/line motion + deletion work
        // at a bare shell prompt with no shell config — readline/zle bind these
        // bytes by default:
        //   Opt/Alt  + ←/→ → word back/forward    (ghostty `esc:b` / `esc:f`)
        //   Cmd/Super+ ←/→ → line start/end        (ghostty `text:\x01` / `\x05`)
        //   Cmd/Super+ ⌫   → delete to line start  (ghostty `text:\x15`, ^U)
        //   Opt/Alt  + ⌫   → backward-kill-word    (readline meta-DEL, `\x1b\x7f`)
        //   Ctrl     + ←/→ → word back/forward     (xterm modified-cursor form)
        //
        // Shift+Enter → `\x1b[27;2;13~` — the xterm modifyOtherKeys encoding for
        // Enter (keycode 13) with Shift. This matches ghostty exactly: ghostty has
        // no `shift+enter` keybind; its key ENCODER emits this unconditionally,
        // even in a plain shell with nothing negotiated, so Shift+Enter is always
        // distinct from Enter (Enter submits; Shift+Enter does not). Prompts that
        // understand this form (e.g. Claude Code) treat it as a newline.
        if !kitty.active() {
            match named {
                NamedKey::ArrowLeft | NamedKey::ArrowRight => {
                    let left = named == NamedKey::ArrowLeft;
                    if super_ && !ctrl && !alt && !shift {
                        return Some(vec![if left { 0x01 } else { 0x05 }]);
                    }
                    if alt && !ctrl && !super_ && !shift {
                        return Some((if left { b"\x1bb" } else { b"\x1bf" }).to_vec());
                    }
                }
                NamedKey::Backspace => {
                    if super_ && !ctrl && !alt {
                        return Some(vec![0x15]);
                    }
                    if alt && !ctrl && !super_ {
                        return Some(b"\x1b\x7f".to_vec());
                    }
                }
                NamedKey::Enter if shift && !ctrl && !alt && !super_ => {
                    return Some(b"\x1b[27;2;13~".to_vec());
                }
                NamedKey::Space if ctrl && !super_ => {
                    // Ctrl+Space → NUL (0x00), or ESC NUL when Alt is also held.
                    let mut out = Vec::with_capacity(2);
                    if alt {
                        out.push(0x1b);
                    }
                    out.push(0x00);
                    return Some(out);
                }
                _ => {}
            }

            // Unbound Cmd/Super shortcuts have no legacy terminal encoding:
            // never leak raw `\r`, `\t`, `\x7f`, `\x1b`, or ` ` into the shell.
            // (Intentional Cmd+Left/Right/Backspace prompt edits returned above;
            // Kitty-protocol apps still receive Super via CSI-u above.)
            if super_ {
                return None;
            }

            // Standard xterm modified cursor, editing, and function keys
            // (matches `terminfo/glassy.terminfo` kLFT/kRIT/kri/kind/kHOM/kEND/kDC/…).
            if (shift || alt || ctrl) && !super_ {
                let xm = xterm_mod_param(shift, alt, ctrl, false);
                let modified_seq = match named {
                    NamedKey::ArrowUp => Some(format!("\x1b[1;{xm}A")),
                    NamedKey::ArrowDown => Some(format!("\x1b[1;{xm}B")),
                    NamedKey::ArrowRight => Some(format!("\x1b[1;{xm}C")),
                    NamedKey::ArrowLeft => Some(format!("\x1b[1;{xm}D")),
                    NamedKey::Home => Some(format!("\x1b[1;{xm}H")),
                    NamedKey::End => Some(format!("\x1b[1;{xm}F")),
                    NamedKey::F1 => Some(format!("\x1b[1;{xm}P")),
                    NamedKey::F2 => Some(format!("\x1b[1;{xm}Q")),
                    NamedKey::F3 => Some(format!("\x1b[1;{xm}R")),
                    NamedKey::F4 => Some(format!("\x1b[1;{xm}S")),
                    NamedKey::Insert => Some(format!("\x1b[2;{xm}~")),
                    NamedKey::Delete => Some(format!("\x1b[3;{xm}~")),
                    NamedKey::PageUp => Some(format!("\x1b[5;{xm}~")),
                    NamedKey::PageDown => Some(format!("\x1b[6;{xm}~")),
                    NamedKey::F5 => Some(format!("\x1b[15;{xm}~")),
                    NamedKey::F6 => Some(format!("\x1b[17;{xm}~")),
                    NamedKey::F7 => Some(format!("\x1b[18;{xm}~")),
                    NamedKey::F8 => Some(format!("\x1b[19;{xm}~")),
                    NamedKey::F9 => Some(format!("\x1b[20;{xm}~")),
                    NamedKey::F10 => Some(format!("\x1b[21;{xm}~")),
                    NamedKey::F11 => Some(format!("\x1b[23;{xm}~")),
                    NamedKey::F12 => Some(format!("\x1b[24;{xm}~")),
                    NamedKey::F13 => Some(format!("\x1b[25;{xm}~")),
                    NamedKey::F14 => Some(format!("\x1b[26;{xm}~")),
                    NamedKey::F15 => Some(format!("\x1b[28;{xm}~")),
                    NamedKey::F16 => Some(format!("\x1b[29;{xm}~")),
                    NamedKey::F17 => Some(format!("\x1b[31;{xm}~")),
                    NamedKey::F18 => Some(format!("\x1b[32;{xm}~")),
                    NamedKey::F19 => Some(format!("\x1b[33;{xm}~")),
                    NamedKey::F20 => Some(format!("\x1b[34;{xm}~")),
                    _ => None,
                };
                if let Some(seq) = modified_seq {
                    return Some(seq.into_bytes());
                }
            }
        }

        let seq: &[u8] = match named {
            NamedKey::Enter => b"\r",
            NamedKey::Backspace => b"\x7f",
            NamedKey::Tab => {
                if shift {
                    b"\x1b[Z".as_slice()
                } else {
                    b"\t".as_slice()
                }
            }
            NamedKey::Escape => b"\x1b",
            NamedKey::ArrowUp => ss3_or_csi(app_cursor, b"\x1bOA", b"\x1b[A"),
            NamedKey::ArrowDown => ss3_or_csi(app_cursor, b"\x1bOB", b"\x1b[B"),
            NamedKey::ArrowRight => ss3_or_csi(app_cursor, b"\x1bOC", b"\x1b[C"),
            NamedKey::ArrowLeft => ss3_or_csi(app_cursor, b"\x1bOD", b"\x1b[D"),
            NamedKey::Home => ss3_or_csi(app_cursor, b"\x1bOH", b"\x1b[H"),
            NamedKey::End => ss3_or_csi(app_cursor, b"\x1bOF", b"\x1b[F"),
            NamedKey::PageUp => b"\x1b[5~",
            NamedKey::PageDown => b"\x1b[6~",
            NamedKey::Delete => b"\x1b[3~",
            NamedKey::Insert => b"\x1b[2~",
            NamedKey::F1 => b"\x1bOP",
            NamedKey::F2 => b"\x1bOQ",
            NamedKey::F3 => b"\x1bOR",
            NamedKey::F4 => b"\x1bOS",
            NamedKey::F5 => b"\x1b[15~",
            NamedKey::F6 => b"\x1b[17~",
            NamedKey::F7 => b"\x1b[18~",
            NamedKey::F8 => b"\x1b[19~",
            NamedKey::F9 => b"\x1b[20~",
            NamedKey::F10 => b"\x1b[21~",
            NamedKey::F11 => b"\x1b[23~",
            NamedKey::F12 => b"\x1b[24~",
            // F13-F20 (backlog item — added here as legacy tilde sequences)
            NamedKey::F13 => b"\x1b[25~",
            NamedKey::F14 => b"\x1b[26~",
            NamedKey::F15 => b"\x1b[28~",
            NamedKey::F16 => b"\x1b[29~",
            NamedKey::F17 => b"\x1b[31~",
            NamedKey::F18 => b"\x1b[32~",
            NamedKey::F19 => b"\x1b[33~",
            NamedKey::F20 => b"\x1b[34~",
            NamedKey::Space => b" ",
            _ => b"",
        };
        if seq.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(seq.len() + 1);
        // Never double-prefix ESC onto CSI sequences like Shift+Tab (`\x1b[Z`).
        if alt && !kitty.active() && !seq.starts_with(b"\x1b[") {
            out.push(0x1b);
        }
        out.extend_from_slice(seq);
        return Some(out);
    }

    // b) Printable input. winit gives locale-correct text on Press, and sets
    // `text = None` on Release while still providing `Key::Character(s)` in
    // `logical_key` — fall back to `logical_key` so Kitty REPORT_EVENT_TYPES
    // release events (and modifier chords where platform text is absent) work.
    let unmod_text = match key_without_modifiers {
        Some(Key::Character(s)) if !s.is_empty() => Some(s.as_str()),
        _ => None,
    };
    let raw_text = composed_option_space_text
        .or_else(|| text.filter(|s| !s.is_empty()))
        .or_else(|| match logical_key {
            Key::Character(s) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        });
    let resolved_text: Option<Cow<'_, str>> = if option_ctx.is_macos
        && (effective_printable_alt || ctrl)
        && let Some(unmod) = unmod_text
    {
        // When macOS Option is acting as Alt (or Ctrl is combined with Option)
        // and the event carried a Dead key or non-ASCII Option-composed glyph
        // (e.g. `∫` for Option+b) while the unmodified key is ASCII, recover
        // the underlying ASCII key so Meta / Ctrl / Kitty CSI-u encode cleanly.
        let use_unmod = match (logical_key, raw_text) {
            (Key::Dead(_), _) => true,
            (_, None) => true,
            (_, Some(t)) => !t.is_ascii() && unmod.is_ascii(),
        };
        if use_unmod {
            if shift && unmod.len() == 1 && unmod.as_bytes()[0].is_ascii_lowercase() {
                Some(Cow::Owned(unmod.to_ascii_uppercase()))
            } else {
                Some(Cow::Borrowed(unmod))
            }
        } else {
            raw_text.map(Cow::Borrowed)
        }
    } else {
        raw_text.map(Cow::Borrowed)
    };
    if let Some(text) = resolved_text.as_deref() {
        // Release events with REPORT_EVENT_TYPES: emit kitty CSI-u for the key's
        // base Unicode codepoint so the application sees the release.
        if !pressed && kitty.report_event_types {
            let c = text.chars().next()?;
            let base = if shift && c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c
            };
            return Some(kitty_csi_u(printable_kitty_mods, base as u32, None));
        }

        // Under kitty DISAMBIGUATE_ESC_CODES (or higher), Ctrl/Alt/Super +
        // printable key goes as CSI-u so applications can distinguish every
        // modified shortcut (Ctrl+I vs Tab, Alt+a, Super+k, etc.).
        if kitty.active()
            && (ctrl || effective_printable_alt || super_)
            && let Some(c) = text.chars().next()
        {
            let base = if shift && c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c
            };
            let assoc = if kitty.report_associated_text {
                Some(text)
            } else {
                None
            };
            return Some(kitty_csi_u(printable_kitty_mods, base as u32, assoc));
        }

        // REPORT_ALL_KEYS_AS_ESC: unmodified / Shift-only printable keys also
        // go as CSI-u.
        if kitty.active() && kitty.report_all_keys_as_esc {
            let c = text.chars().next()?;
            let base = if shift && c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c
            };
            let assoc = if kitty.report_associated_text {
                Some(text)
            } else {
                None
            };
            return Some(kitty_csi_u(printable_kitty_mods, base as u32, assoc));
        }

        // Unbound Cmd/Super printable shortcuts (Cmd+K, Cmd+X, Cmd+Z,
        // Cmd+Option+b, etc.) must never leak literal characters or ESC-Meta
        // bytes into a legacy shell.
        if !kitty.active() && super_ {
            return None;
        }

        // Ctrl-<key> -> control byte (non-kitty path).
        if ctrl && let Some(c) = text.chars().next() {
            if let Some(byte) = control_byte(c) {
                // modifyOtherKeys level 2: ALL modified printable keys get CSI 27.
                // level 1: only those not covered by traditional encoding.
                let mok_emit = match modify_other_keys {
                    ModifyOtherKeys::Reset => false,
                    ModifyOtherKeys::EnableAll => true,
                    // Level 1 only encodes Ctrl combos that lack a traditional C0
                    // mapping; a `control_byte` here IS the well-defined encoding,
                    // so level 1 keeps the C0 byte.
                    ModifyOtherKeys::EnableExceptWellDefined => false,
                };
                if mok_emit {
                    let mok_mods = xterm_mod_param(shift, effective_printable_alt, ctrl, super_);
                    return Some(format!("\x1b[27;{};{}~", mok_mods, byte as u32).into_bytes());
                }
                let mut out = Vec::with_capacity(2);
                if effective_printable_alt {
                    out.push(0x1b);
                }
                out.push(byte);
                return Some(out);
            } else {
                // Ctrl+<key> with NO traditional C0 mapping (e.g. Ctrl+digit,
                // Ctrl+punctuation). Both level 1 (not-well-defined) and level 2
                // encode these as CSI 27 ; mods ; codepoint ~. Level 0 falls through
                // to the raw text below.
                if modify_other_keys != ModifyOtherKeys::Reset {
                    let mok_mods = xterm_mod_param(shift, effective_printable_alt, ctrl, super_);
                    return Some(format!("\x1b[27;{};{}~", mok_mods, c as u32).into_bytes());
                }
            }
        }

        // modifyOtherKeys level 2 for Alt+printable combos not handled by kitty:
        // emit CSI 27 ; mods ; codepoint ~.
        if !kitty.active()
            && (effective_printable_alt || (ctrl && shift))
            && modify_other_keys == ModifyOtherKeys::EnableAll
            && let Some(c) = text.chars().next()
        {
            let mok_mods = xterm_mod_param(shift, effective_printable_alt, ctrl, super_);
            return Some(format!("\x1b[27;{};{}~", mok_mods, c as u32).into_bytes());
        }

        let mut out = Vec::with_capacity(text.len() + 1);
        if effective_printable_alt && !kitty.active() {
            out.push(0x1b);
        }
        out.extend_from_slice(text.as_bytes());
        return Some(out);
    }

    None
}

/// A mouse event to report to the terminal application.
pub struct MouseReport {
    /// Base button id: 0=left, 1=middle, 2=right, 64=wheel-up, 65=wheel-down.
    pub button: u8,
    /// 0-based grid column and row.
    pub col: usize,
    pub row: usize,
    /// True for press / wheel; false for release.
    pub pressed: bool,
    /// True when this is a motion (drag) event.
    pub motion: bool,
    /// Pixel coordinates for SGR-Pixel mode 1016, relative to the terminal content
    /// origin (0-based). `Some` only when the application has enabled DECSET 1016
    /// AND SGR mouse mode; reported (1-based) in place of the cell col/row. `None`
    /// for the ordinary cell-based report.
    pub pixel: Option<(u32, u32)>,
}

/// Encode a mouse event as a terminal report. Uses SGR (1006) form when `sgr`
/// is set (no coordinate limit), otherwise the legacy X10 (1000) form. When
/// `report.pixel` is set (SGR-Pixel mode 1016), the SGR form reports 1-based pixel
/// coordinates instead of cell col/row; the legacy form always uses cells.
pub fn encode_mouse(report: MouseReport, mods: ModifiersState, sgr: bool) -> Vec<u8> {
    let mut cb = report.button as u32;
    if report.motion {
        cb += 32;
    }
    if mods.shift_key() {
        cb += 4;
    }
    if mods.alt_key() {
        cb += 8;
    }
    if mods.control_key() {
        cb += 16;
    }

    if sgr {
        let kind = if report.pressed { 'M' } else { 'm' };
        // SGR-Pixel (1016): report 1-based pixel x/y; otherwise 1-based cell col/row.
        let (cx, cy) = match report.pixel {
            Some((px, py)) => (px as usize + 1, py as usize + 1),
            None => (report.col + 1, report.row + 1),
        };
        return format!("\x1b[<{};{};{}{}", cb, cx, cy, kind).into_bytes();
    }

    // Legacy X10: ESC [ M  Cb  Cx  Cy, each offset by 32.
    let cb_legacy = if report.pressed || report.button >= 64 {
        cb
    } else {
        (cb & !0b11) | 0b11
    };
    let enc = |v: usize| -> u8 { (32 + (v + 1).min(223)) as u8 };
    vec![
        0x1b,
        b'[',
        b'M',
        (32 + cb_legacy).min(255) as u8,
        enc(report.col),
        enc(report.row),
    ]
}

/// Full kitty keyboard protocol encoding for a named key.
///
/// Returns the encoded sequence if `mods != 1` (modified) OR if `force_all` is
/// set (REPORT_ALL_KEYS_AS_ESC). Returns `None` if there is no kitty codepoint
/// for this named key or neither modifier nor force is set.
fn kitty_named(
    named: NamedKey,
    mods: u8,
    event_type: u8,
    report_event_types: bool,
    force_all: bool,
) -> Option<Vec<u8>> {
    // Build the CSI suffix: either `;mods[:event_type]u` or `1;mods[:event_type]<final>`.
    let need_event = report_event_types && event_type != 1;

    // CSI <code> ; <mods>[:event_type] u
    let csi_u = |code: u32| -> Vec<u8> {
        if need_event {
            format!("\x1b[{};{}:{}u", code, mods, event_type).into_bytes()
        } else if mods != 1 || force_all {
            format!("\x1b[{};{}u", code, mods).into_bytes()
        } else {
            format!("\x1b[{};1u", code).into_bytes()
        }
    };

    // CSI 1 ; <mods>[:event_type] <final>
    let csi_final = |tail: char| -> Vec<u8> {
        if need_event {
            format!("\x1b[1;{}:{}{}", mods, event_type, tail).into_bytes()
        } else if mods != 1 || force_all {
            format!("\x1b[1;{}{}", mods, tail).into_bytes()
        } else {
            format!("\x1b[1;1{}", tail).into_bytes()
        }
    };

    // CSI <n> ; <mods>[:event_type] ~
    let csi_tilde = |n: u32| -> Vec<u8> {
        if need_event {
            format!("\x1b[{};{}:{}~", n, mods, event_type).into_bytes()
        } else if mods != 1 || force_all {
            format!("\x1b[{};{}~", n, mods).into_bytes()
        } else {
            format!("\x1b[{};1~", n).into_bytes()
        }
    };

    // Only emit kitty form when there's something to distinguish OR we're forced.
    if mods == 1 && !force_all && !need_event {
        return None;
    }

    match named {
        // CSI-u functional keys
        NamedKey::Enter => Some(csi_u(13)),
        NamedKey::Tab => Some(csi_u(9)),
        NamedKey::Backspace => Some(csi_u(127)),
        NamedKey::Escape => Some(csi_u(27)),
        NamedKey::Space => Some(csi_u(32)),
        // Cursor keys: CSI 1 ; mods [final]
        NamedKey::ArrowUp => Some(csi_final('A')),
        NamedKey::ArrowDown => Some(csi_final('B')),
        NamedKey::ArrowRight => Some(csi_final('C')),
        NamedKey::ArrowLeft => Some(csi_final('D')),
        NamedKey::Home => Some(csi_final('H')),
        NamedKey::End => Some(csi_final('F')),
        // Tilde keys
        NamedKey::PageUp => Some(csi_tilde(5)),
        NamedKey::PageDown => Some(csi_tilde(6)),
        NamedKey::Insert => Some(csi_tilde(2)),
        NamedKey::Delete => Some(csi_tilde(3)),
        // Function keys F1-F4 use SS3 form in normal mode but CSI-final in kitty.
        NamedKey::F1 => Some(csi_final('P')),
        NamedKey::F2 => Some(csi_final('Q')),
        NamedKey::F3 => Some(csi_final('R')),
        NamedKey::F4 => Some(csi_final('S')),
        // F5-F12 tilde
        NamedKey::F5 => Some(csi_tilde(15)),
        NamedKey::F6 => Some(csi_tilde(17)),
        NamedKey::F7 => Some(csi_tilde(18)),
        NamedKey::F8 => Some(csi_tilde(19)),
        NamedKey::F9 => Some(csi_tilde(20)),
        NamedKey::F10 => Some(csi_tilde(21)),
        NamedKey::F11 => Some(csi_tilde(23)),
        NamedKey::F12 => Some(csi_tilde(24)),
        // F13-F20 (kitty uses csi_tilde for these too)
        NamedKey::F13 => Some(csi_tilde(25)),
        NamedKey::F14 => Some(csi_tilde(26)),
        NamedKey::F15 => Some(csi_tilde(28)),
        NamedKey::F16 => Some(csi_tilde(29)),
        NamedKey::F17 => Some(csi_tilde(31)),
        NamedKey::F18 => Some(csi_tilde(32)),
        NamedKey::F19 => Some(csi_tilde(33)),
        NamedKey::F20 => Some(csi_tilde(34)),
        _ => None,
    }
}

/// Pick the SS3 form when DECCKM is active, otherwise the CSI form.
fn ss3_or_csi(app_cursor: bool, ss3: &'static [u8], csi: &'static [u8]) -> &'static [u8] {
    if app_cursor { ss3 } else { csi }
}

/// Map a character to its C0 control byte for Ctrl-<char>, if one exists.
fn control_byte(c: char) -> Option<u8> {
    let upper = c.to_ascii_uppercase();
    match upper {
        '@'..='_' => Some((upper as u8) & 0x1f),
        ' ' | '2' => Some(0x00),
        '6' => Some(0x1e),
        '/' | '-' => Some(0x1f),
        '?' => Some(0x7f),
        _ => None,
    }
}

/// Compute the xterm modifyOtherKeys / CSI-27 modifier parameter.
/// xterm uses: 1 + shift + alt*2 + ctrl*4 + (meta/super*8 omitted here).
fn xterm_mod_param(shift: bool, alt: bool, ctrl: bool, super_: bool) -> u8 {
    1 + (shift as u8) + (alt as u8) * 2 + (ctrl as u8) * 4 + (super_ as u8) * 8
}

#[cfg(test)]
mod tests {
    use super::{KittyFlags, ModifyOtherKeys, MouseReport, encode_mouse};
    use winit::keyboard::ModifiersState;

    fn rep(button: u8, col: usize, row: usize, pressed: bool, motion: bool) -> MouseReport {
        MouseReport {
            button,
            col,
            row,
            pressed,
            motion,
            pixel: None,
        }
    }

    #[test]
    fn sgr_left_press_and_release() {
        let m = ModifiersState::empty();
        assert_eq!(
            encode_mouse(rep(0, 0, 0, true, false), m, true),
            b"\x1b[<0;1;1M"
        );
        assert_eq!(
            encode_mouse(rep(0, 4, 2, false, false), m, true),
            b"\x1b[<0;5;3m"
        );
    }

    #[test]
    fn sgr_wheel_up_down() {
        let m = ModifiersState::empty();
        assert_eq!(
            encode_mouse(rep(64, 0, 0, true, false), m, true),
            b"\x1b[<64;1;1M"
        );
        assert_eq!(
            encode_mouse(rep(65, 9, 9, true, false), m, true),
            b"\x1b[<65;10;10M"
        );
    }

    #[test]
    fn sgr_bare_motion_uses_no_button_code() {
        let m = ModifiersState::empty();
        assert_eq!(
            encode_mouse(rep(3, 0, 0, true, true), m, true),
            b"\x1b[<35;1;1M"
        );
    }

    #[test]
    fn sgr_ctrl_modifier_sets_bit() {
        let m = ModifiersState::CONTROL;
        assert_eq!(
            encode_mouse(rep(0, 0, 0, true, false), m, true),
            b"\x1b[<16;1;1M"
        );
    }

    #[test]
    fn sgr_pixel_mode_reports_pixels_one_based() {
        // SGR-Pixel (1016): the col/row are ignored in favor of the 1-based pixel
        // coords. Cell (4,2) but pixel (37,19) => reports 38;20.
        let m = ModifiersState::empty();
        let mut r = rep(0, 4, 2, true, false);
        r.pixel = Some((37, 19));
        assert_eq!(encode_mouse(r, m, true), b"\x1b[<0;38;20M");
    }

    #[test]
    fn legacy_mode_ignores_pixel_field() {
        // Pixel coordinates only apply to the SGR form; the legacy X10 report stays
        // cell-based even when `pixel` is set.
        let m = ModifiersState::empty();
        let mut r = rep(0, 4, 2, true, false);
        r.pixel = Some((37, 19));
        let enc = encode_mouse(r, m, false);
        // ESC [ M Cb Cx Cy with cells offset by 33 (32 + cell + 1).
        assert_eq!(enc, vec![0x1b, b'[', b'M', 32, 32 + 5, 32 + 3]);
    }

    #[test]
    fn legacy_x10_form() {
        let m = ModifiersState::empty();
        assert_eq!(
            encode_mouse(rep(0, 0, 0, true, false), m, false),
            vec![0x1b, b'[', b'M', 32, 33, 33]
        );
    }

    // ---- KittyFlags / ModifyOtherKeys unit tests ----

    #[test]
    fn kitty_flags_active_only_when_disambiguate_set() {
        let k = KittyFlags::default();
        assert!(!k.active());
        let k2 = KittyFlags {
            disambiguate: true,
            ..Default::default()
        };
        assert!(k2.active());
    }

    #[test]
    fn modify_other_keys_default_is_reset() {
        assert_eq!(ModifyOtherKeys::default(), ModifyOtherKeys::Reset);
    }

    // ---- kitty_named unit tests ----

    #[test]
    fn kitty_named_unmodified_returns_none() {
        use super::kitty_named;
        use winit::keyboard::NamedKey;
        // mods == 1 means unmodified; kitty_named should return None unless forced.
        assert!(kitty_named(NamedKey::Enter, 1, 1, false, false).is_none());
        assert!(kitty_named(NamedKey::ArrowUp, 1, 1, false, false).is_none());
    }

    #[test]
    fn kitty_named_ctrl_enter_is_csi_u() {
        use super::kitty_named;
        use winit::keyboard::NamedKey;
        // Ctrl = mods 5 (1 + ctrl*4), press = event_type 1.
        let seq = kitty_named(NamedKey::Enter, 5, 1, false, false).unwrap();
        assert_eq!(seq, b"\x1b[13;5u");
    }

    #[test]
    fn kitty_named_shift_alt_arrow_up() {
        use super::kitty_named;
        use winit::keyboard::NamedKey;
        // Shift+Alt = mods 3 (1 + shift + alt*2).
        let seq = kitty_named(NamedKey::ArrowUp, 3, 1, false, false).unwrap();
        assert_eq!(seq, b"\x1b[1;3A");
    }

    #[test]
    fn kitty_named_report_event_types_release() {
        use super::kitty_named;
        use winit::keyboard::NamedKey;
        // Ctrl Enter release (event_type 3) with REPORT_EVENT_TYPES.
        let seq = kitty_named(NamedKey::Enter, 5, 3, true, false).unwrap();
        assert_eq!(seq, b"\x1b[13;5:3u");
    }

    #[test]
    fn kitty_named_force_all_keys_unmodified_enter() {
        use super::kitty_named;
        use winit::keyboard::NamedKey;
        // Unmodified Enter with REPORT_ALL_KEYS_AS_ESC must still emit sequence.
        let seq = kitty_named(NamedKey::Enter, 1, 1, false, true).unwrap();
        assert_eq!(seq, b"\x1b[13;1u");
    }

    #[test]
    fn kitty_named_f5_tilde_modified() {
        use super::kitty_named;
        use winit::keyboard::NamedKey;
        // Shift F5 = mods 2.
        let seq = kitty_named(NamedKey::F5, 2, 1, false, false).unwrap();
        assert_eq!(seq, b"\x1b[15;2~");
    }

    // ---- modified-arrow shell motion (word / line) ----

    #[test]
    fn modified_arrows_emit_shell_motion_sequences() {
        use super::{ModifyOtherKeys, encode_key_parts};
        use winit::keyboard::{Key, ModifiersState, NamedKey};

        let enc = |key: NamedKey, mods: ModifiersState| {
            encode_key_parts(
                &Key::Named(key),
                None,
                true,
                false,
                mods,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
        };
        // Opt/Alt + ←/→ → word back/forward (readline/zle meta-b / meta-f).
        assert_eq!(
            enc(NamedKey::ArrowLeft, ModifiersState::ALT).as_deref(),
            Some(b"\x1bb".as_slice())
        );
        assert_eq!(
            enc(NamedKey::ArrowRight, ModifiersState::ALT).as_deref(),
            Some(b"\x1bf".as_slice())
        );
        // Cmd/Super + ←/→ → line start/end (Ctrl-A / Ctrl-E).
        assert_eq!(
            enc(NamedKey::ArrowLeft, ModifiersState::SUPER).as_deref(),
            Some([0x01].as_slice())
        );
        assert_eq!(
            enc(NamedKey::ArrowRight, ModifiersState::SUPER).as_deref(),
            Some([0x05].as_slice())
        );
        // Ctrl + ←/→ → word back/forward (xterm modified-cursor form).
        assert_eq!(
            enc(NamedKey::ArrowLeft, ModifiersState::CONTROL).as_deref(),
            Some(b"\x1b[1;5D".as_slice())
        );
        assert_eq!(
            enc(NamedKey::ArrowRight, ModifiersState::CONTROL).as_deref(),
            Some(b"\x1b[1;5C".as_slice())
        );
    }

    #[test]
    fn modified_edit_keys_emit_shell_sequences() {
        use super::{ModifyOtherKeys, encode_key_parts};
        use winit::keyboard::{Key, ModifiersState, NamedKey};

        let enc = |key: NamedKey, mods: ModifiersState| {
            encode_key_parts(
                &Key::Named(key),
                None,
                true,
                false,
                mods,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
        };
        // Cmd/Super + Backspace → ^U (delete to line start) — ghostty `text:\x15`.
        assert_eq!(
            enc(NamedKey::Backspace, ModifiersState::SUPER).as_deref(),
            Some([0x15].as_slice())
        );
        // Opt/Alt + Backspace → meta-DEL (backward-kill-word) — readline default.
        assert_eq!(
            enc(NamedKey::Backspace, ModifiersState::ALT).as_deref(),
            Some(b"\x1b\x7f".as_slice())
        );
        // Shift+Enter → modifyOtherKeys form for Enter (keycode 13) + Shift,
        // exactly what ghostty's encoder emits by default in a plain shell so it
        // is distinct from a submitting Enter.
        assert_eq!(
            enc(NamedKey::Enter, ModifiersState::SHIFT).as_deref(),
            Some(b"\x1b[27;2;13~".as_slice())
        );
        // Plain Backspace / Enter are unaffected (fall through to the C0 bytes).
        assert_eq!(
            enc(NamedKey::Backspace, ModifiersState::empty()).as_deref(),
            Some(b"\x7f".as_slice())
        );
        assert_eq!(
            enc(NamedKey::Enter, ModifiersState::empty()).as_deref(),
            Some(b"\r".as_slice())
        );
    }

    #[test]
    fn kitty_active_arrows_bypass_shell_motion() {
        // Under a kitty bit a modified arrow must go out as CSI-u (the raw
        // modified-key event) so full-screen apps still see the real key —
        // NOT the prompt-oriented motion sequences above.
        use super::{ModifyOtherKeys, encode_key_parts};
        use winit::keyboard::{Key, ModifiersState, NamedKey};
        let kitty = KittyFlags {
            disambiguate: true,
            ..Default::default()
        };
        let out = encode_key_parts(
            &Key::Named(NamedKey::ArrowLeft),
            None,
            true,
            false,
            ModifiersState::ALT,
            kitty,
            false,
            ModifyOtherKeys::Reset,
        );
        // Alt = kitty mods 3 → CSI 1 ; 3 D, not ESC b.
        assert_eq!(out.as_deref(), Some(b"\x1b[1;3D".as_slice()));

        // Shift+Enter under kitty must be the CSI-u form (\x1b[13;2u), NOT the
        // ESC+CR legacy newline — a negotiated app gets the precise key event.
        let enter = encode_key_parts(
            &Key::Named(NamedKey::Enter),
            None,
            true,
            false,
            ModifiersState::SHIFT,
            kitty,
            false,
            ModifyOtherKeys::Reset,
        );
        assert_eq!(enter.as_deref(), Some(b"\x1b[13;2u".as_slice()));
    }

    // ---- macOS Option-as-Alt + composed input preservation ----

    #[test]
    fn macos_option_as_alt_none_preserves_composed_characters_and_dead_keys() {
        use super::{
            MacosOptionAsAlt, ModifyOtherKeys, OptionKeyContext, encode_key_parts_with_option,
        };
        use winit::keyboard::{Key, ModifiersState, NamedKey};

        let ctx_left = OptionKeyContext::macos(MacosOptionAsAlt::None, true, false);
        let ctx_right = OptionKeyContext::macos(MacosOptionAsAlt::None, false, true);

        // Option+b composes `∫` (U+222B): must emit UTF-8 `∫` with NO ESC prefix.
        let integral = encode_key_parts_with_option(
            &Key::Character("∫".into()),
            Some(&Key::Character("b".into())),
            Some("∫"),
            Some("∫"),
            true,
            false,
            ModifiersState::ALT,
            ctx_left,
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        );
        assert_eq!(integral.as_deref(), Some("∫".as_bytes()));

        // German Option+8 -> `{` and UK Option+3 -> `£` must pass through verbatim
        // even under Kitty Level 1 (DISAMBIGUATE_ESC_CODES) and modifyOtherKeys=2.
        let kitty_l1 = KittyFlags {
            disambiguate: true,
            ..Default::default()
        };
        for (composed, base) in [("{", "8"), ("£", "3"), ("€", "2")] {
            let legacy = encode_key_parts_with_option(
                &Key::Character(composed.into()),
                Some(&Key::Character(base.into())),
                Some(composed),
                Some(composed),
                true,
                false,
                ModifiersState::ALT,
                ctx_right,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::EnableAll,
            );
            assert_eq!(legacy.as_deref(), Some(composed.as_bytes()));

            let kitty = encode_key_parts_with_option(
                &Key::Character(composed.into()),
                Some(&Key::Character(base.into())),
                Some(composed),
                Some(composed),
                true,
                false,
                ModifiersState::ALT,
                ctx_right,
                kitty_l1,
                false,
                ModifyOtherKeys::Reset,
            );
            assert_eq!(kitty.as_deref(), Some(composed.as_bytes()));
        }

        // Dead key (Option+e -> Dead('´')): must return None (no stray ESC),
        // letting macOS compose the following `e` into `é`.
        let dead = encode_key_parts_with_option(
            &Key::Dead(Some('´')),
            Some(&Key::Character("e".into())),
            None,
            None,
            true,
            false,
            ModifiersState::ALT,
            ctx_left,
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        );
        assert_eq!(dead, None);

        let composed_e = encode_key_parts_with_option(
            &Key::Character("é".into()),
            Some(&Key::Character("e".into())),
            Some("é"),
            Some("é"),
            true,
            false,
            ModifiersState::empty(),
            OptionKeyContext::macos(MacosOptionAsAlt::None, false, false),
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        );
        assert_eq!(composed_e.as_deref(), Some("é".as_bytes()));

        // Real winit 0.30 macOS Option+Space shape: `event.text` is ASCII `" "`
        // while `event.text_with_all_modifiers()` carries U+00A0 NBSP. Must emit
        // UTF-8 `\xc2\xa0` (NOT ASCII `0x20` and NOT `\x1b `).
        let nbsp_real_winit_shape = encode_key_parts_with_option(
            &Key::Named(NamedKey::Space),
            Some(&Key::Named(NamedKey::Space)),
            Some(" "),
            Some("\u{00a0}"),
            true,
            false,
            ModifiersState::ALT,
            ctx_left,
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        );
        assert_eq!(
            nbsp_real_winit_shape.as_deref(),
            Some("\u{00a0}".as_bytes())
        );

        // Named keys (Option+ArrowLeft/Right, Option+Backspace) MUST still work
        // as Meta word-motion / backward-kill-word even when mode == None.
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Named(NamedKey::ArrowLeft),
                None,
                None,
                None,
                true,
                false,
                ModifiersState::ALT,
                ctx_left,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some(b"\x1bb".as_slice())
        );
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Named(NamedKey::Backspace),
                None,
                None,
                None,
                true,
                false,
                ModifiersState::ALT,
                ctx_left,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some(b"\x1b\x7f".as_slice())
        );
    }

    #[test]
    fn macos_option_as_alt_left_right_both_side_selection_and_kitty() {
        use super::{
            MacosOptionAsAlt, ModifyOtherKeys, OptionKeyContext, encode_key_parts_with_option,
        };
        use winit::keyboard::{Key, ModifiersState, NamedKey};

        let kitty_l1 = KittyFlags {
            disambiguate: true,
            ..Default::default()
        };

        // OnlyLeft: Left Option sends Meta (\x1bb, Kitty CSI-u), Right Option composes `∫`.
        let only_left_l = OptionKeyContext::macos(MacosOptionAsAlt::OnlyLeft, true, false);
        let only_left_r = OptionKeyContext::macos(MacosOptionAsAlt::OnlyLeft, false, true);

        assert_eq!(
            encode_key_parts_with_option(
                &Key::Character("b".into()),
                Some(&Key::Character("b".into())),
                Some("b"),
                Some("b"),
                true,
                false,
                ModifiersState::ALT,
                only_left_l,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some(b"\x1bb".as_slice())
        );
        // Even if an event still carries composed `∫`, key_without_modifiers recovers `b`.
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Character("∫".into()),
                Some(&Key::Character("b".into())),
                Some("∫"),
                Some("∫"),
                true,
                false,
                ModifiersState::ALT,
                only_left_l,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some(b"\x1bb".as_slice())
        );
        // Left Option+Shift+. (M-> in bash/zsh/emacs) keeps shifted ASCII `>`.
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Character(">".into()),
                Some(&Key::Character(".".into())),
                Some(">"),
                Some(">"),
                true,
                false,
                ModifiersState::ALT | ModifiersState::SHIFT,
                only_left_l,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some(b"\x1b>".as_slice())
        );
        // Left Option+b under Kitty Level 1 -> CSI 98;3u.
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Character("b".into()),
                Some(&Key::Character("b".into())),
                Some("b"),
                Some("b"),
                true,
                false,
                ModifiersState::ALT,
                only_left_l,
                kitty_l1,
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some(b"\x1b[98;3u".as_slice())
        );
        // Left Option+Dead('´') with base `e` -> `\x1be`.
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Dead(Some('´')),
                Some(&Key::Character("e".into())),
                None,
                None,
                true,
                false,
                ModifiersState::ALT,
                only_left_l,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some(b"\x1be".as_slice())
        );
        // Left Option+Space with Alt active -> `\x1b ` (not NBSP).
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Named(NamedKey::Space),
                Some(&Key::Named(NamedKey::Space)),
                Some(" "),
                Some(" "),
                true,
                false,
                ModifiersState::ALT,
                only_left_l,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some(b"\x1b ".as_slice())
        );
        // Right Option under OnlyLeft composes `∫` without ESC or Kitty Alt bit.
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Character("∫".into()),
                Some(&Key::Character("b".into())),
                Some("∫"),
                Some("∫"),
                true,
                false,
                ModifiersState::ALT,
                only_left_r,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some("∫".as_bytes())
        );
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Character("∫".into()),
                Some(&Key::Character("b".into())),
                Some("∫"),
                Some("∫"),
                true,
                false,
                ModifiersState::ALT,
                only_left_r,
                kitty_l1,
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some("∫".as_bytes())
        );

        // OnlyRight mirrors OnlyLeft.
        let only_right_l = OptionKeyContext::macos(MacosOptionAsAlt::OnlyRight, true, false);
        let only_right_r = OptionKeyContext::macos(MacosOptionAsAlt::OnlyRight, false, true);
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Character("∫".into()),
                Some(&Key::Character("b".into())),
                Some("∫"),
                Some("∫"),
                true,
                false,
                ModifiersState::ALT,
                only_right_l,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some("∫".as_bytes())
        );
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Character("b".into()),
                Some(&Key::Character("b".into())),
                Some("b"),
                Some("b"),
                true,
                false,
                ModifiersState::ALT,
                only_right_r,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some(b"\x1bb".as_slice())
        );

        // Both Option keys held simultaneously (`lalt=true, ralt=true`):
        // None -> compose; OnlyLeft/OnlyRight/Both -> Meta active.
        assert!(
            !OptionKeyContext::macos(MacosOptionAsAlt::None, true, true).printable_alt_active(true)
        );
        assert!(
            OptionKeyContext::macos(MacosOptionAsAlt::OnlyLeft, true, true)
                .printable_alt_active(true)
        );
        assert!(
            OptionKeyContext::macos(MacosOptionAsAlt::OnlyRight, true, true)
                .printable_alt_active(true)
        );
        assert!(
            OptionKeyContext::macos(MacosOptionAsAlt::Both, true, true).printable_alt_active(true)
        );

        // Ctrl+Option+a preserves Alt in EVERY mode (matching Ctrl+Option+Space),
        // because macOS disables Option composition when Ctrl is held.
        for ctx in [
            OptionKeyContext::macos(MacosOptionAsAlt::None, true, false),
            OptionKeyContext::macos(MacosOptionAsAlt::OnlyLeft, false, true),
            OptionKeyContext::macos(MacosOptionAsAlt::Both, false, true),
        ] {
            assert_eq!(
                encode_key_parts_with_option(
                    &Key::Character("å".into()),
                    Some(&Key::Character("a".into())),
                    Some("å"),
                    Some("å"),
                    true,
                    false,
                    ModifiersState::CONTROL | ModifiersState::ALT,
                    ctx,
                    KittyFlags::default(),
                    false,
                    ModifyOtherKeys::Reset,
                )
                .as_deref(),
                Some(b"\x1b\x01".as_slice())
            );
            assert_eq!(
                encode_key_parts_with_option(
                    &Key::Character("å".into()),
                    Some(&Key::Character("a".into())),
                    Some("å"),
                    Some("å"),
                    true,
                    false,
                    ModifiersState::CONTROL | ModifiersState::ALT,
                    ctx,
                    kitty_l1,
                    false,
                    ModifyOtherKeys::Reset,
                )
                .as_deref(),
                Some(b"\x1b[97;7u".as_slice())
            );
        }
    }

    #[test]
    fn legacy_unbound_cmd_shortcuts_do_not_leak_and_option_shift_tab_avoids_double_esc() {
        use super::{
            MacosOptionAsAlt, ModifyOtherKeys, OptionKeyContext, encode_key_parts_with_option,
        };
        use winit::keyboard::{Key, ModifiersState, NamedKey};

        let mac_both = OptionKeyContext::macos(MacosOptionAsAlt::Both, true, false);
        let kitty_l1 = KittyFlags {
            disambiguate: true,
            ..Default::default()
        };

        // Unbound Cmd+<named> and Cmd+<printable> MUST return None in legacy mode
        // so Cmd+Enter never executes a command and Cmd+k/x/z/n never type into PTY.
        for (key, text, mods) in [
            (Key::Named(NamedKey::Enter), None, ModifiersState::SUPER),
            (Key::Named(NamedKey::Tab), None, ModifiersState::SUPER),
            (Key::Named(NamedKey::Escape), None, ModifiersState::SUPER),
            (
                Key::Named(NamedKey::Space),
                Some(" "),
                ModifiersState::SUPER,
            ),
            (Key::Character("k".into()), Some("k"), ModifiersState::SUPER),
            (Key::Character("x".into()), Some("x"), ModifiersState::SUPER),
            (Key::Character("z".into()), Some("z"), ModifiersState::SUPER),
            (Key::Character("n".into()), Some("n"), ModifiersState::SUPER),
            (
                Key::Character("b".into()),
                Some("b"),
                ModifiersState::SUPER | ModifiersState::ALT,
            ),
        ] {
            assert_eq!(
                encode_key_parts_with_option(
                    &key,
                    Some(&key),
                    text,
                    text,
                    true,
                    false,
                    mods,
                    mac_both,
                    KittyFlags::default(),
                    false,
                    ModifyOtherKeys::Reset,
                ),
                None,
                "legacy unbound Cmd chord {key:?} ({mods:?}) must not leak bytes to PTY"
            );
        }

        // Intentional legacy Cmd prompt edits still work.
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Named(NamedKey::ArrowLeft),
                None,
                None,
                None,
                true,
                false,
                ModifiersState::SUPER,
                mac_both,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some([0x01].as_slice())
        );
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Named(NamedKey::Backspace),
                None,
                None,
                None,
                true,
                false,
                ModifiersState::SUPER,
                mac_both,
                KittyFlags::default(),
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some([0x15].as_slice())
        );

        // Under Kitty protocol, Super chords still emit CSI-u with Super mod bit (9).
        assert_eq!(
            encode_key_parts_with_option(
                &Key::Character("k".into()),
                Some(&Key::Character("k".into())),
                Some("k"),
                Some("k"),
                true,
                false,
                ModifiersState::SUPER,
                mac_both,
                kitty_l1,
                false,
                ModifyOtherKeys::Reset,
            )
            .as_deref(),
            Some(b"\x1b[107;9u".as_slice())
        );

        // Option+Shift+Tab must not emit double-ESC `\x1b\x1b[Z`.
        let opt_shift_tab = encode_key_parts_with_option(
            &Key::Named(NamedKey::Tab),
            None,
            None,
            None,
            true,
            false,
            ModifiersState::ALT | ModifiersState::SHIFT,
            mac_both,
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        );
        assert_eq!(opt_shift_tab.as_deref(), Some(b"\x1b[Z".as_slice()));
    }
}
