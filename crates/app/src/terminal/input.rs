// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Terminal input belongs to the focused pane, before the workspace's file shortcuts.

use std::ops::Range;

use alacritty_terminal::{
    grid::{Dimensions, Scroll},
    index::{Column, Point as GridPoint, Side},
    selection::{Selection, SelectionType},
    term::{TermMode, viewport_to_point},
};
use gpui::{
    AnyElement, Bounds, ClickEvent, ClipboardEntry, ClipboardItem, Context, Div,
    EntityInputHandler, FocusHandle, InputPreference, Keystroke, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollEvent, Stateful, Subscription,
    UTF16Selection, Window, prelude::*,
};

use crate::components::{Button, Dialog, DialogButtons};
use crate::terminal::TerminalView;

#[derive(Default)]
pub(super) struct Input {
    pub(super) marked: String,
    selection: Range<usize>,
    composition_blur: Option<Subscription>,
    dragging: bool,
    wheel: f32,
    pending: Option<PendingPaste>,
}

struct PendingPaste {
    bytes: Vec<u8>,
    scope: FocusHandle,
    confirm: FocusHandle,
    _blur: Subscription,
}

pub(super) fn subscribe(window: &Window, cx: &mut Context<TerminalView>) -> Subscription {
    let owner = window.window_handle();
    let weak = cx.weak_entity();
    cx.intercept_keystrokes(move |event, window, cx| {
        if window.window_handle() != owner {
            return;
        }
        let Some(view) = weak.upgrade() else { return };
        let terminal = view.read(cx);
        let key = &event.keystroke;
        if let Some(ask) = &terminal.input.pending {
            if ask.confirm.is_focused(window) || ask.scope.contains_focused(window, cx) {
                match key.key.as_str() {
                    "escape" => view.update(cx, |this, cx| this.answer_paste(false, window, cx)),
                    "left" => crate::keynav::prev_within(&ask.scope.clone(), window, cx),
                    "right" => crate::keynav::next_within(&ask.scope.clone(), window, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }
            return;
        }
        if !terminal.focus.is_focused(window) || (key.key == "escape" && cx.has_active_drag()) {
            return;
        }
        let action = route(key, event.input_preference);
        if matches!(action, Key::Pass) {
            return;
        }
        cx.stop_propagation();
        view.update(cx, |this, cx| match action {
            Key::Copy => {
                let selected = this
                    .session
                    .as_ref()
                    .and_then(|session| session.grid().lock().selection_to_string());
                if let Some(text) = selected.filter(|text| !text.is_empty()) {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            Key::Scroll(scroll) => this.scroll(scroll, cx),
            Key::Paste => {
                if this.running()
                    && let Some(item) = cx.read_from_clipboard()
                {
                    this.paste(item, window, cx);
                }
            }
            Key::Text(text) => this.replace_text_in_range(None, text, window, cx),
            Key::Control => this.write_input(|mode| sequence(key, mode), cx),
            Key::Pass => unreachable!(),
        });
    })
}

enum Key<'a> {
    Pass,
    Copy,
    Paste,
    Scroll(Scroll),
    Text(&'a str),
    Control,
}

fn route(key: &Keystroke, preference: InputPreference) -> Key<'_> {
    let m = key.modifiers;
    // A dead key may carry the accent as key_char before there is any text to commit.
    if preference == InputPreference::CharacterInput || m.platform || key.is_modifier_key() {
        return Key::Pass;
    }
    match (m.control, m.alt, m.shift, key.key.as_str()) {
        (false, true, false, "f4")
        | (false, false, _, "f6")
        | (
            true,
            false,
            false,
            "w" | "f4" | "t" | "pageup" | "pagedown" | "1" | "2" | "3" | "4" | "5" | "6" | "7"
            | "8" | "9",
        )
        | (true, false, _, "tab")
        | (true, false, true, "p") => Key::Pass,
        (true, false, true, "c") => Key::Copy,
        (true, false, true, "v") | (false, false, true, "insert") => Key::Paste,
        (false, false, true, "pageup") => Key::Scroll(Scroll::PageUp),
        (false, false, true, "pagedown") => Key::Scroll(Scroll::PageDown),
        // Consume printable keys here so even a bound character (e.g. Space) types exactly once.
        (false, false, _, _) | (true, true, _, _) => match key.key_char.as_deref() {
            Some(text) if !text.is_empty() && !text.chars().any(char::is_control) => {
                Key::Text(text)
            }
            _ => Key::Control,
        },
        _ => Key::Control,
    }
}

/// xterm names modifiers by 1 + Shift + 2*Alt + 4*Ctrl. A modified key always uses CSI.
fn sequence(key: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let m = key.modifiers;
    let name = key.key.as_str();
    let mut modifier = 1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.control);
    let cursor = mode.contains(TermMode::APP_CURSOR);
    let (number, suffix, ss3) = match name {
        "enter" => return Some(vec![b'\r']),
        "tab" if m.shift => return Some(b"\x1b[Z".to_vec()),
        "tab" => return Some(vec![b'\t']),
        "escape" => return Some(vec![0x1b]),
        "backspace" => return Some(vec![0x7f]),
        "up" => (1, 'A', cursor),
        "down" => (1, 'B', cursor),
        "right" => (1, 'C', cursor),
        "left" => (1, 'D', cursor),
        "home" => (1, 'H', cursor),
        "end" => (1, 'F', cursor),
        "insert" => (2, '~', false),
        "delete" => (3, '~', false),
        "pageup" => (5, '~', false),
        "pagedown" => (6, '~', false),
        _ if name.starts_with('f') && name.len() > 1 => {
            let mut n = name[1..].parse::<u8>().ok()?;
            // xterm's F13 through F24 are shifted F1 through F12.
            if (13..=24).contains(&n) {
                n -= 12;
                modifier = ((modifier - 1) | 1) + 1;
            }
            match n {
                1..=4 => (1, char::from(b'P' + n - 1), true),
                5..=12 => (
                    [15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)],
                    '~',
                    false,
                ),
                _ => return None,
            }
        }
        _ if m.control => {
            let code = match name.as_bytes() {
                [c] if c.is_ascii_alphabetic() => c.to_ascii_uppercase() - b'@',
                b"space" | b"@" => 0,
                b"[" => 27,
                b"\\" => 28,
                b"]" => 29,
                b"^" => 30,
                b"_" => 31,
                _ => return None,
            };
            return Some(if m.alt { vec![0x1b, code] } else { vec![code] });
        }
        _ if m.alt => {
            let text = key
                .key_char
                .as_deref()
                .unwrap_or(if name == "space" { " " } else { name });
            if text.chars().count() != 1 {
                return None;
            }
            let mut bytes = Vec::with_capacity(1 + text.len());
            bytes.push(0x1b);
            bytes.extend_from_slice(text.as_bytes());
            if m.shift && key.key_char.is_none() {
                bytes.make_ascii_uppercase();
            }
            return Some(bytes);
        }
        _ => return None,
    };
    Some(if modifier != 1 {
        format!("\x1b[{number};{modifier}{suffix}").into_bytes()
    } else if suffix == '~' {
        format!("\x1b[{number}~").into_bytes()
    } else {
        vec![0x1b, if ss3 { b'O' } else { b'[' }, suffix as u8]
    })
}

pub(super) fn surface(div: Stateful<Div>, cx: &mut Context<TerminalView>) -> Stateful<Div> {
    div.key_context("Terminal")
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, event: &MouseDownEvent, window, cx| {
                window.focus(&this.focus, cx);
                this.input.dragging = true;
                this.select_at(event.position, true, cx);
            }),
        )
        .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
            if this.input.dragging && event.dragging() {
                this.select_at(event.position, false, cx);
            }
        }))
        .on_mouse_up(MouseButton::Left, cx.listener(TerminalView::end_selection))
        .on_mouse_up_out(MouseButton::Left, cx.listener(TerminalView::end_selection))
        .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
            cx.stop_propagation();
            let height = this.cell.height;
            let delta = event
                .delta
                .pixel_delta_by_page(height, this.bounds.size.height);
            this.input.wheel += delta.y / height;
            let lines = this.input.wheel as i32;
            if lines != 0 {
                this.input.wheel = this.input.wheel.fract();
                this.scroll(Scroll::Delta(lines), cx);
            }
        }))
}

impl TerminalView {
    fn select_at(&self, position: Point<Pixels>, start: bool, cx: &mut Context<Self>) {
        let Some(session) = &self.session else { return };
        let local = position - self.bounds.origin;
        let x = local.x / self.cell.width;
        let y = local.y / self.cell.height;
        let mut term = session.grid().lock();
        let column = (x as usize).min(term.columns() - 1);
        let line = (y as usize).min(term.screen_lines() - 1);
        let side = if x < column as f32 + 0.5 {
            Side::Left
        } else {
            Side::Right
        };
        let point = viewport_to_point(
            term.grid().display_offset(),
            GridPoint::new(line, Column(column)),
        );
        if start {
            term.selection = Some(Selection::new(SelectionType::Simple, point, side));
        } else if let Some(selection) = &mut term.selection {
            selection.update(point, side);
        }
        drop(term);
        cx.notify();
    }

    fn end_selection(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.input.dragging {
            self.input.dragging = false;
            self.select_at(event.position, false, cx);
        }
    }

    fn scroll(&self, scroll: Scroll, cx: &mut Context<Self>) {
        if let Some(session) = &self.session {
            session.grid().lock().scroll_display(scroll);
            cx.notify();
        }
    }

    fn write_input(
        &mut self,
        encode: impl FnOnce(TermMode) -> Option<Vec<u8>>,
        cx: &mut Context<Self>,
    ) {
        if !self.running() || self.input.pending.is_some() {
            return;
        }
        let Some(session) = &self.session else { return };
        let mut term = session.grid().lock();
        let Some(bytes) = encode(*term.mode()) else {
            return;
        };
        if term.grid().display_offset() != 0 {
            term.scroll_display(Scroll::Bottom);
        }
        term.selection = None;
        drop(term);
        self.input.wheel = 0.;
        self.send(bytes, cx);
    }

    fn answer_paste(&mut self, confirm: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ask) = self.input.pending.take() {
            window.focus(&self.focus, cx);
            if confirm {
                self.write_input(|_| Some(ask.bytes), cx);
            }
            cx.notify();
        }
    }

    pub(super) fn paste_dialog(
        &self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let ask = self.input.pending.as_ref()?;
        let dialog = Dialog::new(
            "terminal-paste-dialog",
            t!("terminal.paste_title").into_owned(),
        )
        .alert(true)
        .message(t!("terminal.paste_message").into_owned())
        .focus_scope(&ask.scope)
        .on_dismiss(cx.listener(|this, _: &MouseDownEvent, window, cx| {
            this.answer_paste(false, window, cx);
        }))
        .buttons(DialogButtons::new(
            Button::new("terminal-paste-cancel", t!("confirm.cancel").into_owned()).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.answer_paste(false, window, cx);
                }),
            ),
            Button::new("terminal-paste-confirm", t!("menu.paste").into_owned())
                .track_focus(&ask.confirm)
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.answer_paste(true, window, cx);
                })),
        ));
        Some(dialog.into_any_element())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Paste {
    Empty,
    Send(Vec<u8>),
    Ask(Vec<u8>),
}

fn paste_bytes(text: String, bracketed: bool) -> Paste {
    let mut bytes = text.into_bytes();
    let mut previous_cr = false;
    let mut multiline = false;
    bytes.retain_mut(|byte| {
        if matches!(*byte, 0 | 0x1b) {
            return false;
        }
        let crlf = previous_cr && *byte == b'\n';
        previous_cr = *byte == b'\r';
        if matches!(*byte, b'\r' | b'\n') {
            multiline = true;
            *byte = if bracketed { b'\n' } else { b'\r' };
        }
        !crlf
    });
    if bytes.is_empty() {
        return Paste::Empty;
    }
    if bracketed {
        bytes.reserve(12);
        bytes.splice(..0, *b"\x1b[200~");
        bytes.extend_from_slice(b"\x1b[201~");
    } else if multiline {
        return Paste::Ask(bytes);
    }
    Paste::Send(bytes)
}

/// An input method only sees its own composition, never the shell's output or past input.
impl EntityInputHandler for TerminalView {
    fn accepts_text_input(&self, window: &mut Window, _: &mut Context<Self>) -> bool {
        self.focus.is_focused(window) && self.running() && self.input.pending.is_none()
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if !self.accepts_text_input(window, cx) {
            return;
        }
        // ClipboardItem::text also turns file drops into paths. Only take plain text entries.
        let text = item
            .into_entries()
            .filter_map(|entry| match entry {
                ClipboardEntry::String(value) => Some(value.into_text()),
                _ => None,
            })
            .reduce(|mut text, part| {
                text.push_str(&part);
                text
            });
        let Some(text) = text else { return };
        let Some(session) = &self.session else { return };
        let bracketed = session
            .grid()
            .lock()
            .mode()
            .contains(TermMode::BRACKETED_PASTE);
        match paste_bytes(text, bracketed) {
            Paste::Empty => (),
            Paste::Send(bytes) => self.write_input(|_| Some(bytes), cx),
            Paste::Ask(bytes) => {
                let scope = cx.focus_handle();
                let confirm = cx.focus_handle();
                let blur = cx.on_focus_out(&scope, window, |this, _, _, cx| {
                    this.input.pending = None;
                    cx.notify();
                });
                window.focus(&confirm, cx);
                self.input.pending = Some(PendingPaste {
                    bytes,
                    scope,
                    confirm,
                    _blur: blur,
                });
                cx.notify();
            }
        }
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.input.selection.clone(),
            reversed: false,
        })
    }

    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let text = &self.input.marked;
        let (start, from) = utf16_offset(text, range.start);
        let (end, to) = utf16_offset(text, range.end.max(range.start));
        *adjusted = Some(from..to);
        Some(text[start..end].to_owned())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let marked = &self.input.marked;
        (!marked.is_empty()).then(|| 0..marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.input.composition_blur = None;
        if !self.input.marked.is_empty() {
            self.input.marked.clear();
            self.input.selection = 0..0;
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.unmark_text(window, cx);
        if !text.is_empty() && self.focus.is_focused(window) {
            self.write_input(|_| Some(text.as_bytes().to_vec()), cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.accepts_text_input(window, cx) {
            return;
        }
        let marked = &mut self.input.marked;
        if let Some(range) = range {
            let (start, _) = utf16_offset(marked, range.start);
            let (end, _) = utf16_offset(marked, range.end);
            marked.replace_range(start..end.max(start), text);
        } else {
            text.clone_into(marked);
        }
        let end = marked.encode_utf16().count();
        self.input.selection = selected.map_or(end..end, |r| r.start.min(end)..r.end.min(end));
        if end == 0 {
            self.input.composition_blur = None;
        } else if self.input.composition_blur.is_none() {
            self.input.composition_blur = Some(cx.on_blur(&self.focus, window, Self::unmark_text));
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(self.cursor_bounds())
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

/// Byte and UTF-16 positions at the next character boundary, clamped to the composition.
fn utf16_offset(text: &str, requested: usize) -> (usize, usize) {
    let mut units = 0;
    for (byte, c) in text.char_indices() {
        if units >= requested {
            return (byte, units);
        }
        units += c.len_utf16();
    }
    (text.len(), units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_controls_do_not_trigger_workspace_commands() {
        for (stroke, expected) in [
            ("ctrl-c", "\x03"),
            ("ctrl-d", "\x04"),
            ("ctrl-l", "\x0c"),
            ("ctrl-v", "\x16"),
            ("alt-x", "\x1bx"),
            ("alt-shift-x", "\x1bX"),
            ("enter", "\r"),
            ("tab", "\t"),
            ("shift-tab", "\x1b[Z"),
            ("escape", "\x1b"),
            ("backspace", "\x7f"),
            ("up", "\x1b[A"),
            ("ctrl-left", "\x1b[1;5D"),
            ("home", "\x1b[H"),
            ("insert", "\x1b[2~"),
            ("delete", "\x1b[3~"),
            ("pagedown", "\x1b[6~"),
            ("f1", "\x1bOP"),
            ("f5", "\x1b[15~"),
            ("f12", "\x1b[24~"),
        ] {
            let key = Keystroke::parse(stroke).unwrap().with_simulated_ime();
            assert!(
                matches!(route(&key, InputPreference::KeyBindings), Key::Control),
                "{stroke}"
            );
            assert_eq!(
                sequence(&key, TermMode::NONE).as_deref(),
                Some(expected.as_bytes()),
                "{stroke}"
            );
        }
        for (stroke, expected) in [("left", "\x1bOD"), ("end", "\x1bOF")] {
            let key = Keystroke::parse(stroke).unwrap();
            assert_eq!(
                sequence(&key, TermMode::APP_CURSOR).as_deref(),
                Some(expected.as_bytes())
            );
        }
    }

    #[test]
    fn terminal_shortcuts_leave_text_and_navigation_to_the_right_handler() {
        let route_key = |key: &'static str| {
            let key = Keystroke::parse(key).unwrap().with_simulated_ime();
            matches!(route(&key, InputPreference::KeyBindings), Key::Pass)
        };
        for key in [
            "ctrl-w",
            "ctrl-f4",
            "alt-f4",
            "ctrl-t",
            "ctrl-tab",
            "ctrl-shift-tab",
            "ctrl-pageup",
            "ctrl-pagedown",
            "ctrl-1",
            "ctrl-9",
            "ctrl-shift-p",
            "f6",
            "shift-f6",
        ] {
            assert!(route_key(key), "{key}");
        }
        fn routed(key: &Keystroke) -> Key<'_> {
            route(key, InputPreference::KeyBindings)
        }
        assert!(matches!(
            routed(&Keystroke::parse("ctrl-shift-c").unwrap()),
            Key::Copy
        ));
        for key in ["ctrl-shift-v", "shift-insert"] {
            assert!(matches!(
                routed(&Keystroke::parse(key).unwrap()),
                Key::Paste
            ));
        }
        assert!(matches!(
            routed(&Keystroke::parse("shift-pageup").unwrap()),
            Key::Scroll(Scroll::PageUp)
        ));
        let altgr = Keystroke::parse("ctrl-alt-q->@").unwrap();
        assert!(matches!(
            route(&altgr, InputPreference::CharacterInput),
            Key::Pass
        ));
        let accent = Keystroke::parse("'->´").unwrap();
        assert!(matches!(
            route(&accent, InputPreference::CharacterInput),
            Key::Pass
        ));
        let typed = Keystroke::parse("a->ą").unwrap();
        assert!(matches!(routed(&typed), Key::Text("ą")));
    }

    #[test]
    fn terminal_paste_cannot_escape_its_brackets_or_run_unconfirmed_lines() {
        let text = "Ω\0\r\nnext\rlast\x1b[201~\n";
        assert_eq!(
            paste_bytes(text.into(), true),
            Paste::Send("\x1b[200~Ω\nnext\nlast[201~\n\x1b[201~".as_bytes().to_vec())
        );
        assert_eq!(
            paste_bytes(text.into(), false),
            Paste::Ask("Ω\rnext\rlast[201~\r".as_bytes().to_vec())
        );
        assert_eq!(
            paste_bytes("run\r".into(), false),
            Paste::Ask(b"run\r".to_vec())
        );
        assert_eq!(
            paste_bytes("a\x1b\0b".into(), false),
            Paste::Send(b"ab".to_vec())
        );
        assert_eq!(paste_bytes("\x1b\0".into(), true), Paste::Empty);
    }
}
