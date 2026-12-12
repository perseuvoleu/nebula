use super::b64;
use std::collections::BTreeMap;

/// 1..=8 segments of `[A-Za-z0-9_.+-]{1,32}`, at most 128 bytes. Only `parse()` builds one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordId(Box<str>);

impl RecordId {
    fn parse(raw: &[u8]) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        for seg in raw.split(|&b| b == b'/') {
            if seg.is_empty() || !seg.iter().all(|&b| is_ident_byte(b)) {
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
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn display(&self) -> String {
        self.0.to_string()
    }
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
        if key.is_empty()
            || !key.iter().all(u8::is_ascii_lowercase)
            || !val.iter().all(|&b| is_value_byte(b))
        {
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
                app = if !val.is_empty() && val.iter().all(|&b| is_ident_byte(b)) {
                    std::str::from_utf8(val).ok().map(Into::into)
                } else {
                    None
                };
            }
            b"title" => {
                let decoded = b64::decode(val)?;
                let text = String::from_utf8(decoded).ok()?;
                title = Some(SafeLine(text.into_boxed_str()));
            }
            b"msg" => {
                let decoded = b64::decode(val)?;
                let text = String::from_utf8(decoded).ok()?;
                msg = Some(SafeLine(text.into_boxed_str()));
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

#[derive(Default)]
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
        false
    }

    pub fn settle(&mut self) -> bool {
        false
    }

    fn resolve_app(&self, id: Option<&RecordId>, own: Option<&str>) -> Option<String> {
        if let Some(app) = own {
            return Some(app.to_string());
        }
        let mut cursor = id.cloned();
        while let Some(cur) = cursor {
            cursor = cur.parent();
            if let Some(app) = self
                .records
                .get(&cursor)
                .and_then(|rec| rec.app.as_deref())
            {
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

        for bad in [
            b"state=error:id=".as_slice(),
            b"state=error:id=/foo",
            b"state=error:id=foo/",
            b"state=error:id=foo//bar",
            b"state=error:id=foo,bar",
            b"state=error:id=foo=bar",
        ] {
            assert_eq!(parse(bad, 2), None, "expected None for {:?}", bad);
        }

        assert_eq!(set.len(), 1);
        assert_eq!(set.get(None).expect("root").state, ProgramState::Working);
    }
}
