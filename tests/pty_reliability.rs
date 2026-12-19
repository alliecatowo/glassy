//! Production-path synthetic PTY & terminal reliability harness.
//!
//! Exercises the real `glassy::pty::Pty`, `run_loop`, `alacritty_terminal::Term`,
//! `glassy::input`, `glassy::text`, `glassy::config`, and headless `wgpu` paths
//! using strictly isolated temporary `HOME` / `ZDOTDIR` / `XDG_*` directories and
//! synthetic input only. Never touches the real user's shell history, keyboard,
//! clipboard, profiles, or personal data, and never opens a GUI window.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::tty::Shell;
use alacritty_terminal::vte::ansi::CursorShape;
use winit::dpi::PhysicalSize;
use winit::keyboard::{Key, ModifiersState, NamedKey, SmolStr};

use glassy::app::{
    ActiveOverlay, App, CommandBlocksMode, ImeCommitRoute, ImePreeditRoute, MAC_MENU_SHORTCUTS,
    MenuRoute, OverlayEditAction, OverlayTextTarget, apply_overlay_edit_action, build_grapheme,
    cancel_ime_on_escape, cancel_preedit, chord_from_event, collect_display_row,
    command_blocks_chrome_enabled, on_preedit, route_ime_commit, route_ime_preedit,
    route_menu_action, route_menu_cut, scan_plain_links, selection_to_html,
};
use glassy::config::keymap::{default_keymap, parse_chord};
use glassy::config::{KeyAction, Platform, parse_settings_str};
use glassy::gui::{ClipReq, TextEdit, apply_text_action, map_text_key_with_mods};
use glassy::input::{
    KittyFlags, MacosOptionAsAlt, ModifyOtherKeys, OptionKeyContext, encode_key_parts,
    encode_key_parts_with_option,
};
use glassy::pty::scan::{
    clears_screen, scan_has_blink_sgr, scan_modify_other_keys, scan_sgr_pixel_1016, scan_sync_2026,
    scan_sync_2026_state,
};
use glassy::pty::{
    EventProxy, PaneInfo, Pty, ScrollbackBackgroundPolicy, UserEvent,
    apply_scrollback_background_policy, build_window_size, macos_utf8_locale_fallback,
    sanitize_bracketed_paste, terminfo_available_in,
};
use glassy::text::Text;

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

/// RAII isolated temp environment for a synthetic PTY test.
/// Never reads or writes the real user's `$HOME`, profiles, or shell history.
struct IsolatedEnv {
    root: PathBuf,
    home: PathBuf,
}

impl IsolatedEnv {
    fn new(tag: &str) -> Self {
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "glassy-pty-rel-{tag}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("create isolated HOME");
        for sub in ["cfg", "data", "state", "cache"] {
            std::fs::create_dir_all(root.join(sub)).expect("create isolated XDG dir");
        }
        Self { root, home }
    }

    fn base_env(&self) -> HashMap<String, String> {
        let mut env = HashMap::new();
        env.insert("HOME".into(), self.home.display().to_string());
        env.insert("ZDOTDIR".into(), self.home.display().to_string());
        env.insert(
            "XDG_CONFIG_HOME".into(),
            self.root.join("cfg").display().to_string(),
        );
        env.insert(
            "XDG_DATA_HOME".into(),
            self.root.join("data").display().to_string(),
        );
        env.insert(
            "XDG_STATE_HOME".into(),
            self.root.join("state").display().to_string(),
        );
        env.insert(
            "XDG_CACHE_HOME".into(),
            self.root.join("cache").display().to_string(),
        );
        env.insert("HISTFILE".into(), "/dev/null".into());
        env.insert("HISTSIZE".into(), "0".into());
        env.insert("SAVEHIST".into(), "0".into());
        env.insert("INPUTRC".into(), "/dev/null".into());
        env.insert("ENV".into(), "/dev/null".into());
        env.insert("BASH_ENV".into(), "/dev/null".into());
        env.insert("PS1".into(), "$ ".into());
        env.insert("PROMPT".into(), "$ ".into());
        env
    }
}

impl Drop for IsolatedEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Production-path PTY test harness backed by `EventProxy::from_sender`.
struct SyntheticPty {
    pty: Pty,
    rx: Receiver<UserEvent>,
    events: Vec<UserEvent>,
    modify_other_keys: ModifyOtherKeys,
    sgr_pixel_mouse: bool,
    exited: bool,
}

impl SyntheticPty {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        env: &IsolatedEnv,
        program: &str,
        args: &[&str],
        cols: usize,
        rows: usize,
        scrollback: usize,
        word_separator: &str,
        cwd: Option<PathBuf>,
        overrides: HashMap<String, String>,
    ) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        let mut child_env = env.base_env();
        child_env.extend(overrides);
        let shell = Shell::new(
            program.to_string(),
            args.iter().map(|s| s.to_string()).collect(),
        );
        let pty = Pty::spawn_with_proxy(
            EventProxy::from_sender(tx, id),
            cols,
            rows,
            10,
            20,
            Some(shell),
            cwd.or_else(|| Some(env.home.clone())),
            scrollback,
            word_separator,
            CursorShape::Block,
            false,
            child_env,
        )
        .expect("spawn synthetic PTY");
        Self {
            pty,
            rx,
            events: Vec::new(),
            modify_other_keys: ModifyOtherKeys::Reset,
            sgr_pixel_mouse: false,
            exited: false,
        }
    }

    /// Handle one `UserEvent` identically to `app::user_event::handle` for
    /// PTY-level protocol replies (`PtyWrite`, `ModifyOtherKeys`, `SgrPixelMouse`,
    /// `ChildExit`).
    fn process_event(&mut self, ev: UserEvent) {
        match &ev {
            UserEvent::PtyWrite(_, text) => {
                self.pty.write(text.clone().into_bytes());
            }
            UserEvent::ModifyOtherKeys(_, level) => {
                self.modify_other_keys = *level;
            }
            UserEvent::SgrPixelMouse(_, on) => {
                self.sgr_pixel_mouse = *on;
            }
            UserEvent::ChildExit(_) => {
                self.exited = true;
            }
            _ => {}
        }
        self.events.push(ev);
    }

    fn pump_for(&mut self, dur: Duration) {
        let deadline = Instant::now() + dur;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            match self.rx.recv_timeout(rem.min(Duration::from_millis(25))) {
                Ok(ev) => self.process_event(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn drain_nonblocking(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            self.process_event(ev);
        }
    }

    fn visible_lines(&self) -> Vec<String> {
        let term = self.pty.term.lock();
        let grid = term.grid();
        let rows = grid.screen_lines();
        let cols = grid.columns();
        let disp = grid.display_offset() as i32;
        let mut out = Vec::with_capacity(rows);
        for r in 0..rows {
            let line = Line(r as i32 - disp);
            let mut s = String::with_capacity(cols);
            for c in 0..cols {
                let cell = &grid[Point::new(line, Column(c))];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                s.push(cell.c);
                if let Some(zw) = cell.zerowidth() {
                    for &z in zw {
                        s.push(z);
                    }
                }
            }
            out.push(s.trim_end().to_string());
        }
        out
    }

    fn screen_text(&self) -> String {
        self.visible_lines().join("\n")
    }

    fn wait_for_text(&mut self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            self.drain_nonblocking();
            if self.screen_text().contains(needle) {
                return true;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            match self.rx.recv_timeout(rem.min(Duration::from_millis(20))) {
                Ok(ev) => self.process_event(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return self.screen_text().contains(needle);
                }
            }
        }
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !self.exited {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            match self.rx.recv_timeout(rem.min(Duration::from_millis(20))) {
                Ok(ev) => self.process_event(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.exited
    }

    fn wait_until(&mut self, timeout: Duration, mut pred: impl FnMut(&Self) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            self.drain_nonblocking();
            if pred(self) {
                return true;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            match self.rx.recv_timeout(rem.min(Duration::from_millis(20))) {
                Ok(ev) => self.process_event(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return pred(self),
            }
        }
    }

    fn send_line(&self, line: &str) {
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\r');
        self.pty.write(bytes);
    }

    fn kitty_flags(&self) -> KittyFlags {
        let mode = *self.pty.term.lock().mode();
        KittyFlags {
            disambiguate: mode.contains(TermMode::DISAMBIGUATE_ESC_CODES),
            report_event_types: mode.contains(TermMode::REPORT_EVENT_TYPES),
            report_alternate_keys: mode.contains(TermMode::REPORT_ALTERNATE_KEYS),
            report_all_keys_as_esc: mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC),
            report_associated_text: mode.contains(TermMode::REPORT_ASSOCIATED_TEXT),
        }
    }

    fn send_key(
        &self,
        logical_key: &Key,
        text: Option<&str>,
        pressed: bool,
        mods: ModifiersState,
    ) -> Option<Vec<u8>> {
        let mode = *self.pty.term.lock().mode();
        let kitty = self.kitty_flags();
        let app_cursor = mode.contains(TermMode::APP_CURSOR);
        let bytes = encode_key_parts(
            logical_key,
            text,
            pressed,
            false,
            mods,
            kitty,
            app_cursor,
            self.modify_other_keys,
        );
        if let Some(ref b) = bytes {
            self.pty.write(b.clone());
        }
        bytes
    }
}

impl Drop for SyntheticPty {
    fn drop(&mut self) {
        self.pty.shutdown();
    }
}

// =============================================================================
// 1. STARTUP RELIABILITY
// =============================================================================

#[test]
fn startup_spawns_isolated_shell_with_expected_env_and_clean_exit() {
    let env = IsolatedEnv::new("startup-env");
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &[],
        200,
        24,
        1000,
        "",
        None,
        HashMap::new(),
    );

    sess.send_line(
        "printf 'ENV_%s=%s\\nENV_%s=%s\\nENV_%s=%s\\nENV_%s=%s\\n' HOME \"$HOME\" COLORTERM \"$COLORTERM\" TERM_PROGRAM \"$TERM_PROGRAM\" TERM_PROGRAM_VERSION \"$TERM_PROGRAM_VERSION\"",
    );
    let expected_home = format!("ENV_HOME={}", env.home.display());
    let expected_ver = format!("ENV_TERM_PROGRAM_VERSION={}", env!("CARGO_PKG_VERSION"));
    assert!(
        sess.wait_for_text(&expected_ver, Duration::from_secs(5)),
        "expected startup env output, got:\n{}",
        sess.screen_text()
    );
    let screen = sess.screen_text();
    assert!(
        screen.contains(&expected_home),
        "missing {expected_home} in:\n{screen}"
    );
    assert!(
        screen.contains("ENV_COLORTERM=truecolor"),
        "missing COLORTERM in:\n{screen}"
    );
    assert!(
        screen.contains("ENV_TERM_PROGRAM=glassy"),
        "missing TERM_PROGRAM in:\n{screen}"
    );

    // Verify macOS libproc PaneInfo / shell_comm reads work on the live shell PID.
    let info = PaneInfo::read(sess.pty.shell_pid);
    assert!(
        info.cwd.is_some(),
        "PaneInfo::read should resolve live shell cwd on macOS"
    );
    assert!(
        sess.pty
            .shell_comm
            .as_deref()
            .is_some_and(|s| !s.is_empty()),
        "shell_comm should be populated at spawn"
    );

    sess.send_line("exit 0");
    assert!(
        sess.wait_for_exit(Duration::from_secs(5)),
        "shell exit should emit UserEvent::ChildExit"
    );
}

#[test]
fn startup_detects_compiled_macos_hex_terminfo_in_isolated_dir() {
    let env = IsolatedEnv::new("terminfo");
    let ti_dir = env.root.join("terminfo");
    std::fs::create_dir_all(&ti_dir).unwrap();

    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("terminfo/glassy.terminfo");
    let status = Command::new("tic")
        .arg("-x")
        .arg("-o")
        .arg(&ti_dir)
        .arg(&src)
        .status()
        .expect("run tic -x");
    assert!(status.success(), "tic -x should compile glassy.terminfo");

    // macOS/BSD writes hex subdir `67/glassy-256color`; Linux writes `g/glassy-256color`.
    assert!(
        ti_dir.join("67/glassy-256color").exists() || ti_dir.join("g/glassy-256color").exists(),
        "expected compiled terminfo entry in {}",
        ti_dir.display()
    );
    assert!(terminfo_available_in(
        "glassy-256color",
        Some(ti_dir.to_str().unwrap()),
        None,
        None,
        &[],
    ));
    assert!(!terminfo_available_in(
        "",
        Some(ti_dir.to_str().unwrap()),
        None,
        None,
        &[]
    ));

    // Spawn a real PTY pointing TERMINFO at our isolated dir and verify TERM=glassy-256color.
    let mut overrides = HashMap::new();
    overrides.insert("TERMINFO".into(), ti_dir.display().to_string());
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", "printf 'TERM_IS=%s\\n' \"$TERM\""],
        80,
        24,
        200,
        "",
        None,
        overrides,
    );
    assert!(
        sess.wait_for_text("TERM_IS=glassy-256color", Duration::from_secs(5)),
        "expected TERM=glassy-256color when compiled terminfo exists, got:\n{}",
        sess.screen_text()
    );
    assert!(sess.wait_for_exit(Duration::from_secs(5)));
}

#[test]
fn startup_macos_launchd_utf8_locale_fallback() {
    // Pure helper checks across unset / fallback / explicit user locale cases.
    assert_eq!(
        macos_utf8_locale_fallback(|_| None, true),
        Some(("LANG", "en_US.UTF-8"))
    );
    assert_eq!(
        macos_utf8_locale_fallback(|_| None, false),
        Some(("LC_CTYPE", "UTF-8"))
    );
    assert_eq!(
        macos_utf8_locale_fallback(|k| (k == "LANG").then(|| "C".into()), true),
        None,
        "explicit LANG=C must be respected"
    );

    // Live PTY simulation of macOS Finder/launchd launch where LANG/LC_CTYPE/LC_ALL are empty.
    #[cfg(target_os = "macos")]
    {
        let env = IsolatedEnv::new("locale-fallback");
        let mut overrides = HashMap::new();
        overrides.insert("LC_ALL".into(), String::new());
        overrides.insert("LC_CTYPE".into(), String::new());
        overrides.insert("LANG".into(), String::new());
        let mut sess = SyntheticPty::spawn(
            &env,
            "/bin/sh",
            &[
                "-c",
                "printf 'LOCALE=%s|%s|%s\\n' \"$LANG\" \"$LC_CTYPE\" \"$(locale charmap)\"",
            ],
            80,
            24,
            200,
            "",
            None,
            overrides,
        );
        assert!(
            sess.wait_for_text("UTF-8", Duration::from_secs(5)),
            "launchd-style empty locale should fall back to UTF-8 on macOS, got:\n{}",
            sess.screen_text()
        );
        assert!(sess.wait_for_exit(Duration::from_secs(5)));
    }
}

#[test]
fn startup_detects_child_exit_even_with_background_job_holding_slave_pty() {
    let env = IsolatedEnv::new("bg-exit");
    // Background `sleep 30` inherits the slave PTY fd; without SIGCHLD/EventedPty
    // handling the master fd never hits EOF and the tab would hang for 30 seconds.
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", "printf 'BYE_WITH_BG_JOB\\n'; sleep 30 & exit 0"],
        80,
        24,
        200,
        "",
        None,
        HashMap::new(),
    );

    let start = Instant::now();
    assert!(
        sess.wait_for_exit(Duration::from_secs(4)),
        "child exit must be detected via SIGCHLD even while a background job holds the slave PTY"
    );
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "exit detection took too long: {:?}",
        start.elapsed()
    );
    sess.drain_nonblocking();
    assert!(
        sess.screen_text().contains("BYE_WITH_BG_JOB"),
        "final buffered output before exit must be drained, got:\n{}",
        sess.screen_text()
    );
}

#[test]
fn startup_cli_flags_version_help_and_invalid_flag_headless() {
    let env = IsolatedEnv::new("cli-flags");
    let bin = env!("CARGO_BIN_EXE_glassy");

    let run = |args: &[&str]| {
        let mut cmd = Command::new(bin);
        cmd.args(args);
        cmd.env("HOME", &env.home);
        cmd.env("XDG_CONFIG_HOME", env.root.join("cfg"));
        cmd.env("XDG_DATA_HOME", env.root.join("data"));
        cmd.env("XDG_STATE_HOME", env.root.join("state"));
        cmd.env("XDG_CACHE_HOME", env.root.join("cache"));
        cmd.output().expect("execute glassy CLI")
    };

    let ver = run(&["--version"]);
    assert!(ver.status.success(), "--version must exit 0");
    let ver_out = String::from_utf8_lossy(&ver.stdout);
    assert!(
        ver_out.contains(env!("CARGO_PKG_VERSION")),
        "--version output '{ver_out}' should contain {}",
        env!("CARGO_PKG_VERSION")
    );

    let help = run(&["--help"]);
    assert!(help.status.success(), "--help must exit 0");
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_out.contains("Usage:")
            || help_out.contains("USAGE")
            || help_out.contains("--font-size"),
        "--help should document CLI flags, got: {help_out}"
    );

    let bad = run(&["--definitely-not-a-real-glassy-flag"]);
    assert!(!bad.status.success(), "unknown CLI flag must fail closed");
}

#[test]
fn startup_concurrent_pty_spawns_are_race_free_on_macos() {
    // Regression test for macOS `libc::openpty` static `ptsname()` / CLOEXEC race
    // (surfaced as `os error -6` / ENXIO before `PTY_SPAWN_LOCK` serialized `tty::new`).
    let handles: Vec<_> = (0..6)
        .map(|i| {
            std::thread::spawn(move || {
                let env = IsolatedEnv::new(&format!("conc-{i}"));
                let mut sess = SyntheticPty::spawn(
                    &env,
                    "/bin/sh",
                    &["-c", &format!("printf 'CONC_OK_{i}\\n'")],
                    80,
                    24,
                    100,
                    "",
                    None,
                    HashMap::new(),
                );
                assert!(sess.wait_for_text(&format!("CONC_OK_{i}"), Duration::from_secs(5)));
                assert!(sess.wait_for_exit(Duration::from_secs(5)));
            })
        })
        .collect();
    for h in handles {
        h.join().expect("concurrent PTY spawn thread panicked");
    }
}

#[test]
fn startup_retina_chrome_inset_and_grid_for_math() {
    let size = PhysicalSize::new(2000, 1200);
    #[cfg(target_os = "macos")]
    {
        assert_eq!(App::chrome_top_inset_for(false, 1.0), 28.0);
        assert_eq!(App::chrome_top_inset_for(false, 2.0), 56.0);
        assert_eq!(App::chrome_left_inset_for(false, 2.0), 156.0);
        // Native OS titlebar lives outside the content view: inset must be 0.
        assert_eq!(App::chrome_top_inset_for(true, 2.0), 0.0);
        assert_eq!(App::chrome_left_inset_for(true, 2.0), 0.0);

        // 2x Retina window: 2000x1200 physical px, cell 16x32, pad_x=16, pad_y=16.
        // With the correct 56px inset: floor((1200 - 16 - 56) / 32) = 35 rows.
        // With the old buggy 1.0x fallback (28px): floor((1200 - 16 - 28) / 32) = 36 rows (clipped!).
        let (_, rows_2x) = App::grid_for(
            size,
            16.0,
            32.0,
            16.0,
            16.0,
            false,
            App::chrome_top_inset_for(false, 2.0),
        );
        let (_, rows_1x_bug) = App::grid_for(
            size,
            16.0,
            32.0,
            16.0,
            16.0,
            false,
            App::chrome_top_inset_for(false, 1.0),
        );
        assert_eq!(rows_2x, 35);
        assert_eq!(rows_1x_bug, 36);
        assert!(rows_2x < rows_1x_bug);
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert_eq!(App::chrome_top_inset_for(false, 2.0), 0.0);
        assert_eq!(App::chrome_left_inset_for(false, 2.0), 0.0);
        let (cols, rows) = App::grid_for(size, 16.0, 32.0, 16.0, 16.0, false, 0.0);
        assert_eq!((cols, rows), (124, 37));
    }
}

// =============================================================================
// 2. KEY ENCODING & KEYBINDING RELIABILITY
// =============================================================================

#[test]
fn key_encoding_live_pty_roundtrip_legacy_and_control_bytes() {
    let env = IsolatedEnv::new("key-roundtrip");

    struct KeyCase<'a> {
        key: Key,
        text: Option<&'a str>,
        mods: ModifiersState,
        app_cursor: bool,
        expected: &'a [u8],
    }

    // Encode a representative legacy + modified + control matrix via production `encode_key_parts`.
    let cases = [
        KeyCase {
            key: Key::Named(NamedKey::Space),
            text: Some(" "),
            mods: ModifiersState::CONTROL,
            app_cursor: false,
            expected: b"\x00",
        },
        KeyCase {
            key: Key::Character(SmolStr::new("/")),
            text: Some("/"),
            mods: ModifiersState::CONTROL,
            app_cursor: false,
            expected: b"\x1f",
        },
        KeyCase {
            key: Key::Character(SmolStr::new("6")),
            text: Some("6"),
            mods: ModifiersState::CONTROL,
            app_cursor: false,
            expected: b"\x1e",
        },
        KeyCase {
            key: Key::Named(NamedKey::Enter),
            text: None,
            mods: ModifiersState::SHIFT,
            app_cursor: false,
            expected: b"\x1b[27;2;13~",
        },
        KeyCase {
            key: Key::Named(NamedKey::ArrowLeft),
            text: None,
            mods: ModifiersState::ALT,
            app_cursor: false,
            expected: b"\x1bb",
        },
        KeyCase {
            key: Key::Named(NamedKey::ArrowLeft),
            text: None,
            mods: ModifiersState::SUPER,
            app_cursor: false,
            expected: b"\x01",
        },
        KeyCase {
            key: Key::Named(NamedKey::ArrowLeft),
            text: None,
            mods: ModifiersState::SHIFT,
            app_cursor: false,
            expected: b"\x1b[1;2D",
        },
        KeyCase {
            key: Key::Named(NamedKey::Delete),
            text: None,
            mods: ModifiersState::SHIFT,
            app_cursor: false,
            expected: b"\x1b[3;2~",
        },
        KeyCase {
            key: Key::Named(NamedKey::F1),
            text: None,
            mods: ModifiersState::CONTROL,
            app_cursor: false,
            expected: b"\x1b[1;5P",
        },
        KeyCase {
            key: Key::Named(NamedKey::F5),
            text: None,
            mods: ModifiersState::SHIFT,
            app_cursor: false,
            expected: b"\x1b[15;2~",
        },
        KeyCase {
            key: Key::Named(NamedKey::ArrowUp),
            text: None,
            mods: ModifiersState::empty(),
            app_cursor: true,
            expected: b"\x1bOA",
        },
        KeyCase {
            key: Key::Named(NamedKey::ArrowUp),
            text: None,
            mods: ModifiersState::empty(),
            app_cursor: false,
            expected: b"\x1b[A",
        },
    ];

    let mut payload = Vec::new();
    for c in &cases {
        let got = encode_key_parts(
            &c.key,
            c.text,
            true,
            false,
            c.mods,
            KittyFlags::default(),
            c.app_cursor,
            ModifyOtherKeys::Reset,
        )
        .expect("key should encode");
        assert_eq!(
            got.as_slice(),
            c.expected,
            "mismatch for key {:?} mods {:?}",
            c.key,
            c.mods
        );
        payload.extend_from_slice(&got);
    }

    // Round-trip those exact encoded bytes through a live raw-mode PTY child and
    // verify the hex dump matches byte-for-byte.
    let expected_hex: String = payload.iter().map(|b| format!("{b:02x}")).collect();
    let script = format!(
        "stty raw -echo; printf 'READY\\n'; dd bs=1 count={} 2>/dev/null | od -An -tx1 | tr -d ' \\n'; printf '\\nDONE\\n'",
        payload.len()
    );
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", &script],
        120,
        24,
        200,
        "",
        None,
        HashMap::new(),
    );
    assert!(sess.wait_for_text("READY", Duration::from_secs(5)));
    sess.pty.write(payload);
    assert!(
        sess.wait_for_text("DONE", Duration::from_secs(5)),
        "timed out waiting for raw PTY echo:\n{}",
        sess.screen_text()
    );
    let compact: String = sess
        .screen_text()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    assert!(
        compact.contains(&expected_hex),
        "live PTY received wrong key bytes!\nexpected: {expected_hex}\nscreen: {}",
        sess.screen_text()
    );
}

#[test]
fn key_encoding_live_kitty_protocol_negotiation_alt_and_release() {
    let env = IsolatedEnv::new("kitty-proto");
    // Child queries kitty progressive enhancement (`CSI ? u`), waits for the
    // automatic PtyWrite reply (`\x1b[?0u`), then enables Level 1+2 (`CSI > 3 u`)
    // and modifyOtherKeys (`CSI > 4 ; 2 m`).
    let script = r#"
stty raw -echo
printf '\033[?u'
reply=$(dd bs=1 count=5 2>/dev/null)
printf 'KITTY_REPLY:%s\r\n' "$(printf '%s' "$reply" | od -An -tx1 | tr -d ' \n')"
printf '\033[>3u\033[>4;2mKITTY_ACTIVE\r\n'
sleep 5
"#;
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", script],
        80,
        24,
        200,
        "",
        None,
        HashMap::new(),
    );

    // `\x1b[?0u` in hex is `1b5b3f3075`.
    assert!(
        sess.wait_for_text("KITTY_REPLY:1b5b3f3075", Duration::from_secs(5)),
        "expected CSI ? u query reply \\x1b[?0u, got:\n{}",
        sess.screen_text()
    );
    assert!(sess.wait_for_text("KITTY_ACTIVE", Duration::from_secs(5)));
    assert!(sess.wait_until(Duration::from_secs(2), |s| {
        let k = s.kitty_flags();
        k.disambiguate && k.report_event_types && s.modify_other_keys == ModifyOtherKeys::EnableAll
    }));

    // Verify Kitty Level 1 Alt/Super/Ctrl+Shift + Level 2 release with `text = None` (real winit).
    assert_eq!(
        sess.send_key(
            &Key::Character(SmolStr::new("a")),
            Some("a"),
            true,
            ModifiersState::ALT,
        )
        .as_deref(),
        Some(b"\x1b[97;3u".as_slice())
    );
    assert_eq!(
        sess.send_key(
            &Key::Character(SmolStr::new("k")),
            Some("k"),
            true,
            ModifiersState::SUPER,
        )
        .as_deref(),
        Some(b"\x1b[107;9u".as_slice())
    );
    assert_eq!(
        sess.send_key(
            &Key::Character(SmolStr::new("A")),
            Some("A"),
            true,
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        )
        .as_deref(),
        Some(b"\x1b[97;6u".as_slice())
    );
    // Real winit sets `text = None` on key release while keeping `Key::Character("a")`.
    assert_eq!(
        sess.send_key(
            &Key::Character(SmolStr::new("a")),
            None,
            false,
            ModifiersState::empty(),
        )
        .as_deref(),
        Some(b"\x1b[97;1:3u".as_slice())
    );
}

#[test]
fn key_encoding_macos_arrow_keybindings_match_runtime_events() {
    let mac = default_keymap(Platform::Mac);
    let checks = [
        (
            NamedKey::ArrowLeft,
            ModifiersState::SUPER,
            KeyAction::FocusPaneLeft,
        ),
        (
            NamedKey::ArrowRight,
            ModifiersState::SUPER,
            KeyAction::FocusPaneRight,
        ),
        (
            NamedKey::ArrowUp,
            ModifiersState::SUPER,
            KeyAction::FocusPaneUp,
        ),
        (
            NamedKey::ArrowDown,
            ModifiersState::SUPER,
            KeyAction::FocusPaneDown,
        ),
        (
            NamedKey::ArrowUp,
            ModifiersState::SUPER | ModifiersState::SHIFT,
            KeyAction::JumpPrevPrompt,
        ),
        (
            NamedKey::ArrowDown,
            ModifiersState::SUPER | ModifiersState::SHIFT,
            KeyAction::JumpNextPrompt,
        ),
    ];
    for (named, mods, expected) in checks {
        let chord = chord_from_event(&Key::Named(named), mods).expect("chord");
        assert_eq!(
            mac.get(&chord),
            Some(&expected),
            "runtime winit chord {chord:?} must resolve to {expected:?}"
        );
    }

    // Aliases in config files canonicalize to the exact same chords.
    assert_eq!(
        parse_chord("cmd+left").unwrap(),
        parse_chord("cmd+arrowleft").unwrap()
    );
    assert_eq!(
        parse_chord("cmd+esc").unwrap(),
        parse_chord("cmd+escape").unwrap()
    );
    assert_eq!(
        parse_chord("cmd+return").unwrap(),
        parse_chord("cmd+enter").unwrap()
    );
    assert_eq!(
        parse_chord("shift+pgup").unwrap(),
        parse_chord("shift+pageup").unwrap()
    );
    assert_eq!(
        parse_chord("shift+pgdn").unwrap(),
        parse_chord("shift+pagedown").unwrap()
    );
    assert_eq!(
        parse_chord("cmd+del").unwrap(),
        parse_chord("cmd+delete").unwrap()
    );
}

#[test]
fn key_encoding_bracketed_paste_sanitizes_csi_osc_and_c1_over_live_pty() {
    let hostile =
        "hello\x1b[201~evil\u{009b}201~c1\x1b[31mred\x1b]0;title\x07\x03café 日本語 🏳️‍⚧️\t\n";
    let clean = sanitize_bracketed_paste(hostile);
    assert_eq!(clean, "helloevilc1redcafé 日本語 🏳️‍⚧️\t\n");
    assert!(!clean.contains('\x1b'));
    assert!(!clean.contains('\u{009b}'));
    assert!(!clean.contains('\x03'));

    // Also verify end-to-end through `Pty::paste(..., true)` into a live raw-mode PTY.
    let env = IsolatedEnv::new("paste");
    let expected_wire = format!("\x1b[200~{clean}\x1b[201~");
    let script = format!(
        "stty raw -echo; printf 'PASTE_READY\\n'; dd bs=1 count={} 2>/dev/null | od -An -tx1 | tr -d ' \\n'; printf '\\nPASTE_DONE\\n'",
        expected_wire.len()
    );
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", &script],
        120,
        24,
        200,
        "",
        None,
        HashMap::new(),
    );
    assert!(sess.wait_for_text("PASTE_READY", Duration::from_secs(5)));
    sess.pty.paste(hostile, true);
    assert!(sess.wait_for_text("PASTE_DONE", Duration::from_secs(5)));
    let expected_hex: String = expected_wire.bytes().map(|b| format!("{b:02x}")).collect();
    let compact: String = sess
        .screen_text()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    assert!(
        compact.contains(&expected_hex),
        "live bracketed paste mismatch!\nexpected: {expected_hex}\nscreen:\n{}",
        sess.screen_text()
    );
}

// =============================================================================
// 3. SELECTION RELIABILITY
// =============================================================================

#[test]
fn selection_live_pty_simple_semantic_lines_block_wrapped_wide_and_scrolled() {
    let env = IsolatedEnv::new("selection");
    let long_word = "WRAPSTART_0123456789_ABCDEFGHIJ_KLMNOPQRST_WRAPEND";
    // Run non-interactively via `-c` so command echo never collides with output rows.
    let script = format!(
        "i=1; while [ $i -le 15 ]; do printf 'HIST-%02d\\n' $i; i=$((i+1)); done; \
         printf '%s\\nfoo:bar/baz\\n日本語テスト\\nSee https://example.com/path).\\nSEL_READY\\n' '{long_word}'; \
         sleep 5"
    );
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", &script],
        40,
        12,
        200,
        ":/",
        None,
        HashMap::new(),
    );

    assert!(
        sess.wait_for_text("SEL_READY", Duration::from_secs(5)),
        "selection fixture output missing:\n{}",
        sess.screen_text()
    );

    // Locate rows on the live Term and exercise Simple, Semantic, Lines, Block, and scrolled selection.
    let mut term = sess.pty.term.lock();
    let rows = term.grid().screen_lines();
    let find_row = |needle: &str, t: &alacritty_terminal::Term<EventProxy>| -> usize {
        let g = t.grid();
        for r in 0..rows {
            let mut line = String::new();
            for c in 0..g.columns() {
                let cell = &g[Point::new(Line(r as i32), Column(c))];
                if !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    line.push(cell.c);
                }
            }
            if line.contains(needle) {
                return r;
            }
        }
        panic!("row containing '{needle}' not found");
    };

    // 1) Soft-wrapped line joins without a spurious newline.
    let wrap_row = find_row("WRAPSTART_", &term);
    let mut sel = Selection::new(
        SelectionType::Simple,
        Point::new(Line(wrap_row as i32), Column(0)),
        Side::Left,
    );
    sel.update(
        Point::new(Line((wrap_row + 1) as i32), Column(15)),
        Side::Right,
    );
    term.selection = Some(sel);
    let wrapped_selected = term.selection_to_string().unwrap_or_default();
    assert!(
        wrapped_selected.contains(long_word),
        "soft-wrapped selection must join WRAPLINE without breaking '{long_word}', got: {wrapped_selected:?}"
    );

    // 2) Semantic selection respects custom word_separator `:/`.
    let word_row = find_row("foo:bar/baz", &term);
    term.selection = Some(Selection::new(
        SelectionType::Semantic,
        Point::new(Line(word_row as i32), Column(5)), // inside "bar"
        Side::Left,
    ));
    assert_eq!(term.selection_to_string().as_deref(), Some("bar"));

    // 3) Wide CJK selection returns intact UTF-8 with no spacer artifacts.
    let cjk_row = find_row("日本語テスト", &term);
    term.selection = Some(Selection::new(
        SelectionType::Lines,
        Point::new(Line(cjk_row as i32), Column(0)),
        Side::Left,
    ));
    assert_eq!(
        term.selection_to_string().as_deref().map(str::trim),
        Some("日本語テスト")
    );

    // 4) Block (rectangular) selection across two lines.
    let mut bsel = Selection::new(
        SelectionType::Block,
        Point::new(Line(word_row as i32), Column(0)),
        Side::Left,
    );
    bsel.update(Point::new(Line(cjk_row as i32), Column(2)), Side::Right);
    term.selection = Some(bsel);
    let block_text = term.selection_to_string().unwrap_or_default();
    assert!(
        block_text.contains("foo") && block_text.contains('\n'),
        "block selection should produce rectangular rows, got: {block_text:?}"
    );

    // 5) Scrolled selection (`display_offset > 0`) selects historical rows accurately.
    assert!(term.grid().history_size() >= 10);
    term.scroll_display(Scroll::Delta(10));
    let disp = term.grid().display_offset() as i32;
    assert_eq!(disp, 10);
    let hist_point = Point::new(Line(-disp), Column(0));
    term.selection = Some(Selection::new(SelectionType::Lines, hist_point, Side::Left));
    let hist_text = term.selection_to_string().unwrap_or_default();
    assert!(
        hist_text.contains("HIST-"),
        "selection while scrolled back must read history, got: {hist_text:?}"
    );
    drop(term);

    // 6) HTML copy escaping + plain link scanner.
    let html = selection_to_html("<a & b>\nline2");
    assert!(html.contains("&lt;a &amp; b&gt;\nline2"));
    let url_line = "See https://example.com/path).";
    let col_map: Vec<usize> = (0..url_line.chars().count()).collect();
    let links = scan_plain_links(url_line, &col_map);
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].uri, "https://example.com/path");
}

// =============================================================================
// 4. RESIZE RELIABILITY
// =============================================================================

#[test]
fn resize_live_pty_sigwinch_stty_reflow_and_rapid_burst() {
    // Verify WindowSize pixel multiplication cannot overflow u16.
    let ws = build_window_size(5000, 4000, 20, 40);
    assert!(ws.num_cols.checked_mul(ws.cell_width).is_some());
    assert!(ws.num_lines.checked_mul(ws.cell_height).is_some());

    let env = IsolatedEnv::new("resize");
    // Non-interactive POSIX script trapping SIGWINCH and serving sequenced
    // `SIZE <seq>` acknowledgements. On Ubuntu `/bin/sh` (`dash`), a trapped
    // SIGWINCH interrupts `read -r cmd` with EINTR and `read` returns exit
    // status 1 (identical to EOF), which would prematurely terminate a plain
    // `while read -r cmd` loop. Tracking `winch_seen=1` in the trap cleanly
    // distinguishes a signal-interrupted read from real EOF while proving the
    // shell stays alive and acknowledges commands sent after every resize.
    let script = r#"
stty -echo
winch_seen=0
trap 'winch_seen=1; printf "WINCH:%s\n" "$(stty size)"' WINCH
printf 'TRAP_OK\n'
while :; do
    winch_seen=0
    read -r cmd
    rc=$?
    if [ "$rc" -ne 0 ]; then
        if [ "$winch_seen" -ne 0 ] || [ "$rc" -gt 128 ]; then
            continue
        fi
        break
    fi
    case "$cmd" in
        SIZE\ *)
            seq="${cmd#SIZE }"
            printf 'ACK:%s:%s\n' "$seq" "$(stty size)"
            ;;
        BURST)
            i=0
            while [ "$i" -lt 40 ]; do
                printf 'BURST-%02d-0123456789abcdef\n' "$i"
                i=$((i+1))
            done
            printf 'BURST_END\n'
            ;;
        QUIT) exit 0 ;;
    esac
done
"#;
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", script],
        80,
        24,
        500,
        "",
        None,
        HashMap::new(),
    );

    assert!(sess.wait_for_text("TRAP_OK", Duration::from_secs(5)));

    for (idx, (cols, rows)) in [(40, 12), (120, 40), (20, 8), (80, 24)]
        .into_iter()
        .enumerate()
    {
        sess.pty.resize(cols, rows, 10, 20);
        // Synchronous resize ordering: Term grid MUST already have the new dimensions
        // immediately upon return from `Pty::resize`, before SIGWINCH output arrives.
        {
            let term = sess.pty.term.lock();
            assert_eq!(term.grid().columns(), cols);
            assert_eq!(term.grid().screen_lines(), rows);
        }
        // Send a uniquely sequenced request after resize so stale output cannot
        // match and we prove PTY input + kernel TIOCSWINSZ + redraw all succeed.
        let seq = idx + 1;
        sess.send_line(&format!("SIZE {seq}"));
        let expected = format!("ACK:{seq}:{rows} {cols}");
        assert!(
            sess.wait_for_text(&expected, Duration::from_secs(5)),
            "expected acknowledged stty size '{expected}', screen:\n{}",
            sess.screen_text()
        );
    }

    // Rapid resize burst under concurrent output: must not deadlock or panic.
    sess.send_line("BURST");
    for step in 0..20 {
        let cols = 30 + (step % 5) * 15;
        let rows = 10 + (step % 4) * 5;
        sess.pty.resize(cols, rows, 10, 20);
    }
    sess.pty.resize(80, 24, 10, 20);
    assert!(
        sess.wait_for_text("BURST_END", Duration::from_secs(5)),
        "rapid resize burst stalled output:\n{}",
        sess.screen_text()
    );
    // Confirm the child still acknowledges a sequenced command at the settled
    // post-burst dimensions (proving no input or redraw loss across the burst).
    sess.send_line("SIZE 5");
    assert!(
        sess.wait_for_text("ACK:5:24 80", Duration::from_secs(5)),
        "post-burst acknowledged resize check failed:\n{}",
        sess.screen_text()
    );
    sess.send_line("QUIT");
    assert!(sess.wait_for_exit(Duration::from_secs(5)));

    // Dedicated asynchronous SIGWINCH delivery verification: a child waiting on
    // POSIX `wait` wakes immediately on `TIOCSWINSZ` -> `SIGWINCH` with zero stdin.
    let winch_script = r#"
trap 'printf "ASYNC_WINCH:%s\n" "$(stty size)"; exit 0' WINCH
printf 'WAIT_WINCH\n'
sleep 5 &
wait $!
"#;
    let mut wsess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", winch_script],
        80,
        24,
        100,
        "",
        None,
        HashMap::new(),
    );
    assert!(wsess.wait_for_text("WAIT_WINCH", Duration::from_secs(5)));
    wsess.pty.resize(91, 33, 10, 20);
    assert!(
        wsess.wait_for_text("ASYNC_WINCH:33 91", Duration::from_secs(5)),
        "child should receive asynchronous SIGWINCH on Pty::resize, got:\n{}",
        wsess.screen_text()
    );
    assert!(wsess.wait_for_exit(Duration::from_secs(5)));
}

// =============================================================================
// 5. UNICODE, GRAPHEME CLUSTERS, CORETEXT RASTERIZATION & OSC 7
// =============================================================================

#[test]
fn unicode_live_pty_combining_cjk_zwj_osc7_and_coretext_rasterize() {
    let env = IsolatedEnv::new("unicode");
    let mut overrides = HashMap::new();
    overrides.insert("LANG".into(), "en_US.UTF-8".into());
    overrides.insert("LC_CTYPE".into(), "en_US.UTF-8".into());

    // Use POSIX octal escapes (\314\201 = U+0301, \342\200\215 = U+200D) so this
    // works identically in Ubuntu dash (/bin/sh) as well as macOS /bin/sh.
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &[
            "-c",
            "printf 'UNI:café e\\314\\201 漢字 ┌─┐ 🚀 👍🏽 🇯🇵 🏳️\\342\\200\\215⚧️\\nUNI_DONE\\n'",
        ],
        100,
        24,
        200,
        "",
        None,
        overrides,
    );
    assert!(
        sess.wait_for_text("UNI_DONE", Duration::from_secs(5)),
        "unicode output missing:\n{}",
        sess.screen_text()
    );

    // Inspect live Term grid via production `collect_display_row` + `build_grapheme`.
    {
        let term = sess.pty.term.lock();
        let grid = term.grid();
        let mut row_buf = Vec::new();
        assert!(collect_display_row(grid, 0, 0, &mut row_buf));

        // Verify CJK ideograph sets WIDE_CHAR followed by WIDE_CHAR_SPACER.
        let han_idx = row_buf
            .iter()
            .position(|idx| idx.cell.c == '漢')
            .expect("CJK char '漢' should be on row 0");
        assert!(row_buf[han_idx].cell.flags.contains(Flags::WIDE_CHAR));
        assert!(
            row_buf[han_idx + 1]
                .cell
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
        );

        // Verify NFD combining acute accent (`e` + U+0301) is attached to `e`.
        let nfd_idx = row_buf
            .iter()
            .position(|idx| {
                idx.cell.c == 'e'
                    && idx
                        .cell
                        .zerowidth()
                        .is_some_and(|zw| zw.contains(&'\u{0301}'))
            })
            .expect("NFD e+combining-acute should remain attached to base cell");
        let (combiners, _consumed) = build_grapheme(&row_buf, nfd_idx, 0);
        assert_eq!(row_buf[nfd_idx].cell.c, 'e');
        assert!(combiners.contains(&'\u{0301}'));

        // Verify ZWJ flag (`🏳️‍⚧️`) clusters into a single grapheme with ZWJ + ⚧.
        let flag_idx = row_buf
            .iter()
            .position(|idx| idx.cell.c == '🏳')
            .expect("white flag base char should be present");
        let (fcomb, _fconsumed) = build_grapheme(&row_buf, flag_idx, 0);
        assert_eq!(row_buf[flag_idx].cell.c, '🏳');
        assert!(
            fcomb.contains(&'\u{200d}') && fcomb.contains(&'⚧'),
            "ZWJ trans flag cluster should contain ZWJ and ⚧, got: {fcomb:?}"
        );
    }

    // Exercise real font/text rasterizer (CoreText + cosmic-text on macOS; fontconfig on Linux).
    if let Ok((mut text, _metrics)) = Text::load(None, 24.0, &[]) {
        let ascii = text.rasterize('A', false, false);
        assert!(ascii.iter().any(|g| g.width > 0 && g.height > 0));
        let cjk = text.rasterize('漢', false, false);
        assert!(cjk.iter().any(|g| g.width > 0 && g.height > 0));
        if cfg!(target_os = "macos") || text.has_emoji_font() {
            let rocket = text.rasterize('🚀', false, false);
            assert!(
                rocket
                    .iter()
                    .any(|g| g.is_color && g.width > 0 && g.height > 0),
                "🚀 should rasterize as color emoji when emoji font is present"
            );
        }
        let zwj = text.rasterize_cluster("🏳️\u{200d}⚧️", false, false);
        assert!(
            zwj.iter().any(|g| g.width > 0 && g.height > 0),
            "ZWJ cluster should rasterize non-empty glyph(s)"
        );
        // Flat presentation gate: default-text symbol without VS16 must NOT render color.
        let gear = text.rasterize('⚙', false, false);
        assert!(
            gear.iter().any(|g| g.width > 0 && g.height > 0) && gear.iter().all(|g| !g.is_color),
            "plain ⚙ without VS16 must stay monochrome"
        );
    } else if cfg!(target_os = "macos") {
        panic!("system monospace font must load on macOS");
    }

    // Verify real shell-integration OSC 7 in a non-ASCII UTF-8 directory:
    // test glassy.bash on all Unix platforms, plus glassy.zsh whenever /bin/zsh exists (always on macOS).
    let unicode_dir = env.root.join("café-日本語");
    std::fs::create_dir_all(&unicode_dir).unwrap();
    let expected_canon = std::fs::canonicalize(&unicode_dir).unwrap_or(unicode_dir.clone());

    let verify_shell_osc7 = |shell: &str, args: &[&str], label: &str| {
        let mut s_overrides = HashMap::new();
        s_overrides.insert("LANG".into(), "en_US.UTF-8".into());
        s_overrides.insert("LC_CTYPE".into(), "en_US.UTF-8".into());
        let mut ss = SyntheticPty::spawn(
            &env,
            shell,
            args,
            80,
            24,
            200,
            "",
            Some(unicode_dir.clone()),
            s_overrides,
        );
        assert!(ss.wait_for_text("OSC7_SENT", Duration::from_secs(5)));
        assert!(ss.wait_for_exit(Duration::from_secs(5)));
        let got_cwd = ss.events.iter().find_map(|ev| match ev {
            UserEvent::Cwd(_, p) => Some(p.clone()),
            _ => None,
        });
        let got_canon = got_cwd
            .as_ref()
            .and_then(|p| std::fs::canonicalize(p).ok())
            .or(got_cwd);
        assert_eq!(
            got_canon,
            Some(expected_canon.clone()),
            "OSC 7 from {label} must preserve non-ASCII UTF-8 CWD"
        );
    };

    let bash_integration =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("shell-integration/glassy.bash");
    let bash_cmd = format!(
        "source '{}'; __glassy_osc7; printf 'OSC7_SENT\\n'",
        bash_integration.display()
    );
    verify_shell_osc7(
        "/bin/bash",
        &["--noprofile", "--norc", "-c", &bash_cmd],
        "glassy.bash",
    );

    if Path::new("/bin/zsh").exists() || cfg!(target_os = "macos") {
        let zsh_integration =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("shell-integration/glassy.zsh");
        let zsh_cmd = format!(
            "source '{}'; __glassy_precmd; printf 'OSC7_SENT\\n'",
            zsh_integration.display()
        );
        verify_shell_osc7("/bin/zsh", &["-f", "-c", &zsh_cmd], "glassy.zsh");
    }
}

// =============================================================================
// 6. SCROLLBACK, INLINE IMAGES & SEMANTIC COMMAND BLOCKS
// =============================================================================

#[test]
fn scrollback_cap_navigation_images_command_blocks_and_background_policy() {
    let env = IsolatedEnv::new("scrollback");
    let driver = "stty -echo; printf 'ECHO_OFF\\n'; while IFS= read -r cmd; do eval \"$cmd\"; done";
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", driver],
        80,
        12,
        150,
        "",
        None,
        HashMap::new(),
    );

    // 1) Emit 300 lines into a 12-row screen with scrollback cap = 150.
    assert!(sess.wait_for_text("ECHO_OFF", Duration::from_secs(5)));

    sess.send_line("i=0; while [ $i -lt 300 ]; do printf 'SB-%03d\\n' $i; i=$((i+1)); done; printf 'SB_DONE\\n'");
    assert!(sess.wait_for_text("SB_DONE", Duration::from_secs(5)));

    {
        let mut term = sess.pty.term.lock();
        assert_eq!(
            term.grid().history_size(),
            150,
            "scrollback must enforce configured cap"
        );
        term.scroll_display(Scroll::Top);
        assert_eq!(term.grid().display_offset(), 150);
        term.scroll_display(Scroll::PageDown);
        assert!(term.grid().display_offset() < 150);
        term.scroll_display(Scroll::Bottom);
        assert_eq!(term.grid().display_offset(), 0);
    }

    // 2) Live Kitty inline image placement + scroll tracking + resize non-drift + CSI 2J clear.
    // 1x1 RGBA pixel (4 zero bytes -> base64 "AAAAAA==").
    sess.send_line(
        "printf '\\033_Ga=T,f=32,s=1,v=1,i=7,c=2,r=2;AAAAAA==\\033\\\\\\nIMG_A\\nIMG_B\\nIMG_C\\n'",
    );
    assert!(sess.wait_for_text("IMG_C", Duration::from_secs(5)));
    let row_before_resize = {
        let store = sess.pty.images.lock();
        let p = store
            .placements()
            .iter()
            .find(|p| p.id == 7)
            .expect("inline image id=7 should be placed");
        p.row
    };
    // Resize should NOT spuriously shift `row` because `Term::resize` runs
    // before `LoopMsg::Resize` updates `last_history`.
    sess.pty.resize(60, 12, 10, 20);
    sess.pty.resize(80, 12, 10, 20);
    sess.send_line("printf 'POST_RESIZE_OK\\n'");
    assert!(sess.wait_for_text("POST_RESIZE_OK", Duration::from_secs(5)));
    let row_after_resize = sess
        .pty
        .images
        .lock()
        .placements()
        .iter()
        .find(|p| p.id == 7)
        .expect("image id=7 should survive resize")
        .row;
    assert!(
        row_after_resize <= row_before_resize,
        "image placement should only move up with new lines, never drift downward"
    );

    // CSI 2J must wipe inline images and overline state.
    sess.send_line("printf '\\033[53mOVER\\033[55m\\033[2JCLEARED\\n'");
    assert!(sess.wait_for_text("CLEARED", Duration::from_secs(5)));
    assert!(
        sess.pty.images.lock().placements().is_empty(),
        "CSI 2J must clear inline image placements"
    );

    // 3) OSC 133 A/B/C/D semantic command blocks + command capture.
    sess.send_line(
        "printf '\\033]133;A\\007$ \\033]133;B\\007echo hi\\033]133;C\\007\\nhi\\n\\033]133;D;0\\007BLK_DONE\\n'",
    );
    assert!(sess.wait_for_text("BLK_DONE", Duration::from_secs(5)));
    assert!(sess.wait_until(Duration::from_secs(2), |s| {
        s.events
            .iter()
            .any(|e| matches!(e, UserEvent::CommandRun(_, cmd) if cmd.contains("echo hi")))
            && s.events
                .iter()
                .any(|e| matches!(e, UserEvent::CommandFinished { exit: Some(0), .. }))
    }));
    assert!(
        sess.pty
            .prompts
            .lock()
            .unwrap()
            .blocks
            .iter()
            .any(|b| b.is_finished() && b.exit_code == Some(0)),
        "PromptTracker should record finished OSC 133 command block"
    );

    // 4) Background scrollback policy caps idle pane history cleanly.
    let mut term = sess.pty.term.lock();
    let policy = ScrollbackBackgroundPolicy::new(20, 900);
    let remaining = apply_scrollback_background_policy(&mut term, 150, policy);
    assert!(remaining <= 20);
}

// =============================================================================
// 7. RENDERING / STABILITY, ISSUE #20 & ADVERSARIAL VT INPUTS
// =============================================================================

#[test]
fn stability_sync_2026_latch_timeout_alt_screen_and_issue_20_defaults() {
    // Issue #20 defaults: command_badges & command_fold default OFF on fresh config.
    let defaults = parse_settings_str("").expect("parse empty config");
    assert!(!defaults.config.command_badges);
    assert!(!defaults.config.command_fold);
    assert_eq!(defaults.config.command_blocks, CommandBlocksMode::Badges);

    // `command_blocks = off` and `ALT_SCREEN` are both true master off switches.
    assert_eq!(
        command_blocks_chrome_enabled(CommandBlocksMode::Off, true, true, false),
        (false, false, false)
    );
    assert_eq!(
        command_blocks_chrome_enabled(CommandBlocksMode::Cards, true, true, true),
        (false, false, false)
    );
    assert_eq!(
        command_blocks_chrome_enabled(CommandBlocksMode::Cards, true, true, false),
        (true, true, true)
    );

    let env = IsolatedEnv::new("sync-alt");
    let driver =
        "stty -echo; printf 'SYNC_READY\\n'; while IFS= read -r cmd; do eval \"$cmd\"; done";
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", driver],
        80,
        24,
        200,
        "",
        None,
        HashMap::new(),
    );

    assert!(sess.wait_for_text("SYNC_READY", Duration::from_secs(5)));

    // 1) Synchronized output (?2026h without ?2026l): latches `sync_active`,
    // then auto-releases on SYNC_TIMEOUT (~16 ms) so the UI can never stall.
    sess.send_line("printf '\\033[?2026hSYNC_OPEN_ONLY\\n'");
    assert!(
        sess.wait_for_text("SYNC_OPEN_ONLY", Duration::from_secs(3)),
        "SYNC_TIMEOUT must eventually deliver Wakeup even without ?2026l; screen:\n{}",
        sess.screen_text()
    );
    assert!(
        sess.wait_until(Duration::from_secs(2), |s| {
            !s.pty.sync_active.load(Ordering::Acquire)
        }),
        "sync_active must clear after SYNC_TIMEOUT"
    );

    // 2) Combined DECSET `\x1b[?1004;2026h` .. `\x1b[?1004;2026l` AND repeated
    //    `?2026h\x1b[?2026h...\x1b[?2026l` close immediately (DECSET 2026 is a
    //    boolean mode, not a reference-counted stack).
    sess.send_line("printf '\\033[?1004;2026hSYNC_COMBINED\\033[?1004;2026l\\n'");
    assert!(sess.wait_for_text("SYNC_COMBINED", Duration::from_secs(5)));
    assert!(!sess.pty.sync_active.load(Ordering::Acquire));

    sess.send_line("printf '\\033[?2026h\\033[?2026hSYNC_DOUBLE_OPEN\\033[?2026l\\n'");
    assert!(sess.wait_for_text("SYNC_DOUBLE_OPEN", Duration::from_secs(5)));
    assert!(
        !sess.pty.sync_active.load(Ordering::Acquire),
        "single ?2026l must close repeated ?2026h immediately"
    );

    // 3) Alt screen enter (`?1049h`) & leave (`?1049l`) preserves primary screen.
    sess.send_line("printf 'PRIMARY_LINE\\n\\033[?1049hALT_CONTENT'");
    assert!(sess.wait_for_text("ALT_CONTENT", Duration::from_secs(5)));
    assert!(sess.pty.term.lock().mode().contains(TermMode::ALT_SCREEN));

    sess.send_line("printf '\\033[?1049lBACK_TO_PRIMARY\\n'");
    assert!(sess.wait_for_text("BACK_TO_PRIMARY", Duration::from_secs(5)));
    assert!(!sess.pty.term.lock().mode().contains(TermMode::ALT_SCREEN));
    assert!(
        sess.screen_text().contains("PRIMARY_LINE"),
        "leaving alt screen must restore primary screen content"
    );
}

#[test]
fn stability_vt_scanners_no_false_positives_and_adversarial_inputs() {
    // 1) SGR blink scanner must NEVER false-positive on 256-color, RGB, CUP, or private CSI.
    for non_blink in [
        b"\x1b[38;5;196mred\x1b[0m".as_slice(),
        b"\x1b[48;5;232mdark\x1b[0m",
        b"\x1b[58;5;5mul\x1b[0m",
        b"\x1b[38;2;5;6;7mrgb\x1b[0m",
        b"\x1b[38:5:196mcolon\x1b[0m",
        b"\x1b[4:5munderline\x1b[0m",
        b"\x1b[5;1Hcursor_move",
        b"\x1b[?5hreverse_video",
        b"\x1b[>4;5mprivate",
    ] {
        assert!(
            !scan_has_blink_sgr(non_blink),
            "false positive blink SGR on {:?}",
            String::from_utf8_lossy(non_blink)
        );
    }
    for real_blink in [
        b"\x1b[5mblink".as_slice(),
        b"\x1b[6mrapid",
        b"\x1b[1;5;31mbold_blink",
        b"\x1b[38;5;196;5mcolor_then_blink",
    ] {
        assert!(
            scan_has_blink_sgr(real_blink),
            "missed real blink SGR on {:?}",
            String::from_utf8_lossy(real_blink)
        );
    }

    // 2) Combined DECSET 2026 & 1016, plus stream-order boolean state semantics.
    assert_eq!(scan_sync_2026(b"\x1b[?1004;2026h"), (1, 0));
    assert_eq!(scan_sync_2026(b"\x1b[?2026;1004l"), (0, 1));
    assert_eq!(
        scan_sync_2026_state(b"\x1b[?2026h\x1b[?2026h\x1b[?2026l"),
        Some(false)
    );
    assert_eq!(scan_sync_2026_state(b"\x1b[?2026l\x1b[?2026h"), Some(true));
    assert_eq!(scan_sync_2026_state(b"plain"), None);
    assert_eq!(scan_sgr_pixel_1016(b"\x1b[?1000;1006;1016h"), Some(true));
    assert_eq!(scan_sgr_pixel_1016(b"\x1b[?1000;1006;1016l"), Some(false));

    // 3) Adversarial huge numbers must never panic or overflow in debug builds.
    let huge = b"\x1b[>4;99999999999999999999999999m\x1b[?99999999999999999999999h\x1b[999999999999999999999999m\x1b[999999999999999999999999J";
    let _ = scan_modify_other_keys(huge);
    let _ = scan_sync_2026(huge);
    let _ = scan_sgr_pixel_1016(huge);
    let _ = scan_has_blink_sgr(huge);
    let _ = clears_screen(huge);

    // 4) Live PTY verification: 256-color + CUP must NOT emit TextBlinkPresent;
    // real SGR 5 DOES emit TextBlinkPresent; combined DECSET 1016 latches sgr_pixel_mouse;
    // `\x1b[38;5;53m` must NOT trigger OverlineTracker.
    let env = IsolatedEnv::new("scanners-live");
    let driver =
        "stty -echo; printf 'SCAN_READY\\n'; while IFS= read -r cmd; do eval \"$cmd\"; done";
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", driver],
        80,
        24,
        200,
        "",
        None,
        HashMap::new(),
    );

    assert!(sess.wait_for_text("SCAN_READY", Duration::from_secs(5)));

    sess.send_line(
        "printf '\\033[38;5;53mCOLOR53\\033[38;5;196mCOLOR196\\033[5;1HCUP_OK\\033[?1000;1006;1016h\\nNO_BLINK_DONE\\n'",
    );
    assert!(sess.wait_for_text("NO_BLINK_DONE", Duration::from_secs(5)));
    sess.pump_for(Duration::from_millis(50));

    assert!(
        !sess
            .events
            .iter()
            .any(|e| matches!(e, UserEvent::TextBlinkPresent(_))),
        "256-color and CUP must never emit TextBlinkPresent (would break 0% idle CPU)"
    );
    assert!(
        sess.sgr_pixel_mouse,
        "combined DECSET ?1000;1006;1016h must enable SGR-Pixel mouse"
    );
    assert!(
        !sess.pty.overline.lock().unwrap().any(),
        "256-color index 53 (\\x1b[38;5;53m) must not arm OverlineTracker"
    );

    // Now emit real SGR 5 and SGR 53 and confirm both trigger properly.
    sess.send_line(
        "printf '\\033[5mREAL_BLINK\\033[0m \\033[53mREAL_OVER\\033[55m\\nREAL_DONE\\n'",
    );
    assert!(sess.wait_for_text("REAL_DONE", Duration::from_secs(5)));
    assert!(
        sess.events
            .iter()
            .any(|e| matches!(e, UserEvent::TextBlinkPresent(_))),
        "real SGR 5 must emit TextBlinkPresent"
    );
    assert!(
        sess.pty.overline.lock().unwrap().any(),
        "real SGR 53 must populate OverlineTracker"
    );
}

#[test]
fn stability_high_throughput_output_and_large_paste_no_deadlock() {
    let env = IsolatedEnv::new("throughput");

    // 1) >256 KiB output flood completes cleanly without stalling the PTY loop.
    let mut out_sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &[
            "-c",
            "yes '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef' | head -n 4200; printf 'FLOOD_DONE\\n'",
        ],
        80,
        24,
        1000,
        "",
        None,
        HashMap::new(),
    );
    assert!(
        out_sess.wait_for_text("FLOOD_DONE", Duration::from_secs(8)),
        "256+ KiB PTY flood failed to complete cleanly"
    );
    assert!(out_sess.wait_for_exit(Duration::from_secs(5)));

    // 2) 64 KiB non-blocking write while child simultaneously echoes & counts bytes:
    // proves the non-blocking PendingInput loop cannot deadlock on large pastes.
    let paste_len = 65_536usize;
    let payload = "A".repeat(paste_len);
    let portable_script = format!(
        "stty raw -echo; printf 'READY64K\\n'; got=$(head -c {paste_len} | wc -c | tr -d ' '); printf 'GOT64K=%s\\n' \"$got\""
    );
    let mut in_sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", &portable_script],
        80,
        24,
        200,
        "",
        None,
        HashMap::new(),
    );
    assert!(in_sess.wait_for_text("READY64K", Duration::from_secs(5)));
    in_sess.pty.write(payload.into_bytes());
    let expected = format!("GOT64K={paste_len}");
    assert!(
        in_sess.wait_for_text(&expected, Duration::from_secs(8)),
        "64 KiB synthetic paste did not complete cleanly, screen:\n{}",
        in_sess.screen_text()
    );
    assert!(in_sess.wait_for_exit(Duration::from_secs(5)));
}

#[test]
fn stability_headless_wgpu_metal_device_and_shader_validation() {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = match pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: None,
        force_fallback_adapter: false,
        ..Default::default()
    })) {
        Ok(a) => a,
        Err(_) if !cfg!(target_os = "macos") => return,
        Err(e) => panic!("headless Metal wgpu adapter must be available on macOS: {e}"),
    };

    let (device, _queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .expect("headless wgpu device should initialize");

    // Compile the production WGSL shader cleanly without opening any GUI window.
    let shader_src = include_str!("../src/shader.wgsl");
    let _module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("reliability-shader-check"),
        source: wgpu::ShaderSource::Wgsl(shader_src.into()),
    });
}

#[test]
fn macos_option_as_alt_preserves_composed_input_and_encodes_meta_through_pty() {
    let env = IsolatedEnv::new("option-as-alt");
    let kitty_l1 = KittyFlags {
        disambiguate: true,
        ..Default::default()
    };

    // Realistic sequence of macOS keystrokes combining:
    //  1) macos_option_as_alt=none: Option+b -> `∫`, Option+8 -> `{` (Kitty L1),
    //     dead Option+e -> None then `é`, real winit Option+Space (`text=" "`,
    //     `text_with_all_modifiers="\u{00a0}"`) -> NBSP `\xc2\xa0`
    //  2) macos_option_as_alt=left: Left Option+b -> `\x1bb`, Right Option+3 -> `£`,
    //     Left Option+b (Kitty L1) -> `\x1b[98;3u`
    //  3) Ctrl+Option+a under `none` -> `\x1b\x01`, Named Option+ArrowLeft -> `\x1bb`
    //  4) Unbound Cmd+Enter / Cmd+k in legacy mode -> None (zero bytes leaked!)
    let mut payload = Vec::new();
    let seqs = [
        encode_key_parts_with_option(
            &Key::Character("∫".into()),
            Some(&Key::Character("b".into())),
            Some("∫"),
            Some("∫"),
            true,
            false,
            ModifiersState::ALT,
            OptionKeyContext::macos(MacosOptionAsAlt::None, true, false),
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        )
        .expect("composed integral"),
        encode_key_parts_with_option(
            &Key::Character("{".into()),
            Some(&Key::Character("8".into())),
            Some("{"),
            Some("{"),
            true,
            false,
            ModifiersState::ALT,
            OptionKeyContext::macos(MacosOptionAsAlt::None, false, true),
            kitty_l1,
            false,
            ModifyOtherKeys::Reset,
        )
        .expect("composed brace under kitty L1"),
        encode_key_parts_with_option(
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
        )
        .expect("dead-key resolved acute e"),
        encode_key_parts_with_option(
            &Key::Named(NamedKey::Space),
            Some(&Key::Named(NamedKey::Space)),
            Some(" "),
            Some("\u{00a0}"),
            true,
            false,
            ModifiersState::ALT,
            OptionKeyContext::macos(MacosOptionAsAlt::None, true, false),
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        )
        .expect("real winit Option+Space NBSP"),
        encode_key_parts_with_option(
            &Key::Character("b".into()),
            Some(&Key::Character("b".into())),
            Some("b"),
            Some("b"),
            true,
            false,
            ModifiersState::ALT,
            OptionKeyContext::macos(MacosOptionAsAlt::OnlyLeft, true, false),
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        )
        .expect("left option as alt"),
        encode_key_parts_with_option(
            &Key::Character("£".into()),
            Some(&Key::Character("3".into())),
            Some("£"),
            Some("£"),
            true,
            false,
            ModifiersState::ALT,
            OptionKeyContext::macos(MacosOptionAsAlt::OnlyLeft, false, true),
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        )
        .expect("right option composed pound"),
        encode_key_parts_with_option(
            &Key::Character("b".into()),
            Some(&Key::Character("b".into())),
            Some("b"),
            Some("b"),
            true,
            false,
            ModifiersState::ALT,
            OptionKeyContext::macos(MacosOptionAsAlt::OnlyLeft, true, false),
            kitty_l1,
            false,
            ModifyOtherKeys::Reset,
        )
        .expect("left option kitty CSI-u"),
        encode_key_parts_with_option(
            &Key::Character("å".into()),
            Some(&Key::Character("a".into())),
            Some("å"),
            Some("å"),
            true,
            false,
            ModifiersState::CONTROL | ModifiersState::ALT,
            OptionKeyContext::macos(MacosOptionAsAlt::None, true, false),
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        )
        .expect("Ctrl+Option+a preserves Alt even when macos_option_as_alt=none"),
        encode_key_parts_with_option(
            &Key::Named(NamedKey::ArrowLeft),
            None,
            None,
            None,
            true,
            false,
            ModifiersState::ALT,
            OptionKeyContext::macos(MacosOptionAsAlt::None, true, false),
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        )
        .expect("named Option+Left word jump"),
    ];
    assert_eq!(
        encode_key_parts_with_option(
            &Key::Dead(Some('´')),
            Some(&Key::Character("e".into())),
            None,
            None,
            true,
            false,
            ModifiersState::ALT,
            OptionKeyContext::macos(MacosOptionAsAlt::None, true, false),
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        ),
        None,
        "dead key with Option-as-Alt disabled must emit zero bytes"
    );
    assert_eq!(
        encode_key_parts_with_option(
            &Key::Named(NamedKey::Enter),
            None,
            None,
            None,
            true,
            false,
            ModifiersState::SUPER,
            OptionKeyContext::macos(MacosOptionAsAlt::Both, false, false),
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        ),
        None,
        "unbound Cmd+Enter must never leak CR into PTY in legacy mode"
    );
    assert_eq!(
        encode_key_parts_with_option(
            &Key::Character("k".into()),
            Some(&Key::Character("k".into())),
            Some("k"),
            Some("k"),
            true,
            false,
            ModifiersState::SUPER,
            OptionKeyContext::macos(MacosOptionAsAlt::Both, false, false),
            KittyFlags::default(),
            false,
            ModifyOtherKeys::Reset,
        ),
        None,
        "unbound Cmd+k must never leak literal k into PTY in legacy mode"
    );
    for s in seqs {
        payload.extend_from_slice(&s);
    }

    let expected_bytes = [
        "∫".as_bytes(),
        b"{",
        "é".as_bytes(),
        "\u{00a0}".as_bytes(),
        b"\x1bb",
        "£".as_bytes(),
        b"\x1b[98;3u",
        b"\x1b\x01",
        b"\x1bb",
    ]
    .concat();
    assert_eq!(payload, expected_bytes);

    let expected_hex: String = payload.iter().map(|b| format!("{b:02x}")).collect();
    let script = format!(
        "stty raw -echo; printf 'OPTREADY\\n'; dd bs=1 count={} 2>/dev/null | od -An -tx1 | tr -d ' \\n'; printf '\\nOPTDONE\\n'",
        payload.len()
    );
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", &script],
        120,
        24,
        200,
        "",
        None,
        HashMap::new(),
    );
    assert!(sess.wait_for_text("OPTREADY", Duration::from_secs(5)));
    sess.pty.write(payload);
    assert!(
        sess.wait_for_text("OPTDONE", Duration::from_secs(5)),
        "timed out waiting for Option-as-Alt PTY echo:\n{}",
        sess.screen_text()
    );
    let compact: String = sess
        .screen_text()
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect();
    assert!(
        compact.contains(&expected_hex),
        "Option-as-Alt PTY hex mismatch!\nexpected: {expected_hex}\nscreen:\n{}",
        sess.screen_text()
    );
    assert!(sess.wait_for_exit(Duration::from_secs(5)));
}

#[test]
fn ime_cancel_overlay_routing_and_appkit_menu_shortcuts_integration() {
    // 1) AppKit menu key equivalents must never conflict with macOS default keymap.
    let mac = default_keymap(Platform::Mac);
    assert!(MAC_MENU_SHORTCUTS.contains(&("{", KeyAction::MoveTabLeft)));
    assert!(MAC_MENU_SHORTCUTS.contains(&("}", KeyAction::MoveTabRight)));
    assert_eq!(
        mac.get(&parse_chord("cmd+shift++").unwrap()),
        Some(&KeyAction::FontIncrease)
    );

    // 2) Active IME preedit in terminal: Escape cancels cleanly with 0 PTY bytes,
    //    and normal typing resumes immediately after.
    let mut preedit = on_preedit("´".to_string(), Some((0, 2)));
    assert!(preedit.is_some());
    assert!(cancel_ime_on_escape(&mut preedit));
    assert!(preedit.is_none());
    assert!(!cancel_ime_on_escape(&mut preedit));

    // 3) Active IME preedit in Search / TabRename / Settings text field:
    //    - Preedit routes to the text overlay (not suppressed)
    //    - Cancel via Escape or empty preedit leaves the existing buffer intact
    //    - Subsequent Cut/Copy/Paste/SelectAll & Option word-editing work cleanly
    for (overlay, target) in [
        (ActiveOverlay::Search, OverlayTextTarget::Search),
        (ActiveOverlay::Palette, OverlayTextTarget::Palette),
        (ActiveOverlay::TabRename, OverlayTextTarget::TabRename),
        (
            ActiveOverlay::Settings {
                has_text_field: true,
            },
            OverlayTextTarget::SettingsField,
        ),
    ] {
        assert_eq!(
            route_ime_preedit(overlay),
            ImePreeditRoute::OverlayText(target)
        );
        assert_eq!(
            route_ime_commit(overlay),
            ImeCommitRoute::OverlayText(target)
        );
        assert_eq!(
            route_menu_cut(overlay),
            MenuRoute::OverlayEdit(target, OverlayEditAction::Cut)
        );
        assert_eq!(
            route_menu_action(KeyAction::ClosePane, overlay),
            MenuRoute::Suppress
        );

        let mut edit = TextEdit::new("alpha beta");
        let mut slot = on_preedit("nihao".to_string(), Some((0, 5)));
        assert!(cancel_ime_on_escape(&mut slot));
        assert!(slot.is_none());
        assert_eq!(edit.text(), "alpha beta");

        // Option+Backspace deletes one word ("beta"); Option+Space inserts NBSP.
        let del_word = map_text_key_with_mods(
            Some("backspace"),
            None,
            None,
            false,
            true,
            false,
            false,
            true,
            false,
        );
        assert!(apply_text_action(&mut edit, del_word, None).changed);
        assert_eq!(edit.text(), "alpha ");

        let nbsp = map_text_key_with_mods(
            Some("space"),
            Some(" "),
            Some("\u{00a0}"),
            false,
            true,
            false,
            false,
            true,
            false,
        );
        assert!(apply_text_action(&mut edit, nbsp, None).changed);
        assert_eq!(edit.text(), "alpha \u{00a0}");

        // SelectAll + Cut via AppKit menu edit helper extracts full text cleanly.
        apply_overlay_edit_action(&mut edit, OverlayEditAction::SelectAll, None);
        let cut_res = apply_overlay_edit_action(&mut edit, OverlayEditAction::Cut, None);
        assert_eq!(cut_res.clip, ClipReq::Cut("alpha \u{00a0}".to_string()));
        assert_eq!(edit.text(), "");
    }

    // 4) Non-text modals suppress BOTH IME preedit and IME commit, and
    //    cancel_preedit clears any lingering preedit on overlay/tab transitions.
    let mut transition_slot = on_preedit("か".to_string(), Some((0, 3)));
    assert!(cancel_preedit(&mut transition_slot));
    assert!(transition_slot.is_none());
    for modal in [
        ActiveOverlay::ConfirmClose,
        ActiveOverlay::Help,
        ActiveOverlay::Hints,
        ActiveOverlay::ViMode,
        ActiveOverlay::Settings {
            has_text_field: false,
        },
    ] {
        assert_eq!(route_ime_preedit(modal), ImePreeditRoute::Suppress);
        assert_eq!(route_ime_commit(modal), ImeCommitRoute::Suppress);
        assert_eq!(route_menu_cut(modal), MenuRoute::Suppress);
    }
}

#[test]
fn set_default_cursor_preserves_scrollback_cap_and_kitty_keyboard_protocol() {
    // Regression test for the bug where word_separator updates passed current
    // `history_size()` (0 on a fresh pane!) as `scrolling_history` and spread
    // `TermConfig::default()` (disabling `kitty_keyboard`).
    let env = IsolatedEnv::new("term-opts-preserve");
    let script = "printf 'READY\\n'; read dummy; i=1; while [ $i -le 60 ]; do printf 'LINE-%03d\\n' $i; i=$((i+1)); done; printf '\\033[?u'; printf 'DONE_OPTS\\n'";
    let mut sess = SyntheticPty::spawn(
        &env,
        "/bin/sh",
        &["-c", script],
        80,
        12,
        500,
        "",
        None,
        HashMap::new(),
    );
    assert!(sess.wait_for_text("READY", Duration::from_secs(5)));

    // Before any scrollback exists (history_size == 0), update word_separator
    // via `set_default_cursor` (the exact path used by Settings and config reload).
    assert_eq!(sess.pty.term.lock().grid().history_size(), 0);
    sess.pty.set_default_cursor(
        alacritty_terminal::vte::ansi::CursorShape::Beam,
        true,
        500,
        "/",
    );

    // Trigger 60 lines of output + a kitty keyboard query (`CSI ? u`).
    sess.pty.write(b"\n".to_vec());
    assert!(
        sess.wait_for_text("DONE_OPTS", Duration::from_secs(5)),
        "screen:\n{}",
        sess.screen_text()
    );
    sess.pump_for(Duration::from_millis(150));

    let hist = sess.pty.term.lock().grid().history_size();
    assert!(
        hist >= 40,
        "scrollback must still grow up to configured cap (500) after updating word_separator, got {hist}"
    );
    assert!(
        sess.events
            .iter()
            .any(|ev| matches!(ev, UserEvent::PtyWrite(_, s) if s == "\x1b[?0u")),
        "kitty_keyboard must remain enabled (answering CSI ? u) after updating word_separator; events={:?}",
        sess.events
    );
    assert!(sess.wait_for_exit(Duration::from_secs(5)));
}
