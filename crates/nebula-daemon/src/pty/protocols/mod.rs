pub mod b64;
pub mod osc;
pub mod resume;
pub mod status;

use super::progress;
use osc::{Frame, OscNum, OscScanner};
use resume::{ResumeGate, ResumeToken, VerifiedReport};
use status::{RecordSet, StatusView};

/// Spelling out the default lists makes the reply differ from the query, so a
/// line discipline echoing it back does not trigger another reply.
pub(crate) const STATUS_REPLY: &[u8] =
    b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\";

/// What changed in a PTY's protocol state. Carries no data: readers pull the
/// current state from the session, so a lagged receiver repairs itself with
/// [`ProtocolChange::ALL`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProtocolChange {
    pub status: bool,
    pub resume: bool,
}

impl ProtocolChange {
    pub const ALL: Self = Self {
        status: true,
        resume: true,
    };

    pub(crate) fn any(self) -> bool {
        self.status || self.resume
    }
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
    resume: Option<ResumeGate>,
}

impl Protocols {
    /// `resume` is `None` for agent PTYs and when the daemon runs as root.
    pub fn new(resume: Option<ResumeToken>) -> Self {
        Self {
            scanner: OscScanner::new(),
            busy: None,
            status: RecordSet::new(),
            resume: resume.map(ResumeGate::new),
        }
    }

    /// The child's current busy state, or `None` if it never advertised one.
    pub fn busy(&self) -> Option<bool> {
        self.busy
    }

    pub fn status_view(&self) -> Option<StatusView> {
        self.status.view()
    }

    pub fn take_resume_reports(&mut self) -> Vec<VerifiedReport> {
        self.resume.as_mut().map_or_else(Vec::new, ResumeGate::take)
    }

    /// Scan a chunk of child output; sequences may split anywhere across chunks.
    /// `busy_edge` is `Some` only when the state *changed*, so callers see
    /// edges, not a fire-hose.
    ///
    /// A chunk that flips the state and back reports only where it ended up.
    /// That is the right answer — the intermediate state is already stale by
    /// the time the caller sees it — and the reader's ~5ms/8KB coalescing means
    /// a whole turn never lands in one chunk anyway.
    pub fn feed(&mut self, data: &[u8], now_ms: i64) -> Effects {
        let before = self.busy;
        let (busy, records, resume) = (&mut self.busy, &mut self.status, &mut self.resume);
        let now_secs = u64::try_from(now_ms / 1000).unwrap_or(0);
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
            Frame::Osc {
                num: OscNum::Resume7577,
                body,
            } => {
                if let Some(gate) = resume.as_mut() {
                    if gate.feed(body, now_secs) {
                        change.resume = true;
                    }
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
        let mut s = Protocols::new(None);
        chunks.iter().map(|c| s.feed(c, 0).busy_edge).collect()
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
        let mut s = Protocols::new(None);
        assert_eq!(
            s.feed(b"\x1b]9;4;3;\x07\x1b]9;4;0;\x07", 0).busy_edge,
            Some(false)
        );
        assert_eq!(s.feed(b"\x1b]9;4;3;\x07\x1b]9;4;0;\x07", 0).busy_edge, None);
    }

    #[test]
    fn survives_chunk_boundaries() {
        // The reader coalesces on a byte budget, so a sequence can be split
        // absolutely anywhere.
        let full = b"\x1b]9;4;3;\x07";
        for split in 0..full.len() {
            let mut s = Protocols::new(None);
            let a = s.feed(&full[..split], 0).busy_edge;
            let b = s.feed(&full[split..], 0).busy_edge;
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
        let mut s = Protocols::new(None);
        // Claude interleaves title updates with progress on every frame.
        assert_eq!(
            s.feed("\x1b]0;\u{2733} Claude Code\x07".as_bytes(), 0)
                .busy_edge,
            None
        );
        assert_eq!(
            s.feed(b"\x1b]8;;https://example.com\x07", 0).busy_edge,
            None
        );
        assert_eq!(
            s.feed(b"\x1b]9;5;\x07", 0).busy_edge,
            None,
            "9;5 is not progress"
        );
        assert_eq!(
            s.feed(b"\x1b]9;4;\x07", 0).busy_edge,
            None,
            "empty state is not a guess"
        );
        assert_eq!(
            s.feed(b"\x1b]9;4;x;\x07", 0).busy_edge,
            None,
            "non-numeric state"
        );
        assert!(s.busy().is_none(), "nothing above should have set a state");
        assert_eq!(s.feed(b"\x1b]9;4;3;\x07", 0).busy_edge, Some(true));
    }

    #[test]
    fn long_osc_payload_does_not_grow_the_buffer() {
        let mut s = Protocols::new(None);
        let title = format!("\x1b]0;{}\x07", "x".repeat(4096));
        assert_eq!(s.feed(title.as_bytes(), 0).busy_edge, None);
        // …and the scanner still works afterwards.
        assert_eq!(s.feed(b"\x1b]9;4;3;\x07", 0).busy_edge, Some(true));
    }

    #[test]
    fn aborted_escape_inside_osc_resyncs() {
        let mut s = Protocols::new(None);
        assert_eq!(
            s.feed(b"\x1b]9;4;3\x1b[0m", 0).busy_edge,
            None,
            "aborted, not dispatched"
        );
        assert_eq!(s.feed(b"\x1b]9;4;3;\x07", 0).busy_edge, Some(true));
    }

    #[test]
    fn a_prompt_settles_working_and_a_reset_clears_everything() {
        let mut s = Protocols::new(None);
        s.feed(b"\x1b]7501;state=working\x1b\\", 0);
        assert!(s.feed(b"\x1b]133;A\x07", 0).change.status);
        assert!(s.status_view().is_none(), "OSC 133 A drops working");
        s.feed(b"\x1b]7501;state=done\x1b\\", 0);
        assert!(
            !s.feed(b"\x1b]133;A\x07", 0).change.status,
            "done survives a prompt"
        );
        assert!(s.feed(b"\x1bc", 0).change.status);
        assert!(s.status_view().is_none(), "RIS removes every record");
    }

    #[test]
    fn plain_output_never_trips_it() {
        let mut s = Protocols::new(None);
        assert_eq!(
            s.feed(b"9;4;0; is just text\r\n\x1b[1;32mgreen\x1b[0m", 0)
                .busy_edge,
            None
        );
        assert!(s.busy().is_none());
    }

    #[test]
    fn osc_7577_ignored_when_resume_gate_is_disabled() {
        use sha2::{Digest, Sha256};

        let token = resume::ResumeToken::generate();
        let now_secs: u64 = 1_795_543_200;
        let prefix = format!("pid=42:time={now_secs}:argv=cGk=");
        let mut hasher = Sha256::new();
        hasher.update(prefix.as_bytes());
        hasher.update(b":");
        hasher.update(token.env_value().as_bytes());
        let mac: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let frame = format!("\x1b]7577;{prefix}:mac={mac}\x1b\\");

        let mut disabled = Protocols::new(None);
        let ignored = disabled.feed(frame.as_bytes(), (now_secs * 1000) as i64);
        assert!(!ignored.change.resume);
        assert!(disabled.take_resume_reports().is_empty());
    }
}
