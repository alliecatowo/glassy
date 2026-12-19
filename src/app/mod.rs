//! The winit UI/render driver.
//!
//! Idle behaviour is `ControlFlow::Wait`: 0% CPU, no GPU submits until the PTY
//! thread (or a resize/input) wakes us. Wakeups set a dirty flag and are
//! coalesced to at most one frame per monitor refresh, so a fast producer like
//! Claude Code streaming tokens collapses into a single redraw per refresh
//! instead of one redraw per token burst.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use alacritty_terminal::grid::{Dimensions, Indexed, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::tty::Shell;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowId};

use crate::bell::{self, AudioBell};
use crate::color;
use crate::gui;
use crate::input::{
    KittyFlags, MacosOptionAsAlt, ModifyOtherKeys, MouseReport, OptionKeyContext,
    encode_key_parts_with_option, encode_mouse,
};
use crate::pane;
use crate::pty::{Pty, UserEvent};
use crate::renderer::{
    CursorOverlay, Decorations, LigatureCell, Renderer, SurfaceError, UnderlineStyle,
};

pub use command_blocks::{
    FoldCaretPlacement, FoldState, PromptRowRender, apply_command_blocks_reload,
    block_at_abs_row as command_block_at_grid_line, can_toggle_command_fold,
    chrome_enabled as command_blocks_chrome_enabled, command_block_badge_x,
    command_block_chrome_spans, command_block_fold_spans, command_block_left_rail_span,
    fold_caret_placement, fold_caret_placement_with_rail, gutter_click_viewport_row,
    output_selection_points as command_block_output_selection_points, plan_prompt_row_render,
    sync_fold_owner,
};
pub use helpers::build_grapheme;
pub use ime::{
    ImePreeditRoute, Preedit, cancel_ime_on_escape, cancel_preedit, on_preedit, route_ime_preedit,
};
pub use input::selection_to_html;
pub use keys::{
    ActiveOverlay, ImeCommitRoute, MAC_MENU_SHORTCUTS, MenuRoute, OverlayEditAction,
    OverlayTextTarget, apply_overlay_edit_action, chord_from_event, is_modifier_only_key,
    route_ime_commit, route_menu_action, route_menu_cut,
};
pub use selection::{PlainLink, scan_plain_links};

mod chrome;
mod command_blocks;
mod dragdrop;
mod event_loop;
mod headless_input;
mod helpers;
mod hints;
#[cfg(target_os = "macos")]
mod image_paste;
mod ime;
mod input;
mod keys;
mod keyseq;
#[cfg(target_os = "macos")]
pub mod mac_menu;
mod minimap;
mod modhold;
mod mouse;
mod multipane;
mod palette;
mod pane_ops;
pub(crate) mod panes;
pub(crate) mod peek;
mod power;
mod quake;
mod remote;
mod render;
mod script;
mod search;
mod selection;
mod settings;
mod settings_fields;
pub(crate) mod settings_save;
mod settings_themes;
mod strip;
#[cfg(target_os = "linux")]
pub mod system_theme;
mod tab_paint;
mod tabs;
pub(crate) mod toast;
mod user_event;
mod vi_mode;

pub(crate) use helpers::*;
// `collect_display_row` alone is re-exported crate-externally (`#[doc(hidden)]`,
// not part of glassy's supported API) so `benches/hot_paths.rs` — a separate
// crate — can reach it; every other `helpers` item stays `pub(crate)` via the
// glob re-export above.
#[doc(hidden)]
pub use helpers::collect_display_row;
pub(crate) use palette::PaletteState;
pub(crate) use search::SearchState;
pub(crate) use strip::*;

/// A runtime font-size adjustment requested via Ctrl +/-/0.
#[derive(Clone, Copy)]
pub(crate) enum FontStep {
    Inc,
    Dec,
    Reset,
}

/// Static configuration resolved at startup (config file + CLI overrides).
pub struct Config {
    /// Preferred font family name; `None` uses the discovery default (FiraCode…).
    pub font_family: Option<String>,
    /// Logical font size in points (scaled by the monitor's DPI factor).
    pub font_size: f32,
    /// Window background opacity in [0, 1]. 1.0 is fully opaque.
    pub opacity: f32,
    /// Padding (grid inset) override in logical px; `None` derives it from the
    /// cell height.
    pub padding: Option<f32>,
    /// Per-side padding overrides in logical px. When set, these override the
    /// uniform `padding` for their respective sides. `None` means use `padding`
    /// or the cell-derived default.
    pub padding_top: Option<f32>,
    pub padding_bottom: Option<f32>,
    pub padding_left: Option<f32>,
    pub padding_right: Option<f32>,
    /// Lines of scrollback history to retain.
    pub scrollback: usize,
    /// Shell program + args; `None` uses the user's default shell.
    pub shell: Option<Shell>,
    /// Flash the window briefly on the terminal bell. Default true.
    pub bell_visual: bool,
    /// Play a short soft beep on the terminal bell. Default false. Only audible in
    /// a build compiled with the `bell-audio` feature.
    pub bell_audible: bool,
    /// Canonical name of the active color theme (one of `color::THEME_NAMES`),
    /// tracked so the settings overlay can show, cycle, and save it.
    pub theme: String,
    /// Follow the system light/dark color scheme: when true, the active theme is
    /// chosen at startup and on `ThemeChanged` from `theme_light` / `theme_dark`
    /// according to the OS preference, instead of pinning `theme`.
    pub follow_system: bool,
    /// Theme to use when the system prefers a LIGHT color scheme (and
    /// `follow_system` is on). Canonical [`color::THEME_NAMES`] entry.
    pub theme_light: String,
    /// Theme to use when the system prefers a DARK color scheme (and
    /// `follow_system` is on). Canonical [`color::THEME_NAMES`] entry.
    pub theme_dark: String,
    /// Show the status bar at the bottom of the window. Default false.
    pub status_bar: bool,
    /// Show per-pane title bars (with the close box / split menu) and the accent
    /// top-rail on each pane when the tab is split. Default false (off by
    /// default; enable via `pane_headers = true` in the config or the settings
    /// toggle). Headers are painted as an OVERLAY band on top of the grid's own
    /// top row(s) (see `App::pane_header_h`) — turning this on never costs a
    /// pane real terminal rows.
    pub pane_headers: bool,
    /// Pane header information density: `full` (title+cwd+comm+grip+menu, the
    /// original layout) or `compact` (focus dot + pane index + title only, at a
    /// shorter strip height). Config key `pane_header_style`. Default `full`.
    pub pane_header_style: panes::PaneHeaderStyle,
    /// Show a lightweight header (title + focus dot, no grip/menu/annotation)
    /// even for a single, unsplit pane, so `pane_headers` has an immediate
    /// visible effect before the user ever splits. Config key
    /// `pane_headers_single`. Default false.
    pub pane_headers_single: bool,
    /// Word separator characters for text selection. Whitespace chars from this string
    /// (plus the default whitespace + punctuation) are used as word boundaries.
    /// Empty string means use defaults only.
    pub word_separator: String,
    /// Enable ligature shaping: shape full cell-runs through cosmic-text so
    /// OpenType GSUB liga substitutions (e.g. `->` → `→`, `fi` ligature) are
    /// applied across cell boundaries. Default false (opt-in) because it adds a
    /// per-run shaping pass and may not be desirable for all fonts. Only takes
    /// effect when the loaded font actually carries a `liga` GSUB feature.
    pub ligatures: bool,
    /// Optional list of OpenType font feature tags to enable or disable during
    /// shaping, e.g. `["ss01", "calt=0"]`. Each entry is either a bare 4-byte
    /// tag (enabled, value=1) or `tag=<u32>` (explicit value; 0=disable).
    /// Passed directly to cosmic-text `Attrs::font_features`. Defaults to empty
    /// (all features left at their font-defined defaults).
    pub font_features: Vec<String>,
    /// Working directory for the FIRST tab's shell, from a `cwd` config key or an
    /// activated `[profile.NAME]`. `None` opens in the inherited/default directory.
    pub initial_cwd: Option<std::path::PathBuf>,
    /// Restore the previous session's tabs + splits + cwds on launch (from the
    /// state file written on exit). Default false; opt in via `restore_session`
    /// config key or `--restore-session`.
    pub restore_session: bool,
    /// Copy text to clipboard immediately when a mouse selection is completed
    /// (copy-on-select). On Linux/X11, also mirrors the selection to the
    /// PRIMARY selection so middle-click paste works from the selection. Default
    /// false; opt in via `copy_on_select = true` in the config.
    pub copy_on_select: bool,
    /// The effective keybinding map (user overrides layered on the built-in
    /// defaults). Built once at config resolution time by [`crate::config`] and
    /// consulted by the keyboard handler before the hard-coded fallback paths.
    pub keymap: crate::config::KeyMap,
    /// Default cursor shape shown when the child has not issued DECSCUSR.
    /// `block` (default) | `beam` | `underline`. DECSCUSR from the app still
    /// overrides at runtime (the terminal layer wins over the config default).
    pub cursor_style: CursorStyleConfig,
    /// Whether the cursor blinks by default (when the child has not set a
    /// blinking/steady style via DECSCUSR). Default false (steady).
    pub cursor_blink: bool,
    /// Optional image path from which the theme was auto-generated at startup
    /// (from the `wallpaper_theme` config key). Stored so the palette
    /// "Generate theme from wallpaper" action can re-run the generator live.
    pub wallpaper_theme: Option<std::path::PathBuf>,
    /// gpu-fx: smoothly animate (ease + brief smear) the cursor between cells
    /// instead of jumping instantly. Default false. Strictly idle-safe — only
    /// schedules frames while the cursor is mid-glide.
    pub cursor_trail: bool,
    /// gpu-fx: legacy CRT toggle. SUPERSEDED by [`Self::window_effect`] (a
    /// `crt_effect = true` config is folded into `window_effect = crt` at parse
    /// time). Retained on the struct so old configs still round-trip; the renderer
    /// is now driven entirely by `window_effect`.
    #[allow(dead_code)]
    pub crt_effect: bool,
    /// When to show the tab strip. `Auto` (default) hides it while only one tab
    /// is open and shows it once a second tab is spawned; `Always` keeps it; and
    /// `Never` hides it unconditionally (the active tab still occupies the full
    /// height). Settable via the `show_tab_bar` config key + a settings toggle.
    pub show_tab_bar: TabBarMode,
    /// Include the active pane's working directory in the OS window title
    /// (`<process> — <cwd>`). Default true. Config key `title_show_cwd`.
    pub title_show_cwd: bool,
    /// Append a ` · N tabs` suffix to the OS window title when more than one tab
    /// is open. Default false. Config key `title_show_count`.
    pub title_show_count: bool,
    /// Custom label alphabet for hints mode (Ctrl+Shift+H). When set, these ASCII
    /// letters (home-row-first preferred) are used to label on-screen targets
    /// instead of the built-in `asdfghjkl…` order. `None` uses the default.
    pub hints_chars: Option<String>,
    /// Show Warp-style command-block affordances in the gutter when the shell
    /// emits OSC 133 marks: an exit-status badge (✓ / ✗ code) + duration next to
    /// each prompt, and a fold caret for collapsing a command's output. Default
    /// true (a no-op until a shell-integration script is sourced). Disable with
    /// `command_badges = false`.
    pub command_badges: bool,
    /// Show the scrollback minimap / overview strip at the right edge: a thin
    /// downsampled colour-per-row preview of the whole buffer with click/drag to
    /// jump. Default false (opt-in). See [`crate::app::minimap`].
    pub minimap: bool,
    /// Quake / dropdown mode: when true, glassy launches as a borderless,
    /// top-anchored window that slides down from the top edge and starts hidden.
    /// Toggle it with the in-app `quake_toggle` keybind or, externally, by binding
    /// `glassy toggle` to a compositor hotkey (Wayland has no portable global
    /// hotkey — see `docs/quake-mode.md`). Default false (normal windowed mode).
    pub quake: bool,
    /// Fraction of the monitor height the quake window occupies, in (0, 1].
    /// Default 0.5 (top half of the screen). Width always spans the full monitor.
    pub quake_height: f32,
    /// Quake slide animation duration in milliseconds (each direction). 0 disables
    /// the animation (instant show/hide). Default 180 ms.
    pub quake_animation_ms: u64,
    /// Keep the native OS window frame (title bar + border + resize handles)
    /// instead of glassy's own borderless client-side decorations. Default false:
    /// glassy runs borderless everywhere and paints its own top chrome (tab bar +
    /// window controls), so the OS never draws a system-themed title bar or a
    /// hairline window border that ignores the glassy theme. Set `decorations =
    /// true` to restore the native frame (an escape hatch for users/WMs that want
    /// server-side decorations). Applied once at window creation — restart
    /// required. On macOS `false` uses the fullsize-content-view path that keeps
    /// the native traffic-light buttons floating over glassy's chrome.
    pub decorations: bool,
    /// Number of recently-run shell commands to retain for the command palette's
    /// history source (captured from OSC 133 `B`..`C` zones). 0 disables capture.
    /// Default 200.
    pub command_history: usize,
    /// Multi-key chord *sequences* ("leader" binds), e.g. `ctrl+a` then `n`.
    /// Built from `[keybindings]` entries whose chord token contains a space
    /// (`"ctrl+a n" = next_tab`). Empty by default. The keyboard handler tracks a
    /// pending prefix and fires the bound action when the full sequence completes.
    pub key_sequences: crate::config::SequenceMap,
    /// Window post-process effect (`none` by default). Selects ONE of the
    /// fullscreen effects (frosted / acrylic / crt / scanlines / grain / vignette /
    /// bloom). `None` is a complete no-op (no offscreen pass, zero idle cost);
    /// every other mode routes the grid through the shared CRT post pass. Supersedes
    /// the legacy `crt_effect` bool. Config key `window_effect`; env override
    /// `GLASSY_EFFECT=<mode>`.
    pub window_effect: crate::renderer::WindowEffect,
    /// Per-channel intensities for the `Custom` window effect, in the order
    /// `[curvature, scanline, glow, vignette, grain, tint]` (each 0..1). Driven
    /// live by the Appearance → Custom sliders and pushed to the post shader when
    /// `window_effect == Custom`. (File persistence is a fast-follow; today these
    /// are runtime-live with a pleasant default.)
    pub custom_effect: [f32; 6],
    /// Dim the CONTENT of unfocused panes in a split with a subtle dark overlay,
    /// so the focused pane reads as foreground. Default true. Independent of
    /// `pane_headers` (the header always dims its own text regardless). Toggle via
    /// `dim_unfocused = false` in the config or the command palette.
    pub dim_unfocused: bool,
    /// Strength of the unfocused-pane dim overlay in [0, 0.9]: the alpha of the
    /// black quad composited over unfocused split tiles when `dim_unfocused` is
    /// on. 0 makes the overlay invisible (equivalent to `dim_unfocused = false`);
    /// the 0.9 ceiling keeps a misconfigured value from blacking a pane out.
    /// Default [`crate::renderer::DEFAULT_PANE_DIM`] (0.28).
    pub unfocused_dim: f32,
    /// Whether window opacity also applies to terminal TEXT
    /// (`opacity_scope = text`; the file key takes `background` | `text`).
    /// Default false: glyphs composite opaque so text stays crisp over the
    /// translucent backdrop; `text` makes the whole terminal — glyphs included —
    /// inherit the glass look. Chrome/GUI text is never affected.
    pub opacity_text: bool,
    /// Also place a rich-text (HTML) flavor on the clipboard alongside the plain
    /// text whenever a terminal selection is copied. Lets HTML-preferring apps
    /// paste a monospace-preserving block; plain text remains the fidelity-correct
    /// fallback. Default false. Opt in via `copy_html = true`.
    pub copy_html: bool,
    /// Which segments appear in the status bar, and in what order.
    /// When `None` the bar shows its built-in default set (cwd, git branch, mode,
    /// broadcast, selection, scroll, encoding). When `Some`, only the listed
    /// segments are shown in the listed order.
    pub status_bar_segments: Option<Vec<StatusBarSegment>>,
    /// `strftime`-style format string for the `Time` status-bar segment. Defaults
    /// to `"%H:%M"` (24-hour clock). Example: `"%I:%M %p"` for 12-hour.
    pub status_bar_time_format: String,
    // --- FONTS stream additions (appended after stable fields) ---
    /// Explicit font family for **bold** text. When set, glassy loads this
    /// family (or file path) instead of using the synthesised bold weight of
    /// the primary font. `None` uses the primary family at `Weight::BOLD`.
    pub font_bold: Option<String>,
    /// Explicit font family for *italic* text. `None` synthesises italic from
    /// the primary family.
    pub font_italic: Option<String>,
    /// Explicit font family for ***bold-italic*** text. `None` synthesises from
    /// the primary family.
    pub font_bold_italic: Option<String>,
    /// Codepoint-range → font-family routing entries (from `font_symbol_map`).
    /// An empty vec means no routing (all codepoints use the primary font or
    /// cosmic-text's per-glyph fallback). Sorted by `start` at load time for
    /// O(log n) lookup during shaping.
    pub font_symbol_map: Vec<crate::config::parse::SymbolMapEntry>,
    /// Variable-font axis settings (e.g. `["wght=450"]`). Applied at shaping
    /// time: `wght` drives `Weight` in `Attrs`, `wdth` drives `Stretch`. Other
    /// axes are stored but currently ignored (logged at debug level) because
    /// cosmic-text 0.19 does not expose them in `Attrs`.
    pub font_variations: Vec<String>,
    /// Fire a desktop notification when an OSC 133-tracked command finishes after
    /// running longer than [`notify_command_threshold_ms`](Self::notify_command_threshold_ms)
    /// while the window is unfocused. Requires shell integration (OSC 133 marks).
    /// Default true. Config key `notify_command_finish`.
    pub notify_command_finish: bool,
    /// Minimum command duration (milliseconds) that triggers the command-finish
    /// notification. Commands faster than this never notify (avoids spamming for
    /// quick `ls`/`cd`). Default 10000 (10 s). Config key
    /// `notify_command_threshold_ms`.
    pub notify_command_threshold_ms: u64,
    /// Allow command output to be collapsed (folded) under its OSC 133 prompt.
    /// Gates the `ToggleFold` action + fold caret. Default true (a no-op until a
    /// shell-integration script emits OSC 133). Config key `command_fold`.
    pub command_fold: bool,
    /// Power Mode: a fun, opt-in typing effect — keystrokes burst glow particles
    /// out of the cursor and a rapid streak makes the terminal content shake.
    /// Default false. Strictly idle-safe: entirely inert when off or idle, so the
    /// 0%-idle invariant is preserved. Config key `power_mode`; also runtime-
    /// togglable via the command palette. See [`crate::app::power`].
    pub power_mode: bool,
    /// Power Mode effect strength in `[0, 1]` (particle count/size/speed + shake).
    /// Default 0.6. Config key `power_mode_intensity`.
    pub power_mode_intensity: f32,
    /// Opt-in visual "chrome" level for OSC 133/633 command blocks, layered on
    /// top of (not replacing) the existing `command_badges`/`command_fold`
    /// affordances. Default [`CommandBlocksMode::Badges`] — today's appearance,
    /// unchanged. Only `Cards` adds anything: a subtle glass band + accent rail
    /// behind each finished command's row range. Config key `command_blocks`.
    pub command_blocks: CommandBlocksMode,
    /// Lines of scrollback kept for a backgrounded/idle pane once it has been
    /// idle/backgrounded for [`scrollback_background_idle_secs`](Self::scrollback_background_idle_secs)
    /// seconds; `0` disables the cap (default). Config key
    /// `scrollback_background_cap`. Parsed + validated at config-load time
    /// (see `crate::pty::ScrollbackBackgroundPolicy`); not yet wired to live
    /// `Pty` sessions (settings-UI-editable and persisted here regardless, so
    /// the wiring can land as a separate follow-up without another config-key
    /// stream).
    pub scrollback_background_cap: usize,
    /// Seconds a pane must be idle/backgrounded before `scrollback_background_cap`
    /// takes effect. Default 900 (15 min). Config key
    /// `scrollback_background_idle_secs`.
    pub scrollback_background_idle_secs: u64,
    /// How macOS Option keys are interpreted for printable input: `none`
    /// (default: both compose characters), `left`, `right`, or `both`.
    /// Config key `macos_option_as_alt`. Ignored on non-macOS platforms.
    pub macos_option_as_alt: MacosOptionAsAlt,
}

/// Configurable segments for the status bar (config key `status_bar_segments`).
/// The default set (when `status_bar_segments` is `None`) is:
///   cwd, git_branch, mode, broadcast, selection, scroll, encoding, progress.
///
/// Config string accepted by `apply_kv`: a comma- or space-separated list of
/// segment names, e.g. `"cwd git_branch mode time encoding"`. Rendering (the
/// content/color/placement of each) is table-driven — see `SEGMENT_SPECS` in
/// `chrome/status_bar.rs` — so this enum only names which segments exist; it carries no
/// data itself (hence `Copy`, which a per-instance custom segment can't be —
/// see `Custom` below and `CustomSegment`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum StatusBarSegment {
    /// Last two path components of the current working directory.
    Cwd,
    /// Git branch name (best-effort, nf-pl glyph prefix).
    GitBranch,
    /// Foreground process name of the focused pane.
    Process,
    /// Clock; format controlled by `status_bar_time_format`.
    Time,
    /// `ALT` (alt-screen) / `MOUSE` (mouse-reporting) terminal-mode flag.
    Mode,
    /// `BCAST` broadcast-input indicator.
    Broadcast,
    /// Glyph count of the active text selection.
    Selection,
    /// `⇡N%` scroll-history position.
    Scroll,
    /// `UTF-8` encoding (always UTF-8 for now).
    Encoding,
    /// OSC 9;4 progress bar (thin 1-px bar at the very bottom of the status bar).
    Progress,
    /// Last exit status indicator (from OSC 133 command blocks).
    ExitStatus,
    /// Key-binding hint (shows the current mode's most useful bindings).
    KeyHints,
    /// Total tab count (`N tabs`). w15.
    TabCount,
    /// `ZOOM` badge while the focused pane is zoomed. w15.
    Zoom,
    /// The active `[profile.NAME]` section, bracketed (e.g. `[work]`). `None`
    /// (base config, no profile) renders nothing. w15.
    Profile,
    /// A running-command indicator: shows while the focused pane's most recent
    /// OSC 133 command block has started (`C`) but not finished (`D`) yet.
    /// w15.
    Busy,
    /// This machine's hostname (`uname` nodename, cached once at startup). w15.
    Hostname,
    /// Marker: renders every active custom segment pushed via `glassy @
    /// set-segment` (see `CustomSegment`, `docs/plugins.md`) at this position
    /// in the left-side order. If this marker isn't present in
    /// `status_bar_segments` but a custom segment IS set, it's appended at the
    /// end of the left side instead — see `App::paint_status_bar`. w15.
    Custom,
}

impl StatusBarSegment {
    /// The canonical config token for this segment (the first alias
    /// `config::parse::parse_status_bar_segments` accepts for it). Used by
    /// `settings_save::SAVED_KEYS` to serialize `status_bar_segments` back to a
    /// string the parser round-trips exactly.
    pub(crate) fn token(self) -> &'static str {
        match self {
            StatusBarSegment::Cwd => "cwd",
            StatusBarSegment::GitBranch => "git_branch",
            StatusBarSegment::Process => "process",
            StatusBarSegment::Time => "time",
            StatusBarSegment::Mode => "mode",
            StatusBarSegment::Broadcast => "broadcast",
            StatusBarSegment::Selection => "selection",
            StatusBarSegment::Scroll => "scroll",
            StatusBarSegment::Encoding => "encoding",
            StatusBarSegment::Progress => "progress",
            StatusBarSegment::ExitStatus => "exit_status",
            StatusBarSegment::KeyHints => "key_hints",
            StatusBarSegment::TabCount => "tab_count",
            StatusBarSegment::Zoom => "zoom",
            StatusBarSegment::Profile => "profile",
            StatusBarSegment::Busy => "busy",
            StatusBarSegment::Hostname => "hostname",
            StatusBarSegment::Custom => "custom",
        }
    }
}

/// One custom status-bar segment pushed by an external script over the
/// `glassy @` control socket (`set-segment <id> <text...>` / `clear-segment
/// <id>`) — the Phase-1 plugin surface described in `docs/plugins.md`. Stored
/// in `App::custom_segments`, a `Vec` (not a `HashMap`) so insertion order —
/// and therefore render order — is stable and cheap to preserve at the small
/// (`MAX_CUSTOM_SEGMENTS`-capped) sizes involved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CustomSegment {
    /// Caller-chosen identifier; case-lowered by the IPC parser. Re-setting an
    /// existing id updates its text in place rather than adding a duplicate.
    pub id: String,
    /// Display text, already truncated to `CUSTOM_SEGMENT_TEXT_CAP` chars.
    pub text: String,
}

/// Maximum number of distinct custom-segment ids `set-segment` will accept at
/// once. Bounds an external script's footprint on the bar so a runaway/looping
/// caller can't grow it without limit; a `set-segment` for a new id past the
/// cap replies `ERR` and leaves the store unchanged.
pub(crate) const MAX_CUSTOM_SEGMENTS: usize = 8;

/// Maximum chars kept per custom-segment text. Longer text is silently
/// truncated (not rejected) — nothing clips left-side segment text at paint
/// time, so this is the only guard against a long string blowing out the
/// bar's width.
pub(crate) const CUSTOM_SEGMENT_TEXT_CAP: usize = 64;

/// Insert or update `id`'s text in the bounded custom-segment store `segs`,
/// truncating to `CUSTOM_SEGMENT_TEXT_CAP` chars. Updating an existing id
/// always succeeds (no cap check); adding a new one past `MAX_CUSTOM_SEGMENTS`
/// fails with `segs` left unchanged. A free function (not an `App` method) so
/// the bounds/truncation behavior is unit-testable without a full `App` — see
/// `tests.rs`.
pub(crate) fn upsert_custom_segment(
    segs: &mut Vec<CustomSegment>,
    id: &str,
    text: &str,
) -> Result<(), String> {
    let truncated: String = text.chars().take(CUSTOM_SEGMENT_TEXT_CAP).collect();
    if let Some(existing) = segs.iter_mut().find(|s| s.id == id) {
        existing.text = truncated;
        return Ok(());
    }
    if segs.len() >= MAX_CUSTOM_SEGMENTS {
        return Err(format!(
            "too many custom segments (max {MAX_CUSTOM_SEGMENTS}); clear one first"
        ));
    }
    segs.push(CustomSegment {
        id: id.to_string(),
        text: truncated,
    });
    Ok(())
}

/// Remove `id` from the custom-segment store, if present. A no-op (not an
/// error) when `id` isn't currently set, matching `clear-segment`'s
/// always-`OK` reply.
pub(crate) fn remove_custom_segment(segs: &mut Vec<CustomSegment>, id: &str) {
    segs.retain(|s| s.id != id);
}

/// The three user-facing default cursor shapes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CursorStyleConfig {
    #[default]
    Block,
    Beam,
    Underline,
}

impl CursorStyleConfig {
    /// Convert to the alacritty-terminal VTE `CursorShape`.
    pub fn to_cursor_shape(self) -> alacritty_terminal::vte::ansi::CursorShape {
        match self {
            Self::Block => alacritty_terminal::vte::ansi::CursorShape::Block,
            Self::Beam => alacritty_terminal::vte::ansi::CursorShape::Beam,
            Self::Underline => alacritty_terminal::vte::ansi::CursorShape::Underline,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Beam => "beam",
            Self::Underline => "underline",
        }
    }
}

/// Tab-strip visibility policy (config key `show_tab_bar`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TabBarMode {
    /// Hide the strip with a single tab; reveal it once a second tab opens.
    #[default]
    Auto,
    /// Always reserve and draw the strip, even for one tab.
    Always,
    /// Never draw the strip (the grid uses the full window height).
    Never,
}

/// Opt-in visual chrome level for OSC 133/633 command blocks (config key
/// `command_blocks`). Layers strictly on top of the pre-existing
/// `command_badges` (exit-status chip) / `command_fold` (output folding)
/// toggles rather than superseding them — `Off` and `Badges` both leave
/// today's rendering untouched; only `Cards` draws anything new. See
/// `app::command_blocks::build_chrome_bands`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CommandBlocksMode {
    /// Suppress all command-block chrome (badges, fold carets/ranges, card
    /// bands, and gutter click-to-select) regardless of `command_badges` /
    /// `command_fold`.
    Off,
    /// Today's default appearance: the exit-status badge + fold caret (each
    /// still independently gated by `command_badges`/`command_fold`), no card.
    #[default]
    Badges,
    /// Additionally paint a subtle glass band + accent rail behind each
    /// finished command's row range (prompt row through its `D` mark),
    /// Warp-style. Presentation-only: draws no new invalidation, only what the
    /// existing badge/fold overlay pass already repaints.
    Cards,
}

impl CommandBlocksMode {
    /// Round-trips a config-file value (`off` | `badges` | `cards`) back out —
    /// the mirror of `config::parse::parse_command_blocks_mode`. Used by
    /// `settings_save::SAVED_KEYS` to persist the settings-UI Effects → Command
    /// blocks segmented row.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Badges => "badges",
            Self::Cards => "cards",
        }
    }
}

/// A tab's split layout: the tiling tree (whose leaf ids are pty/pane ids) plus
/// the parked PTYs of every pane EXCEPT the focused one. The focused pane's PTY
/// lives in `App::pty` (active tab) or `Session::pty` (parked tab), exactly like
/// the single-pane model — so all the existing single-session code keeps working
/// unchanged, and `panes == None` is byte-identical to today's one-pane tab.
struct PaneGroup {
    layout: pane::Layout,
    /// Non-focused panes' PTYs, keyed by pane id (== leaf id == pty id).
    others: HashMap<usize, Pty>,
    /// Per-leaf OSC window title, keyed by pane id. Tracks all panes including
    /// the focused one (whose OSC title is also in `App::active_title`). New
    /// panes start with an empty string (displayed as "shell" in the header).
    others_titles: HashMap<usize, String>,
    /// Pane-zoom state: when on, the focused leaf is rendered/sized to fill the
    /// whole content area and the other tiles are hidden. A *presentation* mode
    /// over the (unchanged) tiling, so unzooming restores the exact partition.
    /// Cleared on any structural change (split/close/focus-move) — see [`pane::Zoom`].
    zoom: pane::Zoom,
}

impl PaneGroup {
    /// The effective per-leaf rectangles for `area`, honoring the zoom mode. When
    /// zoomed, the focused leaf fills the whole `area` and every other pane is
    /// omitted (hidden); otherwise this is the plain tiled partition. This is the
    /// single source of truth for *visual + interactive* geometry — rendering,
    /// PTY sizing, and pointer hit-testing all route through it so zoom is applied
    /// everywhere consistently. Gutter/divider hit-testing is suppressed separately
    /// (there are no visible dividers while zoomed).
    fn rects(&self, area: pane::Rect, gap: i32) -> Vec<(usize, pane::Rect)> {
        if self.zoom.is_on() {
            vec![(self.layout.focused(), area)]
        } else {
            self.layout.rects(area, gap)
        }
    }
}

/// One terminal tab. The *active* tab's PTY lives directly in `App::pty` (so all
/// rendering/input code stays single-session); inactive tabs are parked here and
/// swapped in on switch.
struct Session {
    id: usize,
    pty: Pty,
    /// Split layout for this parked tab. `None` for a single-pane tab; when set,
    /// `pty` above holds the focused pane and `panes.others` the rest.
    panes: Option<PaneGroup>,
    title: String,
    /// Set when this background tab produces output; shown as a dot on its chip
    /// and cleared when the tab is activated. Lets you see which tab is busy.
    activity: bool,
    /// While this session is actively producing output, the deadline after which
    /// it counts as idle again. Re-armed on every PTY wakeup; cleared (back to
    /// `None`) once elapsed in `about_to_wait`. Drives the chip's busy spinner.
    busy_until: Option<Instant>,
    /// Last working directory reported by this session's focused pane via OSC 7,
    /// so a new tab/split opened from this tab inherits the cwd. `None` until the
    /// shell emits OSC 7 (or for shells that never do).
    last_cwd: Option<std::path::PathBuf>,
    /// User-assigned custom title (double-click rename). Overrides the OSC `title`
    /// for the chip when set. `None` uses the OSC title.
    custom_title: Option<String>,
    /// Per-pane last cwd for non-focused panes of this parked tab (focused pane's
    /// is `last_cwd`). Keyed by pane id; used for session persistence so each pane
    /// of a split restores in its own directory.
    pane_cwds: std::collections::HashMap<usize, std::path::PathBuf>,
    /// True for a command-palette "run command" scratch tab (see
    /// `App::spawn_scratch_run`). Its `custom_title` carries the raw command text
    /// (`▸ <cmd>`) purely for the live tab label and MUST NOT be persisted — see
    /// `build_session`, which drops the custom title for scratch tabs so the
    /// command (possibly containing secrets) never reaches the on-disk session
    /// state. Not itself serialized: a restored session has no scratch tabs.
    scratch: bool,
}

pub struct App {
    proxy: EventLoopProxy<UserEvent>,
    config: Config,
    /// The `[profile.NAME]` section currently active (lower-cased), or `None`
    /// for the base (no-profile) config. Runtime-only — NOT part of `Config` /
    /// never persisted itself (it names which config-file SECTION produced the
    /// live `Config`). Set at startup from `--profile` (via `Settings::resolve`
    /// / `App::new`) and updated on every live profile switch
    /// (`switch_profile_by_name` / `switch_to_base_profile`). Drives the
    /// active-profile indicator in the settings panel's Profiles section.
    active_profile: Option<String>,

    // Created lazily in `resumed()` (winit requires the window there).
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    pty: Option<Pty>,
    /// Split layout for the ACTIVE tab. `None` when the active tab has one pane
    /// (the common case — then `pty` is the sole pane and every existing path
    /// runs unchanged). When set, `pty` is the focused pane and `panes.others`
    /// holds the rest; rendering/input fan out across `panes.layout`.
    panes: Option<PaneGroup>,

    // Tabs. The active tab's PTY is `pty`; inactive tabs are parked in
    // `background` (an unordered pool keyed by id). `tab_order` is the STABLE
    // left-to-right display order of all tab ids — switching tabs only moves the
    // highlight, it never reorders or renumbers (drag-reorder mutates this).
    background: Vec<Session>,
    /// Stable left-to-right display order of all tab ids (active + background).
    tab_order: Vec<usize>,
    /// Stable id of the active session.
    active_id: usize,
    /// Title reported by the active session (OSC), for the tab strip.
    active_title: String,
    /// User-assigned custom title for the ACTIVE tab (double-click rename), which
    /// overrides `active_title` in the chip. `None` uses the OSC title.
    active_custom_title: Option<String>,
    /// True when the ACTIVE tab is a "run command" scratch tab (see
    /// `App::spawn_scratch_run` and `Session::scratch`). Carried through tab
    /// park/swap so `build_session` never persists the scratch command text.
    active_scratch: bool,
    /// Per-pane last cwd for the ACTIVE tab's non-focused panes (the focused pane's
    /// is `active_cwd`). Keyed by pane id; persisted so each split pane restores in
    /// its own directory.
    active_pane_cwds: std::collections::HashMap<usize, std::path::PathBuf>,
    /// Inline tab-rename editor: `Some((tab_id, edit))` while the tab with
    /// stable session id `tab_id` is being renamed; `edit` is the in-progress
    /// editable text model (caret / selection / word-jump / clipboard, shared
    /// with every other glassy field via [`gui::TextEdit`]). Storing the stable
    /// tab id (not positional index) prevents index drift when tabs reorder or
    /// close during a rename. Enter commits, Esc cancels. `None` when inactive.
    tab_rename: Option<(usize, gui::TextEdit)>,
    /// Last tab-chip click `(pos, time)`, for double-click rename detection. A
    /// second click on the same chip within the multi-click window opens the
    /// inline rename editor.
    last_tab_click: Option<(usize, Instant)>,
    /// Set when the tab/split structure changed and the session file should be
    /// re-persisted. Flushed (debounced) in `about_to_wait` so a burst of changes
    /// writes once. A no-op when `restore_session` is off.
    session_dirty: bool,
    /// Last working directory reported by the active session via OSC 7. New
    /// tabs/splits inherit it so they open where the user is, not in `$HOME`.
    /// Parked sessions keep their own in `Session::last_cwd`.
    active_cwd: Option<std::path::PathBuf>,
    /// Next session id to assign.
    next_id: usize,

    cols: usize,
    rows: usize,

    /// The configured font size in physical px, captured at startup; Ctrl 0 resets
    /// the runtime size to this. `None` until the window/renderer exist.
    base_font_px: Option<f32>,

    mods: ModifiersState,
    /// Left / right Option (Alt) key states tracked from
    /// `WindowEvent::ModifiersChanged` so macOS `macos_option_as_alt = left | right`
    /// knows which Option key is held.
    lalt_pressed: bool,
    ralt_pressed: bool,
    focused: bool,
    /// While a tab chip is held, its current stable position — set on press,
    /// updated as the pointer drags it over other slots (reorders `tab_order`),
    /// cleared on release. `None` when not dragging a tab.
    dragging_tab: Option<usize>,
    /// While a pane resize gutter is held, the handle being dragged (which split
    /// divider, and the axis geometry to map the pointer back to a ratio). Set on
    /// a left-press over a gutter, cleared on release. `None` when not dragging.
    dragging_gutter: Option<pane::SplitHandle>,
    /// The gutter currently under the pointer (not yet dragged), so the divider
    /// can be drawn transiently brighter/fatter as hover feedback. `None` off any
    /// gutter. Kept distinct from `dragging_gutter` so hover and drag share paint.
    hovered_gutter: Option<pane::SplitHandle>,
    /// The toolbar item currently under the pointer, for hover highlighting.
    hovered_strip_item: Option<StripItem>,
    /// The toolbar item the left button is currently pressed on, for the PRESSED
    /// (inset/darker) treatment. Set on press over a strip item, cleared on
    /// release — gives clicks real tactility distinct from hover.
    held_strip_item: Option<StripItem>,
    /// Accumulated scroll/swipe delta while the pointer is over the tab strip,
    /// so a touchpad 2-finger swipe (many small deltas) cycles tabs smoothly.
    tab_scroll_accum: f32,
    /// Accumulated touchpad pixel delta for terminal-content scrolling. Touchpads
    /// stream many sub-line deltas; accumulating avoids truncating each to zero.
    content_scroll_accum: f32,
    /// True once the current touchpad swipe over the strip has already switched a
    /// tab, so one continuous swipe moves exactly one tab (no twitchy carousel).
    /// Reset when the gesture starts/ends.
    swipe_consumed: bool,
    /// Wall-clock at App construction + whether the first frame has been timed,
    /// so we can log time-to-first-frame once (a startup benchmark).
    started: Instant,
    first_frame_done: bool,
    /// Whether the F1 help overlay is currently shown.
    help_open: bool,
    /// Whether the Ctrl+, settings overlay is currently shown.
    settings_open: bool,
    /// Which settings dropdown (theme / font family) is currently expanded.
    /// Keyboard focus is tracked by the shared `gui_focused` widget id.
    settings_drop: gui::SettingsDrop,
    /// Bounding rect of the settings panel from the last paint, for click-outside
    /// dismissal in the mouse handler.
    settings_panel: gui::Rect,
    /// True briefly after a successful settings save, for the overlay's status line.
    settings_saved: bool,
    /// Editable model + drag state for the settings "Word seps" field (finishing
    /// the w9-deferred read-only labels). Seeded from `config.word_separator` when
    /// the form opens; committed back to config + persisted on Save.
    settings_word_sep: gui::TextEdit,
    settings_word_sep_ms: gui::TextInputMouse,
    /// Editable model + drag state for the settings "Font features" field. Seeded
    /// from `config.font_features` (space-joined) on open; parsed back on commit.
    settings_font_feat: gui::TextEdit,
    settings_font_feat_ms: gui::TextInputMouse,
    /// Whether the # hamburger dropdown menu is currently shown.
    menu_open: bool,
    /// Currently-highlighted row in the dropdown menu (keyboard nav).
    menu_sel: usize,
    /// When the dropdown is the right-click context menu, the items it shows
    /// (selection-aware). `None` means the dropdown is the # hamburger (uses
    /// `MenuAction::ALL`). Drives both draw and hit-test.
    menu_items: Option<Vec<MenuAction>>,
    /// Screen-cell anchor (col, row) for the open dropdown panel. Set for both
    /// the hamburger and the context menu so the render site is branch-free.
    /// Retained for the legacy cell-based `menu_hit_test` (until fully replaced).
    menu_anchor: Option<(usize, usize)>,
    /// Pixel anchor (x, y) for the real GUI menu panel (§3.6). Replaces the
    /// cell-based `menu_anchor` for the `gui::menu` draw + hit-test path.
    menu_anchor_px: Option<(f32, f32)>,
    /// Scroll position for the F1 help panel (§3.7). Preserved across opens so
    /// the user returns to where they left off.
    help_state: gui::HelpState,

    // --- Tab right-click context menu ----------------------------------------
    /// When a tab chip is right-clicked: the stable `tab_order` position the menu
    /// acts on (Close / Close others / Rename / Duplicate / Move left/right).
    /// `None` when no tab menu is open. Drawn with `gui::menu`, anchored at the
    /// pointer in `tab_menu_anchor_px`.
    tab_menu_target: Option<usize>,
    /// Currently-highlighted row in the open tab context menu (keyboard nav).
    tab_menu_sel: usize,
    /// Pixel anchor (x, y) for the tab context-menu panel.
    tab_menu_anchor_px: Option<(f32, f32)>,

    // --- Pane title-bar ⋮ menu -----------------------------------------------
    /// The pane header currently under the pointer: `(pane id, in ⋮ button)`, or
    /// `None` when the pointer is off every header. Cached so `CursorMoved` only
    /// repaints on an enter/leave or button-edge change rather than every pixel.
    hovered_pane_header: Option<(usize, bool)>,
    /// When the ⋮ pane-menu is open: the pane id that owns it. The menu shows
    /// Split V / Split H / Close pane. `None` when no pane menu is open.
    pane_menu_open: Option<usize>,
    /// Currently-highlighted row in the open pane menu (0-based, keyboard nav).
    pane_menu_sel: usize,
    /// User-saved split layouts, keyed by name. Each value is the SHAPE (the split
    /// tree, ratios, and leaf ids in session-relative DFS order) of a split at save
    /// time; restoring re-applies that shape onto the live panes (same pane count)
    /// via [`pane::Layout::reshape_from_desc`]. Empty until the first `save_layout`.
    /// In-memory for the session (not persisted to disk in this iteration).
    named_layouts: std::collections::HashMap<String, pane::LayoutDesc>,
    /// While a pane header is being dragged to rearrange: the source pane id and the
    /// pointer position at press, so a small drag threshold distinguishes a click
    /// (focus) from a drag (rearrange). `None` when no header drag is in progress.
    dragging_pane: Option<(usize, (f64, f64))>,

    // Mouse reporting state.
    /// Last known cursor cell (col, row), clamped to the grid.
    mouse_cell: (usize, usize),
    /// Last raw cursor position in physical pixels (for sub-cell side tests).
    mouse_px: (f64, f64),
    /// Button currently held (for drag reports); base id 0=L/1=M/2=R.
    held_button: Option<u8>,
    /// True while the left button drives a glassy-side text selection (i.e. a
    /// press that started while NOT in mouse-reporting mode).
    selecting: bool,
    /// Click-chain state for double/triple click detection: (cell, count, time).
    last_click: Option<((usize, usize), u32, Instant)>,
    /// URI of the OSC8 hyperlink currently under the pointer (for hover underline).
    hovered_link: Option<String>,

    /// Lazily-created OS clipboard handle (arboard). `None` until first use, and
    /// stays `None` if the platform clipboard is unavailable.
    clipboard: Option<arboard::Clipboard>,
    #[cfg(target_os = "macos")]
    pasted_images: image_paste::PastedImages,

    // Render-on-demand throttle state.
    dirty: bool,
    next_frame: Instant,
    refresh: Duration,

    // Visual-bell flash state: when set, the renderer overlays a low-alpha flash
    // tint until this instant, then we restore. Driven by the render-on-demand
    // WaitUntil timer; cleared (back to ControlFlow::Wait) once elapsed.
    bell_flash_until: Option<Instant>,
    /// Audible-bell player (lazy; holds the audio device open after the first
    /// ring). A no-op when built without the `bell-audio` feature.
    audio_bell: AudioBell,

    // Cursor blink state. `blink_on` is the current visible phase; `blink_at` is
    // when the next phase flip is due. Blinking only runs while focused and the
    // child requested a blinking cursor; otherwise we stay on `ControlFlow::Wait`
    // (0% idle) and keep the cursor solid.
    blink_on: bool,
    blink_at: Instant,
    /// Whether the focused pane's child requested a blinking, non-hidden cursor.
    /// Cached from the last render (where the term lock is already held) so
    /// `about_to_wait` — which fires on every CursorMoved/Wakeup — does not take
    /// the term lock just to decide whether to keep the blink timer running,
    /// avoiding lock contention with the PTY thread during output bursts.
    cursor_blinks: bool,

    // Tab busy-spinner state. `active_busy_until` is the active session's busy
    // deadline (the parked sessions keep their own in `Session::busy_until`).
    // `spinner_at` is when the next spinner frame is due and `spinner_frame` the
    // current glyph index. The spinner only animates while some tab is busy;
    // otherwise we never schedule a wakeup for it (preserving the 0%-idle path).
    active_busy_until: Option<Instant>,
    spinner_frame: usize,
    spinner_at: Instant,

    // Headless capture: when `GLASSY_CAPTURE` is set, render after a short delay
    // (so the shell has produced output), write a PPM, and exit.
    capture: Option<std::path::PathBuf>,
    capture_deadline: Option<Instant>,

    // Scripted-input test harness: when `GLASSY_SCRIPT` is set, a queue of parsed
    // commands drives the REAL mouse/keyboard/render handlers headlessly (one step
    // per `about_to_wait` wake), then exits. `None` on the normal interactive path,
    // so the 0%-idle invariant is untouched. See `app/script.rs`.
    script: Option<script::ScriptRunner>,

    // --- Per-frame damage tracking (drives the renderer's per-row updates). ---
    /// Force a full grid rebuild on the next frame regardless of terminal damage.
    /// Set on resize / font change / first frame, where the per-row layout or all
    /// content changes at once.
    force_full_redraw: bool,
    /// Digest of the tab-bar painter inputs the last time it was rebuilt. The tab
    /// bar overlay is otherwise re-shaped (every tab title glyph) every frame even
    /// while only a pane's cells change. When this frame's computed key matches, the
    /// renderer replays the cached tab-bar overlay instead of repainting. `None`
    /// forces a rebuild (first frame / cache invalidated).
    tab_bar_key: Option<u64>,
    /// The cursor cell (col, row) drawn last frame, so we can repaint the row it
    /// vacated (alacritty's own cursor damage covers the terminal cursor move, but
    /// glassy's blink/focus/selection overlays are not part of that damage).
    prev_cursor: Option<(usize, usize)>,
    /// Scrollback display offset rendered last frame; a change means the whole
    /// viewport scrolled and every row must be rebuilt.
    prev_display_offset: i32,
    /// Whether a text selection existed last frame. A selection spans arbitrary
    /// rows and is not part of terminal damage, so any change forces a full
    /// rebuild (selections only change during interactive drags, which are rare
    /// relative to streaming output).
    prev_has_selection: bool,
    /// Whether Power Mode's screen shake was offsetting the grid origin last
    /// frame. Shake forces a full redraw every frame it moves the origin (see
    /// `render.rs`), but the settle frame — where `shake_offset()` first snaps
    /// back to exactly `(0, 0)` — computes `shaking == false` and would skip
    /// that forced rebuild, leaving any row not independently re-dirtied that
    /// frame baked in at the previous (still-shaking) origin. Latching the
    /// prior frame's state lets that transition frame force one last full
    /// redraw too.
    was_shaking: bool,
    /// Whether the active pane was on the alternate screen last frame. Entering
    /// or leaving the alternate screen swaps the entire grid; latching the prior
    /// state lets `render()` force one full rebuild on the transition so no
    /// stale rows linger.
    was_alt_screen: bool,
    /// Consecutive transient surface acquisition errors (`Outdated`/`Timeout`/
    /// `Validation`) without a successful frame present. Capped so a
    /// persistently broken display/surface cannot spin `request_redraw()` at
    /// 100% CPU; resets to `0` on the next successful frame or external event.
    consecutive_surface_errors: u8,

    // --- Real-GUI chrome layer (immediate-mode; see src/gui.rs). ---
    /// The widget currently latched by a left-button press, carried across frames
    /// so press→release resolves on the same widget.
    gui_pressed: Option<gui::WidgetId>,
    /// The widget holding keyboard focus (Tab/arrow nav), carried across frames.
    gui_focused: Option<gui::WidgetId>,
    /// Per-widget animations (hover fades, toggle slides). The event loop stays on
    /// `ControlFlow::Poll` only while some entry here is unsettled; otherwise it
    /// parks on `Wait` (0% idle).
    gui_anims: std::collections::HashMap<gui::WidgetId, gui::Anim>,
    /// Press→release click edge captured by the MouseInput handler and consumed by
    /// the next chrome paint. Set on left-release, cleared after the GUI frame.
    gui_click_edge: bool,
    /// Double-click edge for chrome text fields: set on a left PRESS that lands
    /// close (in px + time) to the previous one, consumed by the next chrome paint
    /// (drives word-select in an editable [`gui::Ui::text_input`]).
    gui_double_click: bool,
    /// Position + time of the last left press, for chrome double-click detection.
    gui_last_press: Option<(f32, f32, Instant)>,
    /// Mouse position (physical px) at the instant `gui_click_edge` was set (i.e.
    /// at the moment of the button release). Overlay hit tests use this position
    /// instead of the current `mouse_px` so that pointer motion between the release
    /// event and the next render frame does not shift the hit-test result — the most
    /// common cause of "overlay closes immediately after opening" and
    /// "motion dismisses help" bugs.
    gui_click_pos: (f32, f32),
    /// Set when an overlay (settings / help) was opened by a gesture whose RELEASE
    /// lands OUTSIDE the overlay panel — the cog/`?` strip icons (opened on the
    /// press, released outside) and the command-palette rows (activated on a
    /// release outside the centered panel). It marks that opening release so it is
    /// NOT treated as a click-outside-the-panel dismiss: the settings-dismiss guard
    /// (`handle_mouse_input`) consumes it, and `build_help` skips its scrim-close
    /// while it is set. It is cleared exactly where the click edge is consumed (the
    /// render reset) and on every overlay close (Esc, ✕, opening another overlay),
    /// so it can never linger past the gesture that set it and swallow a later
    /// genuine dismiss. NOT set for keyboard opens (F1/Ctrl+,) or hamburger-menu
    /// rows, whose opening release never flows through a dismiss/paint that reads it.
    overlay_opened_by_press: bool,
    /// Last instant the GUI animations were stepped, for dt computation.
    gui_anim_last: Instant,

    /// xterm modifyOtherKeys level tracked from CSI > 4 ; N m sequences intercepted
    /// in the PTY byte stream. Forwarded to encode_key so modified printable keys
    /// emit the CSI 27 ; mods ; code ~ form expected by legacy-mode TUIs.
    modify_other_keys: ModifyOtherKeys,

    /// SGR-Pixel mouse reporting (DECSET 1016) state for the active session.
    /// alacritty_terminal does not model mode 1016; the PTY loop scans for the
    /// toggle and forwards it via `UserEvent::SgrPixelMouse`. When `true` AND the
    /// app has SGR mouse mode on, `report_mouse` reports pixel coordinates
    /// (relative to the pane's content origin) instead of cell col/row.
    sgr_pixel_mouse: bool,

    /// In-terminal find bar (Ctrl+Shift+F). `Some` exactly while it is open; it
    /// owns the keyboard and paints a bottom bar + match highlights. See
    /// [`search`].
    search: Option<SearchState>,
    /// Command palette (Ctrl+Shift+P). `Some` exactly while it is open; it owns
    /// the keyboard and paints a centered fuzzy action list. See [`palette`].
    palette: Option<PaletteState>,
    /// Filtered-row rects of the palette list from the last paint, for mouse
    /// hover/click hit-testing. Each is `(filtered_index, rect)`. Rebuilt every
    /// palette paint; empty when the palette is closed.
    palette_rows: Vec<(usize, gui::Rect)>,

    /// Latest OSC 9;4 progress state for the active session. `None` once
    /// `ProgressState::Remove` is received or the session exits.
    active_progress: Option<crate::image::ProgressState>,

    // --- Text-blink SGR 5/6 state -----------------------------------------------
    /// Current text-blink phase: `true` = cells visible, `false` = cells hidden.
    /// Mirrors `blink_on` for the cursor, but controls the SGR 5/6 text-blink
    /// timer (driven at the same cadence). Only active while `text_blink_active`.
    text_blink_on: bool,
    /// When the next text-blink phase flip is due. Lazily seeded the first time
    /// a `TextBlinkPresent` event is received; thereafter advanced by `BLINK_INTERVAL`.
    text_blink_at: Instant,
    /// True while the active session has blinking text (SGR 5/6 cells present).
    /// Armed by `UserEvent::TextBlinkPresent`; cleared when the grid is cleared
    /// (RIS / CSI 2J / screen erase) or the session exits.
    text_blink_active: bool,

    // --- In-app toast notifications ------------------------------------------
    /// Active toast stack (most-recent at back). Each toast fades in, stays
    /// ~4 s, then fades out. Painted by `toast.rs`.
    toasts: Vec<crate::app::toast::Toast>,

    // --- Power Mode (opt-in typing effect) -----------------------------------
    /// Particle-burst + screen-shake typing effect. Seeded from `config.power_mode`
    /// / `config.power_mode_intensity` and runtime-togglable via the command
    /// palette. Entirely dormant (no particles, no shake, no wakeups) unless a
    /// keystroke spawns a burst while enabled — so the 0%-idle invariant holds.
    /// Advanced in `about_to_wait`, painted in the render path. See [`power`].
    power: power::PowerState,

    // --- Inline file peek ----------------------------------------------------
    /// Active inline-preview card, if any. Set only by the `GLASSY_PEEK`
    /// dev hook (terminal output cannot request it); holds the file's title + a small head of its lines. Painted as a glass
    /// card near the bottom of the focused pane and dismissed by the next
    /// keystroke / Esc / click. See [`peek`](crate::app::peek).
    peek: Option<crate::app::peek::Peek>,

    // --- Confirm-close modal -------------------------------------------------
    /// When a tab/pane close is intercepted because a process is running, this
    /// holds the pending close target so the modal can proceed or cancel it.
    confirm_close: Option<ConfirmClose>,
    /// Set by the render path when the confirm-close modal's "Close" button is
    /// clicked. The actual close call is deferred to `about_to_wait` (where an
    /// `ActiveEventLoop` reference is available). Cleared after execution.
    pending_confirm_execute: bool,

    // --- Broadcast input -----------------------------------------------------
    /// When `true`, typed input (and pastes) are mirrored to EVERY pane of the
    /// active tab simultaneously, not just the focused pane — a "send to all
    /// panes" mode for driving several shells at once. Toggled by the
    /// `BroadcastInput` key action / command-palette entry; a visual indicator
    /// (the status-bar `BCAST` tag) shows while it is on. Has no effect on a
    /// single-pane tab (there is only one pane to write to). Off by default;
    /// purely additive so the 0%-idle path is untouched.
    broadcast_input: bool,

    // --- Kitty-style hints mode (Ctrl+Shift+H) -------------------------------
    /// When `Some`, the hints overlay is open: the visible grid has been scanned
    /// for URLs/paths/git-SHAs/IPs and each labelled with a home-row mnemonic.
    /// The overlay owns the keyboard while open; typing a label fires its action
    /// (open URL / copy path). Idle-safe — only `Some` while the mode is active.
    /// See [`hints`].
    hints: Option<hints::HintsState>,

    // --- Command-block folding (OSC 133 shell integration) -------------------
    /// Which command blocks of the ACTIVE pane are folded (collapsed output),
    /// keyed by absolute prompt row. Toggled by the `ToggleFold` key action /
    /// command palette. Per-pane fold state for split tabs is a follow-up; for
    /// now this tracks the focused pane's blocks.
    fold_state: command_blocks::FoldState,
    /// Active `(active_tab_id, prompts_ptr, prompt_generation)` owner for
    /// [`Self::fold_state`]. Whenever the user switches tabs/panes or a
    /// primary-screen clear (`CSI 2J`/`3J` or `ESC c`) clears `PromptTracker`
    /// and bumps its `generation`, `sync_fold_state` resets `fold_state` so
    /// stale folds never leak across panes or linger after a clear.
    fold_owner: (usize, usize, u64),

    // --- Scrollback minimap / overview strip (P2) ----------------------------
    /// Incrementally-cached downsample of the scrollback (one colour per buffer
    /// line), rebuilt only on dirty rows so the strip never re-reads the whole
    /// grid each frame (preserves the 0%-idle invariant). Empty when the minimap
    /// is disabled or no buffer exists. See [`minimap`].
    minimap_cache: minimap::MinimapCache,
    /// True while a left-drag is scrubbing the minimap strip, so subsequent
    /// `CursorMoved` events keep jumping the viewport until the button is
    /// released. Set on a left-press over the strip, cleared on release.
    minimap_dragging: bool,

    // --- Quake / dropdown mode ----------------------------------------------
    /// Runtime quake-window state, present only when `config.quake` is on. Tracks
    /// the slide animation phase + geometry so `about_to_wait` can advance the
    /// drop/retract while staying idle-safe (no wakeups once settled). `None` in
    /// normal windowed mode, so every standard path is untouched. See `quake.rs`.
    quake: Option<QuakeState>,

    // --- IME preedit (composition) -------------------------------------------
    /// In-progress IME composition (CJK / dead-key input). `Some` exactly while
    /// the IME is composing: the string is drawn as an underlined overlay at the
    /// terminal cursor and displaces nothing in the grid until `Ime::Commit`
    /// writes the finished text to the PTY. `None` when idle. See [`ime`].
    preedit: Option<ime::Preedit>,

    // --- Command / cwd history (command-palette sources) ---------------------
    /// Recently-run shell commands captured from OSC 133 `B`..`C` zones, newest
    /// last. Bounded by `config.command_history`; deduped against the immediately
    /// previous entry. The command palette offers these for re-run. Empty when
    /// capture is disabled (capacity 0) or no shell integration is present.
    cmd_history: std::collections::VecDeque<String>,
    /// Recently-visited working directories from OSC 7 reports, newest last. A
    /// directory already present is moved to the back rather than duplicated, so
    /// the most-recent unique paths win. Bounded by [`CWD_HISTORY_CAP`]. The
    /// command palette offers these to `cd` into.
    cwd_history: std::collections::VecDeque<std::path::PathBuf>,

    // --- settings-themes stream: sectioned window + custom theme + profiles ---
    /// Active left-sidebar section of the revamped settings window (index into
    /// [`gui::SettingsSection::ALL`]).
    settings_section: usize,
    /// Vertical scroll offset (px) of the active settings section's right pane.
    settings_section_scroll: f32,
    /// Vertical scroll offset (px) of the currently-open settings dropdown
    /// popup (theme / font / light-theme / dark-theme / effect), if any. Reset
    /// to 0 whenever `settings_drop` changes (see `App::set_settings_drop`) so
    /// a newly-opened list always starts scrolled to the top.
    settings_popup_scroll: f32,
    /// The working custom-theme palette being edited in the Themes section: the
    /// four specials (fg/bg/cursor/selection) followed by the 16 ANSI entries, all
    /// as `Rgb`. Seeded from the active theme when settings open; mutated by the
    /// hex editor; applied/saved on the editor's Apply / Save buttons.
    settings_custom: [alacritty_terminal::vte::ansi::Rgb; 20],
    /// Which custom-theme entry index is currently being edited (0..20), or
    /// `usize::MAX` when no swatch is selected.
    settings_custom_editing: usize,
    /// Editable hex model + drag state for the selected custom-theme color.
    settings_theme_hex: gui::TextEdit,
    settings_theme_hex_ms: gui::TextInputMouse,
    /// Cached runtime profile names (`[profile.*]` sections), refreshed when the
    /// settings window opens. Empty when the config defines no profiles.
    settings_profiles: Vec<String>,
    /// "Duplicate current settings as a new profile" name field model + its
    /// mouse drag state (Profiles section). Cleared each time settings open and
    /// after a successful create.
    settings_profile_new: gui::TextEdit,
    settings_profile_new_ms: gui::TextInputMouse,
    /// Which cached-profile index is currently being renamed in place (Profiles
    /// section), or `None` when no row is in rename mode. Drives the inline
    /// rename [`gui::TextEdit`] below. Cleared on open, on commit/cancel, and
    /// whenever a delete is armed.
    settings_profile_rename_idx: Option<usize>,
    /// Inline "rename this profile" field model + drag state (Profiles section),
    /// seeded with the profile's current name when rename mode begins.
    settings_profile_rename: gui::TextEdit,
    settings_profile_rename_ms: gui::TextInputMouse,
    /// Which cached-profile index has its Delete affordance armed (first click of
    /// the two-click confirm), or `None`. Cleared on open, on the confirming
    /// second click, and whenever a rename begins.
    settings_profile_delete_armed: Option<usize>,

    // --- settings-sections stream: Terminal / Effects / Quake / Notifications /
    // Advanced text fields -----------------------------------------------------
    /// Editable model + drag state for the Terminal section's "Hint chars"
    /// field. Seeded from `config.hints_chars` on open; normalized on commit via
    /// [`crate::config::parse::normalize_hints_chars`].
    settings_hints_chars: gui::TextEdit,
    settings_hints_chars_ms: gui::TextInputMouse,
    /// Editable model + drag state for the Terminal section's "Bold font" field
    /// (`config.font_bold`).
    settings_font_bold: gui::TextEdit,
    settings_font_bold_ms: gui::TextInputMouse,
    /// Editable model + drag state for the Terminal section's "Italic font"
    /// field (`config.font_italic`).
    settings_font_italic: gui::TextEdit,
    settings_font_italic_ms: gui::TextInputMouse,
    /// Editable model + drag state for the Terminal section's "Bold-italic
    /// font" field (`config.font_bold_italic`).
    settings_font_bold_italic: gui::TextEdit,
    settings_font_bold_italic_ms: gui::TextInputMouse,
    /// Editable model + drag state for the Terminal section's "Symbol map"
    /// field (`config.font_symbol_map`), displayed/parsed as `RANGE:Family`
    /// entries via [`crate::config::parse::parse_symbol_map`].
    settings_font_symbol_map: gui::TextEdit,
    settings_font_symbol_map_ms: gui::TextInputMouse,
    /// Editable model + drag state for the Terminal section's "Font variations"
    /// field (`config.font_variations`), parsed via
    /// [`crate::config::parse::parse_font_variations`].
    settings_font_variations: gui::TextEdit,
    settings_font_variations_ms: gui::TextInputMouse,
    /// Editable model + drag state for the Advanced section's "Status bar
    /// segments" field (`config.status_bar_segments`), parsed via
    /// [`crate::config::parse::parse_status_bar_segments`].
    settings_status_bar_segments: gui::TextEdit,
    settings_status_bar_segments_ms: gui::TextInputMouse,
    /// Editable model + drag state for the Advanced section's "Time format"
    /// field (`config.status_bar_time_format`).
    settings_status_bar_time_format: gui::TextEdit,
    settings_status_bar_time_format_ms: gui::TextInputMouse,
    /// Editable model + drag state for the Themes section's "Wallpaper theme"
    /// path field (`config.wallpaper_theme`). Committing only updates the
    /// config path; it does NOT re-run theme generation on every keystroke —
    /// use the existing "Generate theme from wallpaper" palette action (or a
    /// restart) to regenerate from the new path.
    settings_wallpaper_theme: gui::TextEdit,
    settings_wallpaper_theme_ms: gui::TextInputMouse,

    // --- Leader / multi-key chord sequences ----------------------------------
    /// Pending leader-sequence state: the chords typed so far that are a live
    /// prefix of one or more `config.key_sequences` binds, plus the deadline
    /// after which an incomplete sequence is abandoned. `None` when no leader is
    /// armed (the common case — every standard chord path runs untouched). See
    /// [`keyseq`].
    key_seq_pending: Option<keyseq::PendingSeq>,

    // --- Modifier-hold tab overlay (Cmd/Super-hold tab numbers) --------------
    /// Instant the primary modifier (⌘ on macOS, Super elsewhere) began being
    /// held with no other key pressed since. Drives the numbered tab-jump
    /// overlay: after a short dwell, each tab chip shows its 1-based number so it
    /// can be jumped to with modifier+digit. `None` when the modifier is up or a
    /// non-modifier key was pressed during the hold (which cancels the overlay).
    mod_hold_since: Option<Instant>,
    /// Keyboard copy-mode ("vi mode") state: whether it is active and the
    /// in-flight visual-selection kind. The authoritative cursor + selection
    /// live in the terminal (`Term::vi_mode_cursor` / `Term::selection`); this
    /// only mirrors the on/off + visual-kind + pending-`g` bits. See [`vi_mode`].
    vi: vi_mode::ViState,

    // --- Opacity toggle -------------------------------------------------------
    /// The opacity value before the last `ToggleOpacity` action that moved it
    /// TO 1.0. Used to restore transparency on the next toggle. `None` until the
    /// first toggle-to-opaque fires; initialised lazily from the config opacity.
    opacity_before_toggle: Option<f32>,

    // --- File drag-and-drop ---------------------------------------------------
    /// Paths queued from `WindowEvent::DroppedFile` since the last flush.
    /// winit delivers one `DroppedFile` per file in a multi-file drop with no
    /// batch-end marker, so each path is queued here and the whole batch is
    /// flushed as a single paste in `about_to_wait` by `flush_dropped_files`
    /// (see [`dragdrop`]). Always empty between drops.
    pending_drop_files: Vec<std::path::PathBuf>,
    /// True while a file is being dragged over the window (`HoveredFile`),
    /// cleared on drop (`DroppedFile`) or a cancelled drag
    /// (`HoveredFileCancelled`). Drives the drop-hover overlay painted over the
    /// focused pane's content rect. See [`dragdrop`].
    drop_hover: bool,

    // --- Status bar: w15 additions --------------------------------------------
    /// This machine's hostname (`uname(2)` nodename), read once at startup for
    /// `StatusBarSegment::Hostname`. `None` if the kernel call fails or the
    /// nodename isn't valid UTF-8 — the segment simply renders nothing then.
    hostname: Option<String>,
    /// Custom status-bar segments pushed via `glassy @ set-segment`/
    /// `clear-segment` (Phase 1 plugin surface, see `docs/plugins.md`).
    /// Bounded to [`MAX_CUSTOM_SEGMENTS`] entries by
    /// [`upsert_custom_segment`]. Rendered by `App::paint_status_bar` wherever
    /// `StatusBarSegment::Custom` appears in `status_bar_segments`, or
    /// appended at the end of the left side if it doesn't.
    custom_segments: Vec<CustomSegment>,
}

/// Direction + progress of the quake window's slide animation.
///
/// `progress` runs 0.0 (fully hidden, parked above the top edge) → 1.0 (fully
/// shown, flush with the top edge). It is advanced by `about_to_wait` only while
/// `animating`, and the window's vertical position is derived from it each frame.
/// `Copy` so a snapshot can be taken across the `&mut self` borrow when calling
/// `&self` positioning helpers.
#[derive(Clone, Copy)]
pub(crate) struct QuakeState {
    /// Whether the window is logically shown (sliding toward / resting at 1.0) or
    /// hidden (sliding toward / resting at 0.0).
    pub shown: bool,
    /// Current slide progress in [0, 1]. 0 = parked above the screen, 1 = dropped.
    pub progress: f32,
    /// True while the slide is in flight (drives `ControlFlow::Poll`); cleared when
    /// `progress` reaches its target so the loop returns to `Wait` (0% idle).
    pub animating: bool,
    /// Last instant the slide was stepped, for dt computation.
    pub last_step: Instant,
    /// Cached full window height in physical px (monitor height × `quake_height`),
    /// so each animation frame can offset the window without re-querying the
    /// monitor. Recomputed on show and on scale/monitor changes.
    pub window_h: i32,
    /// Cached monitor top-left in physical px, so the slide offsets from the right
    /// origin on a multi-monitor desktop.
    pub origin: (i32, i32),
    /// Cached monitor width in physical px (the window spans it fully).
    pub monitor_w: i32,
}

/// Pending close that is waiting for user confirmation.
#[derive(Debug, Clone)]
pub(crate) enum ConfirmClose {
    /// Close the active tab (and the whole window if it's the last one).
    ActiveTab,
    /// Close the active split pane (the focused leaf).
    ActivePane,
}

#[cfg(test)]
mod tests;
