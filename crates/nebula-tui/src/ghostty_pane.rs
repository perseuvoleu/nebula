//! Optional pane engine backed by Ghostty's VT state machine
//! (`libghostty-vt`), behind the `ghostty` cargo feature.
//!
//! Not a full replacement yet: [`AttachedTerm`] feeds the same bytes to both
//! engines, because vt100 still drives links, selection, mouse modes and
//! sizing. Only the *drawing* of the attached pane comes from Ghostty.
//! `NEBULA_GHOSTTY=0` puts drawing back on vt100 + tui-term as well.
//!
//! Drawing is our own pass over the render-state iterators rather than the
//! `ratatui-ghostty` widget, for two reasons: that crate pins libghostty-vt
//! 0.1, which links the engine as a dylib with no rpath (an installed binary
//! then dies with "Library not loaded"), and it resolves every palette color
//! to RGB. Nebula's panes must keep emitting `Color::Indexed` for palette
//! entries so the host terminal's own theme still colors agent output, the
//! way vt100 + tui-term does today.
//!
//! [`AttachedTerm`]: crate::app::AttachedTerm

use libghostty_vt::render::{CellIterator, CursorVisualStyle, Dirty, RenderState, RowIterator};
use libghostty_vt::style::{RgbColor, Style as GStyle, StyleColor, Underline};
use libghostty_vt::terminal::{Options, ScrollViewport, Terminal};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};

/// Same scrollback depth the vt100 pane keeps.
const SCROLLBACK: usize = 10_000;

/// Is the Ghostty engine on for this process? It is, unless
/// `NEBULA_GHOSTTY=0` opts back out to vt100 + tui-term.
pub fn enabled_by_env() -> bool {
    !matches!(
        std::env::var("NEBULA_GHOSTTY").as_deref(),
        Ok("0") | Ok("false") | Ok("no") | Ok("off")
    )
}

/// One pane's Ghostty terminal plus the render state its drawing needs.
pub struct GhosttyPane {
    term: Terminal<'static, 'static>,
    render: RenderState<'static>,
    cols: u16,
    rows: u16,
    /// Scrollback offset in rows; 0 = live tail. Mirrors `AttachedTerm::scroll`.
    scroll: usize,
    /// The cells of the last frame, without its cursor. A frame reads from
    /// the engine only the rows that changed since.
    drawn: Buffer,
    /// The default colors `drawn` was styled with.
    drawn_defaults: (Color, Color),
}

impl GhosttyPane {
    /// `None` if the engine refuses to allocate — the caller falls back to
    /// vt100 rather than losing the pane.
    pub fn new(cols: u16, rows: u16) -> Option<Self> {
        // libghostty-vt discards its own log messages unless a logger is
        // installed; leaving it that way keeps its "unimplemented mode"
        // warnings off the tty the alternate screen is drawn on.
        let term = Terminal::new(Options {
            cols: cols.max(1),
            rows: rows.max(1),
            max_scrollback: SCROLLBACK,
        })
        .ok()?;
        let render = RenderState::new().ok()?;
        Some(Self {
            term,
            render,
            cols: cols.max(1),
            rows: rows.max(1),
            scroll: 0,
            drawn: Buffer::default(),
            drawn_defaults: (Color::Reset, Color::Reset),
        })
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.term.vt_write(data);
        // Output scrolls the viewport back to the tail; re-apply the offset
        // the pane is holding so scrollback stays put while a session streams.
        if self.scroll > 0 {
            self.apply_scroll();
        }
    }

    pub fn set_size(&mut self, cols: u16, rows: u16) {
        let (cols, rows) = (cols.max(1), rows.max(1));
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        if self.term.resize(cols, rows, 0, 0).is_ok() {
            self.cols = cols;
            self.rows = rows;
        }
    }

    /// Rows scrolled back from the live tail; 0 = tail.
    pub fn set_scroll(&mut self, scroll: usize) {
        self.scroll = scroll;
        self.apply_scroll();
    }

    fn apply_scroll(&mut self) {
        self.term.scroll_viewport(ScrollViewport::Bottom);
        if self.scroll > 0 {
            let delta = -(self.scroll.min(isize::MAX as usize) as isize);
            self.term.scroll_viewport(ScrollViewport::Delta(delta));
        }
    }

    /// Draw the pane into `area`. The cursor is painted as a styled cell the
    /// way tui-term does it on the vt100 path — nebula never places a
    /// hardware cursor. Returns its absolute position when visible.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer, focused: bool) -> Option<(u16, u16)> {
        let snapshot = self.render.update(&self.term).ok()?;
        let colors = snapshot.colors().ok()?;
        let defaults = (rgb(colors.foreground), rgb(colors.background));

        let size = Rect::new(0, 0, area.width.min(self.cols), area.height.min(self.rows));
        let dirty = snapshot.dirty().unwrap_or(Dirty::Full);
        let all =
            dirty == Dirty::Full || self.drawn.area != size || self.drawn_defaults != defaults;
        if all {
            self.drawn = Buffer::empty(size);
            self.drawn_defaults = defaults;
        }
        if all || dirty == Dirty::Partial {
            let mut rows = RowIterator::new().ok()?;
            let mut cells = CellIterator::new().ok()?;
            let mut row_iter = rows.update(&snapshot).ok()?;
            let mut symbol = String::new();
            for y in 0..size.height {
                let Some(row) = row_iter.next() else { break };
                if !all && !row.dirty().unwrap_or(true) {
                    continue;
                }
                let Ok(mut cell_iter) = cells.update(row) else {
                    continue;
                };
                for x in 0..size.width {
                    let Some(cell) = cell_iter.next() else { break };
                    symbol.clear();
                    if cell.graphemes_len().is_ok_and(|len| len > 0) {
                        symbol.extend(cell.graphemes().unwrap_or_default());
                    }
                    let target = &mut self.drawn[(x, y)];
                    target.reset();
                    target.set_symbol(if symbol.is_empty() { " " } else { &symbol });
                    target.set_style(
                        cell.style()
                            .map(|s| to_ratatui(&s, defaults.0, defaults.1))
                            .unwrap_or_default(),
                    );
                }
                let _ = row.set_dirty(false);
            }
            let _ = snapshot.set_dirty(Dirty::Clean);
        }
        let shown = Rect::new(area.x, area.y, size.width, size.height).intersection(*buf.area());
        for y in shown.top()..shown.bottom() {
            for x in shown.left()..shown.right() {
                buf[(x, y)] = self.drawn[(x - area.x, y - area.y)].clone();
            }
        }

        if !focused || !snapshot.cursor_visible().unwrap_or(false) {
            return None;
        }
        let cursor = snapshot.cursor_viewport().ok().flatten()?;
        if cursor.at_wide_tail || cursor.x >= area.width || cursor.y >= area.height {
            return None;
        }
        let pos = (area.x + cursor.x, area.y + cursor.y);
        if buf.area().contains(Position::new(pos.0, pos.1)) {
            let modifier = match snapshot.cursor_visual_style().ok() {
                Some(CursorVisualStyle::Underline) => Modifier::UNDERLINED,
                _ => Modifier::REVERSED,
            };
            buf[pos].modifier |= modifier;
        }
        Some(pos)
    }
}

fn rgb(c: RgbColor) -> Color {
    Color::Rgb(c.r, c.g, c.b)
}

/// A cell's color, keeping palette entries as `Color::Indexed` so the host
/// terminal's theme still applies (see the module docs).
fn color(c: StyleColor) -> Option<Color> {
    match c {
        StyleColor::None => None,
        StyleColor::Rgb(c) => Some(rgb(c)),
        StyleColor::Palette(idx) => Some(Color::Indexed(idx.0)),
    }
}

fn to_ratatui(s: &GStyle, default_fg: Color, default_bg: Color) -> Style {
    let mut modifier = Modifier::empty();
    for (on, m) in [
        (s.bold, Modifier::BOLD),
        (s.italic, Modifier::ITALIC),
        (s.faint, Modifier::DIM),
        (s.blink, Modifier::SLOW_BLINK),
        (s.inverse, Modifier::REVERSED),
        (s.invisible, Modifier::HIDDEN),
        (s.strikethrough, Modifier::CROSSED_OUT),
        (
            !matches!(s.underline, Underline::None),
            Modifier::UNDERLINED,
        ),
    ] {
        if on {
            modifier |= m;
        }
    }
    Style::default()
        .fg(color(s.fg_color).unwrap_or(default_fg))
        .bg(color(s.bg_color).unwrap_or(default_bg))
        .add_modifier(modifier)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(buf: &Buffer, area: Rect) -> Vec<String> {
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().chars().next().unwrap_or(' '))
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    fn draw(pane: &mut GhosttyPane, area: Rect) -> Vec<String> {
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, false);
        text(&buf, area)
    }

    #[test]
    fn renders_output_with_palette_colors_left_indexed() {
        let area = Rect::new(0, 0, 30, 4);
        let mut pane = GhosttyPane::new(30, 4).unwrap();
        pane.feed(b"hello \x1b[31mred\x1b[m\r\nsecond");
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, false);
        let lines = text(&buf, area);
        assert_eq!(lines[0], "hello red");
        assert_eq!(lines[1], "second");
        // SGR 31 must stay palette index 1, not ghostty's RGB for it — that
        // is what keeps the host terminal's theme in charge of pane colors.
        assert_eq!(buf[(6u16, 0u16)].fg, Color::Indexed(1));
    }

    #[test]
    fn renders_truecolor_and_attributes() {
        let area = Rect::new(0, 0, 12, 1);
        let mut pane = GhosttyPane::new(12, 1).unwrap();
        pane.feed(b"\x1b[1;4;38;2;10;20;30mx");
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, false);
        assert_eq!(buf[(0u16, 0u16)].fg, Color::Rgb(10, 20, 30));
        assert!(buf[(0u16, 0u16)].modifier.contains(Modifier::BOLD));
        assert!(buf[(0u16, 0u16)].modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn scrollback_offset_moves_the_viewport() {
        let area = Rect::new(0, 0, 20, 3);
        let mut pane = GhosttyPane::new(20, 3).unwrap();
        for i in 0..10 {
            pane.feed(format!("line {i}\r\n").as_bytes());
        }
        assert_eq!(draw(&mut pane, area)[0], "line 8");
        pane.set_scroll(3);
        assert_eq!(draw(&mut pane, area)[0], "line 5");
        pane.set_scroll(0);
        assert_eq!(draw(&mut pane, area)[0], "line 8");
    }

    /// Ghostty reflows on resize; vt100 truncates. This is the behaviour
    /// difference the A/B is meant to show off.
    #[test]
    fn resize_reflows() {
        let area = Rect::new(0, 0, 10, 2);
        let mut pane = GhosttyPane::new(20, 2).unwrap();
        pane.feed(b"abcdefghijklmno");
        pane.set_size(10, 2);
        let lines = draw(&mut pane, area);
        assert_eq!(lines[0], "abcdefghij");
        assert_eq!(lines[1], "klmno");
    }

    #[test]
    fn cursor_is_painted_only_when_focused() {
        let area = Rect::new(0, 0, 6, 1);
        let mut pane = GhosttyPane::new(6, 1).unwrap();
        pane.feed(b"ab");
        let mut buf = Buffer::empty(area);
        assert_eq!(pane.render(area, &mut buf, false), None);
        assert!(!buf[(2u16, 0u16)].modifier.contains(Modifier::REVERSED));
        let mut buf = Buffer::empty(area);
        assert_eq!(pane.render(area, &mut buf, true), Some((2, 0)));
        assert!(buf[(2u16, 0u16)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn a_frame_after_a_change_matches_one_drawn_from_scratch() {
        let full = Rect::new(0, 0, 30, 6);
        let steps: &[(&str, &[u8])] = &[
            ("first output", b"one\r\ntwo\r\nthree"),
            ("nothing new", b""),
            ("one more key", b"x"),
            (
                "a row above the cursor",
                b"\x1b[1;1H\x1b[7mONE\x1b[m\x1b[3;7H",
            ),
            ("only the cursor moves", b"\x1b[2;2H"),
            ("wide text", "\x1b[4;1H会話 🚀 e\u{301}".as_bytes()),
            ("wide text overwritten", b"\x1b[4;2Hab"),
            ("erased", b"\x1b[2;1H\x1b[K"),
            ("scrolled", b"\x1b[6;1Ha\r\nb\r\nc"),
            ("scrolled inside a region", b"\x1b[2;4r\x1b[4;1H\nin\x1b[r"),
            ("default background changed", b"\x1b]11;#102030\x07"),
            ("default foreground changed", b"\x1b]10;#a0b0c0\x07"),
            ("reverse video", b"\x1b[?5h"),
            ("normal video", b"\x1b[?5l"),
            ("alternate screen", b"\x1b[?1049h\x1b[Hfull"),
            ("primary screen", b"\x1b[?1049l"),
            ("cleared", b"\x1b[2J"),
        ];
        let mut pane = GhosttyPane::new(30, 6).unwrap();
        let mut fed: Vec<u8> = Vec::new();
        let check = |pane: &mut GhosttyPane, fed: &[u8], area: Rect, when: &str| {
            let mut fresh = GhosttyPane::new(pane.cols, pane.rows).unwrap();
            fresh.feed(fed);
            fresh.set_scroll(pane.scroll);
            let screen = Rect::new(0, 0, 40, 10);
            let (mut got, mut want) = (Buffer::empty(screen), Buffer::empty(screen));
            let cursor = pane.render(area, &mut got, true);
            assert_eq!(cursor, fresh.render(area, &mut want, true), "{when}");
            assert_eq!(got, want, "{when}");
        };
        for (when, output) in steps {
            pane.feed(output);
            fed.extend_from_slice(output);
            check(&mut pane, &fed, full, when);
        }
        for n in 0..20 {
            let line = format!("line {n}\r\n");
            pane.feed(line.as_bytes());
            fed.extend_from_slice(line.as_bytes());
        }
        check(&mut pane, &fed, full, "a burst");
        for scroll in [3, 5, 0] {
            pane.set_scroll(scroll);
            check(&mut pane, &fed, full, "scrollback");
        }
        for area in [
            Rect::new(4, 2, 30, 6),
            Rect::new(0, 0, 12, 3),
            Rect::new(0, 0, 40, 10),
            Rect::new(35, 8, 30, 6),
            full,
        ] {
            check(&mut pane, &fed, area, "another area");
        }
    }

    #[test]
    fn a_resized_pane_draws_every_row_again() {
        let mut pane = GhosttyPane::new(20, 4).unwrap();
        pane.feed(b"abcdefghijklmno\r\nsecond");
        draw(&mut pane, Rect::new(0, 0, 20, 4));
        pane.set_size(10, 4);
        let area = Rect::new(0, 0, 10, 4);
        assert_eq!(draw(&mut pane, area), ["abcdefghij", "klmno", "second", ""]);
    }
}
