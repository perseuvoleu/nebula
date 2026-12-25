//! The VT engine of one attached pane. A pane has exactly one, which parses
//! its output, draws it and answers what the TUI asks about its screen, so
//! links and selections are always those of the screen that is drawn.
//!
//! It is Ghostty's (`crate::ghostty_pane`) where the `ghostty` feature is
//! built, `NEBULA_GHOSTTY` allows it and the engine allocates, and vt100 drawn
//! by tui-term otherwise.

use crate::links::{RowStamp, ScreenLinks};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::Widget;

#[cfg(feature = "ghostty")]
use crate::ghostty_pane::{self, GhosttyPane};

/// How many lines a pane keeps above the screen.
pub const SCROLLBACK: usize = 10_000;

pub enum PaneEngine {
    #[cfg(feature = "ghostty")]
    Ghostty(Box<GhosttyPane>),
    /// With the last stamp its rows were given, see [`Self::update_links`].
    Vt100(Box<vt100::Parser>, u64),
}

/// What a turn of the mouse wheel over the pane does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wheel {
    /// The program asked for the mouse, in SGR or in the legacy encoding.
    Report { sgr: bool },
    /// A full-screen program that did not is sent arrow keys.
    Arrows,
    /// Our own view scrolls.
    Scrollback,
}

impl PaneEngine {
    pub fn new(cols: u16, rows: u16) -> Self {
        #[cfg(feature = "ghostty")]
        if ghostty_pane::enabled_by_env() {
            if let Some(pane) = GhosttyPane::new(cols, rows) {
                return Self::Ghostty(Box::new(pane));
            }
        }
        Self::vt100(cols, rows, SCROLLBACK)
    }

    fn vt100(cols: u16, rows: u16, scrollback: usize) -> Self {
        Self::Vt100(Box::new(vt100::Parser::new(rows, cols, scrollback)), 0)
    }

    pub fn feed(&mut self, data: &[u8]) {
        match self {
            #[cfg(feature = "ghostty")]
            Self::Ghostty(pane) => pane.feed(data),
            Self::Vt100(parser, _) => parser.process(data),
        }
    }

    pub fn set_size(&mut self, cols: u16, rows: u16) {
        match self {
            #[cfg(feature = "ghostty")]
            Self::Ghostty(pane) => pane.set_size(cols, rows),
            Self::Vt100(parser, _) => parser.screen_mut().set_size(rows, cols),
        }
    }

    /// The size of the screen as `(cols, rows)`.
    fn size(&self) -> (u16, u16) {
        match self {
            #[cfg(feature = "ghostty")]
            Self::Ghostty(pane) => pane.size(),
            Self::Vt100(parser, _) => {
                let (rows, cols) = parser.screen().size();
                (cols, rows)
            }
        }
    }

    /// Rows scrolled back from the live tail; 0 = tail.
    pub fn set_scroll(&mut self, scroll: usize) {
        match self {
            #[cfg(feature = "ghostty")]
            Self::Ghostty(pane) => pane.set_scroll(scroll),
            Self::Vt100(parser, _) => parser.screen_mut().set_scrollback(scroll),
        }
    }

    /// How far the view is from the live tail now. Output that arrives while
    /// it is scrolled back leaves the same lines in view, further from it.
    pub fn scroll(&self) -> usize {
        match self {
            #[cfg(feature = "ghostty")]
            Self::Ghostty(pane) => pane.scroll(),
            Self::Vt100(parser, _) => parser.screen().scrollback(),
        }
    }

    /// Whether the visible screen holds anything but blanks.
    pub fn has_text(&mut self) -> bool {
        match self {
            #[cfg(feature = "ghostty")]
            Self::Ghostty(pane) => pane.has_text(),
            Self::Vt100(parser, _) => !parser.screen().contents().trim().is_empty(),
        }
    }

    /// Bring `links` up to date with the visible screen. False when no row
    /// changed or moved. Stamps are the engine's own: a new engine takes new
    /// links.
    pub fn update_links(&mut self, links: &mut ScreenLinks) -> bool {
        match self {
            #[cfg(feature = "ghostty")]
            Self::Ghostty(pane) => pane.update_links(links),
            Self::Vt100(parser, last_stamp) => {
                let screen = parser.screen_mut();
                let (_, cols) = screen.size();
                let (mut rows, mut cells) = (Vec::new(), Vec::new());
                for (stamp, row, wraps) in screen.stamped_rows(last_stamp) {
                    rows.push(RowStamp { stamp, wraps });
                    cells.push(&row[..row.len().min(usize::from(cols))]);
                }
                links.update(cols, &rows, |row| {
                    let cells = (0..).zip(cells[row]);
                    let cells = cells.filter(|(_, cell)| !cell.is_wide_continuation());
                    cells.map(|(col, cell)| (col, cell.contents().chars().next()))
                })
            }
        }
    }

    /// The text from one `(col, row)` cell to another, both included, as a
    /// selection copies it: rows that wrap are joined, and the blank cells at
    /// the end of a row are left out.
    pub fn text_between(&mut self, start: (u16, u16), end: (u16, u16)) -> String {
        let (cols, rows) = self.size();
        if cols == 0 || rows == 0 {
            return String::new();
        }
        let inside = |(col, row): (u16, u16)| (col.min(cols - 1), row.min(rows - 1));
        let (start, end) = (inside(start), inside(end));
        match self {
            #[cfg(feature = "ghostty")]
            Self::Ghostty(pane) => pane.text_between(start, end),
            // Its end column is not part of the text.
            Self::Vt100(parser, _) => {
                let screen = parser.screen();
                screen.contents_between(start.1, start.0, end.1, end.0 + 1)
            }
        }
    }

    /// The first and last column of the run of cells with text around the
    /// `(col, row)` cell.
    pub fn word_at(&mut self, (col, row): (u16, u16)) -> Option<(u16, u16)> {
        let (cols, rows) = self.size();
        if col >= cols || row >= rows {
            return None;
        }
        let in_word: Vec<bool> = match self {
            #[cfg(feature = "ghostty")]
            Self::Ghostty(pane) => pane.cells_with_text(row),
            Self::Vt100(parser, _) => {
                let cells = (0..cols).map(|col| parser.screen().cell(row, col));
                let text = |cell: &vt100::Cell| !cell.contents().trim().is_empty();
                cells.map(|cell| cell.is_some_and(text)).collect()
            }
        };
        let (before, after) = in_word.split_at_checked(usize::from(col))?;
        if !*after.first()? {
            return None;
        }
        let before = before.iter().rev().take_while(|text| **text).count();
        let after = after.iter().take_while(|text| **text).count();
        Some((col - before as u16, col + after as u16 - 1))
    }

    pub fn wheel(&self) -> Wheel {
        let (report, alternate) = match self {
            #[cfg(feature = "ghostty")]
            Self::Ghostty(pane) => (pane.mouse_report(), pane.alternate_screen()),
            Self::Vt100(parser, _) => {
                let screen = parser.screen();
                let wanted = screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None;
                let sgr = screen.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr;
                (wanted.then_some(sgr), screen.alternate_screen())
            }
        };
        match report {
            Some(sgr) => Wheel::Report { sgr },
            None if alternate => Wheel::Arrows,
            None => Wheel::Scrollback,
        }
    }

    /// Draw the pane into `area`, with its cursor as a styled cell.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer) {
        match self {
            #[cfg(feature = "ghostty")]
            Self::Ghostty(pane) => {
                pane.render(area, buf, true);
            }
            Self::Vt100(parser, _) => {
                tui_term::widget::PseudoTerminal::new(parser.screen()).render(area, buf);
            }
        }
    }

    /// The pane, if it knows which of its rows a new frame has to paint.
    #[cfg(feature = "ghostty")]
    pub fn by_row(&mut self) -> Option<&mut GhosttyPane> {
        match self {
            Self::Ghostty(pane) => Some(pane),
            Self::Vt100(..) => None,
        }
    }
}

#[cfg(test)]
impl PaneEngine {
    /// Every engine of this build, whatever `NEBULA_GHOSTTY` says.
    pub fn each(cols: u16, rows: u16) -> Vec<(&'static str, Self)> {
        Self::each_keeping(cols, rows, SCROLLBACK)
    }

    /// [`Self::each`], with at least `lines` lines above the screen.
    pub fn each_keeping(cols: u16, rows: u16, lines: usize) -> Vec<(&'static str, Self)> {
        vec![
            ("vt100", Self::vt100(cols, rows, lines)),
            #[cfg(feature = "ghostty")]
            (
                "ghostty",
                Self::Ghostty(Box::new(
                    GhosttyPane::with_scrollback(cols, rows, lines).unwrap(),
                )),
            ),
        ]
    }

    pub fn is_ghostty(&self) -> bool {
        !matches!(self, Self::Vt100(..))
    }

    /// The visible screen, without the blank rows at its end.
    pub fn contents(&mut self) -> String {
        let text = self.text_between((0, 0), (u16::MAX, u16::MAX));
        text.trim_end_matches('\n').to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::{FileLink, TermLink};

    /// Output an agent or a shell may send, one step after another.
    const STEPS: &[&str] = &[
        "plain text\r\n",
        "see https://a.dev/x and src/app.rs:12, twice  \r\n",
        "https://example.com/a/long/enough/path/to/wrap/twice ok\r\n",
        "src/lib.rs",
        ":7",
        // A row filled to its end, and what then wraps.
        "\r\n012345678901234567890123456789",
        "x",
        "\r\n漢字 docs/a.md 🚀 e\u{301}nd 会https://wide.dev\r\n",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaa会 b\r\n",
        "\x1b[1;5Hhttp://b.dev \x1b[8;1H",
        "\x1b[3;1Hgap\x1b[3;12Hafter it\x1b[3;28H",
        "\x1b[3;14H\x1b[K",
        "\x1b[2;3H\x1b[2P",
        "\x1b[2;3H\x1b[4@",
        "\x1b[2;3H\x1b[3X",
        // Lines without a wrap among them move up and down.
        "\x1b[2J\x1b[H1 a.rs\r\n2 https://b.dev\r\n3 会\r\n4\r\n5 e.rs\r\n6",
        "\x1b[2;1H\x1b[L",
        "\x1b[4;1H\x1b[M",
        "\x1b[1;1H\x1bM",
        "\x1b[2;5r\x1b[5;1H\n\n\x1b[r",
        "\x1b[8;1H\r\nCargo.toml\r\nmore\r\nhttps://c.dev\r\n\x1b[44mend\x1b[K\x1b[m",
        "\x1b[2;2H会",
        "\x1b[2;3Ho",
        "\x1b[?1049h\x1b[Hhttps://alt.dev in vim",
        "\x1b[?1049l",
        "\x1b[2J\x1b[Hsrc/after.rs",
    ];

    /// All that the TUI asks about the text on a screen.
    #[derive(Debug, PartialEq)]
    struct Answers {
        contents: String,
        has_text: bool,
        urls: Vec<TermLink>,
        files: Vec<FileLink>,
        words: Vec<Option<(u16, u16)>>,
        selections: Vec<String>,
    }

    fn ask(engine: &mut PaneEngine) -> Answers {
        let (cols, rows) = engine.size();
        let cells = (0..rows).flat_map(|row| (0..cols).map(move |col| (col, row)));
        let cells: Vec<_> = cells.collect();
        let mut links = ScreenLinks::default();
        engine.update_links(&mut links);
        let mut selections = Vec::new();
        for (at, start) in cells.iter().enumerate() {
            for length in [0, 1, 2, 7, 29, 45, 100] {
                let end = cells[(at + length).min(cells.len() - 1)];
                selections.push(engine.text_between(*start, end));
            }
        }
        Answers {
            contents: engine.contents(),
            has_text: engine.has_text(),
            urls: links.urls,
            files: links.files,
            words: cells.iter().map(|cell| engine.word_at(*cell)).collect(),
            selections,
        }
    }

    fn assert_same_answers(engines: &mut [(&str, PaneEngine)], when: &str) {
        let answers: Vec<Answers> = engines.iter_mut().map(|(_, e)| ask(e)).collect();
        for (answer, (name, _)) in answers.iter().zip(&*engines) {
            assert_eq!(answer, &answers[0], "{name}, {when}");
        }
    }

    #[test]
    fn the_engines_agree_on_the_text_of_a_screen() {
        let mut engines = PaneEngine::each(30, 8);
        assert_same_answers(&mut engines, "nothing fed");
        for (n, step) in STEPS.iter().cycle().take(STEPS.len() * 2).enumerate() {
            for (_, engine) in &mut engines {
                engine.feed(step.as_bytes());
            }
            assert_same_answers(&mut engines, &format!("step {n}: {step:?}"));
        }
        for scroll in [1, 4, 9, 0, 6, 1000] {
            for (_, engine) in &mut engines {
                engine.set_scroll(scroll);
            }
            assert_same_answers(&mut engines, &format!("scrolled back {scroll}"));
        }
    }

    #[test]
    fn a_selection_copies_what_it_covers() {
        for (name, mut engine) in PaneEngine::each(10, 6) {
            engine.feed("one\r\n0123456789wrapped\r\na\x1b[5Gb  \r\n会x".as_bytes());
            let mut copied = |start, end| engine.text_between(start, end);
            assert_eq!(copied((0, 0), (2, 0)), "one", "{name}");
            assert_eq!(copied((1, 0), (1, 0)), "n", "{name}");
            assert_eq!(copied((0, 0), (9, 0)), "one", "{name}: blank cells");
            assert_eq!(copied((8, 1), (2, 2)), "89wra", "{name}: a wrapped row");
            assert_eq!(copied((0, 0), (0, 1)), "one\n0", "{name}: two lines");
            assert_eq!(copied((0, 3), (9, 3)), "a   b  ", "{name}: a cursor move");
            assert_eq!(copied((0, 4), (2, 4)), "会x", "{name}: a wide character");
            assert_eq!(copied((99, 99), (99, 99)), "", "{name}: past the end");
        }
    }

    /// A wide character without room at the end of a row moves whole to the
    /// next. vt100 does not count that as a wrap, and copies a line break.
    #[test]
    fn a_wide_character_that_does_not_fit_wraps_its_line() {
        for (name, mut engine) in PaneEngine::each(4, 3) {
            engine.feed("abc会d".as_bytes());
            let copied = match name {
                "vt100" => "abc\n会d",
                _ => "abc会d",
            };
            assert_eq!(engine.text_between((0, 0), (3, 1)), copied, "{name}");
        }
    }

    /// Ghostty forgets that a row wraps when a line inserted or deleted above
    /// moves it, so what was one line is two from then on.
    #[test]
    fn a_wrapped_line_moved_by_an_inserted_one() {
        for (name, mut engine) in PaneEngine::each(10, 5) {
            engine.feed(b"https://a.dev/long\x1b[1;1H\x1b[L");
            let copied = match name {
                "vt100" => "https://a.dev/long",
                _ => "https://a.\ndev/long",
            };
            assert_eq!(engine.text_between((0, 1), (9, 2)), copied, "{name}");
        }
    }

    #[test]
    fn links_and_selections_follow_a_resize() {
        let link = "https://example.com/some/path";
        for (name, mut engine) in PaneEngine::each(40, 6) {
            engine.feed(link.as_bytes());
            let mut links = ScreenLinks::default();
            engine.update_links(&mut links);
            engine.set_size(20, 6);
            // vt100 cuts a row where Ghostty wraps it.
            let (shown, rows) = match name {
                "vt100" => (&link[..20], 1),
                _ => (link, 2),
            };
            assert!(engine.update_links(&mut links), "{name}");
            assert_eq!(links.urls[0].url, shown, "{name}");
            assert_eq!(links.urls[0].segments.len(), rows, "{name}");
            assert_eq!(engine.contents(), shown, "{name}");
        }
    }

    #[test]
    fn escape_sequences_alone_are_not_text() {
        for (name, mut engine) in PaneEngine::each(20, 4) {
            assert!(!engine.has_text(), "{name}");
            engine.feed(b"\x1b[2J\x1b[H\x1b[?25l\x1b]0;title\x07\x1b[41m\x1b[K   \r\n");
            assert!(!engine.has_text(), "{name}: colors and spaces");
            engine.feed(b"\x1b[3;7H.");
            assert!(engine.has_text(), "{name}: the first character");
        }
    }

    #[test]
    fn the_wheel_goes_where_the_program_asked() {
        let sent = |sgr| Wheel::Report { sgr };
        let mut cases = vec![
            (String::new(), Wheel::Scrollback),
            ("\x1b[?1006h".into(), Wheel::Scrollback),
            ("\x1b[?1049h".into(), Wheel::Arrows),
            ("\x1b[?47h".into(), Wheel::Arrows),
            ("\x1b[?1049h\x1b[?1049l".into(), Wheel::Scrollback),
        ];
        for mode in [9, 1000, 1002, 1003] {
            let (on, off) = (format!("\x1b[?{mode}h"), format!("\x1b[?{mode}l"));
            cases.extend([
                (on.clone(), sent(false)),
                (format!("{on}\x1b[?1006h"), sent(true)),
                (format!("{on}\x1b[?1006h\x1b[?1006l"), sent(false)),
                (format!("\x1b[?1049h{on}\x1b[?1006h"), sent(true)),
                (format!("{on}{off}"), Wheel::Scrollback),
                (format!("\x1b[?1049h{on}{off}"), Wheel::Arrows),
                (format!("{on}\x1bc"), Wheel::Scrollback),
            ]);
        }
        for (output, wheel) in cases {
            for (name, mut engine) in PaneEngine::each(20, 4) {
                engine.feed(output.as_bytes());
                assert_eq!(engine.wheel(), wheel, "{name} after {output:?}");
            }
        }
    }
}
