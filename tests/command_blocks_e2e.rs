//! End-to-end integration tests for Issue #20 command-blocks behavior:
//! - primary-screen full erase (`CSI 2J`/`3J`) and RIS (`ESC c`) clear stale
//!   `PromptTracker` state and bump `generation`, while preserving scrollback on
//!   `CSI 2J` and surviving alternate-screen TUI clears and alt-screen OSC 133;
//! - chunk-split alt-screen / primary-screen sequences and valid DCS/OSC
//!   payloads over a real synthetic PTY;
//! - left-gutter caret, card left rail, and right-aligned badge geometry never
//!   collide with column 0 or each other across fractional HiDPI paddings;
//! - live config reload (`command_blocks`, `command_badges`, `command_fold`)
//!   and `FoldState` owner/generation synchronization.
//!
//! Strictly isolated: uses temporary `HOME` / `ZDOTDIR` / `XDG_*` directories
//! and synthetic `/bin/sh` scripts only. Never touches personal profiles,
//! shell history, clipboard, or desktop GUI windows.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::tty::Shell;
use alacritty_terminal::vte::ansi::CursorShape;

use glassy::app::{
    CommandBlocksMode, FoldCaretPlacement, FoldState, PromptRowRender, apply_command_blocks_reload,
    can_toggle_command_fold, command_block_at_grid_line, command_block_badge_x,
    command_block_chrome_spans, command_block_fold_spans, command_block_left_rail_span,
    command_block_output_selection_points, command_blocks_chrome_enabled, fold_caret_placement,
    fold_caret_placement_with_rail, gutter_click_viewport_row, plan_prompt_row_render,
    sync_fold_owner,
};
use glassy::config::parse_settings_str;
use glassy::pty::{EventProxy, Pty, UserEvent};

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

/// RAII isolated temp environment for a synthetic PTY test.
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
            "glassy-cmdblocks-{tag}-{}-{seq}-{nanos}",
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

/// Minimal production-path PTY harness backed by `EventProxy::from_sender`.
struct SyntheticPty {
    pty: Pty,
    rx: Receiver<UserEvent>,
    exited: bool,
}

impl SyntheticPty {
    fn spawn_sh(
        env: &IsolatedEnv,
        script: &str,
        cols: usize,
        rows: usize,
        scrollback: usize,
    ) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        let shell = Shell::new("/bin/sh".to_string(), vec!["-c".into(), script.into()]);
        let pty = Pty::spawn_with_proxy(
            EventProxy::from_sender(tx, id),
            cols,
            rows,
            10,
            20,
            Some(shell),
            Some(env.home.clone()),
            scrollback,
            "",
            CursorShape::Block,
            false,
            env.base_env(),
        )
        .expect("spawn synthetic PTY");
        Self {
            pty,
            rx,
            exited: false,
        }
    }

    fn process_event(&mut self, ev: UserEvent) {
        match ev {
            UserEvent::PtyWrite(_, text) => {
                self.pty.write(text.into_bytes());
            }
            UserEvent::ChildExit(_) => {
                self.exited = true;
            }
            _ => {}
        }
    }

    fn drain_nonblocking(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            self.process_event(ev);
        }
    }

    fn pump_for(&mut self, dur: Duration) {
        let deadline = Instant::now() + dur;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            match self.rx.recv_timeout(rem.min(Duration::from_millis(20))) {
                Ok(ev) => self.process_event(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn screen_text(&self) -> String {
        let term = self.pty.term.lock();
        let grid = term.grid();
        let rows = grid.screen_lines();
        let cols = grid.columns();
        let disp = grid.display_offset() as i32;
        let mut lines = Vec::with_capacity(rows);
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
            lines.push(s.trim_end().to_string());
        }
        lines.join("\n")
    }

    fn grid_line_text(&self, line: Line) -> String {
        let term = self.pty.term.lock();
        let grid = term.grid();
        let cols = grid.columns();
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
        s.trim_end().to_string()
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
}

#[test]
fn command_blocks_clear_on_primary_erase_preserve_scrollback_and_survive_alt_screen_tui() {
    let env = IsolatedEnv::new("primary-erase-alt");
    let script = concat!(
        "stty -echo 2>/dev/null || true;",
        "i=1; while [ \"$i\" -le 30 ]; do printf 'HIST-%d\\n' \"$i\"; i=$((i + 1)); done;",
        "printf '\\033]133;A\\007$ echo first\\n\\033]133;C\\007first-out\\n\\033]133;D;0\\007';",
        "printf 'STAGE1\\n'; read d1;",
        "printf '\\033[J\\033[0J\\033[1;1H\\033[1J\\033[24;1HSTAGE2\\n'; read d2;",
        "printf '\\033[?1049h\\033[2J\\033]133;A\\007alt-p\\n\\033]133;C\\007alt-o\\n\\033]133;D;42\\007\\033[?1049l';",
        "printf 'STAGE3\\n'; read d3;",
        "printf '\\033[?2026h\\033[?1049h\\033[2J\\033[?2026l\\033[?1049l';",
        "printf 'STAGE4\\n'; read d4;",
        "printf '\\033[2J\\033[HSTAGE5\\n'; read d5;",
        "printf '\\033]133;A\\007$ echo second\\n\\033]133;C\\007second-out\\n\\033]133;D;7\\007';",
        "printf 'STAGE6\\n'; read d6;",
        "printf '\\033[H\\033[2J\\033[3JSTAGE7\\n'; read d7;",
        "printf '\\033]133;A\\007$ echo third\\n\\033]133;C\\007third-out\\n\\033]133;D;0\\007';",
        "printf 'STAGE8A\\n'; read d8a;",
        "printf '\\033[?1049h\\033cSTAGE8B\\n'; read d8b;",
        "printf '\\033]133;A\\007$ echo fourth\\n\\033]133;C\\007fourth-out\\n\\033]133;D;3\\007';",
        "printf 'STAGE9\\n'; read d9;",
        "printf '\\033[?47h\\033[2J\\033[?47l\\033[HSTAGE10\\n'; read d10;",
        "printf '\\033[?47h\\033[?1047h\\033]133;A\\007$ echo after47\\n\\033]133;C\\007after47-out\\n\\033]133;D;9\\007';",
        "printf 'STAGE11\\n'"
    );
    let mut sess = SyntheticPty::spawn_sh(&env, script, 80, 24, 200);

    // Stage 1: scrollback populated and first OSC 133 block recorded on primary screen.
    assert!(sess.wait_for_text("STAGE1", Duration::from_secs(5)));
    let hist1 = sess.pty.term.lock().grid().history_size();
    assert!(hist1 > 0, "expected scrollback lines before clear");
    let gen1 = {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(p.blocks.len(), 1);
        let b = &p.blocks[0];
        assert_eq!(b.exit_code, Some(0));
        let orow = b.output_row.expect("block 1 should record output_row");
        let erow = b.end_row.expect("block 1 should record end_row");
        assert!(
            b.prompt_row < orow && orow < erow,
            "block 1 must have non-degenerate scrolled geometry, got prompt={} output={orow} end={erow}",
            b.prompt_row
        );
        p.generation
    };

    // Stage 2: ED 0 (`CSI J`, `CSI 0J`) and ED 1 (`CSI 1J`) must NOT wipe blocks.
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("STAGE2", Duration::from_secs(5)));
    {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(
            p.blocks.len(),
            1,
            "ED 0 / ED 1 must preserve command blocks"
        );
        assert_eq!(p.generation, gen1);
    }

    // Stage 3: alt-screen `?1049h` + `CSI 2J` + alt-screen OSC 133 must NOT wipe or pollute primary tracker.
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("STAGE3", Duration::from_secs(5)));
    {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(
            p.blocks.len(),
            1,
            "alt-screen clear and alt-screen OSC 133 marks must leave primary blocks untouched"
        );
        assert_eq!(p.blocks[0].exit_code, Some(0));
        assert_eq!(p.generation, gen1);
    }

    // Stage 4: synced alt-screen (`?2026h` + `?1049h` + `CSI 2J` + `?2026l` + `?1049l`)
    // preserves both primary block 1 and the primary viewport text (`first-out`).
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("STAGE4", Duration::from_secs(5)));
    assert!(
        sess.screen_text().contains("first-out"),
        "alt-screen ?1049 clear must leave primary viewport text intact"
    );
    {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(p.blocks.len(), 1);
        assert_eq!(p.blocks[0].exit_code, Some(0));
        assert_eq!(p.generation, gen1);
    }

    // Stage 5: primary-screen `CSI 2J` (Ctrl+L) clears blocks & bumps generation while preserving scrollback.
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("STAGE5", Duration::from_secs(5)));
    let gen5 = {
        let p = sess.pty.prompts.lock().unwrap();
        assert!(
            p.blocks.is_empty() && p.rows.is_empty(),
            "primary-screen CSI 2J must wipe stale blocks and rows"
        );
        assert!(p.generation > gen1, "clear must bump generation");
        p.generation
    };
    let hist5 = sess.pty.term.lock().grid().history_size();
    assert!(
        hist5 >= hist1,
        "primary-screen CSI 2J must preserve terminal scrollback (before={hist1}, after={hist5})"
    );

    // Stage 6: fresh OSC 133 block 2 (exit code 7) records cleanly after clear.
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("STAGE6", Duration::from_secs(5)));
    {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(p.generation, gen5);
        assert_eq!(p.blocks.len(), 1);
        assert_eq!(p.blocks[0].exit_code, Some(7));
    }

    // Stage 7: `clear` sequence (`CSI H` + `CSI 2J` + `CSI 3J`) clears blocks, bumps generation, and wipes scrollback.
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("STAGE7", Duration::from_secs(5)));
    let gen7 = {
        let p = sess.pty.prompts.lock().unwrap();
        assert!(p.blocks.is_empty() && p.rows.is_empty());
        assert!(p.generation > gen5);
        p.generation
    };
    assert_eq!(
        sess.pty.term.lock().grid().history_size(),
        0,
        "CSI 3J must clear terminal scrollback"
    );

    // Stage 8: block 3, then enter alt-screen and emit RIS (`ESC c`) -> resets both screens & clears blocks.
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("STAGE8A", Duration::from_secs(5)));
    {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(p.blocks.len(), 1);
        assert_eq!(p.generation, gen7);
    }

    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("STAGE8B", Duration::from_secs(5)));
    assert!(
        !sess.pty.term.lock().mode().contains(TermMode::ALT_SCREEN),
        "ESC c (RIS) must exit alternate screen"
    );
    let gen8 = {
        let p = sess.pty.prompts.lock().unwrap();
        assert!(p.blocks.is_empty() && p.rows.is_empty());
        assert!(p.generation > gen7);
        p.generation
    };

    // Stage 9: fresh block 4 after RIS records cleanly on primary screen.
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("STAGE9", Duration::from_secs(5)));
    {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(p.generation, gen8);
        assert_eq!(p.blocks.len(), 1);
        assert_eq!(p.blocks[0].exit_code, Some(3));
    }

    // Stage 10: unsupported `?47h`/`?47l` is ignored by `alacritty_terminal`,
    // so `CSI 2J` executes on the primary screen, wipes primary viewport text,
    // clears `PromptTracker`, and bumps `generation` (no ghost blocks).
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("STAGE10", Duration::from_secs(5)));
    assert!(
        !sess.pty.term.lock().mode().contains(TermMode::ALT_SCREEN),
        "unsupported ?47 must stay on primary screen"
    );
    assert!(
        !sess.screen_text().contains("fourth-out"),
        "CSI 2J inside unsupported ?47 must erase the primary viewport"
    );
    let gen10 = {
        let p = sess.pty.prompts.lock().unwrap();
        assert!(
            p.blocks.is_empty() && p.rows.is_empty(),
            "primary-screen CSI 2J inside unsupported ?47 must wipe stale blocks and rows"
        );
        assert!(
            p.generation > gen8,
            "primary-screen CSI 2J inside unsupported ?47 must bump generation"
        );
        p.generation
    };

    // Stage 11: unpaired unsupported `?47h` / `?1047h` must NOT stick
    // `PrimaryEraseScanner` in alt-screen mode or lock out subsequent OSC 133 blocks.
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("STAGE11", Duration::from_secs(5)));
    assert!(
        !sess.pty.term.lock().mode().contains(TermMode::ALT_SCREEN),
        "unpaired ?47h / ?1047h must stay on primary screen"
    );
    assert!(
        sess.screen_text().contains("after47-out"),
        "output after unpaired ?47h / ?1047h must appear on primary viewport"
    );
    {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(p.generation, gen10);
        assert_eq!(
            p.blocks.len(),
            1,
            "fresh OSC 133 block after unpaired ?47h / ?1047h must record cleanly"
        );
        assert_eq!(p.blocks[0].exit_code, Some(9));
    }

    assert!(sess.wait_for_exit(Duration::from_secs(5)));
}

#[test]
fn command_blocks_split_chunk_alt_screen_and_primary_erase_over_real_pty() {
    let env = IsolatedEnv::new("split-chunk");
    let script = concat!(
        "stty -echo 2>/dev/null || true;",
        "printf '\\033]133;A\\007$ echo split\\n\\033]133;C\\007split-out\\n\\033]133;D;0\\007';",
        "printf 'SPLIT_READY\\n'; read d1;",
        "printf 'CHUNK1_PRE\\n\\033[?1049'; read d2;",
        "printf 'h\\033[2JALT_ACTIVE\\n'; read d3;",
        "printf '\\033[?1049lAFTER_ALT\\n'; read d4;",
        "printf 'CHUNK2_PRE\\n\\033[2'; read d5;",
        "printf 'J\\033[HAFTER_SPLIT_CLEAR\\n'; read d6;",
        "printf '\\033]133;A\\007$ echo dcs\\n\\033]133;C\\007dcs-out\\n\\033]133;D;5\\007';",
        "printf 'DCS_KEEP\\n'; read d7;",
        "printf '\\033P1$r2J\\033\\134\\033]0;title 2J\\007AFTER_DCS_OSC\\n'"
    );
    let mut sess = SyntheticPty::spawn_sh(&env, script, 80, 24, 200);

    // Block 1 recorded on primary screen.
    assert!(sess.wait_for_text("SPLIT_READY", Duration::from_secs(5)));
    let gen1 = {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(p.blocks.len(), 1);
        p.generation
    };

    // Split chunk 1: `\x1b[?1049` arrives in its own read() before `h\x1b[2J`.
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("CHUNK1_PRE", Duration::from_secs(5)));
    sess.pump_for(Duration::from_millis(40));

    // Split chunk 2: `h\x1b[2J` completes alt-screen entry and clears alt-screen only.
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("ALT_ACTIVE", Duration::from_secs(5)));
    assert!(
        sess.pty.term.lock().mode().contains(TermMode::ALT_SCREEN),
        "split ?1049 + h must enter alternate screen"
    );
    {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(
            p.blocks.len(),
            1,
            "chunk-split alt-screen CSI 2J must NOT wipe primary block 1"
        );
        assert_eq!(p.generation, gen1);
    }

    // Leave alt-screen -> primary block 1 still intact.
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("AFTER_ALT", Duration::from_secs(5)));
    assert!(!sess.pty.term.lock().mode().contains(TermMode::ALT_SCREEN));
    {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(p.blocks.len(), 1);
        assert_eq!(p.generation, gen1);
    }

    // Split primary erase: `\x1b[2` arrives in its own read(), then `J` in the next read().
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("CHUNK2_PRE", Duration::from_secs(5)));
    sess.pump_for(Duration::from_millis(40));
    {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(p.blocks.len(), 1, "incomplete CSI 2 must not clear early");
        assert_eq!(p.generation, gen1);
    }

    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("AFTER_SPLIT_CLEAR", Duration::from_secs(5)));
    let gen2 = {
        let p = sess.pty.prompts.lock().unwrap();
        assert!(
            p.blocks.is_empty() && p.rows.is_empty(),
            "chunk-split primary CSI 2J must clear blocks and rows"
        );
        assert!(p.generation > gen1);
        p.generation
    };

    // Fresh block followed by valid non-sixel DCS (`\x1bP1$r2J\x1b\\`) and OSC (`\x1b]0;title 2J\x07`):
    // block must survive and screen must not be erased.
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("DCS_KEEP", Duration::from_secs(5)));
    {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(p.blocks.len(), 1);
        assert_eq!(p.blocks[0].exit_code, Some(5));
        assert_eq!(p.generation, gen2);
    }

    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("AFTER_DCS_OSC", Duration::from_secs(5)));
    assert!(
        sess.screen_text().contains("DCS_KEEP"),
        "valid DCS/OSC payloads must not erase the terminal screen"
    );
    {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(
            p.blocks.len(),
            1,
            "valid DCS/OSC payloads must not wipe primary command blocks"
        );
        assert_eq!(p.blocks[0].exit_code, Some(5));
        assert_eq!(p.generation, gen2);
    }

    assert!(sess.wait_for_exit(Duration::from_secs(5)));
}

#[test]
fn command_blocks_caret_rail_and_badge_geometry_never_collide_with_col0() {
    let paddings = [
        0.0_f32, 1.5, 4.0, 6.0, 9.9, 10.0, 10.4, 10.6, 12.0, 14.0, 16.0, 18.0, 24.0,
    ];
    let cell_widths = [8.0_f32, 10.0, 11.5];

    for &pad_left in &paddings {
        let col0_floor = pad_left.floor().max(0.0);
        for &cell_w in &cell_widths {
            let rail = command_block_left_rail_span(pad_left, cell_w);
            if let Some((rx, rw)) = rail {
                assert!(
                    rx >= 0.0,
                    "rail x must be non-negative ({pad_left}, {cell_w})"
                );
                assert!(
                    rw > 0.0,
                    "rail width must be positive ({pad_left}, {cell_w})"
                );
                assert!(
                    rx + rw <= col0_floor,
                    "rail [{rx}, {}] must stay <= col0 floor {col0_floor} (pad={pad_left}, cw={cell_w})",
                    rx + rw
                );
            } else {
                assert!(col0_floor < 1.0);
            }

            // Badges-only caret placement (no rail reserved).
            match fold_caret_placement(pad_left, cell_w) {
                FoldCaretPlacement::LeftGutter { x } => {
                    assert_eq!(x, x.floor(), "gutter caret x must be integer-floored");
                    assert!(x >= 0.0);
                    assert!(
                        x + cell_w <= col0_floor && x + cell_w <= pad_left,
                        "gutter caret [{x}, {}] must never overlap col 0 at {pad_left}",
                        x + cell_w
                    );
                }
                FoldCaretPlacement::InlineWithBadge => {
                    assert!(
                        col0_floor < cell_w,
                        "must use left gutter when pad_left.floor() ({col0_floor}) >= cell_w ({cell_w})"
                    );
                }
            }

            // Cards-mode caret placement (reserves rail width + 2 px gap).
            let rail_reserve = rail.map(|(_, rw)| rw + 2.0).unwrap_or(0.0);
            match fold_caret_placement_with_rail(pad_left, cell_w, rail_reserve) {
                FoldCaretPlacement::LeftGutter { x } => {
                    assert_eq!(x, x.floor(), "cards gutter caret x must be integer-floored");
                    assert!(x >= 0.0);
                    assert!(
                        x + cell_w <= col0_floor && x + cell_w <= pad_left,
                        "cards gutter caret [{x}, {}] must never overlap col 0 at {pad_left}",
                        x + cell_w
                    );
                    if let Some((rx, _)) = rail {
                        assert!(
                            x + cell_w <= rx,
                            "cards gutter caret [{x}, {}] must stay left of rail at {rx}",
                            x + cell_w
                        );
                    }
                }
                FoldCaretPlacement::InlineWithBadge => {
                    assert!(col0_floor - rail_reserve < cell_w);
                }
            }

            // Right-aligned badge clamping across wide and narrow surfaces.
            for &(grid_w, surface_w, badge_w) in &[
                (80.0 * cell_w, pad_left + 80.0 * cell_w + pad_left, 56.0_f32),
                (20.0 * cell_w, pad_left + 20.0 * cell_w, 72.0_f32),
                (4.0 * cell_w, pad_left + 30.0, 64.0_f32),
            ] {
                let bx = command_block_badge_x(pad_left, grid_w, surface_w, badge_w, cell_w);
                assert!(
                    bx >= pad_left,
                    "badge x ({bx}) must never cross left of pad_left ({pad_left})"
                );
                if surface_w >= pad_left + badge_w {
                    assert!(
                        bx + badge_w <= surface_w,
                        "badge [{bx}, {}] must fit within surface_w ({surface_w})",
                        bx + badge_w
                    );
                }
            }
        }
    }
}

#[test]
fn command_blocks_live_config_reload_and_fold_owner_sync() {
    // Parse real config strings via `parse_settings_str` and verify defaults.
    let defaults = parse_settings_str("").expect("default config").config;
    assert_eq!(defaults.command_blocks, CommandBlocksMode::Badges);
    assert!(!defaults.command_badges);
    assert!(!defaults.command_fold);

    let cards_on =
        parse_settings_str("command_badges = true\ncommand_blocks = cards\ncommand_fold = true\n")
            .expect("cards config")
            .config;
    assert_eq!(cards_on.command_blocks, CommandBlocksMode::Cards);
    assert!(cards_on.command_badges);
    assert!(cards_on.command_fold);

    let blocks_off = parse_settings_str("command_blocks = off\n")
        .expect("off config")
        .config;
    assert_eq!(blocks_off.command_blocks, CommandBlocksMode::Off);

    let fold_off = parse_settings_str("command_fold = false\n")
        .expect("fold off config")
        .config;
    assert!(!fold_off.command_fold);

    // Chrome gating contract stays intact on primary vs alt screen.
    assert_eq!(
        command_blocks_chrome_enabled(CommandBlocksMode::Cards, true, true, false),
        (true, true, true)
    );
    assert_eq!(
        command_blocks_chrome_enabled(CommandBlocksMode::Cards, true, true, true),
        (false, false, false)
    );
    assert_eq!(
        command_blocks_chrome_enabled(CommandBlocksMode::Off, true, true, false),
        (false, false, false)
    );

    // Exercise live config reload transitions on real `Config` + `FoldState`.
    let mut live = defaults;
    let mut folds = FoldState::default();
    folds.toggle(4);

    // No-op reload returns false and preserves folds.
    let cur_blocks = live.command_blocks;
    let cur_badges = live.command_badges;
    let cur_fold = live.command_fold;
    assert!(!apply_command_blocks_reload(
        &mut live, &mut folds, cur_blocks, cur_badges, cur_fold,
    ));
    assert!(folds.is_folded(4));

    // Enabling badges + cards + folding returns true.
    assert!(apply_command_blocks_reload(
        &mut live,
        &mut folds,
        cards_on.command_blocks,
        cards_on.command_badges,
        cards_on.command_fold,
    ));
    assert_eq!(live.command_blocks, CommandBlocksMode::Cards);
    assert!(live.command_badges);
    assert!(live.command_fold);
    assert!(folds.is_folded(4));

    // Disabling `command_fold` when folds exist clears them and returns true.
    assert!(apply_command_blocks_reload(
        &mut live,
        &mut folds,
        cards_on.command_blocks,
        cards_on.command_badges,
        fold_off.command_fold,
    ));
    assert!(!live.command_fold);
    assert!(!folds.any());

    // Re-enable `command_fold` with NO active folds, then disable again: MUST still return true so carets redraw.
    assert!(apply_command_blocks_reload(
        &mut live,
        &mut folds,
        CommandBlocksMode::Cards,
        true,
        true,
    ));
    assert!(!folds.any());
    assert!(apply_command_blocks_reload(
        &mut live,
        &mut folds,
        CommandBlocksMode::Cards,
        true,
        false,
    ));

    // Switching `command_blocks = off` clears active folds and returns true.
    assert!(apply_command_blocks_reload(
        &mut live,
        &mut folds,
        CommandBlocksMode::Badges,
        true,
        true,
    ));
    folds.toggle(11);
    assert!(folds.is_folded(11));
    assert!(apply_command_blocks_reload(
        &mut live,
        &mut folds,
        blocks_off.command_blocks,
        true,
        true,
    ));
    assert_eq!(live.command_blocks, CommandBlocksMode::Off);
    assert!(!folds.any());

    // Exercise `sync_fold_owner` across same-owner, generation bump, tab switch, and pane switch.
    let mut owner = (1usize, 0x1000usize, 0u64);
    folds.toggle(8);
    assert!(!sync_fold_owner(&mut folds, &mut owner, (1, 0x1000, 0)));
    assert!(folds.is_folded(8));

    // Generation bump (primary-screen clear in same tab/pane).
    assert!(sync_fold_owner(&mut folds, &mut owner, (1, 0x1000, 1)));
    assert!(!folds.any());
    assert_eq!(owner, (1, 0x1000, 1));

    // Tab switch (different active tab id).
    folds.toggle(12);
    assert!(sync_fold_owner(&mut folds, &mut owner, (2, 0x1000, 1)));
    assert!(!folds.any());
    assert_eq!(owner, (2, 0x1000, 1));

    // Pane switch within same tab (different `prompts` Arc pointer).
    folds.toggle(15);
    assert!(sync_fold_owner(&mut folds, &mut owner, (2, 0x2000, 1)));
    assert!(!folds.any());
    assert_eq!(owner, (2, 0x2000, 1));
}

#[test]
fn command_blocks_scroll_alignment_below_and_at_scrollback_cap_and_cards_non_overlap() {
    let env = IsolatedEnv::new("scroll-cap-cards");
    let script = concat!(
        "stty -echo 2>/dev/null || true;",
        "i=1; while [ \"$i\" -le 40 ]; do printf 'FILL-%02d\\n' \"$i\"; i=$((i + 1)); done;",
        "printf '\\033]133;A\\007P1$ \\033]133;B\\007cmd1\\033]133;C\\007\\nOUT1-A\\nOUT1-B\\nOUT1-C\\n\\033]133;D;0\\007';",
        "printf '\\033]133;A\\007P2$ \\033]133;B\\007true\\033]133;C\\007\\n\\033]133;D;0\\007';",
        "printf '\\033]133;A\\007P3$ \\033]133;B\\007cmd3\\033]133;C\\007\\nOUT3-A\\nOUT3-B\\n\\033]133;D;2\\007';",
        "printf 'CAP_READY1\\n'; read d1;",
        "j=1; while [ \"$j\" -le 14 ]; do printf 'MORE-%02d\\n' \"$j\"; j=$((j + 1)); done;",
        "printf 'CAP_READY2\\n'"
    );
    let mut sess = SyntheticPty::spawn_sh(&env, script, 80, 10, 25);

    assert!(sess.wait_for_text("CAP_READY1", Duration::from_secs(5)));
    assert_eq!(
        sess.pty.term.lock().grid().history_size(),
        25,
        "40 filler lines must saturate the 25-line scrollback cap"
    );

    let (cmd1_id, cmd3_id) = {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(p.blocks.len(), 3, "expected 3 recorded command blocks");
        let (c1, c2, c3) = (&p.blocks[0], &p.blocks[1], &p.blocks[2]);
        let (c1_out, c1_end) = (c1.output_row.unwrap(), c1.end_row.unwrap());
        let (c2_out, c2_end) = (c2.output_row.unwrap(), c2.end_row.unwrap());
        let (c3_out, c3_end) = (c3.output_row.unwrap(), c3.end_row.unwrap());

        assert!(c1.prompt_row < c1_out && c1_out < c1_end);
        assert!(c2.prompt_row < c2_end && c2_out == c2_end);
        assert!(c3.prompt_row < c3_out && c3_out < c3_end);
        assert_eq!(c1.end_row, Some(c2.prompt_row));
        assert_eq!(c2.end_row, Some(c3.prompt_row));
        assert_eq!(c1.exit_code, Some(0));
        assert_eq!(c2.exit_code, Some(0));
        assert_eq!(c3.exit_code, Some(2));

        // Cards chrome bands must never overlap into the next command, and
        // no-output cmd2 still gets a 1-row card on its own prompt row.
        let spans = command_block_chrome_spans(&p.blocks, 0, 10);
        assert_eq!(spans.len(), 3);
        assert!(spans[0].1 <= spans[1].0, "card 1 must not overlap card 2");
        assert!(spans[1].1 <= spans[2].0, "card 2 must not overlap card 3");
        assert_eq!(
            spans[1].1 - spans[1].0,
            1,
            "no-output command gets a 1-row card"
        );

        // Output selection excludes prompt row and excludes the next prompt row.
        let (sel_start, sel_end) =
            command_block_output_selection_points(c1.prompt_row, c1_out, c1_end, 80, -25, 9)
                .expect("cmd1 output should be selectable");
        assert_eq!(sel_start, Point::new(Line(c1_out), Column(0)));
        assert_eq!(sel_end, Point::new(Line(c1_end - 1), Column(79)));
        assert!(
            command_block_output_selection_points(c2.prompt_row, c2_out, c2_end, 80, -25, 9)
                .is_none(),
            "no-output command must have no selectable output range"
        );

        (c1.id, c3.id)
    };

    // Fold cmd1 by its stable id BEFORE pushing more scrolled lines at the cap.
    let mut folds = FoldState::default();
    assert!(folds.toggle(cmd1_id));

    // Push 15 more scrolled lines AT THE CAP (`history_size()` stays 25).
    sess.pty.write(b"\n".to_vec());
    assert!(sess.wait_for_text("CAP_READY2", Duration::from_secs(5)));
    assert!(sess.wait_for_exit(Duration::from_secs(5)));
    assert_eq!(
        sess.pty.term.lock().grid().history_size(),
        25,
        "history_size must stay at cap 25 after extra output"
    );

    let (c1_prompt, c1_out, c1_end, c2_prompt, c3_prompt) = {
        let p = sess.pty.prompts.lock().unwrap();
        assert_eq!(p.blocks.len(), 3);
        let (c1, c2, c3) = (&p.blocks[0], &p.blocks[1], &p.blocks[2]);
        assert_eq!(c1.id, cmd1_id);
        assert_eq!(c3.id, cmd3_id);
        assert!(
            c1.prompt_row < 0,
            "cmd1 must have shifted into negative scrollback at cap, got {}",
            c1.prompt_row
        );
        assert_eq!(c1.end_row, Some(c2.prompt_row));
        assert_eq!(c2.end_row, Some(c3.prompt_row));
        (
            c1.prompt_row,
            c1.output_row.unwrap(),
            c1.end_row.unwrap(),
            c2.prompt_row,
            c3.prompt_row,
        )
    };

    // Real `Term::grid()` lines at the shifted negative coordinates must match exact text.
    assert!(
        sess.grid_line_text(Line(c1_prompt)).contains("P1$ cmd1"),
        "Line({c1_prompt}) should hold cmd1 prompt, got {:?}",
        sess.grid_line_text(Line(c1_prompt))
    );
    assert!(
        sess.grid_line_text(Line(c1_out)).contains("OUT1-A"),
        "Line({c1_out}) should hold cmd1 first output line, got {:?}",
        sess.grid_line_text(Line(c1_out))
    );
    assert!(
        sess.grid_line_text(Line(c2_prompt)).contains("P2$ true"),
        "Line({c2_prompt}) should hold cmd2 prompt, got {:?}",
        sess.grid_line_text(Line(c2_prompt))
    );
    assert!(
        sess.grid_line_text(Line(c3_prompt)).contains("P3$ cmd3"),
        "Line({c3_prompt}) should hold cmd3 prompt, got {:?}",
        sess.grid_line_text(Line(c3_prompt))
    );

    // Scroll display upward by 12 lines (`Scroll::Delta(12)`): cmd3 moves into `0..10`
    // and matches the exact visible viewport row `prompt_row + display_offset`.
    {
        let mut term = sess.pty.term.lock();
        term.scroll_display(Scroll::Delta(12));
        assert_eq!(term.grid().display_offset(), 12);
    }
    let vp_c3 = c3_prompt + 12;
    assert!(
        (0..10).contains(&vp_c3),
        "Scroll::Delta(12) must place cmd3 in viewport 0..10, got {vp_c3}"
    );
    let screen12: Vec<String> = sess.screen_text().lines().map(str::to_string).collect();
    assert!(
        screen12[vp_c3 as usize].contains("P3$ cmd3"),
        "viewport row {vp_c3} must match cmd3 prompt, got {:?}",
        screen12[vp_c3 as usize]
    );

    // Scroll further so cmd1 itself sits inside `0..10`, verifying viewport row
    // `cmd1.prompt_row + display_offset`, non-overlapping Cards, stable fold id,
    // gutter hit-testing, and exact output selection.
    let disp_for_c1 = {
        let mut term = sess.pty.term.lock();
        let extra = (-c1_prompt + 1) - term.grid().display_offset() as i32;
        term.scroll_display(Scroll::Delta(extra));
        term.grid().display_offset() as i32
    };
    let vp_c1 = c1_prompt + disp_for_c1;
    assert!(
        (0..10).contains(&vp_c1),
        "cmd1 viewport row must be in 0..10, got {vp_c1}"
    );
    let screen_c1: Vec<String> = sess.screen_text().lines().map(str::to_string).collect();
    assert!(
        screen_c1[vp_c1 as usize].contains("P1$ cmd1"),
        "viewport row {vp_c1} must match cmd1 prompt, got {:?}",
        screen_c1[vp_c1 as usize]
    );
    assert!(
        screen_c1[(c1_out + disp_for_c1) as usize].contains("OUT1-A"),
        "viewport row {} must match cmd1 output, got {:?}",
        c1_out + disp_for_c1,
        screen_c1[(c1_out + disp_for_c1) as usize]
    );

    let p = sess.pty.prompts.lock().unwrap();
    let spans = command_block_chrome_spans(&p.blocks, disp_for_c1, 10);
    assert_eq!(spans.len(), 3);
    assert!(spans[0].1 <= spans[1].0 && spans[1].1 <= spans[2].0);
    assert_eq!(spans[1].1 - spans[1].0, 1);

    // FoldState keyed by cmd1_id stayed attached to cmd1 across 15 scrolled lines at cap!
    let fold_spans = command_block_fold_spans(&p.blocks, &folds, disp_for_c1, 10);
    assert_eq!(
        fold_spans,
        vec![(
            (c1_out + disp_for_c1) as usize,
            (c1_end + disp_for_c1) as usize,
            3
        )]
    );

    // Gutter hit-test and output selection respect half-open bounds in scrollback.
    assert_eq!(
        command_block_at_grid_line(&p.blocks, c1_prompt),
        Some(cmd1_id)
    );
    assert_eq!(command_block_at_grid_line(&p.blocks, c2_prompt), None);
    assert_eq!(
        command_block_at_grid_line(&p.blocks, c3_prompt),
        Some(cmd3_id)
    );
    let (sel_start, sel_end) =
        command_block_output_selection_points(c1_prompt, c1_out, c1_end, 80, -25, 9)
            .expect("scrollback cmd1 output selectable");
    assert_eq!(sel_start, Point::new(Line(c1_out), Column(0)));
    assert_eq!(sel_end, Point::new(Line(c1_end - 1), Column(79)));
}

#[test]
fn command_blocks_split_fold_guard_gutter_y_bounds_and_badgeless_caret_affordance() {
    // 1) Split-pane ToggleFold guard: always false when `is_split == true`,
    //    true in single-pane primary whenever `command_fold && mode != Off`.
    for mode in [
        CommandBlocksMode::Off,
        CommandBlocksMode::Badges,
        CommandBlocksMode::Cards,
    ] {
        for badges in [false, true] {
            for fold in [false, true] {
                for alt in [false, true] {
                    assert!(
                        !can_toggle_command_fold(mode, badges, fold, alt, true),
                        "split pane must always block ToggleFold ({mode:?}, {badges}, {fold}, {alt})"
                    );
                    let expected_single = mode != CommandBlocksMode::Off && fold && !alt;
                    assert_eq!(
                        can_toggle_command_fold(mode, badges, fold, alt, false),
                        expected_single,
                        "single-pane ToggleFold mismatch ({mode:?}, {badges}, {fold}, {alt})"
                    );
                }
            }
        }
    }

    // 2) Gutter click vertical + horizontal grid bounds (no clamping into row 0 / rows - 1).
    let (pad_l, pad_t, tab_h, cell_h, rows) = (12.0, 8.0, 32.0, 20.0, 10_usize);
    // grid_top = 40.0, grid_bottom = 240.0
    assert_eq!(
        gutter_click_viewport_row(5.0, 12.0, pad_l, pad_t, tab_h, cell_h, rows),
        None,
        "tab strip y must be rejected"
    );
    assert_eq!(
        gutter_click_viewport_row(5.0, 39.9, pad_l, pad_t, tab_h, cell_h, rows),
        None,
        "top padding y must be rejected"
    );
    assert_eq!(
        gutter_click_viewport_row(5.0, 240.0, pad_l, pad_t, tab_h, cell_h, rows),
        None,
        "bottom padding / status bar y must be rejected"
    );
    assert_eq!(
        gutter_click_viewport_row(5.0, 265.0, pad_l, pad_t, tab_h, cell_h, rows),
        None,
        "below-grid status bar y must be rejected"
    );
    assert_eq!(
        gutter_click_viewport_row(-1.0, 100.0, pad_l, pad_t, tab_h, cell_h, rows),
        None,
        "negative x must be rejected"
    );
    assert_eq!(
        gutter_click_viewport_row(12.0, 100.0, pad_l, pad_t, tab_h, cell_h, rows),
        None,
        "grid interior x >= pad_l must be rejected"
    );
    assert_eq!(
        gutter_click_viewport_row(0.0, 40.0, pad_l, pad_t, tab_h, cell_h, rows),
        Some(0)
    );
    assert_eq!(
        gutter_click_viewport_row(11.9, 59.9, pad_l, pad_t, tab_h, cell_h, rows),
        Some(0)
    );
    assert_eq!(
        gutter_click_viewport_row(6.0, 60.0, pad_l, pad_t, tab_h, cell_h, rows),
        Some(1)
    );
    assert_eq!(
        gutter_click_viewport_row(6.0, 239.9, pad_l, pad_t, tab_h, cell_h, rows),
        Some(9)
    );

    // 3) Badgeless fold-caret affordance (`command_badges = false, command_fold = true`):
    //    - wide pad_left -> left-gutter caret with no badge text
    //    - narrow pad_left -> right-aligned standalone dim caret (`▾` / `▸`, no exit badge)
    assert_eq!(
        plan_prompt_row_render("", true, false, FoldCaretPlacement::LeftGutter { x: 4.0 }),
        PromptRowRender {
            gutter_caret: Some((4.0, '\u{25BE}')),
            right_text: None,
            use_dim_color_for_right: false,
        }
    );
    assert_eq!(
        plan_prompt_row_render("", true, true, FoldCaretPlacement::LeftGutter { x: 4.0 }),
        PromptRowRender {
            gutter_caret: Some((4.0, '\u{25B8}')),
            right_text: None,
            use_dim_color_for_right: false,
        }
    );
    assert_eq!(
        plan_prompt_row_render("", true, false, FoldCaretPlacement::InlineWithBadge),
        PromptRowRender {
            gutter_caret: None,
            right_text: Some("\u{25BE}".to_string()),
            use_dim_color_for_right: true,
        }
    );
    assert_eq!(
        plan_prompt_row_render("", true, true, FoldCaretPlacement::InlineWithBadge),
        PromptRowRender {
            gutter_caret: None,
            right_text: Some("\u{25B8}".to_string()),
            use_dim_color_for_right: true,
        }
    );

    // 4) Cards-mode placement matrix across badgeless & badged foldable rows:
    //    every padding/cell-width combination produces a visible caret strictly
    //    separated from both the left accent rail and col 0, and badgeless rows
    //    never leak exit-status glyphs.
    for &pad_left in &[0.0_f32, 4.0, 10.4, 14.0, 16.0, 24.0] {
        for &cell_w in &[8.0_f32, 10.0, 11.5] {
            let rail = command_block_left_rail_span(pad_left, cell_w);
            let rail_reserve = rail.map(|(_, rw)| rw + 2.0).unwrap_or(0.0);
            let placement = fold_caret_placement_with_rail(pad_left, cell_w, rail_reserve);
            let grid_w = 80.0 * cell_w;
            let surface_w = pad_left + grid_w + pad_left;

            for folded in [false, true] {
                let expected_caret = if folded { '\u{25B8}' } else { '\u{25BE}' };

                // Badgeless foldable row: caret in left gutter OR standalone on right.
                let badgeless = plan_prompt_row_render("", true, folded, placement);
                match (badgeless.gutter_caret, badgeless.right_text) {
                    (Some((gx, ch)), None) => {
                        assert_eq!(ch, expected_caret);
                        assert!(gx >= 0.0 && gx + cell_w <= pad_left.floor());
                        if let Some((rx, _)) = rail {
                            assert!(gx + cell_w <= rx);
                        }
                        assert!(!badgeless.use_dim_color_for_right);
                    }
                    (None, Some(rt)) => {
                        assert_eq!(rt, expected_caret.to_string());
                        assert!(badgeless.use_dim_color_for_right);
                        let tw = rt.chars().count() as f32 * cell_w;
                        let bx = command_block_badge_x(pad_left, grid_w, surface_w, tw, cell_w);
                        assert!(bx >= pad_left && bx + tw <= surface_w);
                    }
                    other => panic!("unexpected badgeless cards render plan: {other:?}"),
                }

                // Badged foldable row: keeps exit badge and never loses fold caret.
                let badged = plan_prompt_row_render("\u{2713} 820ms", true, folded, placement);
                let rt = badged
                    .right_text
                    .expect("badged row must render right_text");
                assert!(rt.contains('\u{2713}'));
                assert!(!badged.use_dim_color_for_right);
                match badged.gutter_caret {
                    Some((gx, ch)) => {
                        assert_eq!(ch, expected_caret);
                        assert!(gx >= 0.0 && gx + cell_w <= pad_left.floor());
                    }
                    None => {
                        assert!(rt.starts_with(expected_caret));
                    }
                }
                let tw = rt.chars().count() as f32 * cell_w;
                let bx = command_block_badge_x(pad_left, grid_w, surface_w, tw, cell_w);
                assert!(bx >= pad_left && bx + tw <= surface_w);
            }
        }
    }
}
