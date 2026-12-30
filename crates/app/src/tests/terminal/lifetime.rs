// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! The shell belongs to its pane, not to an index, a saved folder or a window's last frame.

use super::*;
use crate::saved_workspaces::WorkspaceStore;
use crate::settings::LastTabAction;

fn folder(name: &str) -> PathBuf {
    std::env::temp_dir().join("arke-terminal").join(name)
}

fn setup(cx: &mut TestAppContext) -> (Entity<Workspace>, Arc<FakeShell>, &mut VisualTestContext) {
    let fs = FakeFs::new();
    fs.insert_dir(crate::platform::paths::home(), Vec::new());
    for name in ["source", "other", "shell"] {
        fs.insert_many(folder(name), 1);
    }
    let shell = Arc::new(FakeShell::default());
    let from = folder("source");
    let path = from.to_str().unwrap();
    let (ws, cx) = setup_workspace_with(cx, fs, shell.clone(), path);
    cx.simulate_resize(size(px(1440.), px(800.)));
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "source folder", loaded(path));
    screen::connect(cx);
    (ws, shell, cx)
}

fn open(ws: &Entity<Workspace>, cx: &mut VisualTestContext, split: bool) {
    ws.update_in(cx, |ws, window, cx| {
        ws.open_terminal_here(folder("shell"), split, window, cx)
    });
}

fn running(
    ws: &Entity<Workspace>,
    shell: &FakeShell,
    cx: &mut VisualTestContext,
    split: bool,
) -> TestPeer {
    open(ws, cx, split);
    kit::draw_until(cx, "terminal start", |_| {
        !shell.terminal_peers.lock().is_empty()
    });
    let mut peer = shell.terminal_peers.lock().pop().unwrap();
    peer.output(b"ready");
    kit::wait(cx, "shell output", |cx| output(cx, "ready"));
    peer
}

fn interactive(cx: &mut VisualTestContext, peer: &TestPeer) {
    cx.simulate_keystrokes("ctrl-c");
    assert_eq!(
        bytes(peer),
        b"\x03",
        "focus returned to the same live shell"
    );
}

fn stopped(peer: &TestPeer) {
    assert_eq!(
        peer.messages
            .try_iter()
            .filter(|m| matches!(m, Msg::Shutdown))
            .count(),
        1
    );
}

fn confirm(cx: &mut VisualTestContext) {
    press_as(cx, "Button", &t!("terminal.end"));
}

#[gpui::test]
fn terminal_block_art_has_shared_pixel_edges(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    let mut peer = running(&ws, &shell, cx, false);
    peer.output("\r\n\x1b[38;2;23;96;143m▄▄\r\n█\x1b[38;2;143;96;23m█\r\n▀▀\x1b[0m".as_bytes());
    kit::wait(cx, "block art", |cx| output(cx, "▄▄\n██\n▀▀"));
    let mut blocks = cx.update(|window, _| {
        let colors = [gpui::rgb(0x17608f), gpui::rgb(0x8f6017)].map(gpui::Hsla::from);
        window
            .painted_quads()
            .iter()
            .filter(|q| {
                q.background
                    .as_solid()
                    .is_some_and(|color| colors.contains(&color))
            })
            .map(|q| q.bounds)
            .collect::<Vec<_>>()
    });
    blocks.sort_by_key(|b| (b.top().0 as i32, b.left().0 as i32));
    let [cap, left, right, base] = blocks.as_slice() else {
        panic!("unexpected block geometry: {blocks:?}")
    };
    assert_eq!(cap.bottom(), left.top());
    assert_eq!(left.right(), right.left());
    assert_eq!(right.bottom(), base.top());
    assert_eq!(cap.left(), left.left());
    assert_eq!(base.right(), right.right());
    assert!((cap.size.height.0 * 2. - left.size.height.0).abs() <= 1.);
}

#[gpui::test]
fn terminal_tab_tracks_shell_title_even_while_hidden(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    let mut peer = running(&ws, &shell, cx, false);
    let title = |cx: &mut VisualTestContext| ws.read_with(cx, |ws, cx| ws.tab_tip(1, cx).unwrap());
    let fallback = title(cx);
    peer.output(b"\x1b]2;build\x07");
    kit::wait(cx, "terminal title", |cx| title(cx) == "build");
    activate(&ws, cx, 0);
    peer.output("\x1b]0;tests \u{202e}done\x1b\\".as_bytes());
    kit::wait(cx, "inactive tab title", |cx| title(cx) == "tests done");
    peer.output(b"\x1b]2;\x07");
    kit::wait(cx, "restored folder label", |cx| title(cx) == fallback);
}

#[gpui::test]
fn terminal_lifetime_follows_its_pane(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    let source = ws.update(cx, |ws, _| ws.active_view().entity_id());
    let hidden = running(&ws, &shell, cx, false);
    ws.update_in(cx, |ws, window, cx| ws.activate(0, window, cx));
    let side = running(&ws, &shell, cx, true);
    cx.simulate_keystrokes("ctrl-w");
    screen::Screen::read(cx).named(&t!("terminal.end"));
    cx.simulate_keystrokes("escape");
    interactive(cx, &side);

    cx.simulate_keystrokes("ctrl-w");
    // A background open changes the tab indices while the question is on screen.
    ws.update_in(cx, |ws, window, cx| {
        ws.open_tab(folder("other"), 0, false, window, cx)
    });
    confirm(cx);
    stopped(&side);
    ws.update(cx, |ws, _| {
        assert_eq!(ws.pane_views().len(), 1);
        assert_eq!(ws.active_view().entity_id(), source);
    });
    cx.simulate_keystrokes("ctrl-shift-t");
    assert_eq!(ws.update(cx, |ws, _| ws.tab_views().count()), 3);
    cx.simulate_keystrokes("ctrl-3");
    interactive(cx, &hidden);
    assert_eq!(shell.terminal_starts.lock().len(), 2);
}

#[gpui::test]
fn terminal_mixed_tab_cannot_tear_off_and_reopens_only_the_folder(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    kit::open_tabs(&ws, cx, &[folder("other").to_str().unwrap()]);
    let peer = running(&ws, &shell, cx, true);
    let at = kit::bounds(cx, "tab-1").center();
    cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    tab_drag::move_to(cx, at + point(px(12.), px(1.)));
    cx.update(|_, cx| assert!(cx.has_active_drag()));
    tab_drag::release_at(cx, point(px(-40.), px(300.)), Modifiers::none());
    assert_eq!(
        cx.windows()
            .into_iter()
            .filter_map(|w| w.downcast::<Workspace>())
            .count(),
        1
    );
    assert_eq!(ws.update(cx, |ws, _| ws.pane_views().len()), 2);

    let close =
        |cx: &mut VisualTestContext| ws.update_in(cx, |ws, window, cx| ws.close_tab(1, window, cx));
    close(cx);
    press_as(cx, "Button", &t!("confirm.cancel"));
    interactive(cx, &peer);
    close(cx);
    ws.update_in(cx, |ws, window, cx| {
        ws.open_tab(folder("shell"), 0, false, window, cx)
    });
    confirm(cx);
    stopped(&peer);
    cx.simulate_keystrokes("ctrl-shift-t");
    kit::settle(cx);
    ws.update(cx, |ws, cx| {
        assert_eq!(ws.pane_views().len(), 1);
        assert_eq!(
            ws.active_view().read(cx).display_path(),
            Some(folder("other").as_path())
        );
        assert_eq!(
            tab_paths(ws, cx),
            [
                Some(folder("shell")),
                Some(folder("source")),
                Some(folder("other"))
            ]
        );
    });
    assert!(!output(cx, "ready"));
    assert_eq!(shell.terminal_starts.lock().len(), 1);
}

#[gpui::test]
fn terminal_bulk_close_asks_once_before_creating_a_replacement(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    let first = running(&ws, &shell, cx, false);
    ws.update_in(cx, |ws, window, cx| ws.activate(0, window, cx));
    let second = running(&ws, &shell, cx, false);
    let before = tabs_read(cx);
    ws.update_in(cx, Workspace::close_all_tabs);
    press_as(cx, "Button", &t!("confirm.cancel"));
    assert_eq!(tabs_read(cx), before);
    interactive(cx, &second);
    ws.update_in(cx, Workspace::close_all_tabs);
    confirm(cx);
    stopped(&first);
    stopped(&second);
    assert_eq!(
        ws.update(cx, |ws, cx| tab_paths(ws, cx)),
        [Some(crate::platform::paths::home())]
    );
    cx.simulate_keystrokes("ctrl-shift-t");
    kit::settle(cx);
    assert_eq!(shell.terminal_starts.lock().len(), 2);
    assert_eq!(
        ws.update(cx, |ws, cx| ws
            .active_view()
            .read(cx)
            .display_path()
            .map(Path::to_owned)),
        Some(folder("source"))
    );
}

#[gpui::test]
fn terminal_close_others_does_not_remove_tabs_opened_after_the_question(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    let peer = running(&ws, &shell, cx, false);
    ws.update_in(cx, |ws, window, cx| ws.close_other_tabs(0, window, cx));
    ws.update_in(cx, |ws, window, cx| {
        ws.open_tab(folder("other"), 1, false, window, cx)
    });
    confirm(cx);
    stopped(&peer);
    assert_eq!(
        ws.update(cx, |ws, cx| tab_paths(ws, cx)),
        [Some(folder("source")), Some(folder("other"))]
    );
}
#[gpui::test]
fn terminal_closed_during_start_drops_the_late_session(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    let (go, gate) = flume::bounded(1);
    *shell.terminal_gate.lock() = Some(gate);
    open(&ws, cx, false);
    kit::draw_until(cx, "blocked terminal start", |_| {
        !shell.terminal_starts.lock().is_empty()
    });
    screen::Screen::read(cx).named(&t!("terminal.starting"));
    cx.simulate_keystrokes("ctrl-w");
    confirm(cx);
    assert_eq!(
        ws.update(cx, |ws, cx| tab_paths(ws, cx)),
        [Some(folder("source"))]
    );
    go.send(()).unwrap();
    kit::wait(cx, "late session released", |_| {
        shell
            .terminal_peers
            .lock()
            .first()
            .is_some_and(|p| p.messages.is_disconnected())
    });
    stopped(&shell.terminal_peers.lock()[0]);
    assert_eq!(
        ws.update(cx, |ws, cx| tab_paths(ws, cx)),
        [Some(folder("source"))]
    );
}

#[gpui::test]
fn terminal_exit_code_supersedes_a_write_during_shutdown(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    let mut peer = running(&ws, &shell, cx, false);
    // The event loop has dropped its input receiver but the waiter hasn't published exit yet.
    peer.messages = flume::unbounded().1;
    cx.simulate_keystrokes("ctrl-c");
    screen::Screen::read(cx).named(&t!("terminal.disconnected"));
    peer.exit(13);
    kit::come_to_rest(cx);
    screen::Screen::read(cx).named(&format!("{} (13)", t!("terminal.exited")));
}

#[gpui::test]
fn terminal_exit_and_failed_start_need_no_confirmation(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    let peer = running(&ws, &shell, cx, false);
    peer.exit(7);
    screen::Screen::read(cx).named(&format!("{} (7)", t!("terminal.exited")));
    cx.simulate_keystrokes("ctrl-w");
    stopped(&peer);
    shell.refuse_programs.store(true, Ordering::Relaxed);
    open(&ws, cx, false);
    let failure = t!("error.terminal_failed", error = t!("error.unsupported"));
    kit::wait(cx, "terminal launch refused", |cx| {
        screen::Screen::read(cx).find(&failure).is_some()
    });
    cx.simulate_keystrokes("ctrl-w");
    assert_eq!(
        ws.update(cx, |ws, cx| tab_paths(ws, cx)),
        [Some(folder("source"))]
    );
    assert_eq!(shell.terminal_starts.lock().len(), 2);
}

#[gpui::test]
fn terminal_last_tab_home_uses_a_new_host_and_skips_the_shell_on_reopen(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    kit::change(cx, |s| s.last_tab = LastTabAction::Home);
    let peer = running(&ws, &shell, cx, false);
    ws.update_in(cx, |ws, window, cx| ws.close_tab(0, window, cx));
    let host = ws.update(cx, |ws, _| ws.active_view().entity_id());
    cx.simulate_keystrokes("ctrl-w");
    confirm(cx);
    stopped(&peer);
    assert_eq!(shown_page(cx), Some(t!("home.title").into_owned()));
    assert_ne!(ws.update(cx, |ws, _| ws.active_view().entity_id()), host);
    cx.simulate_keystrokes("ctrl-shift-t");
    kit::settle(cx);
    ws.update(cx, |ws, cx| {
        assert_eq!(
            ws.active_view().read(cx).display_path(),
            Some(folder("source").as_path())
        )
    });
    assert_eq!(shell.terminal_starts.lock().len(), 1);
}

#[gpui::test]
fn terminal_workspace_replacement_keeps_unsaved_tabs_until_confirmed(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    cx.update(|_, cx| {
        WorkspaceStore::global(cx).update(cx, |store, cx| {
            let tab = saved_tab(folder("other").to_str().unwrap(), false);
            store.update(|w| w.save("Other", vec![tab], 0), cx).unwrap();
        });
    });
    let peer = running(&ws, &shell, cx, true);
    let switch = |cx: &mut VisualTestContext| {
        ws.update_in(cx, |ws, window, cx| {
            ws.open_saved_workspace("Other", window, cx)
        })
    };
    switch(cx);
    press_as(cx, "Button", &t!("confirm.cancel"));
    interactive(cx, &peer);
    switch(cx);
    confirm(cx);
    stopped(&peer);
    assert_eq!(
        ws.update(cx, |ws, cx| tab_paths(ws, cx)),
        [Some(folder("other"))]
    );

    let other = running(&ws, &shell, cx, false);
    ws.update_in(cx, Workspace::open_unsaved_tabs);
    press_as(cx, "Button", &t!("confirm.cancel"));
    interactive(cx, &other);
    ws.update_in(cx, Workspace::open_unsaved_tabs);
    confirm(cx);
    stopped(&other);
    kit::settle(cx);
    ws.update(cx, |ws, cx| {
        assert_eq!(tab_paths(ws, cx), [Some(folder("source"))]);
        assert_eq!(ws.pane_views().len(), 1);
    });
    assert_eq!(shell.terminal_starts.lock().len(), 2);
}

#[gpui::test]
fn terminal_close_follows_the_pane_across_a_layout_change(cx: &mut TestAppContext) {
    use crate::settings::TabLayout;
    let (ws, shell, cx) = setup(cx);
    kit::change(cx, |s| s.tab_layout = TabLayout::Horizontal);
    let peer = running(&ws, &shell, cx, true);
    cx.simulate_keystrokes("ctrl-w");
    kit::change(cx, |s| s.tab_layout = TabLayout::Vertical);
    kit::settle(cx);
    assert_eq!(ws.read_with(cx, |ws, _| ws.tab_views().count()), 1);
    confirm(cx);
    stopped(&peer);
    assert_eq!(ws.read_with(cx, tab_paths), [Some(folder("source"))]);
}

#[gpui::test]
fn terminal_cancel_restores_palette_focus_and_search_opens_a_folder(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    let peer = running(&ws, &shell, cx, false);
    cx.simulate_keystrokes("ctrl-shift-p");
    let focus = cx.update(|window, cx| window.focused(cx).unwrap());
    assert!(!cx.simulate_close());
    press_as(cx, "Button", &t!("confirm.cancel"));
    assert!(cx.update(|window, _| focus.is_focused(window)));
    cx.simulate_input("search");
    cx.simulate_keystrokes("escape");
    assert!(bytes(&peer).is_empty());
    cx.dispatch_action(crate::explorer::FocusComputerSearch);
    kit::settle(cx);
    assert_eq!(
        ws.read_with(cx, |ws, cx| ws
            .active_view()
            .read(cx)
            .display_path()
            .map(Path::to_owned)),
        Some(folder("shell"))
    );
    assert!(!peer.messages.is_disconnected());
}

#[gpui::test]
fn terminal_startup_workspace_waits_for_consent(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    let peer = running(&ws, &shell, cx, true);
    kit::change(cx, |s| s.start_workspace = Some("Later".into()));
    cx.update(|_, cx| {
        WorkspaceStore::global(cx).update(cx, |store, cx| {
            let tab = saved_tab(folder("other").to_str().unwrap(), false);
            store.update(|w| w.save("Later", vec![tab], 0), cx).unwrap();
        })
    });
    let ready = |cx: &mut VisualTestContext| {
        ws.update(cx, |ws, cx| {
            ws.go_to_start_workspace(&[], None, cx);
            cx.notify();
        });
        kit::settle(cx);
    };
    ready(cx);
    press_as(cx, "Button", &t!("confirm.cancel"));
    kit::settle(cx);
    interactive(cx, &peer);
    ready(cx);
    confirm(cx);
    stopped(&peer);
    assert_eq!(ws.read_with(cx, tab_paths), [Some(folder("other"))]);
}

#[gpui::test]
fn terminal_window_close_veto_and_chrome_share_the_same_guard(cx: &mut TestAppContext) {
    let (ws, shell, cx) = setup(cx);
    let peer = running(&ws, &shell, cx, false);
    drop(ws);
    assert!(!cx.simulate_close());
    press_as(cx, "Button", &t!("confirm.cancel"));
    interactive(cx, &peer);
    cx.update(arke_ui::chrome::request_close);
    confirm(cx);
    assert!(cx.windows().is_empty());
    stopped(&peer);
}

#[gpui::test]
fn terminal_quit_asks_once_for_all_windows(cx: &mut TestAppContext) {
    let mut other = cx.clone();
    let (ws, shell, cx) = setup(cx);
    let first = running(&ws, &shell, cx, false);
    let (ws2, shell2, cx2) = setup(&mut other);
    let second = running(&ws2, &shell2, cx2, true);
    let asking =
        |cx: &mut VisualTestContext| screen::Screen::read(cx).find(&t!("terminal.end")).is_some();
    cx2.dispatch_action(crate::workspace::Quit);
    cx2.run_until_parked();
    let here = asking(cx);
    assert_ne!(here, asking(cx2), "one question across both windows");
    press_as(if here { cx } else { cx2 }, "Button", &t!("confirm.cancel"));
    assert!(!first.messages.is_disconnected() && !second.messages.is_disconnected());
    cx.cx.update(crate::tray::quit);
    cx.run_until_parked();
    confirm(if asking(cx) { cx } else { cx2 });
    stopped(&first);
    stopped(&second);
    assert_eq!(
        crate::update_quiet::quit_reason(),
        Some(crate::update_quiet::QuitReason::User)
    );
    cx.cx.update(crate::update_quiet::on_quit);
}
