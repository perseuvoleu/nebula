pub mod b64;
pub mod osc;
pub mod resume;
pub mod status;

use super::progress;
use osc::{Frame, OscNum, OscScanner};
use status::{RecordSet, StatusView};

const STATUS_REPLY: &[u8] = b"\x1b]7501;?\x1b\\";

/// What changed in a PTY's protocol state. Carries no data: readers pull the
/// current state from the session, so a lagged receiver repairs itself with
/// [`ProtocolChange::ALL`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProtocolChange {
    pub status: bool,
}

impl ProtocolChange {
    pub const ALL: Self = Self { status: true };
}

pub(crate) struct Effects {
    pub busy_edge: Option<bool>,
    pub change: ProtocolChange,
    /// Bytes to write back to the child, before any other reply to the same chunk.
    pub reply: Vec<u8>,
}

/// The one owner of a PTY's protocol state, fed from its live output.
#[derive(Debug)]
pub(crate) struct Protocols {
    scanner: OscScanner,
    /// Last OSC 9;4 state the child advertised; `None` until it advertises one.
    busy: Option<bool>,
    status: RecordSet,
}

impl Protocols {
    pub fn new() -> Self {
        Self {
            scanner: OscScanner::new(),
            busy: None,
            status: RecordSet::new(),
        }
    }

    /// The child's current busy state, or `None` if it never advertised one.
    pub fn busy(&self) -> Option<bool> {
        self.busy
    }

    pub fn status_view(&self) -> Option<StatusView> {
        self.status.view()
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
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let (busy, records) = (&mut self.busy, &mut self.status);
        let mut change = ProtocolChange::default();
        let mut reply = Vec::new();
        self.scanner.feed(data, |frame| match frame {
            Frame::Osc {
                num: OscNum::Progress9,
                body,
            } => {
                if let Some(b) = progress::parse_9_4(body) {
                    *busy = Some(b);
                }
            }
            Frame::Osc {
                num: OscNum::Status7501,
                body: b"?",
            } => reply.extend_from_slice(STATUS_REPLY),
            Frame::Osc {
                num: OscNum::Status7501,
                body,
            } => {
                if let Some(op) = status::parse(body, now_ms) {
                    change.status |= records.apply(op);
                }
            }
            Frame::Osc {
                num: OscNum::Prompt133,
                body,
            } => {
                if body == b"A" || body.starts_with(b"A;") {
                    change.status |= records.settle();
                }
            }
            Frame::Ris => change.status |= records.reset(),
        });
        Effects {
            busy_edge: if self.busy != before { self.busy } else { None },
            change,
            reply,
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
    fn a_prompt_settles_working_and_a_reset_clears_everything() {
        let mut s = Protocols::new();
        s.feed(b"\x1b]7501;state=working\x1b\\");
        assert!(s.feed(b"\x1b]133;A\x07").change.status);
        assert!(s.status_view().is_none(), "OSC 133 A drops working");
        s.feed(b"\x1b]7501;state=done\x1b\\");
        assert!(
            !s.feed(b"\x1b]133;A\x07").change.status,
            "done survives a prompt"
        );
        assert!(s.feed(b"\x1bc").change.status);
        assert!(s.status_view().is_none(), "RIS removes every record");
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
