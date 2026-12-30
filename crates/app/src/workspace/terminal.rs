// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! A terminal belongs to its pane's stable view ID, including when a split becomes two tabs.

mod close;

use std::path::PathBuf;
use std::time::Instant;

use gpui::{
    AnyElement, Context, Entity, EntityId, MouseDownEvent, Subscription, Window, div, prelude::*,
};

use super::sides::{Slot, Spot};
use super::{Tab, Workspace};
use crate::assets::Icon;
use crate::settings::SettingsStore;
use crate::terminal::{TerminalView, disk_folder};
use crate::theme;

pub(super) struct TerminalPage {
    pub(super) view: Entity<TerminalView>,
    pub(super) dir: PathBuf,
    pub(super) title: String,
    _title: Subscription,
}

impl Workspace {
    pub(super) fn terminal_of(&self, view: EntityId) -> Option<&TerminalPage> {
        self.pages.terminals.get(&view)
    }

    pub(super) fn terminal_target<'a>(&self, cx: &'a gpui::App) -> Option<&'a std::path::Path> {
        if self.page_shown() {
            return None;
        }
        self.active_view()
            .read(cx)
            .terminal_folder()
            .filter(|path| disk_folder(path))
    }

    pub(super) fn terminal_command(
        &mut self,
        split: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = self.terminal_target(cx) {
            self.open_terminal_here(path.to_owned(), split, window, cx);
        }
    }

    pub(crate) fn open_terminal_here(
        &mut self,
        dir: PathBuf,
        split: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_terminal_at(self.spot_in_use(), dir, split, window, cx);
    }

    pub(super) fn open_terminal_at(
        &mut self,
        source: Spot,
        dir: PathBuf,
        split: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !disk_folder(&dir) || self.drawn().position(source).is_none() {
            return;
        }
        let source_view = self.view_at(source).entity_id();
        let mut left = source.tab;
        let horizontal = Self::horizontal_tabs(cx);
        if split {
            let covered = self.page_icon(source_view).is_some();
            let folder = self
                .view_at(source)
                .read(cx)
                .current_path()
                .filter(|path| disk_folder(path));
            let whole =
                covered && self.home_of(source_view).is_none() && !self.is_terminal(source_view);
            if whole || (!horizontal && self.tabs[left].is_split()) {
                let path = folder.filter(|_| !covered).unwrap_or(&dir).to_owned();
                left = self.insert_tab(path, left + 1, true, window, cx);
            }
        }
        let program = SettingsStore::global(cx)
            .read(cx)
            .settings
            .terminal_shell
            .clone();
        let pane = self.make_pane(None, None, Instant::now(), window, cx);
        let id = pane.view.entity_id();
        let view = cx.new(|cx| {
            TerminalView::new(
                dir.clone(),
                program,
                self.services.shell.clone(),
                window,
                cx,
            )
        });
        let title = cx.subscribe(
            &view,
            move |this, _, title: &crate::terminal::TabTitle, cx| {
                if let Some(page) = this.pages.terminals.get_mut(&id)
                    && page.title != title.0
                {
                    page.title.clone_from(&title.0);
                    cx.notify();
                }
            },
        );
        self.pages.terminals.insert(
            id,
            TerminalPage {
                view,
                dir,
                title: String::new(),
                _title: title,
            },
        );
        if !split {
            let at = self.put_tab(Tab::new(pane), self.slot_at(source.tab + 1));
            self.activate(at, window, cx);
        } else if !horizontal {
            self.add_right_pane(left, pane, window, cx);
        } else if self.sides.is_none() {
            self.slide_in(id);
            self.two_sides(self.tabs[left].id, Tab::new(pane));
            self.focus_active(window, cx);
            cx.notify();
        } else {
            let right = !self.is_right(left);
            let slot = Slot {
                right,
                at: self.side_range(right).end,
            };
            let at = self.put_tab(Tab::new(pane), slot);
            self.activate(at, window, cx);
        }
    }

    pub(super) fn terminal_title_row(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if Self::tabs_in_title(cx) || !self.is_terminal(self.active_view().entity_id()) {
            return None;
        }
        Some(self.side_title_row(
            t!("glyph.terminal").into_owned(),
            Icon::Terminal,
            None,
            window,
            cx,
        ))
    }

    pub(super) fn render_terminal_side(
        &self,
        side: usize,
        spot: Spot,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let host = self.view_at(spot);
        let id = host.entity_id();
        let page = self.terminal_of(id)?;
        let toasts = host.update(cx, |e, cx| e.render_toast_stack(cx));
        let paper = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .mr(theme::paper_gap())
            .mb(theme::paper_gap())
            .rounded(theme::r_paper())
            .bg(theme::paper())
            .shadow(theme::elev_2())
            .overflow_hidden()
            .child(
                page.view
                    .clone()
                    .cached(gpui::StyleRefinement::default().size_full()),
            )
            .children(toasts);
        Some(
            div()
                .id(("terminal-side", side))
                .size_full()
                .flex()
                .flex_col()
                .capture_any_mouse_down(cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                    if this.shown().position(spot).is_some() && this.spot_in_use() != spot {
                        this.activate_spot(spot, window, cx);
                    }
                }))
                .child(paper)
                .into_any_element(),
        )
    }
}
