//! Deterministic Unicode, grapheme, copy-fidelity, and width-change scrollback
//! selection corpus.
//!
//! Exercises ONLY public `glassy` and `alacritty_terminal` APIs in-memory (no
//! shell spawn, no real clipboard, no `$HOME`/profile access, no GUI window) to
//! verify selection extraction, grapheme reconstruction, word boundaries,
//! plain-link scanning, scrollback indexing, and resize reflow invariants.

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config as TermConfig, SEMANTIC_ESCAPE_CHARS};
use alacritty_terminal::vte::ansi::{CursorShape, Processor};

use glassy::app::{
    PlainLink, build_grapheme, collect_display_row, scan_plain_links, selection_to_html,
};
use glassy::pty::{
    GridSize, ScrollbackBackgroundPolicy, apply_scrollback_background_policy, merge_word_separators,
};

fn make_term(
    cols: usize,
    rows: usize,
    scrollback: usize,
    extra_word_seps: &str,
) -> Term<VoidListener> {
    let size = GridSize { cols, rows };
    let semantic_escape_chars = merge_word_separators(SEMANTIC_ESCAPE_CHARS, extra_word_seps);
    let config = TermConfig {
        scrolling_history: scrollback,
        semantic_escape_chars,
        ..TermConfig::default()
    };
    Term::new(config, &size, VoidListener)
}

fn feed(term: &mut Term<VoidListener>, text: &str) {
    let mut parser: Processor = Processor::new();
    parser.advance(term, text.as_bytes());
}

fn select_simple(
    term: &mut Term<VoidListener>,
    start: (i32, usize, Side),
    end: (i32, usize, Side),
) -> Option<String> {
    let mut sel = Selection::new(
        SelectionType::Simple,
        Point::new(Line(start.0), Column(start.1)),
        start.2,
    );
    sel.update(Point::new(Line(end.0), Column(end.1)), end.2);
    term.selection = Some(sel);
    term.selection_to_string()
}

fn select_block(
    term: &mut Term<VoidListener>,
    start: (i32, usize, Side),
    end: (i32, usize, Side),
) -> Option<String> {
    let mut sel = Selection::new(
        SelectionType::Block,
        Point::new(Line(start.0), Column(start.1)),
        start.2,
    );
    sel.update(Point::new(Line(end.0), Column(end.1)), end.2);
    term.selection = Some(sel);
    term.selection_to_string()
}

/// Select every logical line from `topmost_line()` through `bottommost_line()`
/// via `SelectionType::Lines`, verifying `WRAPLINE` unwrapping across the whole
/// scrollback + viewport buffer.
fn select_all_logical_lines(term: &mut Term<VoidListener>) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = term.topmost_line();
    let bottom = term.bottommost_line();
    while line <= bottom {
        let sel = Selection::new(
            SelectionType::Lines,
            Point::new(line, Column(0)),
            Side::Left,
        );
        let range = sel
            .to_range(term)
            .expect("Lines selection within grid bounds must produce a range");
        term.selection = Some(sel);
        let copied = term
            .selection_to_string()
            .expect("Lines selection must yield text");
        let stripped = copied
            .strip_suffix('\n')
            .expect("SelectionType::Lines output must end with newline");
        out.push(stripped.to_string());
        line = range.end.line + 1i32;
    }
    term.selection = None;
    while out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    out
}

// =============================================================================
// 1. Double-width CJK & emoji wide-char spacer cells
// =============================================================================

#[test]
fn wide_cjk_selection_starting_and_ending_on_spacer_preserves_base_glyph() {
    let mut term = make_term(20, 4, 20, "");
    // Columns: 0-1='前', 2-3='漢', 4-5='字', 6-7='後'
    feed(&mut term, "前漢字後");

    // Verify grid flags before selecting.
    assert!(
        term.grid()[Line(0)][Column(2)]
            .flags
            .contains(Flags::WIDE_CHAR)
    );
    assert!(
        term.grid()[Line(0)][Column(3)]
            .flags
            .contains(Flags::WIDE_CHAR_SPACER)
    );

    // Full span across all 4 CJK glyphs: no spacer artifacts.
    assert_eq!(
        select_simple(&mut term, (0, 0, Side::Left), (0, 7, Side::Right)).as_deref(),
        Some("前漢字後")
    );

    // Start ON WIDE_CHAR_SPACER (col 3, right half of '漢') -> must include '漢'.
    assert_eq!(
        select_simple(&mut term, (0, 3, Side::Left), (0, 7, Side::Right)).as_deref(),
        Some("漢字後")
    );

    // End ON left half of '漢' (col 2) -> must include '漢' without splitting.
    assert_eq!(
        select_simple(&mut term, (0, 0, Side::Left), (0, 2, Side::Right)).as_deref(),
        Some("前漢")
    );

    // End ON right half (spacer) of '漢' (col 3) -> identical, no duplicate space.
    assert_eq!(
        select_simple(&mut term, (0, 0, Side::Left), (0, 3, Side::Right)).as_deref(),
        Some("前漢")
    );

    // Single-cell selection on ONLY the WIDE_CHAR_SPACER of '漢' (col 3) -> "漢".
    assert_eq!(
        select_simple(&mut term, (0, 3, Side::Left), (0, 3, Side::Right)).as_deref(),
        Some("漢")
    );

    // Selection starting on the trailing spacer of '後' (col 7) through blank
    // padding cells (col 19) -> keeps '後' and trims trailing blanks.
    assert_eq!(
        select_simple(&mut term, (0, 7, Side::Left), (0, 19, Side::Right)).as_deref(),
        Some("後")
    );

    // Visual highlight consistency: when only the spacer (col 3) is inside the
    // SelectionRange, `contains_cell` must report the base cell (col 2) selected.
    let mut spacer_sel = Selection::new(
        SelectionType::Simple,
        Point::new(Line(0), Column(3)),
        Side::Left,
    );
    spacer_sel.update(Point::new(Line(0), Column(3)), Side::Right);
    let range = spacer_sel.to_range(&term).expect("non-empty spacer range");
    let mut row_buf = Vec::new();
    assert!(collect_display_row(term.grid(), 0, 0, &mut row_buf));
    assert!(
        range.contains_cell(
            &row_buf[2],
            Point::new(Line(0), Column(19)),
            CursorShape::Beam
        ),
        "base WIDE_CHAR cell must highlight when its spacer is selected"
    );
}

#[test]
fn wide_cjk_and_emoji_block_selection_respects_spacer_boundaries() {
    let mut term = make_term(20, 4, 20, "");
    // Row 0: a(0) 漢(1,2) 字(3,4) b(5)
    // Row 1: c(0) 🚀(1,2) 語(3,4) d(5)
    // Row 2: e(0) 1(1) 2(2) 3(3) 4(4) f(5)
    feed(&mut term, "a漢字b\r\nc🚀語d\r\ne1234f");

    // Block starting on column 2 (WIDE_CHAR_SPACER of '漢' and '🚀') through col 4:
    // rows 0 and 1 back up to include the base wide glyph; row 2 starts at '2'.
    assert_eq!(
        select_block(&mut term, (0, 2, Side::Left), (2, 4, Side::Right)).as_deref(),
        Some("漢字\n🚀語\n234")
    );

    // Block ending on column 1 (left half of '漢' and '🚀'): includes full wide glyph.
    assert_eq!(
        select_block(&mut term, (0, 0, Side::Left), (2, 1, Side::Right)).as_deref(),
        Some("a漢\nc🚀\ne1")
    );

    // Block ending on column 2 (right spacer of '漢' and '🚀'): no duplicate spaces.
    assert_eq!(
        select_block(&mut term, (0, 0, Side::Left), (2, 2, Side::Right)).as_deref(),
        Some("a漢\nc🚀\ne12")
    );
}

// =============================================================================
// 2. Combining marks, variation selectors, ZWJ, flags & skin-tone clusters
// =============================================================================

#[test]
fn combining_marks_zwj_flags_and_modifiers_preserved_in_all_selection_modes() {
    let nfd_acute = "e\u{0301}";
    let stacked = "a\u{0308}\u{0323}";
    let jp_nfd = "か\u{3099}";
    let trans_flag = "\u{1F3F3}\u{FE0F}\u{200D}\u{26A7}\u{FE0F}";
    let technologist = "\u{1F468}\u{200D}\u{1F4BB}";
    let jp_flag = "\u{1F1EF}\u{1F1F5}";
    let thumbs_med = "\u{1F44D}\u{1F3FD}";

    let row0_expected = format!("{nfd_acute} {stacked} {jp_nfd} {trans_flag}");
    let row1_expected = format!("{technologist} {jp_flag} {thumbs_med}");

    let mut term = make_term(40, 4, 20, "");
    feed(&mut term, &format!("{row0_expected}\r\n{row1_expected}"));

    // Verify grid zerowidth attachment and `build_grapheme` reconstruction on both rows.
    let mut row0_buf = Vec::new();
    let mut row1_buf = Vec::new();
    assert!(collect_display_row(term.grid(), 0, 0, &mut row0_buf));
    assert!(collect_display_row(term.grid(), 1, 0, &mut row1_buf));

    assert_eq!(row0_buf[0].cell.c, 'e');
    assert_eq!(row0_buf[0].cell.zerowidth(), Some(&['\u{0301}'][..]));

    let trans_col = row0_buf
        .iter()
        .position(|c| c.cell.c == '\u{1F3F3}')
        .expect("trans flag base present");
    let (trans_comb, trans_len) = build_grapheme(&row0_buf, trans_col, 0);
    assert!(trans_comb.contains(&'\u{200D}') && trans_comb.contains(&'\u{26A7}'));
    assert!(trans_len >= 2);

    let tech_col = row1_buf
        .iter()
        .position(|c| c.cell.c == '\u{1F468}')
        .expect("technologist base present");
    let (tech_comb, tech_len) = build_grapheme(&row1_buf, tech_col, 1);
    assert!(tech_comb.contains(&'\u{200D}') && tech_comb.contains(&'\u{1F4BB}'));
    assert_eq!(tech_len, 4);

    let flag_col = row1_buf
        .iter()
        .position(|c| c.cell.c == '\u{1F1EF}')
        .expect("regional indicator J present");
    let (flag_comb, flag_len) = build_grapheme(&row1_buf, flag_col, 1);
    assert_eq!(flag_comb, vec!['\u{1F1F5}']);
    assert!(flag_len >= 2);

    let thumb_col = row1_buf
        .iter()
        .position(|c| c.cell.c == '\u{1F44D}')
        .expect("thumbs-up base present");
    let (thumb_comb, thumb_len) = build_grapheme(&row1_buf, thumb_col, 1);
    assert_eq!(thumb_comb, vec!['\u{1F3FD}']);
    assert!(thumb_len >= 2);

    // Simple selection across each full grapheme cluster individually.
    assert_eq!(
        select_simple(&mut term, (0, 0, Side::Left), (0, 0, Side::Right)).as_deref(),
        Some(nfd_acute)
    );
    assert_eq!(
        select_simple(
            &mut term,
            (0, trans_col, Side::Left),
            (0, trans_col + trans_len - 1, Side::Right)
        )
        .as_deref(),
        Some(trans_flag)
    );
    assert_eq!(
        select_simple(
            &mut term,
            (1, tech_col, Side::Left),
            (1, tech_col + tech_len - 1, Side::Right)
        )
        .as_deref(),
        Some(technologist)
    );
    assert_eq!(
        select_simple(
            &mut term,
            (1, flag_col, Side::Left),
            (1, flag_col + flag_len - 1, Side::Right)
        )
        .as_deref(),
        Some(jp_flag)
    );
    assert_eq!(
        select_simple(
            &mut term,
            (1, thumb_col, Side::Left),
            (1, thumb_col + thumb_len - 1, Side::Right)
        )
        .as_deref(),
        Some(thumbs_med)
    );

    // Semantic (double-click) selection preserves combining & ZWJ tokens verbatim.
    for (line, col, expected) in [
        (0, 0, nfd_acute),
        (0, trans_col, trans_flag),
        (1, tech_col, technologist),
        (1, flag_col, jp_flag),
        (1, thumb_col, thumbs_med),
    ] {
        term.selection = Some(Selection::new(
            SelectionType::Semantic,
            Point::new(Line(line), Column(col)),
            Side::Left,
        ));
        assert_eq!(term.selection_to_string().as_deref(), Some(expected));
    }

    // Lines selection across both rows.
    let mut lsel = Selection::new(
        SelectionType::Lines,
        Point::new(Line(0), Column(0)),
        Side::Left,
    );
    lsel.update(Point::new(Line(1), Column(0)), Side::Right);
    term.selection = Some(lsel);
    assert_eq!(
        term.selection_to_string().as_deref(),
        Some(format!("{row0_expected}\n{row1_expected}\n").as_str())
    );

    // Rectangular Block selection across rows preserves all zerowidth() marks.
    let block_copied = select_block(&mut term, (0, 0, Side::Left), (1, 39, Side::Right))
        .expect("block selection over Unicode clusters");
    assert_eq!(block_copied, format!("{row0_expected}\n{row1_expected}"));

    // HTML rich-text flavor preserves every Unicode cluster while escaping HTML.
    let html_input = format!("<{row0_expected}> & {row1_expected}");
    let html = selection_to_html(&html_input);
    assert!(html.contains(&format!("&lt;{row0_expected}&gt; &amp; {row1_expected}")));
}

#[test]
fn block_selection_mid_row_combining_and_zwj_columns() {
    let mut term = make_term(20, 4, 20, "");
    // Align clusters in columns 2..8 on every row so a tight inner block slices them.
    // Row 0: "xx" (0..2) + "e\u{0301}" (2) + " " (3) + "🏳️‍⚧️" (4..6) + "yy" (6..8)
    // Row 1: "xx" (0..2) + "か\u{3099}" (2..4) + "👨\u{200D}💻" (4..8) + "zz" (8..10)
    // Row 2: "xx" (0..2) + "short" (2..7)
    feed(
        &mut term,
        "xxe\u{0301} \u{1F3F3}\u{FE0F}\u{200D}\u{26A7}\u{FE0F}yy\r\n\
         xxか\u{3099}\u{1F468}\u{200D}\u{1F4BB}zz\r\n\
         xxshort",
    );

    assert_eq!(
        select_block(&mut term, (0, 2, Side::Left), (2, 7, Side::Right)).as_deref(),
        Some(
            "e\u{0301} \u{1F3F3}\u{FE0F}\u{200D}\u{26A7}\u{FE0F}yy\n\
             か\u{3099}\u{1F468}\u{200D}\u{1F4BB}\n\
             short"
        )
    );
}

// =============================================================================
// 3. Soft-wrapped Unicode lines vs hard newlines & trailing blank trimming
// =============================================================================

#[test]
fn soft_wrapped_unicode_lines_join_without_bogus_newlines_and_keep_hard_breaks() {
    let mut term = make_term(9, 10, 50, "");
    // Odd width 9 forces LEADING_WIDE_CHAR_SPACER | WRAPLINE when a 2-col CJK
    // glyph hits column 8.
    let wrapped_line = "ab漢字e\u{0301}日本語テスト\u{1F468}\u{200D}\u{1F4BB}end";
    let short_line = "短い行";
    feed(&mut term, &format!("{wrapped_line}\r\n\r\n{short_line}"));

    // Confirm row 0 actually soft-wrapped.
    assert!(
        term.grid()[Line(0)][Column(8)]
            .flags
            .contains(Flags::WRAPLINE),
        "long Unicode line must soft-wrap at width 9"
    );

    // Triple-click (`Lines`) on row 0 must expand across all soft-wrapped rows
    // and join into one logical line with zero embedded newlines.
    term.selection = Some(Selection::new(
        SelectionType::Lines,
        Point::new(Line(0), Column(1)),
        Side::Left,
    ));
    assert_eq!(
        term.selection_to_string().as_deref(),
        Some(format!("{wrapped_line}\n").as_str())
    );

    // Simple selection spanning the wrapped line, the blank line, and the short
    // line must join soft wraps while preserving hard newlines and trimming
    // trailing blank cells on the short line.
    let lines = select_all_logical_lines(&mut term);
    assert_eq!(
        lines,
        vec![
            wrapped_line.to_string(),
            String::new(),
            short_line.to_string()
        ]
    );

    let end_line = term.bottommost_line();
    let full = select_simple(&mut term, (0, 0, Side::Left), (end_line.0, 8, Side::Right))
        .expect("full document selection");
    assert_eq!(
        full.trim_end_matches('\n'),
        format!("{wrapped_line}\n\n{short_line}"),
        "soft wrap must unwrap and hard breaks must remain intact: {full:?}"
    );
}

// =============================================================================
// 4. Scrollback & width-change reflow (narrowing, widening, height-only, OOB)
// =============================================================================

#[test]
fn scrollback_unicode_selection_at_nonzero_display_offset_and_cross_boundary() {
    let mut term = make_term(24, 5, 200, "");
    let mut expected = Vec::new();
    for i in 0..25 {
        let line = format!("HIST-{i:02}: café e\u{0301} 漢字{i}");
        feed(&mut term, &format!("{line}\r\n"));
        expected.push(line);
    }

    assert!(
        term.grid().history_size() >= 20,
        "expected >= 20 scrollback lines, got {}",
        term.grid().history_size()
    );

    // Scroll into history and verify `collect_display_row` + `Lines` selection.
    term.scroll_display(Scroll::Delta(12));
    let disp = term.grid().display_offset() as i32;
    assert_eq!(disp, 12);

    let mut vp_row0 = Vec::new();
    assert!(collect_display_row(term.grid(), 0, disp, &mut vp_row0));
    assert_eq!(vp_row0[0].point.line, Line(-disp));

    // Select a purely historical line (`Line(-disp)`).
    term.selection = Some(Selection::new(
        SelectionType::Lines,
        Point::new(Line(-disp), Column(0)),
        Side::Left,
    ));
    let hist_copied = term.selection_to_string().expect("history line copy");
    assert!(
        expected.iter().any(|l| hist_copied == format!("{l}\n")),
        "copied historical row must match exact Unicode source: {hist_copied:?}"
    );

    // Cross-boundary selection from scrollback `Line(-2)` into viewport `Line(1)`.
    let mut cross = Selection::new(
        SelectionType::Lines,
        Point::new(Line(-2), Column(0)),
        Side::Left,
    );
    cross.update(Point::new(Line(1), Column(0)), Side::Right);
    term.selection = Some(cross);
    let cross_copied = term.selection_to_string().expect("cross-boundary copy");
    let cross_lines: Vec<&str> = cross_copied.trim_end_matches('\n').split('\n').collect();
    assert_eq!(cross_lines.len(), 4);
    for l in &cross_lines {
        assert!(
            expected.iter().any(|e| e == l),
            "each cross-boundary line must match original UTF-8: {l:?}"
        );
    }

    // Whole-buffer verification from topmost history line to bottommost viewport.
    assert_eq!(select_all_logical_lines(&mut term), expected);
}

#[test]
fn width_change_reflow_invalidates_stale_selection_and_preserves_unicode_corpus() {
    let corpus = vec![
        "ASCII_WRAP_0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ".to_string(),
        "日本語の長い文字列とe\u{0301}結合文字の折り返しテスト".to_string(),
        "emoji \u{1F468}\u{200D}\u{1F4BB} \u{1F3F3}\u{FE0F}\u{200D}\u{26A7}\u{FE0F} \u{1F44D}\u{1F3FD} \u{1F1EF}\u{1F1F5} tail".to_string(),
        "mixed: a漢b語cか\u{3099}d🚀e".to_string(),
        "short".to_string(),
    ];

    let mut term = make_term(48, 8, 500, "");
    for line in &corpus {
        feed(&mut term, &format!("{line}\r\n"));
    }

    // Seed an active selection before resizing width.
    term.selection = Some(Selection::new(
        SelectionType::Lines,
        Point::new(Line(1), Column(0)),
        Side::Left,
    ));
    assert_eq!(
        term.selection_to_string().as_deref(),
        Some(format!("{}\n", corpus[1]).as_str())
    );

    // Oscillate across odd, even, extreme-narrow (width=2 minimum), and wide
    // column counts, verifying stale selection invalidation on every width
    // change and 100% lossless Unicode logical-line copy after every reflow.
    for cols in [13, 9, 5, 3, 2, 7, 15, 64, 4, 48] {
        // Seed a selection before each resize to confirm width change clears it.
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point::new(term.topmost_line(), Column(0)),
            Side::Left,
        ));
        let top = term.topmost_line();
        if let Some(sel) = term.selection.as_mut() {
            sel.update(Point::new(top, Column(1)), Side::Right);
        }

        term.resize(GridSize { cols, rows: 6 });
        assert!(
            term.selection.is_none(),
            "width change to {cols} cols must clear stale selection"
        );
        assert_eq!(term.selection_to_string(), None);

        // Re-selecting every logical line after reflow must yield the exact
        // lossless Unicode corpus regardless of wrap/spacer rewrites.
        let extracted = select_all_logical_lines(&mut term);
        assert_eq!(
            extracted, corpus,
            "reflow at width {cols} must preserve all Unicode/CJK/combiner/ZWJ lines"
        );
    }
}

#[test]
fn height_only_resize_rotates_active_selection_into_and_out_of_scrollback() {
    let mut term = make_term(30, 8, 100, "");
    feed(
        &mut term,
        "ROW0\r\nROW1\r\nROW2_漢字e\u{0301}\r\nROW3\r\nROW4",
    );

    // Select ROW2 before shrinking height.
    term.selection = Some(Selection::new(
        SelectionType::Lines,
        Point::new(Line(2), Column(0)),
        Side::Left,
    ));
    assert_eq!(
        term.selection_to_string().as_deref(),
        Some("ROW2_漢字e\u{0301}\n")
    );

    // Height-only shrink pushes ROW2 up through the viewport and into scrollback
    // (`Line(-1)`); the selection must rotate with it and keep copying ROW2.
    for rows in [5, 3, 2] {
        term.resize(GridSize { cols: 30, rows });
        assert_eq!(
            term.selection_to_string().as_deref(),
            Some("ROW2_漢字e\u{0301}\n"),
            "height-only shrink to {rows} rows must preserve selected line"
        );
    }
    assert!(term.grid().history_size() >= 1);

    // Growing height back pulls ROW2 out of scrollback; selection tracks it.
    term.resize(GridSize { cols: 30, rows: 8 });
    assert_eq!(
        term.selection_to_string().as_deref(),
        Some("ROW2_漢字e\u{0301}\n")
    );

    // Changing width clears the selection cleanly.
    term.resize(GridSize { cols: 20, rows: 8 });
    assert_eq!(term.selection_to_string(), None);
}

#[test]
fn out_of_bounds_and_scrollback_trimmed_selections_clamp_without_panicking() {
    let mut term = make_term(20, 4, 100, "");
    for i in 0..30 {
        feed(&mut term, &format!("ITEM-{i:02}-日本語\r\n"));
    }
    assert!(term.grid().history_size() >= 20);

    // 1) Selection completely above `topmost_line()` -> returns None cleanly.
    let mut evicted = Selection::new(
        SelectionType::Simple,
        Point::new(Line(-500), Column(0)),
        Side::Left,
    );
    evicted.update(Point::new(Line(-495), Column(5)), Side::Right);
    term.selection = Some(evicted);
    assert_eq!(term.selection_to_string(), None);

    // 2) Selection starting above `topmost_line()` and ending inside history ->
    // clamps cleanly to `topmost_line()`.
    let top = term.topmost_line();
    let mut partial = Selection::new(
        SelectionType::Simple,
        Point::new(Line(top.0 - 50), Column(0)),
        Side::Left,
    );
    partial.update(Point::new(top, Column(19)), Side::Right);
    term.selection = Some(partial);
    let clamped = term
        .selection_to_string()
        .expect("partially in-bounds selection must clamp cleanly");
    assert!(clamped.contains("ITEM-") && clamped.contains("日本語"));

    // 3) Selection extending past `bottommost_line()` and `last_column()` ->
    // clamps cleanly without panicking.
    let mut below = Selection::new(
        SelectionType::Simple,
        Point::new(Line(0), Column(0)),
        Side::Left,
    );
    below.update(Point::new(Line(999), Column(999)), Side::Right);
    term.selection = Some(below);
    let clamped_below = term
        .selection_to_string()
        .expect("out-of-bounds bottom selection must clamp cleanly");
    assert!(clamped_below.contains("ITEM-") && clamped_below.contains("日本語"));

    // 4) Trimming scrollback via `apply_scrollback_background_policy`: a
    // selection referencing lines evicted by the cap returns None cleanly, and
    // selecting the new `topmost_line()` works cleanly.
    let kept =
        apply_scrollback_background_policy(&mut term, 100, ScrollbackBackgroundPolicy::new(5, 900));
    assert_eq!(kept, 5);
    let mut stale_hist = Selection::new(
        SelectionType::Lines,
        Point::new(Line(-20), Column(0)),
        Side::Left,
    );
    stale_hist.update(Point::new(Line(-10), Column(0)), Side::Right);
    term.selection = Some(stale_hist);
    assert_eq!(term.selection_to_string(), None);

    let new_top = term.topmost_line();
    term.selection = Some(Selection::new(
        SelectionType::Lines,
        Point::new(new_top, Column(0)),
        Side::Left,
    ));
    let survived = term
        .selection_to_string()
        .expect("surviving scrollback line must remain selectable");
    assert!(survived.contains("日本語"));
}

// =============================================================================
// 5. Semantic word boundaries & public plain-link Unicode scanner
// =============================================================================

#[test]
fn semantic_selection_handles_wide_spacers_wrapped_unicode_custom_seps_and_brackets() {
    // Configure both ASCII (`:/`) and Unicode (`・。`) extra word separators.
    let mut term = make_term(12, 6, 20, ":/・。");
    feed(
        &mut term,
        "a 漢字 b\r\n\
         foo:日本語・テスト。bar\r\n\
         (café e\u{0301})\r\n\
         go 漢字テスト字 end",
    );

    // 1) Double-click on WIDE_CHAR_SPACER (col 3, right half of '漢' in "a 漢字 b")
    // selects the full CJK word "漢字".
    term.selection = Some(Selection::new(
        SelectionType::Semantic,
        Point::new(Line(0), Column(3)),
        Side::Left,
    ));
    assert_eq!(term.selection_to_string().as_deref(), Some("漢字"));

    // 2) Custom Unicode separator `・` and `。` split "日本語" from "テスト" and "bar".
    // Line 1: "foo:" (cols 0..4), "日本語" (cols 4..10), '・' (cols 10..12) wraps to Line 2.
    term.selection = Some(Selection::new(
        SelectionType::Semantic,
        Point::new(Line(1), Column(5)), // spacer of '日'
        Side::Left,
    ));
    assert_eq!(term.selection_to_string().as_deref(), Some("日本語"));

    term.selection = Some(Selection::new(
        SelectionType::Semantic,
        Point::new(Line(2), Column(1)), // spacer of 'テ' right after wrapped '・'
        Side::Left,
    ));
    assert_eq!(term.selection_to_string().as_deref(), Some("テスト"));

    // 3) Double-click on opening '(' selects the matching Unicode bracket span.
    let bline = (0..term.screen_lines() as i32)
        .map(Line::from)
        .find(|&l| term.grid()[l][Column(0)].c == '(')
        .expect("bracketed line present");
    term.selection = Some(Selection::new(
        SelectionType::Semantic,
        Point::new(bline, Column(0)),
        Side::Left,
    ));
    assert_eq!(
        term.selection_to_string().as_deref(),
        Some("(café e\u{0301})")
    );

    // 4) Double-click on a soft-wrapped CJK word expands across WRAPLINE.
    let mut wrap_term = make_term(7, 4, 20, "");
    // "go " = 3 cols, "漢字" = 4 cols -> col 7 wraps; "テスト" continues on Line 1.
    feed(&mut wrap_term, "go 漢字テスト ok");
    wrap_term.selection = Some(Selection::new(
        SelectionType::Semantic,
        Point::new(Line(0), Column(4)), // spacer of '漢'
        Side::Left,
    ));
    assert_eq!(
        wrap_term.selection_to_string().as_deref(),
        Some("漢字テスト")
    );
}

#[test]
fn plain_link_scanner_unicode_iri_cjk_combining_delimiters_and_edge_cases() {
    let scan = |text: &str| -> Vec<PlainLink> {
        let col_map: Vec<usize> = (0..text.chars().count()).collect();
        scan_plain_links(text, &col_map)
    };

    // Unicode IRI with combining mark, CJK path, and CJK/box-drawing wrappers.
    let links = scan("「https://café.example.com/日本語/e\u{0301}」");
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].uri, "https://café.example.com/日本語/e\u{0301}");

    let boxed = scan("│https://example.com/a│ │/tmp/日本語\u{3000}tail│");
    assert_eq!(boxed.len(), 2);
    assert_eq!(boxed[0].uri, "https://example.com/a");
    assert_eq!(boxed[1].uri, "file:///tmp/%E6%97%A5%E6%9C%AC%E8%AA%9E");

    // Balanced parentheses (Wikipedia) and IPv6 host brackets.
    let balanced = scan("(https://en.wikipedia.org/wiki/Rust_(programming_language)) http://[::1]");
    assert_eq!(balanced.len(), 2);
    assert_eq!(
        balanced[0].uri,
        "https://en.wikipedia.org/wiki/Rust_(programming_language)"
    );
    assert_eq!(balanced[1].uri, "http://[::1]");

    // Reject bare '/', '~/', and OSC 8 sentinel splits; handle short col_map safely.
    assert!(scan("use / and ~/ and ~/. only").is_empty());
    assert!(scan("https:\0//example.com").is_empty());
    assert!(scan_plain_links("https://example.com/abc", &[0, 1]).is_empty());
}
