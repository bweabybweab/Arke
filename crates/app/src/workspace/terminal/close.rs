// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! A pending close follows the tab or pane ID, not its index when the question opened.

use gpui::{AnyElement, App, ClickEvent, Context, EntityId, MouseDownEvent, Window, prelude::*};

use crate::components::{Button, Dialog, DialogButtons, DialogWidth};
use crate::workspace::dialogs::TerminalClose;
use crate::workspace::{Tab, Workspace};

impl Workspace {
    pub(in crate::workspace) fn watch_terminal_close(window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.allow_window_close(window, cx))
                .unwrap_or(true)
        });
        // A window may go away before the last handle to its workspace does.
        let owner = window.window_handle().window_id();
        let weak = cx.entity().downgrade();
        let closed = cx.on_window_closed(move |cx, id| {
            if id == owner {
                let _ = weak.update(cx, |this, cx| this.end_terminals(cx));
            }
        });
        cx.on_release(move |this, cx| {
            drop(closed);
            this.end_terminals(cx);
        })
        .detach();
    }

    pub(in crate::workspace) fn request_window_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.allow_window_close(window, cx) {
            window.remove_window();
        }
    }

    fn allow_window_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.defer_terminal_close(|_, _| true, |_| Self::request_window_close, window, cx) {
            return false;
        }
        self.end_terminals(cx);
        true
    }

    pub(in crate::workspace) fn end_terminal(&mut self, id: EntityId, cx: &mut App) {
        if let Some(page) = self.pages.terminals.remove(&id) {
            page.view.update(cx, |view, _| view.close());
        }
    }

    fn end_terminals(&mut self, cx: &mut App) {
        self.dialogs.terminal_close = None;
        for (_, page) in self.pages.terminals.drain() {
            page.view.update(cx, |view, _| view.close());
        }
    }

    /// Construct the continuation only when asking. A replay checks the targets again so it
    /// cannot silently end a new session opened while the question was on screen.
    pub(in crate::workspace) fn defer_terminal_close<F>(
        &mut self,
        includes: impl Fn(&Tab, EntityId) -> bool,
        resume: impl FnOnce(&Self) -> F,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool
    where
        F: FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    {
        if self.dialogs.terminal_close.is_some() {
            return true;
        }
        if self.pages.terminals.is_empty() {
            return false;
        }
        let mut sessions = Vec::new();
        for tab in &self.tabs {
            for pane in &tab.panes {
                let id = pane.view.entity_id();
                if let Some(page) = self.terminal_of(id)
                    && includes(tab, id)
                    && page.view.read(cx).live()
                {
                    sessions.push(id);
                }
            }
        }
        if sessions.iter().all(|id| self.dialogs.accepted.contains(id)) {
            return false;
        }
        self.ask_to_end(sessions, resume(self), window, cx);
        true
    }

    fn ask_to_end(
        &mut self,
        sessions: Vec<EntityId>,
        resume: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous = window.focused(cx);
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let owner = window.window_handle();
        let weak = cx.entity().downgrade();
        let keys = cx.intercept_keystrokes(move |event, window, cx| {
            if window.window_handle() != owner {
                return;
            }
            let key = &event.keystroke;
            match key.key.as_str() {
                "escape" => {
                    // Restore focus after the other interceptors have seen Esc, not in time
                    // for the terminal to send it to the shell as well.
                    let weak = weak.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |this, cx| this.answer_close(false, window, cx));
                    });
                }
                "tab"
                    if !key.modifiers.control && !key.modifiers.alt && !key.modifiers.platform =>
                {
                    return;
                }
                "space" | "enter" if !key.modifiers.modified() => return,
                _ => {}
            }
            cx.stop_propagation();
        });
        self.dialogs.terminal_close = Some(TerminalClose {
            sessions,
            previous,
            focus,
            resume: Box::new(resume),
            _keys: keys,
        });
        cx.notify();
    }

    fn answer_close(&mut self, end: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ask) = self.dialogs.terminal_close.take() else {
            return;
        };
        if !end && let Some(focus) = ask.previous.filter(|f| f.is_rendered(window)) {
            window.focus(&focus, cx);
        } else {
            self.focus_active(window, cx);
        }
        cx.notify();
        if end {
            self.dialogs.accepted = ask.sessions;
            (ask.resume)(self, window, cx);
            self.dialogs.accepted.clear();
        }
    }

    pub(in crate::workspace) fn terminal_close_dialog(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let ask = self.dialogs.terminal_close.as_ref()?;
        let dialog =
            Dialog::new("terminal-end-dialog", t!("terminal.end_title").into_owned())
                .width(DialogWidth::Message)
                .alert(true)
                .message(t!("terminal.end_message").into_owned())
                .focus_scope(&ask.focus)
                .on_dismiss(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.answer_close(false, window, cx);
                }))
                .buttons(
                    DialogButtons::new(
                        Button::new("terminal-end-cancel", t!("confirm.cancel").into_owned())
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.answer_close(false, window, cx);
                            })),
                        Button::new("terminal-end-confirm", t!("terminal.end").into_owned())
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.answer_close(true, window, cx);
                            })),
                    )
                    .danger(true)
                    .default_cancel(true),
                );
        Some(dialog.into_any_element())
    }

    /// Run outside the originating window's update: it too must be readable here, and a
    /// waiting file operation may cause `finish_first` to close all windows immediately.
    pub(crate) fn quit_after_terminals(accepted: &[EntityId], cx: &mut App) {
        let windows = crate::app_windows::windows_last_used_first(cx);
        let mut sessions = Vec::new();
        let mut owner = None;
        let mut has_terminals = false;
        for handle in &windows {
            let Ok(ws) = handle.read(cx) else { return };
            has_terminals |= !ws.pages.terminals.is_empty();
            if ws.dialogs.terminal_close.is_some() {
                let _ = handle.update(cx, |_, window, _| {
                    crate::app_windows::bring_to_front(window, None)
                });
                return;
            }
            for (&id, page) in &ws.pages.terminals {
                if page.view.read(cx).live() {
                    owner.get_or_insert(*handle);
                    sessions.push(id);
                }
            }
        }
        if let Some(handle) = owner
            && sessions.iter().any(|id| !accepted.contains(id))
        {
            crate::platform::tray::apply_activation_token(cx);
            let _ = handle.update(cx, |ws, window, cx| {
                crate::app_windows::bring_to_front(window, None);
                ws.ask_to_end(
                    sessions,
                    |ws, _, cx| {
                        let accepted = std::mem::take(&mut ws.dialogs.accepted);
                        App::defer(cx, move |cx| Self::quit_after_terminals(&accepted, cx));
                    },
                    window,
                    cx,
                );
            });
            cx.activate(true);
            return;
        }
        if has_terminals {
            for handle in windows {
                let _ = handle.update(cx, |ws, _, cx| ws.end_terminals(cx));
            }
        }
        crate::update_quiet::quit(crate::update_quiet::QuitReason::User, cx);
    }
}
