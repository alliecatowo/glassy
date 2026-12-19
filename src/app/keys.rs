//! Keyboard input handler extracted from `event_loop.rs`.
//!
//! Mouse input (cursor motion, buttons, scroll wheel) lives in `mouse.rs`.
//! The dispatcher in `event_loop.rs` calls `handle_keyboard` after consuming
//! synthetic key events.

use super::*;
use crate::config::{Chord, KeyAction};

/// The highest-priority interactive overlay currently owning keyboard, AppKit
/// menu, and IME commit focus.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ActiveOverlay {
    None,
    ConfirmClose,
    Help,
    Settings { has_text_field: bool },
    Palette,
    Search,
    Hints,
    TabRename,
    ViMode,
}

/// Which overlay text field should receive an edit/clipboard/IME operation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OverlayTextTarget {
    TabRename,
    Palette,
    Search,
    SettingsField,
}

/// Edit action routed from the macOS Edit menu (`Cut` / `Copy` / `Paste` /
/// `SelectAll`) into an active overlay's [`gui::TextEdit`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OverlayEditAction {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

/// How an incoming AppKit [`UserEvent::MenuAction`] (or `MenuCut`) should be
/// dispatched given the currently active [`ActiveOverlay`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MenuRoute {
    /// Forward to normal terminal `App::run_key_action`.
    Forward,
    /// Apply a clipboard / selection edit to the active overlay's text field.
    OverlayEdit(OverlayTextTarget, OverlayEditAction),
    /// Toggle-close the active overlay (e.g. `Cmd+,` while Settings is open,
    /// `Cmd+F` while Find is open, `Cmd+Shift+P` while Palette is open,
    /// `Cmd+?` while Help is open, or ViMode toggle).
    ToggleCloseOverlay,
    /// Consume and ignore the menu action because a modal overlay owns focus
    /// (prevents hidden PTY paste, tab/pane mutation, or closing behind a modal).
    Suppress,
}

/// How an incoming `Ime::Commit` should be dispatched given [`ActiveOverlay`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ImeCommitRoute {
    /// Write committed text to the active PTY.
    Pty,
    /// Insert committed text into the active overlay's text field.
    OverlayText(OverlayTextTarget),
    /// Consume committed text without leaking it into the hidden PTY.
    Suppress,
}

/// Declarative list of every macOS AppKit `NSMenuItem` `keyEquivalent`
/// installed by `mac_menu::install_menu_bar` paired with its [`KeyAction`].
/// Kept cross-platform so tests on both macOS and Linux assert zero conflicts
/// between AppKit menu equivalents and `default_keymap(Platform::Mac)`.
pub const MAC_MENU_SHORTCUTS: &[(&str, KeyAction)] = &[
    (",", KeyAction::Settings),
    ("t", KeyAction::NewTab),
    ("d", KeyAction::SplitVertical),
    ("D", KeyAction::SplitHorizontal),
    ("w", KeyAction::ClosePane),
    ("c", KeyAction::Copy),
    ("v", KeyAction::Paste),
    ("a", KeyAction::SelectAll),
    ("f", KeyAction::Search),
    ("P", KeyAction::CommandPalette),
    ("=", KeyAction::FontIncrease),
    ("-", KeyAction::FontDecrease),
    ("0", KeyAction::FontReset),
    ("?", KeyAction::Help),
    ("{", KeyAction::MoveTabLeft),
    ("}", KeyAction::MoveTabRight),
];

/// Route an AppKit `NSMenu` [`KeyAction`] against the active overlay so macOS
/// menu key equivalents (`⌘C`, `⌘V`, `⌘A`, `⌘F`, `⇧⌘P`, `⌘,`, `⌘W`, `⌘T`, …)
/// never leak into the hidden terminal behind an open overlay.
pub fn route_menu_action(action: KeyAction, overlay: ActiveOverlay) -> MenuRoute {
    use ActiveOverlay as O;
    use KeyAction as A;
    use MenuRoute as R;
    use OverlayEditAction as E;
    use OverlayTextTarget as T;

    // Window-level fullscreen / maximize shortcuts always work regardless of overlays.
    if matches!(action, A::ToggleFullscreen | A::ToggleMaximize) {
        return R::Forward;
    }

    match overlay {
        O::None => R::Forward,
        O::ConfirmClose => R::Suppress,
        O::TabRename => match action {
            A::Copy => R::OverlayEdit(T::TabRename, E::Copy),
            A::Paste => R::OverlayEdit(T::TabRename, E::Paste),
            A::SelectAll => R::OverlayEdit(T::TabRename, E::SelectAll),
            _ => R::Suppress,
        },
        O::Palette => match action {
            A::Copy => R::OverlayEdit(T::Palette, E::Copy),
            A::Paste => R::OverlayEdit(T::Palette, E::Paste),
            A::SelectAll => R::OverlayEdit(T::Palette, E::SelectAll),
            A::CommandPalette => R::ToggleCloseOverlay,
            _ => R::Suppress,
        },
        O::Search => match action {
            A::Copy => R::OverlayEdit(T::Search, E::Copy),
            A::Paste => R::OverlayEdit(T::Search, E::Paste),
            A::SelectAll => R::OverlayEdit(T::Search, E::SelectAll),
            A::Search => R::ToggleCloseOverlay,
            _ => R::Suppress,
        },
        O::Settings { has_text_field } => match action {
            A::Settings => R::ToggleCloseOverlay,
            A::Copy if has_text_field => R::OverlayEdit(T::SettingsField, E::Copy),
            A::Paste if has_text_field => R::OverlayEdit(T::SettingsField, E::Paste),
            A::SelectAll if has_text_field => R::OverlayEdit(T::SettingsField, E::SelectAll),
            _ => R::Suppress,
        },
        O::Help => match action {
            A::Help => R::ToggleCloseOverlay,
            _ => R::Suppress,
        },
        O::Hints => match action {
            A::Hints => R::ToggleCloseOverlay,
            _ => R::Suppress,
        },
        O::ViMode => match action {
            A::ViMode => R::ToggleCloseOverlay,
            A::Copy => R::Forward,
            _ => R::Suppress,
        },
    }
}

/// Route AppKit `Edit > Cut` (`⌘X`) against [`ActiveOverlay`]: cuts the
/// selection inside any active overlay text field, and suppresses cleanly in
/// terminal mode or non-text modals so `⌘X` never leaks raw `x` into the PTY.
pub fn route_menu_cut(overlay: ActiveOverlay) -> MenuRoute {
    match overlay {
        ActiveOverlay::TabRename => {
            MenuRoute::OverlayEdit(OverlayTextTarget::TabRename, OverlayEditAction::Cut)
        }
        ActiveOverlay::Palette => {
            MenuRoute::OverlayEdit(OverlayTextTarget::Palette, OverlayEditAction::Cut)
        }
        ActiveOverlay::Search => {
            MenuRoute::OverlayEdit(OverlayTextTarget::Search, OverlayEditAction::Cut)
        }
        ActiveOverlay::Settings {
            has_text_field: true,
        } => MenuRoute::OverlayEdit(OverlayTextTarget::SettingsField, OverlayEditAction::Cut),
        ActiveOverlay::None
        | ActiveOverlay::ConfirmClose
        | ActiveOverlay::Help
        | ActiveOverlay::Settings {
            has_text_field: false,
        }
        | ActiveOverlay::Hints
        | ActiveOverlay::ViMode => MenuRoute::Suppress,
    }
}

/// Route an `Ime::Commit` against the active overlay so dead-key / CJK input
/// lands inside an open overlay text field instead of leaking into the PTY.
pub fn route_ime_commit(overlay: ActiveOverlay) -> ImeCommitRoute {
    match overlay {
        ActiveOverlay::None => ImeCommitRoute::Pty,
        ActiveOverlay::TabRename => ImeCommitRoute::OverlayText(OverlayTextTarget::TabRename),
        ActiveOverlay::Palette => ImeCommitRoute::OverlayText(OverlayTextTarget::Palette),
        ActiveOverlay::Search => ImeCommitRoute::OverlayText(OverlayTextTarget::Search),
        ActiveOverlay::Settings {
            has_text_field: true,
        } => ImeCommitRoute::OverlayText(OverlayTextTarget::SettingsField),
        ActiveOverlay::ConfirmClose
        | ActiveOverlay::Help
        | ActiveOverlay::Settings {
            has_text_field: false,
        }
        | ActiveOverlay::Hints
        | ActiveOverlay::ViMode => ImeCommitRoute::Suppress,
    }
}

/// Apply an [`OverlayEditAction`] (Cut / Copy / Paste / SelectAll) directly to
/// a [`gui::TextEdit`], returning the [`gui::TextActionResult`] for clipboard
/// and dirty/refilter handling.
pub fn apply_overlay_edit_action(
    edit: &mut gui::TextEdit,
    action: OverlayEditAction,
    paste_text: Option<&str>,
) -> gui::TextActionResult {
    let mapped = match action {
        OverlayEditAction::Cut => gui::TextInputAction::Cut,
        OverlayEditAction::Copy => gui::TextInputAction::Copy,
        OverlayEditAction::Paste => gui::TextInputAction::Paste,
        OverlayEditAction::SelectAll => gui::TextInputAction::Edit(gui::EditOp::SelectAll),
    };
    gui::apply_text_action(edit, mapped, paste_text)
}

/// True when `logical_key` is a bare modifier key (which winit emits as a
/// `KeyboardInput` on macOS). Used to avoid dismissing peek cards, chrome
/// menus, or modifier-hold overlays on bare Shift/Option/Cmd/Ctrl presses.
pub fn is_modifier_only_key(logical_key: &Key) -> bool {
    matches!(
        logical_key,
        Key::Named(
            NamedKey::Shift
                | NamedKey::Control
                | NamedKey::Alt
                | NamedKey::Super
                | NamedKey::Hyper
                | NamedKey::Meta
                | NamedKey::CapsLock
                | NamedKey::NumLock
                | NamedKey::ScrollLock
        )
    )
}

/// Convert a winit key event + current modifiers into a [`Chord`] for keymap
/// lookup. Returns `None` for modifier-only keypresses (the key IS a modifier).
pub fn chord_from_event(logical_key: &Key, mods: ModifiersState) -> Option<Chord> {
    let ctrl = mods.control_key();
    let shift = mods.shift_key();
    let alt = mods.alt_key();
    let meta = mods.super_key();

    let key = match logical_key {
        Key::Character(s) => s.to_lowercase(),
        Key::Named(n) => named_key_to_str(n)?.to_string(),
        _ => return None,
    };
    Some(Chord {
        ctrl,
        shift,
        alt,
        meta,
        key,
    })
}

/// Map a winit `NamedKey` to the lowercase string used in chord parsing.
/// Returns `None` for keys that are purely modifiers (Shift, Ctrl, etc.).
fn named_key_to_str(key: &NamedKey) -> Option<&'static str> {
    Some(match key {
        NamedKey::Tab => "tab",
        NamedKey::Space => "space",
        NamedKey::Enter => "enter",
        NamedKey::Escape => "escape",
        NamedKey::Backspace => "backspace",
        NamedKey::Delete => "delete",
        NamedKey::Home => "home",
        NamedKey::End => "end",
        NamedKey::PageUp => "pageup",
        NamedKey::PageDown => "pagedown",
        NamedKey::ArrowUp => "arrowup",
        NamedKey::ArrowDown => "arrowdown",
        NamedKey::ArrowLeft => "arrowleft",
        NamedKey::ArrowRight => "arrowright",
        NamedKey::F1 => "f1",
        NamedKey::F2 => "f2",
        NamedKey::F3 => "f3",
        NamedKey::F4 => "f4",
        NamedKey::F5 => "f5",
        NamedKey::F6 => "f6",
        NamedKey::F7 => "f7",
        NamedKey::F8 => "f8",
        NamedKey::F9 => "f9",
        NamedKey::F10 => "f10",
        NamedKey::F11 => "f11",
        NamedKey::F12 => "f12",
        NamedKey::F13 => "f13",
        NamedKey::F14 => "f14",
        NamedKey::F15 => "f15",
        NamedKey::F16 => "f16",
        NamedKey::F17 => "f17",
        NamedKey::F18 => "f18",
        NamedKey::F19 => "f19",
        NamedKey::F20 => "f20",
        // Modifier-only keys: skip.
        NamedKey::Shift
        | NamedKey::Control
        | NamedKey::Alt
        | NamedKey::Super
        | NamedKey::Hyper
        | NamedKey::Meta
        | NamedKey::CapsLock
        | NamedKey::NumLock
        | NamedKey::ScrollLock => return None,
        _ => return None,
    })
}

/// Where an app-level Paste action goes. Mirrors the keyboard ownership order
/// in [`App::handle_keyboard_parts`]: palette, find bar, hints, tab rename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PasteTarget {
    Palette,
    Search,
    /// Hints mode has no text field: swallow the paste.
    Consume,
    Rename,
    Child,
}

pub(super) fn paste_target(palette: bool, search: bool, hints: bool, rename: bool) -> PasteTarget {
    if palette {
        PasteTarget::Palette
    } else if search {
        PasteTarget::Search
    } else if hints {
        PasteTarget::Consume
    } else if rename {
        PasteTarget::Rename
    } else {
        PasteTarget::Child
    }
}

impl App {
    /// Handle a `WindowEvent::KeyboardInput` event. Returns early (without
    /// marking dirty) when the event is fully consumed internally; callers
    /// must check the `mark_dirty` path themselves only when needed.
    pub(super) fn handle_keyboard(
        &mut self,
        event: winit::event::KeyEvent,
        event_loop: &ActiveEventLoop,
    ) {
        use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
        let key_without_modifiers = event.key_without_modifiers();
        let text_with_all_modifiers = event
            .text_with_all_modifiers()
            .map(winit::keyboard::SmolStr::new);
        self.handle_keyboard_parts(
            event.logical_key,
            Some(key_without_modifiers),
            event.text,
            text_with_all_modifiers,
            event.state,
            event.repeat,
            event_loop,
        );
    }

    /// Decomposed form of [`handle_keyboard`] used by both the real winit
    /// dispatch and the scripted-input test harness (`app/script.rs`), which
    /// cannot construct a winit `KeyEvent` (its `platform_specific` field is
    /// crate-private). Routing both paths through one body guarantees synthetic
    /// keys exercise the exact same overlay / keymap / encode logic as real ones.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_keyboard_parts(
        &mut self,
        logical_key: Key,
        key_without_modifiers: Option<Key>,
        text: Option<winit::keyboard::SmolStr>,
        text_with_all_modifiers: Option<winit::keyboard::SmolStr>,
        state: ElementState,
        repeat: bool,
        event_loop: &ActiveEventLoop,
    ) {
        // Reconstruct the field-access shape the original body used so the logic
        // below is untouched: `event.state` / `event.logical_key` / `event.text`.
        struct Ev {
            logical_key: Key,
            text: Option<winit::keyboard::SmolStr>,
            state: ElementState,
            repeat: bool,
        }
        let event = Ev {
            logical_key,
            text,
            state,
            repeat,
        };
        let is_bare_mod = is_modifier_only_key(&event.logical_key);
        // A pressed non-modifier key turns a bare modifier HOLD into a chord, so
        // disarm the numbered tab overlay. Done before any consume-and-return
        // path so the overlay always clears.
        if event.state.is_pressed() && !event.repeat && !is_bare_mod {
            self.cancel_mod_hold(event_loop);
        }
        // Pressing Escape while an IME / dead-key composition is active cancels
        // the composition cleanly without leaking `0x1b` into the PTY or
        // prematurely dismissing an open overlay (winit on macOS forwards
        // `cancelOperation:` Escape without emitting an empty `Ime::Preedit`).
        if event.state.is_pressed()
            && self.preedit.is_some()
            && matches!(event.logical_key, Key::Named(NamedKey::Escape))
        {
            self.cancel_ime_composition(Some(event_loop));
            return;
        }
        // Window-level shortcuts (fullscreen / maximize) are handled first,
        // before overlays, using the keymap so they can be rebound.
        // We consult the keymap for ToggleFullscreen and ToggleMaximize before
        // anything else so they work even when overlays are open.
        if event.state.is_pressed()
            && let Some(chord) = chord_from_event(&event.logical_key, self.mods)
        {
            match self.config.keymap.get(&chord) {
                Some(KeyAction::ToggleFullscreen) => {
                    if let Some(w) = self.window.as_ref() {
                        let fs = if w.fullscreen().is_some() {
                            None
                        } else {
                            Some(winit::window::Fullscreen::Borderless(None))
                        };
                        w.set_fullscreen(fs);
                    }
                    return;
                }
                Some(KeyAction::ToggleMaximize) => {
                    if let Some(w) = self.window.as_ref() {
                        let maximized = w.is_maximized();
                        w.set_maximized(!maximized);
                    }
                    return;
                }
                _ => {}
            }
        }

        // Confirm-close modal owns the entire keyboard: Esc cancels, Enter
        // confirms, and every other key (including releases) is consumed.
        if self.confirm_close.is_some() {
            if event.state.is_pressed() {
                match event.logical_key {
                    Key::Named(NamedKey::Escape) => {
                        self.confirm_close = None;
                        self.force_full_redraw = true;
                        self.mark_dirty(event_loop);
                    }
                    Key::Named(NamedKey::Enter) => {
                        let pending = self.confirm_close.take();
                        match pending {
                            Some(ConfirmClose::ActiveTab) => self.close_active_tab(event_loop),
                            Some(ConfirmClose::ActivePane) => self.close_pane(event_loop),
                            None => {}
                        }
                    }
                    _ => {}
                }
            }
            return;
        }

        // An inline peek card is dismissed by the next non-modifier keypress.
        // Esc only dismisses (consumed so it doesn't reach the child); any
        // other real key clears the card and falls through normally.
        if event.state.is_pressed() && !is_bare_mod && self.peek.is_some() {
            let is_esc = matches!(event.logical_key, Key::Named(NamedKey::Escape));
            self.dismiss_peek(event_loop);
            if is_esc {
                return;
            }
        }

        // Help and Settings modals own the keyboard while open (checked BEFORE
        // keymap dispatch so Cmd/Ctrl+V, Cmd+W, Cmd+T, and Cmd+, never leak to
        // the hidden terminal or re-open settings instead of closing it).
        if self.help_open || self.settings_open {
            if event.state.is_pressed() {
                let key = &event.logical_key;
                let chord_action = chord_from_event(key, self.mods)
                    .and_then(|c| self.config.keymap.get(&c).copied());
                let toggle_settings = self.settings_open
                    && ((self.mods.control_key()
                        || (cfg!(target_os = "macos") && self.mods.super_key()))
                        && matches!(key, Key::Character(s) if s.as_str() == ",")
                        || chord_action == Some(KeyAction::Settings));
                let toggle_help = self.help_open && chord_action == Some(KeyAction::Help);
                // Esc inside settings closes an open dropdown first; only a
                // second Esc (or F1 / Ctrl+, / Cmd+,) closes the whole panel.
                if self.settings_open
                    && matches!(key, Key::Named(NamedKey::Escape))
                    && self.settings_drop != gui::SettingsDrop::None
                {
                    self.set_settings_drop(gui::SettingsDrop::None);
                    self.force_full_redraw = true;
                    self.mark_dirty(event_loop);
                    return;
                }
                if matches!(key, Key::Named(NamedKey::Escape | NamedKey::F1))
                    || toggle_settings
                    || toggle_help
                {
                    self.close_help_and_settings(event_loop);
                    return;
                }
                if self.settings_open {
                    // An editable text field gets first crack at the key; only
                    // nav/commit/None keys fall through to the form.
                    if self.handle_settings_field_key(
                        key,
                        text_with_all_modifiers.as_deref(),
                        event_loop,
                    ) {
                        return;
                    }
                    self.handle_settings_key(key.clone(), event_loop);
                }
            }
            return; // consume all presses AND releases while Help/Settings is up
        }

        // The command palette and the find bar own the keyboard while
        // open: every key is routed to them (query edit, list nav, jump,
        // Esc) and never reaches the child or the chrome shortcuts below.
        // Checked before keymap dispatch so typing or Cmd+V/C/A isn't stolen
        // by terminal shortcuts (and key releases don't leak under Kitty).
        if self.palette.is_some() {
            if event.state.is_pressed() {
                let is_toggle = chord_from_event(&event.logical_key, self.mods)
                    .and_then(|c| self.config.keymap.get(&c).copied())
                    == Some(KeyAction::CommandPalette);
                if is_toggle {
                    self.close_palette(event_loop);
                } else {
                    self.handle_palette_key(
                        &event.logical_key,
                        text_with_all_modifiers.as_deref(),
                        event_loop,
                    );
                }
            }
            return; // consume everything while the palette is up
        }
        if self.search.is_some() {
            if event.state.is_pressed() {
                let is_toggle = chord_from_event(&event.logical_key, self.mods)
                    .and_then(|c| self.config.keymap.get(&c).copied())
                    == Some(KeyAction::Search);
                if is_toggle {
                    self.close_search(event_loop);
                } else {
                    self.handle_search_key(
                        &event.logical_key,
                        text_with_all_modifiers.as_deref(),
                        event_loop,
                    );
                }
            }
            return; // consume everything while the find bar is up
        }
        // Hints mode owns the keyboard while open: every key narrows/fires a label
        // or cancels. Checked before the keymap dispatch so a bare label letter is
        // never stolen by a chord.
        if self.hints_open() {
            if event.state.is_pressed() {
                self.handle_hints_key(&event.logical_key, event_loop);
            }
            return; // consume everything while hints are up
        }
        // The inline tab-rename editor owns the keyboard while open: text
        // edits the title, Enter commits, Esc cancels. Consume everything.
        if self.is_renaming_tab() {
            if event.state.is_pressed() {
                self.handle_rename_key(
                    &event.logical_key,
                    text_with_all_modifiers.as_deref(),
                    event_loop,
                );
            }
            return;
        }

        // Keyboard copy-mode ("vi mode") owns the keyboard while active: hjkl /
        // word / line motions, `v`/`V`/Ctrl+v visual, `y` to yank, Esc/`q` to
        // exit. Checked before the keymap dispatch so motion letters (`j`, `y`,
        // …) are never stolen by a chord or forwarded to the child — EXCEPT the
        // bound toggle chord itself, which we let fall through so its keymap
        // action can exit the mode (and a user-rebound toggle still works).
        if self.vi.active {
            if !event.state.is_pressed() {
                return; // don't leak key releases to a paused Kitty app
            }
            let is_toggle_chord = chord_from_event(&event.logical_key, self.mods)
                .and_then(|c| self.config.keymap.get(&c).copied())
                == Some(KeyAction::ViMode);
            if !is_toggle_chord && self.vi_handle_key(&event.logical_key, event_loop) {
                return;
            }
        }

        // --------------------------------------------------------------------
        // Leader / multi-key chord sequences: an armed prefix (or a chord that
        // begins one and has no flat action) is handled here BEFORE the flat
        // keymap dispatch and the child-encode path, so leader keys never leak
        // to the PTY. A no-op (returns false) when no sequences are configured.
        // --------------------------------------------------------------------
        if event.state.is_pressed()
            && let Some(chord) = chord_from_event(&event.logical_key, self.mods)
            && self.handle_key_sequence(&chord, event_loop)
        {
            return;
        }

        // --------------------------------------------------------------------
        // Keymap dispatch: consult the user keymap (which includes defaults)
        // FIRST, before any hard-coded path below. This lets custom bindings
        // override every built-in chord.
        // --------------------------------------------------------------------
        if event.state.is_pressed()
            && let Some(chord) = chord_from_event(&event.logical_key, self.mods)
            && let Some(&action) = self.config.keymap.get(&chord)
        {
            // Scroll actions are suppressed on the alt-screen (let the
            // app handle Shift+Page keys itself).
            let is_scroll = matches!(
                action,
                KeyAction::ScrollUp
                    | KeyAction::ScrollDown
                    | KeyAction::ScrollTop
                    | KeyAction::ScrollBottom
            );
            // The default `quake_toggle` bind (F12) must NOT swallow F12 from
            // terminal apps when this instance isn't in quake mode — there it is a
            // no-op, so let the keypress fall through to the child instead.
            let inert_quake = action == KeyAction::QuakeToggle && self.quake.is_none();
            // …but a silent no-op leaves quake mode undiscoverable: a user who
            // bound (or kept the default) `quake_toggle` and presses it while
            // quake is off gets zero feedback. Surface a one-shot onboarding toast
            // pointing at where to enable it (gated on the real press, not on
            // key auto-repeat, so holding the key doesn't spam the stack). The
            // keypress still falls through to the child below.
            if inert_quake && !event.repeat {
                self.push_toast(
                    "Quake mode is off — enable in Settings > Quake (needs restart; \
                     on Wayland also bind a compositor key to `glassy toggle`, \
                     see docs/quake-mode.md)",
                );
                self.mark_dirty(event_loop);
            }
            // Pane-focus chords (Cmd/Ctrl+arrow) are no-ops on a single-pane tab —
            // there they MUST fall through so the arrow reaches the child (e.g.
            // Ctrl+Left = word-jump in a shell). Only swallow them when split.
            let is_focus_pane = matches!(
                action,
                KeyAction::FocusPaneLeft
                    | KeyAction::FocusPaneRight
                    | KeyAction::FocusPaneUp
                    | KeyAction::FocusPaneDown
            );
            let inert_focus_pane = is_focus_pane && !self.is_split();
            if !inert_quake
                && !inert_focus_pane
                && (!is_scroll || !self.term_mode().contains(TermMode::ALT_SCREEN))
            {
                self.run_key_action(action, event_loop);
                return;
            }
        }

        // Alt+Arrow moves focus between tiled panes on non-macOS platforms
        // (no-op when not split). On macOS, `Cmd+Arrow` already navigates
        // split panes (`mac_default_binds()`), leaving `Option+ArrowLeft/Right`
        // free for shell word-motion even in split tabs.
        #[cfg(not(target_os = "macos"))]
        if event.state.is_pressed()
            && self.mods.alt_key()
            && !self.mods.control_key()
            && !self.mods.shift_key()
            && !self.mods.super_key()
            && self.is_split()
            && let Key::Named(named) = &event.logical_key
        {
            let m = match named {
                NamedKey::ArrowLeft => Some(pane::Move::Left),
                NamedKey::ArrowRight => Some(pane::Move::Right),
                NamedKey::ArrowUp => Some(pane::Move::Up),
                NamedKey::ArrowDown => Some(pane::Move::Down),
                _ => None,
            };
            if let Some(m) = m {
                self.focus_pane(m, event_loop);
                return;
            }
        }

        // While the dropdown is open, Up/Down/Enter/Esc navigate it.
        // All other non-modifier keys close it and pass through normally.
        if event.state.is_pressed() && !is_bare_mod && self.menu_open {
            let key = &event.logical_key;
            if self.handle_menu_key(key, event_loop) {
                return;
            }
            // Any key that didn't navigate the menu closes it.
            self.close_menu(event_loop);
            // Fall through: let the keypress reach the child below.
        }

        // While the tab right-click menu is open, Up/Down/Enter/Esc navigate it.
        if event.state.is_pressed() && !is_bare_mod && self.tab_menu_target.is_some() {
            let key = &event.logical_key;
            if self.handle_tab_menu_key(key, event_loop) {
                return;
            }
            // Any other key closes it and falls through to the child.
            self.close_tab_menu(event_loop);
        }

        // While the pane ⋮ menu is open, Up/Down/Enter/Esc navigate it.
        if event.state.is_pressed() && !is_bare_mod && self.pane_menu_open.is_some() {
            let n = Self::PANE_MENU_ITEMS.len();
            let key = &event.logical_key;
            match key {
                Key::Named(NamedKey::ArrowUp) => {
                    self.pane_menu_sel = (self.pane_menu_sel + n - 1) % n;
                    self.mark_dirty(event_loop);
                    return;
                }
                Key::Named(NamedKey::ArrowDown) => {
                    self.pane_menu_sel = (self.pane_menu_sel + 1) % n;
                    self.mark_dirty(event_loop);
                    return;
                }
                Key::Named(NamedKey::Enter) => {
                    let idx = self.pane_menu_sel;
                    self.invoke_pane_menu_action(idx, event_loop);
                    return;
                }
                Key::Named(NamedKey::Escape) => {
                    self.pane_menu_open = None;
                    self.mark_dirty(event_loop);
                    return;
                }
                _ => {
                    // Any other key closes the menu; let it fall through.
                    self.pane_menu_open = None;
                    self.mark_dirty(event_loop);
                }
            }
        }

        // Build kitty keyboard protocol flags from the terminal's current mode.
        // Level 1 (DISAMBIGUATE_ESC_CODES) makes modified named keys go as
        // CSI-u. Higher levels add repeat/release events, alternate keys, and
        // the all-keys-as-esc form required by Helix, Neovim, etc.
        let mode = self.term_mode();
        let kitty = KittyFlags {
            disambiguate: mode.contains(TermMode::DISAMBIGUATE_ESC_CODES),
            report_event_types: mode.contains(TermMode::REPORT_EVENT_TYPES),
            report_alternate_keys: mode.contains(TermMode::REPORT_ALTERNATE_KEYS),
            report_all_keys_as_esc: mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC),
            report_associated_text: mode.contains(TermMode::REPORT_ASSOCIATED_TEXT),
        };
        // DECCKM: arrows/Home/End go out as SS3 (ESC O X) for full-screen
        // apps (vim, less, ncurses) that enable application cursor-key mode.
        // Under any active kitty bit (DISAMBIGUATE_ESC_CODES etc.) the spec
        // forbids the ambiguous SS3 form for cursor keys, so suppress app-cursor
        // mode when kitty is active — those keys then fall to unambiguous CSI.
        let app_cursor = mode.contains(TermMode::APP_CURSOR) && !kitty.active();
        let option_ctx = OptionKeyContext::for_host(
            self.config.macos_option_as_alt,
            self.lalt_pressed,
            self.ralt_pressed,
        );
        if let Some(bytes) = encode_key_parts_with_option(
            &event.logical_key,
            key_without_modifiers.as_ref(),
            event.text.as_deref(),
            text_with_all_modifiers.as_deref(),
            event.state.is_pressed(),
            event.repeat,
            self.mods,
            option_ctx,
            kitty,
            app_cursor,
            self.modify_other_keys,
        ) {
            // Typing resets the blink to solid-on so the cursor doesn't
            // wink out mid-keystroke, matching every mainstream terminal.
            self.reset_blink();
            // Typing dismisses any active selection, matching the de-facto
            // terminal convention.
            self.clear_selection();
            if let Some(pty) = &self.pty {
                // A typed key snaps the view back to the prompt, matching
                // every mainstream terminal.
                pty.term.lock().scroll_display(Scroll::Bottom);
                // `write_input` fans the bytes out to every pane when broadcast
                // input is active (else just the focused pane).
                self.write_input(bytes);
            }
            // Power Mode (opt-in): burst particles from the cursor + grow the
            // typing streak. A no-op when disabled, so the default path is
            // unchanged; when on it schedules its own animation frames.
            self.power_on_keystroke(event_loop);
            // The snap-to-bottom (and the cursor/selection reset above) are
            // visual changes even when the child emits nothing back — e.g.
            // typing while scrolled up into a paused/blocked program. Repaint
            // unconditionally so the view never stays frozen in scrollback.
            self.mark_dirty(event_loop);
        }
    }

    /// Translate one keypress inside an active overlay text input (`Search`,
    /// `CommandPalette`, `TabRename`, `Settings` field) using the live
    /// platform/Option-as-Alt context.
    pub(crate) fn map_overlay_text_key(
        &self,
        key: &Key,
        text_with_all_modifiers: Option<&str>,
    ) -> gui::TextInputAction {
        let option_ctx = OptionKeyContext::for_host(
            self.config.macos_option_as_alt,
            self.lalt_pressed,
            self.ralt_pressed,
        );
        let (named, text) = super::settings::key_to_text_parts(key);
        gui::map_text_key_with_mods(
            named.as_deref(),
            text.as_deref(),
            text_with_all_modifiers,
            self.mods.control_key(),
            self.mods.alt_key(),
            self.mods.super_key(),
            self.mods.shift_key(),
            option_ctx.is_macos,
            option_ctx.printable_alt_active(self.mods.alt_key()),
        )
    }

    /// Inspect the highest-priority overlay currently owning keyboard / menu
    /// focus. Matches the exact precedence order enforced by
    /// [`Self::handle_keyboard_parts`].
    pub(crate) fn active_overlay(&self) -> ActiveOverlay {
        if self.confirm_close.is_some() {
            ActiveOverlay::ConfirmClose
        } else if self.help_open {
            ActiveOverlay::Help
        } else if self.settings_open {
            ActiveOverlay::Settings {
                has_text_field: self.settings_editing_field().is_some(),
            }
        } else if self.palette.is_some() {
            ActiveOverlay::Palette
        } else if self.search.is_some() {
            ActiveOverlay::Search
        } else if self.hints_open() {
            ActiveOverlay::Hints
        } else if self.is_renaming_tab() {
            ActiveOverlay::TabRename
        } else if self.vi.active {
            ActiveOverlay::ViMode
        } else {
            ActiveOverlay::None
        }
    }

    /// Dismiss transient chrome dropdowns / context menus (`menu_open`,
    /// `tab_menu_target`, `pane_menu_open`).
    pub(crate) fn dismiss_chrome_menus(&mut self) {
        self.menu_open = false;
        self.menu_items = None;
        self.menu_anchor = None;
        self.menu_anchor_px = None;
        self.tab_menu_target = None;
        self.tab_menu_anchor_px = None;
        self.pane_menu_open = None;
    }

    /// Dismiss overlays that would conflict with opening Settings or Help.
    pub(crate) fn dismiss_conflicting_overlays_for_settings(&mut self) {
        self.dismiss_chrome_menus();
        self.help_open = false;
        self.tab_rename = None;
        self.palette = None;
        self.search = None;
        self.hints = None;
    }

    /// Close Help and/or Settings state cleanly (without requiring an
    /// `ActiveEventLoop`, for immediate-mode UI button callbacks too).
    pub(crate) fn close_help_and_settings_state(&mut self) {
        self.help_open = false;
        self.settings_open = false;
        self.set_settings_drop(gui::SettingsDrop::None);
        self.cancel_profile_rename();
        self.gui_focused = None;
        // Clear the opening-gesture guard on a keyboard/menu/button close so a
        // stale `true` cannot leak into the next overlay and swallow its first
        // outside-click dismiss.
        self.overlay_opened_by_press = false;
        self.cancel_ime_composition(None);
    }

    /// Close the Help and/or Settings modal and trigger a full redraw.
    pub(crate) fn close_help_and_settings(&mut self, event_loop: &ActiveEventLoop) {
        self.close_help_and_settings_state();
        self.force_full_redraw = true;
        self.mark_dirty(event_loop);
    }

    /// Open the Help modal cleanly, dismissing conflicting overlays and any
    /// active IME preedit.
    pub(crate) fn open_help(&mut self, event_loop: &ActiveEventLoop) {
        self.cancel_ime_composition(Some(event_loop));
        self.dismiss_chrome_menus();
        self.settings_open = false;
        self.set_settings_drop(gui::SettingsDrop::None);
        self.cancel_profile_rename();
        self.gui_focused = None;
        self.tab_rename = None;
        self.palette = None;
        self.search = None;
        self.hints = None;
        self.help_open = true;
        self.force_full_redraw = true;
        self.mark_dirty(event_loop);
    }

    /// Apply a text/clipboard/IME action to the specified overlay text target.
    pub(crate) fn apply_overlay_text_action(
        &mut self,
        target: OverlayTextTarget,
        action: gui::TextInputAction,
        paste_text: Option<&str>,
        event_loop: &ActiveEventLoop,
    ) {
        match target {
            OverlayTextTarget::Search => {
                self.apply_search_text_action(action, paste_text, event_loop);
            }
            OverlayTextTarget::Palette => {
                self.apply_palette_text_action(action, paste_text, event_loop);
            }
            OverlayTextTarget::TabRename => {
                self.apply_rename_text_action(action, paste_text, event_loop);
            }
            OverlayTextTarget::SettingsField => {
                self.apply_settings_field_text_action(action, paste_text, event_loop);
            }
        }
    }

    /// Apply a routed [`OverlayEditAction`] (Cut / Copy / Paste / SelectAll)
    /// into the active overlay text field.
    fn apply_overlay_menu_edit(
        &mut self,
        target: OverlayTextTarget,
        edit_action: OverlayEditAction,
        event_loop: &ActiveEventLoop,
    ) {
        let paste_text = if edit_action == OverlayEditAction::Paste {
            self.clipboard_text()
        } else {
            None
        };
        let mapped = match edit_action {
            OverlayEditAction::Cut => gui::TextInputAction::Cut,
            OverlayEditAction::Copy => gui::TextInputAction::Copy,
            OverlayEditAction::Paste => gui::TextInputAction::Paste,
            OverlayEditAction::SelectAll => gui::TextInputAction::Edit(gui::EditOp::SelectAll),
        };
        self.apply_overlay_text_action(target, mapped, paste_text.as_deref(), event_loop);
    }

    /// Dispatch a macOS AppKit `NSMenu` [`UserEvent::MenuAction`] respecting
    /// whichever overlay currently owns focus.
    pub(super) fn handle_menu_action(&mut self, action: KeyAction, event_loop: &ActiveEventLoop) {
        if self.peek.is_some() {
            self.dismiss_peek(event_loop);
        }
        // Dismiss transient chrome dropdowns / context menus before executing a
        // menu-bar action so actions never mutate tabs behind an open menu.
        if self.menu_open || self.tab_menu_target.is_some() || self.pane_menu_open.is_some() {
            self.dismiss_chrome_menus();
            self.force_full_redraw = true;
            self.mark_dirty(event_loop);
        }
        let overlay = self.active_overlay();
        match route_menu_action(action, overlay) {
            MenuRoute::Forward => self.run_key_action(action, event_loop),
            MenuRoute::Suppress => {}
            MenuRoute::ToggleCloseOverlay => match overlay {
                ActiveOverlay::Settings { .. } | ActiveOverlay::Help => {
                    self.close_help_and_settings(event_loop);
                }
                ActiveOverlay::Palette => self.close_palette(event_loop),
                ActiveOverlay::Search => self.close_search(event_loop),
                ActiveOverlay::Hints => self.close_hints(event_loop),
                ActiveOverlay::ViMode => self.vi_toggle(event_loop),
                ActiveOverlay::ConfirmClose => {
                    self.confirm_close = None;
                    self.force_full_redraw = true;
                    self.mark_dirty(event_loop);
                }
                ActiveOverlay::TabRename => self.cancel_tab_rename(event_loop),
                ActiveOverlay::None => {}
            },
            MenuRoute::OverlayEdit(target, edit_action) => {
                self.apply_overlay_menu_edit(target, edit_action, event_loop);
            }
        }
    }

    /// Dispatch macOS AppKit `Edit > Cut` (`⌘X`) into the active overlay text
    /// field, or suppress cleanly when no overlay text field owns focus.
    pub(super) fn handle_menu_cut(&mut self, event_loop: &ActiveEventLoop) {
        if let MenuRoute::OverlayEdit(target, edit_action) = route_menu_cut(self.active_overlay()) {
            self.apply_overlay_menu_edit(target, edit_action, event_loop);
        }
    }

    /// Execute a [`KeyAction`] looked up from the keymap. Every arm routes
    /// through the same method the palette / menu path uses, keeping behaviour
    /// identical no matter how an action is triggered.
    pub(super) fn run_key_action(&mut self, action: KeyAction, event_loop: &ActiveEventLoop) {
        use KeyAction::*;
        match action {
            NewTab => self.new_tab(event_loop),
            ClosePane => self.try_close_pane(event_loop),
            NextTab => self.cycle_tab(1, event_loop),
            PrevTab => self.cycle_tab(-1, event_loop),
            SplitVertical => self.split_pane(pane::Dir::Vertical, event_loop),
            SplitHorizontal => self.split_pane(pane::Dir::Horizontal, event_loop),
            ToggleFullscreen => {
                if let Some(w) = self.window.as_ref() {
                    let fs = if w.fullscreen().is_some() {
                        None
                    } else {
                        Some(winit::window::Fullscreen::Borderless(None))
                    };
                    w.set_fullscreen(fs);
                }
            }
            ToggleMaximize => {
                if let Some(w) = self.window.as_ref() {
                    let maximized = w.is_maximized();
                    w.set_maximized(!maximized);
                }
            }
            Settings => {
                self.open_settings();
                self.force_full_redraw = true;
                self.mark_dirty(event_loop);
            }
            Help => self.open_help(event_loop),
            Search => self.open_search(event_loop),
            CommandPalette => self.open_palette(event_loop),
            Copy => {
                self.copy_selection();
                self.mark_dirty(event_loop);
            }
            Paste => {
                // The macOS Edit > Paste item (and its ⌘V key equivalent) reaches
                // here directly, bypassing the keyboard overlay routing above, so
                // an open overlay must still own the paste rather than the child.
                match paste_target(
                    self.palette.is_some(),
                    self.search.is_some(),
                    self.hints_open(),
                    self.is_renaming_tab(),
                ) {
                    PasteTarget::Child => self.paste_clipboard(),
                    PasteTarget::Consume => {}
                    target => self.paste_into_overlay(target),
                }
                self.mark_dirty(event_loop);
            }
            SelectAll => {
                self.select_all();
                self.mark_dirty(event_loop);
            }
            ToggleStatusBar => {
                self.toggle_status_bar();
                self.mark_dirty(event_loop);
            }
            ToggleMinimap => {
                self.toggle_minimap();
                self.mark_dirty(event_loop);
            }
            FontIncrease => {
                self.resize_font(FontStep::Inc);
                self.mark_dirty(event_loop);
            }
            FontDecrease => {
                self.resize_font(FontStep::Dec);
                self.mark_dirty(event_loop);
            }
            FontReset => {
                self.resize_font(FontStep::Reset);
                self.mark_dirty(event_loop);
            }
            ScrollUp => {
                if let Some(pty) = &self.pty {
                    pty.term.lock().scroll_display(Scroll::PageUp);
                }
                self.mark_dirty(event_loop);
            }
            ScrollDown => {
                if let Some(pty) = &self.pty {
                    pty.term.lock().scroll_display(Scroll::PageDown);
                }
                self.mark_dirty(event_loop);
            }
            ScrollTop => {
                if let Some(pty) = &self.pty {
                    pty.term.lock().scroll_display(Scroll::Top);
                }
                self.mark_dirty(event_loop);
            }
            ScrollBottom => {
                if let Some(pty) = &self.pty {
                    pty.term.lock().scroll_display(Scroll::Bottom);
                }
                self.mark_dirty(event_loop);
            }
            JumpPrevPrompt => self.jump_prompt(-1, event_loop),
            JumpNextPrompt => self.jump_prompt(1, event_loop),
            GoToTab(n) => {
                // 1-based position from the chord → 0-based index into tab_order.
                self.activate_tab((n as usize).saturating_sub(1), event_loop);
            }
            MoveTabLeft => self.move_active_tab(-1, event_loop),
            MoveTabRight => self.move_active_tab(1, event_loop),
            BroadcastInput => self.toggle_broadcast_input(event_loop),
            Hints => self.open_hints(event_loop),
            ToggleFold => self.toggle_command_fold(event_loop),
            QuakeToggle => {
                // In quake mode this slides the window away (the in-app "hide"
                // key); a fresh `glassy toggle`/keybind brings it back. In normal
                // mode `quake` is None so this is a no-op.
                self.quake_apply(crate::ipc::IpcCommand::Toggle, event_loop);
            }
            ToggleZoom => self.toggle_zoom(event_loop),
            FocusPaneLeft => self.focus_pane(pane::Move::Left, event_loop),
            FocusPaneRight => self.focus_pane(pane::Move::Right, event_loop),
            FocusPaneUp => self.focus_pane(pane::Move::Up, event_loop),
            FocusPaneDown => self.focus_pane(pane::Move::Down, event_loop),
            RotatePanes => self.rotate_panes(event_loop),
            EqualizePanes => self.equalize_panes(event_loop),
            ViMode => self.vi_toggle(event_loop),
            IncreaseOpacity => {
                let o = (self.config.opacity + 0.05).clamp(0.0, 1.0);
                self.apply_opacity(o, event_loop);
            }
            DecreaseOpacity => {
                let o = (self.config.opacity - 0.05).clamp(0.0, 1.0);
                self.apply_opacity(o, event_loop);
            }
            ToggleOpacity => self.toggle_opacity(event_loop),
            SaveScrollback => self.save_scrollback_to_file(event_loop),
            CycleLayout => self.cycle_layout(event_loop),
        }
    }

    /// Insert clipboard TEXT into the open palette / find / rename field, exactly
    /// as that field's own Ctrl+V path does. Never reads a clipboard image.
    fn paste_into_overlay(&mut self, target: PasteTarget) {
        let Some(text) = self.clipboard_text() else {
            return;
        };
        let paste = |edit: &mut gui::TextEdit| {
            gui::apply_text_action(edit, gui::TextInputAction::Paste, Some(text.as_str())).changed
        };
        match target {
            PasteTarget::Palette => {
                if let Some(p) = self.palette.as_mut()
                    && paste(&mut p.edit)
                {
                    p.sel = 0;
                    self.refilter_palette();
                }
            }
            PasteTarget::Search => {
                if let Some(st) = self.search.as_mut()
                    && paste(&mut st.edit)
                {
                    self.recompute_search();
                }
            }
            PasteTarget::Rename => {
                if let Some((_, edit)) = self.tab_rename.as_mut() {
                    paste(edit);
                }
            }
            PasteTarget::Consume | PasteTarget::Child => return,
        }
        self.force_full_redraw = true;
    }

    /// Scroll the viewport to the previous (`dir < 0`) or next (`dir > 0`) OSC 133
    /// prompt-start mark recorded by the focused pane's [`PromptTracker`].
    ///
    /// Prompt rows are stored in `alacritty_terminal` grid `Line` coordinates
    /// (`0..screen_lines` on the active screen, negative in scrollback, shifted
    /// upward on every primary scroll). The row currently at the TOP of the
    /// viewport therefore sits at grid line `-display_offset`, so we query the
    /// tracker relative to `-display_offset` and scroll to `-target_row`
    /// (clamped into `[0, history_size]`). A no-op when there is no prompt in
    /// the requested direction.
    pub(super) fn jump_prompt(&mut self, dir: i32, event_loop: &ActiveEventLoop) {
        let Some(pty) = &self.pty else {
            return;
        };
        let mut term = pty.term.lock();
        let display_offset = term.grid().display_offset() as i32;
        let history = term.grid().history_size() as i32;
        let top_row = -display_offset;
        let target = {
            let prompts = match pty.prompts.lock() {
                Ok(p) => p,
                Err(_) => return,
            };
            if dir < 0 {
                prompts.prev_prompt(top_row)
            } else {
                prompts.next_prompt(top_row)
            }
        };
        let Some(target_row) = target else {
            return;
        };
        // Anchor the found prompt at the top of the viewport.
        let target_offset = target_row.saturating_neg().clamp(0, history);
        let delta = target_offset - display_offset;
        if delta != 0 {
            term.scroll_display(Scroll::Delta(delta));
        }
        drop(term);
        self.mark_dirty(event_loop);
    }
}

#[cfg(test)]
mod overlay_menu_tests {
    use super::*;
    use crate::config::{KeyAction, Platform, keymap::default_keymap};

    #[test]
    fn mac_menu_shortcuts_never_conflict_with_mac_default_keymap() {
        let mac = default_keymap(Platform::Mac);
        for &(eq, expected) in MAC_MENU_SHORTCUTS {
            let needs_shift =
                eq.chars().next().is_some_and(|c| c.is_ascii_uppercase()) || eq == "{" || eq == "}";
            let mods = if needs_shift {
                ModifiersState::SUPER | ModifiersState::SHIFT
            } else {
                ModifiersState::SUPER
            };
            let chord = chord_from_event(&Key::Character(eq.into()), mods)
                .expect("menu shortcut should produce chord");
            if let Some(&bound) = mac.get(&chord) {
                assert_eq!(
                    bound, expected,
                    "AppKit menu keyEquivalent '{eq}' ({chord:?}) conflicts with macOS default keymap action {bound:?} (expected {expected:?})"
                );
            }
        }
        // Explicitly assert `{` and `}` map to MoveTabLeft / MoveTabRight
        // (regression guard against Window > Next/Previous Tab hijacking them).
        assert!(MAC_MENU_SHORTCUTS.contains(&("{", KeyAction::MoveTabLeft)));
        assert!(MAC_MENU_SHORTCUTS.contains(&("}", KeyAction::MoveTabRight)));
        assert!(
            !MAC_MENU_SHORTCUTS
                .iter()
                .any(|(_, a)| matches!(a, KeyAction::NextTab | KeyAction::PrevTab))
        );
    }

    #[test]
    fn menu_actions_forward_when_no_overlay_open() {
        for action in [
            KeyAction::Copy,
            KeyAction::Paste,
            KeyAction::SelectAll,
            KeyAction::Search,
            KeyAction::CommandPalette,
            KeyAction::Settings,
            KeyAction::Help,
            KeyAction::NewTab,
            KeyAction::ClosePane,
            KeyAction::SplitVertical,
            KeyAction::SplitHorizontal,
            KeyAction::NextTab,
            KeyAction::PrevTab,
            KeyAction::MoveTabLeft,
            KeyAction::MoveTabRight,
            KeyAction::ToggleFullscreen,
            KeyAction::ToggleMaximize,
            KeyAction::ToggleZoom,
            KeyAction::FontIncrease,
            KeyAction::FontDecrease,
            KeyAction::FontReset,
        ] {
            assert_eq!(
                route_menu_action(action, ActiveOverlay::None),
                MenuRoute::Forward,
                "action {action:?} should forward when no overlay is active"
            );
        }
        // Edit > Cut is suppressed in terminal mode (never leaks `x` to PTY).
        assert_eq!(route_menu_cut(ActiveOverlay::None), MenuRoute::Suppress);
    }

    #[test]
    fn appkit_edit_menu_routes_into_active_overlay_text_fields_not_terminal() {
        let targets = [
            (ActiveOverlay::Search, OverlayTextTarget::Search),
            (ActiveOverlay::Palette, OverlayTextTarget::Palette),
            (ActiveOverlay::TabRename, OverlayTextTarget::TabRename),
            (
                ActiveOverlay::Settings {
                    has_text_field: true,
                },
                OverlayTextTarget::SettingsField,
            ),
        ];

        for (overlay, target) in targets {
            assert_eq!(
                route_menu_cut(overlay),
                MenuRoute::OverlayEdit(target, OverlayEditAction::Cut)
            );
            assert_eq!(
                route_menu_action(KeyAction::Copy, overlay),
                MenuRoute::OverlayEdit(target, OverlayEditAction::Copy)
            );
            assert_eq!(
                route_menu_action(KeyAction::Paste, overlay),
                MenuRoute::OverlayEdit(target, OverlayEditAction::Paste)
            );
            assert_eq!(
                route_menu_action(KeyAction::SelectAll, overlay),
                MenuRoute::OverlayEdit(target, OverlayEditAction::SelectAll)
            );
            // Terminal-mutating menu actions must NEVER leak behind text overlays.
            for blocked in [
                KeyAction::ClosePane,
                KeyAction::NewTab,
                KeyAction::SplitVertical,
                KeyAction::SplitHorizontal,
                KeyAction::NextTab,
                KeyAction::PrevTab,
                KeyAction::MoveTabLeft,
                KeyAction::MoveTabRight,
                KeyAction::ToggleZoom,
                KeyAction::FontIncrease,
            ] {
                assert_eq!(
                    route_menu_action(blocked, overlay),
                    MenuRoute::Suppress,
                    "{blocked:?} must be suppressed while {overlay:?} is open"
                );
            }
            // Window-level fullscreen/maximize stay usable.
            assert_eq!(
                route_menu_action(KeyAction::ToggleFullscreen, overlay),
                MenuRoute::Forward
            );
        }
    }

    #[test]
    fn appkit_menu_toggles_matching_overlay_and_suppresses_non_text_modals() {
        assert_eq!(
            route_menu_action(
                KeyAction::Settings,
                ActiveOverlay::Settings {
                    has_text_field: false
                }
            ),
            MenuRoute::ToggleCloseOverlay
        );
        assert_eq!(
            route_menu_action(
                KeyAction::Settings,
                ActiveOverlay::Settings {
                    has_text_field: true
                }
            ),
            MenuRoute::ToggleCloseOverlay
        );
        assert_eq!(
            route_menu_action(KeyAction::Help, ActiveOverlay::Help),
            MenuRoute::ToggleCloseOverlay
        );
        assert_eq!(
            route_menu_action(KeyAction::Search, ActiveOverlay::Search),
            MenuRoute::ToggleCloseOverlay
        );
        assert_eq!(
            route_menu_action(KeyAction::CommandPalette, ActiveOverlay::Palette),
            MenuRoute::ToggleCloseOverlay
        );
        assert_eq!(
            route_menu_action(KeyAction::Hints, ActiveOverlay::Hints),
            MenuRoute::ToggleCloseOverlay
        );
        assert_eq!(
            route_menu_action(KeyAction::ViMode, ActiveOverlay::ViMode),
            MenuRoute::ToggleCloseOverlay
        );

        for modal in [
            ActiveOverlay::ConfirmClose,
            ActiveOverlay::Help,
            ActiveOverlay::Hints,
            ActiveOverlay::Settings {
                has_text_field: false,
            },
        ] {
            assert_eq!(route_menu_cut(modal), MenuRoute::Suppress);
            for action in [
                KeyAction::Copy,
                KeyAction::Paste,
                KeyAction::SelectAll,
                KeyAction::ClosePane,
                KeyAction::NewTab,
                KeyAction::SplitVertical,
            ] {
                assert_eq!(
                    route_menu_action(action, modal),
                    MenuRoute::Suppress,
                    "{action:?} must be suppressed in {modal:?}"
                );
            }
        }

        // ViMode allows Copy (yanking visual selection) but blocks Cut/Paste/ClosePane.
        assert_eq!(
            route_menu_action(KeyAction::Copy, ActiveOverlay::ViMode),
            MenuRoute::Forward
        );
        assert_eq!(route_menu_cut(ActiveOverlay::ViMode), MenuRoute::Suppress);
        assert_eq!(
            route_menu_action(KeyAction::Paste, ActiveOverlay::ViMode),
            MenuRoute::Suppress
        );
        assert_eq!(
            route_menu_action(KeyAction::ClosePane, ActiveOverlay::ViMode),
            MenuRoute::Suppress
        );
    }

    #[test]
    fn overlay_text_edit_handles_cut_paste_select_all_and_copy_without_touching_pty() {
        let mut edit = gui::TextEdit::default();
        edit.set_text("hello");

        let r1 = apply_overlay_edit_action(&mut edit, OverlayEditAction::Paste, Some(" world"));
        assert!(r1.changed);
        assert_eq!(edit.text(), "hello world");

        let r_empty = apply_overlay_edit_action(&mut edit, OverlayEditAction::Copy, None);
        assert_eq!(r_empty.clip, gui::ClipReq::None);

        let r_sel = apply_overlay_edit_action(&mut edit, OverlayEditAction::SelectAll, None);
        assert!(!r_sel.changed);
        assert_eq!(edit.selection(), Some((0, "hello world".len())));

        let r_copy = apply_overlay_edit_action(&mut edit, OverlayEditAction::Copy, None);
        assert_eq!(r_copy.clip, gui::ClipReq::Copy("hello world".to_string()));

        let r_cut = apply_overlay_edit_action(&mut edit, OverlayEditAction::Cut, None);
        assert!(r_cut.changed);
        assert_eq!(r_cut.clip, gui::ClipReq::Cut("hello world".to_string()));
        assert_eq!(edit.text(), "");
    }

    #[test]
    fn ime_commit_routes_to_active_overlay_text_field_and_never_leaks_to_pty() {
        assert_eq!(route_ime_commit(ActiveOverlay::None), ImeCommitRoute::Pty);
        assert_eq!(
            route_ime_commit(ActiveOverlay::Search),
            ImeCommitRoute::OverlayText(OverlayTextTarget::Search)
        );
        assert_eq!(
            route_ime_commit(ActiveOverlay::Palette),
            ImeCommitRoute::OverlayText(OverlayTextTarget::Palette)
        );
        assert_eq!(
            route_ime_commit(ActiveOverlay::TabRename),
            ImeCommitRoute::OverlayText(OverlayTextTarget::TabRename)
        );
        assert_eq!(
            route_ime_commit(ActiveOverlay::Settings {
                has_text_field: true
            }),
            ImeCommitRoute::OverlayText(OverlayTextTarget::SettingsField)
        );
        for non_text in [
            ActiveOverlay::ConfirmClose,
            ActiveOverlay::Help,
            ActiveOverlay::Hints,
            ActiveOverlay::Settings {
                has_text_field: false,
            },
            ActiveOverlay::ViMode,
        ] {
            assert_eq!(route_ime_commit(non_text), ImeCommitRoute::Suppress);
        }
    }

    #[test]
    fn settings_field_nav_arrows_and_control_chars_do_not_trap_focus_or_insert() {
        use super::super::settings_fields::settings_field_allows_form_fallthrough;
        // Unmodified Tab/Shift+Tab/ArrowUp/ArrowDown/Enter/Escape fall through
        // to the Settings form handler so focus is never trapped on a field.
        for (key, mods) in [
            (Key::Named(NamedKey::Tab), ModifiersState::empty()),
            (Key::Named(NamedKey::Tab), ModifiersState::SHIFT),
            (Key::Named(NamedKey::ArrowUp), ModifiersState::empty()),
            (Key::Named(NamedKey::ArrowDown), ModifiersState::empty()),
            (Key::Named(NamedKey::Enter), ModifiersState::empty()),
            (Key::Named(NamedKey::Escape), ModifiersState::empty()),
        ] {
            assert!(
                settings_field_allows_form_fallthrough(&key, mods),
                "{key:?} ({mods:?}) must fall through to Settings form handler"
            );
        }
        // Suppressed modified shortcuts (Ctrl+Space IME switcher, Cmd+Space,
        // Option+Space, Cmd+-/=, Ctrl+-/=, Cmd+Enter) must NEVER fall through
        // to `handle_settings_key` (would otherwise trigger save/adjust!).
        for (key, mods) in [
            (Key::Named(NamedKey::Space), ModifiersState::CONTROL),
            (Key::Named(NamedKey::Space), ModifiersState::SUPER),
            (Key::Named(NamedKey::Space), ModifiersState::ALT),
            (Key::Character("-".into()), ModifiersState::SUPER),
            (Key::Character("=".into()), ModifiersState::SUPER),
            (Key::Character("-".into()), ModifiersState::CONTROL),
            (Key::Named(NamedKey::Enter), ModifiersState::SUPER),
            (Key::Named(NamedKey::ArrowUp), ModifiersState::CONTROL),
        ] {
            assert!(
                !settings_field_allows_form_fallthrough(&key, mods),
                "{key:?} ({mods:?}) must NOT fall through to Settings form activation"
            );
        }
        // Control characters in Key::Character are filtered out.
        assert_eq!(
            super::super::settings::key_to_text_parts(&Key::Character("\x1b".into())),
            (None, None)
        );
        assert_eq!(
            super::super::settings::key_to_text_parts(&Key::Character("\x07".into())),
            (None, None)
        );
        // Bare modifiers are detected accurately.
        assert!(is_modifier_only_key(&Key::Named(NamedKey::Shift)));
        assert!(is_modifier_only_key(&Key::Named(NamedKey::Alt)));
        assert!(is_modifier_only_key(&Key::Named(NamedKey::Super)));
        assert!(!is_modifier_only_key(&Key::Named(NamedKey::Escape)));
        assert!(!is_modifier_only_key(&Key::Character("a".into())));
    }
}
