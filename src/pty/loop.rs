//! PTY read/parse loop: owns the PTY fd, waits on it with polling, reads bytes,
//! taps OSC/image sequences, and feeds the rest to the VT parser.

use std::io::{Read, Write};
use std::num::NonZeroUsize;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// Maximum consecutive transient poller re-registration failures tolerated
/// before treating the poller as unrecoverable and exiting the PTY loop.
const MAX_REARM_RETRIES: u8 = 8;

/// Delay before retrying a transiently failed poller re-registration so queued
/// writes (`Level` mode) and reads (`Oneshot` mode) recover promptly without
/// busy-spinning.
const REARM_RETRY_DELAY: Duration = Duration::from_millis(5);

/// Put `fd` into non-blocking mode via `FIONBIO`.
///
/// Rejects negative file descriptors with `EBADF` before calling
/// [`BorrowedFd::borrow_raw`], whose validity niche forbids `-1`.
fn enable_nonblocking(fd: RawFd) -> std::io::Result<()> {
    if fd < 0 {
        return Err(std::io::Error::from(rustix::io::Errno::BADF));
    }
    // SAFETY: `fd >= 0` was verified above (so it cannot violate `BorrowedFd`'s
    // `-1` niche), and the borrow only lives for this `ioctl` syscall.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    rustix::io::ioctl_fionbio(borrowed, true).map_err(std::io::Error::from)
}

/// Outcome of reconciling the poller's registered interest with the PTY loop's
/// current write-queue state.
#[derive(Debug)]
enum RearmOutcome {
    /// Poller already matches the desired interest or was updated successfully.
    Ok,
    /// `reregister` failed transiently; `want_write` was NOT advanced and the
    /// caller should wake by [`PollerRearm::retry_deadline`] to retry.
    Retry { err: std::io::Error, attempt: u8 },
    /// `reregister` failed unrecoverably (non-transient error or retry budget
    /// exhausted); the caller should exit the PTY loop cleanly.
    Fatal(std::io::Error),
}

/// State machine tracking committed poller writable interest and bounded retry
/// scheduling across `pty.reregister` calls.
///
/// `want_write` advances ONLY on `Ok(())`: a failed `false -> true` transition
/// in `Level` mode keeps `want_write == false` and schedules `retry_at` so
/// queued paste bytes are never stranded, a failed `true -> false` transition
/// retries disarming writable interest, and a failed `Oneshot` rearm wakes via
/// `retry_at` so reads cannot stall indefinitely.
#[derive(Default)]
struct PollerRearm {
    /// Whether writable interest is currently committed in the poller.
    want_write: bool,
    /// Deadline at which `poller.wait` must wake to retry a failed rearm.
    retry_at: Option<Instant>,
    /// Number of consecutive transient rearm failures since the last `Ok(())`.
    consecutive_failures: u8,
}

impl PollerRearm {
    /// Earliest instant at which the loop must wake to retry a failed rearm.
    fn retry_deadline(&self) -> Option<Instant> {
        self.retry_at
    }

    fn is_transient(err: &std::io::Error) -> bool {
        matches!(
            err.kind(),
            std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::OutOfMemory
        )
    }

    /// Re-register poller interest for `need_write` (in `mode`) when needed.
    fn rearm<F>(
        &mut self,
        mode: PollMode,
        need_write: bool,
        now: Instant,
        reregister: F,
    ) -> RearmOutcome
    where
        F: FnOnce(PollEvent, PollMode) -> std::io::Result<()>,
    {
        let needs_rearm =
            mode == PollMode::Oneshot || need_write != self.want_write || self.retry_at.is_some();
        if !needs_rearm {
            return RearmOutcome::Ok;
        }
        let interest = if need_write {
            PollEvent::all(0)
        } else {
            PollEvent::readable(0)
        };
        match reregister(interest, mode) {
            Ok(()) => {
                self.want_write = need_write;
                self.retry_at = None;
                self.consecutive_failures = 0;
                RearmOutcome::Ok
            }
            Err(err) => {
                if Self::is_transient(&err) && self.consecutive_failures < MAX_REARM_RETRIES {
                    self.consecutive_failures += 1;
                    self.retry_at = Some(now + REARM_RETRY_DELAY);
                    RearmOutcome::Retry {
                        err,
                        attempt: self.consecutive_failures,
                    }
                } else {
                    self.retry_at = None;
                    RearmOutcome::Fatal(err)
                }
            }
        }
    }
}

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

/// Propagate any observed primary-screen line rotations to the per-session
/// inline-image store and OSC 133/633 prompt/command-block tracker.
fn apply_primary_scroll(
    observer: &mut super::scroll::PrimaryScrollObserver,
    images: &FairMutex<ImageStore>,
    prompts: &Mutex<PromptTracker>,
) {
    if let Some((scrolled, primary_hist)) = observer.take_scroll() {
        images.lock().scrolled(scrolled, primary_hist);
        if let Ok(mut p) = prompts.lock() {
            p.scrolled(scrolled, primary_hist);
        }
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
    resize_gen: Arc<AtomicU64>,
) {
    let mut processor: Processor = Processor::new();
    let mut tap = crate::image::StreamTap::new();

    let fd = pty.reader().as_raw_fd();
    // Keep the master NON-blocking. Input is queued in `pending_input` and drained
    // opportunistically (see `PendingInput`); a blocking `write_all` here would
    // stop us reading the child's output, and a child blocked writing output
    // stops reading our input: a deadlock on large pastes.
    if let Err(e) = enable_nonblocking(fd) {
        log::error!(
            "pty {}: failed to set non-blocking mode on fd {fd}: {e}",
            proxy.id
        );
        drop(pty);
        EventListener::send_event(&proxy, Event::Exit);
        return;
    }
    let mut pending_input = PendingInput::default();
    let mut poller_rearm = PollerRearm::default();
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
    if let Err(e) = unsafe { pty.register(&poller, PollEvent::readable(0), mode) } {
        log::error!("pty {}: failed to register with poller: {e}", proxy.id);
        // Best-effort deregister in case `pty.register` added the master fd
        // before failing on the SIGCHLD signal pipe.
        let _ = pty.deregister(&poller);
        drop(pty);
        EventListener::send_event(&proxy, Event::Exit);
        return;
    }

    let mut events = Events::with_capacity(NonZeroUsize::new(PTY_POLL_EVENTS_CAP).unwrap());
    let mut buf = vec![0u8; PTY_READ_BUF];
    let mut scroll_observer =
        super::scroll::PrimaryScrollObserver::new(term.lock().grid().screen_lines());
    // Set true on paths where the session must close (EOF / read error /
    // SIGCHLD ChildEvent::Exited / unrecoverable poller rearm failure). A
    // UI-initiated shutdown must NOT report an exit back to the UI.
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
    // Stateful VT-stream scanner for primary-screen full erases (`CSI 2J`/`3J`)
    // and terminal reset (`ESC c`), tracking inline alt-screen transitions
    // (`?1049`, matching `vte 0.15.0` / `alacritty_terminal 0.26.0`) across
    // read boundaries so TUI clears never wipe primary-screen command blocks.
    let mut erase_scanner = scan::PrimaryEraseScanner::new();
    // ---- End command-zone capture -----------------------------------------------

    'main: loop {
        // Compute the poll timeout: wake at the earliest of any active sync
        // deadline (our DECSET 2026 scanner or vte's internal sync buffer) and
        // any scheduled poller-rearm retry deadline, so we never stall the UI,
        // trap buffered bytes, strand queued writes, or stall oneshot reads.
        let now = Instant::now();
        let glassy_deadline = if sync_open { sync_deadline } else { None };
        let vte_deadline = processor.sync_timeout().sync_timeout();
        let rearm_deadline = poller_rearm.retry_deadline();
        let next_deadline = [glassy_deadline, vte_deadline, rearm_deadline]
            .into_iter()
            .flatten()
            .min();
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
                scroll_observer.sync_resize(&*t, resize_gen.load(Ordering::Acquire));
                {
                    let mut tracked = super::scroll::TrackedTerm {
                        term: &mut *t,
                        observer: &mut scroll_observer,
                    };
                    processor.stop_sync(&mut tracked);
                }
                apply_primary_scroll(&mut scroll_observer, &images, &prompts);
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

                                        // Wipe stale OSC 133/633 prompt/command-block rows
                                        // on primary-screen full erase (`CSI 2J`/`3J`)
                                        // or terminal reset (`ESC c`), while tracking
                                        // alt-screen transitions across reads so a TUI
                                        // clearing the alternate screen preserves primary
                                        // command blocks.
                                        if erase_scanner.scan(&bytes) {
                                            if let Ok(mut p) = prompts.lock() {
                                                p.clear();
                                            }
                                            cmd_start = None;
                                            last_command = None;
                                            pending_e_cmdline = None;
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
                                        // Feed the bytes through the overline tracker +
                                        // cap-safe scroll observer, advancing the real
                                        // parser while recording SGR 53 overline coverage
                                        // and exact primary-screen line rotations.
                                        scroll_observer.sync_resize(
                                            &*term,
                                            resize_gen.load(Ordering::Acquire),
                                        );
                                        {
                                            let mut tracked = super::scroll::TrackedTerm {
                                                term: &mut *term,
                                                observer: &mut scroll_observer,
                                            };
                                            if let Ok(mut o) = overline.lock() {
                                                o.advance_tracked(
                                                    &mut tracked,
                                                    &mut processor,
                                                    &bytes,
                                                );
                                            } else {
                                                processor.advance(&mut tracked, &bytes);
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
                                                if scan::scan_sync_2026_state(&bytes) == Some(false)
                                                {
                                                    processor.stop_sync(&mut tracked);
                                                } else {
                                                    sync_open = true;
                                                    sync_deadline.get_or_insert_with(|| {
                                                        Instant::now() + SYNC_TIMEOUT
                                                    });
                                                    sync_active.store(true, Ordering::Release);
                                                }
                                            }
                                        }
                                        // Text that scrolled upward carries both its inline
                                        // images and its OSC 133/633 prompt/command-block rows
                                        // with it (both below and at the scrollback cap).
                                        apply_primary_scroll(
                                            &mut scroll_observer,
                                            &images,
                                            &prompts,
                                        );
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
                                        if term.mode().contains(
                                            alacritty_terminal::term::TermMode::ALT_SCREEN,
                                        ) || erase_scanner.is_alt_screen()
                                        {
                                            continue;
                                        }
                                        if !mark_guard.accept(source) {
                                            continue;
                                        }
                                        let cur = term.grid().cursor.point;
                                        let row = cur.line.0;
                                        match mark {
                                            'A' => {
                                                if let Ok(mut p) = prompts.lock() {
                                                    p.begin_block(row);
                                                }
                                            }
                                            'B' => {
                                                cmd_start = Some(super::cmdzone::CmdStart {
                                                    line: cur.line.0,
                                                    col: cur.column.0,
                                                });
                                            }
                                            'C' => {
                                                let output_row = if cur.column.0 > 0 {
                                                    cur.line.0.saturating_add(1)
                                                } else {
                                                    cur.line.0
                                                };
                                                if let Ok(mut p) = prompts.lock() {
                                                    p.command_started(output_row, Instant::now());
                                                }
                                                let cmd = match pending_e_cmdline.take() {
                                                    Some(cmd) => {
                                                        cmd_start = None;
                                                        Some(cmd)
                                                    }
                                                    None => cmd_start.take().and_then(|start| {
                                                        super::cmdzone::read_command_zone(
                                                            term.grid(),
                                                            start,
                                                            cur,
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
                                        if term.mode().contains(
                                            alacritty_terminal::term::TermMode::ALT_SCREEN,
                                        ) || erase_scanner.is_alt_screen()
                                        {
                                            continue;
                                        }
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
        // `PollerRearm` commits `want_write` only on `Ok(())`, schedules a
        // bounded retry on transient errors, and exits cleanly on fatal errors.
        let need_write = !pending_input.is_empty();
        match poller_rearm.rearm(mode, need_write, Instant::now(), |interest, poll_mode| {
            pty.reregister(&poller, interest, poll_mode)
        }) {
            RearmOutcome::Ok => {}
            RearmOutcome::Retry { err, attempt } => {
                log::warn!(
                    "pty {}: transient poller reregister failure ({attempt}/{MAX_REARM_RETRIES}), retrying: {err}",
                    proxy.id
                );
            }
            RearmOutcome::Fatal(err) => {
                log::error!(
                    "pty {}: unrecoverable poller reregister failure: {err}",
                    proxy.id
                );
                child_exited = true;
                break 'main;
            }
        }
    }

    // Flush any bytes still buffered inside vte's sync state (e.g. a child
    // exited mid-`?2026h` bracket) before reporting exit.
    if processor.sync_timeout().sync_timeout().is_some() {
        let mut t = term.lock();
        scroll_observer.sync_resize(&*t, resize_gen.load(Ordering::Acquire));
        {
            let mut tracked = super::scroll::TrackedTerm {
                term: &mut *t,
                observer: &mut scroll_observer,
            };
            processor.stop_sync(&mut tracked);
        }
        apply_primary_scroll(&mut scroll_observer, &images, &prompts);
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

    #[test]
    fn enable_nonblocking_rejects_negative_fd_with_ebadf() {
        let expected_ebadf = std::io::Error::from(rustix::io::Errno::BADF).raw_os_error();
        assert!(expected_ebadf.is_some());

        let err = enable_nonblocking(-1).expect_err("fd -1 must fail without UB");
        assert_eq!(err.raw_os_error(), expected_ebadf);

        let err_other = enable_nonblocking(-42).expect_err("negative fd must fail without UB");
        assert_eq!(err_other.raw_os_error(), expected_ebadf);
    }

    #[test]
    fn enable_nonblocking_succeeds_on_valid_unix_stream_fd() {
        let (mut reader, writer) =
            std::os::unix::net::UnixStream::pair().expect("UnixStream::pair");
        enable_nonblocking(reader.as_raw_fd()).expect("enable_nonblocking must succeed");

        let mut byte = [0u8; 1];
        let err = reader
            .read(&mut byte)
            .expect_err("empty non-blocking read must return WouldBlock");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        drop(writer);
    }

    #[test]
    fn poller_rearm_level_transient_failure_preserves_want_write_and_retries() {
        let mut rearm = PollerRearm::default();
        let t0 = Instant::now();

        // Steady state (`need_write == false == want_write`, no retry pending):
        // must not call `reregister`.
        let mut calls = Vec::new();
        let outcome = rearm.rearm(PollMode::Level, false, t0, |interest, mode| {
            calls.push((interest, mode));
            Ok(())
        });
        assert!(matches!(outcome, RearmOutcome::Ok));
        assert!(calls.is_empty());
        assert!(!rearm.want_write);
        assert!(rearm.retry_deadline().is_none());

        // `false -> true` transition fails transiently: `want_write` must NOT
        // advance, and `retry_at` must be scheduled so queued paste bytes wake
        // and retry.
        let outcome = rearm.rearm(PollMode::Level, true, t0, |interest, mode| {
            calls.push((interest, mode));
            Err(std::io::ErrorKind::Interrupted.into())
        });
        assert!(
            matches!(outcome, RearmOutcome::Retry { attempt: 1, .. }),
            "expected Retry(1), got {outcome:?}"
        );
        assert_eq!(calls, vec![(PollEvent::all(0), PollMode::Level)]);
        assert!(
            !rearm.want_write,
            "want_write must not advance on failed reregister"
        );
        assert_eq!(rearm.retry_deadline(), Some(t0 + REARM_RETRY_DELAY));
        assert_eq!(rearm.consecutive_failures, 1);

        // Retry re-requests `PollEvent::all(0)` and commits `want_write = true`
        // once `reregister` returns `Ok(())`.
        let t1 = t0 + REARM_RETRY_DELAY;
        let outcome = rearm.rearm(PollMode::Level, true, t1, |interest, mode| {
            calls.push((interest, mode));
            Ok(())
        });
        assert!(matches!(outcome, RearmOutcome::Ok));
        assert_eq!(
            calls,
            vec![
                (PollEvent::all(0), PollMode::Level),
                (PollEvent::all(0), PollMode::Level),
            ]
        );
        assert!(rearm.want_write);
        assert!(rearm.retry_deadline().is_none());
        assert_eq!(rearm.consecutive_failures, 0);

        // Steady state with `want_write == true`: no redundant `reregister`.
        let outcome = rearm.rearm(PollMode::Level, true, t1, |interest, mode| {
            calls.push((interest, mode));
            Ok(())
        });
        assert!(matches!(outcome, RearmOutcome::Ok));
        assert_eq!(calls.len(), 2);

        // `true -> false` transition failing transiently keeps `want_write = true`
        // until retry succeeds.
        let outcome = rearm.rearm(PollMode::Level, false, t1, |interest, mode| {
            calls.push((interest, mode));
            Err(std::io::ErrorKind::WouldBlock.into())
        });
        assert!(
            matches!(outcome, RearmOutcome::Retry { attempt: 1, .. }),
            "expected Retry(1), got {outcome:?}"
        );
        assert!(rearm.want_write);
        assert_eq!(rearm.retry_deadline(), Some(t1 + REARM_RETRY_DELAY));

        let t2 = t1 + REARM_RETRY_DELAY;
        let outcome = rearm.rearm(PollMode::Level, false, t2, |interest, mode| {
            calls.push((interest, mode));
            Ok(())
        });
        assert!(matches!(outcome, RearmOutcome::Ok));
        assert!(!rearm.want_write);
        assert!(rearm.retry_deadline().is_none());
        assert_eq!(rearm.consecutive_failures, 0);
        assert_eq!(
            calls.last(),
            Some(&(PollEvent::readable(0), PollMode::Level))
        );
    }

    #[test]
    fn poller_rearm_level_retry_pending_reconciles_when_need_write_reverts() {
        let mut rearm = PollerRearm::default();
        let t0 = Instant::now();

        let outcome = rearm.rearm(PollMode::Level, true, t0, |_, _| {
            Err(std::io::ErrorKind::Interrupted.into())
        });
        assert!(matches!(outcome, RearmOutcome::Retry { attempt: 1, .. }));
        assert!(!rearm.want_write);
        assert_eq!(rearm.retry_deadline(), Some(t0 + REARM_RETRY_DELAY));

        // Even if the write queue drained before retry (`need_write == false == want_write`),
        // a pending `retry_at` still reconciles poller state and clears retry bookkeeping.
        let mut called_with = None;
        let outcome = rearm.rearm(
            PollMode::Level,
            false,
            t0 + REARM_RETRY_DELAY,
            |interest, mode| {
                called_with = Some((interest, mode));
                Ok(())
            },
        );
        assert!(matches!(outcome, RearmOutcome::Ok));
        assert_eq!(called_with, Some((PollEvent::readable(0), PollMode::Level)));
        assert!(!rearm.want_write);
        assert!(rearm.retry_deadline().is_none());
        assert_eq!(rearm.consecutive_failures, 0);
    }

    #[test]
    fn poller_rearm_oneshot_retries_transient_failure_and_recovers() {
        let mut rearm = PollerRearm::default();
        let t0 = Instant::now();
        let mut calls = Vec::new();

        // First oneshot rearm fails with WouldBlock.
        let outcome = rearm.rearm(PollMode::Oneshot, false, t0, |interest, mode| {
            calls.push((interest, mode));
            Err(std::io::ErrorKind::WouldBlock.into())
        });
        assert!(
            matches!(outcome, RearmOutcome::Retry { attempt: 1, .. }),
            "expected Retry(1), got {outcome:?}"
        );
        assert!(!rearm.want_write);
        assert_eq!(rearm.retry_deadline(), Some(t0 + REARM_RETRY_DELAY));
        assert_eq!(rearm.consecutive_failures, 1);

        // Second attempt fails with OutOfMemory.
        let t1 = t0 + REARM_RETRY_DELAY;
        let outcome = rearm.rearm(PollMode::Oneshot, false, t1, |interest, mode| {
            calls.push((interest, mode));
            Err(std::io::ErrorKind::OutOfMemory.into())
        });
        assert!(
            matches!(outcome, RearmOutcome::Retry { attempt: 2, .. }),
            "expected Retry(2), got {outcome:?}"
        );
        assert!(!rearm.want_write);
        assert_eq!(rearm.retry_deadline(), Some(t1 + REARM_RETRY_DELAY));
        assert_eq!(rearm.consecutive_failures, 2);

        // Third attempt recovers with `Ok(())` and commits `want_write = true`.
        let t2 = t1 + REARM_RETRY_DELAY;
        let outcome = rearm.rearm(PollMode::Oneshot, true, t2, |interest, mode| {
            calls.push((interest, mode));
            Ok(())
        });
        assert!(matches!(outcome, RearmOutcome::Ok));
        assert!(rearm.want_write);
        assert!(rearm.retry_deadline().is_none());
        assert_eq!(rearm.consecutive_failures, 0);

        // Oneshot mode must still rearm on the next pass even when `need_write == want_write`.
        let outcome = rearm.rearm(PollMode::Oneshot, true, t2, |interest, mode| {
            calls.push((interest, mode));
            Ok(())
        });
        assert!(matches!(outcome, RearmOutcome::Ok));
        assert_eq!(
            calls,
            vec![
                (PollEvent::readable(0), PollMode::Oneshot),
                (PollEvent::readable(0), PollMode::Oneshot),
                (PollEvent::all(0), PollMode::Oneshot),
                (PollEvent::all(0), PollMode::Oneshot),
            ]
        );
    }

    #[test]
    fn poller_rearm_non_transient_error_is_fatal_without_advancing_want_write() {
        let now = Instant::now();
        let make_errors: [fn() -> std::io::Error; 5] = [
            || std::io::Error::from(rustix::io::Errno::BADF),
            || std::io::Error::new(std::io::ErrorKind::NotFound, "enoent"),
            || std::io::Error::new(std::io::ErrorKind::InvalidInput, "einval"),
            || std::io::Error::new(std::io::ErrorKind::BrokenPipe, "epipe"),
            || std::io::Error::other("other"),
        ];

        for mode in [PollMode::Level, PollMode::Oneshot] {
            for make_err in make_errors {
                let mut rearm = PollerRearm::default();
                let outcome = rearm.rearm(mode, true, now, |_, _| Err(make_err()));
                assert!(
                    matches!(outcome, RearmOutcome::Fatal(_)),
                    "expected Fatal for mode {mode:?}, got {outcome:?}"
                );
                assert!(
                    !rearm.want_write,
                    "want_write must not advance on fatal error"
                );
                assert!(rearm.retry_deadline().is_none());
                assert_eq!(rearm.consecutive_failures, 0);
            }
        }
    }

    #[test]
    fn poller_rearm_exhausted_transient_retries_is_fatal_without_advancing_want_write() {
        for mode in [PollMode::Level, PollMode::Oneshot] {
            let mut rearm = PollerRearm::default();
            let mut now = Instant::now();

            for expected_attempt in 1..=MAX_REARM_RETRIES {
                let outcome = rearm.rearm(mode, true, now, |_, _| {
                    Err(std::io::ErrorKind::Interrupted.into())
                });
                assert!(
                    matches!(outcome, RearmOutcome::Retry { attempt, .. } if attempt == expected_attempt),
                    "expected Retry({expected_attempt}) for {mode:?}, got {outcome:?}"
                );
                assert!(!rearm.want_write);
                assert_eq!(rearm.retry_deadline(), Some(now + REARM_RETRY_DELAY));
                now += REARM_RETRY_DELAY;
            }

            let outcome = rearm.rearm(mode, true, now, |_, _| {
                Err(std::io::ErrorKind::Interrupted.into())
            });
            assert!(
                matches!(
                    outcome,
                    RearmOutcome::Fatal(ref err) if err.kind() == std::io::ErrorKind::Interrupted
                ),
                "expected Fatal after exhausting retries for {mode:?}, got {outcome:?}"
            );
            assert!(
                !rearm.want_write,
                "want_write must not advance when retry budget is exhausted"
            );
            assert!(rearm.retry_deadline().is_none());
        }
    }
}
