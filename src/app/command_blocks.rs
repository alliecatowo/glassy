//! Warp-style command blocks: exit-status badges, durations, and output folding
//! driven by OSC 133 shell-integration marks.
//!
//! The per-session [`crate::pty::PromptTracker`] records one
//! [`crate::pty::CommandBlock`] per prompt zone (prompt row, output row, end row,
//! exit code, start/end time). This module renders those blocks as unobtrusive
//! gutter affordances and tracks which blocks the user has folded.
//!
//! What ships here:
//! - **Exit-status badge + duration**: a right-aligned `✓ 1.2s` / `✗ 1 3.4s`
//!   chip on each visible prompt row, green for success and red for failure.
//! - **Fold state + caret**: a fold caret in the left gutter of a finished
//!   command's prompt row; toggling it collapses that command's output into a
//!   single summary line. Folding is *partial* (see [`fold-status`](#folding)).
//! - **Opt-in card chrome** (`command_blocks = cards`, [`crate::app::CommandBlocksMode`]):
//!   a subtle glass band + accent rail behind each finished block's full row
//!   range, purely a presentation layer over the same tracking data — see
//!   [`build_chrome_bands`].
//! - **Gutter click-to-select**: clicking the left-margin strip next to a
//!   finished block's rows selects its output as one unit — see
//!   [`App::command_block_gutter_click_at`] / [`App::select_command_output`].
//!
//! # Folding
//!
//! A true fold would re-map screen rows so the collapsed output occupies zero
//! height. glassy's single-pane render loop iterates alacritty's
//! `display_iter` 1:1 with screen rows, so a zero-height collapse would require
//! re-flowing the whole viewport. Instead this implements a *visual* fold: the
//! folded output rows are visually concealed behind an opaque
//! `"▸ N lines hidden"` summary bar and an opaque recessed body veil, so
//! hidden output cannot bleed through while preserving 1:1 grid geometry.
//! Full row-elision remains a separate follow-up.

use super::*;
use crate::pty::CommandBlock;

/// Decide which command-block visual layers should be rendered this frame:
/// `(show_badges, show_folds, show_cards)`.
///
/// Suppressed unconditionally while the alternate screen is active (never bleed
/// command-block chrome over vim/less/claude) or when `command_blocks = off`
/// (true master off switch).
pub fn chrome_enabled(
    mode: CommandBlocksMode,
    command_badges: bool,
    command_fold: bool,
    alt_screen: bool,
) -> (bool, bool, bool) {
    if alt_screen || mode == CommandBlocksMode::Off {
        return (false, false, false);
    }
    (
        command_badges,
        command_fold,
        mode == CommandBlocksMode::Cards,
    )
}

/// Whether the `ToggleFold` action is permitted for the current tab/pane state.
///
/// Folding is single-pane only (the split-pane renderer does not paint
/// command-block overlays), so `is_split == true` always suppresses folding in
/// addition to `command_blocks = off`, `command_fold = false`, and alt-screen.
pub fn can_toggle_command_fold(
    mode: CommandBlocksMode,
    command_badges: bool,
    command_fold: bool,
    alt_screen: bool,
    is_split: bool,
) -> bool {
    !is_split && chrome_enabled(mode, command_badges, command_fold, alt_screen).1
}

/// Set of folded command blocks for one session, keyed by each block's stable
/// monotonic [`CommandBlock::id`] (so folded state stays attached to the exact
/// same command even as scrollback rotates its grid rows).
#[derive(Default)]
pub struct FoldState {
    /// Stable block ids whose command output is folded.
    folded: std::collections::HashSet<u64>,
}

impl FoldState {
    /// Whether the block with `block_id` is currently folded.
    pub fn is_folded(&self, block_id: u64) -> bool {
        self.folded.contains(&block_id)
    }

    /// Toggle the fold state of the block with `block_id`. Returns the new state.
    pub fn toggle(&mut self, block_id: u64) -> bool {
        if self.folded.remove(&block_id) {
            false
        } else {
            self.folded.insert(block_id);
            true
        }
    }

    /// Unfold the block with `block_id` if currently folded. Returns `true` if
    /// it was folded (and is now unfolded), or `false` if it was already
    /// expanded.
    pub fn unfold(&mut self, block_id: u64) -> bool {
        self.folded.remove(&block_id)
    }

    /// Whether any block is folded (drives whether the render path does the extra
    /// per-row fold work at all).
    pub fn any(&self) -> bool {
        !self.folded.is_empty()
    }
}

/// Half-open grid-line range `[start, end)` of a finished block's output body
/// (starting after its prompt line, exclusive of its `D`-mark line where the
/// next prompt begins). Returns `None` when the block is still running or
/// produced zero output lines.
pub(crate) fn block_output_range(b: &CommandBlock) -> Option<(i32, i32)> {
    let o = b.output_row?;
    let e = b.end_row?;
    let start = o.max(b.prompt_row.saturating_add(1));
    (e > start).then_some((start, e))
}

/// Half-open grid-line range `[start, end)` of a finished block's card chrome
/// band (`prompt_row .. end_row`, at least 1 row for no-output commands, and
/// clamped so it never overlaps the following block's `prompt_row`).
pub(crate) fn block_chrome_range(
    blocks: &std::collections::VecDeque<CommandBlock>,
    idx: usize,
) -> Option<(i32, i32)> {
    let b = blocks.get(idx)?;
    let e = b.end_row?;
    let start = b.prompt_row;
    let mut end = e.max(start.saturating_add(1));
    if let Some(next) = blocks.get(idx + 1) {
        end = end.min(next.prompt_row);
    }
    (end > start).then_some((start, end))
}

/// Format a command duration compactly: `820ms`, `1.2s`, `3m04s`. Sub-second is
/// shown in ms; under a minute in fractional seconds; longer in `Mm SSs`.
pub(crate) fn format_duration(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = d.as_secs();
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

/// One visible command-block badge to paint: the viewport row of the prompt, the
/// label text, and its color. Computed under the `&self` borrow (so the render
/// path can hand the renderer plain owned data).
pub(crate) struct BadgePaint {
    /// Viewport row (0-based) of the prompt line the badge sits on.
    pub vp_row: usize,
    /// Badge text, e.g. `✓ 1.2s` or `✗ 1 · 3.4s`.
    pub text: String,
    /// Badge color (success green / failure red).
    pub color: [f32; 4],
    /// Whether this block is foldable (finished + has an output range) and its
    /// current fold state, for the gutter caret.
    pub foldable: bool,
    pub folded: bool,
}

/// Build the list of prompt-row badge/caret entries to paint for finished
/// blocks whose prompt line is within the live viewport (`vp = prompt_row +
/// display_offset`, in `0..rows`).
///
/// Supports `show_badges = false, show_folds = true` cleanly: foldable blocks
/// still emit an entry with empty `text` and `gui::fg_dim()` so the fold caret
/// renders without leaking an exit badge. Only *finished* blocks get an entry.
pub(crate) fn build_badges(
    blocks: &std::collections::VecDeque<CommandBlock>,
    folds: &FoldState,
    display_offset: i32,
    rows: usize,
    show_badges: bool,
    show_folds: bool,
) -> Vec<BadgePaint> {
    if !show_badges && !show_folds {
        return Vec::new();
    }
    let mut out = Vec::new();
    for b in blocks.iter() {
        if !b.is_finished() {
            continue;
        }
        // Map the grid Line to a viewport row (`vp = line + display_offset`).
        let vp = b.prompt_row + display_offset;
        if vp < 0 || vp >= rows as i32 {
            continue;
        }
        let foldable = show_folds && block_output_range(b).is_some();
        if !show_badges && !foldable {
            continue;
        }
        let (text, color) = if show_badges {
            let exit = b.exit_code;
            let ok = b.succeeded();
            let color = if ok {
                color::success()
            } else {
                color::danger()
            };
            // Label: status glyph + (failing exit code) + duration.
            let mut text = if ok {
                "\u{2713}".to_string() // ✓
            } else {
                "\u{2717}".to_string() // ✗
            };
            if let Some(code) = exit.filter(|&c| c != 0) {
                text.push_str(&format!(" {code}"));
            }
            if let Some(d) = b.duration() {
                // Only show duration for commands that took long enough to matter.
                if d.as_millis() >= 50 {
                    text.push_str(&format!(" {}", format_duration(d)));
                }
            }
            (text, color)
        } else {
            (String::new(), gui::fg_dim())
        };
        out.push(BadgePaint {
            vp_row: vp as usize,
            text,
            color,
            foldable,
            folded: foldable && folds.is_folded(b.id),
        });
    }
    out
}

/// A folded output range to conceal + summarize, in viewport rows.
pub(crate) struct FoldRange {
    /// First viewport row of the folded output (inclusive).
    pub start_vp: usize,
    /// One past the last viewport row of the folded output.
    pub end_vp: usize,
    /// Number of source lines hidden by the fold (for the summary text).
    pub hidden_lines: usize,
}

/// Compute the viewport row ranges of folded command output, clamped to the
/// visible grid. Each finished, folded block hides its half-open output range
/// [`block_output_range`].
pub(crate) fn build_fold_ranges(
    blocks: &std::collections::VecDeque<CommandBlock>,
    folds: &FoldState,
    display_offset: i32,
    rows: usize,
) -> Vec<FoldRange> {
    if !folds.any() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for b in blocks.iter() {
        if !folds.is_folded(b.id) {
            continue;
        }
        let Some((abs_start, abs_end)) = block_output_range(b) else {
            continue;
        };
        let vp_start = (abs_start + display_offset).max(0);
        let vp_end = (abs_end + display_offset).clamp(0, rows as i32);
        if vp_end <= vp_start {
            continue;
        }
        out.push(FoldRange {
            start_vp: vp_start as usize,
            end_vp: vp_end as usize,
            hidden_lines: (abs_end - abs_start) as usize,
        });
    }
    out
}

/// One command-block "card" band to paint behind a finished command's row range,
/// in viewport rows. Purely presentational: unlike [`FoldRange`] (only ever
/// covers *folded* blocks), a card is drawn for every finished block whenever
/// `command_blocks = cards` is on, whether or not that block also happens to be
/// folded.
pub(crate) struct ChromeBand {
    /// First viewport row of the block (its prompt line), inclusive.
    pub start_vp: usize,
    /// One past the last viewport row of the block (exclusive of the next prompt).
    pub end_vp: usize,
    /// Left-rail accent color: success green / failure red, matching the
    /// badge's own coloring so the card and its badge read as one unit.
    pub accent: [f32; 4],
}

/// Compute the viewport row ranges of every finished command block's card band
/// via [`block_chrome_range`], clamped to the visible grid. Empty when `blocks`
/// has no finished entries in view; the caller only calls this at all when
/// `command_blocks == CommandBlocksMode::Cards` (see `render.rs`).
pub(crate) fn build_chrome_bands(
    blocks: &std::collections::VecDeque<CommandBlock>,
    display_offset: i32,
    rows: usize,
) -> Vec<ChromeBand> {
    let mut out = Vec::new();
    for (idx, b) in blocks.iter().enumerate() {
        let Some((abs_start, abs_end)) = block_chrome_range(blocks, idx) else {
            continue;
        };
        let vp_start = (abs_start + display_offset).max(0);
        let vp_end = (abs_end + display_offset).clamp(0, rows as i32);
        if vp_end <= vp_start {
            continue;
        }
        out.push(ChromeBand {
            start_vp: vp_start as usize,
            end_vp: vp_end as usize,
            accent: if b.succeeded() {
                color::success()
            } else {
                color::danger()
            },
        });
    }
    out
}

/// Viewport `(start_vp, end_vp)` spans for all visible `command_blocks = cards`
/// bands. Thin pure wrapper over [`build_chrome_bands`] for integration tests.
pub fn command_block_chrome_spans(
    blocks: &std::collections::VecDeque<CommandBlock>,
    display_offset: i32,
    rows: usize,
) -> Vec<(usize, usize)> {
    build_chrome_bands(blocks, display_offset, rows)
        .into_iter()
        .map(|b| (b.start_vp, b.end_vp))
        .collect()
}

/// Viewport `(start_vp, end_vp, hidden_lines)` spans for all visible folded
/// command outputs. Thin pure wrapper over [`build_fold_ranges`] for
/// integration tests.
pub fn command_block_fold_spans(
    blocks: &std::collections::VecDeque<CommandBlock>,
    folds: &FoldState,
    display_offset: i32,
    rows: usize,
) -> Vec<(usize, usize, usize)> {
    build_fold_ranges(blocks, folds, display_offset, rows)
        .into_iter()
        .map(|f| (f.start_vp, f.end_vp, f.hidden_lines))
        .collect()
}

impl App {
    /// Stable [`CommandBlock::id`] of the most recent finished, foldable block
    /// at or above the bottom of the live viewport, for the `ToggleFold`
    /// keybind.
    pub(crate) fn foldable_block_at_view(&self) -> Option<u64> {
        if self.rows == 0 {
            return None;
        }
        let pty = self.pty.as_ref()?;
        let (disp, screen_rows) = {
            let t = pty.term.lock();
            (t.grid().display_offset() as i32, self.rows as i32)
        };
        // Anchor on the last visible viewport row in grid-Line coordinates:
        // vp_row = grid_line + disp  =>  grid_line = vp_row - disp.
        let anchor = (screen_rows - 1) - disp;
        let guard = pty.prompts.lock().ok()?;
        guard
            .blocks
            .iter()
            .rev()
            .find(|b| block_output_range(b).is_some() && b.prompt_row <= anchor)
            .map(|b| b.id)
    }

    /// Stable [`CommandBlock::id`] of the finished, output-bearing command
    /// block whose left-margin gutter affordance was clicked at pixel `(x, y)`,
    /// if any. Rejects split tabs, clicks outside the left margin `[0, pad_l)`,
    /// and clicks above/below the vertical terminal grid bounds (tab strip, top
    /// pad, bottom pad, status bar).
    pub(crate) fn command_block_gutter_click_at(&self, x: f64, y: f64) -> Option<u64> {
        if self.is_split() || self.focused_pane_rect().is_some() {
            return None;
        }
        let alt = self.term_mode().contains(TermMode::ALT_SCREEN);
        let (show_badges, show_folds, show_cards) = chrome_enabled(
            self.config.command_blocks,
            self.config.command_badges,
            self.config.command_fold,
            alt,
        );
        if !show_badges && !show_folds && !show_cards {
            return None;
        }
        let renderer = self.renderer.as_ref()?;
        let vp_row = gutter_click_viewport_row(
            x,
            y,
            renderer.pad_left() as f64,
            renderer.pad_top() as f64,
            self.effective_tab_bar_h() as f64,
            renderer.cell_metrics().height as f64,
            self.rows,
        )?;
        let pty = self.pty.as_ref()?;
        let display_offset = pty.term.lock().grid().display_offset() as i32;
        let grid_line = vp_row as i32 - display_offset;
        let guard = pty.prompts.lock().ok()?;
        block_at_abs_row(&guard.blocks, grid_line)
    }

    /// Synchronize [`App::fold_state`] with the active tab/pane's
    /// [`PromptTracker`](crate::pty::PromptTracker) identity and clear
    /// generation so stale folds never leak across tab/pane switches or survive
    /// a primary-screen erase (`CSI 2J`/`3J` or `ESC c`).
    pub(crate) fn sync_fold_state(&mut self) {
        let active_owner = match self.pty.as_ref() {
            Some(p) => {
                let Ok(g) = p.prompts.lock() else {
                    return;
                };
                (
                    self.active_id,
                    Arc::as_ptr(&p.prompts) as usize,
                    g.generation,
                )
            }
            None => (self.active_id, 0, 0),
        };
        sync_fold_owner(&mut self.fold_state, &mut self.fold_owner, active_owner);
    }

    /// Select a finished command's output body (`[output_row.max(prompt_row + 1),
    /// end_row)`) as one `Lines`-granularity selection, for the gutter
    /// click-to-select affordance. `block_id` identifies the block, as returned
    /// by [`Self::command_block_gutter_click_at`]. Selecting a folded block's
    /// output automatically unfolds it (and requests a full redraw) so the
    /// selection is immediately visible rather than concealed behind the opaque
    /// fold veil. Returns `false` (no-op, leaving fold state unchanged) if the
    /// block no longer exists, hasn't finished, or has an empty output range.
    pub(crate) fn select_command_output(&mut self, block_id: u64) -> bool {
        let Some(pty) = self.pty.as_ref() else {
            return false;
        };
        let range = {
            let Ok(guard) = pty.prompts.lock() else {
                return false;
            };
            let Some(b) = guard.blocks.iter().find(|b| b.id == block_id) else {
                return false;
            };
            let (Some(o), Some(e)) = (b.output_row, b.end_row) else {
                return false;
            };
            (b.prompt_row, o, e)
        };
        let mut term = pty.term.lock();
        let cols = term.grid().columns();
        let oldest = -(term.grid().history_size() as i32);
        let newest = term.grid().screen_lines() as i32 - 1;
        let selection = output_selection_points(range.0, range.1, range.2, cols, oldest, newest);
        if let Some((start, end)) = selection {
            let mut sel = Selection::new(SelectionType::Lines, start, Side::Left);
            sel.update(end, Side::Right);
            term.selection = Some(sel);
        }
        drop(term);
        if unfold_on_output_selection(&mut self.fold_state, block_id, selection) {
            self.force_full_redraw = true;
        }
        selection.is_some()
    }

    /// Headless capture hook (`GLASSY_CMDBLOCK`): seed the active pane's
    /// [`PromptTracker`](crate::pty::PromptTracker) with a few synthetic, finished
    /// command blocks (one succeeding, one failing, one long-running) and fold one
    /// of them, so the badge + fold overlays can be rendered for a screenshot
    /// without sourcing a real shell-integration script.
    pub(crate) fn inject_demo_command_blocks(&mut self) {
        use crate::pty::CommandBlock;
        let now = Instant::now();
        let blocks = [
            // prompt_row, output_row, end_row, exit, duration_ms
            (1_i32, 2, 5, 0_i32, 820_u64),
            (5, 6, 13, 1, 3400),
            (13, 14, 19, 0, 64_000),
        ];
        let mut failing_id = None;
        if let Some(pty) = self.pty.as_ref()
            && let Ok(mut g) = pty.prompts.lock()
        {
            for (prow, orow, erow, exit, ms) in blocks {
                let id = g.alloc_id();
                if exit != 0 {
                    failing_id = Some(id);
                }
                let started = now
                    .checked_sub(std::time::Duration::from_millis(ms))
                    .unwrap_or(now);
                g.rows.push_back(prow);
                g.blocks.push_back(CommandBlock {
                    id,
                    prompt_row: prow,
                    output_row: Some(orow),
                    end_row: Some(erow),
                    exit_code: Some(exit),
                    started_at: Some(started),
                    ended_at: Some(now),
                });
            }
        }
        // Sync fold owner BEFORE toggling so the first render frame sees the
        // matching owner and does not reset this demo fold.
        self.sync_fold_state();
        // Fold the failing block so the fold overlay is visible too. Done after
        // the `if let` (whose `self.pty` borrow ends at the closing brace of the
        // let-chain) so it does not collide with this `&mut self` access.
        if let Some(id) = failing_id {
            self.fold_state.toggle(id);
        }
    }

    /// Headless capture hook (`GLASSY_IMGDEMO`): synthesise a small RGBA colour
    /// swatch and inject it directly into the active pane's [`ImageStore`] so the
    /// kitty inline-image render path can be captured without a real image-producing
    /// program. Produces an 8×8 rainbow-gradient image (id = 1) placed at grid row
    /// 2, col 2. Exercises the full GPU image-quad draw path: pixels stored, placed,
    /// picked up by the renderer's image overlay pass, uploaded as a wgpu texture,
    /// and blitted over the grid.
    pub(crate) fn inject_demo_inline_image(&mut self) {
        use crate::image::DecodedImage;
        // Build an 8×8 RGBA rainbow swatch. Each pixel's hue cycles across both
        // axes so the rendered quad shows vivid colour rather than a flat block.
        const SZ: u32 = 8;
        let mut rgba = Vec::with_capacity((SZ * SZ * 4) as usize);
        for row in 0..SZ {
            for col in 0..SZ {
                // Simple HSV→RGB: hue cycles across columns, value across rows.
                let h = (col as f32 / SZ as f32) * 360.0;
                let v = 0.5 + 0.5 * (row as f32 / SZ as f32);
                let (r, g, b) = hsv_to_rgb(h, 1.0, v);
                rgba.push(r);
                rgba.push(g);
                rgba.push(b);
                rgba.push(255);
            }
        }
        let img = DecodedImage {
            width: SZ,
            height: SZ,
            rgba,
        };
        if let Some(pty) = self.pty.as_ref() {
            let mut store = pty.images.lock();
            // id 1 is a low kitty-range id; use it as our canonical demo image.
            store.insert_pixels(1, img);
            // Place it at row 2, col 2, occupying 4 cells × 2 rows.
            store.place(1, 2, 2, 4, 2);
        }
    }

    /// Toggle the fold state of the command block currently in view. Bound to the
    /// `ToggleFold` key action and the command palette. No-op in split tabs,
    /// alt-screen, when there is no finished foldable block in view, or when
    /// output folding is disabled via `command_blocks = off` / `command_fold`.
    pub(crate) fn toggle_command_fold(&mut self, event_loop: &ActiveEventLoop) {
        let alt = self.term_mode().contains(TermMode::ALT_SCREEN);
        if !can_toggle_command_fold(
            self.config.command_blocks,
            self.config.command_badges,
            self.config.command_fold,
            alt,
            self.is_split(),
        ) {
            return;
        }
        self.sync_fold_state();
        if let Some(block_id) = self.foldable_block_at_view() {
            self.fold_state.toggle(block_id);
            self.force_full_redraw = true;
            self.mark_dirty(event_loop);
        }
    }

    /// Paint command-block overlays: the opt-in card chrome band behind each
    /// finished block, the opaque summary bar + recessed body veil visually
    /// concealing each folded output range (preserving 1:1 grid geometry), and
    /// the right-aligned exit-status/duration badge chip (or fold caret) on each
    /// visible finished prompt row. Associated fn (no `&self`) so it composes
    /// with the caller's live `&mut Renderer` borrow.
    pub(crate) fn paint_command_blocks(
        renderer: &mut Renderer,
        cols: usize,
        rows: usize,
        badges: &[BadgePaint],
        folds: &[FoldRange],
        bands: &[ChromeBand],
    ) {
        if badges.is_empty() && folds.is_empty() && bands.is_empty() {
            return;
        }
        let m = renderer.cell_metrics();
        let cw = m.width;
        let chh = m.height;
        let pad_l = renderer.pad_left();
        let pad_t = renderer.pad_top();
        let goy = renderer.grid_origin_y();
        let (sw, _sh) = renderer.surface_size();
        let grid_w = cols as f32 * cw;
        let rail_span = if bands.is_empty() {
            None
        } else {
            command_block_left_rail_span(pad_l, cw)
        };
        let rail_reserve = rail_span.map(|(_, rw)| rw + 2.0).unwrap_or(0.0);
        let caret_placement = fold_caret_placement_with_rail(pad_l, cw, rail_reserve);
        let palette = cards_visual_palette(color::default_bg(), color::default_fg());

        // 0) Card chrome bands (`command_blocks = cards`): a restrained theme-derived
        //    tint (`[fg, alpha]`) plus a 1px top separator hairline and exit-colored
        //    left rail, painted first so fold overlays and badges read cleanly on top.
        for band in bands {
            if band.start_vp >= rows {
                continue;
            }
            let y0 = band.start_vp as f32 * chh + pad_t + goy;
            let h = band.end_vp.min(rows).saturating_sub(band.start_vp) as f32 * chh;
            if h <= 0.0 {
                continue;
            }
            renderer.push_overlay_px(pad_l, y0, grid_w, h, palette.card_fill);
            renderer.push_overlay_px(pad_l, y0.round(), grid_w, 1.0, palette.card_hairline);
            // Left accent rail strictly inside the left margin (never overlapping
            // column 0 glyphs), colored by exit status so card + badge read as one.
            if let Some((rx, rw)) = rail_span {
                renderer.push_overlay_px(
                    rx,
                    y0,
                    rw,
                    h,
                    [
                        band.accent[0],
                        band.accent[1],
                        band.accent[2],
                        palette.rail_alpha,
                    ],
                );
            }
        }

        // 1) Folded output ranges: opaque summary bar over the first hidden row
        //    plus an opaque recessed body veil over any remaining hidden rows
        //    (100% concealment with zero glyph bleed-through), framed by a
        //    summary separator and a crisp bottom hairline.
        for fr in folds {
            if fr.start_vp >= rows {
                continue;
            }
            let end_vp = fr.end_vp.min(rows);
            let y0 = fr.start_vp as f32 * chh + pad_t + goy;
            let h = end_vp.saturating_sub(fr.start_vp) as f32 * chh;
            if h <= 0.0 {
                continue;
            }
            // The first row replaces real glyphs, so its bar is fully opaque;
            // a translucent scrim would blend output into the summary (#97).
            let summary_h = chh.min(h);
            renderer.push_overlay_px(pad_l, y0, grid_w, summary_h, palette.fold_summary_bg);
            if h > summary_h {
                renderer.push_overlay_px(
                    pad_l,
                    y0 + summary_h,
                    grid_w,
                    h - summary_h,
                    palette.fold_body_bg,
                );
                renderer.push_overlay_px(
                    pad_l,
                    (y0 + summary_h - 1.0).round(),
                    grid_w,
                    1.0,
                    palette.fold_summary_hairline,
                );
            }
            renderer.push_overlay_px(
                pad_l,
                (y0 + h - 1.0).round(),
                grid_w,
                1.0,
                palette.card_hairline,
            );
            let (inset, summary) = fold_summary(fr.hidden_lines, cols);
            let tx = (pad_l + inset as f32 * cw).round();
            renderer.push_overlay_glyph_px_str(tx, y0.round(), &summary, palette.fold_summary_fg);
        }

        // 2) Exit-status badges and/or fold carets on each finished prompt row.
        for b in badges {
            if b.vp_row >= rows {
                continue;
            }
            let y = b.vp_row as f32 * chh + pad_t + goy;
            let plan = plan_prompt_row_render(&b.text, b.foldable, b.folded, caret_placement);
            let caret_col = if b.folded {
                palette.caret_folded_fg
            } else {
                palette.caret_fg
            };
            if let Some((x, caret)) = plan.gutter_caret {
                renderer.push_overlay_glyph_px(x, y.round(), caret, caret_col);
            }
            if let Some(right_text) = plan.right_text {
                // Right-aligned badge or standalone caret inside the grid's right
                // edge, backed by a subtle rounded chip clamped within `[pad_l, sw]`.
                let w = renderer.text_width_px(&right_text);
                let bx = command_block_badge_x(pad_l, grid_w, sw as f32, w, cw);
                let (cx, cy, cw_chip, ch_chip) =
                    command_block_badge_chip_rect(bx, y, w, cw, chh, pad_l, sw as f32);
                renderer.push_overlay_rrect_px(
                    cx,
                    cy,
                    cw_chip,
                    ch_chip,
                    4.0,
                    palette.badge_chip_bg,
                );
                let col = if plan.use_dim_color_for_right {
                    caret_col
                } else {
                    ensure_badge_contrast(b.color, palette.badge_chip_bg)
                };
                renderer.push_overlay_glyph_px_str(bx.round(), y.round(), &right_text, col);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Free helpers
// ---------------------------------------------------------------------------

/// Theme-derived visual tokens for command-block Cards, collapsed fold bars,
/// opaque folded body veils, fold carets, and right-aligned badge/caret chips.
///
/// Every token is derived purely from the active theme's `(bg, fg)` pair so
/// expanded Cards, collapsed summary bars, and badgeless fold carets maintain
/// a calm, legible visual hierarchy on both dark and light themes without
/// hardcoded grays or white-on-white clipping.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct CardsVisualPalette {
    /// Subtle overlay tint painted over expanded Cards (`[fg, alpha]`).
    /// Composited over `bg`, this shifts the card surface calmly toward `fg`
    /// while leaving default `fg` glyphs unshifted (`0%` contrast loss).
    pub card_fill: [f32; 4],
    /// 1px top hairline divider separating adjacent finished Cards (and framing
    /// the lower edge of a collapsed fold region).
    pub card_hairline: [f32; 4],
    /// Alpha applied to the left exit-status accent rail (`success`/`danger`).
    pub rail_alpha: f32,
    /// Fully opaque (`alpha = 1.0`) background for the first hidden row of a
    /// folded command block, completely masking underlying row-0 glyphs so
    /// there is zero overprint behind the fold summary label.
    pub fold_summary_bg: [f32; 4],
    /// 1px bottom hairline separating the fold summary bar from the recessed
    /// folded body below when more than one hidden row is visible.
    pub fold_summary_hairline: [f32; 4],
    /// Foreground color for the `▸ N lines hidden` label on `fold_summary_bg`.
    pub fold_summary_fg: [f32; 4],
    /// Fully opaque (`alpha = 1.0`) recessed body veil painted over remaining
    /// hidden rows (`start_vp + 1 .. end_vp`), visually concealing all folded
    /// output with zero glyph bleed-through while reading as a recessed
    /// placeholder between `bg` and `card_fill`.
    pub fold_body_bg: [f32; 4],
    /// Foreground color for expanded fold carets (`▾`).
    pub caret_fg: [f32; 4],
    /// Foreground color for folded carets (`▸`).
    pub caret_folded_fg: [f32; 4],
    /// Subtle rounded chip fill painted immediately behind right-aligned
    /// exit-status badges and narrow-gutter standalone fold carets.
    pub badge_chip_bg: [f32; 4],
}

/// Derive a complete [`CardsVisualPalette`] from the active theme's `(bg, fg)`
/// colors.
pub fn cards_visual_palette(bg: [f32; 4], fg: [f32; 4]) -> CardsVisualPalette {
    let is_light = color::luma(bg) > 0.5;
    let summary_t = if is_light { 0.085 } else { 0.115 };
    let body_t = if is_light { 0.030 } else { 0.035 };
    let fold_summary_bg = [
        (bg[0] + (fg[0] - bg[0]) * summary_t).clamp(0.0, 1.0),
        (bg[1] + (fg[1] - bg[1]) * summary_t).clamp(0.0, 1.0),
        (bg[2] + (fg[2] - bg[2]) * summary_t).clamp(0.0, 1.0),
        1.0,
    ];
    let fold_body_bg = [
        (bg[0] + (fg[0] - bg[0]) * body_t).clamp(0.0, 1.0),
        (bg[1] + (fg[1] - bg[1]) * body_t).clamp(0.0, 1.0),
        (bg[2] + (fg[2] - bg[2]) * body_t).clamp(0.0, 1.0),
        1.0,
    ];
    CardsVisualPalette {
        card_fill: [fg[0], fg[1], fg[2], if is_light { 0.055 } else { 0.065 }],
        card_hairline: [fg[0], fg[1], fg[2], if is_light { 0.12 } else { 0.14 }],
        rail_alpha: if is_light { 0.72 } else { 0.65 },
        fold_summary_bg,
        fold_summary_hairline: [fg[0], fg[1], fg[2], if is_light { 0.14 } else { 0.16 }],
        fold_summary_fg: [fg[0], fg[1], fg[2], if is_light { 1.0 } else { 0.92 }],
        fold_body_bg,
        caret_fg: [fg[0], fg[1], fg[2], if is_light { 0.88 } else { 0.85 }],
        caret_folded_fg: [fg[0], fg[1], fg[2], 1.0],
        badge_chip_bg: [
            fold_summary_bg[0],
            fold_summary_bg[1],
            fold_summary_bg[2],
            0.94,
        ],
    }
}

fn srgb_channel_to_linear(channel: f32) -> f64 {
    let c = f64::from(channel.clamp(0.0, 1.0));
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 2.1 relative luminance for an sRGB RGBA color (ignoring alpha).
fn srgb_relative_luminance(rgba: [f32; 4]) -> f64 {
    0.2126 * srgb_channel_to_linear(rgba[0])
        + 0.7152 * srgb_channel_to_linear(rgba[1])
        + 0.0722 * srgb_channel_to_linear(rgba[2])
}

/// WCAG 2.1 contrast ratio in `[1.0, 21.0]` between two sRGB colors.
fn wcag_contrast_ratio(a: [f32; 4], b: [f32; 4]) -> f64 {
    let la = srgb_relative_luminance(a);
    let lb = srgb_relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Guarantee WCAG AA text contrast (`>= 4.55:1`, leaving safe rounding headroom
/// above `4.50:1` after 8-bit sRGB quantization) for an exit-status badge
/// accent rendered over `chip_bg`, without mutating global theme palettes.
///
/// Colors that already meet `>= 4.55:1` are returned bit-for-bit unchanged.
/// Colors below the threshold are nudged along the hue-preserving ray toward
/// black (on light chips) or white (on dark chips) via binary search for the
/// minimal adjustment that achieves `>= 4.55:1`. Non-finite inputs degrade
/// safely to finite fallbacks (high-contrast black/white when `chip_bg` RGB
/// are finite and `accent` is non-finite, or clamped sanitized `accent` when
/// `chip_bg` RGB are non-finite).
pub fn ensure_badge_contrast(accent: [f32; 4], chip_bg: [f32; 4]) -> [f32; 4] {
    const MIN_CR: f64 = 4.55;
    if !chip_bg[..3].iter().all(|c| c.is_finite()) {
        fn sanitize(c: f32) -> f32 {
            if c.is_finite() {
                c.clamp(0.0, 1.0)
            } else {
                1.0
            }
        }
        return accent.map(sanitize);
    }
    if !accent.iter().all(|c| c.is_finite()) {
        return if srgb_relative_luminance(chip_bg) > 0.1791 {
            [0.0, 0.0, 0.0, 1.0]
        } else {
            [1.0, 1.0, 1.0, 1.0]
        };
    }
    if wcag_contrast_ratio(accent, chip_bg) >= MIN_CR {
        return accent;
    }
    let target = if srgb_relative_luminance(chip_bg) > 0.1791 {
        [0.0_f32, 0.0, 0.0]
    } else {
        [1.0_f32, 1.0, 1.0]
    };
    let lerp = |t: f32| -> [f32; 4] {
        [
            (accent[0] + (target[0] - accent[0]) * t).clamp(0.0, 1.0),
            (accent[1] + (target[1] - accent[1]) * t).clamp(0.0, 1.0),
            (accent[2] + (target[2] - accent[2]) * t).clamp(0.0, 1.0),
            accent[3],
        ]
    };
    let mut lo = 0.0_f32;
    let mut hi = 1.0_f32;
    for _ in 0..24 {
        let mid = 0.5 * (lo + hi);
        if wcag_contrast_ratio(lerp(mid), chip_bg) >= MIN_CR {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    lerp(hi)
}

/// Keep the summary within the grid, dropping the inset before shortening it.
fn fold_summary(lines: usize, cols: usize) -> (usize, String) {
    let unit = if lines == 1 { "line" } else { "lines" };
    let full = format!("▸ {lines} {unit} hidden");
    let len = full.chars().count();
    if len <= cols {
        return (usize::from(cols > len), full);
    }
    let short = format!("▸ {lines}");
    if short.chars().count() <= cols {
        (0, short)
    } else {
        (0, "▸".chars().take(cols).collect())
    }
}

/// Where the command-block fold caret (`▾` / `▸`) is drawn so it never
/// overlaps column-0 prompt glyphs or a card-mode left accent rail.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum FoldCaretPlacement {
    /// Left padding is wide enough (`pad_left.floor() - rail_reserve >= cell_w`):
    /// draw in the left margin at integer pixel `x`, strictly left of column 0
    /// (and any card left rail).
    LeftGutter { x: f32 },
    /// Left margin is narrower than one cell (after any rail reservation):
    /// prefix the caret to the right-aligned exit-status badge instead of
    /// colliding with column 0.
    InlineWithBadge,
}

/// Compute the `(x, width)` pixel span for the card-mode left accent rail,
/// kept strictly inside `[0.0, pad_left.floor()]` so it never bleeds onto
/// column-0 glyphs. Returns `None` when fewer than 1 px of left margin exists
/// or `cell_w <= 0.0`.
pub fn command_block_left_rail_span(pad_left: f32, cell_w: f32) -> Option<(f32, f32)> {
    let col0_x = pad_left.floor().max(0.0);
    if col0_x < 1.0 || cell_w <= 0.0 {
        return None;
    }
    let rail_w = (cell_w * 0.25).max(2.0).min(col0_x);
    let rx = (col0_x - rail_w).max(0.0);
    Some((rx, rail_w))
}

/// Choose fold-caret placement from `pad_left` and `cell_w` without risking
/// column-0 glyph collisions.
pub fn fold_caret_placement(pad_left: f32, cell_w: f32) -> FoldCaretPlacement {
    fold_caret_placement_with_rail(pad_left, cell_w, 0.0)
}

/// Choose fold-caret placement from `pad_left`, `cell_w`, and an optional right
/// reservation `rail_reserve` (used when `command_blocks = cards` paints a left
/// accent rail immediately left of column 0).
pub fn fold_caret_placement_with_rail(
    pad_left: f32,
    cell_w: f32,
    rail_reserve: f32,
) -> FoldCaretPlacement {
    let avail = pad_left.floor() - rail_reserve.max(0.0);
    if cell_w > 0.0 && avail >= cell_w {
        FoldCaretPlacement::LeftGutter {
            x: (avail - cell_w).floor().max(0.0),
        }
    } else {
        FoldCaretPlacement::InlineWithBadge
    }
}

/// Compute the right-aligned X pixel coordinate for a command-block badge,
/// keeping it within `surface_w` while never crossing left of `pad_left`.
pub fn command_block_badge_x(
    pad_left: f32,
    grid_w: f32,
    surface_w: f32,
    badge_w: f32,
    cell_w: f32,
) -> f32 {
    (pad_left + grid_w - badge_w - cell_w * 0.5)
        .min(surface_w - badge_w)
        .max(pad_left)
}

/// Compute the `(x, y, w, h)` pixel rectangle for the subtle rounded chip
/// behind a right-aligned command-block badge or narrow-gutter fold caret.
///
/// Adds a horizontal pad `(cell_w * 0.4).round().max(4.0)` around
/// `[bx, bx + text_w]` and a 1 px vertical inset inside the prompt row, while
/// clamping horizontally within `[pad_left, surface_w]` so the chip never
/// crosses into the left gutter/rail or clips past the right edge.
pub fn command_block_badge_chip_rect(
    bx: f32,
    y: f32,
    text_w: f32,
    cell_w: f32,
    cell_h: f32,
    pad_left: f32,
    surface_w: f32,
) -> (f32, f32, f32, f32) {
    if !bx.is_finite()
        || !y.is_finite()
        || !text_w.is_finite()
        || !cell_w.is_finite()
        || !cell_h.is_finite()
        || !pad_left.is_finite()
        || !surface_w.is_finite()
    {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let left_bound = pad_left.max(0.0);
    if text_w <= 0.0 || cell_h <= 0.0 || surface_w <= left_bound {
        return (left_bound, y.round(), 0.0, 0.0);
    }
    let chip_pad = (cell_w * 0.4).round().max(4.0);
    let x0 = (bx - chip_pad).floor().clamp(left_bound, surface_w);
    let x1 = (bx + text_w + chip_pad).ceil().clamp(x0, surface_w);
    let v_inset = if cell_h >= 4.0 { 1.0 } else { 0.0 };
    let cy = (y + v_inset).round();
    let ch = (cell_h - 2.0 * v_inset).max(0.0).round();
    (x0, cy, x1 - x0, ch)
}

/// Apply live config-reload updates for `command_blocks`, `command_badges`, and
/// `command_fold`, clearing any active folds when blocks or folding are turned
/// off. Returns `true` whenever any of the three settings changed (even when no
/// block is currently folded, so badge/caret visibility repaints).
pub fn apply_command_blocks_reload(
    config: &mut Config,
    fold_state: &mut FoldState,
    new_blocks: CommandBlocksMode,
    new_badges: bool,
    new_fold: bool,
) -> bool {
    let mut changed = false;
    if new_badges != config.command_badges {
        config.command_badges = new_badges;
        changed = true;
    }
    if new_blocks != config.command_blocks {
        config.command_blocks = new_blocks;
        if config.command_blocks == CommandBlocksMode::Off && fold_state.any() {
            *fold_state = FoldState::default();
        }
        changed = true;
    }
    if new_fold != config.command_fold {
        config.command_fold = new_fold;
        if !config.command_fold && fold_state.any() {
            *fold_state = FoldState::default();
        }
        changed = true;
    }
    changed
}

/// Reset `fold_state` whenever the active pane/tab identity or `PromptTracker`
/// clear generation changes (`(active_tab_id, prompts_ptr, prompt_generation)`).
/// Returns `true` when `fold_owner` changed and `fold_state` was cleared.
pub fn sync_fold_owner(
    fold_state: &mut FoldState,
    fold_owner: &mut (usize, usize, u64),
    active_owner: (usize, usize, u64),
) -> bool {
    if *fold_owner != active_owner {
        *fold_owner = active_owner;
        *fold_state = FoldState::default();
        true
    } else {
        false
    }
}

/// Pure render plan for the gutter caret and right-aligned text on one finished
/// command's prompt row. Split out from [`App::paint_command_blocks`] so the
/// badge/no-badge × wide/narrow left-padding matrix is directly testable.
#[derive(Clone, PartialEq, Debug)]
pub struct PromptRowRender {
    pub gutter_caret: Option<(f32, char)>,
    pub right_text: Option<String>,
    pub use_dim_color_for_right: bool,
}

/// Plan the left-gutter fold caret and right-aligned chip text for one prompt
/// row given its badge label, foldability, fold state, and caret placement.
pub fn plan_prompt_row_render(
    badge_text: &str,
    foldable: bool,
    folded: bool,
    caret_placement: FoldCaretPlacement,
) -> PromptRowRender {
    if foldable {
        let caret = if folded { '\u{25B8}' } else { '\u{25BE}' }; // ▸ / ▾
        match caret_placement {
            FoldCaretPlacement::LeftGutter { x } => PromptRowRender {
                gutter_caret: Some((x, caret)),
                right_text: (!badge_text.is_empty()).then(|| badge_text.to_string()),
                use_dim_color_for_right: false,
            },
            FoldCaretPlacement::InlineWithBadge => {
                if badge_text.is_empty() {
                    PromptRowRender {
                        gutter_caret: None,
                        right_text: Some(caret.to_string()),
                        use_dim_color_for_right: true,
                    }
                } else {
                    PromptRowRender {
                        gutter_caret: None,
                        right_text: Some(format!("{caret} {badge_text}")),
                        use_dim_color_for_right: false,
                    }
                }
            }
        }
    } else {
        PromptRowRender {
            gutter_caret: None,
            right_text: (!badge_text.is_empty()).then(|| badge_text.to_string()),
            use_dim_color_for_right: false,
        }
    }
}

/// Map a window pixel coordinate `(x, y)` in the left-margin gutter to its
/// 0-based viewport row, rejecting clicks outside `[0, pad_l)` horizontally OR
/// outside `[pad_t + grid_origin_y, pad_t + grid_origin_y + rows * cell_h)`
/// vertically (tab strip, top/bottom padding, status bar, negative or
/// non-finite coordinates).
pub fn gutter_click_viewport_row(
    x: f64,
    y: f64,
    pad_l: f64,
    pad_t: f64,
    grid_origin_y: f64,
    cell_h: f64,
    rows: usize,
) -> Option<usize> {
    if rows == 0
        || !x.is_finite()
        || !y.is_finite()
        || !pad_l.is_finite()
        || !pad_t.is_finite()
        || !grid_origin_y.is_finite()
        || !cell_h.is_finite()
        || pad_l <= 0.0
        || cell_h <= 0.0
    {
        return None;
    }
    if !(0.0..pad_l).contains(&x) {
        return None;
    }
    let grid_top = pad_t + grid_origin_y;
    let grid_bottom = grid_top + rows as f64 * cell_h;
    if !(grid_top..grid_bottom).contains(&y) {
        return None;
    }
    Some((((y - grid_top) / cell_h).floor() as usize).min(rows - 1))
}

/// Stable [`CommandBlock::id`] of the finished, output-bearing command block
/// (if any) whose half-open chrome range [`block_chrome_range`] contains
/// `grid_line`. Pure row math split out from
/// [`App::command_block_gutter_click_at`] so it is directly testable.
pub fn block_at_abs_row(
    blocks: &std::collections::VecDeque<CommandBlock>,
    grid_line: i32,
) -> Option<u64> {
    blocks.iter().enumerate().rev().find_map(|(idx, b)| {
        block_output_range(b)?;
        let (start, end) = block_chrome_range(blocks, idx)?;
        (start..end).contains(&grid_line).then_some(b.id)
    })
}

/// Compute the `(start, end)` grid points for a `Lines`-granularity selection
/// spanning a finished command's output body (`[output_row.max(prompt_row + 1),
/// end_row)`), clamped to the live grid's `[oldest_line, newest_line]` range.
/// Returns `None` for an empty output range or a zero-width grid.
pub fn output_selection_points(
    prompt_row: i32,
    output_row: i32,
    end_row: i32,
    cols: usize,
    oldest_line: i32,
    newest_line: i32,
) -> Option<(Point, Point)> {
    if cols == 0 {
        return None;
    }
    let start = output_row
        .max(prompt_row.saturating_add(1))
        .max(oldest_line);
    let end_incl = end_row.checked_sub(1)?.min(newest_line);
    if end_incl < start {
        return None;
    }
    Some((
        Point::new(Line(start), Column(0)),
        Point::new(Line(end_incl), Column(cols - 1)),
    ))
}

/// Unfold `block_id` in `fold_state` when selecting its output succeeded
/// (`selection.is_some()`), so the opaque fold veil clears immediately and the
/// selected lines are visible. Returns `true` when `block_id` was previously
/// folded (signaling that a full redraw is needed); leaves `fold_state`
/// untouched and returns `false` when `selection` is `None` or the block was
/// already expanded.
pub(crate) fn unfold_on_output_selection(
    fold_state: &mut FoldState,
    block_id: u64,
    selection: Option<(Point, Point)>,
) -> bool {
    selection.is_some() && fold_state.unfold(block_id)
}

/// Convert HSV (hue 0..360, saturation/value 0..1) to an sRGB `(r, g, b)` triple
/// with each component in `0..=255`. Used by the `GLASSY_IMGDEMO` swatch generator.
fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = match (h as u32 / 60) % 6 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (
        ((r1 + m) * 255.0).round() as u8,
        ((g1 + m) * 255.0).round() as u8,
        ((b1 + m) * 255.0).round() as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::CommandBlock;
    use std::collections::VecDeque;
    use std::time::Duration;

    #[test]
    fn fold_summary_fits_even_in_a_single_column() {
        assert_eq!(fold_summary(1, 80), (1, "▸ 1 line hidden".into()));
        assert_eq!(fold_summary(3, 16), (0, "▸ 3 lines hidden".into()));
        assert_eq!(fold_summary(42, 4), (0, "▸ 42".into()));
        assert_eq!(fold_summary(42, 1), (0, "▸".into()));
        for cols in 0..50 {
            for lines in [1, 42, usize::MAX] {
                let (inset, label) = fold_summary(lines, cols);
                assert!(inset + label.chars().count() <= cols);
            }
        }
    }

    fn block(
        id: u64,
        prow: i32,
        orow: Option<i32>,
        erow: Option<i32>,
        exit: Option<i32>,
    ) -> CommandBlock {
        CommandBlock {
            id,
            prompt_row: prow,
            output_row: orow,
            end_row: erow,
            exit_code: exit,
            started_at: None,
            ended_at: None,
        }
    }

    #[test]
    fn duration_formats_compactly() {
        assert_eq!(format_duration(Duration::from_millis(0)), "0ms");
        assert_eq!(format_duration(Duration::from_millis(820)), "820ms");
        assert_eq!(format_duration(Duration::from_millis(1234)), "1.2s");
        assert_eq!(format_duration(Duration::from_millis(59_900)), "59.9s");
        assert_eq!(format_duration(Duration::from_secs(64)), "1m04s");
        assert_eq!(format_duration(Duration::from_secs(605)), "10m05s");
    }

    #[test]
    fn fold_state_toggles_and_tracks() {
        let mut f = FoldState::default();
        assert!(!f.any());
        assert!(f.toggle(5)); // now folded
        assert!(f.is_folded(5));
        assert!(f.any());
        assert!(!f.toggle(5)); // now unfolded
        assert!(!f.is_folded(5));
        assert!(!f.any());
    }

    #[test]
    fn fold_state_unfold_removes_only_targeted_block() {
        let mut f = FoldState::default();
        assert!(!f.unfold(10));
        assert!(!f.any());

        assert!(f.toggle(10));
        assert!(f.toggle(20));
        assert!(f.is_folded(10));
        assert!(f.is_folded(20));

        // Unfolding block 10 returns true and leaves block 20 folded.
        assert!(f.unfold(10));
        assert!(!f.is_folded(10));
        assert!(f.is_folded(20));
        assert!(f.any());

        // Unfolding an already-unfolded or unknown block returns false and preserves other folds.
        assert!(!f.unfold(10));
        assert!(!f.unfold(99));
        assert!(f.is_folded(20));

        // Unfolding the last folded block empties the set.
        assert!(f.unfold(20));
        assert!(!f.is_folded(20));
        assert!(!f.any());
    }

    #[test]
    fn unfold_on_output_selection_reveals_folded_block_and_preserves_other_folds() {
        let mut blocks = VecDeque::new();
        // Block 10: finished, output rows 3..8 (5 lines).
        blocks.push_back(block(10, 2, Some(3), Some(8), Some(0)));
        // Block 20: finished, output rows 10..15 (5 lines).
        blocks.push_back(block(20, 9, Some(10), Some(15), Some(1)));
        // Block 30: finished with empty output (output_row == end_row == 16).
        blocks.push_back(block(30, 15, Some(16), Some(16), Some(0)));
        // Block 40: still running (end_row is None).
        blocks.push_back(block(40, 17, Some(18), None, None));

        let mut folds = FoldState::default();
        folds.toggle(10);
        folds.toggle(20);
        folds.toggle(30);
        folds.toggle(40);

        // Initially both output-bearing folded blocks (10 and 20) are veiled.
        let initial_ranges = build_fold_ranges(&blocks, &folds, 0, 24);
        assert_eq!(initial_ranges.len(), 2);
        assert_eq!(
            (initial_ranges[0].start_vp, initial_ranges[0].end_vp),
            (3, 8)
        );
        assert_eq!(
            (initial_ranges[1].start_vp, initial_ranges[1].end_vp),
            (10, 15)
        );

        // Empty output or zero-width grid (selection == None) must NOT mutate fold state.
        let empty_sel = output_selection_points(15, 16, 16, 80, -100, 23);
        assert!(empty_sel.is_none());
        assert!(!unfold_on_output_selection(&mut folds, 30, empty_sel));
        assert!(folds.is_folded(30));

        let no_cols_sel = output_selection_points(2, 3, 8, 0, -100, 23);
        assert!(no_cols_sel.is_none());
        assert!(!unfold_on_output_selection(&mut folds, 10, no_cols_sel));
        assert!(folds.is_folded(10));

        // Unfinished block (no end_row => no selection) must NOT mutate fold state.
        let unfinished_sel = blocks[3]
            .output_row
            .zip(blocks[3].end_row)
            .and_then(|(o, e)| output_selection_points(blocks[3].prompt_row, o, e, 80, -100, 23));
        assert!(unfinished_sel.is_none());
        assert!(!unfold_on_output_selection(&mut folds, 40, unfinished_sel));
        assert!(folds.is_folded(40));

        // Successful output selection on folded block 10 unfolds ONLY block 10 so
        // `build_fold_ranges` immediately stops masking rows 3..8 while preserving block 20.
        let sel_10 = output_selection_points(2, 3, 8, 80, -100, 23);
        assert!(sel_10.is_some());
        assert!(unfold_on_output_selection(&mut folds, 10, sel_10));
        assert!(!folds.is_folded(10));
        assert!(folds.is_folded(20));

        let ranges_after = build_fold_ranges(&blocks, &folds, 0, 24);
        assert_eq!(ranges_after.len(), 1);
        assert_eq!(
            (
                ranges_after[0].start_vp,
                ranges_after[0].end_vp,
                ranges_after[0].hidden_lines,
            ),
            (10, 15, 5)
        );

        let badges_after = build_badges(&blocks, &folds, 0, 24, true, true);
        assert_eq!(badges_after.len(), 3);
        assert_eq!(badges_after[0].vp_row, 2);
        assert!(!badges_after[0].folded);
        assert_eq!(badges_after[1].vp_row, 9);
        assert!(badges_after[1].folded);

        // Selecting an already-unfolded block returns false (no redundant redraw)
        // and still preserves unrelated folded blocks.
        assert!(!unfold_on_output_selection(&mut folds, 10, sel_10));
        assert!(folds.is_folded(20));
    }

    #[test]
    fn badges_skip_running_and_offscreen_blocks_and_respect_scroll_sign() {
        let mut blocks = VecDeque::new();
        // Finished, in view at display_offset = 0.
        blocks.push_back(block(1, 2, Some(3), Some(6), Some(0)));
        // Still running (no end row) → no badge.
        blocks.push_back(block(2, 8, Some(9), None, None));
        // Finished in scrollback (negative Line) → hidden at offset 0, visible at offset 6.
        blocks.push_back(block(3, -5, Some(-4), Some(-1), Some(1)));
        let folds = FoldState::default();
        let badges = build_badges(&blocks, &folds, 0, 24, true, true);
        assert_eq!(
            badges.len(),
            1,
            "only the in-view finished block gets a badge at offset 0"
        );
        assert_eq!(badges[0].vp_row, 2);
        assert!(badges[0].foldable);

        // Scrolling UP 6 lines (`display_offset = 6`) brings row -5 to vp_row = 1
        // and moves row 2 down to vp_row = 8.
        let scrolled = build_badges(&blocks, &folds, 6, 24, true, true);
        assert_eq!(scrolled.len(), 2);
        assert_eq!(scrolled[0].vp_row, 8);
        assert_eq!(scrolled[1].vp_row, 1);
    }

    #[test]
    fn badges_fold_only_mode_emits_caret_without_exit_badge() {
        let mut blocks = VecDeque::new();
        // Foldable block (has output lines 3..6).
        blocks.push_back(block(10, 2, Some(3), Some(6), Some(1)));
        // No-output block (output_row == end_row == 7) → not foldable.
        blocks.push_back(block(11, 6, Some(7), Some(7), Some(0)));
        let mut folds = FoldState::default();
        folds.toggle(10);

        let badges = build_badges(&blocks, &folds, 0, 24, false, true);
        assert_eq!(badges.len(), 1);
        assert_eq!(badges[0].vp_row, 2);
        assert!(badges[0].text.is_empty(), "must not leak exit badge text");
        assert!(badges[0].foldable);
        assert!(badges[0].folded);
    }

    #[test]
    fn badge_text_marks_success_and_failure() {
        let mut blocks = VecDeque::new();
        let mut ok = block(1, 0, Some(1), Some(3), Some(0));
        ok.started_at = Some(Instant::now() - Duration::from_millis(1500));
        ok.ended_at = Some(Instant::now());
        let mut bad = block(2, 4, Some(5), Some(7), Some(2));
        bad.started_at = Some(Instant::now() - Duration::from_millis(1500));
        bad.ended_at = Some(Instant::now());
        blocks.push_back(ok);
        blocks.push_back(bad);
        let folds = FoldState::default();
        let badges = build_badges(&blocks, &folds, 0, 24, true, true);
        assert!(badges[0].text.starts_with('\u{2713}'), "success uses ✓");
        assert!(badges[1].text.starts_with('\u{2717}'), "failure uses ✗");
        assert!(badges[1].text.contains('2'), "failure shows the exit code");
    }

    #[test]
    fn fold_ranges_cover_output_body() {
        let mut blocks = VecDeque::new();
        // prompt 2, output 3, end 8 → hides rows 3..8 (5 lines), keeping prompt 2 and D-row 8 visible.
        blocks.push_back(block(42, 2, Some(3), Some(8), Some(0)));
        let mut folds = FoldState::default();
        folds.toggle(42);
        let ranges = build_fold_ranges(&blocks, &folds, 0, 24);
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].start_vp, 3);
        assert_eq!(ranges[0].end_vp, 8);
        assert_eq!(ranges[0].hidden_lines, 5);
    }

    #[test]
    fn fold_ranges_empty_when_nothing_folded() {
        let mut blocks = VecDeque::new();
        blocks.push_back(block(1, 2, Some(3), Some(8), Some(0)));
        let folds = FoldState::default();
        assert!(build_fold_ranges(&blocks, &folds, 0, 24).is_empty());
    }

    #[test]
    fn chrome_bands_span_finished_blocks_without_overlapping_next_prompt() {
        let mut blocks = VecDeque::new();
        // Adjacent zsh-style blocks where `D` and the next `A` share the same row:
        // cmd1: prompt 2, output 3, end 8 → [2, 8)
        // cmd2 (no output): prompt 8, output 9, end 9 → [8, 9) (1-row card)
        // cmd3: prompt 9, output 10, end 13 → [9, 13)
        blocks.push_back(block(1, 2, Some(3), Some(8), Some(0)));
        blocks.push_back(block(2, 8, Some(9), Some(9), Some(0)));
        blocks.push_back(block(3, 9, Some(10), Some(13), Some(2)));
        let bands = build_chrome_bands(&blocks, 0, 24);
        assert_eq!(bands.len(), 3);
        assert_eq!((bands[0].start_vp, bands[0].end_vp), (2, 8));
        assert_eq!((bands[1].start_vp, bands[1].end_vp), (8, 9));
        assert_eq!((bands[2].start_vp, bands[2].end_vp), (9, 13));
        assert_eq!(bands[0].accent, color::success());
        assert_eq!(bands[2].accent, color::danger());
    }

    #[test]
    fn chrome_bands_skip_running_blocks_and_use_failure_accent() {
        let mut blocks = VecDeque::new();
        // Still running (no end row) → no band.
        blocks.push_back(block(1, 0, Some(1), None, None));
        // Finished with a non-zero exit → failure accent.
        blocks.push_back(block(2, 2, Some(3), Some(5), Some(1)));
        let bands = build_chrome_bands(&blocks, 0, 24);
        assert_eq!(bands.len(), 1, "the running block gets no band");
        assert_eq!(bands[0].accent, color::danger());
    }

    #[test]
    fn chrome_bands_clamp_to_viewport() {
        let mut blocks = VecDeque::new();
        // Block in scrollback spans [-10, -2); with display_offset = 5,
        // vp = line + 5 puts it at [-5, 3) → clamped to [0, 3).
        blocks.push_back(block(1, -10, Some(-9), Some(-2), Some(0)));
        let bands = build_chrome_bands(&blocks, 5, 24);
        assert_eq!(bands.len(), 1);
        assert_eq!(bands[0].start_vp, 0, "clamped at the top of the viewport");
        assert_eq!(bands[0].end_vp, 3);

        // A block extending past the bottom of a short viewport clamps there too.
        let mut blocks_bottom = VecDeque::new();
        blocks_bottom.push_back(block(2, 20, Some(21), Some(30), Some(0)));
        let bands_bottom = build_chrome_bands(&blocks_bottom, 0, 24);
        assert_eq!(bands_bottom.len(), 1);
        assert_eq!(bands_bottom[0].start_vp, 20);
        assert_eq!(
            bands_bottom[0].end_vp, 24,
            "clamped at the bottom (rows=24)"
        );
    }

    #[test]
    fn block_at_abs_row_finds_containing_finished_block() {
        let mut blocks = VecDeque::new();
        blocks.push_back(block(10, 2, Some(3), Some(8), Some(0)));
        // No-output finished block on row 8 (not selectable).
        blocks.push_back(block(11, 8, Some(9), Some(9), Some(0)));
        // Still-running block starting on row 10.
        blocks.push_back(block(12, 10, Some(11), None, None));
        // Inside the first block's half-open chrome range [2, 8).
        assert_eq!(block_at_abs_row(&blocks, 2), Some(10));
        assert_eq!(block_at_abs_row(&blocks, 5), Some(10));
        assert_eq!(block_at_abs_row(&blocks, 7), Some(10));
        // Row 8 is the next prompt's D/A row (no output) → excluded from block 10.
        assert_eq!(block_at_abs_row(&blocks, 8), None);
        // Inside the still-running block's rows: not finished, so no match.
        assert_eq!(block_at_abs_row(&blocks, 11), None);
    }

    #[test]
    fn output_selection_points_covers_output_body() {
        // prompt 2, output 3, end 8, 40-col grid → selects rows 3..=7 (excluding prompt 2 and next prompt 8).
        let (start, end) = output_selection_points(2, 3, 8, 40, -100, 23).expect("some range");
        assert_eq!(start, Point::new(Line(3), Column(0)));
        assert_eq!(end, Point::new(Line(7), Column(39)));
    }

    #[test]
    fn output_selection_points_uses_grid_lines_and_clamps_to_history() {
        // Block in scrollback: prompt -10, output -9, end -5 → Lines -9..=-6 directly
        // (no display_offset subtraction needed because CommandBlock stores grid Lines).
        let (start, end) = output_selection_points(-10, -9, -5, 40, -25, 23).expect("some range");
        assert_eq!(start, Point::new(Line(-9), Column(0)));
        assert_eq!(end, Point::new(Line(-6), Column(39)));

        // Partial eviction at the top of history clamps start to `oldest_line`.
        let (start, end) = output_selection_points(-30, -29, -22, 40, -25, 23).expect("clamped");
        assert_eq!(start, Point::new(Line(-25), Column(0)));
        assert_eq!(end, Point::new(Line(-23), Column(39)));
    }

    #[test]
    fn output_selection_points_rejects_empty_or_zero_width() {
        // Empty output (command produced nothing between output_row and end_row).
        assert!(output_selection_points(4, 5, 5, 40, -100, 23).is_none());
        assert!(output_selection_points(5, 6, 5, 40, -100, 23).is_none());
        // Zero columns (no live grid) is never selectable.
        assert!(output_selection_points(2, 3, 8, 0, -100, 23).is_none());
        // Entirely above retained history.
        assert!(output_selection_points(-30, -29, -25, 40, -25, 23).is_none());
    }

    #[test]
    fn can_toggle_command_fold_blocks_splits_alt_screen_and_disabled_modes() {
        // Split tabs ALWAYS disallow ToggleFold.
        assert!(!can_toggle_command_fold(
            CommandBlocksMode::Cards,
            true,
            true,
            false,
            true
        ));
        assert!(!can_toggle_command_fold(
            CommandBlocksMode::Badges,
            false,
            true,
            false,
            true
        ));
        // Single-pane primary with folding enabled (with or without badges) allows it.
        assert!(can_toggle_command_fold(
            CommandBlocksMode::Badges,
            false,
            true,
            false,
            false
        ));
        assert!(can_toggle_command_fold(
            CommandBlocksMode::Cards,
            true,
            true,
            false,
            false
        ));
        // Alt-screen, Off mode, or command_fold=false disallow it.
        assert!(!can_toggle_command_fold(
            CommandBlocksMode::Cards,
            true,
            true,
            true,
            false
        ));
        assert!(!can_toggle_command_fold(
            CommandBlocksMode::Off,
            true,
            true,
            false,
            false
        ));
        assert!(!can_toggle_command_fold(
            CommandBlocksMode::Badges,
            true,
            false,
            false,
            false
        ));
    }

    #[test]
    fn gutter_click_viewport_row_enforces_horizontal_and_vertical_grid_bounds() {
        // pad_l=12, pad_t=8, tab_bar=32 => grid_top=40, 10 rows * 20px => grid_bottom=240.
        assert_eq!(
            gutter_click_viewport_row(4.0, 40.0, 12.0, 8.0, 32.0, 20.0, 10),
            Some(0)
        );
        assert_eq!(
            gutter_click_viewport_row(11.9, 239.9, 12.0, 8.0, 32.0, 20.0, 10),
            Some(9)
        );
        // Reject tab strip, top padding, bottom padding / status bar.
        assert_eq!(
            gutter_click_viewport_row(4.0, 10.0, 12.0, 8.0, 32.0, 20.0, 10),
            None
        );
        assert_eq!(
            gutter_click_viewport_row(4.0, 39.99, 12.0, 8.0, 32.0, 20.0, 10),
            None
        );
        assert_eq!(
            gutter_click_viewport_row(4.0, 240.0, 12.0, 8.0, 32.0, 20.0, 10),
            None
        );
        // Reject negative x, grid interior, zero/degenerate geometry, and non-finite inputs.
        assert_eq!(
            gutter_click_viewport_row(-0.1, 100.0, 12.0, 8.0, 32.0, 20.0, 10),
            None
        );
        assert_eq!(
            gutter_click_viewport_row(12.0, 100.0, 12.0, 8.0, 32.0, 20.0, 10),
            None
        );
        assert_eq!(
            gutter_click_viewport_row(4.0, 100.0, 12.0, 8.0, 32.0, 20.0, 0),
            None
        );
        assert_eq!(
            gutter_click_viewport_row(f64::NAN, 100.0, 12.0, 8.0, 32.0, 20.0, 10),
            None
        );
    }

    #[test]
    fn plan_prompt_row_render_handles_badgeless_and_badged_carets() {
        // Badgeless + foldable + wide gutter → left caret, no right text.
        assert_eq!(
            plan_prompt_row_render("", true, false, FoldCaretPlacement::LeftGutter { x: 2.0 }),
            PromptRowRender {
                gutter_caret: Some((2.0, '\u{25BE}')),
                right_text: None,
                use_dim_color_for_right: false,
            }
        );
        // Badgeless + foldable + narrow gutter → standalone dim caret on right.
        assert_eq!(
            plan_prompt_row_render("", true, true, FoldCaretPlacement::InlineWithBadge),
            PromptRowRender {
                gutter_caret: None,
                right_text: Some("\u{25B8}".to_string()),
                use_dim_color_for_right: true,
            }
        );
        // Badged + foldable + narrow gutter → prefixed caret + badge in status color.
        assert_eq!(
            plan_prompt_row_render("✓ 1.2s", true, false, FoldCaretPlacement::InlineWithBadge),
            PromptRowRender {
                gutter_caret: None,
                right_text: Some("\u{25BE} ✓ 1.2s".to_string()),
                use_dim_color_for_right: false,
            }
        );
        // Not foldable + badged → badge only.
        assert_eq!(
            plan_prompt_row_render("✓", false, false, FoldCaretPlacement::LeftGutter { x: 2.0 }),
            PromptRowRender {
                gutter_caret: None,
                right_text: Some("✓".to_string()),
                use_dim_color_for_right: false,
            }
        );
    }

    #[test]
    fn fold_caret_never_collides_with_column_zero() {
        // Narrow/default padding (< cell_w) must move caret inline to the badge.
        assert_eq!(
            fold_caret_placement(0.0, 10.0),
            FoldCaretPlacement::InlineWithBadge
        );
        assert_eq!(
            fold_caret_placement(4.0, 10.0),
            FoldCaretPlacement::InlineWithBadge
        );
        assert_eq!(
            fold_caret_placement(9.9, 10.0),
            FoldCaretPlacement::InlineWithBadge
        );
        // Fractional HiDPI padding just above cell_w must floor x so x + cell_w <= pad_left.floor().
        assert_eq!(
            fold_caret_placement(10.0, 10.0),
            FoldCaretPlacement::LeftGutter { x: 0.0 }
        );
        assert_eq!(
            fold_caret_placement(10.4, 10.0),
            FoldCaretPlacement::LeftGutter { x: 0.0 }
        );
        assert_eq!(
            fold_caret_placement(10.6, 10.0),
            FoldCaretPlacement::LeftGutter { x: 0.0 }
        );
        assert_eq!(
            fold_caret_placement(16.0, 10.0),
            FoldCaretPlacement::LeftGutter { x: 6.0 }
        );
        // Degenerate zero cell width never places in gutter.
        assert_eq!(
            fold_caret_placement(16.0, 0.0),
            FoldCaretPlacement::InlineWithBadge
        );
    }

    #[test]
    fn left_rail_and_caret_with_rail_never_overlap() {
        assert_eq!(command_block_left_rail_span(0.0, 10.0), None);
        assert_eq!(command_block_left_rail_span(0.9, 10.0), None);
        assert_eq!(command_block_left_rail_span(10.0, 0.0), None);

        let (rx, rw) = command_block_left_rail_span(1.5, 10.0).expect("narrow rail");
        assert_eq!((rx, rw), (0.0, 1.0));

        // Cards mode reserves rail width + 2 px gap so the caret never overlaps the rail.
        let (rx, rw) = command_block_left_rail_span(16.0, 10.0).expect("cards rail");
        assert_eq!((rx, rw), (13.5, 2.5));
        assert_eq!(
            fold_caret_placement_with_rail(16.0, 10.0, rw + 2.0),
            FoldCaretPlacement::LeftGutter { x: 1.0 }
        );
        // When rail reservation leaves less than one cell, caret moves inline.
        assert_eq!(
            fold_caret_placement_with_rail(14.0, 10.0, rw + 2.0),
            FoldCaretPlacement::InlineWithBadge
        );
    }

    #[test]
    fn badge_x_clamps_to_surface_without_crossing_pad_left() {
        // Normal wide surface: right-aligned inside grid_w with half-cell inset.
        let bx = command_block_badge_x(10.0, 800.0, 820.0, 60.0, 10.0);
        assert_eq!(bx, 745.0);
        assert!(bx >= 10.0 && bx + 60.0 <= 820.0);

        // Surface narrower than pad_left + badge_w: never crosses left of pad_left.
        let narrow = command_block_badge_x(12.0, 40.0, 50.0, 60.0, 10.0);
        assert_eq!(narrow, 12.0);
    }

    #[test]
    fn sync_fold_owner_resets_on_tab_pane_or_generation_change() {
        let mut folds = FoldState::default();
        let mut owner = (1, 0x1000, 0);
        folds.toggle(5);

        // Same owner: preserves folds.
        assert!(!sync_fold_owner(&mut folds, &mut owner, (1, 0x1000, 0)));
        assert!(folds.is_folded(5));

        // Generation bump (e.g. primary-screen clear): resets folds.
        assert!(sync_fold_owner(&mut folds, &mut owner, (1, 0x1000, 1)));
        assert!(!folds.any());
        assert_eq!(owner, (1, 0x1000, 1));

        // Tab or pane switch: resets folds.
        folds.toggle(9);
        assert!(sync_fold_owner(&mut folds, &mut owner, (2, 0x2000, 1)));
        assert!(!folds.any());
        assert_eq!(owner, (2, 0x2000, 1));
    }

    #[test]
    fn apply_command_blocks_reload_tracks_changes_and_clears_folds() {
        let mut cfg = crate::config::parse_settings_str("")
            .expect("defaults")
            .config;
        let mut folds = FoldState::default();

        // Identical values are a no-op.
        let cur_blocks = cfg.command_blocks;
        let cur_badges = cfg.command_badges;
        let cur_fold = cfg.command_fold;
        assert!(!apply_command_blocks_reload(
            &mut cfg, &mut folds, cur_blocks, cur_badges, cur_fold,
        ));

        // Enable badges, cards, and folding.
        assert!(apply_command_blocks_reload(
            &mut cfg,
            &mut folds,
            CommandBlocksMode::Cards,
            true,
            true,
        ));
        assert_eq!(cfg.command_blocks, CommandBlocksMode::Cards);
        assert!(cfg.command_badges);
        assert!(cfg.command_fold);

        // Disabling command_fold returns true even when no block is currently folded.
        assert!(apply_command_blocks_reload(
            &mut cfg,
            &mut folds,
            CommandBlocksMode::Cards,
            true,
            false,
        ));
        assert!(!cfg.command_fold);

        // Re-enable, fold a block, then disable via command_blocks = off -> clears folds.
        assert!(apply_command_blocks_reload(
            &mut cfg,
            &mut folds,
            CommandBlocksMode::Cards,
            true,
            true,
        ));
        folds.toggle(7);
        assert!(folds.any());
        assert!(apply_command_blocks_reload(
            &mut cfg,
            &mut folds,
            CommandBlocksMode::Off,
            true,
            true,
        ));
        assert!(!folds.any());

        // Fold again and disable command_fold -> clears folds.
        assert!(apply_command_blocks_reload(
            &mut cfg,
            &mut folds,
            CommandBlocksMode::Badges,
            true,
            true,
        ));
        folds.toggle(3);
        assert!(apply_command_blocks_reload(
            &mut cfg,
            &mut folds,
            CommandBlocksMode::Badges,
            true,
            false,
        ));
        assert!(!folds.any());
    }

    fn rgb_to_rgba(rgb: alacritty_terminal::vte::ansi::Rgb) -> [f32; 4] {
        [
            rgb.r as f32 / 255.0,
            rgb.g as f32 / 255.0,
            rgb.b as f32 / 255.0,
            1.0,
        ]
    }

    /// Exact premultiplied Porter-Duff source-over compositing matching
    /// `Renderer::push_overlay_px` / `push_overlay_rrect_px` on the UNORM surface.
    fn composite_over(src: [f32; 4], dst: [f32; 4]) -> [f32; 4] {
        let a = src[3].clamp(0.0, 1.0);
        let inv = 1.0 - a;
        [
            src[0] * a + dst[0] * inv,
            src[1] * a + dst[1] * inv,
            src[2] * a + dst[2] * inv,
            a + dst[3] * inv,
        ]
    }

    fn max_rgb_delta_255(a: [f32; 4], b: [f32; 4]) -> f32 {
        (a[0] - b[0])
            .abs()
            .max((a[1] - b[1]).abs())
            .max((a[2] - b[2]).abs())
            * 255.0
    }

    const REPRESENTATIVE_THEMES: &[&str] = &[
        "tokyo-night",
        "catppuccin-mocha",
        "ayu-dark",
        "nord",
        "dracula",
        "one-light",
        "github-light",
        "rose-pine-dawn",
        "catppuccin-latte",
        "gruvbox-light",
    ];

    const AAA_REPRESENTATIVE_THEMES: &[&str] = &[
        "tokyo-night",
        "catppuccin-mocha",
        "ayu-dark",
        "nord",
        "dracula",
        "one-light",
        "github-light",
        "gruvbox-light",
    ];

    #[test]
    fn cards_visual_palette_surface_separation_and_live_text_contrast_across_themes() {
        for &name in REPRESENTATIVE_THEMES {
            let theme = crate::color::theme_by_name(name)
                .unwrap_or_else(|| panic!("missing built-in theme {name}"));
            let bg = rgb_to_rgba(theme.bg());
            let fg = rgb_to_rgba(theme.fg());
            let palette = cards_visual_palette(bg, fg);

            // 1) Calm, restrained card surface separation over bg (never invisible
            //    white-on-white clipping, never heavy/busy).
            let card_surf = composite_over(palette.card_fill, bg);
            let card_bg_contrast = wcag_contrast_ratio(card_surf, bg);
            let card_bg_delta = max_rgb_delta_255(card_surf, bg);
            assert!(
                (1.07..=1.35).contains(&card_bg_contrast),
                "{name}: card/bg contrast {card_bg_contrast:.3} outside [1.07, 1.35]"
            );
            assert!(
                card_bg_delta >= 8.0,
                "{name}: card/bg max RGB delta {card_bg_delta:.1}/255 must clearly beat legacy <=3"
            );

            // 2) Live default fg text over card_fill suffers 0% brightness/hue drift
            //    and maintains strong WCAG contrast (>= 4.5 AA, >= 7.0 AAA on high-contrast
            //    themes) while preserving >= 93.5% of cursor / ANSI chroma.
            let fg_on_card = composite_over(palette.card_fill, fg);
            let fg_drift = max_rgb_delta_255(fg_on_card, fg);
            assert!(
                fg_drift < 1e-3,
                "{name}: default fg drifted by {fg_drift:.6}/255 under card_fill"
            );
            assert!(
                1.0 - palette.card_fill[3] >= 0.935 - 1e-6,
                "{name}: card_fill alpha {:.3} drops ANSI/cursor preservation below 93.5%",
                palette.card_fill[3]
            );
            let fg_card_contrast = wcag_contrast_ratio(fg_on_card, card_surf);
            assert!(
                fg_card_contrast >= 4.5,
                "{name}: fg/card contrast {fg_card_contrast:.2} < 4.5"
            );
            if AAA_REPRESENTATIVE_THEMES.contains(&name) {
                assert!(
                    fg_card_contrast >= 7.0,
                    "{name}: fg/card contrast {fg_card_contrast:.2} < 7.0 (WCAG AAA)"
                );
            }
        }

        // Low-contrast Solarized dark & light themes: preserve clean surface separation
        // without clipping and retain the vast majority of the theme's own fg/bg contrast.
        for name in ["solarized-dark", "solarized-light"] {
            let theme = crate::color::theme_by_name(name)
                .unwrap_or_else(|| panic!("missing built-in theme {name}"));
            let bg = rgb_to_rgba(theme.bg());
            let fg = rgb_to_rgba(theme.fg());
            let palette = cards_visual_palette(bg, fg);
            let card_surf = composite_over(palette.card_fill, bg);
            let fg_on_card = composite_over(palette.card_fill, fg);
            let raw_contrast = wcag_contrast_ratio(fg, bg);
            let card_bg_contrast = wcag_contrast_ratio(card_surf, bg);
            let fg_card_contrast = wcag_contrast_ratio(fg_on_card, card_surf);
            assert!(
                (1.05..=1.35).contains(&card_bg_contrast),
                "{name}: card/bg contrast {card_bg_contrast:.3} outside [1.05, 1.35]"
            );
            assert!(max_rgb_delta_255(card_surf, bg) >= 8.0);
            assert!(max_rgb_delta_255(fg_on_card, fg) < 1e-3);
            assert!(
                fg_card_contrast >= raw_contrast * 0.85,
                "{name}: fg/card {fg_card_contrast:.2} dropped too far below raw {raw_contrast:.2}"
            );
        }

        // Universal invariants across all 60 built-in themes.
        for entry in crate::color::BUILTIN_THEMES {
            let bg = rgb_to_rgba(entry.theme.bg());
            let fg = rgb_to_rgba(entry.theme.fg());
            assert_eq!(
                color::luma(bg) > 0.5,
                entry.light,
                "{}: luma classification must match registry light flag",
                entry.canonical
            );
            let palette = cards_visual_palette(bg, fg);
            let card_surf = composite_over(palette.card_fill, bg);
            let fg_on_card = composite_over(palette.card_fill, fg);
            assert!(
                max_rgb_delta_255(card_surf, bg) >= 8.0,
                "{}: card surface must stay clearly visible against bg",
                entry.canonical
            );
            assert!(
                wcag_contrast_ratio(card_surf, bg) <= 1.35,
                "{}: card surface contrast must remain restrained",
                entry.canonical
            );
            assert!(max_rgb_delta_255(fg_on_card, fg) < 1e-3);
        }
    }

    #[test]
    fn cards_visual_palette_fold_summary_and_body_opaque_zero_bleed() {
        for &name in REPRESENTATIVE_THEMES {
            let theme = crate::color::theme_by_name(name)
                .unwrap_or_else(|| panic!("missing built-in theme {name}"));
            let bg = rgb_to_rgba(theme.bg());
            let fg = rgb_to_rgba(theme.fg());
            let palette = cards_visual_palette(bg, fg);
            let card_surf = composite_over(palette.card_fill, bg);

            // Opaque fold summary bar -> exact 0.0 bleed-through of underlying row-0 text.
            assert_eq!(palette.fold_summary_bg[3], 1.0);
            let summary_over_bg = composite_over(palette.fold_summary_bg, bg);
            let summary_over_fg = composite_over(palette.fold_summary_bg, fg);
            let summary_over_card_fg = composite_over(
                palette.fold_summary_bg,
                composite_over(palette.card_fill, fg),
            );
            assert_eq!(
                max_rgb_delta_255(summary_over_bg, summary_over_fg),
                0.0,
                "{name}: hidden row-0 text must not bleed through opaque fold summary bar"
            );
            assert_eq!(
                max_rgb_delta_255(summary_over_bg, summary_over_card_fg),
                0.0
            );

            // Distinct elevation above both raw bg and expanded Cards.
            let sum_bg_contrast = wcag_contrast_ratio(summary_over_bg, bg);
            let sum_card_contrast = wcag_contrast_ratio(summary_over_bg, card_surf);
            assert!(
                sum_bg_contrast >= 1.12,
                "{name}: fold_summary_bg/bg contrast {sum_bg_contrast:.3} < 1.12"
            );
            assert!(
                sum_card_contrast >= 1.04,
                "{name}: fold_summary_bg/card contrast {sum_card_contrast:.3} < 1.04"
            );

            // Readable fold summary label on the opaque bar.
            let summary_fg = composite_over(palette.fold_summary_fg, summary_over_bg);
            let summary_contrast = wcag_contrast_ratio(summary_fg, summary_over_bg);
            assert!(
                summary_contrast >= 4.5,
                "{name}: fold_summary_fg contrast {summary_contrast:.2} < 4.5"
            );

            // Opaque fold body veil -> exact 0.0 bleed-through on remaining hidden rows
            // (`start_vp + 1 .. end_vp`), forming a clean 4-step tonal hierarchy:
            // bg < fold_body_bg < card_fill < fold_summary_bg.
            assert_eq!(palette.fold_body_bg[3], 1.0);
            let body_over_bg = composite_over(palette.fold_body_bg, bg);
            let body_over_fg = composite_over(palette.fold_body_bg, fg);
            let body_over_card_fg =
                composite_over(palette.fold_body_bg, composite_over(palette.card_fill, fg));
            assert_eq!(
                max_rgb_delta_255(body_over_bg, body_over_fg),
                0.0,
                "{name}: hidden body rows must not bleed through opaque fold_body_bg"
            );
            assert_eq!(max_rgb_delta_255(body_over_bg, body_over_card_fg), 0.0);
            let body_bg_contrast = wcag_contrast_ratio(body_over_bg, bg);
            let card_bg_contrast = wcag_contrast_ratio(card_surf, bg);
            assert!(
                body_bg_contrast > 1.0 && body_bg_contrast < card_bg_contrast,
                "{name}: fold_body_bg/bg contrast {body_bg_contrast:.3} must sit between 1.0 and card_fill {card_bg_contrast:.3}"
            );
            assert!(
                max_rgb_delta_255(body_over_bg, bg) >= 4.0,
                "{name}: fold_body_bg must remain visually distinct from bg"
            );
            assert!(
                max_rgb_delta_255(body_over_bg, summary_over_bg) >= 8.0,
                "{name}: fold_body_bg must remain visually distinct from fold_summary_bg"
            );
        }

        // Every one of the 60 built-in themes: opaque summary + opaque body veil,
        // zero glyph bleed-through, and strict 4-step tonal separation.
        for entry in crate::color::BUILTIN_THEMES {
            let bg = rgb_to_rgba(entry.theme.bg());
            let fg = rgb_to_rgba(entry.theme.fg());
            let palette = cards_visual_palette(bg, fg);
            assert_eq!(palette.fold_summary_bg[3], 1.0);
            assert_eq!(
                palette.fold_body_bg[3], 1.0,
                "{}: fold_body_bg must be fully opaque",
                entry.canonical
            );
            let summary_bg = composite_over(palette.fold_summary_bg, bg);
            let summary_over_fg = composite_over(palette.fold_summary_bg, fg);
            assert_eq!(max_rgb_delta_255(summary_bg, summary_over_fg), 0.0);

            let body_over_bg = composite_over(palette.fold_body_bg, bg);
            let body_over_fg = composite_over(palette.fold_body_bg, fg);
            assert_eq!(
                max_rgb_delta_255(body_over_bg, body_over_fg),
                0.0,
                "{}: hidden body glyphs must not bleed through fold_body_bg",
                entry.canonical
            );
            assert!(
                max_rgb_delta_255(palette.fold_body_bg, bg) > 0.0,
                "{}: fold_body_bg must be strictly distinct from bg",
                entry.canonical
            );
            assert!(
                max_rgb_delta_255(palette.fold_body_bg, palette.fold_summary_bg) > 0.0,
                "{}: fold_body_bg must be strictly distinct from fold_summary_bg",
                entry.canonical
            );

            let card_surf = composite_over(palette.card_fill, bg);
            let body_bg_cr = wcag_contrast_ratio(palette.fold_body_bg, bg);
            let card_bg_cr = wcag_contrast_ratio(card_surf, bg);
            let sum_bg_cr = wcag_contrast_ratio(summary_bg, bg);
            assert!(
                body_bg_cr > 1.0 && body_bg_cr < card_bg_cr && card_bg_cr < sum_bg_cr,
                "{}: expected 4-step tonal hierarchy bg < fold_body_bg ({body_bg_cr:.3}) < card ({card_bg_cr:.3}) < fold_summary ({sum_bg_cr:.3})",
                entry.canonical
            );
            let summary_fg = composite_over(palette.fold_summary_fg, summary_bg);
            assert!(
                wcag_contrast_ratio(summary_fg, summary_bg) >= 3.5,
                "{}: fold summary text fell below 3.5:1",
                entry.canonical
            );
        }
    }

    #[test]
    fn ensure_badge_contrast_enforces_wcag_aa_and_preserves_passing_accents() {
        // 1) Already-AA accents stay bit-for-bit unchanged (zero visual drift on
        //    passing dark themes and already-passing light accents).
        for &(name, ansi_idx, label) in &[
            ("tokyo-night", 2_usize, "success"),
            ("tokyo-night", 1, "danger"),
            ("catppuccin-mocha", 2, "success"),
            ("catppuccin-mocha", 1, "danger"),
            ("rose-pine-dawn", 2, "success"),
        ] {
            let theme = crate::color::theme_by_name(name)
                .unwrap_or_else(|| panic!("missing built-in theme {name}"));
            let palette = cards_visual_palette(rgb_to_rgba(theme.bg()), rgb_to_rgba(theme.fg()));
            let accent = rgb_to_rgba(theme.ansi(ansi_idx));
            assert!(
                wcag_contrast_ratio(accent, palette.badge_chip_bg) >= 4.55,
                "{name} {label} expected to pass WCAG AA natively"
            );
            assert_eq!(
                ensure_badge_contrast(accent, palette.badge_chip_bg),
                accent,
                "{name} {label} must remain bit-for-bit unchanged"
            );
        }

        // 2) Light-theme accents that fail AA natively are lifted to >= 4.5:1
        //    while preserving hue dominance and alpha.
        for &(name, ansi_idx, label, dominant_channel) in &[
            ("one-light", 2_usize, "success", 1_usize),
            ("one-light", 1, "danger", 0),
            ("solarized-light", 2, "success", 1),
            ("solarized-light", 1, "danger", 0),
            ("rose-pine-dawn", 1, "danger", 0),
        ] {
            let theme = crate::color::theme_by_name(name)
                .unwrap_or_else(|| panic!("missing built-in theme {name}"));
            let palette = cards_visual_palette(rgb_to_rgba(theme.bg()), rgb_to_rgba(theme.fg()));
            let accent = rgb_to_rgba(theme.ansi(ansi_idx));
            let orig_cr = wcag_contrast_ratio(accent, palette.badge_chip_bg);
            assert!(
                orig_cr < 4.5,
                "{name} {label} expected to start below 4.5:1, got {orig_cr:.2}"
            );
            let adjusted = ensure_badge_contrast(accent, palette.badge_chip_bg);
            let new_cr = wcag_contrast_ratio(adjusted, palette.badge_chip_bg);
            assert!(
                new_cr >= 4.5,
                "{name} {label} adjusted contrast {new_cr:.2} < 4.5"
            );
            assert_eq!(adjusted[3], accent[3]);
            for (ch, &val) in adjusted[..3].iter().enumerate() {
                if ch != dominant_channel {
                    assert!(
                        adjusted[dominant_channel] > val,
                        "{name} {label}: dominant channel {dominant_channel} lost hue dominance in {adjusted:?}"
                    );
                }
            }
        }

        // 3) Universal WCAG AA guarantee across all 60 built-in themes for both
        //    `color::success()` (ANSI 2) and `color::danger()` (ANSI 1), including
        //    after compositing `badge_chip_bg` over `card_fill` and 8-bit UNORM
        //    quantization.
        let quantize_u8 = |c: [f32; 4]| -> [f32; 4] {
            [
                (c[0] * 255.0).round() / 255.0,
                (c[1] * 255.0).round() / 255.0,
                (c[2] * 255.0).round() / 255.0,
                c[3],
            ]
        };
        for entry in crate::color::BUILTIN_THEMES {
            let bg = rgb_to_rgba(entry.theme.bg());
            let fg = rgb_to_rgba(entry.theme.fg());
            let palette = cards_visual_palette(bg, fg);
            let card_surf = composite_over(palette.card_fill, bg);
            let chip_over_card = composite_over(palette.badge_chip_bg, card_surf);
            for (label, ansi_idx) in [("success", 2_usize), ("danger", 1)] {
                let accent = rgb_to_rgba(entry.theme.ansi(ansi_idx));
                let adjusted = ensure_badge_contrast(accent, palette.badge_chip_bg);
                assert_eq!(adjusted[3], accent[3]);
                let cr_chip = wcag_contrast_ratio(adjusted, palette.badge_chip_bg);
                let cr_comp = wcag_contrast_ratio(adjusted, chip_over_card);
                let cr_u8 =
                    wcag_contrast_ratio(quantize_u8(adjusted), quantize_u8(palette.badge_chip_bg));
                assert!(
                    cr_chip >= 4.5 && cr_comp >= 4.5 && cr_u8 >= 4.5,
                    "{} {label}: WCAG AA contrast failed (chip={cr_chip:.2}, over_card={cr_comp:.2}, u8={cr_u8:.2})",
                    entry.canonical
                );
                for (i, (&ai, &bi)) in accent[..3].iter().zip(&adjusted[..3]).enumerate() {
                    for (j, (&aj, &bj)) in accent[..3].iter().zip(&adjusted[..3]).enumerate() {
                        if ai > aj {
                            assert!(
                                bi > bj,
                                "{} {label}: channel ordering {i} > {j} lost ({accent:?} -> {adjusted:?})",
                                entry.canonical
                            );
                        }
                    }
                }
            }
        }

        // 4) Non-finite inputs degrade safely to finite fallbacks, and extreme
        //    synthetic low-contrast pairs still reach WCAG AA >= 4.5:1.
        let dark_chip = [0.08, 0.09, 0.12, 0.94];
        let light_chip = [0.92, 0.92, 0.94, 0.94];
        for bad_accent in [
            [f32::NAN, 0.5, 0.5, 1.0],
            [0.5, f32::INFINITY, 0.5, 1.0],
            [0.5, 0.5, 0.5, f32::NEG_INFINITY],
        ] {
            for chip in [dark_chip, light_chip] {
                let fallback = ensure_badge_contrast(bad_accent, chip);
                assert!(
                    fallback.iter().all(|c| c.is_finite()),
                    "non-finite accent produced non-finite fallback: {fallback:?}"
                );
                assert!(
                    wcag_contrast_ratio(fallback, chip) >= 4.5,
                    "fallback {fallback:?} failed WCAG AA on chip {chip:?}"
                );
            }
        }
        let bad_both = [f32::NAN, 1.5, -0.5, f32::INFINITY];
        for bad_chip in [
            [f32::NAN, 0.2, 0.2, 1.0],
            [0.2, f32::INFINITY, 0.2, 1.0],
            [0.2, 0.2, f32::NEG_INFINITY, 1.0],
        ] {
            let safe = ensure_badge_contrast([0.3, 0.7, 0.4, 1.0], bad_chip);
            assert!(
                safe.iter()
                    .all(|c| c.is_finite() && (0.0..=1.0).contains(c)),
                "non-finite chip_bg produced unsafe output: {safe:?}"
            );
            assert_eq!(safe, [0.3, 0.7, 0.4, 1.0]);
            let sanitized = ensure_badge_contrast(bad_both, bad_chip);
            assert_eq!(sanitized, [1.0, 1.0, 0.0, 1.0]);
        }
        for (accent, chip) in [
            ([0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 1.0]),
            ([1.0, 1.0, 1.0, 1.0], [1.0, 1.0, 1.0, 1.0]),
            ([0.46, 0.46, 0.46, 1.0], [0.46, 0.46, 0.46, 1.0]),
        ] {
            let adjusted = ensure_badge_contrast(accent, chip);
            assert!(adjusted.iter().all(|c| c.is_finite()));
            assert_eq!(adjusted[3], accent[3]);
            assert!(
                wcag_contrast_ratio(adjusted, chip) >= 4.5,
                "extreme pair ({accent:?}, {chip:?}) -> {adjusted:?} failed WCAG AA"
            );
        }
    }

    #[test]
    fn cards_visual_palette_caret_contrast_and_badge_chip_bounds() {
        for &name in REPRESENTATIVE_THEMES {
            let theme = crate::color::theme_by_name(name)
                .unwrap_or_else(|| panic!("missing built-in theme {name}"));
            let bg = rgb_to_rgba(theme.bg());
            let fg = rgb_to_rgba(theme.fg());
            let palette = cards_visual_palette(bg, fg);
            let card_surf = composite_over(palette.card_fill, bg);
            let chip_surf = composite_over(palette.badge_chip_bg, card_surf);

            assert!(palette.caret_folded_fg[3] >= palette.caret_fg[3]);
            for (label, surf) in [("bg", bg), ("badge_chip_bg", chip_surf)] {
                let expanded = composite_over(palette.caret_fg, surf);
                let folded = composite_over(palette.caret_folded_fg, surf);
                assert!(
                    wcag_contrast_ratio(expanded, surf) >= 4.5,
                    "{name}: expanded caret over {label} contrast {:.2} < 4.5",
                    wcag_contrast_ratio(expanded, surf)
                );
                assert!(
                    wcag_contrast_ratio(folded, surf) >= 4.5,
                    "{name}: folded caret over {label} contrast {:.2} < 4.5",
                    wcag_contrast_ratio(folded, surf)
                );
            }
        }

        // Chip geometry across badged ("▾ ✓ 820ms") and badgeless ("▸") prompt rows,
        // fractional HiDPI paddings, and wide/tight/ultra-narrow surfaces.
        let paddings = [0.0_f32, 1.5, 4.0, 9.9, 10.4, 12.0, 16.0, 24.0];
        let cell_dims = [(8.0_f32, 16.0_f32), (10.0, 20.0), (11.5, 23.0)];
        let labels = ["\u{25BE} \u{2713} 820ms", "\u{25B8}"];

        for &pad_left in &paddings {
            for &(cell_w, cell_h) in &cell_dims {
                let y = 40.0 + cell_h;
                for label in labels {
                    let text_w = label.chars().count() as f32 * cell_w;
                    let surfaces = [
                        (80.0 * cell_w, pad_left + 80.0 * cell_w + pad_left),
                        (20.0 * cell_w, pad_left + 20.0 * cell_w),
                        (4.0 * cell_w, pad_left + 30.0),
                    ];
                    for (grid_w, surface_w) in surfaces {
                        let bx = command_block_badge_x(pad_left, grid_w, surface_w, text_w, cell_w);
                        let (cx, cy, cw_chip, ch_chip) = command_block_badge_chip_rect(
                            bx, y, text_w, cell_w, cell_h, pad_left, surface_w,
                        );
                        assert!(
                            cx >= pad_left,
                            "chip x ({cx}) crossed left of pad_left ({pad_left}) for {label:?}"
                        );
                        assert!(
                            cx + cw_chip <= surface_w + 1e-4,
                            "chip right ({}) exceeded surface_w ({surface_w}) for {label:?}",
                            cx + cw_chip
                        );
                        assert!(cy >= y && cy + ch_chip <= y + cell_h && ch_chip > 0.0);
                        if surface_w >= pad_left + text_w {
                            assert!(
                                cx <= bx + 1e-4 && cx + cw_chip >= bx + text_w - 1e-4,
                                "chip [{cx}, {}] failed to enclose text [{bx}, {}] for {label:?}",
                                cx + cw_chip,
                                bx + text_w
                            );
                        }
                    }
                }
            }
        }

        // Degenerate zero-size / inverted / NaN inputs degrade safely to zero-size rects.
        assert_eq!(
            command_block_badge_chip_rect(10.0, 40.0, 0.0, 10.0, 20.0, 10.0, 400.0).2,
            0.0
        );
        assert_eq!(
            command_block_badge_chip_rect(10.0, 40.0, 40.0, 10.0, 20.0, 20.0, 10.0).2,
            0.0
        );
        assert_eq!(
            command_block_badge_chip_rect(f32::NAN, 40.0, 40.0, 10.0, 20.0, 10.0, 400.0),
            (0.0, 0.0, 0.0, 0.0)
        );
    }
}
