//! Single-pane render path.

use super::*;

/// Whether Power Mode's screen shake requires forcing a full grid rebuild this
/// frame: every frame it's actively displacing the grid origin (`shaking`),
/// plus exactly the one settle frame where it just stopped (`was_shaking &&
/// !shaking`). Without that settle-frame case, the exact frame `shake_offset()`
/// clamps to `(0, 0)` would compute `shaking == false` and skip the forced
/// rebuild, leaving any row not independently re-dirtied that frame baked in
/// at the previous (still-shaking) origin. A pure function of the two latched
/// booleans so it's unit-testable without a full `App`/`Renderer`.
pub(crate) fn shake_forces_full_redraw(shaking: bool, was_shaking: bool) -> bool {
    shaking || was_shaking
}

impl App {
    pub(crate) fn render(&mut self) {
        // Split tabs take the dedicated multi-pane path; a single-pane tab (the
        // common case) falls through to the byte-identical fast path below.
        if self.is_split() {
            self.render_split();
            self.dirty = false;
            if !self.first_frame_done {
                self.first_frame_done = true;
            }
            return;
        }

        // Scrollback minimap: refresh the incrementally-cached downsample in its
        // own brief term-lock scope BEFORE the renderer/pty split below (so the
        // `&mut self.minimap_cache` borrow does not collide with the `&self.pty`
        // borrow the main path holds). Only runs on frames that are already
        // painting and only re-reads the on-screen window (history stays cached),
        // so the 0%-idle invariant is preserved. The strip quads are emitted later
        // (after the status bar) from the cached colours.
        if self.minimap_active() {
            // Take the cache out so its `&mut` borrow does not collide with the
            // `&self.pty` borrow used to reach the term lock; swap it back after.
            let mut cache = std::mem::take(&mut self.minimap_cache);
            // Scrolling does NOT shift cached line indices (scrollback content is
            // stable; only the viewport band moves), so a scroll alone is NOT a
            // full rebuild. Only an explicit full redraw (resize / theme / clear)
            // — plus the dimension check inside `refresh` — triggers one.
            let force = self.force_full_redraw;
            if let Some(pty) = self.pty.as_ref() {
                let term = pty.term.lock();
                let off = term.grid().display_offset() as i32;
                let colors = *term.colors();
                cache.refresh(&term, &colors, off, force);
            }
            self.minimap_cache = cache;
        }

        // The OSC8 hyperlink under the pointer, underlined for affordance.
        // Captured before the renderer borrow.
        let hovered_link = self.hovered_link.clone();
        // Plain-text link spans on the hovered row. Pre-computed here (before
        // the renderer borrow) so the cell loop can do a fast col-range check.
        // Only computed when the pointer is over a cell that has no OSC 8 link
        // but does have a plain-text link (`hovered_link` is set for both cases;
        // `plain_link_at` tells us which kind it is).
        let (hovered_cell_col, hovered_cell_row) = self.mouse_cell;
        let plain_link_spans: Vec<super::selection::PlainLink> = if hovered_link.is_some()
            && hovered_cell_row < self.rows
            && self.pty.as_ref().is_some_and(|p| {
                // Quick check: OSC 8 link → no plain spans needed.
                //
                // IMPORTANT: compute the grid Point BEFORE taking the term lock.
                // `grid_point` itself locks `pty.term` (input.rs); evaluating it
                // inside `grid()[ … ]` would build the `grid()` MutexGuard temporary
                // first and then re-lock the SAME non-reentrant `FairMutex` on this
                // UI thread while the guard is still alive → permanent deadlock
                // ("not responding"). Hoisting `grid_point` drops its guard before
                // the indexing lock is taken (mirrors `cell_hyperlink`).
                let point = self.grid_point(hovered_cell_col, hovered_cell_row);
                p.term.lock().grid()[point].hyperlink().is_none()
            }) {
            self.scan_row_for_links(hovered_cell_row)
        } else {
            Vec::new()
        };
        // Visual-bell overlay: while the flash window is open, tint the whole frame
        // toward the foreground color; otherwise clear it. Computed before the
        // renderer borrow so it can read `self.bell_flash_until`.
        let flash = if self.bell_flash_until.is_some_and(|t| Instant::now() < t) {
            // A soft accent tint rather than a stark white flash — a shell bell
            // (failed tab-completion, pager limits) fires often, so keep it gentle.
            Some(bell::FLASH_COLOR)
        } else {
            None
        };

        // Snapshot tab state + scroll position up-front, under the immutable `&self`
        // borrow, so the tab-bar painter (which holds the live `&mut Renderer`) needs
        // only owned data and never collides with the renderer borrow.
        let (strip_off, strip_hist) = match self.pty.as_ref() {
            Some(pty) => {
                let t = pty.term.lock();
                (t.grid().display_offset() as i32, t.grid().history_size())
            }
            None => (0, 0),
        };
        let tab_snapshot = self.tab_bar_snapshot();
        // Inline tab-rename editor (drawn over its chip after the tab bar). The
        // blinking caret is omitted (static) so it never forces extra repaints.
        // Resolve the chip rect here (under `&self`) so the painter just draws.
        let rename_inputs = self.tab_rename_state().and_then(|(pos, buf, caret, sel)| {
            self.tab_layout()
                .into_iter()
                .find(|s| s.item == StripItem::Tab(pos))
                .map(|s| (s.rect, buf, caret, sel))
        });
        let tab_focused = self.focused;
        let tab_hovered = self.hovered_strip_item;
        let tab_held = self.held_strip_item;
        let tab_dragging = self.dragging_tab;
        let tab_mouse = (self.mouse_px.0 as f32, self.mouse_px.1 as f32);
        let tab_spinner = self.spinner_frame;
        let tab_count = self.tab_count();
        let tab_pane_counts = self.tab_pane_counts();
        let tab_active_pos = self.active_pos();
        let tab_left_inset = self.chrome_left_inset();
        // Whether glassy paints its own window min/max/close controls (borderless,
        // non-macOS). Constant per session (decorations is restart-only), so it is
        // not part of the tab-bar rebuild key.
        let tab_win_controls = self.show_window_controls();
        // Modifier-HOLD numbered overlay: when the primary modifier has been held
        // alone past the dwell, collect the visible tab chip rects + positions so
        // the painter can stamp a number badge on each (drawn after the cached bar
        // so it composites on top). Empty when the overlay is inactive.
        let tab_hold_numbers: Vec<(gui::Rect, usize)> = if self.mod_overlay_active(Instant::now()) {
            self.tab_layout()
                .into_iter()
                .filter_map(|s| match s.item {
                    StripItem::Tab(i) => Some((s.rect, i)),
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        };
        // Tab-bar incremental decision (single-pane path): rebuild only when the
        // painter's inputs changed or a full redraw is forced (e.g. theme), else
        // replay the cached overlay instead of re-shaping every tab title glyph.
        let new_tab_key = Self::tab_bar_key(
            &tab_snapshot,
            tab_focused,
            tab_hovered,
            tab_held,
            tab_dragging,
            tab_mouse,
            tab_spinner,
            tab_count,
            strip_off,
            strip_hist,
            &tab_pane_counts,
            tab_active_pos,
        );
        let tab_bar_rebuild = self.force_full_redraw
            || self.tab_bar_key != Some(new_tab_key)
            || !self
                .renderer
                .as_ref()
                .map(|r| r.has_tab_overlay())
                .unwrap_or(false);

        // Status-bar snapshot: every value `paint_status_bar` needs, built once
        // here (under the `&self` borrow) before we take `&mut self.renderer` —
        // see `App::status_bar_inputs` (chrome.rs) for the full field list.
        let sb_inputs = self.status_bar_inputs();

        // Synchronize fold state with the active tab/pane identity and clear
        // generation before building command-block overlays for this frame.
        self.sync_fold_state();

        // Command-block badges + fold ranges (OSC 133/633 shell integration),
        // plus the opt-in card chrome bands (`command_blocks = cards`). Built
        // here under the `&self` borrow so the renderer gets plain owned data.
        // Suppressed unconditionally on the alternate screen and when
        // `command_blocks = off` (master switch).
        let (cmd_badges, cmd_fold_ranges, cmd_chrome_bands) = self
            .pty
            .as_ref()
            .and_then(|p| {
                let (disp, alt) = {
                    let t = p.term.lock();
                    (
                        t.grid().display_offset() as i32,
                        t.mode().contains(TermMode::ALT_SCREEN),
                    )
                };
                let (show_badges, show_folds, show_cards) = command_blocks::chrome_enabled(
                    self.config.command_blocks,
                    self.config.command_badges,
                    self.config.command_fold,
                    alt,
                );
                if !show_badges && !show_folds && !show_cards {
                    return None;
                }
                p.prompts.lock().ok().map(|g| {
                    let badges = if show_badges || show_folds {
                        command_blocks::build_badges(
                            &g.blocks,
                            &self.fold_state,
                            disp,
                            self.rows,
                            show_badges,
                            show_folds,
                        )
                    } else {
                        Vec::new()
                    };
                    let folds = if show_folds {
                        command_blocks::build_fold_ranges(
                            &g.blocks,
                            &self.fold_state,
                            disp,
                            self.rows,
                        )
                    } else {
                        Vec::new()
                    };
                    let bands = if show_cards {
                        command_blocks::build_chrome_bands(&g.blocks, disp, self.rows)
                    } else {
                        Vec::new()
                    };
                    (badges, folds, bands)
                })
            })
            .unwrap_or_default();

        // Minimap snapshot: the strip rect (computed under `&self` before the
        // renderer borrow) plus the data to position the viewport indicator.
        // `None` when the minimap is disabled / unavailable this frame.
        let minimap_inputs = if self.minimap_active() {
            self.minimap_rect()
                .map(|rect| (rect, sb_inputs.display_offset, self.rows))
        } else {
            None
        };

        // Settings-form inputs (whole-`self` method calls) snapshotted BEFORE the
        // disjoint `renderer`/`pty` borrows below.
        let settings_inputs = if self.settings_open {
            Some((
                self.font_family_choices(),
                self.font_family_index(),
                self.bell_index(),
                config_display_path(),
                self.settings_drop,
                self.settings_saved,
                (self.mouse_px.0 as f32, self.mouse_px.1 as f32),
                self.held_button == Some(0),
                self.gui_click_edge,
                self.settings_section,
                self.settings_section_scroll,
                self.custom_theme_swatches(),
                self.settings_custom_editing,
                self.settings_profiles.clone(),
                self.active_profile.clone(),
                self.settings_profile_rename_idx,
                self.settings_profile_delete_armed,
                self.settings_popup_scroll,
            ))
        } else {
            None
        };

        // Menu/help overlay inputs snapshotted before the renderer borrow.
        // `has_selection` lets Copy be greyed when nothing is selected.
        let has_selection_for_menu = self
            .pty
            .as_ref()
            .and_then(|p| crate::app::selection::selection_to_string_safe(&p.term.lock()))
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let menu_snapshot = if self.menu_open {
            let actions: &[MenuAction] = self.menu_items.as_deref().unwrap_or(MenuAction::ALL);
            let entries = actions_to_entries(actions, has_selection_for_menu);
            let (ax, ay) = self.menu_anchor_px.unwrap_or_else(|| {
                // Fallback: derive pixel anchor from cell-based legacy anchor.
                let (left, top) = self.menu_anchor.unwrap_or((0, TAB_STRIP_ROWS));
                if let Some(r) = self.renderer.as_ref() {
                    let m = r.cell_metrics();
                    let pad = r.pad();
                    (left as f32 * m.width + pad, top as f32 * m.height + pad)
                } else {
                    (left as f32 * 8.0, top as f32 * 16.0)
                }
            });
            Some((
                entries,
                ax,
                ay,
                self.menu_sel,
                (self.mouse_px.0 as f32, self.mouse_px.1 as f32),
                self.held_button == Some(0),
                self.gui_click_edge,
            ))
        } else {
            None
        };

        // Tab right-click context menu snapshot (drawn after the global menu).
        let tab_menu_snapshot = self.tab_menu_snapshot().map(|(entries, ax, ay, sel)| {
            (
                entries,
                ax,
                ay,
                sel,
                (self.mouse_px.0 as f32, self.mouse_px.1 as f32),
                self.held_button == Some(0),
                self.gui_click_edge,
            )
        });

        // Find-bar (search) inputs snapshotted before the disjoint renderer/pty
        // borrows. `search_highlights` + `search_readout` both lock the term.
        let search_inputs = self.search_readout().map(|r| (r, self.search_highlights()));
        // Command-palette inputs snapshotted before the borrow.
        let palette_inputs = self.palette_snapshot();
        // Resolve the tab-strip pixel height once (0 when hidden), before the
        // disjoint renderer/pty borrows. Used for the grid origin AND to skip the
        // tab-bar paint entirely when the strip is hidden.
        let tab_strip_h = self.effective_tab_bar_h();
        let tab_strip_visible = self.tab_bar_visible();
        // Hints-mode labels snapshotted before the borrow (owned, no `self` access
        // inside the renderer borrow). `None` when hints mode is closed.
        let hints_inputs = self.hints_snapshot();

        // Power Mode "screen rock": a transient decaying jitter added to the grid
        // content origin (never the OS window). `(0, 0)` at rest, so the resting
        // frame is byte-identical to before. Snapshotted here (under `&self`) before
        // the disjoint renderer/pty borrows below.
        let (shake_x, shake_y) = self.power_shake_offset();

        // Take the minimap cache out into a local so the strip painter can read it
        // while `&mut self.renderer` is borrowed below (both are `self` fields);
        // it is moved back at the end of the frame. Cheap (a Vec pointer swap).
        let minimap_cache = std::mem::take(&mut self.minimap_cache);

        // Single-pane header overlay snapshot (feature: `pane_headers_single`):
        // the content area + effective header height, resolved via `&self`
        // methods before the disjoint renderer/pty borrows below. `None` unless
        // both `pane_headers` and `pane_headers_single` are on (the split path,
        // `render_split`, handles the header when the tab IS split).
        let single_pane_header_area = (self.config.pane_headers && self.config.pane_headers_single)
            .then(|| self.content_area())
            .flatten()
            .map(|mut area| {
                // When the tab strip is hidden the header sits at y=0 — the same
                // top band the floating Help/Settings/Menu icon cluster is painted
                // over (top-right corner, drawn earlier this pass). Inset the
                // header's right edge to clear the cluster's reserved width so it
                // doesn't wash over the icons. When the strip is visible the header
                // sits below it, so no inset is needed.
                if !tab_strip_visible {
                    let reserve = floating_icons_reserved_w(self.show_window_controls());
                    area.w = (area.w as f32 - reserve).max(0.0) as i32;
                }
                area
            });
        let single_pane_header_h = self.pane_header_h() as f32;
        let show_terminal_preedit = self.active_overlay() == ActiveOverlay::None;

        let (Some(renderer), Some(pty)) = (self.renderer.as_mut(), self.pty.as_ref()) else {
            self.minimap_cache = minimap_cache;
            return;
        };
        renderer.set_flash(flash);
        let shaking = shake_x != 0.0 || shake_y != 0.0;
        // The single-pane terminal grid is inset below the GUI tab bar in PIXELS
        // (zero when the strip is hidden, so the grid reclaims the band).
        renderer.set_grid_origin_y(tab_strip_h + shake_y);
        renderer.set_grid_origin_x(shake_x);
        // A live shake moves EVERY row's pixel origin, so partial per-row damage
        // would leave un-repainted rows at the previous offset (tearing). Force a
        // full rebuild while shaking so the whole grid re-lands at the new origin;
        // a no-op at rest (`shaking == false`), preserving the incremental path.
        // Also forces one extra rebuild on the settle transition frame (see
        // `shake_forces_full_redraw`) so a row that isn't otherwise re-dirtied
        // doesn't keep its stale shaken-origin quads after the shake ends.
        if shake_forces_full_redraw(shaking, self.was_shaking) {
            self.force_full_redraw = true;
        }
        self.was_shaking = shaking;

        // Hold the terminal lock only long enough to copy out renderable state.
        //
        // Audited (w15 alacritty-surface, FairMutex item): stays fair `.lock()`
        // intentionally. `lock_unfair()` only skips the fairness queue safely
        // when paired with a held `lease()` (see upstream
        // `alacritty_terminal::event_loop::EventLoop::spawn`, which leases once
        // per read burst and uses `lock_unfair()` only *inside* that lease) — it
        // is not a bare drop-in for a reader that never leases. Using it here
        // without a lease would let this per-frame acquisition cut ahead of a
        // PTY writer thread's `.lock()` wait, which is the opposite of what
        // fairness exists to prevent (a busy PTY writer starving the render
        // thread during high-throughput output like `cat bigfile`). No
        // measurable contention was found to justify the tradeoff, so every
        // render/UI-thread site keeps the fair path; see `pty::loop::run_loop`
        // for the one PTY-thread site.
        let mut term = pty.term.lock();

        // Collect the terminal's per-line damage BEFORE reading renderable
        // content. `damage()` borrows `term` mutably and reports which viewport
        // rows changed since the last frame (it also damages the previous and
        // current terminal-cursor rows). We translate that into a per-row dirty
        // mask; rows not marked are reused from the renderer's persistent storage.
        // `TermDamage::Full` (entered insert mode, scrollback scroll, reset, etc.)
        // forces a full rebuild. After reading we must `reset_damage()`.
        let rows = self.rows;
        let mut dirty = vec![false; rows];
        let mut full = self.force_full_redraw;
        // Entering or leaving the alternate screen swaps the entire grid;
        // partial damage can leave stale rows behind, so force one full rebuild
        // on the transition.
        let alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
        if alt_screen != self.was_alt_screen {
            full = true;
        }
        self.was_alt_screen = alt_screen;
        match term.damage() {
            alacritty_terminal::term::TermDamage::Full => full = true,
            alacritty_terminal::term::TermDamage::Partial(it) => {
                for line in it {
                    if line.line < rows {
                        dirty[line.line] = true;
                    }
                }
            }
        }
        // While a synchronized-output bracket (`?2026h…?2026l`) is open, read
        // damage without resetting it so a mid-bracket render (cursor blink,
        // focus change, cursor trail) cannot consume and lose rows of the
        // atomic update before `?2026l` arrives.
        if !pty.sync_active.load(std::sync::atomic::Ordering::Acquire) {
            term.reset_damage();
        }

        // The child's requested cursor style (shape is also mirrored in
        // `content.cursor.shape`); `blinking` decides whether the blink timer runs.
        // Read before `renderable_content()` so both immutable borrows of `term`
        // can coexist with the content's `display_iter`.
        let cursor_blinking = term.cursor_style().blinking;
        let content = term.renderable_content();
        let colors = content.colors;
        let display_offset = content.display_offset as i32;
        let cursor = content.cursor;
        let selection = content.selection;
        let cursor_color = color::resolve(Color::Named(NamedColor::Cursor), colors);

        // Snapshot SGR 53 overline coverage for this frame. alacritty_terminal has
        // no overline flag, so the PTY loop records overlined cells (absolute
        // `(row, col)`) in a side table; we look them up by the same absolute `row`
        // the loop below computes. Cloned into a local so the lock is not held
        // across the (long) cell loop; empty/cheap in the common no-overline case.
        let overline_cells: std::collections::HashSet<(i32, usize)> = pty
            .overline
            .lock()
            .ok()
            .filter(|o| o.any())
            .map(|o| o.snapshot())
            .unwrap_or_default();

        // The cursor is suppressed only when Hidden, or mid-blink off-phase. It is
        // still drawn (as a hollow outline) when the window is unfocused. The block
        // shape inverts the cell beneath it; all other shapes are overlay rects.
        let blink_off = self.focused && cursor_blinking && !self.blink_on;
        let cursor_shown = cursor.shape != CursorShape::Hidden && !blink_off;
        let cursor_row = cursor.point.line.0 + display_offset;
        let cursor_col = cursor.point.column.0 as i32;
        // A focused, on-phase block cursor inverts its cell in the loop below;
        // every other drawn case is an overlay pushed after the cells.
        let invert_block = cursor_shown && self.focused && cursor.shape == CursorShape::Block;

        // --- Decide what to rebuild this frame. ---
        // A scrollback scroll moves every row; alacritty reports Full for it, but
        // guard explicitly too. A selection spans arbitrary rows and is not part
        // of terminal damage, so any change forces a full rebuild.
        let has_selection = selection.is_some();
        if display_offset != self.prev_display_offset
            || has_selection != self.prev_has_selection
            || (has_selection && self.prev_has_selection)
        {
            full = true;
        }
        // glassy's cursor overlay/invert (and its blink/focus state) is not part of
        // alacritty's damage, so always repaint the row the cursor sits on and the
        // row it occupied last frame. (alacritty damages the terminal-cursor rows
        // itself, but blink phase flips and focus changes produce no damage.)
        let cur_cursor_cell = if cursor_shown
            && cursor_row >= 0
            && cursor_row < rows as i32
            && cursor_col >= 0
            && cursor_col < self.cols as i32
        {
            Some((cursor_col as usize, cursor_row as usize))
        } else {
            None
        };
        if let Some((_, r)) = cur_cursor_cell.filter(|&(_, r)| r < rows) {
            dirty[r] = true;
        }
        if let Some((_, r)) = self.prev_cursor.filter(|&(_, r)| r < rows) {
            dirty[r] = true;
        }

        renderer.begin_frame(color::default_bg());

        // The renderer keeps per-row instances persistently; on a full rebuild we
        // clear/resize that storage so every row is repushed below.
        if full {
            // The terminal grid spans exactly `rows`; the tab bar is a pixel inset
            // (grid_origin_y), not a reserved cell row, so no +1 here.
            renderer.resize_grid(rows);
            for d in dirty.iter_mut() {
                *d = true;
            }
        }

        // Track which rows we have begun this frame so a row's first cell triggers
        // `begin_row` and the cursor overlay can re-target it later.
        let mut row_started = vec![false; rows];

        // Read cells straight from the grid one dirty row at a time (in the loop
        // below) instead of materializing the whole viewport every frame. `Grid`
        // indexes a row in O(1), and each display row is self-contained: grapheme
        // clusters, wide-char spacers and ligature runs are all row-scoped
        // (`build_grapheme`/`unit_len` never look past the row, and a ligature run
        // only continues while `run_row == srow`), so per-row buffers preserve every
        // lookahead the old flat `display_iter.collect()` relied on. `grid` shares
        // the same immutable term borrow as `content.colors`; `content.display_iter`
        // is now unused.
        let grid = term.grid();

        // Ligature run accumulator. When ligature shaping is active we buffer
        // consecutive simple (no-combiner, single-cell, same bold/italic/row)
        // characters into a run and flush them as a unit via `push_ligature_run`.
        // This lets cosmic-text apply GSUB liga substitutions across cell boundaries
        // so e.g. `->`  shapes to `→` when the font has that ligature.
        //
        // A run breaks on: style change, row change, hidden cell, wide cell,
        // grapheme cluster (combiners present), box-drawing/block-element ranges
        // (which take the procedural path), or cursor inversion. All those cases
        // fall through to the individual `push_cell` path after flushing.
        let use_liga = renderer.ligatures_active();
        // Per-run accumulated state.
        let mut run_text = String::new();
        let mut run_cells: Vec<LigatureCell> = Vec::new();
        let mut run_row: usize = 0;
        let mut run_bold: bool = false;
        let mut run_italic: bool = false;

        // Flush the pending ligature run to the renderer.
        // Called when the run breaks or at the end of the cell loop.
        // NOTE: this is a local macro rather than a closure so it can mutably
        // borrow both `renderer` and the run state simultaneously.
        macro_rules! flush_run {
            () => {
                if !run_text.is_empty() {
                    if run_cells.len() == 1 {
                        // Single-cell run: skip the ligature path (no benefit)
                        // and emit directly via push_cell.
                        let lc = &run_cells[0];
                        let ch = run_text.chars().next().unwrap_or(' ');
                        renderer.push_cell(
                            lc.col,
                            run_row,
                            ch,
                            &[],
                            lc.fg,
                            lc.bg,
                            run_bold,
                            run_italic,
                            lc.wide,
                            lc.decorations,
                        );
                    } else {
                        renderer.push_ligature_run(
                            run_row, &run_text, &run_cells, run_bold, run_italic,
                        );
                    }
                    run_text.clear();
                    run_cells.clear();
                }
            };
        }

        // Per-row cell buffer, reused across rows within this frame via `.clear()`.
        // It borrows the term lock guard (`&Cell`), so it must be function-local
        // rather than a persistent App field. Only dirty rows are visited; on a full
        // rebuild every row is marked dirty above, so the visit order (top to bottom)
        // and set are identical to the old whole-viewport traversal.
        let mut row_buf: Vec<Indexed<&Cell>> = Vec::new();
        for row_u in 0..rows {
            if !dirty[row_u] {
                continue;
            }
            // Rows outside the grid's visible lines are never yielded by
            // `display_iter`; skip them so behaviour matches the old bounds check.
            if !collect_display_row(grid, row_u, display_offset, &mut row_buf) {
                continue;
            }
            let mut ci = 0;
            while ci < row_buf.len() {
                let indexed = &row_buf[ci];
                let cell = indexed.cell;

                // The right half of a wide character is a spacer; a base cell consumes
                // its own spacer below, so any spacer reached here is stray — skip it.
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    ci += 1;
                    continue;
                }

                let row = indexed.point.line.0 + display_offset;
                let col = indexed.point.column.0 as i32;
                if row < 0 || row >= self.rows as i32 || col < 0 || col >= self.cols as i32 {
                    ci += 1;
                    continue;
                }
                let row_u = row as usize;
                // Skip cells in rows that did not change: their instances are reused.
                if !dirty[row_u] {
                    flush_run!();
                    ci += unit_len(&row_buf, ci);
                    continue;
                }
                // First cell of a dirty row: clear it and begin pushing into it. The
                // tab-bar inset is applied in pixels by the renderer (grid_origin_y),
                // so the screen row equals the terminal row.
                let srow = row_u;
                if !row_started[srow] {
                    renderer.begin_row(srow);
                    row_started[srow] = true;
                }

                let mut fg = color::resolve(cell.fg, colors);
                let mut bg = color::resolve(cell.bg, colors);

                if cell.flags.contains(Flags::INVERSE) {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if cell.flags.contains(Flags::DIM) {
                    fg = [fg[0] * 0.66, fg[1] * 0.66, fg[2] * 0.66, fg[3]];
                }
                // Tint selected cells. Done before the cursor inversion so the cursor
                // still reads clearly when it sits inside the selection.
                if selection.is_some_and(|range| range.contains(indexed.point)) {
                    bg = color::selection_bg();
                }
                // Block cursor: invert the cell beneath it.
                if invert_block && row == cursor_row && col == cursor_col {
                    std::mem::swap(&mut fg, &mut bg);
                }
                let hidden = cell.flags.contains(Flags::HIDDEN);

                let bold =
                    cell.flags.contains(Flags::BOLD) || cell.flags.contains(Flags::BOLD_ITALIC);
                let italic =
                    cell.flags.contains(Flags::ITALIC) || cell.flags.contains(Flags::BOLD_ITALIC);
                // A double-width (CJK / wide-emoji) cell spans two columns; the
                // trailing spacer column is skipped above. The renderer lays the
                // glyph out across the full two-cell box when this is set.
                let wide = cell.flags.contains(Flags::WIDE_CHAR);

                // Text decorations. Hidden cells draw nothing, so suppress strokes
                // too. Underline styles are mutually exclusive (latest SGR wins);
                // map the cell flags to a single style. The decoration color is the
                // SGR 58 underline color when set, else the cell foreground, so e.g.
                // a red LSP curl sits under default-fg text.
                let mut decorations = if hidden {
                    Decorations::default()
                } else {
                    let underline = if cell.flags.contains(Flags::UNDERCURL) {
                        UnderlineStyle::Curl
                    } else if cell.flags.contains(Flags::DOTTED_UNDERLINE) {
                        UnderlineStyle::Dotted
                    } else if cell.flags.contains(Flags::DASHED_UNDERLINE) {
                        UnderlineStyle::Dashed
                    } else if cell.flags.contains(Flags::DOUBLE_UNDERLINE) {
                        UnderlineStyle::Double
                    } else if cell.flags.contains(Flags::UNDERLINE) {
                        UnderlineStyle::Single
                    } else {
                        UnderlineStyle::None
                    };
                    let color = cell
                        .underline_color()
                        .map(|c| color::resolve(c, colors))
                        .unwrap_or(fg);
                    Decorations {
                        underline,
                        strikeout: cell.flags.contains(Flags::STRIKEOUT),
                        // SGR 53 overline (tracked in the side table, keyed by the
                        // absolute grid row + column this cell occupies).
                        overline: !overline_cells.is_empty()
                            && overline_cells.contains(&(row, col as usize)),
                        color,
                    }
                };

                // Underline links so they read as clickable.
                //  • Explicit OSC 8 hyperlinks are ALWAYS underlined (an app declared
                //    them a link, so signal it without requiring a hover — this is what
                //    keeps app links, e.g. in Claude Code, from looking dead).
                //  • Plain-text detected URLs/paths underline only on hover (matched by
                //    the pre-computed col range on the hovered row), so scrollback isn't
                //    littered with underlines or false-positive guesses.
                if !hidden && matches!(decorations.underline, UnderlineStyle::None) {
                    let is_osc8_link = cell.hyperlink().is_some();
                    let is_hovered_plain = !plain_link_spans.is_empty()
                        && row_u == hovered_cell_row
                        && plain_link_spans
                            .iter()
                            .any(|s| (col as usize) >= s.col_start && (col as usize) < s.col_end);
                    if is_osc8_link || is_hovered_plain {
                        decorations.underline = UnderlineStyle::Single;
                    }
                }

                let ch = if hidden || cell.c == '\0' {
                    ' '
                } else {
                    cell.c
                };
                // Reconstruct the grapheme cluster, merging this cell's combining /
                // ZWJ code points with any following cells joined by ZWJ, a skin-tone
                // modifier, a regional-indicator pair, or a variation selector — so
                // compound emoji (flags, families, professions) shape into one glyph.
                let (combiners, consumed) = if hidden {
                    (Vec::new(), unit_len(&row_buf, ci))
                } else {
                    build_grapheme(&row_buf, ci, indexed.point.line.0)
                };
                // A cluster that spans 2+ grid cells (a wide CJK char, but also an
                // emoji whose base code point is *narrow* yet joins following cells —
                // e.g. the trans flag 🏳️‍⚧️ = narrow white-flag + ZWJ + symbol) must get
                // a 2-cell box so its color glyph fills the space instead of being
                // squished into one cell.
                let wide = wide || consumed >= 2;

                // Whether the (shown) cursor sits on this exact cell. A ligature run
                // must not span the cursor cell: while editing, the character under the
                // cursor has to render as its own glyph (not be swallowed into a wider
                // ligature like `=>` → `⇒`), so the user sees and edits the real char.
                // This holds for EVERY cursor shape (not just the inverting block):
                // a beam/underline cursor over the middle of a ligature is just as
                // misleading. Independent of fg/bg inversion, which only the block does.
                let is_cursor_cell = cursor_shown && cur_cursor_cell == Some((col as usize, srow));

                // Determine whether this cell is eligible for ligature run accumulation.
                // A cell is ineligible if it has combiners, is wide, is hidden, is a
                // space/null (blank), falls in the box-drawing / block-element ranges
                // (those take the procedural path in push_cell and must not be shaped as
                // part of a text run), or carries the cursor (so it splits out as an
                // individual glyph — see `is_cursor_cell`).
                //
                // It is ALSO ineligible if it's routed by `font_symbol_map` to a
                // dedicated family (`has_symbol_override`), or — the general case —
                // the PRIMARY font doesn't actually have a glyph for it
                // (`primary_font_covers`). Both checks exist for the same reason:
                // `ensure_run_glyphs` always shapes a run with the primary family and
                // no per-codepoint routing, so any character that needs routing (the
                // symbol map) or fallback (the primary font lacks it) to render
                // correctly would silently lose that on the run path and get
                // whatever font cosmic-text's own internal fallback cascade lands on
                // instead — which on macOS always includes Apple Color Emoji ahead of
                // plain symbol fonts. A legitimate ligature (`->` → `→`) is by
                // construction characters the SAME font's GSUB table substitutes, so
                // requiring primary-font coverage costs real ligatures nothing while
                // keeping every character that needs special handling on the
                // single-character path — the one path with deliberate, controlled
                // resolution. See `src/text/presentation.rs` for the full design.
                let cp = ch as u32;
                let is_box_or_block = (0x2500..=0x259F).contains(&cp);
                let liga_eligible = use_liga
                    && !hidden
                    && combiners.is_empty()
                    && !wide
                    && ch != ' '
                    && ch != '\0'
                    && !is_box_or_block
                    && !is_cursor_cell
                    && !renderer.has_symbol_override(ch)
                    && renderer.primary_font_covers(ch, bold, italic);

                if liga_eligible {
                    // Check if this cell is compatible with the current open run.
                    // A run break occurs on row change or style change. (The cursor cell
                    // itself is already excluded from `liga_eligible` above, so it never
                    // reaches here — it takes the individual `push_cell` path below.)
                    let run_continues = !run_cells.is_empty()
                        && run_row == srow
                        && run_bold == bold
                        && run_italic == italic;

                    if !run_continues {
                        // Flush any open run before starting a new one.
                        flush_run!();
                        run_row = srow;
                        run_bold = bold;
                        run_italic = italic;
                    }

                    // Append this cell to the run.
                    run_text.push(ch);
                    run_cells.push(LigatureCell {
                        col: col as usize,
                        fg,
                        bg,
                        wide: false, // we checked !wide above
                        decorations,
                    });
                    ci += consumed;
                    continue;
                }

                // Non-ligature path: flush any open ligature run first.
                flush_run!();

                renderer.push_cell(
                    col as usize,
                    srow,
                    ch,
                    &combiners,
                    fg,
                    bg,
                    bold,
                    italic,
                    wide,
                    decorations,
                );
                ci += consumed;
            }

            // Flush the ligature run at the end of every row. Runs never span rows
            // (`run_continues` requires `run_row == srow`), so this is equivalent to
            // the old single end-of-buffer flush while keeping each run's cells in
            // their own row's instance storage (`push_*` targets the renderer's
            // current row, which is this row).
            flush_run!();
        }

        // The real GUI tab bar is painted as a pixel overlay near the END of the
        // frame (after the cursor + images), so it composites above everything in
        // its band; see the `paint_tab_bar` call below.

        // Cursor overlay. Drawn after the cells so the bars/outline land on top of
        // the cell background (glyphs still paint over them in the fg pass). The
        // overlay is in addition to — or instead of — the block invert above:
        //   - focused Block: handled by the invert; no overlay.
        //   - focused Beam/Underline: an fg-colored bar.
        //   - focused HollowBlock: an outline box.
        //   - unfocused (any non-hidden shape): an outline box, so an idle window
        //     still shows where the cursor is.
        if let Some((cc, cr)) = cur_cursor_cell {
            // gpu-fx cursor trail (config `cursor_trail`, off by default): aim the
            // trail at the live cursor cell so it eases toward it. The smear quads
            // (a faded block trailing behind) are pushed onto the cursor's row
            // below; when the feature is off this is a no-op and the cursor jumps
            // instantly as before. Aimed for every shape (incl. Block) so the
            // smear reads regardless of cursor style.
            if renderer.cursor_trail_enabled() {
                renderer.aim_cursor_trail(cc, cr);
            }
            let overlay = if !self.focused {
                Some(CursorOverlay::Hollow)
            } else {
                match cursor.shape {
                    CursorShape::Beam => Some(CursorOverlay::Beam),
                    CursorShape::Underline => Some(CursorOverlay::Underline),
                    CursorShape::HollowBlock => Some(CursorOverlay::Hollow),
                    // Block is drawn by the cell invert; Hidden is unreachable here.
                    CursorShape::Block | CursorShape::Hidden => None,
                }
            };
            // The cursor row is usually (re)built above, in which case we
            // re-target it WITHOUT clearing so the overlay appends on top of
            // that row's cell backgrounds. On a partial-dirty frame (e.g. a
            // resize) the cursor's row can have no in-bounds cells and so was
            // never begun this frame — resume it (without wiping any cached
            // cell content: `begin_row` here would leave the row blank but
            // for the cursor quad) so the overlay still paints instead of
            // being dropped for a frame.
            let scr = cr;
            if cr < rows {
                if row_started[scr] {
                    renderer.set_cur_row(scr);
                } else {
                    renderer.resume_row(scr);
                    row_started[scr] = true;
                }
                // gpu-fx cursor trail: the smear tail + a soft gliding head block
                // (both translucent overlay quads). No-ops when the trail is off or
                // settled, so the resting frame is byte-identical to before.
                renderer.push_cursor_smear(cursor_color);
                renderer.push_cursor_head(cursor_color, 0.5);
                if let Some(overlay) = overlay {
                    renderer.push_cursor(cc, scr, overlay, cursor_color);
                }
            }
        } else if renderer.cursor_trail_enabled() {
            // Cursor hidden / off-screen: forget the animated position so a later
            // re-show snaps to the new cell rather than flying across the screen.
            renderer.reset_cursor_trail();
        }

        // IME preedit (composition) overlay: an underlined string drawn over the
        // cells starting at the terminal cursor, displacing nothing in the grid.
        // Painted after the cursor overlay so it composites on top, and only when
        // a composition is in flight (idle-safe: `preedit` is `None` otherwise).
        // We anchor at `cur_cursor_cell` (the cursor is visible during composition)
        // or fall back to the raw cursor cell so a hidden-cursor IME still shows.
        if show_terminal_preedit
            && let Some(preedit) = self.preedit.as_ref().filter(|p| !p.is_empty())
        {
            let anchor = cur_cursor_cell.or_else(|| {
                let r = cursor_row;
                let c = cursor_col;
                if r >= 0 && r < rows as i32 && c >= 0 && c < self.cols as i32 {
                    Some((c as usize, r as usize))
                } else {
                    None
                }
            });
            if let Some((pc, pr)) = anchor.filter(|&(_, r)| r < rows) {
                if row_started[pr] {
                    renderer.set_cur_row(pr);
                } else {
                    // Same rationale as the cursor overlay fallback above: never
                    // wipe a row's cached cell content via `begin_row` when we
                    // are not about to rebuild it.
                    renderer.resume_row(pr);
                    row_started[pr] = true;
                }
                ime::paint_preedit(renderer, preedit, pc, pr, self.cols);
            }
        }

        drop(term); // release before GPU submit / present

        // Cache whether the cursor should blink (style requested + not hidden) so
        // about_to_wait can decide the blink timer without re-taking the term lock
        // on every event.
        self.cursor_blinks = cursor_blinking && cursor.shape != CursorShape::Hidden;

        // Inline images (kitty graphics). Drawn as an overlay every frame from the
        // live placement list, anchored to the cell they were displayed at. The
        // stored row is a grid line (negative = scrollback) that the PTY loop shifts
        // as text scrolls; add the view's scroll offset to get the viewport row.
        // Suppressed while a modal or dropdown is up so images don't punch through it.
        if !self.help_open && !self.settings_open && !self.menu_open && self.palette.is_none() {
            let store = pty.images.lock();
            if !store.placements().is_empty() {
                let m = renderer.cell_metrics();
                let pad = renderer.pad();
                for p in store.placements() {
                    let (Some(img), Some(stamp)) = (store.image(p.id), store.image_stamp(p.id))
                    else {
                        continue;
                    };
                    let screen_vp = p.row + display_offset;
                    if screen_vp < 0 || screen_vp >= rows as i32 || p.col >= self.cols {
                        continue;
                    }
                    let screen_row = screen_vp as usize;
                    let x = p.col as f32 * m.width + pad;
                    // Match push_cell's pixel origin: grid rows are inset below the
                    // GUI tab bar in pixels (grid_origin_y).
                    let y = screen_row as f32 * m.height + pad + renderer.grid_origin_y();
                    // Honor the kitty c=/r= display size (in cells); otherwise draw
                    // at the image's native pixel size.
                    let (dst_w, dst_h) =
                        image_dst_size(p.cols, p.rows, img.width, img.height, m.width, m.height);
                    renderer
                        .draw_image(stamp, &img.rgba, img.width, img.height, x, y, dst_w, dst_h);
                }
            }
        }

        // Command-block affordances (OSC 133/633): the opt-in card chrome band,
        // the dim+summary overlay for folded output, and the exit-status/duration
        // badges, anchored to the grid by the same pixel origin as the cells.
        // Suppressed under a modal so they don't punch through. Painted after
        // images so badges read on top.
        if !self.help_open && !self.settings_open && !self.menu_open && self.palette.is_none() {
            Self::paint_command_blocks(
                renderer,
                self.cols,
                self.rows,
                &cmd_badges,
                &cmd_fold_ranges,
                &cmd_chrome_bands,
            );
        }

        // Real GUI tab bar (§3.1): painted over the pixel band [0, tab_bar_h) as
        // overlay quads + atlas glyphs, so it composites above the grid. Drawn
        // before any modal so a modal scrim dims it too. Rebuilt only when its
        // inputs changed; otherwise the cached overlay is replayed.
        if !tab_strip_visible {
            // Strip hidden (single tab in Auto, or Never): paint only the three
            // floating icon buttons so Help/Settings/Menu remain reachable.
            renderer.begin_tab_overlay();
            Self::paint_floating_icons(
                renderer,
                tab_hovered,
                tab_held,
                tab_focused,
                tab_win_controls,
            );
            renderer.commit_tab_overlay();
        } else if tab_bar_rebuild {
            renderer.begin_tab_overlay();
            Self::paint_tab_bar(
                renderer,
                &tab_snapshot,
                tab_focused,
                tab_hovered,
                tab_held,
                tab_dragging,
                tab_mouse,
                tab_spinner,
                tab_count,
                strip_off,
                strip_hist,
                &tab_pane_counts,
                tab_active_pos,
                tab_left_inset,
                tab_win_controls,
            );
            renderer.commit_tab_overlay();
        } else {
            renderer.replay_tab_overlay();
        }

        // Inline tab-rename editor: an opaque text field drawn over the chip being
        // renamed, on top of the (cached) tab bar so the caret/edits are live.
        if let Some((rect, buf, caret, sel)) = &rename_inputs {
            Self::paint_tab_rename(renderer, *rect, buf, *caret, *sel);
        }

        // Single-pane header overlay (feature: `pane_headers_single`): a
        // lightweight title + focus dot + index("1") strip so `pane_headers` has
        // an immediate visible effect even before the tab is ever split. Always
        // redrawn (cheap: one fill + a couple of glyph runs), unlike the tab bar's
        // cached overlay.
        if let Some(area) = single_pane_header_area {
            Self::paint_single_pane_header(
                renderer,
                area,
                single_pane_header_h,
                &self.active_title,
                self.focused,
            );
        }

        // Modifier-HOLD numbered tab overlay: stamped over the (cached) tab bar
        // each frame the overlay is active, so it never invalidates the bar cache.
        if tab_strip_visible && !tab_hold_numbers.is_empty() {
            Self::paint_tab_hold_numbers(renderer, &tab_hold_numbers);
        }

        // Status bar (§3.4): E1 bar at the very bottom, always above the terminal
        // content because it is an overlay (drawn last, not a reserved cell row).
        // Only painted when enabled in the config.
        if self.config.status_bar {
            Self::paint_status_bar(renderer, &sb_inputs);
        }

        // Scrollback minimap strip: a thin right-edge overview composited over the
        // grid (below the modals). Reads only the cached colours refreshed near the
        // top of this frame; drawn from the taken-out `minimap_cache` local.
        if let Some((rect, off, screen)) = minimap_inputs {
            Self::paint_minimap(renderer, &minimap_cache, rect, off, screen);
        }

        // Find bar (Ctrl+Shift+F): match highlights + bottom bar. Drawn above the
        // grid/status bar but below the palette/settings/help modals (a modal scrim
        // dims it like everything else). Highlights are anchored to the grid by the
        // same pixel origin as the cells (grid_origin_y).
        if let Some(((query, caret, selection, count, current, bad_regex), highlights)) =
            &search_inputs
        {
            let (sw, sh) = renderer.surface_size();
            let pad = renderer.pad();
            let goy = renderer.grid_origin_y();
            Self::paint_search(
                renderer,
                (sw as f32, sh as f32),
                (pad, pad + goy),
                query,
                *caret,
                *selection,
                *count,
                *current,
                *bad_regex,
                highlights,
            );
        }

        // Command palette (Ctrl+Shift+P): centered fuzzy action list over a scrim.
        // Topmost modal. The row rects it returns are stored for mouse hit-testing
        // (mouse_px is read up-front so no `self` borrow collides with `renderer`).
        if let Some((query, caret, selection, rows, sel)) = &palette_inputs {
            let (sw, sh) = renderer.surface_size();
            let mouse = (self.mouse_px.0 as f32, self.mouse_px.1 as f32);
            let row_refs: Vec<(&str, Option<&str>)> = rows
                .iter()
                .map(|(l, h)| (l.as_str(), h.as_deref()))
                .collect();
            self.palette_rows = Self::paint_palette(
                renderer,
                (sw as f32, sh as f32),
                query,
                *caret,
                *selection,
                &row_refs,
                *sel,
                mouse,
            );
        }

        // Hints mode (Ctrl+Shift+H): labelled chips over every URL/path/SHA/IP on
        // screen. Drawn above the grid; the mode never coexists with a modal, so
        // no scrim interaction is needed. Idle-safe — only present while open.
        if let Some(hints) = &hints_inputs {
            Self::paint_hints(renderer, hints);
        }

        // Modal overlays (help / settings): centered panels over a dimmed backdrop.
        // The settings form is a real GUI panel (§3.5) drawn via the overlay
        // pipeline; its events are captured here (disjoint field borrows coexist
        // with the live `renderer` borrow) and applied after the GPU submit below.
        let mut settings_events: Option<gui::SettingsEvents> = None;
        if let Some((
            ref font_choices,
            font_idx,
            bell_idx,
            ref cfg_path,
            drop,
            saved,
            mouse,
            mouse_down,
            click_edge,
            section,
            section_scroll,
            ref custom_swatches,
            custom_editing,
            ref profile_names,
            ref active_profile,
            profile_rename_idx,
            profile_delete_armed,
            popup_scroll,
        )) = settings_inputs
        {
            let font_px = renderer.font_px();
            let mut fields = gui::SettingsFields {
                word_sep: &mut self.settings_word_sep,
                word_sep_ms: &mut self.settings_word_sep_ms,
                font_feat: &mut self.settings_font_feat,
                font_feat_ms: &mut self.settings_font_feat_ms,
                blink_on: self.blink_on,
                double_click: self.gui_double_click,
                theme_hex: &mut self.settings_theme_hex,
                theme_hex_ms: &mut self.settings_theme_hex_ms,
                profile_name: &mut self.settings_profile_new,
                profile_name_ms: &mut self.settings_profile_new_ms,
                profile_rename: &mut self.settings_profile_rename,
                profile_rename_ms: &mut self.settings_profile_rename_ms,
                hints_chars: &mut self.settings_hints_chars,
                hints_chars_ms: &mut self.settings_hints_chars_ms,
                font_bold: &mut self.settings_font_bold,
                font_bold_ms: &mut self.settings_font_bold_ms,
                font_italic: &mut self.settings_font_italic,
                font_italic_ms: &mut self.settings_font_italic_ms,
                font_bold_italic: &mut self.settings_font_bold_italic,
                font_bold_italic_ms: &mut self.settings_font_bold_italic_ms,
                font_symbol_map: &mut self.settings_font_symbol_map,
                font_symbol_map_ms: &mut self.settings_font_symbol_map_ms,
                font_variations: &mut self.settings_font_variations,
                font_variations_ms: &mut self.settings_font_variations_ms,
                status_bar_segments: &mut self.settings_status_bar_segments,
                status_bar_segments_ms: &mut self.settings_status_bar_segments_ms,
                status_bar_time_format: &mut self.settings_status_bar_time_format,
                status_bar_time_format_ms: &mut self.settings_status_bar_time_format_ms,
                wallpaper_theme: &mut self.settings_wallpaper_theme,
                wallpaper_theme_ms: &mut self.settings_wallpaper_theme_ms,
            };
            settings_events = Some(Self::paint_settings(
                renderer,
                &self.config,
                font_px,
                bell_idx,
                font_choices,
                font_idx,
                cfg_path,
                drop,
                saved,
                mouse,
                mouse_down,
                click_edge,
                &mut self.gui_pressed,
                &mut self.gui_focused,
                &mut self.gui_anims,
                &mut fields,
                section,
                section_scroll,
                custom_swatches,
                custom_editing,
                profile_names,
                active_profile.as_deref(),
                profile_rename_idx,
                profile_delete_armed,
                popup_scroll,
            ));
        } else if self.help_open {
            // Real GUI help panel (§3.7): scrollable two-column keybindings over
            // a scrim. `help_state` carries scroll position across frames.
            let (sw, sh) = renderer.surface_size();
            let m = renderer.cell_metrics();
            let mouse = (self.mouse_px.0 as f32, self.mouse_px.1 as f32);
            let help_result = gui::build_help(
                renderer,
                m.width,
                m.height,
                (sw as f32, sh as f32),
                mouse,
                self.gui_click_pos,
                self.held_button == Some(0),
                self.gui_click_edge,
                self.overlay_opened_by_press,
                &mut self.gui_pressed,
                &mut self.gui_focused,
                &mut self.gui_anims,
                &mut self.help_state,
                &self.config.keymap,
                crate::config::Platform::display_override(),
            );
            if help_result.close {
                self.help_open = false;
                self.overlay_opened_by_press = false;
                if ime::cancel_preedit(&mut self.preedit)
                    && let Some(w) = self.window.as_ref()
                {
                    w.set_ime_allowed(false);
                    w.set_ime_allowed(true);
                }
                self.force_full_redraw = true;
            }
        }

        // Real GUI menu (§3.6): drawn AFTER the scrim-bearing overlays so it always
        // floats on top. Captured into a local so we can invoke the action after the
        // renderer borrow ends (invoking mutates `self`).
        let menu_clicked_action: Option<MenuAction> = if let Some((
            ref entries,
            ax,
            ay,
            sel_item,
            mouse,
            mouse_down,
            click,
        )) = menu_snapshot
        {
            let m = renderer.cell_metrics();
            let item_idx = gui::menu(
                renderer, m.width, m.height, mouse, mouse_down, click, ax, ay, entries, sel_item,
            );
            item_idx.and_then(|i| {
                self.menu_items
                    .as_deref()
                    .unwrap_or(MenuAction::ALL)
                    .get(i)
                    .copied()
            })
        } else {
            None
        };

        // Tab right-click context menu: drawn after the global menu so it floats
        // on top. The click is resolved in the MouseInput handler (via
        // `tab_menu_hit_test`); this draw only provides hover/keyboard feedback.
        if let Some((ref entries, ax, ay, sel_item, mouse, mouse_down, click)) = tab_menu_snapshot {
            let m = renderer.cell_metrics();
            gui::menu(
                renderer, m.width, m.height, mouse, mouse_down, click, ax, ay, entries, sel_item,
            );
        }

        // Inline file peek card (GLASSY_PEEK dev hook): a static frosted preview anchored
        // to the bottom of the content area, painted under the toasts/modals. Only
        // present until the next keystroke/click dismisses it, so this is rare.
        if let Some(peek) = self.peek.as_ref() {
            let (sw, sh) = renderer.surface_size();
            let status_h = if self.config.status_bar {
                STATUS_BAR_H.round() as i32
            } else {
                0
            };
            let top = tab_strip_h.round() as i32;
            let area = pane::Rect {
                x: 0,
                y: top,
                w: sw as i32,
                h: (sh as i32 - top - status_h).max(0),
            };
            Self::paint_peek(renderer, peek, area);
        }

        // File drag-and-drop hover affordance: a subtle accent-tinted overlay
        // over the pane's content area while a file is being dragged over the
        // window (see `dragdrop.rs`). Single-pane tab: the "focused pane" is the
        // whole content area.
        if self.drop_hover {
            let (sw, sh) = renderer.surface_size();
            let status_h = if self.config.status_bar {
                STATUS_BAR_H.round() as i32
            } else {
                0
            };
            let top = tab_strip_h.round() as i32;
            let area = pane::Rect {
                x: 0,
                y: top,
                w: sw as i32,
                h: (sh as i32 - top - status_h).max(0),
            };
            Self::paint_drop_hover(renderer, area);
        }

        // Power Mode particle burst: soft glow dots flying out of the cursor,
        // painted above the terminal content but below the toasts/modals. A no-op
        // (zero overlay quads) when there are no live particles, so the common
        // resting frame is untouched. `self.power` is a disjoint field from
        // `self.renderer` (borrowed as `renderer`), so this coexists with the
        // active renderer borrow.
        self.power.paint(renderer, Instant::now());

        // In-app toast notifications: painted above the terminal chrome but below
        // any modal (settings/help). Toasts are transient overlays that do not block
        // interaction. They are only painted when there are live toasts.
        {
            // Toasts tuck below the strip — at the window top when it's hidden.
            let still_alive =
                crate::app::toast::paint_toasts(renderer, &mut self.toasts, tab_strip_h);
            if still_alive {
                // Schedule another frame so the fade animations tick.
                self.dirty = true;
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
        }

        // Confirm-close modal: a simple "Close tab? A process is still running"
        // dialog drawn above everything else when a close was intercepted.
        let confirm_result = if self.confirm_close.is_some() {
            let (sw, sh) = renderer.surface_size();
            let m = renderer.cell_metrics();
            Some(Self::paint_confirm_close(
                renderer,
                (sw as f32, sh as f32),
                m.width,
                m.height,
                (self.mouse_px.0 as f32, self.mouse_px.1 as f32),
                self.held_button == Some(0),
                self.gui_click_edge,
                &mut self.gui_pressed,
                &mut self.gui_anims,
            ))
        } else {
            None
        };

        // Record the state this frame drew from, so the next frame can repaint only
        // what changed (the cursor's old/new row, selection, scroll position).
        self.prev_cursor = cur_cursor_cell;
        self.prev_display_offset = display_offset;
        self.prev_has_selection = has_selection;
        self.force_full_redraw = false;
        self.tab_bar_key = Some(new_tab_key);
        // The chrome paint consumed this frame's click edge; if it was a release
        // edge, also drop the press latch now that the click has been resolved.
        // Clear `overlay_opened_by_press` at the SAME moment the edge is consumed:
        // the opening gesture's release is now fully accounted for (the help paint
        // skipped its scrim-close, the settings guard absorbed it), so the next
        // genuinely-outside click is free to dismiss.
        if self.gui_click_edge {
            self.gui_pressed = None;
            self.overlay_opened_by_press = false;
        }
        self.gui_click_edge = false;
        // The double-click edge for chrome text fields is consumed by this same
        // paint (it drives one frame of word-select); drop it now.
        self.gui_double_click = false;

        // The renderer self-heals lost/outdated surfaces internally. If a frame is
        // dropped (e.g. transient surface loss), the damage we consumed + the rows
        // we built may not have reached the GPU, so re-arm a full rebuild and ask
        // for another frame — otherwise that content stays missing until the next
        // resize. (Root cause of the "blank until you resize" reports.)
        match renderer.render() {
            Ok(()) => {
                self.consecutive_surface_errors = 0;
            }
            Err(SurfaceError::DeviceLost) => {
                log::error!("GPU device lost; skipping further redraw retries");
            }
            Err(err) => {
                self.consecutive_surface_errors = self.consecutive_surface_errors.saturating_add(1);
                self.force_full_redraw = true;
                if self.consecutive_surface_errors <= 3 {
                    log::debug!("frame dropped, forcing full repaint next frame: {err:?}");
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                } else {
                    log::warn!(
                        "surface error persisted across {} consecutive frames ({err:?}); \
                         pausing automatic redraw retries until next resize/event",
                        self.consecutive_surface_errors
                    );
                }
            }
        }

        // Startup benchmark: log time-to-first-frame once, then kick off the
        // deferred ASCII prewarm so it runs after the window is already visible.
        if !self.first_frame_done {
            self.first_frame_done = true;
            log::info!(
                "glassy time-to-first-frame: {:.1} ms",
                self.started.elapsed().as_secs_f64() * 1000.0
            );
            renderer.prewarm_ascii();
        }

        // If the glyph atlas overflowed and was repacked this frame, every cached
        // glyph's UVs changed; persisted rows now hold stale UVs. Force a full
        // rebuild and schedule one more frame to repaint cleanly.
        if renderer.pull_atlas_reset() {
            self.force_full_redraw = true;
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }

        // Move the minimap cache back now the renderer borrow has ended.
        self.minimap_cache = minimap_cache;

        self.dirty = false;

        // Apply settings-form interactions now the renderer borrow has ended, so
        // opacity / font / theme preview live and Save/Close take effect. Deferred
        // here (after present) because applying mutates `self.renderer`/config.
        if let Some(ev) = settings_events {
            self.apply_settings_events(ev);
        }

        // The menu click result from gui::menu is used to provide visual feedback
        // only; the actual invocation happens in the MouseInput handler via
        // `menu_hit_test` (which now uses pixel coordinates matching the drawn panel).
        let _ = menu_clicked_action;

        // Apply confirm-close modal result (renderer borrow has ended here).
        if let Some(result) = confirm_result {
            use chrome::ConfirmCloseResult::*;
            match result {
                Confirm => {
                    // User confirmed: actually perform the close.
                    let pending = self.confirm_close.take();
                    self.force_full_redraw = true;
                    // We need an event_loop reference to close; since we can't
                    // get it from here, queue it as a deferred action. For now
                    // we set a flag that the next event will pick up.
                    // NOTE: This is handled by a deferred field read in event_loop.rs.
                    // See `pending_confirm_close` logic.
                    match pending {
                        Some(ConfirmClose::ActiveTab) => {
                            // We can't call event_loop here; use a flag.
                            self.confirm_close = Some(ConfirmClose::ActiveTab);
                            self.pending_confirm_execute = true;
                        }
                        Some(ConfirmClose::ActivePane) => {
                            self.confirm_close = Some(ConfirmClose::ActivePane);
                            self.pending_confirm_execute = true;
                        }
                        None => {}
                    }
                }
                Cancel => {
                    self.confirm_close = None;
                    self.force_full_redraw = true;
                }
                Pending => {}
            }
        }
    }
}
