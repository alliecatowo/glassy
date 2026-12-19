//! Plain-text URL/path detection and Unicode-safe selection extraction helpers.
//!
//! Scans the visible terminal grid for `http://`, `https://`, `file://`, and
//! bare UNIX paths (starting with `/` or `~/`).  When the pointer hovers over a
//! cell that falls inside a detected span, `hovered_link` is set to the URL so
//! the render path underlines it exactly like an OSC 8 link.  Ctrl+Click opens
//! the URL via the same `open_url` path.
//!
//! Cells that already carry an OSC 8 hyperlink are skipped — the OSC 8 path
//! takes priority and is already handled elsewhere.
//!
//! The scanner is hand-rolled (no regex dependency):
//!   1. Collect the row into a `(text, col_map)` pair under a single terminal
//!      lock, skipping `WIDE_CHAR_SPACER` / `LEADING_WIDE_CHAR_SPACER` cells,
//!      preserving `cell.zerowidth()` combiners/ZWJ/variation selectors, and
//!      inserting `\0` sentinels for OSC 8 cells.
//!   2. Slide over the string looking for scheme prefixes or a leading `/`/`~/`.
//!   3. Extend the match forward while the char is a valid URL/IRI or path
//!      character (RFC 3986 ASCII set plus non-ASCII Unicode letters/marks/CJK/
//!      emoji, excluding whitespace, controls, box-drawing frames, and fullwidth
//!      sentence delimiters).
//!   4. Trim trailing sentence punctuation (`.`, `,`, `:`, `;`, `'`, `"`, and
//!      unmatched closing `)` / `]`) while keeping balanced pairs intact.
//!   5. Expand `col_end` over any trailing `WIDE_CHAR_SPACER` so hovering or
//!      clicking either half of a trailing double-width glyph hits the link.
//!
//! # Word-separator integration
//!
//! `Config.word_separator` is wired into `alacritty_terminal::term::Config`'s
//! `semantic_escape_chars` at `Pty::spawn` time via `pty::merge_word_separators`,
//! so the configured extra characters act as word boundaries for double-click
//! semantic selection from the very first frame and on every new pane/tab.

use alacritty_terminal::Term;
use alacritty_terminal::grid::Grid;
use alacritty_terminal::selection::SelectionRange;
use alacritty_terminal::term::cell::LineLength;

use super::*;

// ---------------------------------------------------------------------------
// Plain-text link detection
// ---------------------------------------------------------------------------

/// A detected plain-text link span on a single terminal row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainLink {
    /// The resolved URI (`http://…`, `https://…`, or `file://…`).
    pub uri: String,
    /// Start column (inclusive).
    pub col_start: usize,
    /// End column (exclusive).
    pub col_end: usize,
}

impl App {
    /// Scan the visible row `row` for plain-text URLs and bare paths.
    /// Cells that already carry an OSC 8 annotation are skipped.
    /// Returns all detected `PlainLink` spans for that row.
    pub(crate) fn scan_row_for_links(&self, row: usize) -> Vec<PlainLink> {
        let Some(pty) = self.pty.as_ref() else {
            return Vec::new();
        };
        if row >= self.rows {
            return Vec::new();
        }
        // Hold the terminal lock once so `display_offset`, dimensions, and cell
        // reads observe one consistent grid snapshot across concurrent PTY
        // scroll/resize events.
        let term = pty.term.lock();
        scan_grid_row_for_links(term.grid(), row, self.cols)
    }

    /// Return the plain-text link URI at screen cell `(col, row)`, if any.
    /// Only called when `cell_hyperlink(col, row)` returns `None`.
    pub(crate) fn plain_link_at(&self, col: usize, row: usize) -> Option<String> {
        let links = self.scan_row_for_links(row);
        links
            .into_iter()
            .find(|l| col >= l.col_start && col < l.col_end)
            .map(|l| l.uri)
    }
}

/// Extract a single visible grid row into `(text, col_map, point_line)` for
/// plain-link scanning, honoring scrollback `display_offset`, OSC 8 hyperlink
/// sentinels, double-width spacer cells, and zero-width combining/ZWJ marks.
///
/// Returns `None` when `row` lies outside the grid's visible height, `max_cols`
/// (clamped to `grid.columns()`) is zero, or the scrolled grid line falls
/// outside `topmost_line()..=bottommost_line()`.
pub(crate) fn extract_row_for_links(
    grid: &Grid<Cell>,
    row: usize,
    max_cols: usize,
) -> Option<(String, Vec<usize>, Line)> {
    let screen_lines = grid.screen_lines();
    let cols = max_cols.min(grid.columns());
    if row >= screen_lines || cols == 0 {
        return None;
    }

    let display_offset = grid.display_offset() as i32;
    let point_line = Line(row as i32 - display_offset);
    if point_line < grid.topmost_line() || point_line > grid.bottommost_line() {
        return None;
    }

    let grid_row = &grid[point_line];
    let mut text = String::with_capacity(cols);
    let mut col_map: Vec<usize> = Vec::with_capacity(cols);
    for col in 0..cols {
        let cell = &grid_row[Column(col)];
        // Skip wide-character spacers so CJK / wide emoji glyphs never inject
        // synthetic space cells that split a Unicode path or IRI mid-token.
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        // Skip OSC 8 cells — they're already handled by the hyperlink path.
        if cell.hyperlink().is_some() {
            // Push a sentinel to break the text run.
            text.push('\0');
            col_map.push(col);
            continue;
        }
        let ch = if cell.c == '\0' { ' ' } else { cell.c };
        text.push(ch);
        col_map.push(col);
        // Preserve zero-width characters (combining accents, variation
        // selectors, ZWJ) attached to the cell, mapping each to its base col.
        if let Some(zw) = cell.zerowidth() {
            for &z in zw {
                if z != '\0' {
                    text.push(z);
                    col_map.push(col);
                }
            }
        }
    }

    Some((text, col_map, point_line))
}

/// Pure, grid-backed row scanner used by [`App::scan_row_for_links`].
///
/// Expands each detected link's `col_end` over an immediately following
/// `WIDE_CHAR_SPACER` cell when the link terminates on a double-width glyph,
/// ensuring both columns of that glyph are covered by hover underlines and
/// pointer hit-testing.
pub(crate) fn scan_grid_row_for_links(
    grid: &Grid<Cell>,
    row: usize,
    max_cols: usize,
) -> Vec<PlainLink> {
    let Some((text, col_map, point_line)) = extract_row_for_links(grid, row, max_cols) else {
        return Vec::new();
    };
    let cols = max_cols.min(grid.columns());
    let grid_row = &grid[point_line];
    let mut links = scan_plain_links(&text, &col_map);
    for link in &mut links {
        if link.col_end < cols
            && grid_row[Column(link.col_end)]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
        {
            link.col_end += 1;
        }
    }
    links
}

// ---------------------------------------------------------------------------
// Internal scanner (pure function — no `self` needed, easy to unit-test)
// ---------------------------------------------------------------------------

/// Scan a row's text string for plain-text URL/path spans.
///
/// `text` is a char-by-char rendering of the row; `col_map[i]` maps the `i`-th
/// character of `text` back to its terminal column.  Null bytes (`\0`) are
/// sentinel separators that break the scan (used for OSC 8 cells above).
pub fn scan_plain_links(text: &str, col_map: &[usize]) -> Vec<PlainLink> {
    let chars: Vec<char> = text.chars().take(col_map.len()).collect();
    let n = chars.len();
    let mut links = Vec::new();
    let mut i = 0;

    while i < n {
        // Skip sentinels.
        if chars[i] == '\0' {
            i += 1;
            continue;
        }

        // Try to match a URL scheme or bare path at position i.
        if let Some((scheme_len, uri_kind)) = match_scheme(&chars, i) {
            // Scheme matched; collect the body.
            let start_char = i;
            i += scheme_len;
            let body_start = i;
            while i < n && is_url_char(chars[i]) {
                i += 1;
            }
            // Trim trailing sentence punctuation while keeping balanced `()` / `[]`.
            let end_char = trim_trailing_link_punct(&chars, body_start, i);
            if end_char > body_start {
                let body: String = chars[body_start..end_char].iter().collect();
                let uri = format!("{uri_kind}{body}");
                let col_start = col_map[start_char];
                let col_end = col_map[end_char - 1] + 1;
                links.push(PlainLink {
                    uri,
                    col_start,
                    col_end,
                });
            }
            i = end_char;
            continue;
        }

        // Bare path: must start at a word boundary (prev char is not a URL body
        // char, or is an opening delimiter / OSC 8 sentinel).
        // `//…` is a comment or a scheme-relative remnant, not a file path; skip
        // the whole slash run so its second `/` isn't picked up either.
        if chars[i] == '/' && chars.get(i + 1) == Some(&'/') {
            while i < n && chars[i] == '/' {
                i += 1;
            }
            while i < n && is_path_char(chars[i]) {
                i += 1;
            }
            continue;
        }
        if chars[i] == '/' || (chars[i] == '~' && chars.get(i + 1) == Some(&'/')) {
            let prev_ok = i == 0
                || matches!(chars[i - 1], '\0' | '(' | '[' | '\'')
                || !is_url_char(chars[i - 1]);
            if prev_ok {
                let start_char = i;
                while i < n && is_path_char(chars[i]) {
                    i += 1;
                }
                let end_char = trim_trailing_link_punct(&chars, start_char, i);
                // A bare `/` alone (len 1) or `~/` alone (len 2) is not a link.
                let min_len = if chars[start_char] == '~' { 3 } else { 2 };
                let len = end_char - start_char;
                if len >= min_len {
                    let raw_path: String = chars[start_char..end_char].iter().collect();
                    let col_start = col_map[start_char];
                    let col_end = col_map[end_char - 1] + 1;
                    let uri = if raw_path.starts_with('~') {
                        // Expand ~ to file:// form when HOME is non-empty;
                        // otherwise keep the literal ~ so xdg-open/open can try.
                        if let Ok(home) = std::env::var("HOME")
                            && !home.is_empty()
                        {
                            let expanded = raw_path.replacen('~', &home, 1);
                            format!("file://{}", super::percent_encode_path(&expanded))
                        } else {
                            format!("file://{}", super::percent_encode_path(&raw_path))
                        }
                    } else {
                        format!("file://{}", super::percent_encode_path(&raw_path))
                    };
                    links.push(PlainLink {
                        uri,
                        col_start,
                        col_end,
                    });
                }
                i = end_char;
                continue;
            }
        }

        i += 1;
    }

    links
}

/// Trim trailing sentence punctuation from `chars[body_start..end]`, keeping
/// balanced closing `)` / `]` (such as Wikipedia URLs or IPv6 host literals).
fn trim_trailing_link_punct(chars: &[char], body_start: usize, mut end: usize) -> usize {
    while end > body_start {
        match chars[end - 1] {
            '.' | ',' | ':' | ';' | '\'' | '"' => end -= 1,
            ')' => {
                let slice = &chars[body_start..end];
                let opens = slice.iter().filter(|&&c| c == '(').count();
                let closes = slice.iter().filter(|&&c| c == ')').count();
                if closes > opens {
                    end -= 1;
                } else {
                    break;
                }
            }
            ']' => {
                let slice = &chars[body_start..end];
                let opens = slice.iter().filter(|&&c| c == '[').count();
                let closes = slice.iter().filter(|&&c| c == ']').count();
                if closes > opens {
                    end -= 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    end
}

/// Try to match a URL scheme at position `i` in `chars`.
/// Returns `(scheme_char_len, uri_prefix)` where `uri_prefix` is what gets
/// prepended to the body.
fn match_scheme(chars: &[char], i: usize) -> Option<(usize, &'static str)> {
    let remaining = &chars[i..];
    // Check for "https://"
    if starts_with_ci(remaining, &['h', 't', 't', 'p', 's', ':', '/', '/']) {
        return Some((8, "https://"));
    }
    // Check for "http://" (must not already be "https://")
    if starts_with_ci(remaining, &['h', 't', 't', 'p', ':', '/', '/']) {
        return Some((7, "http://"));
    }
    // Check for "file://"
    if starts_with_ci(remaining, &['f', 'i', 'l', 'e', ':', '/', '/']) {
        return Some((7, "file://"));
    }
    None
}

fn starts_with_ci(chars: &[char], prefix: &[char]) -> bool {
    if chars.len() < prefix.len() {
        return false;
    }
    chars[..prefix.len()]
        .iter()
        .zip(prefix.iter())
        .all(|(a, b)| a.to_ascii_lowercase() == *b)
}

/// Non-ASCII characters permitted inside an IRI URL or bare filesystem path.
///
/// Allows Unicode letters, digits, combining marks, CJK ideographs, emoji,
/// variation selectors, and ZWJ, while excluding Unicode whitespace (NBSP,
/// ideographic space), control chars, terminal box-drawing/block borders
/// (`│`, `─`, `╭`, …), and common fullwidth/typographic delimiters.
fn is_unicode_link_char(c: char) -> bool {
    if c.is_ascii() || c.is_whitespace() || c.is_control() {
        return false;
    }
    // Box Drawing (U+2500..=U+257F) and Block Elements (U+2580..=U+259F):
    // terminal TUI frames frequently abut URLs/paths without padding spaces.
    if ('\u{2500}'..='\u{259F}').contains(&c) {
        return false;
    }
    // Typographic dashes and ellipsis (U+2010..=U+2027), arrows, and the
    // private-use area (powerline / icon fonts) trail URLs in prompts and
    // prose; they are never part of the link.
    if matches!(c, '\u{2010}'..='\u{2027}' | '\u{2190}'..='\u{21FF}' | '\u{E000}'..='\u{F8FF}') {
        return false;
    }
    !matches!(
        c,
        '。' | '、'
            | '，'
            | '．'
            | '！'
            | '？'
            | '：'
            | '；'
            | '（'
            | '）'
            | '「'
            | '」'
            | '『'
            | '』'
            | '【'
            | '】'
            | '《'
            | '》'
            | '〈'
            | '〉'
            | '‹'
            | '›'
            | '«'
            | '»'
            | '\u{2018}'
            | '\u{2019}'
            | '\u{201C}'
            | '\u{201D}'
    )
}

/// Characters allowed inside a URL/IRI body (RFC 3986 ASCII set minus
/// whitespace and bare `<>`, plus valid Unicode IRI characters).
fn is_url_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '-' | '_'
                | '.'
                | '~'
                | '%'
                | '+'
                | '='
                | '?'
                | '#'
                | '@'
                | '!'
                | '$'
                | '&'
                | '\''
                | '*'
                | ','
                | ';'
                | ':'
                | '['
                | ']'
                | '('
                | ')'
                | '/'
        )
        || is_unicode_link_char(c)
}

/// Characters allowed in a bare path (more restrictive on ASCII than URLs: no
/// `?`, `#`, `()`, etc., plus valid non-delimiter Unicode characters).
fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '-' | '_' | '.' | '~' | '%' | '+' | '/' | '=' | ':' | '@' | ','
        )
        || is_unicode_link_char(c)
}

// ---------------------------------------------------------------------------
// Bounds- & Unicode-safe selection text extraction
// ---------------------------------------------------------------------------

/// Extract the active terminal selection as plain text, guarding against two
/// upstream `alacritty_terminal 0.26` edge-case defects:
///
/// 1. When a selection ends on a `LEADING_WIDE_CHAR_SPACER` cell (where a wide
///    CJK or emoji glyph wrapped onto column 0 of the next line) without
///    selecting that next line, `Term::line_to_string` reads
///    `grid[line - 1][Column(0)].c` instead of `grid[line + 1][Column(0)]`,
///    panicking on the topmost line or copying an unrelated character from the
///    row above (and dropping `zerowidth()` combiners on the wrapped glyph).
/// 2. When an out-of-bounds right-side `SelectionType::Block` anchor is clamped
///    to `last_column`, `Selection::range_block` can increment `start.column`
///    to `columns()` (out of bounds), and a stray `WIDE_CHAR_SPACER` at column
///    0 would underflow `Column(0) - 1`.
///
/// For selections that do not encounter these hazards, delegates directly to
/// `Term::selection_to_string` so custom tab-stop semantics match upstream
/// byte-for-byte.
pub(crate) fn selection_to_string_safe<T>(term: &Term<T>) -> Option<String> {
    let selection = term.selection.as_ref()?;
    let range = selection.to_range(term)?;
    let cols = term.columns();
    if cols == 0 {
        return None;
    }

    let last_col = Column(cols - 1);
    let topmost = term.topmost_line();
    let bottommost = term.bottommost_line();
    if range.start.line < topmost
        || range.end.line > bottommost
        || range.start.line > range.end.line
        || range.start.column > last_col
        || range.end.column > last_col
        || (range.is_block && range.start.column > range.end.column)
    {
        return None;
    }

    if !selection_hits_upstream_hazard(term, selection.ty, range) {
        return term.selection_to_string();
    }

    Some(extract_selection_range(term, selection.ty, range))
}

fn selection_hits_upstream_hazard<T>(
    term: &Term<T>,
    ty: SelectionType,
    range: SelectionRange,
) -> bool {
    let grid = term.grid();
    let last_col = Column(term.columns() - 1);

    match ty {
        SelectionType::Block => {
            for line in (range.start.line.0..=range.end.line.0).map(Line::from) {
                let row = &grid[line];
                if range.start.column == Column(0)
                    && row[Column(0)].flags.contains(Flags::WIDE_CHAR_SPACER)
                {
                    return true;
                }
                let include_wrapped_wide = line == range.end.line || range.start.column.0 != 0;
                if include_wrapped_wide
                    && range.end.column == last_col
                    && row[last_col]
                        .flags
                        .contains(Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    return true;
                }
            }
            false
        }
        _ => {
            for line in (range.start.line.0..=range.end.line.0).map(Line::from) {
                let start_col = if line == range.start.line {
                    range.start.column
                } else {
                    Column(0)
                };
                if start_col == Column(0)
                    && grid[line][Column(0)]
                        .flags
                        .contains(Flags::WIDE_CHAR_SPACER)
                {
                    return true;
                }
            }
            range.end.column == last_col
                && grid[range.end.line][last_col]
                    .flags
                    .contains(Flags::LEADING_WIDE_CHAR_SPACER)
        }
    }
}

fn extract_selection_range<T>(term: &Term<T>, ty: SelectionType, range: SelectionRange) -> String {
    match ty {
        SelectionType::Block => {
            let mut res = String::new();
            for line in (range.start.line.0..range.end.line.0).map(Line::from) {
                res += extract_selection_line(
                    term,
                    line,
                    range.start.column..range.end.column,
                    range.start.column.0 != 0,
                )
                .trim_end();
                res += "\n";
            }
            res += extract_selection_line(
                term,
                range.end.line,
                range.start.column..range.end.column,
                true,
            )
            .trim_end();
            res
        }
        SelectionType::Lines => extract_selection_bounds(term, range.start, range.end) + "\n",
        SelectionType::Simple | SelectionType::Semantic => {
            extract_selection_bounds(term, range.start, range.end)
        }
    }
}

fn extract_selection_bounds<T>(term: &Term<T>, start: Point, end: Point) -> String {
    let mut res = String::new();
    let last_col = Column(term.columns() - 1);
    for line in (start.line.0..=end.line.0).map(Line::from) {
        let start_col = if line == start.line {
            start.column
        } else {
            Column(0)
        };
        let end_col = if line == end.line {
            end.column
        } else {
            last_col
        };
        res += &extract_selection_line(term, line, start_col..end_col, line == end.line);
    }
    res.strip_suffix('\n').map(str::to_owned).unwrap_or(res)
}

fn extract_selection_line<T>(
    term: &Term<T>,
    line: Line,
    mut cols: std::ops::Range<Column>,
    include_wrapped_wide: bool,
) -> String {
    let mut text = String::new();
    let grid = term.grid();
    let num_cols = term.columns();
    let grid_line = &grid[line];
    let line_length = std::cmp::min(grid_line.line_length(), cols.end + 1);

    // Include the base wide char when selection begins on its trailing spacer.
    if cols.start.0 > 0
        && grid_line[cols.start]
            .flags
            .contains(Flags::WIDE_CHAR_SPACER)
    {
        cols.start -= 1;
    }

    let mut tab_mode = false;
    for column in (cols.start.0..line_length.0).map(Column::from) {
        let cell = &grid_line[column];

        if tab_mode {
            if column.0.is_multiple_of(8) || cell.c != ' ' {
                tab_mode = false;
            } else {
                continue;
            }
        }

        if cell.c == '\t' {
            tab_mode = true;
        }

        if !cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            text.push(cell.c);
            for &c in cell.zerowidth().into_iter().flatten() {
                text.push(c);
            }
        }
    }

    if cols.end.0 >= num_cols - 1
        && (line_length.0 == 0 || !grid_line[line_length - 1].flags.contains(Flags::WRAPLINE))
    {
        text.push('\n');
    }

    // Include the wrapped wide glyph (plus its zero-width combiners) from
    // `line + 1` when its `LEADING_WIDE_CHAR_SPACER` is selected at the right
    // edge without selecting the following line.
    if line_length.0 == num_cols
        && line_length.0 >= 2
        && grid_line[line_length - 1]
            .flags
            .contains(Flags::LEADING_WIDE_CHAR_SPACER)
        && include_wrapped_wide
        && line < term.bottommost_line()
    {
        let wrapped_cell = &grid[line + 1i32][Column(0)];
        if wrapped_cell.flags.contains(Flags::WIDE_CHAR) {
            text.push(wrapped_cell.c);
            for &c in wrapped_cell.zerowidth().into_iter().flatten() {
                text.push(c);
            }
        }
    }

    text
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config as TermConfig;
    use alacritty_terminal::vte::ansi::Processor;

    fn col_map_identity(n: usize) -> Vec<usize> {
        (0..n).collect()
    }

    fn make_term(cols: usize, rows: usize, scrollback: usize) -> Term<VoidListener> {
        let size = crate::pty::GridSize { cols, rows };
        let cfg = TermConfig {
            scrolling_history: scrollback,
            ..TermConfig::default()
        };
        Term::new(cfg, &size, VoidListener)
    }

    fn feed_vt(term: &mut Term<VoidListener>, s: &str) {
        let mut parser: Processor = Processor::new();
        parser.advance(term, s.as_bytes());
    }

    #[test]
    fn detects_https_url() {
        let text = "visit https://example.com/foo?bar=1 now";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "https://example.com/foo?bar=1");
        // start col is at 'h' of https
        assert_eq!(links[0].col_start, 6);
    }

    #[test]
    fn detects_http_url() {
        let text = "http://example.com";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "http://example.com");
    }

    #[test]
    fn trims_trailing_punctuation() {
        let text = "see https://example.com. next";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert!(!links[0].uri.ends_with('.'));
        assert_eq!(links[0].uri, "https://example.com");
    }

    #[test]
    fn detects_bare_path() {
        let text = "edit /etc/hosts and";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert!(links[0].uri.starts_with("file://"));
        assert!(links[0].uri.contains("/etc/hosts"));
    }

    #[test]
    fn skips_osc8_sentinel() {
        // A \0 sentinel breaks the scan; a scheme that straddles it is not found.
        let text = "htt\0ps://example.com";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        // "htt" doesn't match any scheme; "ps://..." doesn't either.
        assert!(links.is_empty());
    }

    #[test]
    fn no_false_positive_on_short_path() {
        let text = "use /";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert!(links.is_empty(), "bare '/' should not be a link");
    }

    #[test]
    fn trims_trailing_paren() {
        let text = "(see https://example.com/page)";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert!(!links[0].uri.ends_with(')'));
    }

    #[test]
    fn multiple_urls_on_row() {
        let text = "http://a.com and https://b.org";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].uri, "http://a.com");
        assert_eq!(links[1].uri, "https://b.org");
    }

    // ---- additional URL/path detection edge cases ---------------------------

    #[test]
    fn file_scheme_url_detected() {
        let text = "file:///tmp/test.log";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "file:///tmp/test.log");
    }

    #[test]
    fn url_with_fragment_detected() {
        let text = "https://docs.rs/crate#section";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert!(links[0].uri.contains('#'));
    }

    #[test]
    fn url_with_query_params_detected() {
        let text = "https://search.engine/?q=foo+bar&lang=en";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert!(links[0].uri.contains('?'));
        assert!(links[0].uri.contains('='));
    }

    #[test]
    fn url_at_start_of_text() {
        let text = "https://example.com is a site";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].col_start, 0);
    }

    #[test]
    fn url_at_end_of_text() {
        let text = "see https://example.com";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "https://example.com");
        assert_eq!(links[0].col_end, text.chars().count());
    }

    #[test]
    fn trims_trailing_colon() {
        // A trailing colon (common in "see URL:" sentences) must be trimmed.
        let text = "https://example.com:";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links[0].uri, "https://example.com");
    }

    #[test]
    fn trims_trailing_semicolon() {
        let text = "https://example.com;";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links[0].uri, "https://example.com");
    }

    #[test]
    fn trims_trailing_single_quote() {
        let text = "https://example.com'";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links[0].uri, "https://example.com");
    }

    #[test]
    fn trims_trailing_double_quote() {
        let text = "https://example.com\"";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links[0].uri, "https://example.com");
    }

    #[test]
    fn false_positive_rejection_plain_words() {
        let text = "just plain text without any links";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert!(links.is_empty(), "plain text must produce no links");
    }

    #[test]
    fn false_positive_rejection_bare_slash_in_path() {
        let text = "a/b";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert!(links.is_empty(), "'a/b' not at word boundary: no link");
    }

    #[test]
    fn bare_path_tilde_slash_detected() {
        let text = "edit ~/projects/foo";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert!(
            links[0].uri.starts_with("file://"),
            "tilde path must be file:// URI: {}",
            links[0].uri
        );
        assert!(links[0].uri.ends_with("/projects/foo"));
    }

    #[test]
    fn bare_path_tilde_alone_not_a_link() {
        let text = "~ is home";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert!(links.is_empty(), "'~' alone should not be a link");
    }

    #[test]
    fn bare_path_tilde_slash_alone_not_a_link() {
        for text in ["cd ~/", "cd ~/."] {
            let col_map = col_map_identity(text.chars().count());
            let links = scan_plain_links(text, &col_map);
            assert!(
                links.is_empty(),
                "bare '~/' in {text:?} must not be detected as a link: {links:?}"
            );
        }
    }

    #[test]
    fn col_map_maps_correctly_for_unicode() {
        // Unicode IRI must preserve the full non-ASCII host and column span.
        let text = "https://café.example.com";
        let n = text.chars().count();
        let col_map = col_map_identity(n);
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "https://café.example.com");
        assert_eq!(links[0].col_start, 0);
        assert_eq!(links[0].col_end, n);
    }

    #[test]
    fn url_body_trims_multiple_trailing_punctuation() {
        let text = "https://example.com).";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links[0].uri, "https://example.com");
    }

    #[test]
    fn no_link_in_empty_text() {
        let links = scan_plain_links("", &[]);
        assert!(links.is_empty());
    }

    #[test]
    fn https_case_insensitive_detection() {
        let text = "HTTPS://example.com/path";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert!(links[0].uri.contains("example.com"));
    }

    #[test]
    fn sentinel_null_breaks_url_scan_mid_scheme() {
        let text = "http\0://example.com";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert!(
            links.is_empty(),
            "null sentinel must break the scheme match"
        );
    }

    #[test]
    fn path_starting_after_sentinel_is_detected() {
        let text = "\0/etc/passwd";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert!(links[0].uri.contains("/etc/passwd"));
    }

    #[test]
    fn col_span_is_correct() {
        let text = "see http://x.io here";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].col_start, 4, "URL starts at col 4 ('h' of 'http')");
        assert_eq!(links[0].col_end, 15);
    }

    // ---- Unicode IRI, delimiter, balanced-paren & defensive bounds tests ----

    #[test]
    fn unicode_iri_and_cjk_delimiters() {
        let text = "「https://ja.wikipedia.org/wiki/日本語」";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "https://ja.wikipedia.org/wiki/日本語");
        assert_eq!(links[0].col_start, 1);
        assert_eq!(links[0].col_end, text.chars().count() - 1);
    }

    #[test]
    fn unicode_path_stops_at_box_drawing_and_fullwidth_space() {
        let text = "│/tmp/日本語\u{3000}rest│";
        let col_map = col_map_identity(text.chars().count());
        let links = scan_plain_links(text, &col_map);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "file:///tmp/%E6%97%A5%E6%9C%AC%E8%AA%9E");
        assert_eq!(links[0].col_start, 1);
        assert_eq!(links[0].col_end, 9);
    }

    #[test]
    fn balanced_parens_and_ipv6_brackets_preserved() {
        let wiki = "(https://en.wikipedia.org/wiki/Rust_(programming_language))";
        let col_map = col_map_identity(wiki.chars().count());
        let links = scan_plain_links(wiki, &col_map);
        assert_eq!(links.len(), 1);
        assert_eq!(
            links[0].uri,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );

        let ipv6 = "connect http://[::1] or [https://example.com]";
        let col_map = col_map_identity(ipv6.chars().count());
        let links = scan_plain_links(ipv6, &col_map);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].uri, "http://[::1]");
        assert_eq!(links[1].uri, "https://example.com");
    }

    #[test]
    fn bare_paths_inside_delimiters_detected() {
        for text in ["(/etc/hosts)", "[/etc/hosts]", "'/etc/hosts'"] {
            let col_map = col_map_identity(text.chars().count());
            let links = scan_plain_links(text, &col_map);
            assert_eq!(links.len(), 1, "expected link in {text:?}");
            assert_eq!(links[0].uri, "file:///etc/hosts");
            assert_eq!(links[0].col_start, 1);
            assert_eq!(links[0].col_end, 11);
        }
    }

    #[test]
    fn short_col_map_does_not_panic() {
        let links = scan_plain_links("https://example.com/foo", &[0, 1, 2]);
        assert!(links.is_empty());
    }

    // ---- Grid-backed row link extraction (wide spacers, zerowidth, scroll) --

    #[test]
    fn grid_row_scan_cjk_path_skips_wide_char_spacers() {
        let mut term = make_term(40, 4, 20);
        feed_vt(&mut term, "edit /tmp/日本語/file.txt done");
        let links = scan_grid_row_for_links(term.grid(), 0, 40);
        assert_eq!(links.len(), 1);
        assert_eq!(
            links[0].uri,
            "file:///tmp/%E6%97%A5%E6%9C%AC%E8%AA%9E/file.txt"
        );
        // "edit " = 5 cols, "/tmp/" = 5, "日本語" = 6, "/file.txt" = 9 -> cols 5..25.
        assert_eq!(links[0].col_start, 5);
        assert_eq!(links[0].col_end, 25);
    }

    #[test]
    fn grid_row_scan_trailing_wide_char_expands_col_end_over_spacer() {
        let mut term = make_term(30, 4, 20);
        feed_vt(&mut term, "/tmp/日本 ");
        let links = scan_grid_row_for_links(term.grid(), 0, 30);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "file:///tmp/%E6%97%A5%E6%9C%AC");
        // "/tmp/" (cols 0..5), '日' (cols 5..7), '本' (cols 7..9) -> spacer col 8 included.
        assert_eq!(links[0].col_start, 0);
        assert_eq!(links[0].col_end, 9);
    }

    #[test]
    fn grid_row_scan_preserves_zerowidth_combining_marks_and_zwj() {
        let mut term = make_term(60, 4, 20);
        // NFD acute accent (macOS APFS/HFS+) and ZWJ technologist cluster.
        feed_vt(&mut term, "/tmp/cafe\u{0301}/log.txt /tmp/👨\u{200D}💻");
        let links = scan_grid_row_for_links(term.grid(), 0, 60);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].uri, "file:///tmp/cafe%CC%81/log.txt");
        assert_eq!(links[0].col_start, 0);
        assert_eq!(links[0].col_end, 17);
        assert_eq!(
            links[1].uri,
            "file:///tmp/%F0%9F%91%A8%E2%80%8D%F0%9F%92%BB"
        );
        // "/tmp/" (5 cols) + '👨' (2 cols) + '💻' (2 cols) -> cols 18..27.
        assert_eq!(links[1].col_start, 18);
        assert_eq!(links[1].col_end, 27);
    }

    #[test]
    fn grid_row_scan_unicode_iri_with_cjk_and_spacer_span() {
        let mut term = make_term(60, 4, 20);
        feed_vt(&mut term, "見 https://ja.wikipedia.org/wiki/日本語 です");
        let links = scan_grid_row_for_links(term.grid(), 0, 60);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "https://ja.wikipedia.org/wiki/日本語");
        // "見 " = cols 0..3, URL ASCII prefix = 30 cols (3..33), "日本語" = 6 cols (33..39).
        assert_eq!(links[0].col_start, 3);
        assert_eq!(links[0].col_end, 39);
    }

    #[test]
    fn grid_row_scan_scrollback_display_offset_reads_history_row() {
        let mut term = make_term(40, 4, 50);
        feed_vt(
            &mut term,
            "https://history.example.com/日本語\r\nline1\r\nline2\r\nline3\r\nline4\r\nline5",
        );
        assert!(term.grid().history_size() >= 2);
        term.scroll_display(Scroll::Top);
        let links = scan_grid_row_for_links(term.grid(), 0, 40);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "https://history.example.com/日本語");
    }

    #[test]
    fn grid_row_scan_out_of_bounds_or_post_resize_clamps_safely() {
        let mut term = make_term(40, 4, 20);
        feed_vt(&mut term, "https://example.com/ok");
        // Shrink width smaller than stale `max_cols = 40`. Narrowing reflows
        // the 22-char URL across two 12-col rows, pushing the first half into
        // scrollback (`history_size() >= 1`).
        term.resize(crate::pty::GridSize { cols: 12, rows: 3 });
        assert!(scan_grid_row_for_links(term.grid(), 3, 40).is_empty());
        assert!(scan_grid_row_for_links(term.grid(), 99, 40).is_empty());
        assert!(scan_grid_row_for_links(term.grid(), 0, 0).is_empty());
        // Stale `max_cols = 40` on row 0 (now width 12) must clamp safely.
        let _ = scan_grid_row_for_links(term.grid(), 0, 40);
        // Scroll to the top of history where the wrapped scheme prefix landed.
        term.scroll_display(Scroll::Top);
        let links = scan_grid_row_for_links(term.grid(), 0, 40);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "https://exam");
        assert_eq!(links[0].col_end, 12);
    }

    #[test]
    fn grid_row_scan_osc8_on_wide_char_breaks_plain_run() {
        let mut term = make_term(40, 4, 20);
        feed_vt(
            &mut term,
            "\x1b]8;;https://osc8.example.com\x1b\\漢\x1b]8;;\x1b\\/etc/hosts",
        );
        let links = scan_grid_row_for_links(term.grid(), 0, 40);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "file:///etc/hosts");
        // '漢' occupies cols 0..2 (OSC 8), so plain '/etc/hosts' starts at col 2.
        assert_eq!(links[0].col_start, 2);
        assert_eq!(links[0].col_end, 12);
    }

    // ---- Bounds- & Unicode-safe selection extraction tests ------------------

    #[test]
    fn safe_selection_leading_wide_char_spacer_on_topmost_line_does_not_panic() {
        // Width 5: "abcd漢" places LEADING_WIDE_CHAR_SPACER | WRAPLINE at
        // Line(0)[4] and '漢' at Line(1)[0]. Selecting only Line(0) triggers
        // upstream alacritty_terminal's `grid[line - 1]` panic on Line(0).
        let mut term = make_term(5, 4, 0);
        feed_vt(&mut term, "abcd漢");
        assert!(
            term.grid()[Line(0)][Column(4)]
                .flags
                .contains(Flags::LEADING_WIDE_CHAR_SPACER)
        );
        let mut sel = Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(0)),
            Side::Left,
        );
        sel.update(Point::new(Line(0), Column(4)), Side::Right);
        term.selection = Some(sel);
        assert_eq!(selection_to_string_safe(&term).as_deref(), Some("abcd漢"));
    }

    #[test]
    fn safe_selection_leading_wide_char_spacer_reads_next_line_not_prev() {
        // With "ZZZZZ" on Line(0) and "abcd漢" wrapped across Line(1)/Line(2),
        // upstream returns corrupted "abcdZ" from Line(0); safe extractor must
        // pull '漢' from Line(2).
        let mut term = make_term(5, 4, 20);
        feed_vt(&mut term, "ZZZZZ\r\nabcd漢");
        let mut sel = Selection::new(
            SelectionType::Simple,
            Point::new(Line(1), Column(0)),
            Side::Left,
        );
        sel.update(Point::new(Line(1), Column(4)), Side::Right);
        term.selection = Some(sel);
        assert_eq!(selection_to_string_safe(&term).as_deref(), Some("abcd漢"));
    }

    #[test]
    fn safe_selection_leading_wide_char_spacer_preserves_zerowidth_combiners() {
        // Wrapped wide emoji carrying a ZWJ zerowidth char on Line(2)[0].
        let mut term = make_term(5, 4, 20);
        feed_vt(&mut term, "ZZZZZ\r\nabcd👨\u{200D}💻");
        let mut sel = Selection::new(
            SelectionType::Simple,
            Point::new(Line(1), Column(0)),
            Side::Left,
        );
        sel.update(Point::new(Line(1), Column(4)), Side::Right);
        term.selection = Some(sel);
        assert_eq!(
            selection_to_string_safe(&term).as_deref(),
            Some("abcd👨\u{200D}")
        );
    }

    #[test]
    fn safe_selection_leading_wide_char_spacer_block_selection() {
        let mut term = make_term(5, 4, 0);
        feed_vt(&mut term, "abcd漢efg");
        let mut sel = Selection::new(
            SelectionType::Block,
            Point::new(Line(0), Column(2)),
            Side::Left,
        );
        sel.update(Point::new(Line(1), Column(4)), Side::Right);
        term.selection = Some(sel);
        assert_eq!(
            selection_to_string_safe(&term).as_deref(),
            Some("cd漢\nefg")
        );
    }

    #[test]
    fn safe_selection_out_of_bounds_clamped_block_does_not_panic() {
        let mut term = make_term(10, 4, 0);
        feed_vt(&mut term, "0123456789\r\nabcdefghij");
        // Right side of last column to an out-of-bounds column on the next row:
        // upstream `Selection::range_block` shifts `start.column` to `Column(10)`.
        let mut sel = Selection::new(
            SelectionType::Block,
            Point::new(Line(0), Column(9)),
            Side::Right,
        );
        sel.update(Point::new(Line(1), Column(15)), Side::Right);
        term.selection = Some(sel);
        assert_eq!(selection_to_string_safe(&term), None);
    }

    #[test]
    fn safe_selection_stray_col0_wide_spacer_does_not_underflow() {
        let mut term = make_term(8, 2, 0);
        feed_vt(&mut term, "abc");
        term.grid_mut()[Line(0)][Column(0)]
            .flags
            .insert(Flags::WIDE_CHAR_SPACER);
        let mut sel = Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(0)),
            Side::Left,
        );
        sel.update(Point::new(Line(0), Column(2)), Side::Right);
        term.selection = Some(sel);
        assert_eq!(selection_to_string_safe(&term).as_deref(), Some("bc"));
    }

    #[test]
    fn safe_selection_matches_unicode_wide_combiners_and_reflow() {
        let mut term = make_term(24, 6, 50);
        feed_vt(
            &mut term,
            "a漢e\u{0301} 🏳\u{FE0F}\u{200D}⚧\u{FE0F} 👨\u{200D}💻\r\n",
        );
        feed_vt(&mut term, "b語👍🏽 🇯🇵");
        // Start on WIDE_CHAR_SPACER of '漢' (col 2) through end of row 0.
        let mut sel = Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(2)),
            Side::Left,
        );
        sel.update(Point::new(Line(0), Column(23)), Side::Right);
        term.selection = Some(sel);
        assert_eq!(
            selection_to_string_safe(&term).as_deref(),
            Some("漢e\u{0301} 🏳\u{FE0F}\u{200D}⚧\u{FE0F} 👨\u{200D}💻")
        );

        // Width change clears stale selection cleanly; re-selecting after narrow
        // reflow unwraps soft-wrapped lines (now anchored at `topmost_line()`)
        // back to the exact original UTF-8.
        term.resize(crate::pty::GridSize { cols: 7, rows: 6 });
        assert_eq!(selection_to_string_safe(&term), None);
        let top = term.topmost_line();
        term.selection = Some(Selection::new(
            SelectionType::Lines,
            Point::new(top, Column(0)),
            Side::Left,
        ));
        assert_eq!(
            selection_to_string_safe(&term).as_deref(),
            Some("a漢e\u{0301} 🏳\u{FE0F}\u{200D}⚧\u{FE0F} 👨\u{200D}💻\n")
        );

        // Widening back unwraps the lines cleanly again.
        term.resize(crate::pty::GridSize { cols: 24, rows: 6 });
        assert_eq!(selection_to_string_safe(&term), None);
        let top = term.topmost_line();
        term.selection = Some(Selection::new(
            SelectionType::Lines,
            Point::new(top, Column(0)),
            Side::Left,
        ));
        assert_eq!(
            selection_to_string_safe(&term).as_deref(),
            Some("a漢e\u{0301} 🏳\u{FE0F}\u{200D}⚧\u{FE0F} 👨\u{200D}💻\n")
        );
    }
}

#[cfg(test)]
mod trailing_symbol_tests {
    use super::scan_plain_links;

    #[test]
    fn typographic_and_powerline_symbols_end_a_link() {
        for tail in ["\u{2026}", "\u{2014}", "\u{2192}", "\u{E0B0}"] {
            let text = format!("https://example.com{tail}");
            let cols: Vec<usize> = (0..text.chars().count()).collect();
            let links = scan_plain_links(&text, &cols);
            assert_eq!(links[0].uri, "https://example.com", "tail {tail:?}");
        }
    }
}

#[cfg(test)]
mod copy_wiring_tests {
    use std::path::Path;

    /// Every place the app reads the selection must go through
    /// `selection_to_string_safe`; the upstream call can panic or copy the
    /// wrong character when a wide glyph wraps.
    #[test]
    fn app_reads_selection_only_through_the_safe_extractor() {
        fn walk(dir: &Path, offenders: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, offenders);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && !path.ends_with("app/selection.rs")
                {
                    let source = std::fs::read_to_string(&path).unwrap();
                    for (i, line) in source.lines().enumerate() {
                        if !line.trim_start().starts_with("//")
                            && line.contains(".selection_to_string()")
                        {
                            offenders.push(format!("{}:{}", path.display(), i + 1));
                        }
                    }
                }
            }
        }
        let mut offenders = Vec::new();
        walk(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src/app"),
            &mut offenders,
        );
        assert!(
            offenders.is_empty(),
            "bypasses selection_to_string_safe: {offenders:?}"
        );
    }
}
