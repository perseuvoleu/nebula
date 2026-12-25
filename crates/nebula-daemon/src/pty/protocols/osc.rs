const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const ST_LEN: usize = 2;
const MAX_NUM_DIGITS: u8 = 5;

/// `data` from its first ESC on, empty without one. Looks at 32 bytes at a
/// time, which the compiler turns into vector compares.
pub(crate) fn from_escape(data: &[u8]) -> &[u8] {
    let (blocks, _) = data.as_chunks::<32>();
    let clean = blocks
        .iter()
        .take_while(|block| !block.iter().fold(false, |found, &b| found | (b == ESC)))
        .count();
    let rest = &data[clean * 32..];
    let at = rest.iter().position(|&b| b == ESC);
    &rest[at.unwrap_or(rest.len())..]
}

/// OSC numbers we buffer; every other number is dropped at its first `;` and
/// skipped without allocating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OscNum {
    Progress9,
    Prompt133,
    Status7501,
    Resume7577,
}

impl OscNum {
    fn from_number(n: u32) -> Option<Self> {
        match n {
            9 => Some(Self::Progress9),
            133 => Some(Self::Prompt133),
            7501 => Some(Self::Status7501),
            7577 => Some(Self::Resume7577),
            _ => None,
        }
    }

    /// Longest whole sequence, `ESC ]` through `ESC \`, that still dispatches.
    const fn max_sequence(self) -> usize {
        match self {
            Self::Progress9 => 28,
            Self::Prompt133 => 64,
            Self::Status7501 => 4096,
            Self::Resume7577 => 4096,
        }
    }
}

#[derive(Debug)]
pub(crate) enum Frame<'a> {
    /// Body after `<num>;`, terminator stripped.
    Osc { num: OscNum, body: &'a [u8] },
    /// `ESC c` outside any escape sequence.
    Ris,
}

#[derive(Clone, Copy, Debug)]
enum State {
    Ground,
    Esc,
    Num {
        num: u32,
        digits: u8,
    },
    /// `num` is `None` once the sequence can no longer dispatch.
    Body {
        num: Option<OscNum>,
    },
    BodyEsc {
        num: Option<OscNum>,
    },
}

#[derive(Debug)]
pub(crate) struct OscScanner {
    state: State,
    buf: Vec<u8>,
    len: usize,
}

impl OscScanner {
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            buf: Vec::new(),
            len: 0,
        }
    }

    /// Frames in stream order; chunk boundaries are invisible.
    pub fn feed(&mut self, data: &[u8], mut on_frame: impl FnMut(Frame<'_>)) {
        let mut rest = data;
        while let Some((&b, after)) = rest.split_first() {
            if matches!(self.state, State::Ground) && b != ESC {
                rest = from_escape(after);
                continue;
            }
            self.step(b, &mut on_frame);
            rest = after;
        }
    }

    fn step(&mut self, b: u8, on_frame: &mut impl FnMut(Frame<'_>)) {
        self.state = match self.state {
            State::Ground => match b {
                ESC => State::Esc,
                _ => State::Ground,
            },
            State::Esc => match b {
                b']' => State::Num { num: 0, digits: 0 },
                b'c' => {
                    on_frame(Frame::Ris);
                    State::Ground
                }
                ESC => State::Esc,
                _ => State::Ground,
            },
            State::Num { num, digits } => match b {
                b'0'..=b'9' if digits < MAX_NUM_DIGITS => State::Num {
                    num: num * 10 + u32::from(b - b'0'),
                    digits: digits + 1,
                },
                b';' if digits > 0 => match OscNum::from_number(num) {
                    Some(num) => {
                        self.buf.clear();
                        self.len = 2 + usize::from(digits) + 1;
                        State::Body { num: Some(num) }
                    }
                    None => State::Body { num: None },
                },
                BEL => State::Ground,
                ESC => State::BodyEsc { num: None },
                _ => State::Body { num: None },
            },
            State::Body { num } => match b {
                BEL => {
                    self.dispatch(num, on_frame);
                    State::Ground
                }
                ESC => State::BodyEsc { num },
                _ => State::Body {
                    num: num.filter(|n| self.push(*n, b)),
                },
            },
            State::BodyEsc { num } => match b {
                b'\\' => {
                    self.dispatch(num, on_frame);
                    State::Ground
                }
                ESC => State::Esc,
                _ => State::Ground,
            },
        };
    }

    /// False once the byte would push the sequence past its number's cap.
    fn push(&mut self, num: OscNum, b: u8) -> bool {
        self.len += 1;
        if self.len + ST_LEN > num.max_sequence() {
            self.buf.clear();
            return false;
        }
        self.buf.push(b);
        true
    }

    fn dispatch(&mut self, num: Option<OscNum>, on_frame: &mut impl FnMut(Frame<'_>)) {
        if let Some(num) = num {
            on_frame(Frame::Osc {
                num,
                body: &self.buf,
            });
        }
        self.buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    enum Seen {
        Osc(OscNum, Vec<u8>),
        Ris,
    }

    fn scan(s: &mut OscScanner, data: &[u8]) -> Vec<Seen> {
        let mut seen = Vec::new();
        s.feed(data, |f| {
            seen.push(match f {
                Frame::Osc { num, body } => Seen::Osc(num, body.to_vec()),
                Frame::Ris => Seen::Ris,
            })
        });
        seen
    }

    fn progress(body: &[u8]) -> Seen {
        Seen::Osc(OscNum::Progress9, body.to_vec())
    }

    #[test]
    fn frames_survive_a_split_at_every_byte() {
        let stream = b"a\x1b]9;4;3;\x07b\x1b]9;4;0\x1b\\\x1bc";
        let want = vec![progress(b"4;3;"), progress(b"4;0"), Seen::Ris];
        for split in 0..=stream.len() {
            let mut s = OscScanner::new();
            let mut seen = scan(&mut s, &stream[..split]);
            seen.extend(scan(&mut s, &stream[split..]));
            assert_eq!(seen, want, "split at {split}");
        }
    }

    #[test]
    fn a_sequence_is_found_at_every_offset_in_plain_output() {
        for before in 0..100 {
            let mut data = vec![b'x'; before];
            data.extend_from_slice(b"\x1b]9;4;3;\x07");
            data.extend_from_slice(&[b'y'; 40]);
            data.extend_from_slice(b"\x1bc");
            let mut s = OscScanner::new();
            assert_eq!(
                scan(&mut s, &data),
                vec![progress(b"4;3;"), Seen::Ris],
                "{before} bytes before it"
            );
        }
    }

    #[test]
    fn bel_and_st_both_terminate() {
        let mut s = OscScanner::new();
        assert_eq!(
            scan(&mut s, b"\x1b]9;4;1;50\x07"),
            vec![progress(b"4;1;50")]
        );
        assert_eq!(scan(&mut s, b"\x1b]9;4;3\x1b\\"), vec![progress(b"4;3")]);
    }

    #[test]
    fn osc_9_dispatches_up_to_its_24_byte_payload_cap() {
        let mut s = OscScanner::new();
        let at_cap = format!("\x1b]9;4;1;{}\x07", "0".repeat(18));
        assert_eq!(
            scan(&mut s, at_cap.as_bytes()).len(),
            1,
            "24-byte payload dispatches"
        );
        let over = format!("\x1b]9;4;1;{}\x07", "0".repeat(19));
        assert_eq!(
            scan(&mut s, over.as_bytes()),
            vec![],
            "25-byte payload is dropped"
        );
        assert_eq!(scan(&mut s, b"\x1b]9;4;0;\x07"), vec![progress(b"4;0;")]);
    }

    #[test]
    fn an_8k_osc_52_allocates_nothing() {
        let mut s = OscScanner::new();
        let clipboard = format!("\x1b]52;c;{}\x07", "A".repeat(8 * 1024));
        assert_eq!(scan(&mut s, clipboard.as_bytes()), vec![]);
        assert_eq!(s.buf.capacity(), 0);
        assert_eq!(scan(&mut s, b"\x1b]9;4;3;\x07"), vec![progress(b"4;3;")]);
    }

    #[test]
    fn ris_is_recognized_in_ground_only() {
        let mut s = OscScanner::new();
        assert_eq!(scan(&mut s, b"text\x1bc"), vec![Seen::Ris]);
        assert_eq!(
            scan(&mut s, b"\x1b]9;4;3\x1bc"),
            vec![],
            "ESC c inside an OSC aborts it"
        );
        assert_eq!(scan(&mut s, b"\x1b[c"), vec![], "CSI c is DA1, not RIS");
        assert_eq!(scan(&mut s, b"\x1b]0;c\x07c"), vec![]);
    }

    #[test]
    fn an_aborted_escape_resyncs() {
        let mut s = OscScanner::new();
        assert_eq!(scan(&mut s, b"\x1b]9;4;3\x1b[0m"), vec![]);
        assert_eq!(
            scan(&mut s, b"\x1b]9;4;3\x1b\x1b]9;4;0\x07"),
            vec![progress(b"4;0")]
        );
    }

    #[test]
    fn osc_7577_dispatches_up_to_4096_byte_whole_sequence_cap() {
        let mut s = OscScanner::new();
        let body_at_cap = "a".repeat(4096 - "\x1b]7577;".len() - "\x1b\\".len());
        let at_cap = format!("\x1b]7577;{body_at_cap}\x1b\\");
        assert_eq!(at_cap.len(), 4096);
        assert_eq!(
            scan(&mut s, at_cap.as_bytes()),
            vec![Seen::Osc(OscNum::Resume7577, body_at_cap.into_bytes())]
        );

        let body_over = "a".repeat(4096 - "\x1b]7577;".len() - "\x1b\\".len() + 1);
        let over = format!("\x1b]7577;{body_over}\x1b\\");
        assert_eq!(over.len(), 4097);
        assert_eq!(scan(&mut s, over.as_bytes()), vec![]);
        assert_eq!(scan(&mut s, b"\x1b]9;4;0;\x07"), vec![progress(b"4;0;")]);
    }
}
