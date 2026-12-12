pub mod b64;
pub mod osc;
pub mod resume;
pub mod status;

use super::progress;
use osc::{Frame, OscNum, OscScanner};
use resume::{ResumeGate, ResumeToken, VerifiedReport};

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
}

/// The one owner of a PTY's protocol state, fed from its live output.
#[derive(Debug)]
pub(crate) struct Protocols {
    scanner: OscScanner,
    /// Last OSC 9;4 state the child advertised; `None` until it advertises one.
    busy: Option<bool>,
    resume: Option<ResumeGate>,
}

impl Protocols {
    /// `resume` is `None` for agent PTYs and when the daemon runs as root.
    pub fn new(resume: Option<ResumeToken>) -> Self {
        Self {
            scanner: OscScanner::new(),
            busy: None,
            resume: resume.map(ResumeGate::new),
        }
    }

    /// The child's current busy state, or `None` if it never advertised one.
    pub fn busy(&self) -> Option<bool> {
        self.busy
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
    /// the time the caller sees it — and the pump's ~5ms/8KB coalescing means
    /// a whole turn never lands in one chunk anyway.
    pub fn feed(&mut self, data: &[u8], now_ms: i64) -> Effects {
        let before = self.busy;
        let busy = &mut self.busy;
        let resume = &mut self.resume;
        let now_secs = u64::try_from(now_ms / 1000).unwrap_or(0);
        let mut change = ProtocolChange::default();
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
                num: OscNum::Resume7577,
                body,
            } => {
                if let Some(gate) = resume.as_mut() {
                    if gate.feed(body, now_secs) {
                        change.resume = true;
                    }
                }
            }
            Frame::Ris => {}
        });
        Effects {
            busy_edge: if self.busy != before { self.busy } else { None },
            change,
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
        // The pump coalesces on a byte budget, so a sequence can be split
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
    fn osc_7577_queues_valid_report_and_ignores_replay_61s_later() {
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

        let mut p = Protocols::new(Some(token));
        let first = p.feed(frame.as_bytes(), (now_secs * 1000) as i64);
        assert!(first.change.resume);
        let reports = p.take_resume_reports();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].pid, Some(42));
        assert_eq!(
            reports[0].body,
            Ok(resume::ReportBody::Argv {
                argv: vec!["pi".into()],
                cwd: None,
            })
        );

        let replay = p.feed(frame.as_bytes(), ((now_secs + 61) * 1000) as i64);
        assert!(!replay.change.resume);
        assert!(p.take_resume_reports().is_empty());

        let mut disabled = Protocols::new(None);
        let ignored = disabled.feed(frame.as_bytes(), (now_secs * 1000) as i64);
        assert!(!ignored.change.resume);
        assert!(disabled.take_resume_reports().is_empty());
    }
}
