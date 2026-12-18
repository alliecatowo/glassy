//! VT-tap scanner functions for inline-escape sequences.
//!
//! These functions scan VT byte runs for specific escape sequences without
//! consuming or modifying the original bytes—the caller feeds all bytes to the
//! alacritty VT parser unchanged, and we extract metadata for side effects
//! (e.g. modifyOtherKeys level, synchronized output brackets).

use crate::input::ModifyOtherKeys;

/// Scan a VT byte run for `CSI > 4 ; N m` (XTMODKEYS modifyOtherKeys).
///
/// Returns `Some(level)` if such a sequence is found in `bytes`, where `level`
/// is the `N` parameter (0=reset, 1=enable-except-well-defined, 2=enable-all).
/// The caller is responsible for side-effecting application state; the byte run
/// is still passed to the alacritty VT parser unchanged (alacritty ignores the
/// sequence since it does not implement it, but we do here).
pub fn scan_modify_other_keys(bytes: &[u8]) -> Option<ModifyOtherKeys> {
    let mut result = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        // ESC >  (aka DECKPAM-alt / private CSI introducer for xterm private sequences)
        // CSI > is  ESC [ > ...  — two-byte CSI then '>'
        if bytes.get(i + 1) == Some(&b'[') && bytes.get(i + 2) == Some(&b'>') {
            // Scan the parameter list and final byte.
            let mut j = i + 3;
            let mut params = Vec::new();
            let mut cur: Option<u16> = None;
            while j < bytes.len() {
                let b = bytes[j];
                if b.is_ascii_digit() {
                    cur = Some(
                        cur.unwrap_or(0)
                            .saturating_mul(10)
                            .saturating_add((b - b'0') as u16),
                    );
                    j += 1;
                } else if b == b';' {
                    params.push(cur.unwrap_or(0));
                    cur = None;
                    j += 1;
                } else {
                    params.push(cur.unwrap_or(0));
                    j += 1;
                    // final byte
                    if b == b'm' && params.len() >= 2 && params[0] == 4 {
                        // The LAST matching sequence in the buffer wins: an app may
                        // set then reset the level within a single read; the final
                        // state is what must be applied.
                        result = Some(match params[1] {
                            0 => ModifyOtherKeys::Reset,
                            1 => ModifyOtherKeys::EnableExceptWellDefined,
                            2 => ModifyOtherKeys::EnableAll,
                            _ => ModifyOtherKeys::Reset,
                        });
                    }
                    break;
                }
            }
            i = j;
            continue;
        }
        i += 1;
    }
    result
}

/// Parse all `;`-separated numeric parameters in a `CSI ? p1 ; p2 ; ... final`
/// sequence starting right after `ESC [ ?`. Returns `(next_index, final_byte, params)`.
fn parse_dec_private_csi(bytes: &[u8], start: usize) -> (usize, Option<u8>, Vec<u32>) {
    let mut j = start;
    let mut params = Vec::new();
    let mut cur: Option<u32> = None;
    while j < bytes.len() {
        let b = bytes[j];
        if b.is_ascii_digit() {
            cur = Some(
                cur.unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add((b - b'0') as u32),
            );
            j += 1;
        } else if b == b';' {
            if let Some(v) = cur.take() {
                params.push(v);
            }
            j += 1;
        } else {
            if let Some(v) = cur.take() {
                params.push(v);
            }
            return (j + 1, Some(b), params);
        }
    }
    (j, None, params)
}

/// Scan a VT byte run for DECSET/DECRST 2026 (synchronized output) and return
/// the *final* mode state observed in stream order:
/// - `Some(true)` if the last 2026 sequence was `?2026h` (begin),
/// - `Some(false)` if the last 2026 sequence was `?2026l` (end),
/// - `None` if no 2026 sequence appeared.
///
/// DECSET 2026 is a boolean terminal mode (not a reference-counted stack), so
/// repeated `?2026h` followed by a single `?2026l` ends synchronized output,
/// and `?2026l` followed by `?2026h` leaves it open.
pub fn scan_sync_2026_state(bytes: &[u8]) -> Option<bool> {
    let mut state: Option<bool> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        if bytes.get(i + 1) == Some(&b'[') && bytes.get(i + 2) == Some(&b'?') {
            let (next_i, final_byte, params) = parse_dec_private_csi(bytes, i + 3);
            if matches!(final_byte, Some(b'h') | Some(b'l')) {
                for p in params {
                    if p == 2026 {
                        state = match final_byte {
                            Some(b'h') => Some(true),
                            Some(b'l') => Some(false),
                            _ => state,
                        };
                    }
                }
            }
            i = next_i;
            continue;
        }
        i += 1;
    }
    state
}

/// Scan a VT byte run for DECSET/DECRST 2026 (synchronized output).
/// Returns `(begin_count, end_count)` of `?2026h` / `?2026l` sequences found,
/// including combined DECSET forms like `\x1b[?1004;2026h`.
pub fn scan_sync_2026(bytes: &[u8]) -> (u32, u32) {
    let mut begin = 0u32;
    let mut end = 0u32;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        if bytes.get(i + 1) == Some(&b'[') && bytes.get(i + 2) == Some(&b'?') {
            let (next_i, final_byte, params) = parse_dec_private_csi(bytes, i + 3);
            if matches!(final_byte, Some(b'h') | Some(b'l')) {
                for p in params {
                    if p == 2026 {
                        match final_byte {
                            Some(b'h') => begin = begin.saturating_add(1),
                            Some(b'l') => end = end.saturating_add(1),
                            _ => {}
                        }
                    }
                }
            }
            i = next_i;
            continue;
        }
        i += 1;
    }
    (begin, end)
}

/// Scan a VT byte run for DECSET/DECRST 1016 (SGR-Pixel mouse reporting).
///
/// Returns `Some(true)` if the run last enabled pixel reporting (`CSI ? 1016 h`),
/// `Some(false)` if it last disabled it (`CSI ? 1016 l`), or `None` if neither
/// appears. Supports combined DECSET forms like `\x1b[?1000;1006;1016h`.
pub fn scan_sgr_pixel_1016(bytes: &[u8]) -> Option<bool> {
    let mut state: Option<bool> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        if bytes.get(i + 1) == Some(&b'[') && bytes.get(i + 2) == Some(&b'?') {
            let (next_i, final_byte, params) = parse_dec_private_csi(bytes, i + 3);
            if matches!(final_byte, Some(b'h') | Some(b'l')) {
                for p in params {
                    if p == 1016 {
                        state = match final_byte {
                            Some(b'h') => Some(true),
                            Some(b'l') => Some(false),
                            _ => state,
                        };
                    }
                }
            }
            i = next_i;
            continue;
        }
        i += 1;
    }
    state
}

/// Parse an ASCII decimal token into `u32` using saturating arithmetic.
fn parse_sgr_num(tok: &[u8]) -> Option<u32> {
    if tok.is_empty() {
        return None;
    }
    let mut val = 0u32;
    for &b in tok {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val.saturating_mul(10).saturating_add((b - b'0') as u32);
    }
    Some(val)
}

/// Inspect a plain SGR parameter slice (bytes between `CSI` and final `'m'`)
/// for top-level SGR 5 (slow blink) or SGR 6 (rapid blink), skipping extended
/// color arguments (`38`/`48`/`58` followed by `;5;N` or `;2;R;G;B`, or colon
/// subparameters like `38:5:196` / `4:5`).
fn sgr_params_have_blink(params: &[u8]) -> bool {
    let toks: Vec<&[u8]> = params.split(|&b| b == b';').collect();
    let mut k = 0;
    while k < toks.len() {
        let tok = toks[k];
        if tok.contains(&b':') {
            // Colon subparameters (e.g. `38:5:196`, `4:5`): only the leading
            // code before `:` is an SGR attribute, and blink (5/6) never takes
            // colon subparams.
            k += 1;
            continue;
        }
        if let Some(val) = parse_sgr_num(tok) {
            if matches!(val, 38 | 48 | 58) {
                // Extended fg/bg/underline color in legacy semicolon form:
                //   38;5;N       -> skip 5 and N
                //   38;2;R;G;B   -> skip 2, R, G, B
                match toks.get(k + 1).and_then(|t| parse_sgr_num(t)) {
                    Some(5) => {
                        k += 3;
                        continue;
                    }
                    Some(2) => {
                        k += 5;
                        continue;
                    }
                    _ => {}
                }
            } else if val == 5 || val == 6 {
                return true;
            }
        }
        k += 1;
    }
    false
}

/// Scan a VT byte run for SGR text-blink attributes (SGR 5 = slow, SGR 6 = rapid).
///
/// Returns `true` if any plain `CSI ... m` SGR sequence sets parameter 5 or 6
/// as a top-level SGR attribute (ignoring non-SGR sequences such as `CSI 5;1H`,
/// private CSI sequences such as `CSI ?5h`, and 256-color/RGB payloads such as
/// `CSI 38;5;196m` or `CSI 38;2;5;6;7m`).
pub fn scan_has_blink_sgr(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        // CSI: ESC [
        if bytes.get(i + 1) != Some(&b'[') {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        // Plain SGR has no private-mode prefix (< > = ?). Skip private CSI
        // sequences completely so e.g. `CSI ?5h` or `CSI >4;5m` never match.
        if matches!(bytes.get(j), Some(b'<' | b'>' | b'=' | b'?')) {
            j += 1;
            while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                j += 1;
            }
            i = if j < bytes.len() { j + 1 } else { j };
            continue;
        }
        let params_start = j;
        while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';' || bytes[j] == b':')
        {
            j += 1;
        }
        if bytes.get(j) == Some(&b'm') && sgr_params_have_blink(&bytes[params_start..j]) {
            return true;
        }
        i = if j < bytes.len() { j + 1 } else { j };
    }
    false
}

/// Whether a VT byte run contains a full-screen erase (`CSI 2J` or `CSI 3J`) or a
/// terminal reset (`ESC c`, RIS) — the signals that the screen content (and thus
/// any inline images anchored to it) is being wiped, e.g. by `clear`/`reset`.
pub fn clears_screen(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            match bytes.get(i + 1) {
                Some(b'c') => return true, // RIS
                Some(b'[') => {
                    // CSI ... J — scan the (numeric) parameter up to the final 'J'.
                    // Handle variants like CSI 2J, CSI ;2J, or CSI 0;2J.
                    let mut j = i + 2;
                    let mut params = String::new();
                    while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                        params.push(bytes[j] as char);
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b'J') {
                        // Parse parameters numerically: empty or 0 = display,
                        // 2 = all lines, 3 = scrollback+display. Check for 2 or 3.
                        let has_erase_all = params.is_empty()
                            || params.split(';').any(|p| {
                                p.parse::<u32>().map(|v| v == 2 || v == 3).unwrap_or(false)
                            });
                        if has_erase_all {
                            return true;
                        }
                    }
                    i = j;
                    continue;
                }
                _ => {}
            }
        }
        i += 1;
    }
    false
}

/// Parser state for [`PrimaryEraseScanner`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PrimaryEraseState {
    #[default]
    Ground,
    Esc,
    EscIntermediate,
    Csi {
        private: Option<u8>,
        first_param: Option<u32>,
        after_first: bool,
        cur_param: Option<u32>,
        saw_alt_param: bool,
        invalid: bool,
    },
    Osc,
    OscEsc,
    StringPayload,
    StringEsc,
}

/// Stateful VT-stream scanner that detects primary-screen full erases
/// (`CSI 2J`, `CSI 3J`) and terminal resets (`ESC c`, RIS) while tracking
/// alternate-screen transitions across read chunk boundaries.
///
/// Only `DECSET`/`DECRST` `1049` toggles alternate-screen state, matching
/// `vte 0.15.0` / `alacritty_terminal 0.26.0` (which ignore `?47`/`?1047` and
/// stay on the primary screen), so unsupported `?47`/`?1047` sequences can
/// never desync `on_alt` from `TermMode::ALT_SCREEN`, leave ghost command
/// blocks after a primary erase, or drop subsequent OSC 133/633 marks.
///
/// Follows 7-bit VT500 / `vte 0.15.0` semantics (raw 8-bit `0x80..=0x9f` bytes
/// are never treated as C1 controls so UTF-8 continuation bytes cannot corrupt
/// parser state):
/// - ignores `CSI J` (`ED 0`), `CSI 0J`, `CSI 1J`, `CSI 0;2J`, `CSI ;2J`,
///   and private `CSI ?2J` (matching VTE, which checks only the first ED param),
/// - ignores `CSI 2J`/`3J` emitted while on the alternate screen (including
///   inline `\x1b[?1049h\x1b[2J` or split across reads),
/// - detects `ESC c` (RIS) on either screen and resets `on_alt` to `false`,
/// - ignores `ESC ( c` and other intermediate ESC sequences so charset
///   designations never trigger RIS.
#[derive(Clone, Debug, Default)]
pub struct PrimaryEraseScanner {
    state: PrimaryEraseState,
    on_alt: bool,
}

impl PrimaryEraseScanner {
    /// Create a scanner starting on the primary screen in `Ground` state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a scanner initialized with a known alternate-screen state.
    pub fn with_alt_screen(on_alt: bool) -> Self {
        Self {
            state: PrimaryEraseState::Ground,
            on_alt,
        }
    }

    /// Whether the scanned VT stream is currently on the alternate screen.
    pub fn is_alt_screen(&self) -> bool {
        self.on_alt
    }

    /// Dispatch a byte arriving in `Esc` state (also used when `OscEsc` /
    /// `StringEsc` sees a non-`\` byte, aborting the string per VT500 / `vte`).
    fn dispatch_esc(&mut self, b: u8, cleared: &mut bool) {
        match b {
            b'c' => {
                // RIS always resets both primary and alternate screens.
                self.on_alt = false;
                *cleared = true;
                self.state = PrimaryEraseState::Ground;
            }
            b'[' => {
                self.state = PrimaryEraseState::Csi {
                    private: None,
                    first_param: None,
                    after_first: false,
                    cur_param: None,
                    saw_alt_param: false,
                    invalid: false,
                };
            }
            b']' => {
                self.state = PrimaryEraseState::Osc;
            }
            b'P' | b'X' | b'^' | b'_' => {
                self.state = PrimaryEraseState::StringPayload;
            }
            0x20..=0x2f => {
                self.state = PrimaryEraseState::EscIntermediate;
            }
            0x1b => {
                self.state = PrimaryEraseState::Esc;
            }
            // C0 controls execute in-place and DEL (`0x7f`) is ignored while
            // staying in `Esc` (VT500 / `vte 0.15.0`); CAN/SUB (`0x18`/`0x1a`)
            // cancel to `Ground`.
            0x00..=0x17 | 0x19 | 0x1c..=0x1f | 0x7f => {
                self.state = PrimaryEraseState::Esc;
            }
            _ => {
                self.state = PrimaryEraseState::Ground;
            }
        }
    }

    /// Feed a VT byte chunk through the scanner, returning `true` if any
    /// primary-screen full erase (`CSI 2J`/`3J`) or `ESC c` (RIS) occurred.
    ///
    /// Always processes every byte in `bytes` (never returns early) so
    /// `on_alt` and parser state remain exact at the end of the chunk.
    pub fn scan(&mut self, bytes: &[u8]) -> bool {
        let mut cleared = false;
        for &b in bytes {
            // CAN (0x18) and SUB (0x1a) cancel any in-progress sequence back to Ground.
            if b == 0x18 || b == 0x1a {
                self.state = PrimaryEraseState::Ground;
                continue;
            }
            match self.state {
                PrimaryEraseState::Ground => {
                    if b == 0x1b {
                        self.state = PrimaryEraseState::Esc;
                    }
                }
                PrimaryEraseState::Esc => {
                    self.dispatch_esc(b, &mut cleared);
                }
                PrimaryEraseState::EscIntermediate => match b {
                    0x1b => {
                        self.state = PrimaryEraseState::Esc;
                    }
                    0x20..=0x2f => {}
                    0x30..=0x7e => {
                        self.state = PrimaryEraseState::Ground;
                    }
                    // C0 controls execute in-place and DEL (`0x7f`) is ignored without
                    // leaving EscIntermediate (VT500 / `vte 0.15.0`).
                    0x00..=0x17 | 0x19 | 0x1c..=0x1f | 0x7f => {}
                    _ => {
                        self.state = PrimaryEraseState::Ground;
                    }
                },
                PrimaryEraseState::Csi {
                    mut private,
                    mut first_param,
                    mut after_first,
                    mut cur_param,
                    mut saw_alt_param,
                    mut invalid,
                } => match b {
                    0x1b => {
                        self.state = PrimaryEraseState::Esc;
                    }
                    0x40..=0x7e => {
                        let is_private_q = private == Some(b'?');
                        let is_valid = !invalid;
                        let saw_alt = saw_alt_param || (is_private_q && cur_param == Some(1049));
                        if is_private_q && is_valid && saw_alt {
                            if b == b'h' {
                                self.on_alt = true;
                            } else if b == b'l' {
                                self.on_alt = false;
                            }
                        } else if private.is_none()
                            && is_valid
                            && b == b'J'
                            && !self.on_alt
                            && matches!(first_param, Some(2 | 3))
                        {
                            cleared = true;
                        }
                        self.state = PrimaryEraseState::Ground;
                    }
                    _ => {
                        match b {
                            b'?' | b'>' | b'<' | b'='
                                if private.is_none()
                                    && first_param.is_none()
                                    && !after_first
                                    && cur_param.is_none()
                                    && !invalid =>
                            {
                                private = Some(b);
                            }
                            b'0'..=b'9' => {
                                let d = (b - b'0') as u32;
                                let next =
                                    cur_param.unwrap_or(0).saturating_mul(10).saturating_add(d);
                                cur_param = Some(next);
                                if !after_first {
                                    first_param = Some(next);
                                }
                            }
                            b';' => {
                                if private == Some(b'?') && cur_param == Some(1049) {
                                    saw_alt_param = true;
                                }
                                cur_param = None;
                                after_first = true;
                            }
                            b':' => {
                                // Subparameter separator: never matches ED 2/3 or DECSET 1049.
                                after_first = true;
                                invalid = true;
                            }
                            0x20..=0x2f => {
                                // Intermediate bytes invalidate plain ED / DECSET matching.
                                invalid = true;
                            }
                            // C0 controls execute harmlessly and DEL (`0x7f`) is ignored
                            // without leaving CSI (VT500 / `vte 0.15.0`).
                            0x00..=0x17 | 0x19 | 0x1c..=0x1f | 0x7f => {}
                            _ => {
                                invalid = true;
                            }
                        }
                        self.state = PrimaryEraseState::Csi {
                            private,
                            first_param,
                            after_first,
                            cur_param,
                            saw_alt_param,
                            invalid,
                        };
                    }
                },
                PrimaryEraseState::Osc => {
                    if b == 0x07 {
                        self.state = PrimaryEraseState::Ground;
                    } else if b == 0x1b {
                        self.state = PrimaryEraseState::OscEsc;
                    }
                }
                PrimaryEraseState::OscEsc => {
                    if b == b'\\' {
                        self.state = PrimaryEraseState::Ground;
                    } else {
                        self.dispatch_esc(b, &mut cleared);
                    }
                }
                PrimaryEraseState::StringPayload => {
                    if b == 0x1b {
                        self.state = PrimaryEraseState::StringEsc;
                    }
                }
                PrimaryEraseState::StringEsc => {
                    if b == b'\\' {
                        self.state = PrimaryEraseState::Ground;
                    } else {
                        self.dispatch_esc(b, &mut cleared);
                    }
                }
            }
        }
        cleared
    }
}

/// Convenience one-shot wrapper around [`PrimaryEraseScanner`] for a single VT
/// byte run starting from `initial_on_alt`.
///
/// Only `DECSET`/`DECRST` `1049` toggles alternate-screen state (matching
/// `vte 0.15.0` / `alacritty_terminal 0.26.0`), so unsupported `?47`/`?1047`
/// stay on the primary screen and never desync `on_alt` from
/// `TermMode::ALT_SCREEN`.
pub fn clears_primary_screen(bytes: &[u8], initial_on_alt: bool) -> bool {
    let mut scanner = PrimaryEraseScanner::with_alt_screen(initial_on_alt);
    scanner.scan(bytes)
}

#[cfg(test)]
mod tests {
    use super::{ModifyOtherKeys, scan_modify_other_keys, scan_sgr_pixel_1016, scan_sync_2026};

    // ---- scan_sgr_pixel_1016 tests -------------------------------------------

    #[test]
    fn scan_1016_enable_and_disable() {
        assert_eq!(scan_sgr_pixel_1016(b"\x1b[?1016h"), Some(true));
        assert_eq!(scan_sgr_pixel_1016(b"\x1b[?1016l"), Some(false));
    }

    #[test]
    fn scan_1016_last_toggle_wins() {
        // Enable then disable in one run: the last one wins.
        assert_eq!(scan_sgr_pixel_1016(b"\x1b[?1016h\x1b[?1016l"), Some(false));
    }

    #[test]
    fn scan_1016_absent_is_none() {
        assert_eq!(scan_sgr_pixel_1016(b"plain text"), None);
        // A different private mode (SGR mouse 1006) is not 1016.
        assert_eq!(scan_sgr_pixel_1016(b"\x1b[?1006h"), None);
    }

    #[test]
    fn scan_1016_embedded_in_longer_run() {
        assert_eq!(scan_sgr_pixel_1016(b"before\x1b[?1016hafter"), Some(true));
    }

    // ---- scan_modify_other_keys tests ----------------------------------------

    #[test]
    fn scan_mok_level2() {
        // CSI > 4 ; 2 m  (enable-all)
        let seq = b"\x1b[>4;2m";
        assert_eq!(
            scan_modify_other_keys(seq),
            Some(ModifyOtherKeys::EnableAll)
        );
    }

    #[test]
    fn scan_mok_level1() {
        let seq = b"\x1b[>4;1m";
        assert_eq!(
            scan_modify_other_keys(seq),
            Some(ModifyOtherKeys::EnableExceptWellDefined)
        );
    }

    #[test]
    fn scan_mok_reset() {
        let seq = b"\x1b[>4;0m";
        assert_eq!(scan_modify_other_keys(seq), Some(ModifyOtherKeys::Reset));
    }

    #[test]
    fn scan_mok_not_found_in_normal_text() {
        assert_eq!(scan_modify_other_keys(b"hello world"), None);
    }

    #[test]
    fn scan_mok_embedded_in_longer_run() {
        // Normal output before + after the CSI > 4 ; 2 m sequence.
        let seq = b"abc\x1b[>4;2mdef";
        assert_eq!(
            scan_modify_other_keys(seq),
            Some(ModifyOtherKeys::EnableAll)
        );
    }

    #[test]
    fn scan_mok_different_param_not_4_ignored() {
        // CSI > 5 ; 2 m — different resource (not modifyOtherKeys)
        let seq = b"\x1b[>5;2m";
        assert_eq!(scan_modify_other_keys(seq), None);
    }

    // ---- scan_sync_2026 tests ------------------------------------------------

    #[test]
    fn scan_sync_begin_only() {
        let seq = b"\x1b[?2026h";
        let (begin, end) = scan_sync_2026(seq);
        assert_eq!(begin, 1);
        assert_eq!(end, 0);
    }

    #[test]
    fn scan_sync_end_only() {
        let seq = b"\x1b[?2026l";
        let (begin, end) = scan_sync_2026(seq);
        assert_eq!(begin, 0);
        assert_eq!(end, 1);
    }

    #[test]
    fn scan_sync_begin_and_end_pair() {
        // A complete synchronized update bracket in one buffer.
        let seq = b"\x1b[?2026h...content...\x1b[?2026l";
        let (begin, end) = scan_sync_2026(seq);
        assert_eq!(begin, 1);
        assert_eq!(end, 1);
    }

    #[test]
    fn scan_sync_no_match_in_normal_text() {
        let (begin, end) = scan_sync_2026(b"hello\r\n");
        assert_eq!((begin, end), (0, 0));
    }

    #[test]
    fn scan_sync_other_private_mode_ignored() {
        // DECSET 1049 (alt screen) must not count.
        let (begin, end) = scan_sync_2026(b"\x1b[?1049h\x1b[?1049l");
        assert_eq!((begin, end), (0, 0));
    }

    // ---- clears_screen tests ------------------------------------------------

    use super::clears_screen;

    #[test]
    fn clears_screen_csi_2j() {
        // CSI 2 J is the standard "erase display" (clear) command.
        assert!(clears_screen(b"\x1b[2J"));
    }

    #[test]
    fn clears_screen_csi_3j() {
        // CSI 3 J clears scrollback.
        assert!(clears_screen(b"\x1b[3J"));
    }

    #[test]
    fn clears_screen_ris() {
        // ESC c (RIS = Reset to Initial State).
        assert!(clears_screen(b"\x1bc"));
    }

    #[test]
    fn clears_screen_csi_0j_does_not_count() {
        // CSI 0 J only clears from cursor to end of screen, not a full-screen clear.
        assert!(!clears_screen(b"\x1b[0J"));
    }

    #[test]
    fn clears_screen_csi_1j_does_not_count() {
        // CSI 1 J clears from start to cursor, not a full-screen clear.
        assert!(!clears_screen(b"\x1b[1J"));
    }

    #[test]
    fn clears_screen_plain_text() {
        assert!(!clears_screen(b"hello world\r\n"));
    }

    #[test]
    fn clears_screen_embedded_in_run() {
        // A clear command embedded in a longer byte run must be detected.
        assert!(clears_screen(b"abc\x1b[2Jdef"));
    }

    #[test]
    fn clears_screen_bare_j_with_empty_params_counts() {
        // The implementation treats empty params as an erase-all trigger.
        // (CSI J with no parameter: the code's `params.is_empty()` branch fires.)
        assert!(clears_screen(b"\x1b[J"));
    }

    // ---- scan_mok last-wins semantics --------------------------------------

    #[test]
    fn scan_mok_last_wins_in_buffer() {
        // Set level 2 then immediately reset (level 0) — reset is the last.
        let seq = b"\x1b[>4;2m\x1b[>4;0m";
        assert_eq!(
            scan_modify_other_keys(seq),
            Some(ModifyOtherKeys::Reset),
            "last sequence in buffer must win"
        );
    }

    #[test]
    fn scan_mok_level_out_of_range_treated_as_reset() {
        // Any level > 2 should fall back to Reset.
        let seq = b"\x1b[>4;99m";
        assert_eq!(scan_modify_other_keys(seq), Some(ModifyOtherKeys::Reset));
    }

    // ---- scan_has_blink_sgr tests ------------------------------------------

    use super::scan_has_blink_sgr;

    #[test]
    fn blink_sgr5_detected() {
        // CSI 5 m — slow blink
        assert!(scan_has_blink_sgr(b"\x1b[5m"));
    }

    #[test]
    fn blink_sgr6_detected() {
        // CSI 6 m — rapid blink
        assert!(scan_has_blink_sgr(b"\x1b[6m"));
    }

    #[test]
    fn blink_sgr_in_compound_sequence() {
        // CSI 1;5;31 m — bold + blink + red fg
        assert!(scan_has_blink_sgr(b"\x1b[1;5;31m"));
    }

    #[test]
    fn blink_sgr_not_confused_with_other_params() {
        // SGR 4 (underline), 7 (inverse), 25 (cancel blink) — none are blink.
        assert!(!scan_has_blink_sgr(b"\x1b[4m"));
        assert!(!scan_has_blink_sgr(b"\x1b[7m"));
        assert!(!scan_has_blink_sgr(b"\x1b[25m"));
    }

    #[test]
    fn blink_sgr_cancel_blink_not_detected() {
        // SGR 25 cancels blink — this is not itself a "blink present" signal.
        assert!(!scan_has_blink_sgr(b"\x1b[25m"));
    }

    #[test]
    fn blink_sgr_plain_text_not_detected() {
        assert!(!scan_has_blink_sgr(b"hello world"));
    }

    #[test]
    fn blink_sgr_embedded_in_run() {
        // Mixed text + SGR 6.
        assert!(scan_has_blink_sgr(b"abc\x1b[6mdef"));
    }

    #[test]
    fn blink_sgr_csi_private_not_confused() {
        // DECSET sequences (CSI ? ... h) — must not be detected as blink SGR.
        assert!(!scan_has_blink_sgr(b"\x1b[?5h"));
    }

    #[test]
    fn blink_sgr_empty_input() {
        assert!(!scan_has_blink_sgr(b""));
    }

    // ---- scan_sync_2026 additional cases -----------------------------------

    #[test]
    fn scan_sync_multiple_brackets_counted() {
        // Two nested or overlapping sync brackets.
        let seq = b"\x1b[?2026h\x1b[?2026h\x1b[?2026l\x1b[?2026l";
        let (begin, end) = scan_sync_2026(seq);
        assert_eq!(begin, 2);
        assert_eq!(end, 2);
    }

    #[test]
    fn scan_sync_empty_input() {
        let (begin, end) = scan_sync_2026(b"");
        assert_eq!((begin, end), (0, 0));
    }

    // ---- PrimaryEraseScanner / clears_primary_screen tests -----------------

    use super::{PrimaryEraseScanner, clears_primary_screen};

    #[test]
    fn primary_erase_basic_ed_and_ris() {
        assert!(clears_primary_screen(b"\x1b[2J", false));
        assert!(clears_primary_screen(b"\x1b[3J", false));
        assert!(clears_primary_screen(b"\x1b[2;0J", false));
        assert!(clears_primary_screen(b"\x1bc", false));
        assert!(clears_primary_screen(b"\x1bc", true));

        // Charset designation `ESC ( c` must NOT trigger `ESC c` RIS.
        assert!(!clears_primary_screen(b"\x1b(c", false));
        assert!(!clears_primary_screen(b"\x1b)c", false));
        assert!(!clears_primary_screen(b"\x1b(c", true));

        // Non-full ED variants and private ED must all be ignored (matching VTE).
        assert!(!clears_primary_screen(b"\x1b[J", false));
        assert!(!clears_primary_screen(b"\x1b[0J", false));
        assert!(!clears_primary_screen(b"\x1b[1J", false));
        assert!(!clears_primary_screen(b"\x1b[0;2J", false));
        assert!(!clears_primary_screen(b"\x1b[;2J", false));
        assert!(!clears_primary_screen(b"\x1b[?2J", false));
        assert!(!clears_primary_screen(b"\x1b[2:0J", false));
        assert!(!clears_primary_screen(b"\x1b[2 J", false));
    }

    #[test]
    fn primary_erase_tracks_inline_alt_screen_modes() {
        // Only DECSET/DECRST 1049 (including combined DECSET and sync brackets)
        // toggles alt-screen, matching `vte 0.15.0` / `alacritty_terminal 0.26.0`.
        assert!(!clears_primary_screen(
            b"\x1b[?1049h\x1b[2J\x1b[H\x1b[?1049l",
            false
        ));
        assert!(!clears_primary_screen(
            b"\x1b[?1004;1049h\x1b[2Jalt\x1b[?1049l",
            false
        ));
        assert!(!clears_primary_screen(
            b"\x1b[?2026h\x1b[?1049h\x1b[2J\x1b[?2026l",
            false
        ));
        assert!(!clears_primary_screen(b"\x1b[2J", true));
        assert!(clears_primary_screen(b"\x1b[?1049l\x1b[2J", true));

        // Unsupported `?47` / `?1047` are ignored by `vte 0.15.0` /
        // `alacritty_terminal 0.26.0`, so the terminal stays on the primary
        // screen and `CSI 2J` clears the primary viewport.
        assert!(clears_primary_screen(b"\x1b[?47h\x1b[2J\x1b[?47l", false));
        assert!(clears_primary_screen(
            b"\x1b[?1047h\x1b[2J\x1b[?1047l",
            false
        ));
        let mut unsupported = PrimaryEraseScanner::new();
        assert!(!unsupported.scan(b"\x1b[?47h"));
        assert!(!unsupported.is_alt_screen());
        assert!(!unsupported.scan(b"\x1b[?1047h"));
        assert!(!unsupported.is_alt_screen());
        assert!(unsupported.scan(b"\x1b[2J"));
        assert!(!unsupported.is_alt_screen());

        // RIS resets alt-screen state back to primary.
        let mut scanner = PrimaryEraseScanner::with_alt_screen(true);
        assert!(scanner.scan(b"\x1bc"));
        assert!(!scanner.is_alt_screen());
    }

    #[test]
    fn primary_erase_preserves_state_across_c0_and_del() {
        // C0 controls in `Esc` execute in-place without leaving `Esc`.
        assert!(clears_primary_screen(b"\x1b\x00[2J", false));
        assert!(clears_primary_screen(b"\x1b\x07c", false));
        // Aborted OSC followed by C0 in `OscEsc` also remains in `Esc`.
        assert!(clears_primary_screen(b"\x1b]0;unclosed\x1b\x00[2J", false));

        // DEL (0x7f) in `Esc` is ignored without leaving `Esc`.
        let mut esc_del = PrimaryEraseScanner::new();
        assert!(!esc_del.scan(b"\x1b\x7f[?1049h\x1b[2J"));
        assert!(esc_del.is_alt_screen());

        // DEL (0x7f) in `Csi` is ignored without leaving or invalidating `Csi`.
        assert!(clears_primary_screen(b"\x1b[2\x7fJ", false));
        let mut csi_del = PrimaryEraseScanner::new();
        assert!(!csi_del.scan(b"\x1b[?1049\x7fh\x1b[2J"));
        assert!(csi_del.is_alt_screen());

        // DEL (0x7f) in `EscIntermediate` stays in `EscIntermediate`, so
        // `ESC ( DEL c` remains a charset designation rather than RIS (`ESC c`).
        assert!(!clears_primary_screen(b"\x1b(\x7fc", false));
    }

    #[test]
    fn primary_erase_handles_chunk_splits_and_never_early_returns() {
        // 1-byte split across alt-screen enter -> clear -> leave must not trigger.
        let mut scanner = PrimaryEraseScanner::new();
        for &byte in b"\x1b[?1049h\x1b[2J\x1b[?1049l" {
            assert!(!scanner.scan(&[byte]));
        }
        assert!(!scanner.is_alt_screen());

        // 1-byte split of primary CSI 2J triggers only on final 'J'.
        let seq = b"\x1b[2J";
        for &byte in &seq[..seq.len() - 1] {
            assert!(!scanner.scan(&[byte]));
        }
        assert!(scanner.scan(b"J"));

        // Must process the whole chunk even after detecting CSI 2J so trailing
        // `?1049h` updates `on_alt` for the next chunk.
        assert!(scanner.scan(b"\x1b[2J\x1b[?1049h"));
        assert!(scanner.is_alt_screen());
        assert!(!scanner.scan(b"\x1b[2J"));
        assert!(scanner.scan(b"\x1b[?1049l\x1b[2J"));
        assert!(!scanner.is_alt_screen());
    }

    #[test]
    fn primary_erase_string_payloads_aborts_and_utf8() {
        // Valid DCS/OSC/APC payloads without raw embedded ESC never false-trigger.
        assert!(!clears_primary_screen(b"\x1bP1$r2J\x1b\\", false));
        assert!(!clears_primary_screen(b"\x1b]0;title [2J c\x07", false));
        assert!(!clears_primary_screen(b"\x1b]0;title\x1b\\", false));
        assert!(!clears_primary_screen(b"\x1b_G...2J...\x1b\\", false));

        // VT500 / vte parity: unclosed or ESC-interrupted OSC/DCS aborts string
        // and executes the following ESC sequence on the primary screen.
        assert!(clears_primary_screen(b"\x1b]0;unclosed\x1b[2J", false));
        assert!(clears_primary_screen(b"\x1b]0;unclosed\x1bc", false));
        assert!(clears_primary_screen(b"\x1bPtmux;\x1b\x1b[2J\x1b\\", false));

        // Aborted CSI and EscIntermediate restart cleanly on ESC.
        assert!(clears_primary_screen(b"\x1b[\x1b[2J", false));
        assert!(clears_primary_screen(b"\x1b(\x1b[2J", false));

        // CAN / SUB cancel an in-progress CSI.
        assert!(!clears_primary_screen(b"\x1b[2\x18J", false));
        assert!(!clears_primary_screen(b"\x1b[2\x1aJ", false));

        // Raw 8-bit 0x9b (e.g. UTF-8 continuation bytes) must not act as C1 CSI.
        assert!(!clears_primary_screen(b"\xc2\x9b2J", false));
        assert!(!clears_primary_screen(b"\xd7\x9b2J", false));
    }
}
