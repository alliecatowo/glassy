//! Unit tests for the App module. Extracted from mod.rs to keep it under 700 lines.

use super::render::shake_forces_full_redraw;
use super::{
    CUSTOM_SEGMENT_TEXT_CAP, CustomSegment, MAX_CUSTOM_SEGMENTS, MenuAction, StripItem,
    WheelAction, actions_to_entries, compact_cwd, compose_window_title, image_dst_size,
    motion_button, move_in_order, remove_custom_segment, split_indicator, strip_item_at,
    strip_layout_ex, tab_tag_reserve, upsert_custom_segment, wheel_action,
};
use crate::gui::MenuEntry;

/// Test shim: the simple 4-arg layout used by the older tests (0 tag reserve,
/// first tab active). Production paths call `strip_layout_ex` directly.
fn strip_layout(
    tabs: &[(&str, bool, bool)],
    bar_w: f32,
    bar_h: f32,
    cell_w: f32,
) -> Vec<super::StripSeg> {
    strip_layout_ex(tabs, bar_w, bar_h, cell_w, 0.0, 0, 0.0, false)
}

#[test]
fn menu_paste_with_open_overlay_never_reaches_child() {
    // Edit > Paste / ⌘V arrives via `run_key_action`, skipping the keyboard
    // overlay checks, so routing must keep it out of the shell (and away from
    // the macOS image-to-PNG path) whenever an overlay owns input.
    use super::keys::{PasteTarget, paste_target};
    assert_eq!(paste_target(false, false, false, false), PasteTarget::Child);
    assert_eq!(
        paste_target(true, false, false, false),
        PasteTarget::Palette
    );
    assert_eq!(paste_target(false, true, false, false), PasteTarget::Search);
    assert_eq!(
        paste_target(false, false, true, false),
        PasteTarget::Consume
    );
    assert_eq!(paste_target(false, false, false, true), PasteTarget::Rename);
    // Same precedence as `handle_keyboard_parts`: palette > find > hints > rename.
    assert_eq!(paste_target(true, true, true, true), PasteTarget::Palette);
    assert_eq!(paste_target(false, true, true, true), PasteTarget::Search);
    assert_eq!(paste_target(false, false, true, true), PasteTarget::Consume);
    for bits in 1u8..16 {
        let t = paste_target(bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0);
        assert_ne!(
            t,
            PasteTarget::Child,
            "overlay state {bits:04b} leaked to child"
        );
    }
}

#[test]
fn context_menu_entries_group_with_separators() {
    // The rich right-click menu, with no selection: Copy is present but
    // disabled; separators fall on every group boundary (clipboard | buffer |
    // layout | app).
    let items = [
        MenuAction::Copy,
        MenuAction::Paste,
        MenuAction::SelectAll,
        MenuAction::ClearScrollback,
        MenuAction::Search,
        MenuAction::SplitRight,
        MenuAction::SplitDown,
        MenuAction::NewTab,
        MenuAction::Settings,
        MenuAction::Help,
    ];
    let entries = actions_to_entries(&items, false);
    // Item count preserved; 3 group boundaries among these → 3 separators.
    let item_count = entries
        .iter()
        .filter(|e| matches!(e, MenuEntry::Item { .. }))
        .count();
    let sep_count = entries
        .iter()
        .filter(|e| matches!(e, MenuEntry::Separator))
        .count();
    assert_eq!(item_count, items.len());
    assert_eq!(sep_count, 3);
    // First item is Copy, disabled because has_selection=false.
    match &entries[0] {
        MenuEntry::Item { label, enabled, .. } => {
            assert_eq!(*label, "Copy");
            assert!(!*enabled);
        }
        _ => panic!("first entry should be the Copy item"),
    }
    // With a selection, Copy is enabled.
    let entries_sel = actions_to_entries(&items, true);
    match &entries_sel[0] {
        MenuEntry::Item { enabled, .. } => assert!(*enabled),
        _ => panic!("first entry should be the Copy item"),
    }
}

#[test]
fn hamburger_menu_groups_layout_and_destructive() {
    // The hamburger is now the grouped set:
    //   New tab / Split right / Split down    (group 2)
    // | Command palette / Settings / Help     (group 3)
    // | Toggle quake                          (group 4)
    // | About                                 (group 5)
    // | Close tab                             (group 6, destructive)
    // The standalone ?/⚙ strip buttons were folded IN, so Settings + Help now
    // live here. Four group boundaries → exactly four separators.
    let entries = actions_to_entries(MenuAction::ALL, false);
    let item_count = entries
        .iter()
        .filter(|e| matches!(e, MenuEntry::Item { .. }))
        .count();
    let sep_count = entries
        .iter()
        .filter(|e| matches!(e, MenuEntry::Separator))
        .count();
    assert_eq!(item_count, MenuAction::ALL.len());
    assert_eq!(sep_count, 4);
    // The last entry is the destructive Close-tab item.
    match entries.last() {
        Some(MenuEntry::Item { label, .. }) => assert_eq!(*label, "Close tab"),
        _ => panic!("hamburger must end with Close tab"),
    }
    // Settings + Help + the command palette + quake toggle + About are all in
    // the hamburger now (the standalone ?/⚙ buttons were folded in).
    let labels: Vec<&str> = entries
        .iter()
        .filter_map(|e| match e {
            MenuEntry::Item { label, .. } => Some(*label),
            _ => None,
        })
        .collect();
    assert!(labels.contains(&"Settings"));
    assert!(labels.contains(&"Help / keys"));
    assert!(labels.contains(&"Command palette"));
    assert!(labels.contains(&"Toggle quake"));
    assert!(labels.contains(&"About"));
}

#[test]
fn settings_focus_order_matches_gui_ids_and_is_distinct() {
    use crate::gui;
    let order = super::App::settings_focus_order();
    // Each entry must equal the corresponding form widget id (build_settings).
    assert_eq!(order[0], gui::id("settings/font_size"));
    assert_eq!(order[1], gui::id("settings/opacity"));
    assert_eq!(order[2], gui::id("settings/bell"));
    assert_eq!(order[3], gui::id("settings/theme"));
    assert_eq!(order[4], gui::id("settings/font_family"));
    assert_eq!(order[5], gui::id("settings/scrollback"));
    assert_eq!(order[6], gui::id("settings/padding"));
    assert_eq!(order[7], gui::id("settings/status_bar"));
    assert_eq!(order[8], gui::id("settings/pane_headers"));
    assert_eq!(order[9], gui::id("settings/tab_bar"));
    assert_eq!(order[10], gui::id("settings/follow_system"));
    assert_eq!(order[11], gui::id("settings/ligatures"));
    assert_eq!(order[12], gui::id("settings/restore_session"));
    assert_eq!(order[13], gui::id("settings/word_separator"));
    assert_eq!(order[14], gui::id("settings/font_features"));
    assert_eq!(order[15], gui::id("settings/cursor_style"));
    assert_eq!(order[16], gui::id("settings/cursor_blink"));
    assert_eq!(order[17], gui::id("settings/window_effect"));
    assert_eq!(order[18], gui::id("settings/config"));
    assert_eq!(order[19], gui::id("settings/save"));
    for (i, a) in order.iter().enumerate() {
        for b in order.iter().skip(i + 1) {
            assert_ne!(a, b);
        }
    }
}

#[test]
fn move_in_order_reorders() {
    let mut v = vec![10, 20, 30, 40];
    move_in_order(&mut v, 0, 2); // drag first to index 2
    assert_eq!(v, vec![20, 30, 10, 40]);
    move_in_order(&mut v, 3, 0); // drag last to front
    assert_eq!(v, vec![40, 20, 30, 10]);
    move_in_order(&mut v, 1, 1); // no-op
    assert_eq!(v, vec![40, 20, 30, 10]);
    move_in_order(&mut v, 9, 0); // out of range: no-op
    assert_eq!(v, vec![40, 20, 30, 10]);
}

#[test]
fn background_exit_prunes_tab_order() {
    use super::input::remove_from_tab_order;
    let mut order = vec![0, 1, 2];
    // Background tab 1 exits: its id leaves the order, neighbours keep position.
    assert!(remove_from_tab_order(&mut order, 1));
    assert_eq!(order, vec![0, 2]);
    // Unknown / already-removed id is a no-op.
    assert!(!remove_from_tab_order(&mut order, 1));
    assert_eq!(order, vec![0, 2]);
    // Removing a non-active tab never empties the order below the active tab.
    assert!(remove_from_tab_order(&mut order, 2));
    assert_eq!(order, vec![0]);
}

use alacritty_terminal::term::TermMode;

use super::os_title;
const CW: f32 = 8.0; // a representative monospace cell width for layout tests
const BH: f32 = 34.0; // tab-bar height

#[test]
fn strip_hit_test_matches_layout() {
    // Two tabs (tab 1 active) + their ✕ + a + button + right-hand ?/*/#. The
    // hit-test resolves to the same items the painter draws (pixel rects).
    let segs = strip_layout(
        &[("zsh", true, false), ("vim", false, false)],
        1200.0,
        BH,
        CW,
    );
    // Probe each tab body at its center and its close box, plus the controls.
    let center = |it: StripItem| {
        segs.iter().find(|s| s.item == it).map(|s| {
            let r = s.rect;
            (r.x + r.w * 0.5, r.y + r.h * 0.5)
        })
    };
    let (tx0, ty0) = center(StripItem::Tab(0)).unwrap();
    assert_eq!(strip_item_at(&segs, tx0, ty0), Some(StripItem::Tab(0)));
    let (cx0, cy0) = center(StripItem::TabClose(0)).unwrap();
    // The close box wins over its tab body (tested in reverse order).
    assert_eq!(strip_item_at(&segs, cx0, cy0), Some(StripItem::TabClose(0)));
    let (tx1, ty1) = center(StripItem::Tab(1)).unwrap();
    assert_eq!(strip_item_at(&segs, tx1, ty1), Some(StripItem::Tab(1)));
    let (nx, ny) = center(StripItem::NewTab).unwrap();
    assert_eq!(strip_item_at(&segs, nx, ny), Some(StripItem::NewTab));
    // The standalone Help/Settings buttons were folded into the hamburger; only
    // the ≡ menu remains as a standalone right-hand control (besides +).
    let (mx, my) = center(StripItem::Menu).unwrap();
    assert_eq!(strip_item_at(&segs, mx, my), Some(StripItem::Menu));
    // Below the bar there are no items.
    assert_eq!(strip_item_at(&segs, tx0, BH + 5.0), None);
}

#[test]
fn single_tab_has_no_close() {
    // One tab is a single wide chip — no ✕ (closing it = quit).
    let segs = strip_layout(&[("shell", true, false)], 1000.0, BH, CW);
    assert!(segs.iter().any(|s| s.item == StripItem::Tab(0)));
    assert!(
        !segs
            .iter()
            .any(|s| matches!(s.item, StripItem::TabClose(_)))
    );
    let title = &segs
        .iter()
        .find(|s| s.item == StripItem::Tab(0))
        .unwrap()
        .label;
    assert_eq!(title, "shell");
}

#[test]
fn strip_layout_carries_titles_by_position() {
    // Each chip carries its raw title in stable display position; the numeric
    // prefix is added at paint time, so the label is just the title here.
    let segs = strip_layout(&[("a", false, false), ("b", true, false)], 1200.0, BH, CW);
    let lbl = |it| {
        segs.iter()
            .find(|s| s.item == it)
            .map(|s| s.label.clone())
            .unwrap()
    };
    assert_eq!(lbl(StripItem::Tab(0)), "a");
    assert_eq!(lbl(StripItem::Tab(1)), "b");
}

#[test]
fn new_tab_button_sits_after_the_tabs() {
    // The + must render to the RIGHT of the last tab chip, not before the first.
    let segs = strip_layout(&[("a", true, false), ("b", false, false)], 1200.0, BH, CW);
    let plus_x = segs
        .iter()
        .find(|s| s.item == StripItem::NewTab)
        .map(|s| s.rect.x)
        .expect("a + button");
    let last_tab_right = segs
        .iter()
        .filter_map(|s| match s.item {
            StripItem::Tab(_) => Some(s.rect.x + s.rect.w),
            _ => None,
        })
        .fold(0.0_f32, f32::max);
    assert!(
        plus_x >= last_tab_right - 0.5,
        "+ ({plus_x}) must be at/after the last tab right edge ({last_tab_right})"
    );
}

#[test]
fn many_tabs_stop_shrinking_at_min_width_and_scroll() {
    // 30 tabs on a narrow bar: each chip must be >= TAB_MIN_W (no infinite
    // squeeze), so the strip overflows and only a subset is laid out (scrolled).
    use super::TAB_MIN_W;
    let tabs: Vec<(&str, bool, bool)> = (0..30)
        .map(|i| {
            if i == 0 {
                ("a", true, false)
            } else {
                ("x", false, false)
            }
        })
        .collect();
    let segs = strip_layout_ex(&tabs, 900.0, BH, CW, 0.0, 0, 0.0, false);
    let widths: Vec<f32> = segs
        .iter()
        .filter_map(|s| matches!(s.item, StripItem::Tab(_)).then_some(s.rect.w))
        .collect();
    assert!(!widths.is_empty());
    for w in &widths {
        assert!(*w >= TAB_MIN_W - 0.5, "chip {w} below TAB_MIN_W");
    }
    // Overflow: not all 30 chips fit.
    assert!(
        widths.len() < 30,
        "expected overflow, got {} chips",
        widths.len()
    );
}

#[test]
fn scroll_keeps_active_tab_visible() {
    // The active tab is far to the right; the layout must scroll so it appears.
    let mut tabs: Vec<(&str, bool, bool)> = (0..30).map(|_| ("x", false, false)).collect();
    tabs[27] = ("active", true, false);
    let segs = strip_layout_ex(&tabs, 900.0, BH, CW, 0.0, 27, 0.0, false);
    assert!(
        segs.iter().any(|s| s.item == StripItem::Tab(27)),
        "active tab (27) must be laid out (scrolled into view)"
    );
}

#[test]
fn tag_reserve_keeps_tabs_left_of_counter() {
    // With a tag reserve, no tab chip and no + button may extend into the
    // reserved right-hand band (where the "N tabs" counter is drawn).
    let reserve = tab_tag_reserve(9, CW);
    assert!(reserve > 0.0);
    let tabs: Vec<(&str, bool, bool)> = (0..9).map(|_| ("t", false, false)).collect();
    let bar_w = 1000.0;
    let segs = strip_layout_ex(&tabs, bar_w, BH, CW, reserve, 0, 0.0, false);
    // The right controls start at bar_w - (n controls)*CTRL - gap; the counter sits
    // to their left within `reserve`. `counter_left` is where the reserved band
    // begins. Tab chips must START (left edge) inside the tab band, and the `+`
    // must END before the reserved band. (A scrolled-off tab whose LEFT edge is in
    // the band is culled; a partially-visible right-edge tab may still extend under
    // the controls, which paint on top of it and win hit-tests — pre-existing
    // scroll behavior, not what this guard is about.)
    let n_ctrl = super::right_control_items(false).len() as f32;
    let counter_left = bar_w - super::CTRL_BTN * n_ctrl - super::TAB_GAP - reserve;
    for s in &segs {
        match s.item {
            StripItem::NewTab => assert!(
                s.rect.x + s.rect.w <= counter_left + 1.0,
                "+ overruns the counter band"
            ),
            StripItem::Tab(_) => assert!(
                s.rect.x <= counter_left,
                "{:?} starts inside the counter band",
                s.item
            ),
            _ => {}
        }
    }
}

#[test]
fn tab_tag_reserve_is_zero_for_single_tab() {
    assert_eq!(tab_tag_reserve(1, CW), 0.0);
    assert!(tab_tag_reserve(2, CW) > 0.0);
}

#[test]
fn split_indicator_glyphs() {
    assert_eq!(split_indicator(1), "");
    assert_eq!(split_indicator(0), "");
    assert_eq!(split_indicator(2), "◫");
    assert_eq!(split_indicator(3), "▦");
    assert_eq!(split_indicator(9), "▦");
}

#[test]
fn compose_window_title_variants() {
    assert_eq!(
        compose_window_title("vim", Some("~/proj"), None),
        "vim — ~/proj"
    );
    assert_eq!(compose_window_title("vim", None, None), "vim");
    assert_eq!(
        compose_window_title("zsh", Some("~/p"), Some(3)),
        "zsh — ~/p · 3 tabs"
    );
    // count of 1 adds no suffix; empty primary falls back to glassy.
    assert_eq!(compose_window_title("zsh", None, Some(1)), "zsh");
    assert_eq!(compose_window_title("", None, None), "Glassy");
}

#[test]
fn compact_cwd_collapses_home_and_shortens() {
    // Absolute deep path keeps the last two components with a leading ellipsis.
    let p = std::path::Path::new("/usr/local/share/glassy");
    assert_eq!(compact_cwd(p), "…/share/glassy");
    // Shallow absolute path is kept verbatim.
    assert_eq!(compact_cwd(std::path::Path::new("/etc")), "/etc");
}

#[test]
fn os_title_is_printable_ascii_only() {
    // CJK / emoji / Nerd-Font icons / dingbats are dropped (tofu-proof).
    assert_eq!(os_title("vim  src/main.rs"), "vim src/main.rs");
    assert_eq!(os_title("✻ thinking…"), "thinking");
    assert_eq!(os_title("日本語 build"), "build");
    assert_eq!(os_title("   "), "Glassy");
    assert_eq!(os_title(""), "Glassy");
    // No char in the output is ever non-ASCII-graphic-or-space.
    let t = os_title("a\u{f00c}b 😀 c");
    assert!(t.chars().all(|c| c.is_ascii_graphic() || c == ' '));
}

#[test]
fn wheel_normal_screen_scrolls_scrollback() {
    assert_eq!(wheel_action(TermMode::empty()), WheelAction::Scrollback);
}

#[test]
fn image_size_native_when_unsized() {
    assert_eq!(image_dst_size(0, 0, 64, 32, 10.0, 20.0), (64.0, 32.0));
}

#[test]
fn image_size_exact_cell_box_when_both_given() {
    // 4 cols x 3 rows at a 10x20 cell box.
    assert_eq!(image_dst_size(4, 3, 64, 32, 10.0, 20.0), (40.0, 60.0));
}

#[test]
fn image_size_preserves_aspect_with_one_dim() {
    // 2:1 image, only cols=20 at cell_w=10 -> 200px wide, 100px tall (2:1).
    assert_eq!(image_dst_size(20, 0, 64, 32, 10.0, 20.0), (200.0, 100.0));
    // 2:1 image, only rows=5 at cell_h=20 -> 100px tall, 200px wide (2:1).
    assert_eq!(image_dst_size(0, 5, 64, 32, 10.0, 20.0), (200.0, 100.0));
}

#[test]
fn wheel_alt_screen_emits_arrows() {
    // bat/less/vim without mouse: alt screen, no mouse reporting.
    assert_eq!(wheel_action(TermMode::ALT_SCREEN), WheelAction::Arrows);
}

#[test]
fn wheel_mouse_mode_reports_to_app() {
    // vim with `mouse=a`, htop, claude: app owns the wheel.
    assert_eq!(
        wheel_action(TermMode::MOUSE_REPORT_CLICK),
        WheelAction::Report
    );
    assert_eq!(
        wheel_action(TermMode::ALT_SCREEN | TermMode::MOUSE_MOTION),
        WheelAction::Report
    );
}

#[test]
fn hover_reports_only_under_any_motion() {
    // Any-motion (1003) reports bare moves (id 3) -> drives hover highlight.
    assert_eq!(motion_button(TermMode::MOUSE_MOTION, None), Some(3));
    // Button-motion (1002) stays silent without a held button.
    assert_eq!(motion_button(TermMode::MOUSE_DRAG, None), None);
    // Click-only (1000) never reports motion.
    assert_eq!(motion_button(TermMode::MOUSE_REPORT_CLICK, None), None);
    assert_eq!(motion_button(TermMode::empty(), None), None);
}

#[test]
fn drag_reports_held_button_under_motion_modes() {
    assert_eq!(motion_button(TermMode::MOUSE_DRAG, Some(0)), Some(0));
    assert_eq!(motion_button(TermMode::MOUSE_MOTION, Some(2)), Some(2));
    // Click-only mode does not report drags.
    assert_eq!(motion_button(TermMode::MOUSE_REPORT_CLICK, Some(0)), None);
}

// ---- Power Mode screen-shake settle transition --------------------------
//
// `shake_forces_full_redraw` drives whether `render()` forces a full grid
// rebuild this frame. A live shake always forces one; the settle frame (the
// exact frame `shake_offset()` clamps to zero) must force exactly one more,
// or rows not otherwise re-dirtied that frame keep their stale shaken-origin
// quads (see `was_shaking`'s doc comment in `app/mod.rs`).

#[test]
fn shake_forces_redraw_while_actively_shaking() {
    assert!(shake_forces_full_redraw(true, true));
    assert!(shake_forces_full_redraw(true, false));
}

#[test]
fn shake_forces_one_last_redraw_on_settle_frame() {
    // shaking just became false, but the previous frame was still shaking.
    assert!(shake_forces_full_redraw(false, true));
}

#[test]
fn shake_does_not_force_redraw_at_rest() {
    // Neither this frame nor the last was shaking: no extra redraw forced,
    // preserving the incremental (0%-idle) path.
    assert!(!shake_forces_full_redraw(false, false));
}

// ---- WindowEffect settings-cycle off-by-one -----------------------------
//
// `settings_advance_focused`/`settings_activate_focused` step the segmented
// Window Effect control via `(cur + dir).rem_euclid(9)` (app/settings.rs).
// `WindowEffect` has 9 variants (index 0..=8, Custom = 8); the old
// `rem_euclid(8)` made Custom unreachable by cycling. These tests exercise
// the same modulus arithmetic directly (no `App` instance needed).

#[test]
fn window_effect_cycle_visits_all_nine_variants() {
    use crate::renderer::WindowEffect;

    let mut seen = std::collections::HashSet::new();
    let mut cur = 0i32;
    for _ in 0..9 {
        seen.insert(cur);
        cur = (cur + 1).rem_euclid(9);
    }
    assert_eq!(
        seen.len(),
        9,
        "cycling forward 9 steps must visit every index"
    );
    assert_eq!(cur, 0, "9 steps of +1 must wrap back to the start");
    // Every visited index must resolve to a valid variant — in particular
    // index 8 (Custom), which `rem_euclid(8)` could never reach.
    assert!(
        seen.iter()
            .any(|&i| WindowEffect::from_index(i as usize) == WindowEffect::Custom),
        "Custom (index 8) must be reachable by forward cycling"
    );
}

#[test]
fn window_effect_cycle_backward_from_zero_reaches_custom() {
    // Left-arrow at None (index 0) must wrap to Custom (index 8), matching
    // the settings.rs comment ("wrap with rem_euclid so Left at 0 lands on
    // Custom").
    let cur = 0i32;
    let prev = (cur - 1).rem_euclid(9);
    assert_eq!(prev, 8);
    assert_eq!(
        crate::renderer::WindowEffect::from_index(prev as usize),
        crate::renderer::WindowEffect::Custom
    );
}

// --- w15: custom status-bar segments (glassy @ set-segment/clear-segment) --

#[test]
fn upsert_custom_segment_inserts_and_updates_in_place() {
    let mut segs: Vec<CustomSegment> = Vec::new();
    upsert_custom_segment(&mut segs, "build", "building...").unwrap();
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0].id, "build");
    assert_eq!(segs[0].text, "building...");

    // Re-setting the same id updates in place — no duplicate, same position.
    upsert_custom_segment(&mut segs, "build", "done").unwrap();
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0].text, "done");

    // A second distinct id appends, preserving insertion order (render order).
    upsert_custom_segment(&mut segs, "ci", "2 running").unwrap();
    assert_eq!(segs.len(), 2);
    assert_eq!(segs[0].id, "build");
    assert_eq!(segs[1].id, "ci");
}

#[test]
fn upsert_custom_segment_enforces_max_cap() {
    let mut segs: Vec<CustomSegment> = Vec::new();
    for i in 0..MAX_CUSTOM_SEGMENTS {
        upsert_custom_segment(&mut segs, &format!("seg{i}"), "x").unwrap();
    }
    assert_eq!(segs.len(), MAX_CUSTOM_SEGMENTS);

    // A new (not-yet-present) id past the cap is rejected, store unchanged.
    let err = upsert_custom_segment(&mut segs, "one-too-many", "x").unwrap_err();
    assert!(err.contains("too many"));
    assert_eq!(segs.len(), MAX_CUSTOM_SEGMENTS);

    // Updating an EXISTING id at full capacity still succeeds (no cap check
    // on updates, only on growing the set).
    upsert_custom_segment(&mut segs, "seg0", "updated").unwrap();
    assert_eq!(segs.len(), MAX_CUSTOM_SEGMENTS);
    assert_eq!(segs[0].text, "updated");
}

#[test]
fn upsert_custom_segment_truncates_long_text() {
    let mut segs: Vec<CustomSegment> = Vec::new();
    let long = "x".repeat(CUSTOM_SEGMENT_TEXT_CAP * 2);
    upsert_custom_segment(&mut segs, "id", &long).unwrap();
    assert_eq!(segs[0].text.chars().count(), CUSTOM_SEGMENT_TEXT_CAP);
}

#[test]
fn remove_custom_segment_is_idempotent() {
    let mut segs: Vec<CustomSegment> = Vec::new();
    upsert_custom_segment(&mut segs, "build", "x").unwrap();
    remove_custom_segment(&mut segs, "build");
    assert!(segs.is_empty());
    // Removing an id that isn't (or is no longer) present is a no-op, not a panic.
    remove_custom_segment(&mut segs, "build");
    assert!(segs.is_empty());
}
