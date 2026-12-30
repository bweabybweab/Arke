// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! One terminal per pane. The PTY keeps parsing while its pane is off screen.

mod input;
mod paint;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use alacritty_terminal::event::WindowSize;
use arke_platform::pty::{Session, Status};
use gpui::{
    App, Bounds, Context, ElementInputHandler, EventEmitter, FocusHandle, Focusable, Pixels, Role,
    Size, Subscription, Task, Window, canvas, div, prelude::*, px,
};

use crate::a11y::A11yExt as _;
use crate::settings::SettingsStore;
use crate::shell::Shell;
use crate::theme;

pub(crate) const DEFAULT_FONT: &str = "JetBrainsMono Nerd Font Mono";

pub(crate) fn font(family: &str) -> gpui::Font {
    let mut face = if family.is_empty() {
        gpui::font(DEFAULT_FONT)
    } else {
        gpui::font(family.to_owned())
    };
    // A programming ligature must not move the glyphs after it off their cells.
    face.features = gpui::FontFeatures::disable_ligatures();
    face
}

pub(crate) fn font_size(size: u8) -> Pixels {
    theme::fs_14() * (f32::from(size) / 14.)
}

pub(crate) struct TabTitle(pub(crate) String);

/// Pure checks for command dispatch. Existence and access are checked on the launch thread.
pub(crate) fn disk_folder(path: &Path) -> bool {
    path.is_absolute()
        && !arke_core::site::off_disk(path)
        && arke_core::net::bare_server(path).is_none()
}

pub(crate) struct TerminalView {
    focus: FocusHandle,
    dir: PathBuf,
    program: Option<PathBuf>,
    pending: Option<Arc<dyn Shell>>,
    session: Option<Session>,
    failure: Option<String>,
    updates: Option<Task<()>>,
    redraw_pending: bool,
    _subscriptions: Vec<Subscription>,
    face: gpui::Font,
    em: Pixels,
    input: input::Input,
    frame: paint::Frame,
    bounds: Bounds<Pixels>,
    cell: Size<Pixels>,
    size: Option<WindowSize>,
}

impl EventEmitter<TabTitle> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalView {
    pub(crate) fn new(
        dir: PathBuf,
        program: Option<PathBuf>,
        shell: Arc<dyn Shell>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let mut subscriptions = crate::redraw::follow(crate::redraw::Stores::SETTINGS, cx);
        subscriptions.push(input::subscribe(window, cx));
        // The cached canvas registers IME input and paints a solid cursor only while focused.
        subscriptions.push(cx.on_focus(&focus, window, |_, _, cx| cx.notify()));
        subscriptions.push(cx.on_blur(&focus, window, |_, _, cx| cx.notify()));
        Self {
            focus,
            dir,
            program,
            pending: Some(shell),
            session: None,
            failure: None,
            updates: None,
            redraw_pending: false,
            _subscriptions: subscriptions,
            face: font(""),
            em: theme::fs_14(),
            input: input::Input::default(),
            frame: paint::Frame::default(),
            bounds: Bounds::default(),
            cell: Size::default(),
            size: None,
        }
    }

    fn program(&self) -> Option<&Path> {
        self.session
            .as_ref()
            .map(Session::program)
            .or(self.program.as_deref())
    }

    pub(crate) fn live(&self) -> bool {
        self.failure.is_none()
            && self
                .session
                .as_ref()
                .is_none_or(|s| s.status() == Status::Running)
    }

    fn running(&self) -> bool {
        self.session.is_some() && self.live()
    }

    // A window can retain the last painted input handler after its pane is removed.
    pub(crate) fn close(&mut self) {
        self.pending = None;
        self.updates = None;
        self.session = None;
    }

    fn start(
        &mut self,
        shell: Arc<dyn Shell>,
        size: WindowSize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dir = self.dir.clone();
        let program = self.program.clone();
        let start = crate::ask::on_thread("terminal-start", move || {
            shell.start_terminal(&dir, program.as_deref(), size)
        });
        self.updates = Some(cx.spawn_in(window, async move |this, cx| {
            let result = start.await;
            let Ok(Some(changes)) = this.update(cx, |view, cx| {
                cx.notify();
                match result {
                    Some(Ok(session)) => {
                        let changes = session.changes();
                        view.session = Some(session);
                        Some(changes)
                    }
                    other => {
                        let error = other.and_then(Result::err).map_or_else(
                            || t!("terminal.disconnected").into_owned(),
                            |err| err.to_string(),
                        );
                        view.failure =
                            Some(t!("error.terminal_failed", error = error).into_owned());
                        None
                    }
                }
            }) else {
                return;
            };
            while changes.recv_async().await.is_ok() {
                let active = this.update_in(cx, |view, window, cx| {
                    if let Some(mut title) = view.session.as_ref().and_then(Session::take_title) {
                        // Keep shell-controlled labels single-line and free of direction overrides.
                        title.retain(|c| {
                            !c.is_control()
                                && !matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                        });
                        title.truncate(title.floor_char_boundary(1024));
                        if title.trim().is_empty() {
                            title.clear();
                        }
                        cx.emit(TabTitle(title));
                    }
                    if view.focus.is_rendered(window) {
                        view.redraw(window, cx);
                    }
                    view.session
                        .as_ref()
                        .is_some_and(|s| s.status() == Status::Running)
                });
                if !matches!(active, Ok(true)) {
                    break;
                }
            }
        }));
    }

    fn redraw(&mut self, window: &Window, cx: &Context<Self>) {
        if !self.redraw_pending {
            self.redraw_pending = true;
            let view = cx.weak_entity();
            window.on_next_frame(move |window, cx| {
                let _ = view.update(cx, |view, cx| {
                    view.redraw_pending = false;
                    if view.focus.is_rendered(window) {
                        cx.notify();
                    }
                });
            });
        }
    }

    fn measure(&self, bounds: Bounds<Pixels>) -> Option<WindowSize> {
        if bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
            return None;
        }
        let axis = |length: Pixels, step: Pixels, min: u16| {
            let pixels = f32::from(step).round().clamp(1., f32::from(i16::MAX)) as u16;
            let count = (f32::from(length) / f32::from(step)).floor() as u16;
            (
                count.clamp(min, (u16::MAX / pixels).min(i16::MAX as u16)),
                pixels,
            )
        };
        let (num_cols, cell_width) = axis(bounds.size.width, self.cell.width, 2);
        let (num_lines, cell_height) = axis(bounds.size.height, self.cell.height, 1);
        let size = WindowSize {
            num_cols,
            num_lines,
            cell_width,
            cell_height,
        };
        let dimensions = |s: WindowSize| (s.num_cols, s.num_lines, s.cell_width, s.cell_height);
        (self.size.map(dimensions) != Some(dimensions(size))).then_some(size)
    }

    fn layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(size) = self.measure(self.bounds) else {
            return;
        };
        if let Some(shell) = self.pending.take() {
            self.size = Some(size);
            self.start(shell, size, window, cx);
        } else if let Some(session) = &self.session {
            match session.resize(size) {
                Ok(()) => {
                    self.size = Some(size);
                    cx.notify();
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => self.redraw(window, cx),
                Err(_) => self.disconnected(cx),
            }
        }
    }

    fn disconnected(&mut self, cx: &mut Context<Self>) {
        if self.running() {
            self.failure = Some(t!("terminal.disconnected").into_owned());
            cx.notify();
        }
    }

    fn send(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if let Some(session) = &self.session
            && self.running()
            && !bytes.is_empty()
        {
            if session.input(bytes).is_err() {
                self.disconnected(cx);
            } else {
                cx.notify();
            }
        }
    }

    fn status(&self) -> Option<String> {
        Some(match self.session.as_ref().map(Session::status) {
            None => self
                .failure
                .clone()
                .unwrap_or_else(|| t!("terminal.starting").into_owned()),
            Some(Status::Running) => return self.failure.clone(),
            Some(Status::Failed) => t!("terminal.disconnected").into_owned(),
            Some(Status::Exited(None)) => t!("terminal.exited").into_owned(),
            Some(Status::Exited(Some(code))) => format!("{} ({code})", t!("terminal.exited")),
        })
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(store) = SettingsStore::try_global(cx) {
            let settings = &store.read(cx).settings;
            let family = match settings.terminal_font.as_str() {
                "" => DEFAULT_FONT,
                name => name,
            };
            if self.face.family.as_str() != family {
                self.face = font(&settings.terminal_font);
            }
            self.em = font_size(settings.terminal_font_size);
        }
        let cell = self.frame.measure(window, &self.face, self.em);
        if self.cell != cell {
            self.cell = cell;
            window.invalidate_character_coordinates();
        }
        self.refresh_grid(window);
        let view = cx.entity();
        let weak = cx.weak_entity();
        let grid = canvas(
            move |bounds, window, cx| {
                let _ = weak.update(cx, |view, cx| {
                    view.bounds = bounds;
                    if (view.pending.is_some() || view.session.is_some())
                        && view.measure(bounds).is_some()
                    {
                        let weak = cx.weak_entity();
                        window.defer(cx, move |window, cx| {
                            let _ = weak.update(cx, |v, cx| v.layout(window, cx));
                        });
                    }
                });
            },
            move |bounds, (), window, cx| {
                let focus = view.read(cx).focus.clone();
                if focus.is_focused(window) && view.read(cx).running() {
                    window.handle_input(&focus, ElementInputHandler::new(bounds, view.clone()), cx);
                }
                view.update(cx, |v, cx| v.paint_grid(bounds, window, cx));
            },
        )
        .size_full();
        let surface = div()
            .id("terminal-grid")
            .debug_selector(|| "terminal-grid".to_owned())
            .track_focus(&self.focus)
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .a11y_text(|| self.frame.text())
            .child(grid);
        div()
            .id("terminal")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .p(theme::s_8())
            .children(crate::explorer::backdrop::layer(window, cx))
            .a11y_lazy(Role::Group, || {
                let name = self.program().map_or_else(
                    || t!("settings.terminal_default").into_owned(),
                    arke_core::path::shown_name,
                );
                format!("{name}, {}", arke_core::path::shown_text(&self.dir))
            })
            .child(input::surface(surface, cx))
            .children(self.status().map(|label| {
                div()
                    .id("terminal-state")
                    .flex_none()
                    .when(self.session.is_none(), |d| {
                        d.absolute()
                            .top(theme::s_8())
                            .left(theme::s_8())
                            .right(theme::s_8())
                    })
                    .a11y_live(Role::Status, label.clone())
                    .text_color(theme::text_muted())
                    .text_size(theme::fs_12())
                    .child(label)
            }))
            .children(self.paste_dialog(window, cx))
    }
}
