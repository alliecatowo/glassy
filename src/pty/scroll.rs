//! Cap-safe primary-screen scroll observer for `alacritty_terminal::Term`.
//!
//! Tracking primary scrolls by watching `grid().history_size()` breaks as soon
//! as scrollback reaches its configured cap (or when `scrollback == 0`):
//! `history_size()` stops growing even though `Grid::scroll_up` keeps rotating
//! every line upward (`Line(L) -> Line(L - positions)`). Wrapping `&mut Term`
//! with [`TrackedTerm`] forwards all 71 [`Handler`] methods verbatim while
//! observing the exact 6 operations that rotate the primary screen's top-anchored
//! grid buffer, keeping inline images and OSC 133/633 command blocks aligned
//! both below and at the scrollback cap.

use std::ops::Range;

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{BidirectionalIterator, Dimensions, GridCell};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::cursor_icon::CursorIcon;
use alacritty_terminal::vte::ansi::{
    Attr, CharsetIndex, ClearMode, CursorShape, CursorStyle, Handler, Hyperlink, KeyboardModes,
    KeyboardModesApplyBehavior, LineClearMode, Mode, ModifyOtherKeys, NamedPrivateMode,
    PrivateMode, Rgb, ScpCharPath, ScpUpdateMode, StandardCharset, TabulationClearMode,
};

/// Accumulates primary-screen scroll counts across one VT advance/flush batch,
/// mirroring `Term`'s active `scroll_region` across DECSTBM, DECCOLM, RIS, and
/// resizes.
pub(crate) struct PrimaryScrollObserver {
    scroll_region: Range<Line>,
    seen_resize_gen: u64,
    scrolled: usize,
    /// Primary-screen `history_size()` captured immediately after each primary
    /// scroll so a burst containing `\n\n\x1b[?1049h` never reports the
    /// alternate screen's `0` history.
    last_primary_history: usize,
}

impl PrimaryScrollObserver {
    pub(crate) fn new(screen_lines: usize) -> Self {
        Self {
            scroll_region: Line(0)..Line(screen_lines as i32),
            seen_resize_gen: 0,
            scrolled: 0,
            last_primary_history: 0,
        }
    }

    /// Re-sync `scroll_region` whenever `Pty::resize` bumped `resize_gen`
    /// (`Term::resize` resets `Term::scroll_region` to `0..screen_lines`).
    pub(crate) fn sync_resize<T: EventListener>(&mut self, term: &Term<T>, resize_gen: u64) {
        if resize_gen != self.seen_resize_gen {
            self.seen_resize_gen = resize_gen;
            self.scroll_region = Line(0)..Line(term.grid().screen_lines() as i32);
        }
    }

    /// Drain accumulated primary scroll lines and the primary-screen history
    /// size observed right after the last primary scroll.
    pub(crate) fn take_scroll(&mut self) -> Option<(usize, usize)> {
        if self.scrolled > 0 {
            Some((
                std::mem::take(&mut self.scrolled),
                self.last_primary_history,
            ))
        } else {
            None
        }
    }
}

/// Transparent `vte::ansi::Handler` wrapper around `&mut Term<T>` that forwards
/// every method to `self.term` and records exact primary-screen line rotations
/// in `self.observer`.
pub(crate) struct TrackedTerm<'a, T: EventListener> {
    pub(crate) term: &'a mut Term<T>,
    pub(crate) observer: &'a mut PrimaryScrollObserver,
}

impl<T: EventListener> TrackedTerm<'_, T> {
    #[inline]
    fn record(&mut self, lines: usize) {
        if lines > 0 {
            self.observer.scrolled = self.observer.scrolled.saturating_add(lines);
            self.observer.last_primary_history = self.term.grid().history_size();
        }
    }
}

/// Exact number of lines `Grid::clear_viewport` (`alacritty_terminal 0.26.0`)
/// will scroll upward on `ClearMode::All` while on the primary screen.
fn viewport_clear_scroll_lines<T>(term: &Term<T>) -> usize {
    let grid = term.grid();
    let screen_lines = grid.screen_lines();
    if screen_lines == 0 {
        return 0;
    }
    let end = Point::new(Line(screen_lines as i32 - 1), Column(grid.columns()));
    let mut iter = grid.iter_from(end);
    while let Some(cell) = iter.prev() {
        if !cell.is_empty() || cell.point.line < 0 {
            break;
        }
    }
    (iter.point().line.0 + 1).max(0) as usize
}

impl<T: EventListener> Handler for TrackedTerm<'_, T> {
    #[inline]
    fn set_title(&mut self, title: Option<String>) {
        self.term.set_title(title);
    }

    #[inline]
    fn set_cursor_style(&mut self, style: Option<CursorStyle>) {
        self.term.set_cursor_style(style);
    }

    #[inline]
    fn set_cursor_shape(&mut self, shape: CursorShape) {
        self.term.set_cursor_shape(shape);
    }

    #[inline]
    fn input(&mut self, c: char) {
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let sr = &self.observer.scroll_region;
        let grid = self.term.grid();
        let before_line = grid.cursor.point.line;
        let before_col = grid.cursor.point.column;
        let before_needs_wrap = grid.cursor.input_needs_wrap;
        let cols = grid.columns();
        let maybe_scroll = !alt
            && sr.start == Line(0)
            && self.term.mode().contains(TermMode::LINE_WRAP)
            && before_line + 1 == sr.end
            && (before_needs_wrap || before_col.0 + 1 >= cols);
        self.term.input(c);
        if maybe_scroll {
            let grid = self.term.grid();
            let after_col = grid.cursor.point.column;
            let after_needs_wrap = grid.cursor.input_needs_wrap;
            let fresh_wide_at_col0 = {
                let cell = &grid[before_line][Column(0)];
                cell.flags.contains(Flags::WIDE_CHAR) && cell.c == c && cell.zerowidth().is_none()
            };
            let wrapped = if before_needs_wrap {
                !after_needs_wrap || after_col < before_col || fresh_wide_at_col0
            } else {
                fresh_wide_at_col0
            };
            if wrapped {
                self.record(1);
            }
        }
    }

    #[inline]
    fn goto(&mut self, line: i32, col: usize) {
        self.term.goto(line, col);
    }

    #[inline]
    fn goto_line(&mut self, line: i32) {
        self.term.goto_line(line);
    }

    #[inline]
    fn goto_col(&mut self, col: usize) {
        self.term.goto_col(col);
    }

    #[inline]
    fn insert_blank(&mut self, count: usize) {
        self.term.insert_blank(count);
    }

    #[inline]
    fn move_up(&mut self, rows: usize) {
        self.term.move_up(rows);
    }

    #[inline]
    fn move_down(&mut self, rows: usize) {
        self.term.move_down(rows);
    }

    #[inline]
    fn identify_terminal(&mut self, intermediate: Option<char>) {
        self.term.identify_terminal(intermediate);
    }

    #[inline]
    fn device_status(&mut self, arg: usize) {
        self.term.device_status(arg);
    }

    #[inline]
    fn move_forward(&mut self, cols: usize) {
        self.term.move_forward(cols);
    }

    #[inline]
    fn move_backward(&mut self, cols: usize) {
        self.term.move_backward(cols);
    }

    #[inline]
    fn move_down_and_cr(&mut self, rows: usize) {
        self.term.move_down_and_cr(rows);
    }

    #[inline]
    fn move_up_and_cr(&mut self, rows: usize) {
        self.term.move_up_and_cr(rows);
    }

    #[inline]
    fn put_tab(&mut self, count: u16) {
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let sr = &self.observer.scroll_region;
        let will_scroll = !alt
            && sr.start == Line(0)
            && self.term.grid().cursor.input_needs_wrap
            && self.term.mode().contains(TermMode::LINE_WRAP)
            && self.term.grid().cursor.point.line + 1 == sr.end;
        self.term.put_tab(count);
        if will_scroll {
            self.record(1);
        }
    }

    #[inline]
    fn backspace(&mut self) {
        self.term.backspace();
    }

    #[inline]
    fn carriage_return(&mut self) {
        self.term.carriage_return();
    }

    #[inline]
    fn linefeed(&mut self) {
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let sr = &self.observer.scroll_region;
        let will_scroll =
            !alt && sr.start == Line(0) && self.term.grid().cursor.point.line + 1 == sr.end;
        self.term.linefeed();
        if will_scroll {
            self.record(1);
        }
    }

    #[inline]
    fn bell(&mut self) {
        self.term.bell();
    }

    #[inline]
    fn substitute(&mut self) {
        self.term.substitute();
    }

    #[inline]
    fn newline(&mut self) {
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let sr = &self.observer.scroll_region;
        let will_scroll =
            !alt && sr.start == Line(0) && self.term.grid().cursor.point.line + 1 == sr.end;
        self.term.newline();
        if will_scroll {
            self.record(1);
        }
    }

    #[inline]
    fn set_horizontal_tabstop(&mut self) {
        self.term.set_horizontal_tabstop();
    }

    #[inline]
    fn scroll_up(&mut self, lines: usize) {
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let sr = &self.observer.scroll_region;
        let n = if !alt && sr.start == Line(0) {
            lines.min((sr.end - sr.start).0.max(0) as usize)
        } else {
            0
        };
        self.term.scroll_up(lines);
        if n > 0 {
            self.record(n);
        }
    }

    #[inline]
    fn scroll_down(&mut self, lines: usize) {
        self.term.scroll_down(lines);
    }

    #[inline]
    fn insert_blank_lines(&mut self, lines: usize) {
        self.term.insert_blank_lines(lines);
    }

    #[inline]
    fn delete_lines(&mut self, lines: usize) {
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let sr = &self.observer.scroll_region;
        let cur_line = self.term.grid().cursor.point.line;
        let n = if !alt && sr.start == Line(0) && cur_line == Line(0) && sr.contains(&cur_line) {
            lines
                .min(self.term.grid().screen_lines())
                .min((sr.end - sr.start).0.max(0) as usize)
        } else {
            0
        };
        self.term.delete_lines(lines);
        if n > 0 {
            self.record(n);
        }
    }

    #[inline]
    fn erase_chars(&mut self, count: usize) {
        self.term.erase_chars(count);
    }

    #[inline]
    fn delete_chars(&mut self, count: usize) {
        self.term.delete_chars(count);
    }

    #[inline]
    fn move_backward_tabs(&mut self, count: u16) {
        self.term.move_backward_tabs(count);
    }

    #[inline]
    fn move_forward_tabs(&mut self, count: u16) {
        self.term.move_forward_tabs(count);
    }

    #[inline]
    fn save_cursor_position(&mut self) {
        self.term.save_cursor_position();
    }

    #[inline]
    fn restore_cursor_position(&mut self) {
        self.term.restore_cursor_position();
    }

    #[inline]
    fn clear_line(&mut self, mode: LineClearMode) {
        self.term.clear_line(mode);
    }

    #[inline]
    fn clear_screen(&mut self, mode: ClearMode) {
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let positions = if matches!(mode, ClearMode::All) && !alt {
            viewport_clear_scroll_lines(self.term)
        } else {
            0
        };
        self.term.clear_screen(mode);
        if positions > 0 {
            self.record(positions);
        }
    }

    #[inline]
    fn clear_tabs(&mut self, mode: TabulationClearMode) {
        self.term.clear_tabs(mode);
    }

    #[inline]
    fn set_tabs(&mut self, interval: u16) {
        self.term.set_tabs(interval);
    }

    #[inline]
    fn reset_state(&mut self) {
        self.term.reset_state();
        self.observer.scroll_region = Line(0)..Line(self.term.grid().screen_lines() as i32);
    }

    #[inline]
    fn reverse_index(&mut self) {
        self.term.reverse_index();
    }

    #[inline]
    fn terminal_attribute(&mut self, attr: Attr) {
        self.term.terminal_attribute(attr);
    }

    #[inline]
    fn set_mode(&mut self, mode: Mode) {
        self.term.set_mode(mode);
    }

    #[inline]
    fn unset_mode(&mut self, mode: Mode) {
        self.term.unset_mode(mode);
    }

    #[inline]
    fn report_mode(&mut self, mode: Mode) {
        self.term.report_mode(mode);
    }

    #[inline]
    fn set_private_mode(&mut self, mode: PrivateMode) {
        self.term.set_private_mode(mode);
        if matches!(mode, PrivateMode::Named(NamedPrivateMode::ColumnMode)) {
            self.observer.scroll_region = Line(0)..Line(self.term.grid().screen_lines() as i32);
        }
    }

    #[inline]
    fn unset_private_mode(&mut self, mode: PrivateMode) {
        self.term.unset_private_mode(mode);
        if matches!(mode, PrivateMode::Named(NamedPrivateMode::ColumnMode)) {
            self.observer.scroll_region = Line(0)..Line(self.term.grid().screen_lines() as i32);
        }
    }

    #[inline]
    fn report_private_mode(&mut self, mode: PrivateMode) {
        self.term.report_private_mode(mode);
    }

    #[inline]
    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        self.term.set_scrolling_region(top, bottom);
        let screen_lines = self.term.grid().screen_lines();
        let bottom = bottom.unwrap_or(screen_lines);
        if top < bottom {
            let start = Line(top.saturating_sub(1) as i32);
            let end = Line(bottom as i32);
            let max_line = Line(screen_lines as i32);
            self.observer.scroll_region = start.min(max_line)..end.min(max_line);
        }
    }

    #[inline]
    fn set_keypad_application_mode(&mut self) {
        self.term.set_keypad_application_mode();
    }

    #[inline]
    fn unset_keypad_application_mode(&mut self) {
        self.term.unset_keypad_application_mode();
    }

    #[inline]
    fn set_active_charset(&mut self, index: CharsetIndex) {
        self.term.set_active_charset(index);
    }

    #[inline]
    fn configure_charset(&mut self, index: CharsetIndex, charset: StandardCharset) {
        self.term.configure_charset(index, charset);
    }

    #[inline]
    fn set_color(&mut self, index: usize, color: Rgb) {
        self.term.set_color(index, color);
    }

    #[inline]
    fn dynamic_color_sequence(&mut self, prefix: String, index: usize, terminator: &str) {
        self.term.dynamic_color_sequence(prefix, index, terminator);
    }

    #[inline]
    fn reset_color(&mut self, index: usize) {
        self.term.reset_color(index);
    }

    #[inline]
    fn clipboard_store(&mut self, clipboard: u8, base64: &[u8]) {
        self.term.clipboard_store(clipboard, base64);
    }

    #[inline]
    fn clipboard_load(&mut self, clipboard: u8, terminator: &str) {
        self.term.clipboard_load(clipboard, terminator);
    }

    #[inline]
    fn decaln(&mut self) {
        self.term.decaln();
    }

    #[inline]
    fn push_title(&mut self) {
        self.term.push_title();
    }

    #[inline]
    fn pop_title(&mut self) {
        self.term.pop_title();
    }

    #[inline]
    fn text_area_size_pixels(&mut self) {
        self.term.text_area_size_pixels();
    }

    #[inline]
    fn text_area_size_chars(&mut self) {
        self.term.text_area_size_chars();
    }

    #[inline]
    fn set_hyperlink(&mut self, hyperlink: Option<Hyperlink>) {
        self.term.set_hyperlink(hyperlink);
    }

    #[inline]
    fn set_mouse_cursor_icon(&mut self, icon: CursorIcon) {
        self.term.set_mouse_cursor_icon(icon);
    }

    #[inline]
    fn report_keyboard_mode(&mut self) {
        self.term.report_keyboard_mode();
    }

    #[inline]
    fn push_keyboard_mode(&mut self, mode: KeyboardModes) {
        self.term.push_keyboard_mode(mode);
    }

    #[inline]
    fn pop_keyboard_modes(&mut self, to_pop: u16) {
        self.term.pop_keyboard_modes(to_pop);
    }

    #[inline]
    fn set_keyboard_mode(&mut self, mode: KeyboardModes, behavior: KeyboardModesApplyBehavior) {
        Handler::set_keyboard_mode(self.term, mode, behavior);
    }

    #[inline]
    fn set_modify_other_keys(&mut self, mode: ModifyOtherKeys) {
        self.term.set_modify_other_keys(mode);
    }

    #[inline]
    fn report_modify_other_keys(&mut self) {
        self.term.report_modify_other_keys();
    }

    #[inline]
    fn set_scp(&mut self, char_path: ScpCharPath, update_mode: ScpUpdateMode) {
        self.term.set_scp(char_path, update_mode);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::GridSize;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config as TermConfig;
    use alacritty_terminal::vte::ansi::Processor;

    fn make_term(cols: usize, rows: usize, scrollback: usize) -> Term<VoidListener> {
        let cfg = TermConfig {
            scrolling_history: scrollback,
            ..TermConfig::default()
        };
        Term::new(cfg, &GridSize { cols, rows }, VoidListener)
    }

    fn feed(
        term: &mut Term<VoidListener>,
        obs: &mut PrimaryScrollObserver,
        proc_: &mut Processor,
        bytes: &[u8],
    ) -> Option<(usize, usize)> {
        let mut tracked = TrackedTerm {
            term,
            observer: obs,
        };
        proc_.advance(&mut tracked, bytes);
        obs.take_scroll()
    }

    fn line_text(term: &Term<VoidListener>, line: Line) -> String {
        let grid = term.grid();
        let cols = grid.columns();
        let mut s = String::with_capacity(cols);
        for c in 0..cols {
            let cell = &grid[line][Column(c)];
            if !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                s.push(cell.c);
            }
        }
        s.trim_end().to_string()
    }

    #[test]
    fn tracks_scroll_counts_below_and_at_scrollback_cap() {
        let mut term = make_term(16, 4, 5);
        let mut obs = PrimaryScrollObserver::new(4);
        let mut proc_: Processor = Processor::new();

        // Emit 25 lines with newlines (lines 0..3 fill screen, then 22 scrolls).
        let mut total_scrolled = 0usize;
        let mut last_hist = 0usize;
        let mut tracked_row_for_l20: Option<i32> = None;
        for i in 0..25 {
            if i == 20 {
                tracked_row_for_l20 = Some(term.grid().cursor.point.line.0);
            }
            let chunk = format!("L{i:02}\r\n");
            if let Some((n, h)) = feed(&mut term, &mut obs, &mut proc_, chunk.as_bytes()) {
                total_scrolled += n;
                last_hist = h;
                if let Some(r) = &mut tracked_row_for_l20 {
                    *r -= n as i32;
                }
            }
        }
        // 4-row screen: first 3 newlines advance rows 0->1->2->3; remaining 22 scroll.
        assert_eq!(total_scrolled, 22, "must not stall once history hits cap 5");
        assert_eq!(last_hist, 5);
        assert_eq!(term.grid().history_size(), 5);
        let r20 = tracked_row_for_l20.expect("L20 recorded");
        assert_eq!(
            line_text(&term, Line(r20)),
            "L20",
            "shifted line coordinate must still point to exact L20 row at cap"
        );
    }

    #[test]
    fn zero_scrollback_still_reports_exact_scrolled_lines() {
        let mut term = make_term(12, 4, 0);
        let mut obs = PrimaryScrollObserver::new(4);
        let mut proc_: Processor = Processor::new();

        let res = feed(&mut term, &mut obs, &mut proc_, b"a\nb\nc\nd\ne\nf\ng\n");
        // 7 newlines on 4-row screen -> 3 advances + 4 scrolls; history remains 0.
        assert_eq!(res, Some((4, 0)));
        assert_eq!(term.grid().history_size(), 0);
    }

    #[test]
    fn tracks_ascii_and_wide_cjk_line_wrap_scrolls() {
        // 4-col, 2-row terminal so wrap reaches bottom quickly.
        let mut term = make_term(4, 2, 10);
        let mut obs = PrimaryScrollObserver::new(2);
        let mut proc_: Processor = Processor::new();

        // Fill row 0 ("abcd"), wrap to row 1 ("efgh"), then 'i' triggers wrap-scroll 1.
        assert_eq!(feed(&mut term, &mut obs, &mut proc_, b"abcdefgh"), None);
        assert_eq!(feed(&mut term, &mut obs, &mut proc_, b"i"), Some((1, 1)));
        assert_eq!(line_text(&term, Line(-1)), "abcd");
        assert_eq!(line_text(&term, Line(0)), "efgh");
        assert_eq!(line_text(&term, Line(1)), "i");

        // Advance cursor to last column (col 3) on row 1, then send a 2-col CJK char:
        // must wrap before writing wide char, triggering 1 scroll.
        assert_eq!(feed(&mut term, &mut obs, &mut proc_, b"jk"), None);
        assert_eq!(
            feed(&mut term, &mut obs, &mut proc_, "中".as_bytes()),
            Some((1, 2))
        );
        assert_eq!(line_text(&term, Line(0)), "ijk");
        assert_eq!(line_text(&term, Line(1)), "中");

        // Also verify 2-col terminal with back-to-back wide chars (input_needs_wrap stays true).
        let mut narrow = make_term(2, 2, 10);
        let mut narrow_obs = PrimaryScrollObserver::new(2);
        let mut narrow_proc: Processor = Processor::new();
        assert_eq!(
            feed(
                &mut narrow,
                &mut narrow_obs,
                &mut narrow_proc,
                "中".as_bytes()
            ),
            None
        );
        assert_eq!(
            feed(
                &mut narrow,
                &mut narrow_obs,
                &mut narrow_proc,
                "文".as_bytes()
            ),
            None
        );
        assert_eq!(
            feed(
                &mut narrow,
                &mut narrow_obs,
                &mut narrow_proc,
                "字".as_bytes()
            ),
            Some((1, 1))
        );
        assert_eq!(line_text(&narrow, Line(-1)), "中");
        assert_eq!(line_text(&narrow, Line(0)), "文");
        assert_eq!(line_text(&narrow, Line(1)), "字");
    }

    #[test]
    fn decstbm_inner_region_does_not_report_top_scroll() {
        let mut term = make_term(12, 4, 10);
        let mut obs = PrimaryScrollObserver::new(4);
        let mut proc_: Processor = Processor::new();

        // Set inner scroll region rows 2..=3 (`\x1b[2;3r`), move to row 3, emit newlines.
        let res = feed(
            &mut term,
            &mut obs,
            &mut proc_,
            b"\x1b[2;3r\x1b[3;1H\n\n\n\n\x1b[2S",
        );
        assert_eq!(
            res, None,
            "inner DECSTBM must not report primary history scroll"
        );
        assert_eq!(term.grid().history_size(), 0);

        // Reset DECSTBM (`\x1b[r`), jump to bottom row 4, emit 2 newlines -> reports 2.
        let res = feed(&mut term, &mut obs, &mut proc_, b"\x1b[r\x1b[4;1H\n\n");
        assert_eq!(res, Some((2, 2)));
    }

    #[test]
    fn alt_screen_scrolls_ignored_and_primary_history_preserved_in_mixed_burst() {
        let mut term = make_term(12, 4, 10);
        let mut obs = PrimaryScrollObserver::new(4);
        let mut proc_: Processor = Processor::new();

        // Move to bottom row, then in ONE burst scroll 2 primary lines, enter alt
        // screen (`?1049h`), and emit 5 newlines on the alt screen.
        assert_eq!(feed(&mut term, &mut obs, &mut proc_, b"\x1b[4;1H"), None);
        let res = feed(
            &mut term,
            &mut obs,
            &mut proc_,
            b"\n\n\x1b[?1049h\n\n\n\n\n",
        );
        assert!(term.mode().contains(TermMode::ALT_SCREEN));
        // Must report ONLY the 2 primary scrolls AND the primary history (2), not alt's 0!
        assert_eq!(res, Some((2, 2)));

        // Further scrolls while on alt screen are completely ignored.
        assert_eq!(
            feed(&mut term, &mut obs, &mut proc_, b"\n\n\n\x1b[2S"),
            None
        );

        // Leave alt screen and scroll 1 more primary line -> history is now 3.
        let res = feed(&mut term, &mut obs, &mut proc_, b"\x1b[?1049l\n");
        assert!(!term.mode().contains(TermMode::ALT_SCREEN));
        assert_eq!(res, Some((1, 3)));
    }

    #[test]
    fn sync_resize_and_delete_lines_and_clear_viewport_are_observed() {
        let mut term = make_term(10, 4, 10);
        let mut obs = PrimaryScrollObserver::new(4);
        let mut proc_: Processor = Processor::new();

        // Set inner region, then simulate resize + sync_resize -> region resets to 0..3.
        feed(&mut term, &mut obs, &mut proc_, b"\x1b[2;3r");
        term.resize(GridSize { cols: 10, rows: 3 });
        obs.sync_resize(&term, 1);
        let res = feed(&mut term, &mut obs, &mut proc_, b"\x1b[3;1H\n");
        assert_eq!(res, Some((1, 1)));

        // `CSI 2 M` (delete_lines) at line 0 scrolls top-anchored primary grid by 2.
        let res = feed(&mut term, &mut obs, &mut proc_, b"\x1b[1;1H\x1b[2M");
        assert_eq!(res, Some((2, 3)));
        // `CSI 1 M` at line 1 does NOT rotate history (`origin != 0`).
        let res = feed(&mut term, &mut obs, &mut proc_, b"\x1b[2;1H\x1b[1M");
        assert_eq!(res, None);

        // `CSI 2 J` (ClearMode::All) on non-empty primary viewport scrolls non-empty lines into history.
        feed(&mut term, &mut obs, &mut proc_, b"\x1b[1;1Hrow0\r\nrow1");
        let hist_before = term.grid().history_size();
        let res = feed(&mut term, &mut obs, &mut proc_, b"\x1b[2J");
        let hist_after = term.grid().history_size();
        assert_eq!(res, Some((hist_after - hist_before, hist_after)));
        assert_eq!(res.unwrap().0, 2);
    }

    #[test]
    fn same_dimension_resize_noop_preserves_decstbm_until_real_resize() {
        fn resize_term(
            term: &mut Term<VoidListener>,
            resize_gen: &mut u64,
            cols: usize,
            rows: usize,
        ) {
            let dims_changed = term.columns() != cols || term.screen_lines() != rows;
            term.resize(GridSize { cols, rows });
            if dims_changed {
                *resize_gen += 1;
            }
        }

        let mut term = make_term(10, 5, 20);
        let mut obs = PrimaryScrollObserver::new(5);
        let mut proc_: Processor = Processor::new();
        let mut resize_gen = 0u64;

        // Top-anchored DECSTBM (`\x1b[1;3r` -> rows 0..3): a same-dimension
        // `Term::resize` returns early without resetting `scroll_region`, so
        // `resize_gen` stays unchanged and `sync_resize` preserves `0..3`.
        feed(&mut term, &mut obs, &mut proc_, b"\x1b[1;3r");
        resize_term(&mut term, &mut resize_gen, 10, 5);
        assert_eq!(resize_gen, 0);
        obs.sync_resize(&term, resize_gen);
        let res = feed(&mut term, &mut obs, &mut proc_, b"\x1b[3;1H\n\n");
        assert_eq!(term.grid().history_size(), 2);
        assert_eq!(
            res,
            Some((2, 2)),
            "same-dimension resize must keep tracking primary scrolls at row 3"
        );

        // Inner DECSTBM (`\x1b[2;4r` -> rows 1..4): a same-dimension resize
        // must likewise preserve the inner region so inner scrolls stay ignored.
        feed(&mut term, &mut obs, &mut proc_, b"\x1b[2;4r");
        resize_term(&mut term, &mut resize_gen, 10, 5);
        assert_eq!(resize_gen, 0);
        obs.sync_resize(&term, resize_gen);
        let res = feed(&mut term, &mut obs, &mut proc_, b"\x1b[4;1H\n\n\x1b[2S");
        assert_eq!(term.grid().history_size(), 2);
        assert_eq!(
            res, None,
            "same-dimension resize must keep ignoring inner DECSTBM scrolls"
        );

        // A real row change (5 -> 4) resets `Term::scroll_region` to `0..4` and
        // bumps `resize_gen`, so `sync_resize` re-syncs to `0..4`.
        resize_term(&mut term, &mut resize_gen, 10, 4);
        assert_eq!(resize_gen, 1);
        obs.sync_resize(&term, resize_gen);
        let hist_before = term.grid().history_size();
        let res = feed(&mut term, &mut obs, &mut proc_, b"\x1b[4;1H\n\n");
        let hist_after = term.grid().history_size();
        assert_eq!(hist_after - hist_before, 2);
        assert_eq!(
            res,
            Some((2, hist_after)),
            "real row resize must reset scroll_region to 0..screen_lines"
        );

        // A real column-only change (10 -> 12) also resets `Term::scroll_region`
        // to `0..4` and bumps `resize_gen`.
        feed(&mut term, &mut obs, &mut proc_, b"\x1b[1;3r");
        resize_term(&mut term, &mut resize_gen, 12, 4);
        assert_eq!(resize_gen, 2);
        obs.sync_resize(&term, resize_gen);
        let hist_before = term.grid().history_size();
        assert_eq!(
            feed(&mut term, &mut obs, &mut proc_, b"\x1b[3;1H\n"),
            None,
            "row 3 must no longer scroll after column-only resize reset scroll_region"
        );
        let res = feed(&mut term, &mut obs, &mut proc_, b"\n");
        let hist_after = term.grid().history_size();
        assert_eq!(hist_after - hist_before, 1);
        assert_eq!(
            res,
            Some((1, hist_after)),
            "row 4 must scroll after column-only resize reset scroll_region to 0..4"
        );
    }
}
