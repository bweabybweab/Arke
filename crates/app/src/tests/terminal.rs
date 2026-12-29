// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Terminal surface and workspace behavior with a real VT parser and a recording peer.

use alacritty_terminal::event_loop::Msg;
use arke_platform::pty::TestPeer;
use gpui::{ClipboardItem, Focusable as _, Modifiers, MouseButton, point, px, size};

use super::*;
use crate::terminal::TerminalView;

mod lifetime;
mod menus;

fn activate(ws: &Entity<Workspace>, cx: &mut VisualTestContext, ix: usize) {
    ws.update_in(cx, |ws, window, cx| ws.activate(ix, window, cx));
    kit::settle(cx);
}

fn open(
    ws: &Entity<Workspace>,
    cx: &mut VisualTestContext,
    shell: &FakeShell,
    dir: &Path,
    split: bool,
) -> TestPeer {
    ws.update_in(cx, |ws, window, cx| {
        ws.open_terminal_here(dir.to_owned(), split, window, cx)
    });
    kit::draw_until(cx, "terminal launch", |_| {
        !shell.terminal_peers.lock().is_empty()
    });
    kit::settle(cx);
    shell.terminal_peers.lock().pop().unwrap()
}

#[gpui::test]
fn terminal_placement_preserves_the_source(cx: &mut TestAppContext) {
    use crate::settings::TabLayout;
    let root = tempfile::tempdir().unwrap();
    let first = root.path();
    let second = first.join("second");
    let child = second.join("space ; Ω");
    let shell = Arc::new(FakeShell::default());
    let fs = FakeFs::new();
    fs.insert_dir(first, vec![dir("second"), file("keep.txt", 1)]);
    fs.insert_dir(&second, vec![dir("space ; Ω")]);
    fs.insert_dir(&child, vec![]);
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::clone(&shell), first.to_str().unwrap());
    cx.simulate_resize(size(px(1550.), px(800.)));
    screen::connect(cx);
    let active = |cx: &mut VisualTestContext| ws.read_with(cx, |ws, _| ws.active_view().clone());
    let source = active(cx);
    wait_until(cx, &source, "source", loaded(first.to_str().unwrap()));
    kit::change(cx, |s| {
        s.one_tab_per_folder = true;
        s.tab_layout = TabLayout::Vertical;
    });
    cx.simulate_keystrokes("end");
    let selected = source.read_with(cx, |v, _| selected_name(v));
    assert!(selected.is_some());
    let mut a = open(&ws, cx, &shell, &child, false);
    let host = active(cx);
    assert!(host.read_with(cx, |v, _| v.display_path().is_none() && v.model.is_none()));
    a.output(b"kept-output");
    cx.simulate_input("one");
    let program = first.join("my shell.exe");
    kit::change(cx, |s| s.terminal_shell = Some(program.clone()));
    activate(&ws, cx, 0);
    let b = open(&ws, cx, &shell, &child, false);
    cx.simulate_input("two");
    assert_eq!(bytes(&a), b"one");
    assert_eq!(bytes(&b), b"two");
    assert_eq!(
        *shell.terminal_starts.lock(),
        [(child.clone(), None), (child.clone(), Some(program))]
    );
    assert_eq!(tabs_read(cx).len(), 3);
    activate(&ws, cx, 2);
    assert_eq!(active(cx), host);
    assert!(output(cx, "kept-output"));
    ws.update_in(cx, |ws, window, cx| {
        ws.api_open(second.clone(), false, vec![], window, cx)
    });
    let destination = active(cx);
    wait_until(
        cx,
        &destination,
        "navigation beside terminal",
        loaded(second.to_str().unwrap()),
    );
    let saved = ws.read_with(cx, |ws, cx| ws.session_snapshot(cx));
    assert!(ws.read_with(cx, |ws, cx| ws.session_matches(&saved, cx)));
    assert_eq!(saved.active, 1);
    assert_eq!(saved.tabs.len(), 2);
    assert_eq!(saved.tabs[1].panes, [second.clone()]);
    assert!(
        !serde_json::to_string(&saved)
            .unwrap()
            .contains("kept-output")
    );
    activate(&ws, cx, 0);
    assert_eq!(source.read_with(cx, |v, _| selected_name(v)), selected);
    ws.update_in(cx, |ws, window, cx| ws.split(0, second.clone(), window, cx));
    let right = active(cx);
    wait_until(
        cx,
        &right,
        "second folder",
        loaded(second.to_str().unwrap()),
    );
    let c = open(&ws, cx, &shell, &child, true);
    let mixed = ws.read_with(cx, |ws, _| ws.pane_views());
    assert_ne!(mixed[0], right);
    wait_until(
        cx,
        &mixed[0],
        "duplicated source",
        loaded(second.to_str().unwrap()),
    );
    assert_eq!(shell.terminal_starts.lock().last().unwrap().0, child);
    assert!(ws.read_with(cx, |ws, _| ws.shared_preview_for_test().is_none()));
    let saved = ws.read_with(cx, |ws, cx| ws.session_snapshot(cx));
    assert_eq!(saved.tabs[0].panes, [first.to_owned(), second.clone()]);
    assert_eq!(saved.tabs[1].panes, [second.clone()]);
    assert!(ws.read_with(cx, |ws, cx| ws.session_matches(&saved, cx)));
    cx.dispatch_action(crate::workspace::ToggleSyncBrowsing);
    cx.dispatch_action(crate::workspace::CompareFolders);
    kit::settle(cx);
    for host in &mixed {
        host.read_with(cx, |host, _| {
            assert!(host.pane.peer.is_none());
            assert!(!host.pane.pair_toggles && !host.pane.syncable && !host.pane.comparing);
        });
    }
    activate(&ws, cx, 0);
    assert_eq!(ws.read_with(cx, |ws, _| ws.pane_views()), [source, right]);
    activate(&ws, cx, 1);
    cx.simulate_resize(size(px(590.), px(640.)));
    kit::settle(cx);
    cx.simulate_keystrokes("f6");
    assert_eq!(active(cx), mixed[0]);
    let folder_focus = cx.update(|window, cx| window.focused(cx).unwrap());
    cx.simulate_keystrokes("f6");
    assert_eq!(
        active(cx),
        mixed[0],
        "traversal reaches the folder's other controls"
    );
    assert!(cx.update(|window, _| !folder_focus.is_focused(window)));
    cx.simulate_keystrokes("shift-f6 shift-f6");
    assert_eq!(active(cx), mixed[1]);
    cx.simulate_resize(size(px(1550.), px(800.)));
    kit::settle(cx);
    cx.dispatch_action(crate::workspace::SwapPanes);
    kit::settle(cx);
    assert_eq!(ws.read_with(cx, |ws, _| ws.pane_views())[0], mixed[1]);
    kit::change(cx, |s| s.tab_layout = TabLayout::Horizontal);
    kit::settle(cx);
    assert_eq!(active(cx), mixed[1]);
    cx.simulate_input("preserved");
    assert_eq!(bytes(&c), b"preserved");
    let d = open(&ws, cx, &shell, first, true);
    let right_shell = active(cx);
    assert_eq!(ws.read_with(cx, |ws, _| ws.active_pane()), 1);
    let e = open(&ws, cx, &shell, &second, true);
    assert_eq!(ws.read_with(cx, |ws, _| ws.active_pane()), 0);
    assert_eq!(ws.read_with(cx, |ws, _| ws.pane_views())[1], right_shell);
    cx.simulate_input("left");
    cx.simulate_keystrokes("f6");
    cx.simulate_input("right");
    assert_eq!(bytes(&e), b"left");
    assert_eq!(bytes(&d), b"right");
    kit::change(cx, |s| s.tab_layout = TabLayout::Vertical);
    kit::settle(cx);
    assert_eq!(active(cx), right_shell);
    assert_eq!(shell.terminal_starts.lock().len(), 5);
}

#[gpui::test]
fn terminal_follows_its_host_across_reorder_and_resize(cx: &mut TestAppContext) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let fs = FakeFs::new();
    fs.insert_many(root, 1);
    let shell = Arc::new(FakeShell::default());
    let (ws, cx) = setup_workspace_with(cx, fs, shell.clone(), root.to_str().unwrap());
    cx.simulate_resize(size(px(1500.), px(760.)));
    let source = ws.read_with(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &source, "root", loaded(root.to_str().unwrap()));
    let mut first = open(&ws, cx, &shell, root, false);
    let host = ws.read_with(cx, |ws, _| ws.active_view().clone());
    let state = ws.read_with(cx, |ws, cx| ws.api_state_for_test(cx));
    assert_eq!(state.tabs[1].panes[0].location, crate::api::Location::Other);
    ws.update(cx, |ws, cx| ws.toggle_pin(1, cx));
    assert_eq!(
        ws.read_with(cx, |ws, _| ws.tab_views().nth(1).cloned()),
        Some(host.clone())
    );
    let at = kit::bounds(cx, "tab-0").center();
    let next = kit::bounds(cx, "tab-1");
    cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    tab_drag::move_to(cx, at + point(px(12.), px(1.)));
    let past = point(next.center().x, next.bottom() - px(2.));
    tab_drag::move_to(cx, past);
    tab_drag::release_at(cx, past + point(px(1.), px(0.)), Modifiers::none());
    assert_eq!(
        ws.read_with(cx, |ws, _| ws.tab_views().next().cloned()),
        Some(host)
    );
    activate(&ws, cx, 1);
    // Only resizes from now on would be resizes of the hidden pane.
    assert!(bytes(&first).is_empty());
    first.output(b"behind");
    kit::change(cx, |s| {
        s.tab_layout = crate::settings::TabLayout::Horizontal
    });
    kit::settle(cx);
    let peer = open(&ws, cx, &shell, root, true);
    assert!(kit::drawn(cx, "tab-strip-right"));
    let snapshot = ws.read_with(cx, |ws, cx| ws.session_snapshot(cx));
    assert_eq!(snapshot.tabs.len(), 1);
    assert!(snapshot.split.is_none());
    assert!(ws.read_with(cx, |ws, cx| ws.session_matches(&snapshot, cx)));
    let sized = |peer: &TestPeer| {
        peer.messages
            .try_iter()
            .filter_map(|m| match m {
                Msg::Resize(size) => Some(size),
                _ => None,
            })
            .last()
    };
    let _ = sized(&peer);
    let gutter = kit::bounds(cx, "pane-gutter").center();
    cx.simulate_mouse_down(gutter, MouseButton::Left, Modifiers::none());
    let moved = gutter + point(px(89.), px(0.));
    cx.simulate_mouse_move(moved, MouseButton::Left, Modifiers::none());
    kit::mouse_up_at(cx, moved);
    kit::settle(cx);
    let resized = sized(&peer).unwrap();
    kit::change(cx, |s| s.text_size = Some(150));
    kit::settle(cx);
    let scaled = sized(&peer).unwrap();
    assert!(scaled.num_lines < resized.num_lines && scaled.cell_height > resized.cell_height);
    kit::change(cx, |s| {
        s.terminal_font = crate::theme::mono_font().to_string();
        s.terminal_font_size = 22;
    });
    kit::settle(cx);
    let larger = sized(&peer).unwrap();
    assert!(larger.num_lines < scaled.num_lines && larger.cell_height > scaled.cell_height);
    kit::change(cx, |s| {
        s.terminal_font.clear();
        s.terminal_font_size = 14;
    });
    kit::settle(cx);
    let reset = sized(&peer).unwrap();
    assert_eq!(reset.num_cols, scaled.num_cols);
    assert_eq!(reset.num_lines, scaled.num_lines);
    assert!(sized(&first).is_none(), "a hidden terminal kept its grid");
    screen::connect(cx);
    activate(&ws, cx, 0);
    assert!(output(cx, "behind"));
    assert_eq!(shell.terminal_starts.lock().len(), 2);
}

fn bytes(peer: &TestPeer) -> Vec<u8> {
    let mut out = Vec::new();
    for msg in peer.messages.try_iter() {
        if let Msg::Input(input) = msg {
            out.extend_from_slice(&input);
        }
    }
    out
}

fn output(cx: &mut VisualTestContext, text: &str) -> bool {
    screen::Screen::read(cx)
        .nodes()
        .any(|node| node.value().contains(text))
}

#[gpui::test]
fn terminal_keeps_interactive_state(cx: &mut TestAppContext) {
    arke_core::fs::mark_ui_thread();
    rust_i18n::set_locale("en");
    cx.executor().allow_parking();
    let shell = Arc::new(FakeShell::default());
    let service = shell.clone();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let (view, cx) =
        cx.add_window_view(move |window, cx| TerminalView::new(path, None, service, window, cx));
    cx.update(|window, cx| window.focus(&view.read(cx).focus_handle(cx), cx));
    screen::connect(cx);
    // This view is the whole window in this test; Workspace normally does this.
    cx.update(|window, _| crate::a11y::sync(window));
    kit::draw_until(cx, "first positive terminal layout", |_| {
        !shell.terminal_peers.lock().is_empty()
    });
    let mut peer = shell.terminal_peers.lock().pop().unwrap();
    peer.output(b"\x1b[31mXello\rH\x1b[0m\x1b[5C\xe7");
    peer.output(b"\x95\x8c\x1b]52;c;YWJj\x07");
    kit::wait(cx, "first VT output", |cx| output(cx, "Hello 界"));
    assert!(cx.read_from_clipboard().is_none());
    peer.output(b"\x1b[?1049h\x1b[Hother");
    assert!(output(cx, "other"));
    peer.output(b"\x1b[?1049l");
    assert!(output(cx, "Hello 界"));
    let area = kit::bounds(cx, "terminal-grid");
    let from = area.origin + point(px(1.), px(3.));
    let to = from + point(px(21.), px(0.));
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
    kit::mouse_up_at(cx, to);
    cx.simulate_keystrokes("ctrl-shift-c");
    let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert!(
        copied.starts_with("He") && "Hello".starts_with(&copied),
        "{copied:?}"
    );
    cx.simulate_keystrokes("ctrl-c up tab");
    cx.simulate_input("xy");
    cx.simulate_input_method_text("ä界\u{1f680}", false);
    assert_eq!(bytes(&peer), "\x03\x1b[A\txyä界\u{1f680}".as_bytes());
    peer.output(b"\x1b[?1h");
    kit::settle(cx);
    cx.simulate_keystrokes("up");
    assert_eq!(bytes(&peer), b"\x1bOA");
    cx.write_to_clipboard(ClipboardItem::new_string("a\r\nb\x1b\0".into()));
    cx.simulate_keystrokes("ctrl-shift-v");
    press_as(cx, "Button", &t!("confirm.cancel"));
    assert!(bytes(&peer).is_empty());
    peer.output(b"\x1b[?2004h");
    kit::settle(cx);
    cx.simulate_keystrokes("shift-insert");
    assert_eq!(bytes(&peer), b"\x1b[200~a\nb\x1b[201~");
    cx.simulate_resize(size(px(410.), px(255.)));
    kit::settle(cx);
    let resized = peer
        .messages
        .try_iter()
        .filter_map(|msg| match msg {
            Msg::Resize(size) => Some(size),
            _ => None,
        })
        .last()
        .unwrap();
    let area = kit::bounds(cx, "terminal-grid");
    assert!(resized.num_cols >= 2 && resized.num_lines >= 1);
    assert!(
        f32::from(resized.num_cols * resized.cell_width)
            <= f32::from(area.size.width) + f32::from(resized.num_cols)
    );
    peer.output(b"\r\nfirst line\r\n");
    peer.output(&b"line\r\n".repeat(50));
    assert!(!output(cx, "first line"));
    for _ in 0..8 {
        cx.simulate_keystrokes("shift-pageup");
    }
    assert!(output(cx, "first line"));
    cx.simulate_keystrokes("enter");
    assert_eq!(bytes(&peer), b"\r");
    peer.output(b"last message");
    peer.exit(7);
    assert!(output(cx, "last message"));
    cx.simulate_input_method_text("not sent", false);
    assert!(bytes(&peer).is_empty());
    assert_eq!(shell.terminal_starts.lock().len(), 1);
}
