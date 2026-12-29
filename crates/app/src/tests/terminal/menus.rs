// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use super::*;
use MenuCommand as C;

#[gpui::test]
fn terminal_is_an_explicit_choice_in_the_new_tab_picker(cx: &mut TestAppContext) {
    use crate::settings::TabLayout;

    let root = tempfile::tempdir().unwrap();
    let here = root.path();
    let remote = "sftp://user@host/docs";
    let fs = FakeFs::new();
    fs.insert_dir(here, vec![dir("child")]);
    fs.insert_dir(remote, vec![]);
    let shell = Arc::new(FakeShell::default());
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::clone(&shell), here.to_str().unwrap());
    cx.simulate_resize(size(px(1550.), px(800.)));
    let source = ws.read_with(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &source, "source", loaded(here.to_str().unwrap()));
    kit::change_and_settle(cx, |s| {
        s.tab_layout = TabLayout::Horizontal;
    });
    let launched = |cx: &mut VisualTestContext, count, dir: &Path| {
        kit::draw_until(cx, "new terminal tab", |_| {
            shell.terminal_peers.lock().len() == count
        });
        kit::settle(cx);
        assert_eq!(shell.terminal_starts.lock().last().unwrap().0, dir);
    };
    let rows = |cx: &mut VisualTestContext| {
        ws.read_with(cx, |ws, cx| {
            ws.palette.open.as_ref().unwrap().0.read(cx).row_labels()
        })
    };
    let title = t!("cmd.open_terminal_tab").into_owned();
    let plus = kit::bounds(cx, "strip-new-tab").center();
    kit::click_at(cx, plus);
    assert_eq!(rows(cx)[1], title);
    assert!(shell.terminal_starts.lock().is_empty());
    cx.simulate_keystrokes("enter");
    kit::settle(cx);
    assert_eq!(tabs_read(cx).len(), 2);
    assert!(shell.terminal_starts.lock().is_empty());
    activate(&ws, cx, 0);
    cx.simulate_keystrokes("ctrl-t down enter");
    launched(cx, 1, here);
    let first = ws.read_with(cx, |ws, _| ws.active_view().clone());
    let plus = kit::bounds(cx, "strip-new-tab").center();
    kit::click_at(cx, plus);
    assert_eq!(rows(cx)[1], title);
    assert_eq!(shell.terminal_starts.lock().len(), 1);
    press_as(cx, "ListBoxOption", &title);
    launched(cx, 2, here);
    assert_ne!(ws.read_with(cx, |ws, _| ws.active_view().clone()), first);
    assert_eq!(tabs_read(cx).len(), 4);

    activate(&ws, cx, 0);
    source.update(cx, |v, cx| v.navigate(remote.into(), NavKind::New, cx));
    wait_until(cx, &source, "remote folder", loaded(remote));
    cx.simulate_keystrokes("ctrl-t");
    assert!(!rows(cx).contains(&title));
    cx.simulate_keystrokes("escape");
    assert_eq!(shell.terminal_starts.lock().len(), 2);
}

#[gpui::test]
fn terminal_menu_uses_the_captured_folder_or_the_background(cx: &mut TestAppContext) {
    let root = tempfile::tempdir().unwrap();
    let here = root.path();
    let child = here.join("child ; Ω");
    let fs = FakeFs::new();
    fs.insert_dir(here, vec![dir("child ; Ω"), dir("other")]);
    fs.insert_dir(&child, vec![]);
    let shell = Arc::new(FakeShell::default());
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::clone(&shell), here.to_str().unwrap());
    cx.simulate_resize(size(px(1550.), px(800.)));
    kit::change(cx, |s| s.tab_layout = crate::settings::TabLayout::Vertical);
    let source = ws.read_with(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &source, "source", loaded(here.to_str().unwrap()));
    for (row, command, count) in [
        (Some(0), C::OpenTerminalTab, 1),
        (None, C::OpenTerminalSplit, 2),
    ] {
        right_click(&source, cx, row);
        source.update(cx, |v, _| {
            let commands = v.context_menu.open.as_ref().unwrap().commands();
            assert!(commands.windows(3).any(|rows| rows == [C::OpenTerminal, C::OpenTerminalTab, C::OpenTerminalSplit]), "{commands:?}");
            // Changing the selection after the menu opened must not retarget either command.
            let entries = v.view().unwrap();
            v.selection.select_only(&entries, 1);
            v.cursor = Some(1);
        });
        run_command(&source, cx, command);
        kit::draw_until(cx, "terminal from menu", |_| {
            shell.terminal_peers.lock().len() == count
        });
        assert_eq!(tabs_read(cx).len(), 2);
        if row.is_some() {
            assert_eq!(ws.read_with(cx, |ws, _| ws.active), 1);
            activate(&ws, cx, 0);
        } else {
            let panes = ws.read_with(cx, |ws, _| ws.pane_views());
            assert_eq!(panes[0], source);
            assert_eq!(ws.read_with(cx, |ws, _| ws.active_view().clone()), panes[1]);
        }
    }
    assert_eq!(
        *shell.terminal_starts.lock(),
        [(child, None), (here.to_owned(), None)]
    );
}

#[gpui::test]
fn terminal_menu_excludes_files_multiple_items_and_virtual_folders(cx: &mut TestAppContext) {
    let root = tempfile::tempdir().unwrap();
    let here = root.path().to_str().unwrap();
    let elsewhere = [
        "sftp://user@host/docs",
        "mtp://phone/Internal/DCIM",
        if cfg!(windows) {
            "archive://C:/docs/pack.zip!"
        } else {
            "archive:///docs/pack.zip!"
        },
        r"\\nas",
    ];
    let fs = FakeFs::new();
    fs.insert_dir(here, vec![dir("a"), dir("b"), file("c.txt", 1)]);
    for path in elsewhere {
        fs.insert_dir(path, vec![dir("child")]);
    }
    let shell = Arc::new(FakeShell::default());
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::clone(&shell), here);
    let view = ws.read_with(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "source", loaded(here));
    kit::change(cx, |s| {
        s.menu_layout = [
            "icon:terminal_tab",
            "group:1:Shell",
            "terminal_split",
            "/group",
        ]
        .map(str::to_owned)
        .into();
    });
    let menu = |cx: &mut VisualTestContext, row| {
        right_click(&view, cx, row);
        view.read_with(cx, |v, _| {
            let mut commands = Vec::new();
            let menu = v.context_menu.open.as_ref().expect("open menu");
            archives::commands_in(&menu.entries, &mut commands);
            commands
        })
    };
    let commands = menu(cx, Some(0));
    assert!(commands.contains(&C::OpenTerminalTab) && commands.contains(&C::OpenTerminalSplit));
    let labels = menu_labels(&view, cx).unwrap();
    assert!(labels.iter().any(|label| label == "Shell ›"), "{labels:?}");
    assert!(
        menu_customize::icon_buttons(&view, cx)
            .1
            .iter()
            .any(|(name, enabled)| *enabled && name == &*t!("cmd.open_terminal_tab"))
    );
    cx.simulate_keystrokes("escape");
    let unavailable = |cx: &mut VisualTestContext, row| {
        let commands = menu(cx, row);
        assert!(
            !commands.contains(&C::OpenTerminalTab) && !commands.contains(&C::OpenTerminalSplit),
            "{commands:?}"
        );
        // Dispatch must reject unavailable targets even if a menu callback reaches it.
        run_command(&view, cx, C::OpenTerminalTab);
        assert_eq!(ws.read_with(cx, |ws, _| ws.active_view().clone()), view);
    };
    unavailable(cx, Some(2));
    for last in [1, 2] {
        view.update(cx, |v, _| {
            let entries = v.view().unwrap();
            v.selection.select_only(&entries, 0);
            v.selection.extend_to(&entries, last, false);
        });
        unavailable(cx, Some(0));
    }
    for path in elsewhere {
        view.update(cx, |v, cx| v.navigate(path.into(), NavKind::New, cx));
        wait_until(cx, &view, path, loaded(path));
        unavailable(cx, None);
        unavailable(cx, Some(0));
    }
    assert!(shell.terminal_starts.lock().is_empty());
}
