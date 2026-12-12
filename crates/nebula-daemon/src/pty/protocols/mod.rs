pub mod b64;
pub mod osc;
pub mod resume;
pub mod status;

use super::progress;
use osc::{Frame, OscNum, OscScanner};

pub(crate) struct Effects {
    pub busy_edge: Option<bool>,
}

/// The one owner of a PTY's protocol state, fed from its live output.
#[derive(Debug)]
pub(crate) struct Protocols {
    scanner: OscScanner,
    /// Last OSC 9;4 state the child advertised; `None` until it advertises one.
    busy: Option<bool>,
}

impl Protocols {
    pub fn new() -> Self {
        Self {
            scanner: OscScanner::new(),
            busy: None,
        }
    }

    /// The child's current busy state, or `None` if it never advertised one.
    pub fn busy(&self) -> Option<bool> {
        self.busy
    }

    /// Scan a chunk of child output; sequences may split anywhere across chunks.
    /// `busy_edge` is `Some` only when the state *changed*, so callers see
    /// edges, not a fire-hose.
    ///
    /// A chunk that flips the state and back reports only where it ended up.
    /// That is the right answer — the intermediate state is already stale by
    /// the time the caller sees it — and the pump's ~5ms/8KB coalescing means
    /// a whole turn never lands in one chunk anyway.
    pub fn feed(&mut self, data: &[u8]) -> Effects {
        let before = self.busy;
        let busy = &mut self.busy;
        self.scanner.feed(data, |frame| match frame {
            Frame::Osc {
                num: OscNum::Progress9,
                body,
            } => {
                if let Some(b) = progress::parse_9_4(body) {
                    *busy = Some(b);
                }
            }
            Frame::Ris => {}
        });
        Effects {
            busy_edge: if self.busy != before { self.busy } else { None },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(chunks: &[&[u8]]) -> Vec<Option<bool>> {
        let mut s = Protocols::new();
        chunks.iter().map(|c| s.feed(c).busy_edge).collect()
    }

    #[test]
    fn reports_only_edges() {
        // The real Claude Code turn: idle at startup, busy on submit, idle
        // again when the turn ends. Repeats of a state report nothing.
        assert_eq!(
            scan(&[
                b"\x1b]9;4;0;\x07",
                b"\x1b]9;4;0;\x07",
                b"\x1b]9;4;3;\x07",
                b"\x1b]9;4;3;\x07",
                b"\x1b]9;4;0;\x07",
            ]),
            vec![Some(false), None, Some(true), None, Some(false)]
        );
    }

    #[test]
    fn a_chunk_reports_only_where_it_ended_up() {
        let mut s = Protocols::new();
        assert_eq!(
            s.feed(b"\x1b]9;4;3;\x07\x1b]9;4;0;\x07").busy_edge,
            Some(false)
        );
        assert_eq!(s.feed(b"\x1b]9;4;3;\x07\x1b]9;4;0;\x07").busy_edge, None);
    }

    #[test]
    fn survives_chunk_boundaries() {
        // The pump coalesces on a byte budget, so a sequence can be split
        // absolutely anywhere.
        let full = b"\x1b]9;4;3;\x07";
        for split in 0..full.len() {
            let mut s = Protocols::new();
            let a = s.feed(&full[..split]).busy_edge;
            let b = s.feed(&full[split..]).busy_edge;
            assert_eq!(
                (a, b),
                (None, Some(true)),
                "split at {split} lost the sequence"
            );
        }
    }

    #[test]
    fn accepts_st_terminator_and_bare_state() {
        assert_eq!(scan(&[b"\x1b]9;4;3\x1b\\"]), vec![Some(true)]);
        assert_eq!(scan(&[b"\x1b]9;4;1;50\x07"]), vec![Some(true)]);
        // 2 = error, 4 = paused: still "advertising progress".
        assert_eq!(scan(&[b"\x1b]9;4;4;\x07"]), vec![Some(true)]);
    }

    #[test]
    fn ignores_other_oscs_and_malformed_payloads() {
        let mut s = Protocols::new();
        // Claude interleaves title updates with progress on every frame.
        assert_eq!(
            s.feed("\x1b]0;\u{2733} Claude Code\x07".as_bytes())
                .busy_edge,
            None
        );
        assert_eq!(s.feed(b"\x1b]8;;https://example.com\x07").busy_edge, None);
        assert_eq!(
            s.feed(b"\x1b]9;5;\x07").busy_edge,
            None,
            "9;5 is not progress"
        );
        assert_eq!(
            s.feed(b"\x1b]9;4;\x07").busy_edge,
            None,
            "empty state is not a guess"
        );
        assert_eq!(
            s.feed(b"\x1b]9;4;x;\x07").busy_edge,
            None,
            "non-numeric state"
        );
        assert!(s.busy().is_none(), "nothing above should have set a state");
        assert_eq!(s.feed(b"\x1b]9;4;3;\x07").busy_edge, Some(true));
    }

    #[test]
    fn long_osc_payload_does_not_grow_the_buffer() {
        let mut s = Protocols::new();
        let title = format!("\x1b]0;{}\x07", "x".repeat(4096));
        assert_eq!(s.feed(title.as_bytes()).busy_edge, None);
        // …and the scanner still works afterwards.
        assert_eq!(s.feed(b"\x1b]9;4;3;\x07").busy_edge, Some(true));
    }

    #[test]
    fn aborted_escape_inside_osc_resyncs() {
        let mut s = Protocols::new();
        assert_eq!(
            s.feed(b"\x1b]9;4;3\x1b[0m").busy_edge,
            None,
            "aborted, not dispatched"
        );
        assert_eq!(s.feed(b"\x1b]9;4;3;\x07").busy_edge, Some(true));
    }

    #[test]
    fn plain_output_never_trips_it() {
        let mut s = Protocols::new();
        assert_eq!(
            s.feed(b"9;4;0; is just text\r\n\x1b[1;32mgreen\x1b[0m")
                .busy_edge,
            None
        );
        assert!(s.busy().is_none());
    }
}
