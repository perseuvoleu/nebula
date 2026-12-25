//! Pane engine backed by Ghostty's VT state machine (`libghostty-vt`), behind
//! the `ghostty` cargo feature. It is one of the two a pane can have; see
//! [`PaneEngine`], through which the TUI uses it.
//!
//! [`GhosttyPane::sync`] keeps a copy of the visible screen, reading from the
//! engine only the rows that changed. The frame, the links and the selections
//! are all taken from that copy.
//!
//! Drawing is our own pass over the render-state iterators rather than the
//! `ratatui-ghostty` widget, for two reasons: that crate pins libghostty-vt
//! 0.1, which links the engine as a dylib with no rpath (an installed binary
//! then dies with "Library not loaded"), and it resolves every palette color
//! to RGB. Nebula's panes must keep emitting `Color::Indexed` for palette
//! entries so the host terminal's own theme still colors agent output, the
//! way vt100 + tui-term does today.
//!
//! [`PaneEngine`]: crate::pane_engine::PaneEngine

use crate::links::{RowStamp, ScreenLinks};
use crate::pane_engine::SCROLLBACK;
use libghostty_vt::render::{CellIterator, CursorVisualStyle, Dirty, RenderState, RowIterator};
use libghostty_vt::screen::{self, CellContentTag, CellWide};
use libghostty_vt::style::{RgbColor, Style as GStyle, StyleColor, Underline};
use libghostty_vt::terminal::{Mode, Options, Point, PointCoordinate, ScrollViewport, Terminal};
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Position, Rect, Size};
use ratatui::style::{Color, Modifier, Style};
use std::hash::{DefaultHasher, Hash, Hasher};

/// What [`GhosttyPane::glyphs`] holds for a cell without text, as Ghostty does.
const BLANK: u32 = 0;
/// The same for the second cell of a wide character. It is no code point.
const COVERED: u32 = u32::MAX;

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
    /// The visible screen as of the last [`Self::sync`], styled, without the
    /// cursor.
    drawn: Buffer,
    /// The default colors `drawn` was styled with: `Color::Reset`, which
    /// follows the host terminal and the theme, until the program sets its own.
    drawn_defaults: (Color, Color),
    /// What each cell of `drawn` shows: its first code point, [`BLANK`] or
    /// [`COVERED`].
    glyphs: Vec<u32>,
    /// Each row of `drawn` for the link scan: a hash of its glyphs, and
    /// whether it wraps.
    stamps: Vec<RowStamp>,
    /// Where the cursor of the last sync is, if it shows, and how.
    cursor: Option<(Position, Modifier)>,
    /// The size of the last frame painted, and its cursor.
    painted: Size,
    painted_cursor: Option<(Position, Modifier)>,
    /// The rows that differ from the last frame painted.
    stale: Vec<bool>,
}

impl GhosttyPane {
    /// `None` if the engine refuses to allocate — the caller falls back to
    /// vt100 rather than losing the pane.
    pub fn new(cols: u16, rows: u16) -> Option<Self> {
        Self::with_scrollback(cols, rows, SCROLLBACK)
    }

    /// Keeps at least `lines` lines above a screen that stays `cols` wide.
    fn with_scrollback(cols: u16, rows: u16, lines: usize) -> Option<Self> {
        // libghostty-vt discards its own log messages unless a logger is
        // installed; leaving it that way keeps its "unimplemented mode"
        // warnings off the tty the alternate screen is drawn on.
        let term = Terminal::new(Options {
            cols: cols.max(1),
            rows: rows.max(1),
            max_scrollback: scrollback_bytes(cols, lines),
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
            glyphs: Vec::new(),
            stamps: Vec::new(),
            cursor: None,
            painted: Size::ZERO,
            painted_cursor: None,
            stale: Vec::new(),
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

    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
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
        self.refresh(area, focused)?;
        for row in 0..area.height {
            self.paint_row(row, area, buf);
        }
        let (cursor, _) = self.painted_cursor?;
        let pos = Position::new(area.x + cursor.x, area.y + cursor.y);
        buf.area().contains(pos).then_some((pos.x, pos.y))
    }

    /// Bring the pane up to date for a frame of `area`. The rows that frame
    /// has to paint again are then [`Self::stale_rows`].
    pub fn refresh(&mut self, area: Rect, focused: bool) -> Option<()> {
        self.sync()?;
        if self.painted != area.as_size() {
            self.painted = area.as_size();
            self.stale.clear();
            self.stale.resize(usize::from(area.height), true);
        }
        let cursor = self
            .cursor
            .filter(|(at, _)| focused && at.x < area.width && at.y < area.height);
        if cursor != self.painted_cursor {
            for (at, _) in [self.painted_cursor, cursor].into_iter().flatten() {
                self.mark_stale(at.y);
            }
            self.painted_cursor = cursor;
        }
        Some(())
    }

    /// Read from the engine what changed on the visible screen since the last
    /// call.
    fn sync(&mut self) -> Option<()> {
        let snapshot = self.render.update(&self.term).ok()?;
        let defaults = if self.term.mode(Mode::REVERSE_COLORS).unwrap_or(false) {
            let colors = snapshot.colors().ok()?;
            (rgb(colors.foreground), rgb(colors.background))
        } else {
            let or_reset = |set: Option<RgbColor>| set.map_or(Color::Reset, rgb);
            (
                or_reset(self.term.fg_color().ok()?),
                or_reset(self.term.bg_color().ok()?),
            )
        };

        let size = Rect::new(0, 0, self.cols, self.rows);
        let dirty = snapshot.dirty().unwrap_or(Dirty::Full);
        let all =
            dirty == Dirty::Full || self.drawn.area != size || self.drawn_defaults != defaults;
        if all {
            if self.drawn.area != size {
                self.drawn = Buffer::empty(size);
                self.glyphs = vec![BLANK; self.drawn.content.len()];
                let blank = RowStamp {
                    stamp: 0,
                    wraps: false,
                };
                self.stamps = vec![blank; usize::from(self.rows)];
            }
            self.drawn_defaults = defaults;
            self.stale.fill(true);
        }
        if all || dirty == Dirty::Partial {
            let mut rows = RowIterator::new().ok()?;
            let mut cells = CellIterator::new().ok()?;
            let mut row_iter = rows.update(&snapshot).ok()?;
            let mut symbol = String::new();
            for y in 0..size.height {
                let Some(row) = row_iter.next() else { break };
                // A row that starts to wrap is not dirty for that alone.
                let at = Point::Viewport(PointCoordinate {
                    x: 0,
                    y: u32::from(y),
                });
                let live = self.term.grid_ref(at).and_then(|at| at.row());
                let wraps = live.and_then(|row| row.is_wrapped()).unwrap_or(false);
                let line = usize::from(y) * usize::from(size.width);
                let line = line..line + usize::from(size.width);
                let known = &mut self.stamps[usize::from(y)];
                if !all && !row.dirty().unwrap_or(true) {
                    if known.wraps != wraps {
                        *known = stamp(&self.glyphs[line], wraps);
                    }
                    continue;
                }
                if let Some(stale) = self.stale.get_mut(usize::from(y)) {
                    *stale = true;
                }
                let Ok(mut cell_iter) = cells.update(row) else {
                    continue;
                };
                // Within a row an equal raw cell looks the same, and an equal
                // style id names the same style; most of a row repeats one or
                // the other. A cluster of several code points is the
                // exception: the raw cell names only its first.
                let mut same_as = None;
                let mut styled = None;
                for x in 0..size.width {
                    let Some(cell) = cell_iter.next() else { break };
                    let raw = cell.raw_cell().ok();
                    let index = line.start + usize::from(x);
                    if raw.is_some() && raw == same_as {
                        self.drawn[(x, y)] = self.drawn[(x - 1, y)].clone();
                        self.glyphs[index] = self.glyphs[index - 1];
                        continue;
                    }
                    symbol.clear();
                    let _ = cell.graphemes_utf8(&mut symbol);
                    let first = symbol.chars().next();
                    same_as = raw.filter(|_| symbol.len() == first.map_or(0, char::len_utf8));
                    let id = raw.and_then(|raw| raw.style_id().ok());
                    let style = match styled {
                        Some((known, style)) if id == Some(known) => style,
                        _ => cell
                            .style()
                            .map(|s| to_ratatui(&s, defaults.0, defaults.1))
                            .unwrap_or_default(),
                    };
                    styled = id.map(|id| (id, style));
                    let target = &mut self.drawn[(x, y)];
                    target.reset();
                    target.set_symbol(if symbol.is_empty() { " " } else { &symbol });
                    target.set_style(style);
                    self.glyphs[index] = match (first, raw) {
                        (Some(first), _) => u32::from(first),
                        (None, Some(raw)) => {
                            if let Some(bg) = erased_to(raw) {
                                target.bg = bg;
                            }
                            match raw.wide() {
                                Ok(CellWide::SpacerTail) => COVERED,
                                _ => BLANK,
                            }
                        }
                        (None, None) => BLANK,
                    };
                }
                *known = stamp(&self.glyphs[line], wraps);
                let _ = row.set_dirty(false);
            }
            let _ = snapshot.set_dirty(Dirty::Clean);
        }

        let visible = snapshot.cursor_visible().unwrap_or(false);
        self.cursor = visible
            .then(|| snapshot.cursor_viewport().ok().flatten())
            .flatten()
            .filter(|c| !c.at_wide_tail)
            .map(|c| {
                let modifier = match snapshot.cursor_visual_style().ok() {
                    Some(CursorVisualStyle::Underline) => Modifier::UNDERLINED,
                    _ => Modifier::REVERSED,
                };
                (Position::new(c.x, c.y), modifier)
            });
        Some(())
    }

    pub fn has_text(&mut self) -> bool {
        self.sync();
        (0..self.rows).any(|row| self.shows_text(row).any(|text| text))
    }

    /// Which cells of `row` hold something else than space.
    pub fn cells_with_text(&mut self, row: u16) -> Vec<bool> {
        self.sync();
        self.shows_text(row).collect()
    }

    fn shows_text(&self, row: u16) -> impl Iterator<Item = bool> + '_ {
        let cells = self.line(row).filter_map(|at| self.drawn.content.get(at));
        cells.map(|cell| !cell.symbol().trim().is_empty())
    }

    pub fn update_links(&mut self, links: &mut ScreenLinks) -> bool {
        self.sync();
        links.update(self.drawn.area.width, &self.stamps, |row| {
            let glyphs = (0..).zip(&self.glyphs[self.line(row as u16)]);
            let glyphs = glyphs.filter(|(_, glyph)| **glyph != COVERED);
            glyphs.map(|(col, glyph)| (col, char::from_u32(*glyph).filter(|_| *glyph != BLANK)))
        })
    }

    /// The text between two cells of the screen, both included; see
    /// [`PaneEngine::text_between`](crate::pane_engine::PaneEngine::text_between).
    pub fn text_between(&mut self, start: (u16, u16), end: (u16, u16)) -> String {
        self.sync();
        let mut text = String::new();
        for row in start.1..=end.1 {
            let line = self.line(row);
            let from = if row == start.1 { start.0 } else { 0 };
            let to = if row == end.1 { end.0 + 1 } else { self.cols };
            let first = line.start + usize::from(from);
            let mut gap = 0;
            for at in first..line.start + usize::from(to) {
                match self.glyphs.get(at) {
                    Some(&BLANK) | None => gap += 1,
                    // Its first cell has the text, unless that is not selected.
                    Some(&COVERED) => gap += usize::from(at == first),
                    Some(_) => {
                        text.extend(std::iter::repeat_n(' ', std::mem::take(&mut gap)));
                        text.push_str(self.drawn.content[at].symbol());
                    }
                }
            }
            let wraps = self.stamps.get(usize::from(row)).is_some_and(|r| r.wraps);
            if row != end.1 && !wraps {
                text.push('\n');
            }
        }
        text
    }

    /// Whether the program asked for mouse reports, and then whether in SGR.
    pub fn mouse_report(&self) -> Option<bool> {
        let wanted = self.term.is_mouse_tracking().unwrap_or(false);
        wanted.then(|| self.term.mode(Mode::SGR_MOUSE).unwrap_or(false))
    }

    pub fn alternate_screen(&self) -> bool {
        matches!(self.term.active_screen(), Ok(screen::Screen::Alternate))
    }

    #[cfg(test)]
    pub fn scrolled_back(&self) -> usize {
        let bar = self.term.scrollbar().unwrap();
        (bar.total - bar.len - bar.offset) as usize
    }

    /// Where the cells of `row` are in `drawn` and `glyphs`.
    fn line(&self, row: u16) -> std::ops::Range<usize> {
        let cols = usize::from(self.drawn.area.width);
        let start = usize::from(row) * cols;
        start..start + cols
    }

    pub fn mark_stale(&mut self, row: u16) {
        if let Some(stale) = self.stale.get_mut(usize::from(row)) {
            *stale = true;
        }
    }

    pub fn stale_rows(&self) -> Vec<u16> {
        let rows = (0..).zip(&self.stale);
        rows.filter(|(_, stale)| **stale).map(|(y, _)| y).collect()
    }

    /// Paint one row as of the last [`Self::refresh`], cursor included, over
    /// blank cells of `buf`.
    pub fn paint_row(&mut self, row: u16, area: Rect, buf: &mut Buffer) {
        let y = area.y + row;
        if y < buf.area().bottom() {
            let shown = usize::from(buf.area().right().saturating_sub(area.x));
            for (x, cell) in (area.x..).zip(self.row(row).iter().take(shown)) {
                buf[(x, y)] = cell.clone();
            }
        }
        self.paint_cursor(row, area, buf);
    }

    /// The cells of `row` that the frame shows, without the cursor; none below
    /// the last one.
    pub fn row(&self, row: u16) -> &[Cell] {
        let cells = self.drawn.content.get(self.line(row)).unwrap_or(&[]);
        &cells[..cells.len().min(usize::from(self.painted.width))]
    }

    /// The last step of painting `row`, which is not stale after it.
    pub fn paint_cursor(&mut self, row: u16, area: Rect, buf: &mut Buffer) {
        if let Some(stale) = self.stale.get_mut(usize::from(row)) {
            *stale = false;
        }
        let y = area.y + row;
        if let Some((at, modifier)) = self.painted_cursor.filter(|(at, _)| at.y == row) {
            if let Some(cell) = buf.cell_mut((area.x + at.x, y)) {
                cell.modifier |= modifier;
            }
        }
    }
}

/// Ghostty's limit on the scrollback is in bytes, whatever the documentation
/// of `Options` says. It allocates and drops pages of about 384 KiB, in which a row
/// takes 8 bytes per cell and 8 of its own; the ninth byte pays for what else
/// is in a page. Two more pages hold the screen and the page being filled.
fn scrollback_bytes(cols: u16, lines: usize) -> usize {
    const PAGE: usize = 384 * 1024;
    lines * 9 * (usize::from(cols) + 1) + 2 * PAGE
}

fn stamp(glyphs: &[u32], wraps: bool) -> RowStamp {
    let mut hasher = DefaultHasher::new();
    (glyphs, wraps).hash(&mut hasher);
    RowStamp {
        stamp: hasher.finish(),
        wraps,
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

/// The background an erase left on a cell without text, which Ghostty keeps
/// in the cell itself and not in its style.
fn erased_to(cell: screen::Cell) -> Option<Color> {
    match cell.content_tag().ok()? {
        CellContentTag::BgColorPalette => {
            let index = cell.bg_color_palette().ok()?;
            Some(Color::Indexed(index.0))
        }
        CellContentTag::BgColorRgb => cell.bg_color_rgb().ok().map(rgb),
        _ => None,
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
    fn neighbours_that_share_a_code_point_or_a_style_keep_their_own() {
        let area = Rect::new(0, 0, 10, 1);
        let mut pane = GhosttyPane::new(10, 1).unwrap();
        pane.feed("e\u{301}e\u{300}ee\x1b[31mee\x1b[32mex\x1b[mx".as_bytes());
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, false);
        let cells: Vec<(&str, Color)> = (0..9)
            .map(|x| (buf[(x, 0)].symbol(), buf[(x, 0)].fg))
            .collect();
        let plain = buf[(9u16, 0u16)].fg;
        let (red, green) = (Color::Indexed(1), Color::Indexed(2));
        assert_eq!(
            cells,
            [
                ("e\u{301}", plain),
                ("e\u{300}", plain),
                ("e", plain),
                ("e", plain),
                ("e", red),
                ("e", red),
                ("e", green),
                ("x", green),
                ("x", plain),
            ]
        );
    }

    /// Fewer lines than a pane keeps, for the time a debug build of Ghostty
    /// takes: the limit grows by the line.
    #[test]
    fn the_scrollback_is_as_deep_as_asked() {
        let depth = |cols| {
            let mut pane = GhosttyPane::with_scrollback(cols, 24, 2_000).unwrap();
            pane.feed(&b"line\r\n".repeat(3_500));
            pane.set_scroll(usize::MAX);
            pane.scrolled_back()
        };
        std::thread::scope(|s| {
            for cols in [80, 200, 400] {
                s.spawn(move || {
                    let depth = depth(cols);
                    assert!((2_000..3_400).contains(&depth), "{depth} at {cols} columns");
                });
            }
        });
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

    /// The foreground and background of the first two cells after `output`.
    fn colors_after(output: &str) -> [(Color, Color); 2] {
        let area = Rect::new(0, 0, 10, 1);
        let mut pane = GhosttyPane::new(10, 1).unwrap();
        // A frame before the change, so the kept rows have to follow it.
        pane.feed(b"x");
        draw(&mut pane, area);
        pane.feed(output.as_bytes());
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, false);
        [0u16, 1].map(|x| (buf[(x, 0u16)].fg, buf[(x, 0u16)].bg))
    }

    #[test]
    fn default_colors_are_the_terminals_until_the_program_sets_them() {
        let reset = (Color::Reset, Color::Reset);
        let (fg, bg) = (Color::Rgb(0xa0, 0xb0, 0xc0), Color::Rgb(0x10, 0x20, 0x30));
        assert_eq!(colors_after(""), [reset; 2]);
        assert_eq!(colors_after("\x1b[31;44mred\x1b[m\r"), {
            [reset, (Color::Indexed(1), Color::Indexed(4))]
        });
        let set_fg = "\x1b]10;#a0b0c0\x07";
        let set_bg = "\x1b]11;#102030\x07";
        assert_eq!(colors_after(set_fg), [(fg, Color::Reset); 2]);
        assert_eq!(colors_after(set_bg), [(Color::Reset, bg); 2]);
        assert_eq!(colors_after(&[set_fg, set_bg].concat()), [(fg, bg); 2]);
        let put_back = [set_fg, set_bg, "\x1b]110\x07\x1b]111\x07"].concat();
        assert_eq!(colors_after(&put_back), [reset; 2]);
    }

    /// `Reset` has no opposite to swap with, so reverse video names colors.
    /// Ghostty swaps them only when the program has set both.
    #[test]
    fn reverse_video_names_the_default_colors() {
        let (white, black) = (Color::Rgb(255, 255, 255), Color::Rgb(0, 0, 0));
        assert_eq!(colors_after("\x1b[?5h"), [(white, black); 2]);
        assert_eq!(
            colors_after("\x1b[?5h\x1b[?5l"),
            [(Color::Reset, Color::Reset); 2]
        );
        let set = "\x1b]10;#a0b0c0\x07\x1b]11;#102030\x07\x1b[?5h";
        let (fg, bg) = (Color::Rgb(0xa0, 0xb0, 0xc0), Color::Rgb(0x10, 0x20, 0x30));
        assert_eq!(colors_after(set), [(bg, fg); 2]);
    }

    #[test]
    fn colors_are_those_vt100_draws() {
        let output = [
            "plain \x1b[31mred\x1b[39m \x1b[42mon green\x1b[49m \x1b[1;94mbright\x1b[m",
            "\x1b[38;5;200;48;5;17mpalette\x1b[m \x1b[38;2;1;2;3;48;2;4;5;6mrgb\x1b[m",
            "\x1b[7minverse\x1b[27m \x1b[103;30mbright ground\x1b[m",
            "\x1b[44mto the end\x1b[K\x1b[m",
            "\x1b[48;2;9;8;7m\x1b[2K\x1b[m",
            "\x1b[45mab\x1b[3X\x1b[m \x1b[41m会話\x1b[m",
        ]
        .join("\r\n");
        let area = Rect::new(0, 0, 40, 8);
        let mut pane = GhosttyPane::new(40, 8).unwrap();
        pane.feed(output.as_bytes());
        let mut parser = vt100::Parser::new(8, 40, 0);
        parser.process(output.as_bytes());
        let (mut got, mut want) = (Buffer::empty(area), Buffer::empty(area));
        pane.render(area, &mut got, false);
        let mut cursor = tui_term::widget::Cursor::default();
        cursor.hide();
        let widget = tui_term::widget::PseudoTerminal::new(parser.screen()).cursor(cursor);
        ratatui::widgets::Widget::render(widget, area, &mut want);
        let covered = |x, y| {
            let cell = parser.screen().cell(y, x).unwrap();
            cell.is_wide_continuation()
        };
        for (x, y) in (0..8).flat_map(|y| (0..40).map(move |x| (x, y))) {
            if covered(x, y) {
                continue;
            }
            let colors = |buf: &Buffer| (buf[(x, y)].fg, buf[(x, y)].bg);
            assert_eq!(colors(&got), colors(&want), "column {x}, row {y}");
        }
    }

    /// Ghostty reflows on resize; vt100 truncates.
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
            (
                "clusters that share a first code point",
                "\x1b[5;1He\u{301}e\u{300}eee\u{301}  \x1b[1mee\x1b[2me\x1b[me".as_bytes(),
            ),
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
