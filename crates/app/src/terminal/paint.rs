// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use std::ops::Range;

use alacritty_terminal::{
    index::Point,
    term::{RenderableContent, cell::Flags, color::Colors, point_to_viewport},
    vte::ansi::{Color, CursorShape, NamedColor, Rgb},
};
use arke_ui::theme;
use gpui::{
    App, BorderStyle, Bounds, ContentMask, Font, FontStyle, FontWeight, Pixels, Rgba, SharedString,
    Size, TextAlign, TextRun, UnderlineStyle, Window, fill, outline, point, px, size,
};

use super::TerminalView;

impl Frame {
    pub(super) fn measure(&mut self, window: &mut Window, font: &Font, em: Pixels) -> Size<Pixels> {
        let text = window.text_system();
        let id = text.resolve_font(font);
        let width = text.em_layout_width(id, em);
        self.proportional = (width - text.layout_width(id, em, 'i')).abs() > px(0.1);
        size(width.max(px(1.)), (em * theme::LH_TIGHT).ceil())
    }
}

/// Reuse the two buffers across frames. Only the visible rows cross the grid lock.
#[derive(Default)]
pub(super) struct Frame {
    proportional: bool,
    chars: String,
    runs: Vec<Run>,
    colors: Colors,
    cursor: Option<Cursor>,
}

#[derive(Clone, Copy, PartialEq)]
struct Cursor {
    point: Point<usize>,
    columns: usize,
    shape: CursorShape,
}

struct Run {
    point: Point<usize>,
    columns: usize,
    text: Range<usize>,
    style: Style,
}

#[derive(Clone, Copy, PartialEq)]
struct Style {
    fg: Color,
    bg: Color,
    flags: Flags,
    selected: bool,
    nerd: bool,
    block: Option<char>,
}

impl Frame {
    fn read(&mut self, content: RenderableContent<'_>) {
        self.chars.clear();
        self.runs.clear();
        self.colors = *content.colors;
        self.cursor = None;
        for indexed in content.display_iter {
            let cell = indexed.cell;
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let Some(point) = point_to_viewport(content.display_offset, indexed.point) else {
                continue;
            };
            if point.column.0 == 0 && point.line != 0 {
                self.chars.push('\n');
            }
            let columns = if cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            if indexed.point == content.cursor.point {
                self.cursor = Some(Cursor {
                    point,
                    columns,
                    shape: content.cursor.shape,
                });
            }
            let style = Style {
                fg: cell.fg,
                bg: cell.bg,
                block: (matches!(cell.c, '\u{2580}'..='\u{259f}')
                    && !cell.flags.intersects(Flags::HIDDEN | Flags::ALL_UNDERLINES)
                    && cell.zerowidth().is_none())
                .then_some(cell.c),
                flags: cell.flags - Flags::WRAPLINE,
                // Private-use glyphs need the bundled face even with a plain system font.
                nerd: matches!(cell.c, '\u{e000}'..='\u{f8ff}' | '\u{f0000}'..='\u{ffffd}'),
                selected: content.selection.is_some_and(|selection| {
                    selection.contains_cell(&indexed, content.cursor.point, CursorShape::Hidden)
                }),
            };
            let start = self.chars.len();
            if cell.flags.contains(Flags::HIDDEN) || cell.c == '\t' {
                self.chars.extend(std::iter::repeat_n(' ', columns));
            } else {
                self.chars.push(cell.c);
                if let Some(marks) = cell.zerowidth() {
                    self.chars.extend(marks);
                }
            }
            if let Some(run) = self.runs.last_mut()
                && run.point.line == point.line
                && run.style == style
                // GPUI can mistake a narrow letter for a combining mark. Keep its cell origin
                // explicit in proportional fonts, but still batch blank space and wide clusters.
                && (!self.proportional || columns == 2 || cell.c == ' ' || style.nerd || style.block.is_some())
            {
                run.columns += columns;
                run.text.end = self.chars.len();
            } else {
                self.runs.push(Run {
                    point,
                    columns,
                    text: start..self.chars.len(),
                    style,
                });
            }
        }
    }

    pub(super) fn text(&self) -> String {
        let mut text = String::new();
        for (index, line) in self
            .chars
            .trim_end_matches([' ', '\n'])
            .split('\n')
            .enumerate()
        {
            if index != 0 {
                text.push('\n');
            }
            text.push_str(line.trim_end_matches(' '));
        }
        text
    }
}

fn rgb(value: Rgb) -> Rgba {
    gpui::rgb(u32::from_be_bytes([0, value.r, value.g, value.b]))
}

fn color(value: Color, colors: &Colors) -> Rgba {
    match value {
        Color::Spec(value) => rgb(value),
        Color::Indexed(i) => colors[i as usize]
            .map(rgb)
            .unwrap_or_else(|| theme::terminal_indexed(i)),
        Color::Named(name) => colors[name].map(rgb).unwrap_or_else(|| match name {
            NamedColor::Background => theme::paper(),
            NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground => {
                theme::text()
            }
            NamedColor::Cursor => theme::signal_line(),
            _ if name >= NamedColor::DimBlack => theme::terminal_indexed(name.to_bright() as u8),
            _ => theme::terminal_indexed(name as u8),
        }),
    }
}

impl Style {
    fn colors(self, colors: &Colors) -> (Rgba, Rgba) {
        let fg = color(self.fg, colors);
        let bg = color(self.bg, colors);
        if self.flags.contains(Flags::INVERSE) {
            (bg, fg)
        } else {
            (fg, bg)
        }
    }
}

// Font bearings and line spacing leave seams in block art. GPUI snaps both edges of
// each quad to device pixels. Horizontal bars can span the whole same-color run.
fn paint_blocks(
    window: &mut Window,
    run: &Run,
    c: char,
    rect: Bounds<Pixels>,
    width: Pixels,
    fg: Rgba,
) {
    let mut bar = rect;
    match c {
        '▀' => bar.size.height *= 0.5,
        '▁'..='█' => {
            let eighths = u32::from(c) - u32::from('▁') + 1;
            bar.size.height *= eighths as f32 / 8.;
            bar.origin.y = rect.bottom() - bar.size.height;
        }
        '▔' => bar.size.height *= 0.125,
        '░'..='▓' => {
            let quarters = u32::from(c) - u32::from('░') + 1;
            window.paint_quad(fill(rect, fg.opacity(quarters as f32 / 4.)));
            return;
        }
        _ => {
            for i in 0..run.columns {
                let x = rect.left() + width * i;
                let mut cell = Bounds::new(point(x, rect.top()), size(width, rect.size.height));
                match c {
                    '▉'..='▏' => {
                        cell.size.width *= (u32::from('▏') + 1 - u32::from(c)) as f32 / 8.
                    }
                    '▐' | '▕' => {
                        cell.size.width *= if c == '▐' { 0.5 } else { 0.125 };
                        cell.origin.x += width - cell.size.width;
                    }
                    _ => {
                        // U+2596..U+259F, bits in reading order: TL, TR, BL, BR.
                        let mask = [4, 8, 1, 13, 9, 7, 11, 2, 6, 14][c as usize - '▖' as usize];
                        let half = size(width * 0.5, cell.size.height * 0.5);
                        for bit in 0usize..4 {
                            if mask & (1 << bit) != 0 {
                                let offset = point(half.width * (bit % 2), half.height * (bit / 2));
                                window
                                    .paint_quad(fill(Bounds::new(cell.origin + offset, half), fg));
                            }
                        }
                        continue;
                    }
                }
                window.paint_quad(fill(cell, fg));
            }
            return;
        }
    }
    window.paint_quad(fill(bar, fg));
}

fn text_run(len: usize, mut font: Font, fg: Rgba, flags: Flags) -> TextRun {
    if flags.contains(Flags::BOLD) {
        font.weight = FontWeight::BOLD;
    }
    if flags.contains(Flags::ITALIC) {
        font.style = FontStyle::Italic;
    }
    TextRun {
        len,
        font,
        color: fg.into(),
        background_color: None,
        underline: flags
            .intersects(Flags::ALL_UNDERLINES)
            .then_some(UnderlineStyle {
                thickness: px(1.),
                color: None,
                wavy: flags.contains(Flags::UNDERCURL),
            }),
        strikethrough: None,
    }
}

impl TerminalView {
    pub(super) fn refresh_grid(&mut self, window: &mut Window) {
        let Some(session) = &self.session else { return };
        let Some(grid) = session.grid().try_lock_unfair() else {
            window.request_animation_frame();
            return;
        };
        let previous = self.frame.cursor;
        self.frame.read(grid.renderable_content());
        drop(grid);
        if previous != self.frame.cursor && self.focus.is_focused(window) {
            window.invalidate_character_coordinates();
        }
    }

    fn cells(
        &self,
        origin: gpui::Point<Pixels>,
        start: Point<usize>,
        columns: usize,
    ) -> Bounds<Pixels> {
        Bounds::new(
            origin
                + point(
                    self.cell.width * start.column.0,
                    self.cell.height * start.line,
                ),
            size(self.cell.width * columns, self.cell.height),
        )
    }

    pub(super) fn cursor_bounds(&self) -> Bounds<Pixels> {
        match self.frame.cursor {
            Some(cursor) => self.cells(self.bounds.origin, cursor.point, cursor.columns),
            None => Bounds::new(self.bounds.origin, self.cell),
        }
    }

    pub(super) fn paint_grid(&self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let font = &self.face;
        let em = self.em;
        let icons = std::cell::OnceCell::new();
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for run in &self.frame.runs {
                let rect = self.cells(bounds.origin, run.point, run.columns);
                let (fg, bg) = run.style.colors(&self.frame.colors);
                // Only the default background lets the Explorer image show through.
                if run.style.bg != Color::Named(NamedColor::Background)
                    || run.style.flags.contains(Flags::INVERSE)
                    || self.frame.colors[NamedColor::Background].is_some()
                {
                    window.paint_quad(fill(rect, bg));
                }
                if let Some(block) = run.style.block {
                    paint_blocks(window, run, block, rect, self.cell.width, fg);
                }
                if run.style.selected {
                    window.paint_quad(fill(rect, theme::text_selection()));
                }
                if run.style.block.is_some() {
                    continue;
                }
                let flags = run.style.flags;
                let mut text = &self.frame.chars[run.text.clone()];
                if !flags.intersects(Flags::ALL_UNDERLINES) {
                    text = text.trim_end_matches(' ');
                }
                if text.is_empty() {
                    continue;
                }
                let width = if flags.contains(Flags::WIDE_CHAR) {
                    self.cell.width * 2.
                } else {
                    self.cell.width
                };
                let face = if run.style.nerd && font.family.as_str() != super::DEFAULT_FONT {
                    icons.get_or_init(|| super::font(""))
                } else {
                    font
                };
                let style = text_run(text.len(), face.clone(), fg, flags);
                let line = window.text_system().shape_line(
                    SharedString::new(text),
                    em,
                    &[style],
                    Some(width),
                );
                let _ = line.paint(
                    rect.origin,
                    self.cell.height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            let Some(cursor) = self.frame.cursor.filter(|_| self.running()) else {
                return;
            };
            let mut rect = self.cursor_bounds();
            let focused = self.focus.is_focused(window);
            if focused && !self.input.marked.is_empty() {
                let marked = &self.input.marked;
                let text = if marked.contains('\n') {
                    marked.replace('\n', " ").into()
                } else {
                    SharedString::new(marked)
                };
                let style = text_run(text.len(), font.clone(), theme::text(), Flags::UNDERLINE);
                let line = window.text_system().shape_line(text, em, &[style], None);
                rect.size.width = line.width().max(self.cell.width);
                rect.origin.x = rect
                    .left()
                    .min(bounds.right() - rect.size.width)
                    .max(bounds.left());
                window.paint_quad(fill(rect, theme::surface()));
                let _ = line.paint(
                    rect.origin,
                    self.cell.height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
                return;
            }
            let mut color = color(Color::Named(NamedColor::Cursor), &self.frame.colors);
            match cursor.shape {
                CursorShape::Hidden => return,
                _ if !focused || cursor.shape == CursorShape::HollowBlock => {
                    window.paint_quad(outline(rect, color, BorderStyle::Solid));
                    return;
                }
                CursorShape::Beam => rect.size.width = theme::s_2(),
                CursorShape::Underline => {
                    rect.origin.y = rect.bottom() - theme::s_2();
                    rect.size.height = theme::s_2();
                }
                // Even an explicit cursor color must not obscure the glyph beneath it.
                CursorShape::Block | CursorShape::HollowBlock => color.a = theme::signal_line().a,
            }
            window.paint_quad(fill(rect, color));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::{
        event::VoidListener,
        grid::Scroll,
        index::{Column, Line, Side},
        selection::{Selection, SelectionType},
        term::{Term, test::TermSize},
        vte::ansi::Processor,
    };

    #[test]
    fn terminal_viewport_retains_combining_marks_and_counts_wide_columns() {
        let mut term = Term::new(Default::default(), &TermSize::new(12, 2), VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, "old\r\ne\u{301}\u{754c}x\r\nnew".as_bytes());
        let mut frame = Frame::default();
        frame.read(term.renderable_content());
        assert_eq!(frame.text(), "e\u{301}\u{754c}x\nnew");
        assert_eq!(frame.cursor.unwrap().point, Point::new(1, Column(3)));

        term.scroll_display(Scroll::Delta(1));
        let spacer = Point::new(Line(0), Column(2));
        let mut selection = Selection::new(SelectionType::Simple, spacer, Side::Left);
        selection.update(spacer, Side::Right);
        term.selection = Some(selection);
        frame.read(term.renderable_content());
        assert_eq!(frame.text(), "old\ne\u{301}\u{754c}x");
        assert!(frame.cursor.is_none());
        let selected = frame.runs.iter().find(|run| run.style.selected).unwrap();
        assert_eq!(selected.point, Point::new(1, Column(1)));
        assert_eq!(selected.columns, 2);
        assert_eq!(&frame.chars[selected.text.clone()], "\u{754c}");
    }

    #[test]
    fn terminal_nerd_icons_and_emoji_keep_following_text_in_its_column() {
        let mut term = Term::new(Default::default(), &TermSize::new(20, 1), VoidListener);
        let mut parser: Processor = Processor::new();
        let text = "a\u{e0b0}\u{f1200}b\u{1f680}c\u{754c}e\u{301}";
        for byte in text.bytes() {
            parser.advance(&mut term, &[byte]);
        }
        let mut frame = Frame::default();
        frame.read(term.renderable_content());
        assert_eq!(frame.text(), text);
        assert_eq!(frame.cursor.unwrap().point.column, Column(10));
        let icons = frame.runs.iter().find(|run| run.style.nerd).unwrap();
        assert_eq!(&frame.chars[icons.text.clone()], "\u{e0b0}\u{f1200}");
        assert_eq!(icons.columns, 2);
        assert!(
            frame.runs.iter().any(|run| run.point.column == Column(6)
                && frame.chars[run.text.clone()].starts_with('c'))
        );
    }

    #[test]
    fn terminal_proportional_text_anchors_narrow_letters_and_keeps_marks_together() {
        let mut term = Term::new(Default::default(), &TermSize::new(16, 1), VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, "i i\u{301}W".as_bytes());
        let mut frame = Frame {
            proportional: true,
            ..Frame::default()
        };
        frame.read(term.renderable_content());
        let ink: Vec<_> = frame
            .runs
            .iter()
            .filter_map(|run| {
                let text = frame.chars[run.text.clone()].trim_end();
                (!text.is_empty()).then_some((run.point.column.0, text))
            })
            .collect();
        assert_eq!(ink, [(0, "i"), (2, "i\u{301}"), (3, "W")]);
    }

    #[test]
    fn terminal_resolves_palette_overrides_and_inverts_truecolor() {
        let mut term = Term::new(Default::default(), &TermSize::new(12, 1), VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(
            &mut term,
            b"\x1b]4;1;rgb:12/34/56\x07\x1b[31;48;2;9;8;7;7;1;4mX\x1b[0;8msecret\x1b[?25l",
        );
        let mut frame = Frame::default();
        frame.read(term.renderable_content());
        assert_eq!(frame.text(), "X");
        assert_eq!(frame.cursor.unwrap().shape, CursorShape::Hidden);
        let style = frame.runs[0].style;
        assert!(style.flags.contains(Flags::BOLD | Flags::UNDERLINE));
        let (fg, bg) = style.colors(&frame.colors);
        assert_eq!(u32::from(fg), 0x090807ff);
        assert_eq!(u32::from(bg), 0x123456ff);
    }
}
