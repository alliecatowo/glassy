//! PTY read/parse loop: owns the PTY fd, waits on it with polling, reads bytes,
//! taps OSC/image sequences, and feeds the rest to the VT parser.

use std::io::{Read, Write};
use std::num::NonZeroUsize;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event, EventListener, OnResize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::Term;
use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite};
use alacritty_terminal::vte::ansi::Processor;
use polling::{Event as PollEvent, Events, PollMode, Poller};

use super::scan;
use crate::image::ImageStore;
use crate::pty::{EventProxy, LoopMsg, PromptTracker};

/// Maximum time to hold a synchronized-output buffer before forcibly waking the
/// UI. 16 ms gives ~1 frame at 60 Hz; applications should close the bracket well
/// within this, but we never stall longer.
const SYNC_TIMEOUT: Duration = Duration::from_millis(16);

/// PTY read buffer size. 64 KiB is large enough to drain the kernel pipe buffer
/// (also 64 KiB on Linux) in a single syscall; smaller reads would need more
/// round-trips for high-throughput commands like `cat big_file`.
pub(crate) const PTY_READ_BUF: usize = 65536;

/// Maximum number of simultaneously queued [`polling::Event`]s; one is always
/// enough since we register a single fd (the PTY master).
pub(crate) const PTY_POLL_EVENTS_CAP: usize = 64;

/// Stack size for the PTY reader thread. The default per-thread stack (8 MiB on
/// Linux) is far larger than the read/parse loop needs: the loop has no deep
/// recursion and only uses stack for the fixed-size read buffer plus a handful of
/// local variables. 256 KiB is ample and cuts the per-session RSS footprint.
pub(crate) const PTY_THREAD_STACK: usize = 256 * 1024; // 256 KiB

/// Input bound for the child that the kernel has not accepted yet.
///
/// The master fd is non-blocking, so `write` may take only part of a buffer or
/// fail with `WouldBlock`; whatever is left stays queued here until the poller
/// reports the fd writable again.
#[derive(Default)]
pub(crate) struct PendingInput {
    queue: std::collections::VecDeque<std::borrow::Cow<'static, [u8]>>,
    /// Bytes of the front chunk already written.
    offset: usize,
}

impl PendingInput {
    pub(crate) fn push(&mut self, bytes: std::borrow::Cow<'static, [u8]>) {
        if !bytes.is_empty() {
            self.queue.push_back(bytes);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.queue.clear();
        self.offset = 0;
    }

    /// Write as much as `w` accepts. `Ok(())` means drained or would-block
    /// (check `is_empty`); `Err` is a hard error.
    pub(crate) fn flush<W: Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        while let Some(front) = self.queue.front() {
            match w.write(&front[self.offset..]) {
                Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.offset += n;
                    if self.offset >= front.len() {
                        self.queue.pop_front();
                        self.offset = 0;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// PTY read/parse loop: waits on the master fd, drains control messages, reads
/// available bytes, taps image/OSC sequences, and feeds the rest to the VT parser.
///
/// New VT features handled here (beyond alacritty_terminal's own parser):
///
/// **modifyOtherKeys** (XTMODKEYS, `CSI > 4 ; N m`): alacritty_terminal 0.26
/// does not implement `set_modify_other_keys`, so we scan VT byte runs for the
/// sequence and forward a `UserEvent::ModifyOtherKeys` to the UI thread, which
/// updates `App::modify_other_keys`; `encode_key` then uses that state.
///
/// **Synchronized Output** (DECSET 2026, `CSI ? 2026 h/l`): when an
/// application opens a synchronized update (`?2026h`) we hold the UI wakeup
/// until the matching `?2026l` end marker or at most `SYNC_TIMEOUT` (16 ms),
/// whichever comes first. This avoids waking the renderer mid-frame and tearing
/// complex full-screen redraws. The VT parser still receives all bytes eagerly
/// (so terminal state stays up to date) — we only delay the `Wakeup` event.
// `pub(crate)`, not `pub`: only `Pty::spawn` (src/pty/mod.rs) calls this. It was
// harmlessly `pub` pre-[lib] (the crate was bin-only, so nothing outside
// glassy itself could reach it regardless); now that `src/lib.rs` makes `pty`
// a real crate-root-public module, `pub` here would leak the `pub(crate)`
// `LoopMsg` type through a public signature (`private_interfaces` lint).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_loop(
    mut pty: tty::Pty,
    term: Arc<FairMutex<Term<EventProxy>>>,
    proxy: EventProxy,
    rx: Receiver<LoopMsg>,
    poller: Arc<Poller>,
    images: Arc<FairMutex<ImageStore>>,
    prompts: Arc<Mutex<PromptTracker>>,
    overline: Arc<Mutex<crate::pty::overline::OverlineTracker>>,
    sync_active: Arc<AtomicBool>,
    last_history: Arc<AtomicUsize>,
) {
    let mut processor: Processor = Processor::new();
    let mut tap = crate::image::StreamTap::new();

    let fd = pty.reader().as_raw_fd();
    // Keep the master NON-blocking. Input is queued in `pending_input` and drained
    // opportunistically (see `PendingInput`); a blocking `write_all` here would
    // stop us reading the child's output, and a child blocked writing output
    // stops reading our input: a deadlock on large pastes.
    let _ = rustix::io::ioctl_fionbio(unsafe { BorrowedFd::borrow_raw(fd) }, true);
    let mut pending_input = PendingInput::default();
    // Whether writable interest is currently registered with the poller.
    let mut want_write = false;
    let mode = if poller.supports_level() {
        PollMode::Level
    } else {
        PollMode::Oneshot
    };
    // Register BOTH the PTY master fd AND alacritty_terminal's SIGCHLD signal
    // pipe via `EventedReadWrite::register` so child exits are detected even
    // when a background job still holds the slave PTY fd open.
    // SAFETY: `pty` is owned by this thread for the whole loop; we deregister
    // it from the poller before `pty` is dropped at return.
    if unsafe { pty.register(&poller, PollEvent::readable(0), mode) }.is_err() {
        return;
    }

    let mut events = Events::with_capacity(NonZeroUsize::new(PTY_POLL_EVENTS_CAP).unwrap());
    let mut buf = vec![0u8; PTY_READ_BUF];
    let mut last_alt = false;
    // Set true only on the paths that actually mean the child is gone (EOF / read
    // error / SIGCHLD ChildEvent::Exited). A transient poller error or a UI-initiated
    // shutdown must NOT report a child exit, which would wrongly close the session.
    let mut child_exited = false;

    // ---- Synchronized output state (DECSET 2026) --------------------------------
    // `sync_open` reflects the boolean DECSET 2026 mode (`?2026h` = true, `?2026l`
    // = false), reconciled with vte's own internal sync buffer so even escape
    // sequences split across reads are handled accurately.
    let mut sync_open = false;
    let mut sync_deadline: Option<Instant> = None;
    // Tracks whether any terminal data was processed while synchronized output
    // was active (so we emit Wakeup once the bracket closes or times out).
    let mut sync_pending_wakeup = false;
    // ---- End sync state ---------------------------------------------------------

    // ---- OSC 133 command-zone capture -------------------------------------------
    // The grid point recorded at the last `133;B` (command start). When the
    // matching `133;C` (command executed) arrives we read the command the user
    // typed from the grid between this point and the cursor. `None` between a `C`
    // and the next `B` (no command being typed). See `super::cmdzone`.
    let mut cmd_start: Option<super::cmdzone::CmdStart> = None;
    // The command text captured at the last `133;C`, kept until the matching
    // `133;D` so the command-finish desktop notification can name the command
    // that finished. Cleared when `D` consumes it (or overwritten by the next C).
    let mut last_command: Option<String> = None;
    // "First protocol wins" guard between OSC 133 and OSC 633 (the VS Code /
    // iTerm2-flavored superset carrying the identical A/B/C/D mark set): the
    // first mark of either family locks in this session's source; marks from
    // the other family are then ignored so a shell sourcing both integrations
    // never double-counts a command block. See `image::MarkSourceGuard`.
    let mut mark_guard = crate::image::MarkSourceGuard::default();
    // The literal command line reported by an OSC 633;E ("VS Code shell-
    // integration") sequence, kept until the matching `C` mark consumes it in
    // place of glassy's own grid-scrape. `None` when no 633;E has arrived since
    // the last `C` (either a 133-only session, or between commands).
    let mut pending_e_cmdline: Option<String> = None;
    // ---- End command-zone capture -----------------------------------------------

    'main: loop {
        // Compute the poll timeout: while inside a sync bracket (tracked either
        // by our DECSET 2026 scanner or by vte's internal sync buffer), wake at
        // the earliest deadline so we never stall the UI or trap buffered bytes.
        let now = Instant::now();
        let glassy_deadline = if sync_open { sync_deadline } else { None };
        let vte_deadline = processor.sync_timeout().sync_timeout();
        let next_deadline = match (glassy_deadline, vte_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let timeout = next_deadline.map(|d| d.saturating_duration_since(now));

        events.clear();
        if poller.wait(&mut events, timeout).is_err() {
            break;
        }

        // Check for sync timeout expiry: if either our deadline or vte's own
        // sync timeout elapsed, flush vte's internal sync buffer via
        // `processor.stop_sync` (otherwise bytes buffered inside vte after an
        // unclosed `?2026h` would stay trapped invisible!), clear sync_active,
        // and wake the UI.
        let now = Instant::now();
        let glassy_expired = sync_open && sync_deadline.is_some_and(|d| now >= d);
        let vte_expired = processor
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|d| now >= d);
        if glassy_expired || vte_expired {
            let mut flushed_vte = false;
            if processor.sync_timeout().sync_timeout().is_some() {
                let mut t = term.lock();
                processor.stop_sync(&mut *t);
                let alt = t
                    .mode()
                    .contains(alacritty_terminal::term::TermMode::ALT_SCREEN);
                let hist = t.grid().history_size();
                let prev_hist = last_history.load(Ordering::Relaxed);
                if alt != last_alt {
                    last_alt = alt;
                } else if hist > prev_hist {
                    images.lock().scrolled(hist - prev_hist, hist);
                }
                last_history.store(hist, Ordering::Relaxed);
                flushed_vte = true;
            }
            sync_open = false;
            sync_deadline = None;
            sync_active.store(false, Ordering::Release);
            if sync_pending_wakeup || flushed_vte {
                sync_pending_wakeup = false;
                EventListener::send_event(&proxy, Event::Wakeup);
            }
        }

        // Drain control messages (input/resize/shutdown).
        loop {
            match rx.try_recv() {
                Ok(LoopMsg::Input(b)) => pending_input.push(b),
                Ok(LoopMsg::Resize(ws)) => {
                    pty.on_resize(ws);
                }
                Ok(LoopMsg::Shutdown) => {
                    child_exited = false;
                    break 'main;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    child_exited = false;
                    break 'main;
                }
            }
        }

        // Flush queued input as far as the kernel accepts it, without blocking.
        if !pending_input.is_empty() && pending_input.flush(pty.writer()).is_err() {
            // A hard write error (EIO once the child is gone) is surfaced by the
            // read side as EOF/error; drop the queue so we don't spin on it.
            pending_input.clear();
        }

        // Read pending output if the poller woke with any readable fd (PTY
        // master or SIGCHLD pipe; on a pure SIGCHLD wake with no buffered
        // output, the non-blocking read returns WouldBlock immediately).
        if events.iter().any(|ev| ev.readable) {
            // Process up to one chunk per poll turn normally, or drain any
            // remaining kernel-buffered output once `ChildEvent::Exited` fires.
            let mut drain_budget = 1usize;
            let mut saw_child_exit = false;
            loop {
                let mut got_eof_or_err = false;
                if drain_budget > 0 {
                    drain_budget -= 1;
                    match pty.reader().read(&mut buf) {
                        Ok(0) => {
                            child_exited = true; // EOF: child gone
                            break 'main;
                        }
                        Ok(n) => {
                            // Tap inline-image (kitty graphics) sequences out of the
                            // stream, yielding VT byte runs interleaved with image display
                            // points. Advance the parser for each run, then anchor each
                            // image at the cursor cell it occupies at that point.
                            let tap_events = tap.process(&buf[..n], &images);
                            // Audited (w15 alacritty-surface, FairMutex item): the
                            // PTY thread's own lock stays fair, and is already taken
                            // once per `read()` (covering every tap event below), not
                            // per tiny VT op — so there is no tight relock loop for the
                            // render thread to be starved by. Left as-is, per the
                            // audit's "leave PTY-thread sites alone" guidance.
                            let mut term = term.lock();
                            let mut did_process = false;

                            for ev in tap_events {
                                match ev {
                                    crate::image::TapEvent::Vt(bytes) => {
                                        // ---- modifyOtherKeys interception ----------------
                                        // Scan for `CSI > 4 ; N m` before feeding to the
                                        // alacritty parser (which ignores the sequence).
                                        // Forward the level to the UI thread so encode_key
                                        // can emit the CSI 27 ; mods ; code ~ form.
                                        if let Some(level) = scan::scan_modify_other_keys(&bytes) {
                                            proxy.send_user(
                                                crate::pty::UserEvent::ModifyOtherKeys(
                                                    proxy.id, level,
                                                ),
                                            );
                                        }
                                        // SGR-Pixel mouse mode (DECSET 1016): alacritty does
                                        // not model it, so intercept the toggle and forward
                                        // the new state so report_mouse can encode pixel
                                        // coordinates instead of cell coordinates.
                                        if let Some(on) = scan::scan_sgr_pixel_1016(&bytes) {
                                            proxy.send_user(crate::pty::UserEvent::SgrPixelMouse(
                                                proxy.id, on,
                                            ));
                                        }
                                        // Detect SGR 5/6 (text blink) in the byte stream.
                                        // alacritty_terminal silently ignores these attrs, so
                                        // we intercept here and arm the UI's text-blink timer.
                                        let has_blink_sgr = scan::scan_has_blink_sgr(&bytes);
                                        if has_blink_sgr {
                                            proxy.send_user(
                                                crate::pty::UserEvent::TextBlinkPresent(proxy.id),
                                            );
                                        }

                                        // ---- Synchronized output interception ------------
                                        // Track boolean DECSET 2026 state (`?2026h` / `?2026l`)
                                        // in stream order. Reconciled below with vte's own
                                        // internal sync buffer (`processor.sync_timeout()`).
                                        match scan::scan_sync_2026_state(&bytes) {
                                            Some(true) => {
                                                if !sync_open {
                                                    sync_deadline =
                                                        Some(Instant::now() + SYNC_TIMEOUT);
                                                }
                                                sync_open = true;
                                                sync_active.store(true, Ordering::Release);
                                            }
                                            Some(false) => {
                                                sync_open = false;
                                                sync_deadline = None;
                                                sync_active.store(false, Ordering::Release);
                                            }
                                            None => {}
                                        }

                                        // A full screen erase (CSI 2J / 3J) or terminal
                                        // reset (RIS, ESC c) wipes the content images sit
                                        // on, so drop placements at that point in the
                                        // stream (ordered: images later in this read
                                        // survive, since the tap split them into their own
                                        // Display events after this Vt run).
                                        if scan::clears_screen(&bytes) {
                                            images.lock().delete(0);
                                            // The erase also wipes any cells overline sat
                                            // on, so drop overline coverage too.
                                            if let Ok(mut o) = overline.lock() {
                                                o.clear();
                                            }
                                            // The erase also wipes any SGR 5/6 blinking
                                            // cells, so disarm the UI's text-blink timer —
                                            // UNLESS this same burst also re-introduced blink
                                            // (clear-then-reblink), in which case the
                                            // TextBlinkPresent above already armed it and we
                                            // must not cancel that.
                                            if !has_blink_sgr {
                                                proxy.send_user(
                                                    crate::pty::UserEvent::TextBlinkCleared(
                                                        proxy.id,
                                                    ),
                                                );
                                            }
                                        }
                                        // Feed the bytes through the overline tracker,
                                        // which advances the real parser while recording
                                        // SGR 53 overline coverage (alacritty has no
                                        // overline flag). Falls back to a plain advance for
                                        // streams with no overline activity.
                                        if let Ok(mut o) = overline.lock() {
                                            o.advance(&mut *term, &mut processor, &bytes);
                                        } else {
                                            processor.advance(&mut *term, &bytes);
                                        }
                                        // Reconcile with vte's internal sync buffer:
                                        // 1) If our scanner saw `?2026l` (including combined
                                        //    forms like `?1004;2026l` that vte's literal ESU
                                        //    matcher skips), flush vte immediately.
                                        // 2) If vte entered sync via a `?2026h` split across
                                        //    two reads that our single-chunk scanner couldn't
                                        //    see, mirror that into `sync_open` / `sync_active`.
                                        let vte_in_sync =
                                            processor.sync_timeout().sync_timeout().is_some();
                                        if !sync_open && vte_in_sync {
                                            if scan::scan_sync_2026_state(&bytes) == Some(false) {
                                                processor.stop_sync(&mut *term);
                                            } else {
                                                sync_open = true;
                                                sync_deadline.get_or_insert_with(|| {
                                                    Instant::now() + SYNC_TIMEOUT
                                                });
                                                sync_active.store(true, Ordering::Release);
                                            }
                                        }
                                        // Text that scrolled into history carries its
                                        // inline images with it.
                                        // (Entering/leaving the alt screen swaps in a grid
                                        // with a different history; that is not a scroll.)
                                        let alt = term.mode().contains(
                                            alacritty_terminal::term::TermMode::ALT_SCREEN,
                                        );
                                        let hist = term.grid().history_size();
                                        let prev_hist = last_history.load(Ordering::Relaxed);
                                        if alt != last_alt {
                                            last_alt = alt;
                                        } else if hist > prev_hist {
                                            images.lock().scrolled(hist - prev_hist, hist);
                                        }
                                        last_history.store(hist, Ordering::Relaxed);
                                        did_process = true;
                                    }
                                    crate::image::TapEvent::Display(p) => {
                                        // Anchor at the cursor's grid line (stable under
                                        // viewport scrolling, unlike a viewport row).
                                        let (row, col) = {
                                            let cur = term.grid().cursor.point;
                                            (cur.line.0, cur.column.0)
                                        };
                                        images.lock().place(p.id, row, col, p.cols, p.rows);
                                        did_process = true;
                                    }
                                    crate::image::TapEvent::Delete(id) => {
                                        images.lock().delete(id);
                                        did_process = true;
                                    }
                                    crate::image::TapEvent::Cwd(path) => {
                                        // OSC 7: surface the shell's cwd to the UI thread so
                                        // new tabs/splits of this session can inherit it.
                                        proxy.send_user(crate::pty::UserEvent::Cwd(proxy.id, path));
                                    }
                                    crate::image::TapEvent::SemanticMark(mark, exit, source) => {
                                        if !mark_guard.accept(source) {
                                            continue;
                                        }
                                        let row = {
                                            let c = term.renderable_content();
                                            c.cursor.point.line.0 + c.display_offset as i32
                                        };
                                        match mark {
                                            'A' => {
                                                if let Ok(mut p) = prompts.lock() {
                                                    p.begin_block(row);
                                                }
                                            }
                                            'B' => {
                                                let cur = term.grid().cursor.point;
                                                cmd_start = Some(super::cmdzone::CmdStart {
                                                    line: cur.line.0,
                                                    col: cur.column.0,
                                                });
                                            }
                                            'C' => {
                                                if let Ok(mut p) = prompts.lock() {
                                                    p.command_started(row, Instant::now());
                                                }
                                                let cmd = match pending_e_cmdline.take() {
                                                    Some(cmd) => {
                                                        cmd_start = None;
                                                        Some(cmd)
                                                    }
                                                    None => cmd_start.take().and_then(|start| {
                                                        let end = term.grid().cursor.point;
                                                        super::cmdzone::read_command_zone(
                                                            term.grid(),
                                                            start,
                                                            end,
                                                        )
                                                    }),
                                                };
                                                if let Some(cmd) = cmd {
                                                    last_command = Some(cmd.clone());
                                                    proxy.send_user(
                                                        crate::pty::UserEvent::CommandRun(
                                                            proxy.id, cmd,
                                                        ),
                                                    );
                                                }
                                            }
                                            'D' => {
                                                let duration = if let Ok(mut p) = prompts.lock() {
                                                    p.command_finished(row, exit, Instant::now());
                                                    p.last_finished().and_then(|b| b.duration())
                                                } else {
                                                    None
                                                };
                                                if let Some(d) = duration {
                                                    proxy.send_user(
                                                        crate::pty::UserEvent::CommandFinished {
                                                            id: proxy.id,
                                                            command: last_command.take(),
                                                            exit,
                                                            duration: d,
                                                        },
                                                    );
                                                } else {
                                                    last_command = None;
                                                }
                                            }
                                            _ => {}
                                        }
                                        proxy.send_user(crate::pty::UserEvent::SemanticMark(
                                            proxy.id, mark, exit,
                                        ));
                                    }
                                    crate::image::TapEvent::CommandLine(cmd) => {
                                        if mark_guard.allows(crate::image::MarkSource::Osc633) {
                                            pending_e_cmdline = Some(cmd);
                                        }
                                    }
                                    crate::image::TapEvent::Notify(spec) => {
                                        proxy.send_user(crate::pty::UserEvent::Notify(
                                            proxy.id, spec,
                                        ));
                                    }
                                    crate::image::TapEvent::Progress(state) => {
                                        proxy.send_user(crate::pty::UserEvent::Progress(
                                            proxy.id, state,
                                        ));
                                    }
                                }
                            }
                            drop(term);

                            // Wake the UI only when we are outside a synchronized-output
                            // bracket. Inside the bracket, set `sync_pending_wakeup` so the
                            // wakeup is sent when the bracket closes (or times out).
                            if did_process {
                                if !sync_open {
                                    EventListener::send_event(&proxy, Event::Wakeup);
                                } else {
                                    sync_pending_wakeup = true;
                                }
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {
                            // Transient EINTR: retry if we are draining after child exit.
                            if saw_child_exit {
                                continue;
                            }
                            got_eof_or_err = true;
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            got_eof_or_err = true;
                        }
                        Err(_) => {
                            child_exited = true; // e.g. EIO when the child exits
                            break 'main;
                        }
                    }
                }

                // Check for SIGCHLD exit notification from alacritty_terminal's
                // signal pipe. This catches shell exit even when a background job
                // (e.g. `sleep 30 &`) still holds the slave PTY fd open so the
                // master fd would otherwise never hit EOF.
                if !saw_child_exit && let Some(ChildEvent::Exited(_)) = pty.next_child_event() {
                    saw_child_exit = true;
                    // Drain any final bytes already buffered in the kernel PTY
                    // queue before emitting Event::Exit.
                    drain_budget = 64;
                    continue;
                }

                if saw_child_exit {
                    if got_eof_or_err || drain_budget == 0 {
                        child_exited = true;
                        break 'main;
                    }
                    continue;
                }
                break;
            }
        }

        // Ask for writability only while input is queued (otherwise a writable
        // pty would wake us constantly). Oneshot mode must re-arm every pass.
        let need_write = !pending_input.is_empty();
        if mode == PollMode::Oneshot || need_write != want_write {
            want_write = need_write;
            let interest = if need_write {
                PollEvent::all(0)
            } else {
                PollEvent::readable(0)
            };
            let _ = pty.reregister(&poller, interest, mode);
        }
    }

    // Flush any bytes still buffered inside vte's sync state (e.g. a child
    // exited mid-`?2026h` bracket) before reporting exit.
    if processor.sync_timeout().sync_timeout().is_some() {
        let mut t = term.lock();
        processor.stop_sync(&mut *t);
        sync_pending_wakeup = true;
    }
    sync_active.store(false, Ordering::Release);
    if sync_pending_wakeup {
        EventListener::send_event(&proxy, Event::Wakeup);
    }
    let _ = pty.deregister(&poller);
    drop(pty);
    if child_exited {
        EventListener::send_event(&proxy, Event::Exit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writer that accepts `cap` bytes per "kernel buffer fill", then WouldBlocks
    /// until `drain()`ed, like a full pty input queue.
    struct Choked {
        cap: usize,
        room: usize,
        out: Vec<u8>,
    }
    impl Write for Choked {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.room == 0 {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            let n = b.len().min(self.room);
            self.room -= n;
            self.out.extend_from_slice(&b[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A paste far larger than the pty input queue must never block the loop: a
    /// flush returns on WouldBlock with the remainder queued, and later flushes
    /// deliver every byte in order (regression: blocking write_all deadlock).
    #[test]
    fn pending_input_never_blocks_and_preserves_order() {
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut pending = PendingInput::default();
        for chunk in payload.chunks(7919) {
            pending.push(chunk.to_vec().into());
        }
        let mut w = Choked {
            cap: 4096,
            room: 4096,
            out: Vec::new(),
        };
        let mut rounds = 0;
        while !pending.is_empty() {
            pending.flush(&mut w).unwrap();
            assert!(w.out.len() <= payload.len());
            w.room = w.cap; // reader (the child) consumed the queue
            rounds += 1;
            assert!(rounds < 10_000);
        }
        assert_eq!(w.out, payload);
        assert!(rounds > 40, "should have needed many partial flushes");
    }

    /// PTY_READ_BUF must equal the Linux kernel pipe buffer (64 KiB) so a single
    /// read can drain it in one syscall. Any smaller value means high-throughput
    /// `cat big_file` needs multiple round-trips.
    #[test]
    fn pty_read_buf_matches_kernel_pipe_buffer() {
        assert_eq!(PTY_READ_BUF, 65536, "PTY_READ_BUF must equal 64 KiB");
    }

    /// PTY_THREAD_STACK must be at least large enough to hold PTY_READ_BUF on the
    /// stack with headroom for the frame chain. We require at least 4× PTY_READ_BUF
    /// (256 KiB) to guarantee safety.
    #[test]
    fn pty_thread_stack_is_safe_relative_to_read_buf() {
        const {
            assert!(
                PTY_THREAD_STACK >= PTY_READ_BUF * 4,
                "PTY_THREAD_STACK must be at least 4× PTY_READ_BUF"
            )
        }
    }

    /// PTY_POLL_EVENTS_CAP must be > 0 so NonZeroUsize::new never panics.
    #[test]
    fn pty_poll_events_cap_is_nonzero() {
        const { assert!(PTY_POLL_EVENTS_CAP > 0, "PTY_POLL_EVENTS_CAP must be > 0") }
    }

    /// PTY_READ_BUF and PTY_THREAD_STACK must be powers of two to align well
    /// with typical memory allocators and CPU cache lines.
    #[test]
    fn pty_constants_are_powers_of_two() {
        assert_eq!(
            PTY_READ_BUF.count_ones(),
            1,
            "PTY_READ_BUF must be a power of two"
        );
        assert_eq!(
            PTY_THREAD_STACK.count_ones(),
            1,
            "PTY_THREAD_STACK must be a power of two"
        );
    }
}
