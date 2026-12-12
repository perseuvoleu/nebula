use super::b64;
use std::collections::BTreeMap;

const MAX_SEQUENCE_BYTES: usize = 4096;
const MAX_FRAMING_BYTES: usize = b"\x1b]7501;\x1b\\".len();
const MAX_BODY_BYTES: usize = MAX_SEQUENCE_BYTES - MAX_FRAMING_BYTES;
const MAX_KEY_BYTES: usize = 16;
const MAX_MSG_ENCODED: usize = 2732;
const MAX_MSG_DECODED: usize = 2048;
const MAX_TITLE_ENCODED: usize = 256;
const MAX_TITLE_DECODED: usize = 192;
const MAX_APP_BYTES: usize = 32;
const MAX_ID_BYTES: usize = 128;
const MAX_ID_SEGMENT_BYTES: usize = 32;
const MAX_ID_DEPTH: usize = 8;
const MAX_RECORDS: usize = 256;

/// 1..=8 segments of `[A-Za-z0-9_.+-]{1,32}`, at most 128 bytes. Only `parse()` builds one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordId(Box<str>);

impl RecordId {
    fn parse(raw: &[u8]) -> Option<Self> {
        if raw.is_empty() || raw.len() > MAX_ID_BYTES {
            return None;
        }
        let mut depth = 0usize;
        for seg in raw.split(|&b| b == b'/') {
            depth += 1;
            if depth > MAX_ID_DEPTH
                || seg.is_empty()
                || seg.len() > MAX_ID_SEGMENT_BYTES
                || !seg.iter().all(|&b| is_ident_byte(b))
            {
                return None;
            }
        }
        let s = std::str::from_utf8(raw).ok()?;
        Some(Self(s.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn covers(&self, other: &RecordId) -> bool {
        other
            .0
            .strip_prefix(self.0.as_ref())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    fn parent(&self) -> Option<Self> {
        let idx = self.0.rfind('/')?;
        Some(Self(self.0[..idx].into()))
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-')
}

fn is_value_byte(b: u8) -> bool {
    is_ident_byte(b) || matches!(b, b',' | b'/' | b'=')
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes[start..]
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |i| start + i + 1);
    &bytes[start..end]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockKind {
    Permission,
    Question,
    Auth,
}

/// Construction proves valid UTF-8, no C0/DEL/C1 control characters, within its decoded limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafeLine(Box<str>);

impl SafeLine {
    fn decode(encoded: &[u8], max_encoded: usize, max_decoded: usize) -> Option<Self> {
        if encoded.len() > max_encoded {
            return None;
        }
        let decoded = b64::decode(encoded)?;
        if decoded.len() > max_decoded {
            return None;
        }
        let text = String::from_utf8(decoded).ok()?;
        if text.chars().any(char::is_control) {
            return None;
        }
        Some(Self(text.into_boxed_str()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn display(&self) -> String {
        self.0
            .chars()
            .filter(|&c| !is_invisible_format_char(c))
            .collect()
    }
}

fn is_invisible_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub state: ProgramState,
    pub kind: Option<BlockKind>,
    pub progress: Option<u8>,
    pub app: Option<Box<str>>,
    pub title: Option<SafeLine>,
    pub msg: Option<SafeLine>,
    pub updated_ms: i64,
    seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    Set {
        id: Option<RecordId>,
        record: Record,
    },
    Clear {
        id: Option<RecordId>,
    },
}

/// Parses an OSC 7501 body (`pairs`). Returns `None` when the report is ignored or discarded.
pub fn parse(body: &[u8], now_ms: i64) -> Option<Op> {
    if body.len() > MAX_BODY_BYTES {
        return None;
    }

    enum RawState {
        State(ProgramState),
        Clear,
        Unknown,
    }

    let mut state: Option<RawState> = None;
    let mut id: Option<RecordId> = None;
    let mut kind: Option<BlockKind> = None;
    let mut progress: Option<u8> = None;
    let mut app: Option<Box<str>> = None;
    let mut title: Option<SafeLine> = None;
    let mut msg: Option<SafeLine> = None;

    for raw_pair in body.split(|&b| b == b':') {
        let Some(eq) = raw_pair.iter().position(|&b| b == b'=') else {
            continue;
        };
        let key = trim_ascii(&raw_pair[..eq]);
        let val = trim_ascii(&raw_pair[eq + 1..]);
        if key.len() > MAX_KEY_BYTES {
            return None;
        }
        if key.is_empty() || !key.iter().all(u8::is_ascii_lowercase) {
            continue;
        }
        if !val.iter().all(|&b| is_value_byte(b)) {
            if key == b"id" {
                return None;
            }
            continue;
        }

        match key {
            b"state" => {
                state = Some(match val {
                    b"idle" => RawState::State(ProgramState::Idle),
                    b"working" => RawState::State(ProgramState::Working),
                    b"done" => RawState::State(ProgramState::Done),
                    b"blocked" => RawState::State(ProgramState::Blocked),
                    b"error" => RawState::State(ProgramState::Error),
                    b"clear" => RawState::Clear,
                    _ => RawState::Unknown,
                });
            }
            b"id" => {
                id = Some(RecordId::parse(val)?);
            }
            b"kind" => {
                kind = match val {
                    b"permission" => Some(BlockKind::Permission),
                    b"question" => Some(BlockKind::Question),
                    b"auth" => Some(BlockKind::Auth),
                    _ => None,
                };
            }
            b"progress" => {
                progress = if !val.is_empty() && val.iter().all(u8::is_ascii_digit) {
                    std::str::from_utf8(val)
                        .ok()
                        .and_then(|s| s.parse::<u8>().ok())
                        .filter(|&n| n <= 100)
                } else {
                    None
                };
            }
            b"app" => {
                if val.len() > MAX_APP_BYTES {
                    return None;
                }
                app = if !val.is_empty() && val.iter().all(|&b| is_ident_byte(b)) {
                    std::str::from_utf8(val).ok().map(Into::into)
                } else {
                    None
                };
            }
            b"title" => {
                title = Some(SafeLine::decode(val, MAX_TITLE_ENCODED, MAX_TITLE_DECODED)?);
            }
            b"msg" => {
                msg = Some(SafeLine::decode(val, MAX_MSG_ENCODED, MAX_MSG_DECODED)?);
            }
            _ => {}
        }
    }

    match state? {
        RawState::Clear => Some(Op::Clear { id }),
        RawState::Unknown => None,
        RawState::State(state) => {
            if state != ProgramState::Blocked {
                kind = None;
            }
            if !matches!(state, ProgramState::Working | ProgramState::Blocked) {
                progress = None;
            }
            Some(Op::Set {
                id,
                record: Record {
                    state,
                    kind,
                    progress,
                    app,
                    title,
                    msg,
                    updated_ms: now_ms,
                    seq: 0,
                },
            })
        }
    }
}

fn precedence(state: ProgramState) -> u8 {
    match state {
        ProgramState::Idle => 0,
        ProgramState::Done => 1,
        ProgramState::Error => 2,
        ProgramState::Working => 3,
        ProgramState::Blocked => 4,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusView {
    pub state: ProgramState,
    pub msg: Option<String>,
    pub app: Option<String>,
    pub changed_ms: i64,
}

#[derive(Debug, Default)]
pub struct RecordSet {
    records: BTreeMap<Option<RecordId>, Record>,
    next_seq: u64,
}

impl RecordSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn get(&self, id: Option<&RecordId>) -> Option<&Record> {
        let key = id.cloned();
        self.records.get(&key)
    }

    pub fn apply(&mut self, op: Op) -> bool {
        let before = self.view();
        match op {
            Op::Set { id, mut record } => {
                if !self.records.contains_key(&id) && self.records.len() >= MAX_RECORDS {
                    if let Some(oldest) = self
                        .records
                        .iter()
                        .min_by_key(|(_, r)| r.seq)
                        .map(|(k, _)| k.clone())
                    {
                        self.records.remove(&oldest);
                    }
                }
                record.seq = self.next_seq;
                self.next_seq += 1;
                self.records.insert(id, record);
            }
            Op::Clear { id: None } => {
                self.records.clear();
            }
            Op::Clear { id: Some(target) } => {
                self.records
                    .retain(|k, _| !k.as_ref().is_some_and(|kid| target.covers(kid)));
            }
        }
        self.view() != before
    }

    pub fn reset(&mut self) -> bool {
        let before = self.view();
        self.records.clear();
        self.view() != before
    }

    pub fn settle(&mut self) -> bool {
        let before = self.view();
        self.records
            .retain(|_, r| !matches!(r.state, ProgramState::Working | ProgramState::Blocked));
        self.view() != before
    }

    fn resolve_app(&self, id: Option<&RecordId>, own: Option<&str>) -> Option<String> {
        if let Some(app) = own {
            return Some(app.to_string());
        }
        let mut cursor = id.cloned();
        while let Some(cur) = cursor {
            cursor = cur.parent();
            if let Some(app) = self.records.get(&cursor).and_then(|rec| rec.app.as_deref()) {
                return Some(app.to_string());
            }
        }
        None
    }

    pub fn view(&self) -> Option<StatusView> {
        let (id, rec) = self
            .records
            .iter()
            .max_by_key(|(k, r)| (precedence(r.state), k.is_none(), r.seq))?;
        Some(StatusView {
            state: rec.state,
            msg: rec.msg.as_ref().map(SafeLine::display),
            app: self.resolve_app(id.as_ref(), rec.app.as_deref()),
            changed_ms: rec.updated_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_raw(set: &mut RecordSet, body: &[u8], now_ms: i64) -> bool {
        let op = parse(body, now_ms).expect("expected valid report");
        set.apply(op)
    }

    #[test]
    fn spec_example_terraform_intro() {
        let body = b"state=blocked:kind=permission:app=terraform:msg=QXBwbHkgMyB0byBhZGQsIDEgdG8gY2hhbmdlLCAwIHRvIGRlc3Ryb3k/";
        let Some(Op::Set { id, record }) = parse(body, 100) else {
            panic!("expected Set");
        };
        assert!(id.is_none());
        assert_eq!(record.state, ProgramState::Blocked);
        assert_eq!(record.kind, Some(BlockKind::Permission));
        assert_eq!(record.app.as_deref(), Some("terraform"));
        assert_eq!(
            record.msg.as_ref().map(SafeLine::as_str),
            Some("Apply 3 to add, 1 to change, 0 to destroy?")
        );
        assert_eq!(record.updated_ms, 100);
    }

    #[test]
    fn spec_example_one_program_brew() {
        let mut set = RecordSet::new();

        assert!(apply_raw(
            &mut set,
            b"state=working:app=brew:msg=SW5zdGFsbGluZyB1cGRhdGVz",
            1,
        ));
        assert_eq!(
            set.view(),
            Some(StatusView {
                state: ProgramState::Working,
                msg: Some("Installing updates".into()),
                app: Some("brew".into()),
                changed_ms: 1,
            })
        );

        assert!(apply_raw(
            &mut set,
            b"state=blocked:kind=auth:app=brew:msg=UGFzc3dvcmQgcmVxdWlyZWQgdG8gaW5zdGFsbCB1cGRhdGVz",
            2,
        ));
        let root = set.get(None).expect("root");
        assert_eq!(root.kind, Some(BlockKind::Auth));
        assert_eq!(
            set.view(),
            Some(StatusView {
                state: ProgramState::Blocked,
                msg: Some("Password required to install updates".into()),
                app: Some("brew".into()),
                changed_ms: 2,
            })
        );

        assert!(apply_raw(
            &mut set,
            b"state=working:app=brew:msg=SW5zdGFsbGluZyB1cGRhdGVz",
            3,
        ));
        assert_eq!(set.get(None).expect("root").kind, None);

        assert!(apply_raw(
            &mut set,
            b"state=done:app=brew:msg=VXBncmFkZWQgMTIgcGFja2FnZXM=",
            4,
        ));
        assert_eq!(
            set.view(),
            Some(StatusView {
                state: ProgramState::Done,
                msg: Some("Upgraded 12 packages".into()),
                app: Some("brew".into()),
                changed_ms: 4,
            })
        );
    }

    #[test]
    fn spec_example_several_records_deploy() {
        let mut set = RecordSet::new();

        apply_raw(
            &mut set,
            b"state=working:app=deploy:msg=RGVwbG95aW5nIHYyLjQuMQ==",
            10,
        );
        apply_raw(
            &mut set,
            b"state=working:id=us-east:title=VVMgRWFzdA==:progress=40:msg=UHVzaGluZyBpbWFnZQ==",
            20,
        );
        apply_raw(
            &mut set,
            b"state=blocked:kind=permission:id=eu-west:title=RVUgV2VzdA==:msg=QXBwcm92ZSBkZXBsb3kgdG8gZXUtd2VzdCAocHJvZHVjdGlvbik/",
            30,
        );
        assert_eq!(set.len(), 3);
        assert_eq!(
            set.view(),
            Some(StatusView {
                state: ProgramState::Blocked,
                msg: Some("Approve deploy to eu-west (production)?".into()),
                app: Some("deploy".into()),
                changed_ms: 30,
            })
        );

        apply_raw(
            &mut set,
            b"state=done:id=us-east:title=VVMgRWFzdA==:msg=SGVhbHRoeQ==",
            40,
        );
        apply_raw(&mut set, b"state=clear:id=us-east", 50);
        assert_eq!(set.len(), 2);
        apply_raw(&mut set, b"state=clear:id=eu-west", 60);
        assert_eq!(set.len(), 1);
        assert_eq!(
            set.view(),
            Some(StatusView {
                state: ProgramState::Working,
                msg: Some("Deploying v2.4.1".into()),
                app: Some("deploy".into()),
                changed_ms: 10,
            })
        );

        apply_raw(
            &mut set,
            b"state=done:app=deploy:msg=RGVwbG95ZWQgdG8gMyByZWdpb25z",
            70,
        );
        assert_eq!(
            set.view(),
            Some(StatusView {
                state: ProgramState::Done,
                msg: Some("Deployed to 3 regions".into()),
                app: Some("deploy".into()),
                changed_ms: 70,
            })
        );
    }

    #[test]
    fn clear_subtree_and_clear_all() {
        let mut set = RecordSet::new();
        apply_raw(&mut set, b"state=idle:app=root", 1);
        apply_raw(&mut set, b"state=working:id=build", 2);
        apply_raw(&mut set, b"state=working:id=build/test", 3);
        apply_raw(&mut set, b"state=blocked:id=build/test/unit", 4);
        apply_raw(&mut set, b"state=done:id=builder", 5);
        assert_eq!(set.len(), 5);

        assert!(apply_raw(&mut set, b"state=clear:id=build", 6));
        assert_eq!(set.len(), 2);
        assert!(set.get(None).is_some());
        assert_eq!(set.view().map(|v| v.state), Some(ProgramState::Done));

        apply_raw(&mut set, b"state=working:id=orphan/child", 7);
        apply_raw(&mut set, b"state=clear:id=orphan", 8);
        assert_eq!(set.len(), 2);

        assert!(apply_raw(&mut set, b"state=clear", 9));
        assert!(set.is_empty());
        assert_eq!(set.view(), None);
    }

    #[test]
    fn replace_whole_record_drops_omitted_keys_and_last_repeat_wins() {
        let mut set = RecordSet::new();
        apply_raw(
            &mut set,
            b"state=blocked:kind=question:progress=50:app=cargo:title=VGl0bGU=:msg=TXNn",
            1,
        );
        let r1 = set.get(None).expect("root");
        assert_eq!(r1.kind, Some(BlockKind::Question));
        assert_eq!(r1.progress, Some(50));
        assert_eq!(r1.app.as_deref(), Some("cargo"));
        assert_eq!(r1.title.as_ref().map(SafeLine::as_str), Some("Title"));
        assert_eq!(r1.msg.as_ref().map(SafeLine::as_str), Some("Msg"));

        apply_raw(&mut set, b"state=working", 2);
        let r2 = set.get(None).expect("root");
        assert_eq!(r2.state, ProgramState::Working);
        assert_eq!(r2.kind, None);
        assert_eq!(r2.progress, None);
        assert_eq!(r2.app, None);
        assert_eq!(r2.title, None);
        assert_eq!(r2.msg, None);

        apply_raw(
            &mut set,
            b"state=idle:state=working:app=first:app=second:progress=10:progress=90:msg=Zmlyc3Q=:msg=c2Vjb25k",
            3,
        );
        let r3 = set.get(None).expect("root");
        assert_eq!(r3.state, ProgramState::Working);
        assert_eq!(r3.app.as_deref(), Some("second"));
        assert_eq!(r3.progress, Some(90));
        assert_eq!(r3.msg.as_ref().map(SafeLine::as_str), Some("second"));
    }

    #[test]
    fn malformed_pair_skipped_unknown_key_ignored_unknown_state_ignored() {
        let body = b"noequals:=emptykey:BADKEY=1:foo=bad!val:future=123: state = working : app = cargo :progress=75";
        let Some(Op::Set { id, record }) = parse(body, 5) else {
            panic!("expected valid Set");
        };
        assert!(id.is_none());
        assert_eq!(record.state, ProgramState::Working);
        assert_eq!(record.app.as_deref(), Some("cargo"));
        assert_eq!(record.progress, Some(75));

        assert_eq!(parse(b"state=paused:app=cargo", 5), None);
        assert_eq!(parse(b"app=cargo", 5), None);
        assert_eq!(parse(b"?", 5), None);

        let Some(Op::Set { record: r_done, .. }) =
            parse(b"state=done:kind=auth:progress=50:app=bad/app", 5)
        else {
            panic!("expected Set");
        };
        assert_eq!(r_done.kind, None);
        assert_eq!(r_done.progress, None);
        assert_eq!(r_done.app, None);

        let Some(Op::Set { record: r_blk, .. }) =
            parse(b"state=blocked:kind=unknown:progress=101", 5)
        else {
            panic!("expected Set");
        };
        assert_eq!(r_blk.kind, None);
        assert_eq!(r_blk.progress, None);
    }

    #[test]
    fn bad_id_is_ignored_leaving_root_untouched() {
        let mut set = RecordSet::new();
        apply_raw(&mut set, b"state=working:app=cargo", 1);
        apply_raw(&mut set, b"state=working:id=worker", 1);
        let worker_id = RecordId::parse(b"worker").expect("valid worker id");

        for bad in [
            b"state=error:id=".as_slice(),
            b"state=error:id=/foo",
            b"state=error:id=foo/",
            b"state=error:id=foo//bar",
            b"state=error:id=foo,bar",
            b"state=error:id=foo=bar",
            b"state=error:id=job#1",
            b"state=error:id=a!b",
            b"state=error:id=a b",
            "state=error:id=café".as_bytes(),
            b"state=clear:id=job#1",
        ] {
            if let Some(op) = parse(bad, 2) {
                set.apply(op);
            }
            assert_eq!(set.len(), 2, "bad id mutated record count: {:?}", bad);
            let root = set.get(None).expect("root");
            assert_eq!(
                root.state,
                ProgramState::Working,
                "bad id overwrote root state: {:?}",
                bad
            );
            assert_eq!(
                root.updated_ms, 1,
                "bad id overwrote root timestamp: {:?}",
                bad
            );
            assert!(
                set.get(Some(&worker_id)).is_some(),
                "bad id cleared worker record: {:?}",
                bad
            );
        }
    }

    fn b64_encode(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        let (chunks, remainder) = input.as_chunks::<3>();
        for c in chunks {
            let n = ((c[0] as u32) << 16) | ((c[1] as u32) << 8) | (c[2] as u32);
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
            out.push(TABLE[(n & 63) as usize] as char);
        }
        match remainder {
            [a] => {
                let n = (*a as u32) << 16;
                out.push(TABLE[((n >> 18) & 63) as usize] as char);
                out.push(TABLE[((n >> 12) & 63) as usize] as char);
                out.push('=');
                out.push('=');
            }
            [a, b] => {
                let n = ((*a as u32) << 16) | ((*b as u32) << 8);
                out.push(TABLE[((n >> 18) & 63) as usize] as char);
                out.push(TABLE[((n >> 12) & 63) as usize] as char);
                out.push(TABLE[((n >> 6) & 63) as usize] as char);
                out.push('=');
            }
            _ => {}
        }
        out
    }

    #[test]
    fn limits_discard_whole_report() {
        let max_body = 4096 - 9;
        let pad_at_limit = format!("state=working:x={}", "a".repeat(max_body - 16));
        assert_eq!(pad_at_limit.len(), 4087);
        assert!(parse(pad_at_limit.as_bytes(), 1).is_some());
        let pad_over_limit = format!("state=working:x={}", "a".repeat(max_body + 1 - 16));
        assert_eq!(pad_over_limit.len(), 4088);
        assert_eq!(parse(pad_over_limit.as_bytes(), 1), None);

        let key_16 = format!("state=working:{}=1", "k".repeat(16));
        assert!(parse(key_16.as_bytes(), 1).is_some());
        let key_17 = format!("state=working:{}=1", "k".repeat(17));
        assert_eq!(parse(key_17.as_bytes(), 1), None);

        let msg_2048 = b64_encode(&[b'a'; 2048]);
        assert_eq!(msg_2048.len(), 2732);
        assert!(parse(format!("state=working:msg={msg_2048}").as_bytes(), 1).is_some());
        let msg_2049 = b64_encode(&[b'a'; 2049]);
        assert_eq!(msg_2049.len(), 2732);
        assert_eq!(
            parse(format!("state=working:msg={msg_2049}").as_bytes(), 1),
            None
        );
        let msg_2733 = "A".repeat(2733);
        assert_eq!(
            parse(format!("state=working:msg={msg_2733}").as_bytes(), 1),
            None
        );

        let title_192 = b64_encode(&[b't'; 192]);
        assert_eq!(title_192.len(), 256);
        assert!(parse(format!("state=working:title={title_192}").as_bytes(), 1).is_some());
        let title_193 = b64_encode(&[b't'; 193]);
        assert_eq!(
            parse(format!("state=working:title={title_193}").as_bytes(), 1),
            None
        );

        let app_32 = format!("state=working:app={}", "a".repeat(32));
        assert!(parse(app_32.as_bytes(), 1).is_some());
        let app_33 = format!("state=working:app={}", "a".repeat(33));
        assert_eq!(parse(app_33.as_bytes(), 1), None);

        let id_128 = format!(
            "state=working:id={}/{}/{}/{}",
            "a".repeat(32),
            "b".repeat(32),
            "c".repeat(32),
            "d".repeat(29)
        );
        assert!(parse(id_128.as_bytes(), 1).is_some());
        let id_129 = format!(
            "state=working:id={}/{}/{}/{}",
            "a".repeat(32),
            "b".repeat(32),
            "c".repeat(32),
            "d".repeat(30)
        );
        assert_eq!(parse(id_129.as_bytes(), 1), None);

        let seg_32 = format!("state=working:id={}", "s".repeat(32));
        assert!(parse(seg_32.as_bytes(), 1).is_some());
        let seg_33 = format!("state=working:id={}", "s".repeat(33));
        assert_eq!(parse(seg_33.as_bytes(), 1), None);

        assert!(parse(b"state=working:id=a/b/c/d/e/f/g/h", 1).is_some());
        assert_eq!(parse(b"state=working:id=a/b/c/d/e/f/g/h/i", 1), None);
    }

    #[test]
    fn base64_padding_and_control_chars_in_msg_discard_report() {
        let Some(Op::Set { record, .. }) = parse(b"state=working:msg=Zm8", 1) else {
            panic!("unpadded base64 should parse");
        };
        assert_eq!(record.msg.as_ref().map(SafeLine::as_str), Some("fo"));

        assert_eq!(parse(b"state=working:msg=Zg=", 1), None);
        assert_eq!(parse(b"state=working:msg=Zm8==", 1), None);
        assert_eq!(parse(b"state=working:msg=/w==", 1), None);

        for bad_text in [
            "line1\nline2",
            "col1\tcol2",
            "null\0byte",
            "del\x7fchar",
            "c1\u{0085}nel",
            "c1\u{009f}apc",
        ] {
            let encoded = b64_encode(bad_text.as_bytes());
            assert_eq!(
                parse(format!("state=working:msg={encoded}").as_bytes(), 1),
                None,
                "control char should discard report: {:?}",
                bad_text
            );
            assert_eq!(
                parse(format!("state=working:title={encoded}").as_bytes(), 1),
                None,
                "control char in title should discard report: {:?}",
                bad_text
            );
        }
    }

    #[test]
    fn display_strips_bidi_override_u202e_and_invisible_format_chars() {
        let raw = "safe \u{202e}txt.exe\u{202c}\u{200b}ok\u{feff}";
        let body = format!("state=working:msg={}", b64_encode(raw.as_bytes()));
        let mut set = RecordSet::new();
        apply_raw(&mut set, body.as_bytes(), 1);

        let record = set.get(None).expect("root");
        let msg = record.msg.as_ref().expect("msg");
        assert_eq!(msg.display(), "safe txt.exeok");
        assert_eq!(
            set.view().and_then(|v| v.msg),
            Some("safe txt.exeok".to_string())
        );
    }

    #[test]
    fn lru_eviction_at_257_evicts_lowest_seq_regardless_of_wall_clock() {
        let mut set = RecordSet::new();
        for i in 0..256 {
            let body = format!("state=idle:id=r{i}");
            apply_raw(&mut set, body.as_bytes(), 1000 - i as i64);
        }
        assert_eq!(set.len(), 256);

        apply_raw(&mut set, b"state=idle:id=r0", 1);
        assert_eq!(set.len(), 256);

        apply_raw(&mut set, b"state=idle:id=r256", 1);
        assert_eq!(set.len(), 256);

        let id_r0 = RecordId::parse(b"r0").unwrap();
        let id_r1 = RecordId::parse(b"r1").unwrap();
        let id_r256 = RecordId::parse(b"r256").unwrap();
        assert!(set.get(Some(&id_r0)).is_some());
        assert!(set.get(Some(&id_r1)).is_none());
        assert!(set.get(Some(&id_r256)).is_some());
    }

    #[test]
    fn settle_keeps_idle_done_error_and_reset_clears_all() {
        let mut set = RecordSet::new();
        apply_raw(&mut set, b"state=idle:id=a", 1);
        apply_raw(&mut set, b"state=working:id=b", 2);
        apply_raw(&mut set, b"state=blocked:id=c", 3);
        apply_raw(&mut set, b"state=done:id=d", 4);
        apply_raw(&mut set, b"state=error:id=e", 5);
        assert_eq!(set.len(), 5);

        assert!(set.settle());
        assert_eq!(set.len(), 3);
        assert!(set.get(Some(&RecordId::parse(b"a").unwrap())).is_some());
        assert!(set.get(Some(&RecordId::parse(b"b").unwrap())).is_none());
        assert!(set.get(Some(&RecordId::parse(b"c").unwrap())).is_none());
        assert!(set.get(Some(&RecordId::parse(b"d").unwrap())).is_some());
        assert!(set.get(Some(&RecordId::parse(b"e").unwrap())).is_some());
        assert_eq!(set.view().map(|v| v.state), Some(ProgramState::Error));
        assert!(!set.settle());

        assert!(set.reset());
        assert!(set.is_empty());
        assert_eq!(set.view(), None);
        assert!(!set.reset());
    }

    #[test]
    fn view_precedence_tiebreaks_and_app_inheritance() {
        let mut set = RecordSet::new();

        apply_raw(&mut set, b"state=idle:id=i:app=rootapp", 1);
        assert_eq!(set.view().map(|v| v.state), Some(ProgramState::Idle));

        apply_raw(&mut set, b"state=done:id=d", 2);
        assert_eq!(set.view().map(|v| v.state), Some(ProgramState::Done));

        apply_raw(&mut set, b"state=error:id=e", 3);
        assert_eq!(set.view().map(|v| v.state), Some(ProgramState::Error));

        apply_raw(&mut set, b"state=working:id=w", 4);
        assert_eq!(set.view().map(|v| v.state), Some(ProgramState::Working));

        apply_raw(&mut set, b"state=blocked:id=b1:msg=Zmlyc3Q=", 500);
        assert_eq!(set.view().map(|v| v.state), Some(ProgramState::Blocked));

        apply_raw(&mut set, b"state=blocked:id=b2:msg=c2Vjb25k", 10);
        assert_eq!(set.view().and_then(|v| v.msg), Some("second".into()));

        apply_raw(&mut set, b"state=blocked:msg=cm9vdA==", 5);
        assert_eq!(set.view().and_then(|v| v.msg), Some("root".into()));

        let mut tree = RecordSet::new();
        apply_raw(&mut tree, b"state=idle:app=rootapp", 1);
        apply_raw(&mut tree, b"state=idle:id=a:app=a-app", 2);
        apply_raw(&mut tree, b"state=idle:id=a/b", 3);
        apply_raw(&mut tree, b"state=working:id=a/b/c", 4);
        assert_eq!(tree.view().and_then(|v| v.app), Some("a-app".into()));

        apply_raw(&mut tree, b"state=idle:id=a/b:app=b-app", 5);
        assert_eq!(tree.view().and_then(|v| v.app), Some("b-app".into()));

        apply_raw(&mut tree, b"state=working:id=a/b/c:app=c-app", 6);
        assert_eq!(tree.view().and_then(|v| v.app), Some("c-app".into()));

        apply_raw(&mut tree, b"state=blocked:id=orphan/leaf", 7);
        assert_eq!(tree.view().and_then(|v| v.app), Some("rootapp".into()));
    }
}
