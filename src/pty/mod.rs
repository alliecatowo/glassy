//! PTY + VT integration.
//!
//! We run our own read/parse loop (rather than `alacritty_terminal`'s
//! `EventLoop`) so we can *tap* the PTY byte stream for inline-image escape
//! sequences (kitty graphics) that the VT parser would otherwise discard —
//! while still leaning on alacritty's battle-tested `Pty`, `ansi::Processor`,
//! and `Term`. A background thread owns the `Pty`, waits on its fd with
//! `polling`, reads bytes, routes image sequences to the image store, feeds the
//! rest to the parser (mutating the shared `Term` under a `FairMutex`), and
//! wakes the winit UI thread via an `EventLoopProxy`. Input/resize/shutdown
//! flow from the UI thread over a channel; the loop is woken with
//! `Poller::notify`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{ClipboardType, Config, Term};
use alacritty_terminal::tty::{self, Options as PtyOptions, Shell};
use polling::Poller;
use winit::event_loop::EventLoopProxy;

use crate::image::ImageStore;
use crate::input::ModifyOtherKeys;

pub mod cmdzone;
pub mod r#loop;
pub mod overline;
pub mod scan;
pub(crate) mod scroll;

// ---- Terminfo availability check ------------------------------------------------

/// Check whether a terminfo entry `name` exists inside a single terminfo
/// directory, checking both the classic single-letter subdir (`g/glassy-256color`)
/// and the macOS/BSD hex-encoded subdir (`67/glassy-256color`, where `0x67 == 'g'`).
fn terminfo_dir_has(dir: &std::path::Path, name: &str) -> bool {
    let Some(first_ch) = name.chars().next() else {
        return false;
    };
    let first_str = first_ch.to_string();
    let first_hex = format!("{:x}", first_ch as u32);
    dir.join(&first_str).join(name).exists() || dir.join(&first_hex).join(name).exists()
}

/// Pure, env-injectable terminfo availability check (testable without mutating
/// process-global environment variables).
pub fn terminfo_available_in(
    name: &str,
    terminfo_env: Option<&str>,
    terminfo_dirs_env: Option<&str>,
    home_env: Option<&str>,
    system_dirs: &[&str],
) -> bool {
    if name.is_empty() {
        return false;
    }

    if let Some(dir) = terminfo_env.filter(|s| !s.is_empty())
        && terminfo_dir_has(std::path::Path::new(dir), name)
    {
        return true;
    }

    if let Some(dirs) = terminfo_dirs_env {
        for entry in dirs.split(':') {
            let dir = if entry.is_empty() {
                // Per terminfo(5), an empty component in TERMINFO_DIRS means
                // the default system database.
                std::path::Path::new("/usr/share/terminfo")
            } else {
                std::path::Path::new(entry)
            };
            if terminfo_dir_has(dir, name) {
                return true;
            }
        }
    }

    if let Some(home) = home_env.filter(|s| !s.is_empty()) {
        let user_dir = PathBuf::from(home).join(".terminfo");
        if terminfo_dir_has(&user_dir, name) {
            return true;
        }
    }

    for base in system_dirs {
        if terminfo_dir_has(std::path::Path::new(base), name) {
            return true;
        }
    }

    false
}

/// Default system terminfo search directories (including Homebrew on macOS).
const SYSTEM_TERMINFO_DIRS: &[&str] = &[
    "/opt/homebrew/share/terminfo",
    "/usr/local/share/terminfo",
    "/usr/share/terminfo",
    "/lib/terminfo",
    "/etc/terminfo",
];

/// Check if a terminfo entry is available in the system terminfo database.
/// Returns true if the entry can be found, false otherwise.
/// This is a conservative check that doesn't fail; we just return false if the entry is missing.
pub fn terminfo_available(name: &str) -> bool {
    let terminfo = std::env::var("TERMINFO").ok();
    let terminfo_dirs = std::env::var("TERMINFO_DIRS").ok();
    let home = std::env::var("HOME").ok();
    terminfo_available_in(
        name,
        terminfo.as_deref(),
        terminfo_dirs.as_deref(),
        home.as_deref(),
        SYSTEM_TERMINFO_DIRS,
    )
}

/// Compute a fallback UTF-8 locale env var for macOS `.app` / Finder launches
/// where `launchd` leaves `LANG`, `LC_CTYPE`, and `LC_ALL` unset (causing child
/// shells to default to POSIX `"C"` ASCII-only encoding).
///
/// Respects any non-empty value already configured in `LC_ALL`, `LC_CTYPE`, or
/// `LANG` (checked via `lookup_env`). Returns `Some(("LANG", "en_US.UTF-8"))`
/// when `/usr/share/locale/en_US.UTF-8` exists, else `Some(("LC_CTYPE", "UTF-8"))`.
pub fn macos_utf8_locale_fallback<F>(
    lookup_env: F,
    en_us_utf8_exists: bool,
) -> Option<(&'static str, &'static str)>
where
    F: Fn(&str) -> Option<String>,
{
    let has_locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .any(|k| lookup_env(k).is_some_and(|v| !v.is_empty()));
    if has_locale {
        return None;
    }
    if en_us_utf8_exists {
        Some(("LANG", "en_US.UTF-8"))
    } else {
        Some(("LC_CTYPE", "UTF-8"))
    }
}

// ---- /proc-based pane-info helpers ------------------------------------------

/// Cheap cached snapshot of one pane's runtime identity: cwd and the name of
/// the foreground process group leader (the program currently running, e.g.
/// `vim`, `cargo`, or `bash` when idle). Reading `/proc` is cheap but not free;
/// we cache and re-read only on explicit invalidation (pane focus) or the
/// periodic 2-second background poll so idle terminals stay at 0% CPU.
#[derive(Clone, Default, Debug)]
pub struct PaneInfo {
    /// Current working directory, read from `/proc/<shell_pid>/cwd` (a symlink).
    pub cwd: Option<PathBuf>,
    /// `comm` of the tty's foreground process group leader (the name of the running
    /// command, max 15 chars per Linux). `None` when the shell is the foreground
    /// leader (idle) or the read fails.
    pub foreground_comm: Option<String>,
    /// Git branch for `cwd` (or `:<sha7>` when detached), derived by walking up to
    /// the nearest `.git/HEAD`. Cached here so the status bar reads it without a
    /// filesystem walk on every rendered frame; refreshed on the 2 s proc poll.
    pub git_branch: Option<String>,
}

impl PaneInfo {
    /// Best process name to display for this pane: the running foreground command
    /// (e.g. `vim`, `cargo`, `claude`) when one is detected, else the shell's own
    /// `comm` (e.g. `zsh`, `bash`). `shell_comm` is read from `/proc/<pid>/comm`
    /// once at spawn (passed in by the caller). Returns `None` only when nothing
    /// is known (no /proc, exited child), so callers can fall back to "shell".
    pub fn process_name<'a>(&'a self, shell_comm: Option<&'a str>) -> Option<&'a str> {
        self.foreground_comm
            .as_deref()
            .filter(|c| !c.is_empty())
            .or(shell_comm)
    }

    /// Refresh the shell's cwd and the tty's foreground-process name for
    /// `shell_pid`. Linux reads `/proc`; macOS reads libproc. All reads are
    /// best-effort (`None` on any failure). `git_branch` is pure filesystem.
    pub fn read(shell_pid: u32) -> Self {
        let cwd = read_proc_cwd(shell_pid);
        let foreground_comm = read_foreground_comm(shell_pid);
        // Resolve the git branch once per refresh (not per frame); the walk + HEAD
        // read is cheap at the 2 s cadence but a measurable idle-CPU cost at 60 Hz.
        let git_branch = cwd.as_deref().and_then(crate::app::read_git_branch);
        Self {
            cwd,
            foreground_comm,
            git_branch,
        }
    }
}

/// Read the shell's own `comm`/name (e.g. `zsh`, `bash`) — the process-name
/// fallback shown at an idle prompt. Platform-dispatched like the other reads.
pub(crate) fn read_shell_comm(shell_pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{shell_pid}/comm"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    #[cfg(target_os = "macos")]
    {
        macos_procinfo::shell_comm(shell_pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = shell_pid;
        None
    }
}

/// Read the shell process's cwd. Dispatches to the platform implementation.
fn read_proc_cwd(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        read_proc_cwd_linux(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos_procinfo::cwd(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Read the tty foreground process name for `shell_pid`. Dispatches to the
/// platform implementation; `None` when the shell itself is foreground (idle).
fn read_foreground_comm(shell_pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        read_foreground_comm_linux(shell_pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos_procinfo::foreground_comm(shell_pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = shell_pid;
        None
    }
}

/// Read `/proc/<pid>/cwd` (a symlink to the process's cwd).
#[cfg(target_os = "linux")]
fn read_proc_cwd_linux(pid: u32) -> Option<PathBuf> {
    let path = format!("/proc/{pid}/cwd");
    std::fs::read_link(&path).ok()
}

/// Read the name of the tty's foreground process group leader for `shell_pid`.
///
/// 1. Parse `/proc/<shell_pid>/stat` field index 7 (0-based) to get the tty's
///    foreground pgid (`tpgid`). This is the pgid of the process group currently
///    owning the terminal's foreground slot.
/// 2. Find a process in that pgid via `/proc/<tpgid>/comm` (most foreground
///    commands will have that as their pid). Falls back to scanning `/proc` for
///    a process whose `stat` `pgrp` field matches.
/// 3. Return the `comm` string, or `None` if the shell itself is foreground
///    (tpgid == shell's pgid) or any read fails.
#[cfg(target_os = "linux")]
fn read_foreground_comm_linux(shell_pid: u32) -> Option<String> {
    // Parse /proc/<shell_pid>/stat to get tpgid (field index 7, 0-based after
    // stripping the comm field in parens). The stat line format is:
    //   pid (comm) state ppid pgrp session tty_nr tpgid ...
    // We parse by finding the closing ')' and counting whitespace-separated
    // tokens after it.
    let stat = std::fs::read_to_string(format!("/proc/{shell_pid}/stat")).ok()?;
    let after_comm = stat.rfind(')')?;
    let rest = &stat[after_comm + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After ')': state ppid pgrp session tty_nr tpgid ...
    // tpgid is at index 5 (0-based).
    let tpgid: i32 = fields.get(5)?.parse().ok()?;
    if tpgid <= 0 {
        return None;
    }
    let tpgid = tpgid as u32;
    // Get the shell's own pgid to detect "shell is foreground" (idle).
    let shell_pgid: u32 = fields.get(2)?.parse().ok()?;
    if tpgid == shell_pgid {
        return None; // shell is foreground (idle prompt)
    }
    // Try /proc/<tpgid>/comm first (works when the pgid leader has that pid).
    if let Ok(comm) = std::fs::read_to_string(format!("/proc/{tpgid}/comm")) {
        let name = comm.trim().to_string();
        if !name.is_empty() {
            return Some(name);
        }
    }
    // Fallback: scan /proc for a process whose pgid matches tpgid.
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for entry in rd.flatten() {
            let fname = entry.file_name();
            let fname = fname.to_string_lossy();
            if !fname.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let pid: u32 = fname.parse().unwrap_or(0);
            if pid == 0 {
                continue;
            }
            if let Ok(s) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                // `?`/early-return here would abort the WHOLE scan on the first
                // unparseable entry; skip to the next pid instead.
                let Some(after) = s.rfind(')') else { continue };
                let tokens: Vec<&str> = s[after + 1..].split_whitespace().collect();
                let Some(Ok(pg)) = tokens.get(2).map(|t| t.parse::<u32>()) else {
                    continue;
                };
                if pg == tpgid
                    && let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                {
                    let name = comm.trim().to_string();
                    if !name.is_empty() {
                        return Some(name);
                    }
                }
            }
        }
    }
    None
}

// ---- /proc-based pane-info helpers (end) ------------------------------------

/// macOS pane-info via libproc (no `/proc`). `proc_pidinfo(PROC_PIDTBSDINFO)`
/// exposes `e_tpgid` — the tty foreground pgid, the exact analog of Linux stat's
/// `tpgid` — and `pbi_pgid`, the shell's own pgid for the idle comparison. So the
/// shell pid alone suffices; the pty master fd / `tcgetpgrp` are not needed.
#[cfg(target_os = "macos")]
mod macos_procinfo {
    use std::ffi::{c_char, c_int, c_void};
    use std::path::PathBuf;

    const PROC_PIDTBSDINFO: c_int = 3;
    const PROC_PIDVNODEPATHINFO: c_int = 9;
    const MAXCOMLEN: usize = 16;
    const MAXPATHLEN: usize = 1024;
    const PROC_PIDPATHINFO_MAXSIZE: usize = 4 * MAXPATHLEN;
    const NODEV: u32 = u32::MAX;

    // libproc is part of libSystem — no #[link] needed. proc_pidinfo's buffersize
    // is c_int; proc_name/proc_pidpath's is u32 (verified against libproc.h).
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: c_int,
            flavor: c_int,
            arg: u64,
            buffer: *mut c_void,
            buffersize: c_int,
        ) -> c_int;
        fn proc_name(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
        fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
        fn proc_listchildpids(ppid: c_int, buffer: *mut c_void, buffersize: c_int) -> c_int;
    }

    #[repr(C)]
    struct ProcBsdInfo {
        pbi_flags: u32,
        pbi_status: u32,
        pbi_xstatus: u32,
        pbi_pid: u32,
        pbi_ppid: u32,
        pbi_uid: u32,
        pbi_gid: u32,
        pbi_ruid: u32,
        pbi_rgid: u32,
        pbi_svuid: u32,
        pbi_svgid: u32,
        rfu_1: u32,
        pbi_comm: [c_char; MAXCOMLEN],
        pbi_name: [c_char; 2 * MAXCOMLEN],
        pbi_nfiles: u32,
        pbi_pgid: u32,
        pbi_pjobc: u32,
        e_tdev: u32,
        e_tpgid: u32,
        pbi_nice: i32,
        pbi_start_tvsec: u64,
        pbi_start_tvusec: u64,
    }

    // The cwd C-string sits at offset 152 inside vnode_info_path (the vnode_info
    // prefix is 152 bytes). Model the prefix opaquely to avoid transcribing
    // vinfo_stat; size asserts below catch any future ABI drift.
    #[repr(C)]
    struct VnodeInfoPath {
        vip_vi: [u8; 152],
        vip_path: [c_char; MAXPATHLEN],
    }
    #[repr(C)]
    struct ProcVnodePathInfo {
        pvi_cdir: VnodeInfoPath,
        pvi_rdir: VnodeInfoPath,
    }

    // Compile-time ABI guards (verified against the macOS SDK).
    const _: () = assert!(std::mem::size_of::<ProcBsdInfo>() == 136);
    const _: () = assert!(std::mem::size_of::<ProcVnodePathInfo>() == 2352);

    /// The pid to actually query for shell info. glassy's shell is often spawned
    /// behind `/usr/bin/login` (root, setuid) on macOS, which a normal-user process
    /// can't introspect via libproc. In that case the real shell is `login`'s
    /// same-uid child on the same controlling tty, so its cwd and tty foreground
    /// pgid are exactly what we want. If `pid` itself is queryable, use it directly.
    fn queryable_pid(pid: u32) -> u32 {
        if raw_bsd_info(pid).is_some() {
            return pid;
        }
        first_child_pid(pid).unwrap_or(pid)
    }

    /// First child pid of `ppid` via `proc_listchildpids`, or `None`.
    fn first_child_pid(ppid: u32) -> Option<u32> {
        // SAFETY: proc_listchildpids fills a pid_t (i32) array and returns the
        // *count* of pids written (not a byte count). We size the buffer generously
        // and read only what it reports.
        unsafe {
            let mut pids = [0i32; 64];
            let cap = (pids.len() * std::mem::size_of::<i32>()) as c_int;
            let n = proc_listchildpids(ppid as c_int, pids.as_mut_ptr() as *mut c_void, cap);
            if n <= 0 {
                return None;
            }
            let count = (n as usize).min(pids.len());
            pids[..count]
                .iter()
                .copied()
                .find(|&p| p > 0)
                .map(|p| p as u32)
        }
    }

    /// `proc_pidinfo(PROC_PIDTBSDINFO)` on `pid` exactly (no login descent).
    fn raw_bsd_info(pid: u32) -> Option<ProcBsdInfo> {
        // SAFETY: zeroed POD; proc_pidinfo writes exactly size_of bytes on success.
        unsafe {
            let mut bi: ProcBsdInfo = std::mem::zeroed();
            let size = std::mem::size_of::<ProcBsdInfo>() as c_int;
            let n = proc_pidinfo(
                pid as c_int,
                PROC_PIDTBSDINFO,
                0,
                &mut bi as *mut _ as *mut c_void,
                size,
            );
            (n == size).then_some(bi)
        }
    }

    /// `proc_pidinfo(PROC_PIDTBSDINFO)` → the shell's BSD info, descending through
    /// a `login` wrapper to the real shell when needed.
    fn bsd_info(pid: u32) -> Option<ProcBsdInfo> {
        raw_bsd_info(queryable_pid(pid))
    }

    fn cstr_field(buf: &[c_char]) -> Option<String> {
        // Bounded scan up to the fixed buffer length so a non-NUL-terminated
        // kernel field can never read out of bounds.
        // SAFETY: `c_char` and `u8` have identical size and alignment (1 byte).
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len()) };
        let nul = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        let s = String::from_utf8_lossy(&bytes[..nul]);
        let s = s.trim();
        (!s.is_empty()).then(|| s.to_string())
    }

    /// The shell's own short name (e.g. `zsh`), from `pbi_comm`.
    pub(super) fn shell_comm(pid: u32) -> Option<String> {
        cstr_field(&bsd_info(pid)?.pbi_comm)
    }

    /// The tty foreground process name, or `None` when the shell is foreground
    /// (idle prompt) — mirrors the Linux `tpgid == shell_pgid` check exactly.
    pub(super) fn foreground_comm(shell_pid: u32) -> Option<String> {
        let bi = bsd_info(shell_pid)?;
        // No controlling tty, or shell is the foreground group (idle): nothing to show.
        if bi.e_tdev == NODEV || bi.e_tpgid == 0 || bi.e_tpgid == bi.pbi_pgid {
            return None;
        }
        // The foreground pgid leader's pid == pgid in the common case. Prefer
        // proc_name (short, like Linux comm); fall back to proc_pidpath's basename.
        proc_short_name(bi.e_tpgid).or_else(|| proc_path_basename(bi.e_tpgid))
    }

    /// The shell process's cwd, from `PROC_PIDVNODEPATHINFO`. Descends through a
    /// `login` wrapper to the real shell (same as bsd_info) so the cwd is the
    /// shell's, not login's.
    pub(super) fn cwd(pid: u32) -> Option<PathBuf> {
        let pid = queryable_pid(pid);
        // SAFETY: zeroed POD; proc_pidinfo writes the struct and returns >0 on success.
        unsafe {
            let mut vpi: ProcVnodePathInfo = std::mem::zeroed();
            let size = std::mem::size_of::<ProcVnodePathInfo>() as c_int;
            let n = proc_pidinfo(
                pid as c_int,
                PROC_PIDVNODEPATHINFO,
                0,
                &mut vpi as *mut _ as *mut c_void,
                size,
            );
            if n <= 0 {
                return None;
            }
            cstr_field(&vpi.pvi_cdir.vip_path).map(PathBuf::from)
        }
    }

    fn proc_short_name(pid: u32) -> Option<String> {
        // SAFETY: proc_name writes up to buffersize bytes and returns the count.
        unsafe {
            let mut buf = [0u8; 2 * MAXCOMLEN];
            let n = proc_name(
                pid as c_int,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as u32,
            );
            if n <= 0 {
                return None;
            }
            let s = String::from_utf8_lossy(&buf[..n as usize]);
            let s = s.trim();
            (!s.is_empty()).then(|| s.to_string())
        }
    }

    fn proc_path_basename(pid: u32) -> Option<String> {
        // SAFETY: proc_pidpath writes up to buffersize bytes and returns the count.
        unsafe {
            let mut buf = [0u8; PROC_PIDPATHINFO_MAXSIZE];
            let n = proc_pidpath(
                pid as c_int,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as u32,
            );
            if n <= 0 {
                return None;
            }
            let path = String::from_utf8_lossy(&buf[..n as usize]);
            std::path::Path::new(path.trim())
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
        }
    }
}

/// Events delivered from the PTY thread (and timers) into the winit loop. Each
/// carries the id of the session (tab) it came from so the UI can route it.
#[derive(Debug, Clone)]
pub enum UserEvent {
    /// New terminal content is ready to render.
    Wakeup(usize),
    /// OSC title change.
    Title(usize, String),
    /// Terminal bell.
    Bell(usize),
    /// The child process exited; the session should close.
    ChildExit(usize),
    /// The terminal produced a reply that must be written back to the child:
    /// Device Attributes, cursor/mode reports (DSR/DECRQM), and the kitty
    /// keyboard-protocol query response. Without this the child never learns the
    /// terminal's capabilities, so feature negotiation (e.g. Shift+Enter via the
    /// kitty keyboard protocol) silently fails.
    PtyWrite(usize, String),
    /// OSC 7: the shell reported its working directory for this session. Stored so
    /// new tabs/splits can inherit the cwd (parsed out of the byte stream by the
    /// `StreamTap`, since alacritty's `Event` enum has no cwd variant).
    Cwd(usize, PathBuf),
    /// OSC 52: the application asked to write `String` to the OS clipboard
    /// (`ClipboardType::Clipboard` or `Selection`). Routed to the UI thread because
    /// arboard must be used there, not on the PTY thread.
    ClipboardStore(usize, ClipboardType, String),
    /// OSC 52 read: the application asked to read the clipboard. The UI thread reads
    /// it, runs the bytes through `formatter` (which produces the reply escape
    /// sequence), and writes the result back over the `PtyWrite` path.
    ClipboardLoad(usize, ClipboardType, ClipboardFormatter),
    /// OSC 133 shell-integration semantic mark (`A`/`B`/`C`/`D`) received from
    /// the shell, with the optional exit code carried by a `D` mark. The PTY loop
    /// records the cursor row + timing + exit status in the per-session
    /// [`PromptTracker`] and forwards this event so the UI can repaint the
    /// command-block badges and update jump-to-prompt state.
    SemanticMark(usize, char, Option<i32>),
    /// OSC 9 or OSC 777 desktop notification from the shell. Carries a structured
    /// [`crate::image::NotifySpec`] (title/body/icon/sound/urgency/actions).
    /// Forwarded to the UI thread so it can fire a rich native notification when
    /// the window is unfocused (and always show an in-app toast).
    Notify(usize, crate::image::NotifySpec),
    /// A remote-control request arrived over the IPC socket (`glassy @ <cmd>` /
    /// `glassy msg …`): open a tab, split, send text, set theme, list, etc. The
    /// UI thread applies it and replies over the one-shot `reply` channel. See
    /// [`crate::ipc::control`]. Carries no session id (window-level command).
    Control(crate::ipc::control::ControlRequest),
    /// OSC 9;4 progress report from the running application. The UI thread stores
    /// the latest state per-session and renders a subtle progress indicator.
    Progress(usize, crate::image::ProgressState),
    /// SGR 5 (slow blink) or SGR 6 (rapid blink) detected in the PTY byte stream
    /// for the given session. The UI thread arms the text-blink timer so cells
    /// that have blink active toggle visibility. Sent at most once per read burst
    /// (the timer keeps firing until explicitly reset to idle).
    TextBlinkPresent(usize),
    /// A full-screen erase (CSI 2J / 3J) or terminal reset (RIS, ESC c) was seen
    /// in the PTY byte stream for the given session, wiping the cells that any
    /// blinking text sat on. The UI thread disarms the text-blink timer for the
    /// active pane so it stops waking the event loop; it re-arms on the next
    /// `TextBlinkPresent` if the redrawn screen actually contains SGR 5/6 cells.
    TextBlinkCleared(usize),
    /// The config file was modified; reload from disk.
    ConfigReload,
    /// The running application changed the xterm modifyOtherKeys level via
    /// `CSI > 4 ; N m`. The UI thread updates `App::modify_other_keys` so
    /// subsequent key events are encoded with the correct form.
    ModifyOtherKeys(usize, ModifyOtherKeys),
    /// The running application toggled SGR-Pixel mouse reporting (DECSET/DECRST
    /// 1016). alacritty_terminal does not model mode 1016, so the PTY loop scans
    /// for it and forwards the new state (`true` = on). The UI thread updates
    /// `App::sgr_pixel_mouse` so `report_mouse` encodes pixel coordinates.
    SgrPixelMouse(usize, bool),
    /// A single-instance IPC control command (`glassy toggle/show/hide`) arrived
    /// over the Unix socket from a second invocation. Drives the quake / dropdown
    /// window's slide animation. Carries no session id — it's a window-level
    /// command, not a per-PTY event. See [`crate::ipc`].
    Ipc(crate::ipc::IpcCommand),
    /// A shell command was captured from the grid between an OSC 133 `B`
    /// (command start) and `C` (command executed) mark. The string is the final
    /// command line as it sat on the grid. The UI thread pushes it into the
    /// per-app command-history ring so the command palette can offer it for
    /// re-run. See [`cmdzone`].
    CommandRun(usize, String),
    /// A macOS global menu-bar item was selected. Carries the [`KeyAction`] the
    /// menu item maps to (New Tab / Split / Copy / Paste / Settings / Quit etc.);
    /// the UI thread runs it through the same `run_key_action` path as a keychord.
    /// Window-level, no session id. Only emitted on macOS (see `app::mac_menu`);
    /// the variant is still matched everywhere, so it is `dead_code` off-macOS.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MenuAction(crate::config::KeyAction),
    /// macOS `Edit > Cut` (`⌘X`): cuts selected text inside an active overlay
    /// text field (Find, Command Palette, Tab Rename, Settings field) and is
    /// safely suppressed when the terminal owns focus (never leaks `x` to PTY).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MenuCut,
    /// An OSC 133-tracked command FINISHED (a `D` mark closed its block) in the
    /// session `usize`. Carries the (best-effort) command text, the exit code, and
    /// how long it ran. The UI thread fires a desktop notification when the
    /// command ran longer than the configured threshold while the window was
    /// unfocused — so a long background build/test alerts the user when it's done.
    /// See `config.notify_command_*`.
    CommandFinished {
        id: usize,
        command: Option<String>,
        exit: Option<i32>,
        duration: Duration,
    },
    /// Linux only: the system light/dark color-scheme preference changed (or
    /// was read for the first time at startup), as reported by
    /// `org.freedesktop.portal.Settings` over D-Bus (see
    /// `crate::app::system_theme`). winit never emits
    /// `WindowEvent::ThemeChanged` on Linux, so this is the Linux equivalent
    /// of that event; the UI thread applies it via the same
    /// `App::apply_system_theme` path. Carries no session id (window-level).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    SystemThemeChanged(winit::window::Theme),
}

/// Wraps the `ClipboardLoad` reply-builder closure so `UserEvent` can keep its
/// `Debug`/`Clone` derives (the boxed `Fn` is itself `Clone` via `Arc` but not
/// `Debug`).
#[derive(Clone)]
pub struct ClipboardFormatter(pub Arc<dyn Fn(&str) -> String + Sync + Send + 'static>);

impl std::fmt::Debug for ClipboardFormatter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClipboardFormatter(..)")
    }
}

/// Backing sink for [`EventProxy`]: the production winit `EventLoopProxy` or
/// an `mpsc::Sender` used by headless / synthetic PTY integration tests.
#[derive(Clone)]
enum EventSink {
    Winit(EventLoopProxy<UserEvent>),
    Channel(Sender<UserEvent>),
}

/// Bridges `alacritty_terminal`'s `EventListener` to the winit event loop (or a
/// test channel), tagging each forwarded event with its session id.
#[derive(Clone)]
pub struct EventProxy {
    sink: EventSink,
    pub id: usize,
}

impl EventProxy {
    /// Create an EventProxy with the given winit proxy and session id.
    pub fn new(proxy: EventLoopProxy<UserEvent>, id: usize) -> Self {
        Self {
            sink: EventSink::Winit(proxy),
            id,
        }
    }

    /// Create an EventProxy backed by an `mpsc::Sender<UserEvent>` so tests can
    /// drive the real production `Pty` + `run_loop` without creating a GUI event loop.
    pub fn from_sender(tx: Sender<UserEvent>, id: usize) -> Self {
        Self {
            sink: EventSink::Channel(tx),
            id,
        }
    }

    /// Forward a pre-built `UserEvent` (already tagged with this proxy's session
    /// id) straight to the loop sink. Used for events the PTY loop derives itself
    /// rather than receiving from alacritty's `EventListener` (e.g. OSC 7 cwd,
    /// which alacritty's `Event` enum does not model).
    pub fn send_user(&self, event: UserEvent) {
        match &self.sink {
            EventSink::Winit(proxy) => {
                let _ = proxy.send_event(event);
            }
            EventSink::Channel(tx) => {
                let _ = tx.send(event);
            }
        }
    }
}

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        let mapped = match event {
            Event::Wakeup => Some(UserEvent::Wakeup(self.id)),
            Event::Title(title) => Some(UserEvent::Title(self.id, title)),
            Event::Bell => Some(UserEvent::Bell(self.id)),
            Event::ChildExit(_) | Event::Exit => Some(UserEvent::ChildExit(self.id)),
            // VT replies (DA / DSR / DECRQM / kitty-keyboard query) must be
            // written back to the child so capability negotiation completes.
            Event::PtyWrite(text) => Some(UserEvent::PtyWrite(self.id, text)),
            // OSC 4 / 10 / 11 / 12 color queries. The child blocks waiting for a
            // reply (hyfetch etc. stall ~1s per query otherwise), so resolve the
            // requested palette/named index against the active theme — the same
            // index→RGB mapping the renderer draws cells with — and write the
            // caller-supplied reply (`formatter`) back over the PtyWrite path.
            Event::ColorRequest(index, formatter) => {
                let rgb = crate::color::query_index(index);
                Some(UserEvent::PtyWrite(self.id, formatter(rgb)))
            }
            // OSC 52 clipboard. arboard must run on the UI thread (as app.rs does),
            // not here on the PTY thread, so forward both store and load to it.
            Event::ClipboardStore(ty, text) => Some(UserEvent::ClipboardStore(self.id, ty, text)),
            Event::ClipboardLoad(ty, formatter) => Some(UserEvent::ClipboardLoad(
                self.id,
                ty,
                ClipboardFormatter(formatter),
            )),
            // TextAreaSizeRequest needs the cell-pixel + grid geometry, which the
            // EventProxy doesn't carry; left unanswered (not needed for the color
            // queries this fixes).
            _ => None,
        };
        if let Some(user_event) = mapped {
            self.send_user(user_event);
        }
    }
}

/// Maximum number of prompt-line offsets retained per session. Oldest offsets
/// are evicted when the list grows beyond this, keeping memory bounded while
/// still providing a deep enough history for realistic interactive use.
const MAX_PROMPT_OFFSETS: usize = 1024;

/// Maximum number of [`CommandBlock`] records retained per session. Bounds the
/// memory used by Warp-style command-block tracking; the oldest block is evicted
/// when a new prompt pushes past this cap.
const MAX_COMMAND_BLOCKS: usize = 1024;

/// One Warp-style command block: the semantic zone for a single command, derived
/// from the OSC 133 `A`/`B`/`C`/`D` marks the shell emits.
///
/// Rows are `alacritty_terminal` grid `Line` coordinates (`0..screen_lines` on
/// the active viewport, negative `-(history as i32)..0` in scrollback), shifted
/// upward by [`PromptTracker::scrolled`] whenever primary-screen output scrolls.
/// The renderer translates them to viewport rows via `row + display_offset`.
///
/// A block starts on an `A` mark (prompt start). `C` records where the command's
/// output begins (and the wall-clock start time). `D` closes it, recording the
/// end time (so `duration()` is known) and the exit code.
#[derive(Clone, Debug)]
pub struct CommandBlock {
    /// Stable monotonic per-session identifier (never reused after `clear()`),
    /// used as the fold key so folded state stays attached across scrollback.
    pub id: u64,
    /// Grid `Line` of the `A` (prompt start) mark.
    pub prompt_row: i32,
    /// Grid `Line` where the command's output begins (`C` mark), once seen.
    /// `None` between `A` and `C` (the user is still typing the command).
    pub output_row: Option<i32>,
    /// Grid `Line` of the `D` (command finished) mark, once seen. While
    /// `None` the command is still running.
    pub end_row: Option<i32>,
    /// Exit code from `133;D;<exit>`. `None` while running, or for a `D` with no
    /// numeric exit field.
    pub exit_code: Option<i32>,
    /// Wall-clock instant the command started running (`C` mark). `None` until C.
    pub started_at: Option<Instant>,
    /// Wall-clock instant the command finished (`D` mark). `None` while running.
    pub ended_at: Option<Instant>,
}

impl CommandBlock {
    /// How long the command ran, if both `C` (start) and `D` (end) were seen.
    pub fn duration(&self) -> Option<Duration> {
        match (self.started_at, self.ended_at) {
            (Some(s), Some(e)) => Some(e.saturating_duration_since(s)),
            _ => None,
        }
    }

    /// Whether the command has finished (a `D` mark was recorded).
    pub fn is_finished(&self) -> bool {
        self.end_row.is_some()
    }

    /// Whether the command succeeded (finished with exit code 0). `false` for a
    /// non-zero exit, and `false` while still running / exit unknown.
    pub fn succeeded(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// Tracks the terminal grid `Line` of every `OSC 133 ; A` (prompt start) mark
/// received from the shell for one PTY session (`0..screen_lines` on screen,
/// negative in scrollback, shifted on every primary scroll). Jump-to-prompt
/// (Shift+Up / Shift+Down in the UI) reads this list.
///
/// The list is sorted ascending by row (marks arrive in stream order) and is
/// capped at [`MAX_PROMPT_OFFSETS`] entries.
///
/// The navigation methods ([`PromptTracker::prev_prompt`] /
/// [`PromptTracker::next_prompt`]) are wired into the JumpPrevPrompt /
/// JumpNextPrompt key actions via `App::jump_prompt` in `app/keys.rs`.
#[derive(Default)]
pub struct PromptTracker {
    /// Grid `Line` rows of `A` (prompt-start) marks, kept sorted ascending. A
    /// `VecDeque` so the bounded-capacity eviction pops the front in O(1) rather
    /// than memmoving the whole backing buffer.
    pub rows: std::collections::VecDeque<i32>,
    /// Warp-style command blocks, one per prompt zone, in stream (ascending-row)
    /// order. Appended on each `A` mark; the open block's `output_row` /
    /// `end_row` / `exit_code` / timing are filled in as `C` / `D` arrive. Bounded
    /// at [`MAX_COMMAND_BLOCKS`]; the oldest is evicted past the cap.
    pub blocks: std::collections::VecDeque<CommandBlock>,
    /// Monotonic generation bumped whenever [`Self::clear`] or
    /// [`Self::evict_before`] drops recorded prompts/blocks (e.g. on primary-
    /// screen `CSI 2J`/`3J`, `ESC c`, or Clear Scrollback) so UI fold state
    /// resets cleanly in lockstep.
    pub generation: u64,
    /// Monotonic counter for [`CommandBlock::id`]; never reset by [`Self::clear`]
    /// so block identities stay unique across the whole session lifetime.
    next_block_id: u64,
}

impl PromptTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a prompt-start row. Duplicate rows (same prompt, re-drawn) are
    /// silently deduped; the list is kept sorted and bounded.
    pub fn push(&mut self, row: i32) {
        // Maintain the sorted-ascending invariant that prev_prompt/next_prompt
        // rely on. Marks usually arrive in ascending order (append to the tail),
        // but a backward scroll can produce a lower absolute row; binary_search
        // places it correctly and dedups exact duplicates.
        if let Err(pos) = self.rows.binary_search(&row) {
            if self.rows.len() >= MAX_PROMPT_OFFSETS {
                self.rows.pop_front();
                // The eviction shifted indices by one; re-find the slot.
                let pos = self.rows.binary_search(&row).unwrap_or_else(|p| p);
                self.rows.insert(pos, row);
            } else {
                self.rows.insert(pos, row);
            }
        }
        // Ok(_) => row already present; skip the duplicate.
    }

    /// Return the row of the previous prompt relative to `current_row`, or
    /// `None` if there is no earlier prompt.
    ///
    /// Wire-up: `app/input.rs` — bind Shift+Up to
    /// `pty.prompts.lock().prev_prompt(-display_offset)` and scroll there.
    pub fn prev_prompt(&self, current_row: i32) -> Option<i32> {
        self.rows.iter().rev().find(|&&r| r < current_row).copied()
    }

    /// Return the row of the next prompt relative to `current_row`, or `None`
    /// if there is no later prompt.
    ///
    /// Wire-up: `app/input.rs` — bind Shift+Down to
    /// `pty.prompts.lock().next_prompt(-display_offset)` and scroll there.
    pub fn next_prompt(&self, current_row: i32) -> Option<i32> {
        self.rows.iter().find(|&&r| r > current_row).copied()
    }

    /// Allocate the next monotonic per-session [`CommandBlock::id`].
    pub fn alloc_id(&mut self) -> u64 {
        self.next_block_id = self.next_block_id.wrapping_add(1);
        self.next_block_id
    }

    /// Record an `A` (prompt-start) mark at grid `Line` `row`: also opens a
    /// new [`CommandBlock`] zone. Called from the PTY loop alongside [`push`].
    pub fn begin_block(&mut self, row: i32) {
        self.push(row);
        // Avoid a duplicate block if the same prompt re-draws at the same row
        // without an intervening command (e.g. a redraw on resize).
        if self
            .blocks
            .back()
            .is_some_and(|b| b.prompt_row == row && !b.is_finished())
        {
            return;
        }
        if self.blocks.len() >= MAX_COMMAND_BLOCKS {
            self.blocks.pop_front();
        }
        let id = self.alloc_id();
        self.blocks.push_back(CommandBlock {
            id,
            prompt_row: row,
            output_row: None,
            end_row: None,
            exit_code: None,
            started_at: None,
            ended_at: None,
        });
    }

    /// Shift all recorded prompt rows and command-block coordinates upward by
    /// `lines` primary-screen scroll steps, evicting rows and finished blocks
    /// that scrolled past the retained scrollback `history` limit (`-history`).
    /// Unfinished (currently running) blocks are preserved even if their prompt
    /// scrolled off history so the closing `D` mark still completes them.
    pub fn scrolled(&mut self, lines: usize, history: usize) {
        if lines == 0 {
            return;
        }
        let delta = lines.min(i32::MAX as usize) as i32;
        let oldest = -(history.min(i32::MAX as usize) as i32);
        for r in &mut self.rows {
            *r = r.saturating_sub(delta);
        }
        self.rows.retain(|&r| r >= oldest);
        for b in &mut self.blocks {
            b.prompt_row = b.prompt_row.saturating_sub(delta);
            if let Some(o) = &mut b.output_row {
                *o = o.saturating_sub(delta);
            }
            if let Some(e) = &mut b.end_row {
                *e = e.saturating_sub(delta);
            }
        }
        self.blocks.retain(|b| {
            !b.is_finished() || b.prompt_row >= oldest || b.end_row.is_some_and(|e| e > oldest)
        });
    }

    /// Evict recorded prompt rows strictly before `min_row` and finished blocks
    /// whose entire range lies before `min_row` (e.g. `min_row = 0` when the
    /// user clears scrollback history). Bumps `generation` if any entry was
    /// dropped.
    pub fn evict_before(&mut self, min_row: i32) {
        let rows_before = self.rows.len();
        let blocks_before = self.blocks.len();
        self.rows.retain(|&r| r >= min_row);
        self.blocks.retain(|b| {
            !(b.is_finished() && b.prompt_row < min_row && b.end_row.is_none_or(|e| e <= min_row))
        });
        if self.rows.len() != rows_before || self.blocks.len() != blocks_before {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Record a `C` (command-executed / output-start) mark at `row`: marks the
    /// open block's output start and start time. A `C` with no open block (e.g.
    /// integration sourced mid-session) is ignored.
    pub fn command_started(&mut self, row: i32, at: Instant) {
        if let Some(b) = self.blocks.back_mut()
            && b.output_row.is_none()
            && !b.is_finished()
        {
            b.output_row = Some(row);
            b.started_at = Some(at);
        }
    }

    /// Record a `D` (command-finished) mark at `row` with optional `exit` code:
    /// closes the open block, recording the end row, end time, and exit status.
    /// A `D` with no open running block is ignored.
    pub fn command_finished(&mut self, row: i32, exit: Option<i32>, at: Instant) {
        if let Some(b) = self.blocks.back_mut()
            && !b.is_finished()
        {
            b.end_row = Some(row);
            b.ended_at = Some(at);
            b.exit_code = exit;
        }
    }

    /// Clear all recorded prompt rows and command blocks (called on primary-
    /// screen full erase `CSI 2J`/`3J` or terminal reset `ESC c`) and bump
    /// `generation` so UI fold state resets cleanly without leaving ghost
    /// badges or folds.
    pub fn clear(&mut self) {
        if !self.rows.is_empty() || !self.blocks.is_empty() {
            self.rows.clear();
            self.blocks.clear();
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// The most-recently-finished command block, if any. Kept for the planned
    /// status-bar "last command" badge (exercised by the command-block tests);
    /// not yet read by the live render path.
    #[allow(dead_code)]
    pub fn last_finished(&self) -> Option<&CommandBlock> {
        self.blocks.iter().rev().find(|b| b.is_finished())
    }
}

/// Trivial `Dimensions` implementation for sizing the grid.
#[derive(Copy, Clone, Debug)]
pub struct GridSize {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// Control messages from the UI thread to the PTY loop.
pub(crate) enum LoopMsg {
    Input(Cow<'static, [u8]>),
    Resize(WindowSize),
    Shutdown,
}

/// Owns the shared terminal state and the channel to the PTY loop thread.
pub struct Pty {
    /// Shared VT state. Lock briefly to read damage/renderable content.
    pub term: Arc<FairMutex<Term<EventProxy>>>,
    /// Decoded inline images received from the PTY, for the renderer to draw.
    pub images: Arc<FairMutex<ImageStore>>,
    /// OSC 133 prompt-start row offsets, for jump-to-prompt. The PTY loop records
    /// a new row each time an `A` mark is seen; the UI reads this via
    /// `prompts.lock()` without taking any other lock.
    ///
    /// Consumed by the JumpPrevPrompt / JumpNextPrompt key actions: `App::jump_prompt`
    /// (in `app/keys.rs`) calls `pty.prompts.lock().prev_prompt` / `next_prompt`
    /// against the live `display_offset` and issues a `scroll_display(Scroll::Delta)`
    /// to jump there.
    pub prompts: Arc<Mutex<PromptTracker>>,
    /// SGR 53/55 overline coverage for this session. The PTY loop records which
    /// cells were printed while overline was active (alacritty_terminal has no
    /// overline flag); the render path reads it via `overline.lock()` to set the
    /// per-cell `Decorations::overline` bit. See [`overline::OverlineTracker`].
    pub overline: Arc<Mutex<overline::OverlineTracker>>,
    /// `true` while a synchronized-output bracket (`?2026h…?2026l`) is open on
    /// the PTY thread. While set, the render thread reads `term.damage()` but
    /// does NOT `reset_damage()`, so damage accumulates across the whole atomic
    /// update instead of being lost when an unrelated mid-bracket render (cursor
    /// blink, focus change, cursor trail) consumes it.
    pub sync_active: Arc<AtomicBool>,
    /// Monotonic counter bumped inside [`Pty::resize`] under `term.lock()` so
    /// the PTY loop's [`scroll::PrimaryScrollObserver`] resets its mirrored
    /// scroll region in lockstep with `Term::resize`.
    resize_gen: Arc<AtomicU64>,
    /// PID of the spawned shell process. Used to read `/proc/<shell_pid>/cwd`
    /// and the tty foreground pgid for the pane header and status bar.
    pub shell_pid: u32,
    /// The shell's own `comm` (e.g. `zsh`, `bash`, `fish`), read once at spawn.
    /// Used as the process-name fallback for the tab label / window title while
    /// the shell sits at an idle prompt (no foreground child). `None` if the read
    /// failed.
    pub shell_comm: Option<String>,
    /// Cached `/proc`-based pane info (cwd + foreground comm). Refreshed on
    /// pane focus and periodically (see `App::refresh_proc_info`). Read under
    /// the UI thread only; no locking needed.
    pub pane_info: PaneInfo,
    /// When the cached `pane_info` was last refreshed. Used by the periodic
    /// background poller to avoid re-reading on every frame.
    pub pane_info_at: Instant,
    tx: Sender<LoopMsg>,
    poller: Arc<Poller>,
}

/// Build an `alacritty_terminal` [`WindowSize`] whose pixel products
/// (`num_cols * cell_width`, `num_lines * cell_height`) cannot overflow `u16`
/// inside `alacritty_terminal::tty::unix::ToWinsize`.
pub fn build_window_size(
    cols: usize,
    rows: usize,
    cell_width: u16,
    cell_height: u16,
) -> WindowSize {
    let num_cols = u16::try_from(cols).unwrap_or(u16::MAX);
    let num_lines = u16::try_from(rows).unwrap_or(u16::MAX);
    let safe_cell_w = if num_cols > 0 && num_cols.checked_mul(cell_width).is_none() {
        u16::MAX / num_cols
    } else {
        cell_width
    };
    let safe_cell_h = if num_lines > 0 && num_lines.checked_mul(cell_height).is_none() {
        u16::MAX / num_lines
    } else {
        cell_height
    };
    WindowSize {
        num_cols,
        num_lines,
        cell_width: safe_cell_w,
        cell_height: safe_cell_h,
    }
}

/// Sanitize text before wrapping it in bracketed-paste markers (`\x1b[200~` …
/// `\x1b[201~`). Strips embedded 7-bit ESC/CSI/OSC/DCS/APC/PM/SOS sequences,
/// 8-bit C1 control characters (including 8-bit CSI `\u{009b}201~`), DEL, and
/// C0 controls other than `\t`, `\n`, `\r`, while preserving all valid UTF-8
/// text intact.
pub fn sanitize_bracketed_paste(text: &str) -> String {
    let mut sanitized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();

    let skip_csi = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
        // Parameter bytes 0x30..=0x3f, intermediate bytes 0x20..=0x2f,
        // and one final byte 0x40..=0x7e.
        while let Some(&c) = chars.peek() {
            let cp = c as u32;
            if (0x30..=0x3f).contains(&cp) {
                chars.next();
            } else {
                break;
            }
        }
        while let Some(&c) = chars.peek() {
            let cp = c as u32;
            if (0x20..=0x2f).contains(&cp) {
                chars.next();
            } else {
                break;
            }
        }
        if let Some(&c) = chars.peek()
            && (0x40..=0x7e).contains(&(c as u32))
        {
            chars.next();
        }
    };

    let skip_string_seq = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
        // OSC / DCS / SOS / PM / APC: consume until BEL (\x07), ST (ESC \), or
        // 8-bit ST (\u{009c}).
        while let Some(c) = chars.next() {
            if c == '\x07' || c == '\u{009c}' {
                break;
            }
            if c == '\x1b' && chars.peek() == Some(&'\\') {
                chars.next();
                break;
            }
        }
    };

    while let Some(c) = chars.next() {
        let cp = c as u32;
        match c {
            '\x1b' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    skip_csi(&mut chars);
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    skip_string_seq(&mut chars);
                }
                Some(c2) if (0x20..=0x2f).contains(&(c2 as u32)) => {
                    while let Some(&ic) = chars.peek() {
                        if (0x20..=0x2f).contains(&(ic as u32)) {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    if let Some(&fc) = chars.peek()
                        && (0x30..=0x7e).contains(&(fc as u32))
                    {
                        chars.next();
                    }
                }
                Some(c2) if (0x30..=0x7e).contains(&(c2 as u32)) => {
                    chars.next();
                }
                _ => {}
            },
            // 8-bit C1 CSI: strip along with its parameter/final bytes so
            // `\u{009b}201~` cannot break out of bracketed paste.
            '\u{009b}' => skip_csi(&mut chars),
            // 8-bit C1 DCS / SOS / OSC / PM / APC string introducers.
            '\u{0090}' | '\u{0098}' | '\u{009d}' | '\u{009e}' | '\u{009f}' => {
                skip_string_seq(&mut chars);
            }
            // Allow tab, LF, CR; drop other C0 controls, DEL, and remaining C1 controls.
            '\t' | '\n' | '\r' => sanitized.push(c),
            _ if cp < 0x20 || cp == 0x7f || (0x80..=0x9f).contains(&cp) => {}
            _ => sanitized.push(c),
        }
    }
    sanitized
}

impl Pty {
    /// Spawn the shell + the read/parse loop thread, returning a handle.
    ///
    /// `word_separator` is merged with alacritty's default `SEMANTIC_ESCAPE_CHARS`
    /// so the configured extra characters act as word boundaries for double-click
    /// semantic selection.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        proxy: EventLoopProxy<UserEvent>,
        id: usize,
        cols: usize,
        rows: usize,
        cell_width: u16,
        cell_height: u16,
        shell: Option<Shell>,
        working_directory: Option<PathBuf>,
        scrollback: usize,
        word_separator: &str,
        default_cursor_shape: alacritty_terminal::vte::ansi::CursorShape,
        default_cursor_blink: bool,
    ) -> anyhow::Result<Pty> {
        Self::spawn_with_proxy(
            EventProxy::new(proxy, id),
            cols,
            rows,
            cell_width,
            cell_height,
            shell,
            working_directory,
            scrollback,
            word_separator,
            default_cursor_shape,
            default_cursor_blink,
            HashMap::new(),
        )
    }

    /// Production-path PTY spawn taking an arbitrary [`EventProxy`] (winit or
    /// `mpsc::Sender`) and optional child-only `extra_env` overrides. Used by
    /// both [`Pty::spawn`] and the headless synthetic PTY reliability harness so
    /// tests exercise the exact production spawn/loop/VT/resize/exit path with
    /// isolated temp `HOME` without touching process-global environment variables.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_proxy(
        event_proxy: EventProxy,
        cols: usize,
        rows: usize,
        cell_width: u16,
        cell_height: u16,
        shell: Option<Shell>,
        working_directory: Option<PathBuf>,
        scrollback: usize,
        word_separator: &str,
        default_cursor_shape: alacritty_terminal::vte::ansi::CursorShape,
        default_cursor_blink: bool,
        extra_env: HashMap<String, String>,
    ) -> anyhow::Result<Pty> {
        let id = event_proxy.id;
        // Note: intentionally do NOT call `alacritty_terminal::tty::setup_env()`,
        // which mutates process-global `environ` via `env::set_var` (UB when
        // background threads are running). We set TERM/COLORTERM explicitly on
        // the child process via `pty_options.env` below.
        let mut env = HashMap::new();

        // Lookup helper preferring caller-supplied `extra_env` over process env
        // so isolated tests can override TERMINFO/HOME/LANG without mutating
        // process-global state.
        let lookup_env = |key: &str| -> Option<String> {
            if let Some(v) = extra_env.get(key) {
                Some(v.clone())
            } else {
                std::env::var(key).ok()
            }
        };

        // Attempt to use glassy-256color terminfo if available, else fall back to xterm-256color.
        // The terminfo is installed by the package; if not available, the app still works correctly.
        let ti_env = lookup_env("TERMINFO");
        let ti_dirs_env = lookup_env("TERMINFO_DIRS");
        let home_env = lookup_env("HOME");
        let term = if terminfo_available_in(
            "glassy-256color",
            ti_env.as_deref(),
            ti_dirs_env.as_deref(),
            home_env.as_deref(),
            SYSTEM_TERMINFO_DIRS,
        ) {
            "glassy-256color".to_string()
        } else {
            "xterm-256color".to_string()
        };
        env.insert("TERM".to_string(), term);

        env.insert("COLORTERM".to_string(), "truecolor".to_string());
        env.insert("TERM_PROGRAM".to_string(), "glassy".to_string());
        env.insert(
            "TERM_PROGRAM_VERSION".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        );

        // Set WINDOWID and GLASSY_WINDOW_ID for compatibility with shell integration and X11 tools.
        // WINDOWID is commonly used by X11 applications; GLASSY_WINDOW_ID is glassy-specific.
        // The actual window ID would be set by the app after window creation (not available at spawn time).
        // For now, these are placeholders that can be overridden by the application or environment.
        env.insert("GLASSY_WINDOW_ID".to_string(), "".to_string());

        // Apply caller-provided child env overrides (e.g. isolated HOME/ZDOTDIR).
        for (k, v) in &extra_env {
            env.insert(k.clone(), v.clone());
        }

        // macOS Finder/launchd `.app` launches have no locale env vars set, which
        // makes shells default to POSIX `"C"` (ASCII-only) and breaks UTF-8/CJK/
        // emoji input and output. Guarantee a UTF-8 locale when unset/empty.
        #[cfg(target_os = "macos")]
        {
            let en_us_exists = std::path::Path::new("/usr/share/locale/en_US.UTF-8").exists();
            if let Some((k, v)) = macos_utf8_locale_fallback(lookup_env, en_us_exists) {
                env.insert(k.to_string(), v.to_string());
            }
        }

        let grid = GridSize { cols, rows };
        // Merge user-configured word separators with the default set, deduped.
        let semantic_escape_chars = merge_word_separators(
            alacritty_terminal::term::SEMANTIC_ESCAPE_CHARS,
            word_separator,
        );
        let config = Config {
            scrolling_history: scrollback,
            semantic_escape_chars,
            default_cursor_style: alacritty_terminal::vte::ansi::CursorStyle {
                shape: default_cursor_shape,
                blinking: default_cursor_blink,
            },
            ..term_config_base()
        };
        let term = Arc::new(FairMutex::new(Term::new(
            config,
            &grid,
            event_proxy.clone(),
        )));

        let window_size = build_window_size(cols, rows, cell_width, cell_height);
        // `..default()` covers the windows-only `escape_args` field; on unix every
        // field is set explicitly, so silence the resulting needless-update lint.
        // When launched as a .app bundle (e.g. from Finder/DMG), the process CWD
        // is "/" rather than the user's home. Default to $HOME so the shell opens
        // in a useful directory instead of the filesystem root.
        let working_directory = working_directory.or_else(|| {
            let cwd = std::env::current_dir().ok()?;
            if cwd == std::path::Path::new("/") {
                home_env.filter(|s| !s.is_empty()).map(PathBuf::from)
            } else {
                None
            }
        });

        #[allow(clippy::needless_update)]
        let pty_options = PtyOptions {
            shell,
            working_directory,
            drain_on_exit: false,
            env,
            ..PtyOptions::default()
        };
        // Serialize `tty::new` across threads: on macOS/BSD, `rustix_openpty`
        // calls `libc::openpty`, which internally uses the non-thread-safe
        // static `ptsname()` buffer and sets `CLOEXEC` non-atomically before
        // `fork`/`exec`. Concurrent spawns without a lock can race with ENXIO
        // or leak slave PTY descriptors into sibling children.
        static PTY_SPAWN_LOCK: Mutex<()> = Mutex::new(());
        let pty = {
            let _spawn_guard = PTY_SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            tty::new(&pty_options, window_size, id as u64)?
        };

        // Capture the shell PID before moving `pty` into the PTY loop thread.
        let shell_pid = pty.child().id();

        let (tx, rx) = channel::<LoopMsg>();
        let poller = Arc::new(Poller::new()?);
        let images = Arc::new(FairMutex::new(ImageStore::new()));
        let prompts = Arc::new(Mutex::new(PromptTracker::new()));
        let overline = Arc::new(Mutex::new(overline::OverlineTracker::new()));
        let sync_active = Arc::new(AtomicBool::new(false));
        let resize_gen = Arc::new(AtomicU64::new(0));

        let loop_term = term.clone();
        let loop_poller = poller.clone();
        let loop_images = images.clone();
        let loop_prompts = prompts.clone();
        let loop_overline = overline.clone();
        let loop_sync_active = sync_active.clone();
        let loop_resize_gen = resize_gen.clone();
        // 256 KiB stack: the PTY read/parse loop has no deep recursion (only a
        // fixed read buffer + a handful of local variables), so the default
        // 8 MiB OS stack is wasteful. See `r#loop::PTY_THREAD_STACK`.
        std::thread::Builder::new()
            .name(format!("glassy-pty-{id}"))
            .stack_size(r#loop::PTY_THREAD_STACK)
            .spawn(move || {
                r#loop::run_loop(
                    pty,
                    loop_term,
                    event_proxy,
                    rx,
                    loop_poller,
                    loop_images,
                    loop_prompts,
                    loop_overline,
                    loop_sync_active,
                    loop_resize_gen,
                );
            })?;

        // Read the initial cwd eagerly so the pane header shows the right path on
        // the first frame (before the shell emits its first OSC 7).
        let pane_info = PaneInfo::read(shell_pid);
        // The shell's own comm (zsh/bash/…) is the process-name fallback at an
        // idle prompt; read it once here since the shell pid is stable.
        let shell_comm = read_shell_comm(shell_pid);
        Ok(Pty {
            term,
            images,
            prompts,
            overline,
            sync_active,
            resize_gen,
            shell_pid,
            shell_comm,
            pane_info,
            pane_info_at: Instant::now(),
            tx,
            poller,
        })
    }

    fn send(&self, msg: LoopMsg) {
        if self.tx.send(msg).is_ok() {
            let _ = self.poller.notify();
        }
    }

    /// Write raw bytes to the PTY master (keyboard input, mouse reports).
    pub fn write<B: Into<Cow<'static, [u8]>>>(&self, bytes: B) {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            self.send(LoopMsg::Input(bytes));
        }
    }

    /// Paste clipboard text, wrapping it in bracketed-paste markers when the
    /// application enabled DECSET 2004 and stripping any embedded markers and
    /// broader C1/ESC control sequences.
    pub fn paste(&self, text: &str, bracketed: bool) {
        if text.is_empty() {
            return;
        }
        if bracketed {
            let sanitized = sanitize_bracketed_paste(text);
            let mut out = Vec::with_capacity(sanitized.len() + 12);
            out.extend_from_slice(b"\x1b[200~");
            out.extend_from_slice(sanitized.as_bytes());
            out.extend_from_slice(b"\x1b[201~");
            self.write(out);
        } else {
            self.write(text.as_bytes().to_vec());
        }
    }

    /// Inform the PTY + terminal of a new grid size.
    pub fn resize(&self, cols: usize, rows: usize, cell_width: u16, cell_height: u16) {
        let window_size = build_window_size(cols, rows, cell_width, cell_height);
        // Resize `Term` and (when dimensions actually changed) bump
        // `resize_gen` atomically under `term.lock()` BEFORE sending
        // `LoopMsg::Resize`, so `PrimaryScrollObserver` resets its mirrored
        // scroll region in lockstep with `Term::resize` (which returns early
        // without resetting `scroll_region` on same-dimension calls) and any
        // immediate SIGWINCH redraw always parses into the new dimensions.
        {
            let mut term = self.term.lock();
            let dims_changed = term.columns() != cols || term.screen_lines() != rows;
            term.resize(GridSize { cols, rows });
            if dims_changed {
                self.resize_gen.fetch_add(1, Ordering::Release);
            }
        }
        self.send(LoopMsg::Resize(window_size));
    }

    /// Update the terminal's DEFAULT cursor style (shape + blink) live, e.g. from
    /// the settings cursor picker. Rebuilds the Term `Config` exactly as `spawn`
    /// did (same scrollback + word separators) with the new cursor default and
    /// applies it via `Term::set_options`, which preserves the grid/scrollback and
    /// just re-damages. Takes effect immediately unless the child has pushed its
    /// own DECSCUSR style (that override wins, as it should).
    pub fn set_default_cursor(
        &self,
        shape: alacritty_terminal::vte::ansi::CursorShape,
        blinking: bool,
        scrollback: usize,
        word_separator: &str,
    ) {
        let semantic_escape_chars = merge_word_separators(
            alacritty_terminal::term::SEMANTIC_ESCAPE_CHARS,
            word_separator,
        );
        let config = Config {
            scrolling_history: scrollback,
            semantic_escape_chars,
            default_cursor_style: alacritty_terminal::vte::ansi::CursorStyle { shape, blinking },
            ..term_config_base()
        };
        self.term.lock().set_options(config);
    }

    /// Ask the PTY loop to shut down cleanly.
    pub fn shutdown(&self) {
        self.send(LoopMsg::Shutdown);
    }
}

/// The base `alacritty_terminal` [`Config`] every glassy PTY starts from.
///
/// This exists so the non-default fields we ALWAYS want are set in exactly one
/// place — most importantly `kitty_keyboard: true`. That flag enables the kitty
/// keyboard protocol at the root: without it the `Term` silently drops every
/// `set`/`push`/`pop`/`report` keyboard-mode request (each early-returns on this
/// flag in alacritty_terminal), so the `DISAMBIGUATE_ESC_CODES` mode bits never
/// latch (leaving our CSI-u encoder permanently inert) AND the `CSI ? u`
/// progressive-enhancement query is never answered — so apps like Claude Code
/// can't detect support and Shift+Enter degrades to Ctrl+J.
///
/// Every `Config { .. }` literal in glassy must spread `..term_config_base()`
/// (never `..Config::default()`); otherwise a resize or a settings change silently
/// resets the flag to its `false` default and kills the protocol again.
pub(crate) fn term_config_base() -> Config {
    Config {
        kitty_keyboard: true,
        ..Config::default()
    }
}

/// Merge extra word-separator characters into alacritty's default
/// `SEMANTIC_ESCAPE_CHARS` string, deduplicating. Used at `Pty::spawn` time
/// so the configured separators act as word boundaries for double-click
/// semantic selection from the first frame.
pub fn merge_word_separators(defaults: &str, extras: &str) -> String {
    if extras.is_empty() {
        return defaults.to_owned();
    }
    let mut chars: Vec<char> = defaults.chars().collect();
    for c in extras.chars() {
        if !chars.contains(&c) {
            chars.push(c);
        }
    }
    chars.iter().collect()
}

// ---- Scrollback memory bounding (w15 Phase 1) -----------------------------

/// Policy governing whether/how a pane's LIVE scrollback is trimmed once it is
/// considered idle/backgrounded, bounding worst-case per-pane memory without
/// touching `Term`/`Grid` internals. alacritty_terminal's scrollback storage is
/// an uncompressed `Vec<Row<Cell>>` (~24 bytes/cell, no disk overflow — see the
/// w15 alacritty-surface audit), and every open tab/split keeps a fully-resident
/// live `Term`; this policy lets a background pane's history be shrunk back down
/// to `cap` lines instead of staying at its full configured `scrollback`.
///
/// `cap == 0` disables the policy outright: [`effective_cap`](Self::effective_cap)
/// then always returns the pane's full configured `scrollback` unchanged, so an
/// install that never sets `scrollback_background_cap` sees no behavior change
/// and no reduction in default visible scrollback.
///
/// NOTE: constructing/applying this policy (this module) is fully implemented
/// and tested, but nothing yet *calls* [`apply_scrollback_background_policy`] on
/// a live session — doing so requires knowing when a pane actually goes
/// idle/backgrounded (tab-focus + timer bookkeeping in `src/app/tabs/mod.rs` /
/// `src/app/multipane.rs`) and threading the parsed config value from
/// `crate::app::Config` into `Pty::spawn`'s callers, both outside this change's
/// file surface. `RawConfig::into_settings` (`src/config/parse.rs`) parses and
/// validates the two config keys already.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScrollbackBackgroundPolicy {
    /// Lines of scrollback retained once a pane is judged idle/backgrounded.
    /// `0` disables the policy (the default).
    pub cap: usize,
    /// How long (seconds) a pane must be idle/backgrounded before `cap` takes
    /// effect. Unused while `cap == 0`.
    pub idle_after_secs: u64,
}

impl ScrollbackBackgroundPolicy {
    pub fn new(cap: usize, idle_after_secs: u64) -> Self {
        Self {
            cap,
            idle_after_secs,
        }
    }

    /// The effective scrollback ceiling for a pane currently judged idle, given
    /// its full configured `scrollback`. Can only shrink the ceiling relative to
    /// `scrollback`, never grow past it, and is a no-op while disabled
    /// (`cap == 0`) — so a misconfigured cap larger than `scrollback` is simply
    /// harmless rather than an error.
    pub fn effective_cap(&self, scrollback: usize) -> usize {
        if self.cap == 0 {
            scrollback
        } else {
            self.cap.min(scrollback)
        }
    }
}

/// Apply `policy`'s effective cap to `term`'s live scrollback limit, returning
/// the resulting `history_size()` (lines actually still resident).
///
/// Uses `Grid::update_history` (via `Term::grid_mut()`) directly rather than
/// `Term::set_options`, so it cannot disturb any other `Term::Config` field
/// (cursor style, semantic escape chars, kitty-keyboard mode, …) — only the
/// scrollback ceiling changes. Per upstream `Grid::update_history`: shrinking
/// actually evicts rows (`Storage::shrink_lines`), so previously scrolled-off
/// history is genuinely freed, not merely hidden; growing the ceiling back up
/// (e.g. a pane returning to the foreground) only allows FUTURE output to
/// accumulate further — it does not resurrect already-evicted lines. This
/// mirrors the audit's accepted tradeoff: background tabs are rarely scrolled
/// far back, so the rare surprise of a shorter history on refocus is preferred
/// over keeping every pane's full scrollback resident at all times.
///
/// The caller is responsible for marking a GUI-level full redraw when this
/// actually shrinks the ceiling (alacritty's own damage tracking has no notion
/// of this trim, only the GUI's `force_full_redraw` does — see `src/app/render.rs`).
///
/// `#[allow(dead_code)]`: exercised by `pty::term_integration` tests, but not
/// yet called from production code — see the "NOTE" on
/// [`ScrollbackBackgroundPolicy`] for why the live-session wiring is deferred.
#[allow(dead_code)]
pub fn apply_scrollback_background_policy<T>(
    term: &mut Term<T>,
    scrollback: usize,
    policy: ScrollbackBackgroundPolicy,
) -> usize {
    let cap = policy.effective_cap(scrollback);
    term.grid_mut().update_history(cap);
    term.grid().history_size()
}

#[cfg(test)]
mod tests {
    use super::{
        PaneInfo, PromptTracker, ScrollbackBackgroundPolicy, apply_scrollback_background_policy,
        merge_word_separators,
    };
    use std::time::{Duration, Instant};

    // ---- kitty keyboard protocol negotiation (wire-level) --------------------

    /// Capturing `EventListener` that records the text of every `PtyWrite` the
    /// `Term` emits back toward the PTY — the reply channel apps read to detect
    /// and drive the kitty keyboard protocol.
    struct CaptureListener {
        writes: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    }
    impl alacritty_terminal::event::EventListener for CaptureListener {
        fn send_event(&self, event: alacritty_terminal::event::Event) {
            if let alacritty_terminal::event::Event::PtyWrite(text) = event {
                self.writes.borrow_mut().push(text);
            }
        }
    }

    #[test]
    fn kitty_keyboard_query_is_answered() {
        // The progressive-enhancement QUERY an app (e.g. Claude Code) sends to
        // detect support is `CSI ? u`. With kitty_keyboard enabled at the root
        // (`term_config_base`), the Term must reply `CSI ? <flags> u` — here 0
        // (NO_MODE), since nothing has been pushed. Before the root fix this reply
        // never came, so apps concluded glassy had no kitty support and degraded.
        use super::{GridSize, term_config_base};
        use alacritty_terminal::Term;
        use alacritty_terminal::vte::ansi::Processor;

        let writes = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let listener = CaptureListener {
            writes: writes.clone(),
        };
        let size = GridSize { cols: 80, rows: 24 };
        let mut term = Term::new(term_config_base(), &size, listener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"\x1b[?u");
        assert_eq!(writes.borrow().as_slice(), &["\x1b[?0u".to_string()]);
    }

    #[test]
    fn kitty_keyboard_push_latches_disambiguate_mode() {
        // Pushing flags via `CSI > 1 u` (DISAMBIGUATE_ESC_CODES) must set the
        // matching TermMode bit — the exact bit our CSI-u encoder keys off to
        // encode Shift+Enter as `\x1b[13;2u`. Before the root fix the push handler
        // early-returned on `!config.kitty_keyboard`, so the bit never latched.
        use super::{GridSize, term_config_base};
        use alacritty_terminal::Term;
        use alacritty_terminal::term::TermMode;
        use alacritty_terminal::vte::ansi::Processor;

        let writes = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let listener = CaptureListener { writes };
        let size = GridSize { cols: 80, rows: 24 };
        let mut term = Term::new(term_config_base(), &size, listener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"\x1b[>1u");
        assert!(term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
    }

    // ---- PromptTracker (OSC 133 jump-to-prompt) tests ------------------------

    #[test]
    fn prompt_tracker_keeps_rows_sorted_and_deduped() {
        let mut t = PromptTracker::new();
        // Insert out of order with a duplicate.
        for r in [30, 10, 20, 10, 40] {
            t.push(r);
        }
        let rows: Vec<i32> = t.rows.iter().copied().collect();
        assert_eq!(rows, vec![10, 20, 30, 40], "sorted + deduped");
    }

    #[test]
    fn prompt_tracker_prev_next_find_neighbors() {
        let mut t = PromptTracker::new();
        for r in [10, 20, 30] {
            t.push(r);
        }
        // From row 25 (between 20 and 30): prev=20, next=30.
        assert_eq!(t.prev_prompt(25), Some(20));
        assert_eq!(t.next_prompt(25), Some(30));
        // Exactly on a mark is excluded (strict </>), so we step past it.
        assert_eq!(t.prev_prompt(20), Some(10));
        assert_eq!(t.next_prompt(20), Some(30));
        // Beyond the ends: no neighbor in that direction.
        assert_eq!(t.prev_prompt(10), None);
        assert_eq!(t.next_prompt(30), None);
    }

    #[test]
    fn prompt_tracker_empty_returns_none() {
        let t = PromptTracker::new();
        assert_eq!(t.prev_prompt(5), None);
        assert_eq!(t.next_prompt(5), None);
    }

    // ---- PaneInfo::process_name tests ----------------------------------------

    #[test]
    fn process_name_prefers_foreground_comm() {
        let info = PaneInfo {
            foreground_comm: Some("vim".into()),
            ..Default::default()
        };
        assert_eq!(info.process_name(Some("zsh")), Some("vim"));
    }

    #[test]
    fn process_name_falls_back_to_shell_at_idle_prompt() {
        let info = PaneInfo::default(); // foreground_comm = None
        assert_eq!(info.process_name(Some("bash")), Some("bash"));
    }

    #[test]
    fn process_name_ignores_empty_foreground_comm() {
        let info = PaneInfo {
            foreground_comm: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(info.process_name(Some("fish")), Some("fish"));
    }

    #[test]
    fn process_name_none_when_nothing_known() {
        let info = PaneInfo::default();
        assert_eq!(info.process_name(None), None);
    }

    // ---- PromptTracker command-block tests -----------------------------------

    #[test]
    fn command_block_lifecycle_records_zone_timing_exit() {
        let mut t = PromptTracker::new();
        let start = Instant::now();
        t.begin_block(10); // A: prompt start at row 10
        t.command_started(11, start); // C: output starts at row 11
        t.command_finished(20, Some(0), start + Duration::from_millis(500)); // D

        assert_eq!(t.blocks.len(), 1);
        let b = &t.blocks[0];
        assert_eq!(b.prompt_row, 10);
        assert_eq!(b.output_row, Some(11));
        assert_eq!(b.end_row, Some(20));
        assert_eq!(b.exit_code, Some(0));
        assert!(b.is_finished());
        assert!(b.succeeded());
        assert_eq!(b.duration(), Some(Duration::from_millis(500)));
        // A also feeds the row list used by jump-to-prompt.
        assert!(t.rows.contains(&10));
    }

    #[test]
    fn command_block_failure_is_not_success() {
        let mut t = PromptTracker::new();
        t.begin_block(0);
        t.command_started(1, Instant::now());
        t.command_finished(5, Some(130), Instant::now());
        assert!(!t.blocks[0].succeeded());
        assert_eq!(t.blocks[0].exit_code, Some(130));
        assert!(t.last_finished().is_some());
    }

    #[test]
    fn stray_c_and_d_without_a_are_ignored() {
        let mut t = PromptTracker::new();
        // No begin_block first → no open block to mutate.
        t.command_started(1, Instant::now());
        t.command_finished(5, Some(0), Instant::now());
        assert!(t.blocks.is_empty());
        assert!(t.last_finished().is_none());
    }

    #[test]
    fn repeated_a_at_same_row_does_not_duplicate_open_block() {
        let mut t = PromptTracker::new();
        t.begin_block(7);
        t.begin_block(7); // prompt redraw at the same row (e.g. resize)
        assert_eq!(
            t.blocks.len(),
            1,
            "same-row redraw must not open a new block"
        );
    }

    #[test]
    fn new_prompt_after_finish_opens_a_fresh_block() {
        let mut t = PromptTracker::new();
        t.begin_block(0);
        t.command_finished(3, Some(0), Instant::now());
        t.begin_block(4); // next prompt
        assert_eq!(t.blocks.len(), 2);
        assert!(!t.blocks[1].is_finished());
    }

    #[test]
    fn prompt_tracker_clear_bumps_generation_only_when_non_empty() {
        let mut t = PromptTracker::new();
        assert_eq!(t.generation, 0);

        // Clearing an already-empty tracker must be a no-op.
        t.clear();
        assert_eq!(t.generation, 0);

        // Clearing recorded prompts and blocks wipes both and bumps generation.
        t.begin_block(2);
        t.command_started(3, Instant::now());
        t.command_finished(6, Some(0), Instant::now());
        t.clear();
        assert!(t.rows.is_empty());
        assert!(t.blocks.is_empty());
        assert_eq!(t.generation, 1);

        // Repeated clear after already emptied does not bump generation again.
        t.clear();
        assert_eq!(t.generation, 1);

        // Rows-only state also clears and bumps generation.
        t.push(10);
        t.clear();
        assert!(t.rows.is_empty());
        assert_eq!(t.generation, 2);
    }

    #[test]
    fn prompt_tracker_scrolled_shifts_evicts_and_preserves_running_and_ids() {
        let mut t = PromptTracker::new();
        let now = Instant::now();

        // Block 1: finished, rows 2..6.
        t.begin_block(2);
        let id1 = t.blocks[0].id;
        t.command_started(3, now);
        t.command_finished(6, Some(0), now);

        // Block 2: finished, rows 6..10.
        t.begin_block(6);
        let id2 = t.blocks[1].id;
        t.command_started(7, now);
        t.command_finished(10, Some(1), now);

        // Block 3: still running, prompt at row 10.
        t.begin_block(10);
        let id3 = t.blocks[2].id;
        t.command_started(11, now);
        assert!(id1 > 0 && id2 > id1 && id3 > id2);

        // Zero scroll is a no-op.
        t.scrolled(0, 10);
        assert_eq!(t.blocks[0].prompt_row, 2);

        // Scroll 5 lines below cap (history = 10 -> oldest = -10): all shift by -5.
        t.scrolled(5, 10);
        assert_eq!(t.blocks[0].prompt_row, -3);
        assert_eq!(t.blocks[0].output_row, Some(-2));
        assert_eq!(t.blocks[0].end_row, Some(1));
        assert_eq!(t.blocks[1].prompt_row, 1);
        assert_eq!(t.blocks[2].prompt_row, 5);
        assert_eq!(t.rows.iter().copied().collect::<Vec<_>>(), vec![-3, 1, 5]);

        // Scroll 12 more lines AT cap (history stays 10 -> oldest = -10):
        // Block 1 -> prompt=-15, end=-11 (entirely <= -10 -> evicted).
        // Block 2 -> prompt=-11, end=-7 (end > -10 -> retained because output still in history!).
        // Block 3 -> prompt=-7, running (retained even when scrolled further).
        t.scrolled(12, 10);
        assert_eq!(t.blocks.len(), 2);
        assert_eq!(t.blocks[0].id, id2);
        assert_eq!(t.blocks[0].prompt_row, -11);
        assert_eq!(t.blocks[0].end_row, Some(-7));
        assert_eq!(t.blocks[1].id, id3);
        assert_eq!(t.blocks[1].prompt_row, -7);
        assert_eq!(t.rows.iter().copied().collect::<Vec<_>>(), vec![-7]);

        // Scroll 20 more lines AT cap (history stays 10 -> oldest = -10):
        // Block 2 -> prompt=-31, end=-27 (evicted).
        // Block 3 -> running, prompt=-27 (retained because unfinished!).
        t.scrolled(20, 10);
        assert_eq!(t.blocks.len(), 1);
        assert_eq!(t.blocks[0].id, id3);
        assert!(!t.blocks[0].is_finished());
        assert!(t.rows.is_empty());

        // clear() must NOT reset next_block_id so ids stay monotonic across session.
        t.clear();
        t.begin_block(0);
        assert!(
            t.blocks[0].id > id3,
            "block ids must stay globally monotonic across clear()"
        );
    }

    #[test]
    fn prompt_tracker_evict_before_drops_history_only_and_bumps_generation() {
        let mut t = PromptTracker::new();
        let now = Instant::now();

        // History-only finished block: prompt -8, end -3.
        t.begin_block(-8);
        t.command_started(-7, now);
        t.command_finished(-3, Some(0), now);

        // Finished block ending right at row 0 (D landed on first visible row, output ended at -1).
        t.begin_block(-3);
        t.command_started(-2, now);
        t.command_finished(0, Some(0), now);

        // Finished block spanning history into visible screen: prompt -1, end 3 -> must survive!
        t.begin_block(-1);
        let spanning_id = t.blocks[2].id;
        t.command_started(0, now);
        t.command_finished(3, Some(0), now);

        // Running block started in history: prompt -2, no end_row -> must survive!
        t.begin_block(-2);
        let running_id = t.blocks[3].id;

        // Visible finished block: prompt 4, end 6 -> must survive!
        t.begin_block(4);
        let visible_id = t.blocks[4].id;
        t.command_started(5, now);
        t.command_finished(6, Some(0), now);

        let gen0 = t.generation;
        t.evict_before(0);
        assert_eq!(t.generation, gen0 + 1);
        assert_eq!(t.rows.iter().copied().collect::<Vec<_>>(), vec![4]);
        let ids: Vec<u64> = t.blocks.iter().map(|b| b.id).collect();
        assert_eq!(ids, vec![spanning_id, running_id, visible_id]);

        // Calling evict_before(0) again when nothing else is history-only is a no-op.
        t.evict_before(0);
        assert_eq!(t.generation, gen0 + 1);
    }

    // ---- merge_word_separators tests -----------------------------------------

    #[test]
    fn merge_word_seps_empty_extras_returns_defaults() {
        assert_eq!(merge_word_separators(",│", ""), ",│");
    }

    #[test]
    fn merge_word_seps_appends_and_dedups() {
        let out = merge_word_separators(",│", ",@");
        assert!(out.contains('@'));
        assert_eq!(out.matches(',').count(), 1);
    }

    #[test]
    fn merge_word_seps_empty_defaults_with_extras() {
        let out = merge_word_separators("", "@#");
        assert!(out.contains('@'));
        assert!(out.contains('#'));
    }

    #[test]
    fn merge_word_seps_both_empty() {
        assert_eq!(merge_word_separators("", ""), "");
    }

    #[test]
    fn merge_word_seps_no_duplicates_when_extras_overlap() {
        let out = merge_word_separators("abc", "bcd");
        // 'b', 'c' from extras already in defaults → not duplicated.
        // 'd' is new → added.
        assert_eq!(out.matches('a').count(), 1);
        assert_eq!(out.matches('b').count(), 1);
        assert_eq!(out.matches('c').count(), 1);
        assert_eq!(out.matches('d').count(), 1);
    }

    #[test]
    fn merge_word_seps_preserves_defaults_order() {
        // Default characters appear first, in original order.
        let out = merge_word_separators("xyz", "aw");
        assert!(out.starts_with('x'), "defaults come first: {out:?}");
    }

    #[test]
    fn merge_word_seps_unicode_chars_handled() {
        // Multibyte chars (│ is U+2502, 3 bytes in UTF-8) must not be double-counted.
        let out = merge_word_separators(",│", "│");
        assert_eq!(out.matches('│').count(), 1, "│ should not be duplicated");
    }

    #[test]
    fn merge_word_seps_all_duplicates_no_change_in_length() {
        // If every extra char is already in defaults, length stays the same.
        let defaults = ",.:";
        let extras = ",:";
        let out = merge_word_separators(defaults, extras);
        assert_eq!(out.chars().count(), defaults.chars().count());
    }

    // ---- ScrollbackBackgroundPolicy bounding math ----------------------------

    #[test]
    fn scrollback_policy_disabled_by_default() {
        assert_eq!(ScrollbackBackgroundPolicy::default().cap, 0);
        assert_eq!(ScrollbackBackgroundPolicy::default().idle_after_secs, 0);
    }

    #[test]
    fn scrollback_policy_zero_cap_is_a_no_op() {
        let p = ScrollbackBackgroundPolicy::new(0, 900);
        assert_eq!(p.effective_cap(10_000), 10_000);
        assert_eq!(p.effective_cap(0), 0);
    }

    #[test]
    fn scrollback_policy_caps_below_configured_scrollback() {
        let p = ScrollbackBackgroundPolicy::new(500, 900);
        assert_eq!(p.effective_cap(10_000), 500);
    }

    #[test]
    fn scrollback_policy_cap_never_exceeds_configured_scrollback() {
        // A cap larger than the pane's own `scrollback` is harmless, not an
        // error: the effective cap is the smaller of the two.
        let p = ScrollbackBackgroundPolicy::new(50_000, 900);
        assert_eq!(p.effective_cap(1_000), 1_000);
    }

    #[test]
    fn scrollback_policy_exact_match_is_idempotent() {
        let p = ScrollbackBackgroundPolicy::new(10_000, 900);
        assert_eq!(p.effective_cap(10_000), 10_000);
    }

    // ---- apply_scrollback_background_policy (real Term/Grid) ----------------
    //
    // Uses alacritty_terminal's own public `term::test::TermSize` + `VoidListener`
    // test helpers (no OS-level PTY spawn needed) to build a real `Term`, push
    // scrollback via `Handler::newline`, then exercise the trim/relax path
    // against the real `Grid::update_history`.

    mod term_integration {
        use super::{ScrollbackBackgroundPolicy, apply_scrollback_background_policy};
        use alacritty_terminal::Term;
        use alacritty_terminal::event::VoidListener;
        use alacritty_terminal::grid::Dimensions;
        use alacritty_terminal::term::Config as TermConfig;
        use alacritty_terminal::term::test::TermSize;
        use alacritty_terminal::vte::ansi::Handler;

        /// Build a `Term` with `scrollback` lines of history capacity and push
        /// `lines` newlines from the bottom row so that many scroll into history.
        fn term_with_history(scrollback: usize, lines: usize) -> Term<VoidListener> {
            let size = TermSize::new(10, 5);
            let config = TermConfig {
                scrolling_history: scrollback,
                ..TermConfig::default()
            };
            let mut term = Term::new(config, &size, VoidListener);
            for _ in 0..lines {
                term.newline();
            }
            term
        }

        #[test]
        fn disabled_policy_leaves_history_untouched() {
            let mut term = term_with_history(1_000, 200);
            let before = term.grid().history_size();
            assert!(before > 0, "test setup should have produced scrollback");
            let after = apply_scrollback_background_policy(
                &mut term,
                1_000,
                ScrollbackBackgroundPolicy::default(),
            );
            assert_eq!(after, before, "cap == 0 must not shrink history");
        }

        #[test]
        fn enabled_policy_shrinks_history_to_cap() {
            let mut term = term_with_history(1_000, 200);
            assert!(term.grid().history_size() > 50);
            let policy = ScrollbackBackgroundPolicy::new(50, 900);
            let after = apply_scrollback_background_policy(&mut term, 1_000, policy);
            assert_eq!(after, 50, "history should be trimmed down to the cap");
            assert_eq!(term.grid().history_size(), 50);
        }

        #[test]
        fn relaxing_the_cap_does_not_resurrect_evicted_lines() {
            let mut term = term_with_history(1_000, 200);
            let full = term.grid().history_size();
            let policy = ScrollbackBackgroundPolicy::new(10, 900);
            apply_scrollback_background_policy(&mut term, 1_000, policy);
            assert_eq!(term.grid().history_size(), 10);

            // "Refocus": disable the policy again (cap back to the full
            // configured scrollback). This only raises the ceiling for FUTURE
            // output — it must not restore the lines evicted above.
            let restored = apply_scrollback_background_policy(
                &mut term,
                1_000,
                ScrollbackBackgroundPolicy::default(),
            );
            assert_eq!(
                restored, 10,
                "widening the cap back up must not resurrect evicted history"
            );
            assert!(restored < full, "evicted lines stay gone");
        }

        #[test]
        fn trimming_below_zero_history_is_a_no_op() {
            // A pane with no scrollback yet (freshly spawned) has nothing to trim.
            let mut term = term_with_history(1_000, 0);
            assert_eq!(term.grid().history_size(), 0);
            let policy = ScrollbackBackgroundPolicy::new(50, 900);
            let after = apply_scrollback_background_policy(&mut term, 1_000, policy);
            assert_eq!(after, 0);
        }
    }
}
