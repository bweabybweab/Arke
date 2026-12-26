// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! The file list's insets (#448), after File Explorer: the rows (and the column header over
//! them) start a little in from the sidebar, so a marquee started beside it starts in empty
//! space, and a row's highlight stays inside the row so neighbouring highlights keep a gap.

use super::*;
use crate::settings::{Density, SettingsStore};
use crate::theme;
use gpui::{Bounds, Modifiers, MouseButton, Pixels, point, px};

/// Each density with the rows' left inset from the paper's edge and the highlight's inset at
/// the top and bottom of its row.
const DENSITIES: [(Density, f32, f32); 3] = [
    (Density::Standard, 16., 2.),
    (Density::Compact, 12., 1.),
    (Density::Comfortable, 20., 2.),
];

fn set_density(cx: &mut VisualTestContext, density: Density) {
    cx.update(|_, cx| {
        SettingsStore::global(cx).update(cx, |s, cx| s.update(|st| st.density = density, cx));
    });
    cx.run_until_parked();
}

fn drawn(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} not drawn"))
}

fn near(a: Pixels, b: f32) -> bool {
    (a - px(b)).abs() < px(0.5)
}

/// A workspace showing a folder of a few files, wide enough for the Details columns.
fn open_list(cx: &mut TestAppContext) -> (Entity<Explorer>, &mut VisualTestContext) {
    let fs = FakeFs::new();
    fs.insert_many(r"C:\i", 6);
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::default(), r"C:\i");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\i"));
    cx.simulate_resize(gpui::size(px(1400.), px(800.)));
    cx.run_until_parked();
    (view, cx)
}

#[gpui::test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn alternate_details_rows_follow_item_order(cx: &mut TestAppContext) {
    use crate::explorer::ViewMode;
    use gpui::{ScrollDelta, ScrollEvent};
    let fs = FakeFs::new();
    let files = (0..60)
        .map(|i| file(&format!("file-{i:02}.txt"), 60 - i))
        .collect();
    fs.insert_dir(r"C:\rows", files);
    let (view, cx) = setup(cx, fs, Arc::default(), r"C:\rows");
    wait_until(cx, &view, "load", loaded(r"C:\rows"));
    cx.simulate_resize(gpui::size(px(1300.), px(700.)));
    let set = |cx: &mut VisualTestContext, stripes, groups| {
        cx.update(|_, cx| {
            SettingsStore::global(cx).update(cx, |s, cx| {
                s.update(
                    |s| {
                        s.alternate_details_rows = stripes;
                        s.group_rows = groups;
                    },
                    cx,
                );
            });
        });
        cx.run_until_parked();
    };
    let gray = theme::alternate_row();
    assert_ne!(gray, theme::wash());
    let striped = |cx: &mut VisualTestContext| {
        assert!(!paints_fill(cx, "row-wash-0", gray));
        assert!(paints_fill(cx, "row-wash-1", gray));
        assert!(!paints_fill(cx, "row-wash-2", gray));
    };
    set(cx, true, false);
    striped(cx);
    let row = drawn(cx, "row-1");
    let beside = point(row.left() - px(4.), row.center().y);
    cx.simulate_mouse_move(row.center(), None, Modifiers::none());
    cx.run_until_parked();
    assert!(paints_fill(cx, "row-wash-1", theme::wash()));
    cx.simulate_click(row.center(), Modifiers::none());
    cx.run_until_parked();
    assert!(paints_fill(cx, "row-wash-1", theme::list_selection(true)));
    cx.simulate_mouse_move(beside, None, Modifiers::none());
    cx.simulate_click(beside, Modifiers::none());
    cx.run_until_parked();
    striped(cx);

    let scroll = |cx: &mut VisualTestContext, rows: f32| {
        cx.simulate_event(ScrollEvent {
            position: beside,
            delta: ScrollDelta::Pixels(point(px(0.), row.size.height * rows)),
            ..ScrollEvent::default()
        });
        cx.run_until_parked();
    };
    let before = drawn(cx, "row-5");
    assert!(paints_fill(cx, "row-wash-5", gray));
    scroll(cx, -3.);
    assert_eq!(
        drawn(cx, "row-5").top(),
        before.top() - row.size.height * 3.
    );
    assert!(paints_fill(cx, "row-wash-5", gray));
    assert!(!paints_fill(cx, "row-wash-4", gray));
    scroll(cx, 3.);
    let by_size = SortSpec::by(SortColumn::Size, true, false);
    view.update(cx, |v, cx| v.set_sort(by_size, cx));
    wait_until(cx, &view, "sort", |v| {
        v.model.as_ref().is_some_and(|m| m.sorted_by == by_size)
    });
    // Sorting and changing views keep the cursor visible, not necessarily the first row.
    cx.simulate_keystrokes("home");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(drawn(cx, "row-1").contains(&drawn(cx, "name:file-58.txt").center()));
    striped(cx);
    set(cx, true, true);
    assert!(view.update(cx, |v, _| v.groups().is_some()));
    assert!(drawn(cx, "row-1").top() > row.top());
    striped(cx);
    set(cx, true, false);
    for mode in [ViewMode::List, ViewMode::Columns, ViewMode::Details] {
        view.update(cx, |v, cx| v.pick_view_mode(mode, cx));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert_eq!(view.update(cx, |v, _| v.view_mode), mode);
        assert_eq!(
            paints_fill(cx, "row-wash-1", gray),
            mode == ViewMode::Details,
            "{mode:?}"
        );
    }
    set(cx, false, false);
    assert!(!paints_fill(cx, "row-wash-1", gray));
}

/// Rows keep their height (pitch); their highlight is as wide as the row but inset at its top
/// and bottom, so two neighbouring highlights show a gap of twice the inset. The rows start the
/// density's inset in from the paper's left edge, which touches the sidebar.
#[gpui::test]
fn row_highlights_are_inset_and_rows_start_in_from_the_sidebar(cx: &mut TestAppContext) {
    let (view, cx) = open_list(cx);
    for (density, inset, wash) in DENSITIES {
        set_density(cx, density);
        assert_eq!(theme::list_inset(), px(inset), "{density:?}");
        assert_eq!(theme::row_wash_inset(), px(wash), "{density:?}");
        let pitch = f32::from(view.update(cx, |v, _| v.row_height()));
        let paper = drawn(cx, "paper");
        let (row0, row1) = (drawn(cx, "row-0"), drawn(cx, "row-1"));
        let (wash0, wash1) = (drawn(cx, "row-wash-0"), drawn(cx, "row-wash-1"));
        assert!(near(row0.size.height, pitch), "{density:?}: {row0:?}");
        assert!(near(row1.top() - row0.top(), pitch), "{density:?}");
        assert!(
            near(row0.left() - paper.left(), inset),
            "{density:?}: rows start {:?} in from the paper",
            row0.left() - paper.left()
        );
        assert!(near(wash0.left() - row0.left(), 0.), "{density:?}");
        assert!(near(wash0.right() - row0.right(), 0.), "{density:?}");
        assert!(
            near(wash0.top() - row0.top(), wash),
            "{density:?}: {wash0:?} in {row0:?}"
        );
        assert!(
            near(row0.bottom() - wash0.bottom(), wash),
            "{density:?}: {wash0:?} in {row0:?}"
        );
        assert!(
            near(wash1.top() - wash0.bottom(), 2. * wash),
            "{density:?}: gap between highlights"
        );
    }
}

/// The column header moves with the rows: its columns start where the rows' do.
#[gpui::test]
fn the_header_lines_up_with_the_inset_rows(cx: &mut TestAppContext) {
    let (_view, cx) = open_list(cx);
    for (density, _, _) in DENSITIES {
        set_density(cx, density);
        let header = drawn(cx, "details-header-type");
        let cell = drawn(cx, "cell-type");
        assert!(
            near(header.left() - cell.left(), 0.),
            "{density:?}: Type header at {:?}, its cells at {:?}",
            header.left(),
            cell.left()
        );
        assert!(near(header.size.width - cell.size.width, 0.), "{density:?}");
    }
}

/// The left inset is empty space: a click there selects nothing (and clears the selection), a
/// marquee starts there. The gap between two highlights is still part of the rows: a click in it
/// selects the row above it.
#[gpui::test]
fn the_left_inset_is_empty_space(cx: &mut TestAppContext) {
    let (view, cx) = open_list(cx);
    for (density, inset, wash) in DENSITIES {
        set_density(cx, density);
        let list = view.update(cx, |v, _| v.list_bounds_for_test());
        let row0 = drawn(cx, "row-0");
        let row = row0.size.height;
        let beside = |r: f32| point(row0.left() - px(inset / 2.), row0.top() + row * (r + 0.5));
        assert!(
            beside(0.).x > list.left(),
            "{density:?}: inside the list {list:?}"
        );
        // In the gap below row 2's highlight: still row 2.
        let gap = point(
            row0.left() + px(200.),
            row0.top() + row * 3. - px(wash / 2.),
        );
        cx.simulate_click(gap, Modifiers::none());
        assert_eq!(
            view.update(cx, |v, _| selected_names(v)).len(),
            1,
            "{density:?}"
        );
        cx.simulate_click(beside(2.), Modifiers::none());
        assert!(
            view.update(cx, |v, _| v.selection.is_empty()),
            "{density:?}: a click beside the rows selects nothing"
        );
        // A marquee from beside row 1 to the middle of row 3 selects rows 1 to 3.
        let from = beside(1.);
        let to = point(row0.left() + px(200.), row0.top() + row * 3.5);
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(to, Some(MouseButton::Left), Modifiers::none());
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        assert_eq!(
            view.update(cx, |v, _| selected_names(v)).len(),
            3,
            "{density:?}: the marquee starts in the inset"
        );
        cx.simulate_click(beside(5.), Modifiers::none());
    }
}
