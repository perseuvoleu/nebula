use rand::Rng;
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::PathBuf;
use subtle::ConstantTimeEq;

const TOKEN_LEN: usize = 32;
const TOKEN_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
const MAC_PREFIX: &[u8] = b":mac=";
const MAC_HEX_LEN: usize = 64;
const MAC_SUFFIX_LEN: usize = MAC_PREFIX.len() + MAC_HEX_LEN;
const TIME_WINDOW_SECS: u64 = 60;
const MAX_ARGS: usize = 64;
const MAX_PENDING: usize = 16;
const KNOWN_KEYS: &[&[u8]] = &[b"pid", b"time", b"mac", b"argv", b"cwd", b"clear", b"need"];

/// 32 chars of `[A-Za-z0-9_-]` from the OS CSPRNG (192 bits).
/// No `Display`, no `Serialize`, redacted `Debug`.
/// Leaves the module only through `env_value()`, called once at spawn.
pub struct ResumeToken(String);

impl ResumeToken {
    pub fn generate() -> Self {
        let mut bytes = [0u8; TOKEN_LEN];
        rand::rng().fill_bytes(&mut bytes);
        let token: String = bytes
            .iter()
            .map(|&b| TOKEN_ALPHABET[(b & 0x3f) as usize] as char)
            .collect();
        Self(token)
    }

    pub fn env_value(&self) -> &str {
        &self.0
    }

    #[cfg(test)]
    fn from_test_str(s: &str) -> Self {
        Self(s.to_owned())
    }
}

impl fmt::Debug for ResumeToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ResumeToken([REDACTED])")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReportBody {
    Argv {
        argv: Vec<String>,
        cwd: Option<PathBuf>,
    },
    Clear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReason {
    Malformed,
    DuplicateKey,
    MissingKey,
    BadValue,
    ArgvAndClear,
    Base64,
    Utf8,
    ControlChar,
    RelativePath,
    NeedUnsupported,
    TooManyArgs,
}

/// Passed MAC and time window. `body = Err` means "rejected":
/// the caller removes that owner's records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedReport {
    pub pid: Option<u32>,
    pub time: u64,
    pub body: Result<ReportBody, RejectReason>,
}

/// Queues a report only after MAC (`subtle::ConstantTimeEq`) and the ±60 s
/// window pass; a report failing either leaves no trace.
#[derive(Debug)]
pub struct ResumeGate {
    token: ResumeToken,
    pending: Vec<VerifiedReport>,
}

impl ResumeGate {
    pub fn new(token: ResumeToken) -> Self {
        Self {
            token,
            pending: Vec::new(),
        }
    }

    /// Normative order: `?` ignored; body must end `:mac=` + 64 lowercase hex;
    /// MAC; time window; strict parse.
    pub fn feed(&mut self, body: &[u8], now_secs: u64) -> bool {
        if body == b"?" {
            return false;
        }
        let Some(split) = body.len().checked_sub(MAC_SUFFIX_LEN) else {
            return false;
        };
        if split == 0 || &body[split..split + MAC_PREFIX.len()] != MAC_PREFIX {
            return false;
        }
        let prefix = &body[..split];
        let Some(provided_mac) = decode_lower_hex_32(&body[split + MAC_PREFIX.len()..]) else {
            return false;
        };

        let mut hasher = Sha256::new();
        hasher.update(prefix);
        hasher.update(b":");
        hasher.update(self.token.0.as_bytes());
        let expected: [u8; 32] = hasher.finalize().into();
        if !bool::from(expected.ct_eq(&provided_mac)) {
            return false;
        }

        let Some(time) = extract_valid_time(prefix, now_secs) else {
            return false;
        };

        let (pid, parsed) = parse_prefix(prefix);
        let report = VerifiedReport {
            pid,
            time,
            body: parsed,
        };
        self.enqueue(report);
        true
    }

    pub fn take(&mut self) -> Vec<VerifiedReport> {
        std::mem::take(&mut self.pending)
    }

    fn enqueue(&mut self, report: VerifiedReport) {
        if let Some(pos) = self.pending.iter().position(|e| e.pid == report.pid) {
            if self.pending[pos].time > report.time {
                return;
            }
            self.pending.remove(pos);
        }
        if self.pending.len() >= MAX_PENDING {
            self.pending.remove(0);
        }
        self.pending.push(report);
    }
}

fn decode_lower_hex_32(hex: &[u8]) -> Option<[u8; 32]> {
    if hex.len() != MAC_HEX_LEN {
        return None;
    }
    let mut out = [0u8; 32];
    let (pairs, rem) = hex.as_chunks::<2>();
    debug_assert!(rem.is_empty());
    for (slot, &[hi_b, lo_b]) in out.iter_mut().zip(pairs) {
        let hi = lower_hex_nibble(hi_b)?;
        let lo = lower_hex_nibble(lo_b)?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn lower_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

fn parse_pos_u64(raw: &[u8]) -> Option<u64> {
    let (&first, rest) = raw.split_first()?;
    if !matches!(first, b'1'..=b'9') || !rest.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(raw).ok()?.parse::<u64>().ok()
}

fn parse_pos_u32(raw: &[u8]) -> Option<u32> {
    let val = parse_pos_u64(raw)?;
    u32::try_from(val).ok()
}

fn extract_valid_time(prefix: &[u8], now_secs: u64) -> Option<u64> {
    let mut found = None;
    for pair in prefix.split(|&b| b == b':') {
        if let Some(raw) = pair.strip_prefix(b"time=") {
            let t = parse_pos_u64(raw)?;
            if t.abs_diff(now_secs) > TIME_WINDOW_SECS {
                return None;
            }
            found = Some(t);
        }
    }
    found
}

fn is_valid_key(key: &[u8]) -> bool {
    !key.is_empty() && key.iter().all(u8::is_ascii_lowercase)
}

fn is_valid_value(val: &[u8]) -> bool {
    val.iter().all(|&b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
    })
}

enum PidState {
    Missing,
    Valid(u32),
    Invalid,
}

fn parse_prefix(prefix: &[u8]) -> (Option<u32>, Result<ReportBody, RejectReason>) {
    let mut seen: Vec<&[u8]> = vec![b"mac"];
    let mut first_err: Option<RejectReason> = None;
    let mut pid_state = PidState::Missing;
    let mut argv_raw: Option<&[u8]> = None;
    let mut cwd_raw: Option<&[u8]> = None;
    let mut clear_raw: Option<&[u8]> = None;
    let mut need_raw: Option<&[u8]> = None;

    for pair in prefix.split(|&b| b == b':') {
        let Some(eq) = pair.iter().position(|&b| b == b'=') else {
            first_err.get_or_insert(RejectReason::Malformed);
            continue;
        };
        let key = &pair[..eq];
        let val = &pair[eq + 1..];
        if !is_valid_key(key) || !is_valid_value(val) {
            first_err.get_or_insert(RejectReason::Malformed);
            continue;
        }
        if seen.contains(&key) {
            if key == b"pid" {
                pid_state = PidState::Invalid;
            }
            first_err.get_or_insert(RejectReason::DuplicateKey);
            continue;
        }
        seen.push(key);

        match key {
            b"pid" => match parse_pos_u32(val) {
                Some(p) => pid_state = PidState::Valid(p),
                None => {
                    pid_state = PidState::Invalid;
                    first_err.get_or_insert(RejectReason::BadValue);
                }
            },
            b"time" => {}
            b"argv" => argv_raw = Some(val),
            b"cwd" => cwd_raw = Some(val),
            b"clear" => clear_raw = Some(val),
            b"need" => need_raw = Some(val),
            _ => {}
        }
    }

    let pid = match pid_state {
        PidState::Valid(p) => Some(p),
        PidState::Missing | PidState::Invalid => None,
    };

    if let Some(err) = first_err {
        return (pid, Err(err));
    }
    if pid.is_none() {
        return (None, Err(RejectReason::MissingKey));
    }

    if let Some(need) = need_raw {
        if let Err(err) = validate_need(need) {
            return (pid, Err(err));
        }
    }

    let cwd = match cwd_raw {
        Some(raw) => match parse_cwd(raw) {
            Ok(path) => Some(path),
            Err(err) => return (pid, Err(err)),
        },
        None => None,
    };

    let body = match (argv_raw, clear_raw) {
        (Some(_), Some(_)) => Err(RejectReason::ArgvAndClear),
        (None, None) => Err(RejectReason::MissingKey),
        (None, Some(c)) => {
            if c == b"1" {
                Ok(ReportBody::Clear)
            } else {
                Err(RejectReason::BadValue)
            }
        }
        (Some(a), None) => parse_argv(a).map(|argv| ReportBody::Argv { argv, cwd }),
    };

    (pid, body)
}

fn validate_need(raw: &[u8]) -> Result<(), RejectReason> {
    if raw.is_empty() {
        return Err(RejectReason::BadValue);
    }
    for key in raw.split(|&b| b == b',') {
        if !is_valid_key(key) {
            return Err(RejectReason::BadValue);
        }
        if !KNOWN_KEYS.contains(&key) {
            return Err(RejectReason::NeedUnsupported);
        }
    }
    Ok(())
}

fn parse_cwd(raw: &[u8]) -> Result<PathBuf, RejectReason> {
    let decoded = decode_b64_text(raw)?;
    if !decoded.starts_with('/') {
        return Err(RejectReason::RelativePath);
    }
    Ok(PathBuf::from(decoded))
}

fn parse_argv(raw: &[u8]) -> Result<Vec<String>, RejectReason> {
    let mut argv = Vec::new();
    for elem in raw.split(|&b| b == b',') {
        if argv.len() >= MAX_ARGS {
            return Err(RejectReason::TooManyArgs);
        }
        argv.push(decode_b64_text(elem)?);
    }
    let first = argv.first().map(String::as_str).unwrap_or("");
    if first.is_empty() {
        return Err(RejectReason::BadValue);
    }
    if !first.starts_with('/') {
        if first.contains('/') || first == "." || first == ".." {
            return Err(RejectReason::RelativePath);
        }
        if first.starts_with('-') {
            return Err(RejectReason::BadValue);
        }
    }
    Ok(argv)
}

fn decode_b64_text(raw: &[u8]) -> Result<String, RejectReason> {
    let bytes = decode_b64(raw)?;
    let text = String::from_utf8(bytes).map_err(|_| RejectReason::Utf8)?;
    if text.chars().any(char::is_control) {
        return Err(RejectReason::ControlChar);
    }
    Ok(text)
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_b64(input: &[u8]) -> Result<Vec<u8>, RejectReason> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let has_pad = input.contains(&b'=');
    let data = if has_pad {
        if !input.len().is_multiple_of(4) {
            return Err(RejectReason::Base64);
        }
        let trimmed = match input {
            [rest @ .., b'=', b'='] => rest,
            [rest @ .., b'='] => rest,
            _ => return Err(RejectReason::Base64),
        };
        if trimmed.contains(&b'=') {
            return Err(RejectReason::Base64);
        }
        trimmed
    } else {
        input
    };

    if data.len() % 4 == 1 {
        return Err(RejectReason::Base64);
    }

    let mut out = Vec::with_capacity((data.len() * 3) / 4);
    let (chunks, remainder) = data.as_chunks::<4>();
    for &[c0, c1, c2, c3] in chunks {
        let a = b64_val(c0).ok_or(RejectReason::Base64)?;
        let b = b64_val(c1).ok_or(RejectReason::Base64)?;
        let c = b64_val(c2).ok_or(RejectReason::Base64)?;
        let d = b64_val(c3).ok_or(RejectReason::Base64)?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
    }

    match remainder {
        [] => {}
        [c0, c1] => {
            let a = b64_val(*c0).ok_or(RejectReason::Base64)?;
            let b = b64_val(*c1).ok_or(RejectReason::Base64)?;
            if b & 0x0f != 0 {
                return Err(RejectReason::Base64);
            }
            out.push((a << 2) | (b >> 4));
        }
        [c0, c1, c2] => {
            let a = b64_val(*c0).ok_or(RejectReason::Base64)?;
            let b = b64_val(*c1).ok_or(RejectReason::Base64)?;
            let c = b64_val(*c2).ok_or(RejectReason::Base64)?;
            if c & 0x03 != 0 {
                return Err(RejectReason::Base64);
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => unreachable!(),
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    const SPEC_TOKEN: &str = "dummy-token-replace-me";
    const SPEC_NOW: u64 = 1_795_543_200;

    fn spec_gate() -> ResumeGate {
        ResumeGate::new(ResumeToken::from_test_str(SPEC_TOKEN))
    }

    fn sign(prefix: &str) -> Vec<u8> {
        let mut hasher = Sha256::new();
        hasher.update(prefix.as_bytes());
        hasher.update(b":");
        hasher.update(SPEC_TOKEN.as_bytes());
        let digest = hasher.finalize();
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        format!("{prefix}:mac={hex}").into_bytes()
    }

    #[test]
    fn spec_valid_examples_pass() {
        let mut gate = spec_gate();

        let nvim_argv = b"pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b";
        assert!(gate.feed(nvim_argv, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(74877),
                time: SPEC_NOW,
                body: Ok(ReportBody::Argv {
                    argv: vec![
                        "nvim".to_owned(),
                        "-S".to_owned(),
                        "/home/user/.local/state/nvim/sessions/8f2c1d.vim".to_owned(),
                    ],
                    cwd: None,
                }),
            }]
        );

        let nvim_clear = b"pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93";
        assert!(gate.feed(nvim_clear, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(74877),
                time: SPEC_NOW,
                body: Ok(ReportBody::Clear),
            }]
        );

        let lazygit = b"pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1";
        assert!(gate.feed(lazygit, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(74877),
                time: SPEC_NOW,
                body: Ok(ReportBody::Argv {
                    argv: vec!["lazygit".to_owned()],
                    cwd: Some(PathBuf::from("/home/user/src/project")),
                }),
            }]
        );

        let wrapper = b"pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65";
        assert!(gate.feed(wrapper, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(90412),
                time: SPEC_NOW,
                body: Ok(ReportBody::Argv {
                    argv: vec![
                        "resume-wrap".to_owned(),
                        "ssh".to_owned(),
                        "devbox".to_owned(),
                    ],
                    cwd: None,
                }),
            }]
        );
    }

    #[test]
    fn spec_invalid_examples_ignored_and_rejected() {
        let mut gate = spec_gate();

        let bad_mac = format!(
            "pid=74877:time={SPEC_NOW}:argv=bnZpbQ==:mac={}",
            "0".repeat(64)
        );
        assert!(!gate.feed(bad_mac.as_bytes(), SPEC_NOW));

        let no_mac = format!("pid=74877:time={SPEC_NOW}:argv=bnZpbQ==");
        assert!(!gate.feed(no_mac.as_bytes(), SPEC_NOW));

        let prefix = format!("pid=74877:time={SPEC_NOW}:argv=bnZpbQ==");
        let signed = String::from_utf8(sign(&prefix)).unwrap();
        let (_, mac_hex) = signed.rsplit_once(":mac=").unwrap();
        let mac_first = format!("mac={mac_hex}:{prefix}");
        assert!(!gate.feed(mac_first.as_bytes(), SPEC_NOW));

        let stale_time = sign("pid=74877:time=1000000000:argv=bnZpbQ==");
        assert!(!gate.feed(&stale_time, SPEC_NOW));

        let no_time = sign("pid=74877:argv=bnZpbQ==");
        assert!(!gate.feed(&no_time, SPEC_NOW));

        assert!(gate.take().is_empty());

        let rel_argv0 = sign(&format!("pid=74877:time={SPEC_NOW}:argv=Li9ydW4uc2g="));
        assert!(gate.feed(&rel_argv0, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(74877),
                time: SPEC_NOW,
                body: Err(RejectReason::RelativePath),
            }]
        );

        let argv_and_clear = sign(&format!("pid=74877:time={SPEC_NOW}:argv=bnZpbQ==:clear=1"));
        assert!(gate.feed(&argv_and_clear, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(74877),
                time: SPEC_NOW,
                body: Err(RejectReason::ArgvAndClear),
            }]
        );

        let rel_cwd = sign(&format!(
            "pid=74877:time={SPEC_NOW}:argv=bnZpbQ==:cwd=cHJvamVjdA=="
        ));
        assert!(gate.feed(&rel_cwd, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(74877),
                time: SPEC_NOW,
                body: Err(RejectReason::RelativePath),
            }]
        );

        let need_later = sign(&format!(
            "pid=74877:time={SPEC_NOW}:argv=bnZpbQ==:need=later"
        ));
        assert!(gate.feed(&need_later, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(74877),
                time: SPEC_NOW,
                body: Err(RejectReason::NeedUnsupported),
            }]
        );
    }

    #[test]
    fn ignored_query_mac_position_hex_case_and_skew() {
        let mut gate = spec_gate();

        assert!(!gate.feed(b"?", SPEC_NOW));

        let valid = sign(&format!("pid=74877:time={SPEC_NOW}:clear=1"));
        let valid_str = String::from_utf8(valid).unwrap();
        let (prefix, mac_hex) = valid_str.rsplit_once(":mac=").unwrap();

        let upper_mac = format!("{prefix}:mac={}", mac_hex.to_ascii_uppercase());
        assert!(!gate.feed(upper_mac.as_bytes(), SPEC_NOW));

        let mac_middle = format!("pid=74877:mac={mac_hex}:time={SPEC_NOW}:clear=1");
        assert!(!gate.feed(mac_middle.as_bytes(), SPEC_NOW));

        let past_61 = sign(&format!("pid=74877:time={}:clear=1", SPEC_NOW - 61));
        assert!(!gate.feed(&past_61, SPEC_NOW));

        let future_61 = sign(&format!("pid=74877:time={}:clear=1", SPEC_NOW + 61));
        assert!(!gate.feed(&future_61, SPEC_NOW));

        let overflow_time = sign("pid=74877:time=99999999999999999999999999:clear=1");
        assert!(!gate.feed(&overflow_time, SPEC_NOW));

        assert!(gate.take().is_empty());

        let past_60 = sign(&format!("pid=74877:time={}:clear=1", SPEC_NOW - 60));
        assert!(gate.feed(&past_60, SPEC_NOW));
        let future_60 = sign(&format!("pid=74878:time={}:clear=1", SPEC_NOW + 60));
        assert!(gate.feed(&future_60, SPEC_NOW));
        assert_eq!(gate.take().len(), 2);
    }

    #[test]
    fn rejected_cases_preserve_owner_pid() {
        let mut gate = spec_gate();

        let cases: &[(&str, RejectReason)] = &[
            (
                "pid=10:time=1795543200:argv=bnZpbQ==:clear=1",
                RejectReason::ArgvAndClear,
            ),
            ("pid=10:time=1795543200:argv=", RejectReason::BadValue),
            (
                "pid=10:time=1795543200:argv=,bnZpbQ==",
                RejectReason::BadValue,
            ),
            (
                "pid=10:time=1795543200:argv=Li9ydW4uc2g=",
                RejectReason::RelativePath,
            ),
            (
                "pid=10:time=1795543200:argv=YmluL2Zvbw==",
                RejectReason::RelativePath,
            ),
            (
                "pid=10:time=1795543200:argv=bnZpbQ==:cwd=cHJvamVjdA==",
                RejectReason::RelativePath,
            ),
            (
                "pid=10:time=1795543200:argv=bnZpbQ==:cwd=",
                RejectReason::RelativePath,
            ),
            (
                "pid=10:time=1795543200:argv=LWZvbw==",
                RejectReason::BadValue,
            ),
            (
                "pid=10:time=1795543200:argv=bnZpbQ==:need=later",
                RejectReason::NeedUnsupported,
            ),
            ("pid=10:time=1795543200:argv=bnZpbQ=", RejectReason::Base64),
            ("pid=10:time=1795543200:argv=LVM==", RejectReason::Base64),
            ("pid=10:time=1795543200:argv=bnZpbR==", RejectReason::Base64),
            ("pid=10:time=1795543200:argv=//8=", RejectReason::Utf8),
            (
                "pid=10:time=1795543200:argv=bnZpbQ==,YQpi",
                RejectReason::ControlChar,
            ),
            (
                "pid=10:time=1795543200:argv=bnZpbQ==,woA=",
                RejectReason::ControlChar,
            ),
            ("pid=10:time=1795543200:clear=0", RejectReason::BadValue),
            (
                "pid=10:time=1795543200:argv=bnZpbQ==:argv=bGF6eWdpdA==",
                RejectReason::DuplicateKey,
            ),
            (
                "badpair:pid=10:time=1795543200:clear=1",
                RejectReason::Malformed,
            ),
            ("pid=10:time=1795543200", RejectReason::MissingKey),
        ];

        for &(prefix, expected_reason) in cases {
            let report = sign(prefix);
            assert!(
                gate.feed(&report, SPEC_NOW),
                "prefix should be queued: {prefix}"
            );
            assert_eq!(
                gate.take(),
                vec![VerifiedReport {
                    pid: Some(10),
                    time: SPEC_NOW,
                    body: Err(expected_reason),
                }],
                "unexpected result for {prefix}"
            );
        }

        let missing_pid = sign("time=1795543200:clear=1");
        assert!(gate.feed(&missing_pid, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: None,
                time: SPEC_NOW,
                body: Err(RejectReason::MissingKey),
            }]
        );

        let huge_pid = sign("pid=4294967296:time=1795543200:clear=1");
        assert!(gate.feed(&huge_pid, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: None,
                time: SPEC_NOW,
                body: Err(RejectReason::BadValue),
            }]
        );
    }

    #[test]
    fn valid_variants_unpadded_b64_empty_nonfirst_arg_unknown_key_and_64_args() {
        let mut gate = spec_gate();

        let unpadded_and_empty =
            sign("time=1795543200:future=123:need=pid,argv:pid=42:argv=bnZpbQ,,LVM");
        assert!(gate.feed(&unpadded_and_empty, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(42),
                time: SPEC_NOW,
                body: Ok(ReportBody::Argv {
                    argv: vec!["nvim".to_owned(), String::new(), "-S".to_owned()],
                    cwd: None,
                }),
            }]
        );

        let abs_prog = sign("pid=42:time=1795543200:argv=L3Vzci9iaW4vbnZpbQ==");
        assert!(gate.feed(&abs_prog, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(42),
                time: SPEC_NOW,
                body: Ok(ReportBody::Argv {
                    argv: vec!["/usr/bin/nvim".to_owned()],
                    cwd: None,
                }),
            }]
        );

        let args_64 = vec!["YQ=="; 64].join(",");
        let ok_64 = sign(&format!("pid=42:time={SPEC_NOW}:argv={args_64}"));
        assert!(gate.feed(&ok_64, SPEC_NOW));
        let taken = gate.take();
        assert_eq!(taken.len(), 1);
        assert_eq!(
            taken[0].body,
            Ok(ReportBody::Argv {
                argv: vec!["a".to_owned(); 64],
                cwd: None,
            })
        );

        let args_65 = vec!["YQ=="; 65].join(",");
        let err_65 = sign(&format!("pid=42:time={SPEC_NOW}:argv={args_65}"));
        assert!(gate.feed(&err_65, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(42),
                time: SPEC_NOW,
                body: Err(RejectReason::TooManyArgs),
            }]
        );
    }

    #[test]
    fn coalescing_keeps_newest_per_pid_up_to_16() {
        let mut gate = spec_gate();

        let first = sign(&format!("pid=100:time={SPEC_NOW}:argv=bnZpbQ=="));
        let second = sign(&format!("pid=100:time={}:clear=1", SPEC_NOW + 1));
        assert!(gate.feed(&first, SPEC_NOW));
        assert!(gate.feed(&second, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(100),
                time: SPEC_NOW + 1,
                body: Ok(ReportBody::Clear),
            }]
        );
        assert!(gate.take().is_empty());

        for pid in 1..=20u32 {
            let msg = sign(&format!("pid={pid}:time={SPEC_NOW}:clear=1"));
            assert!(gate.feed(&msg, SPEC_NOW));
        }
        let taken = gate.take();
        let pids: Vec<Option<u32>> = taken.iter().map(|r| r.pid).collect();
        assert_eq!(pids.len(), 16);
        assert_eq!(pids, (5..=20u32).map(Some).collect::<Vec<_>>());
    }

    #[test]
    fn coalescing_keeps_latest_time_per_pid() {
        let mut gate = spec_gate();

        let newer = sign(&format!("pid=7:time={}:argv=bGF6eWdpdA==", SPEC_NOW + 5));
        let earlier = sign(&format!("pid=7:time={SPEC_NOW}:argv=bnZpbQ=="));
        assert!(gate.feed(&newer, SPEC_NOW));
        assert!(gate.feed(&earlier, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(7),
                time: SPEC_NOW + 5,
                body: Ok(ReportBody::Argv {
                    argv: vec!["lazygit".to_owned()],
                    cwd: None,
                }),
            }]
        );

        let tie_second = sign(&format!("pid=7:time={}:argv=bnZpbQ==", SPEC_NOW + 5));
        assert!(gate.feed(&newer, SPEC_NOW));
        assert!(gate.feed(&tie_second, SPEC_NOW));
        assert_eq!(
            gate.take(),
            vec![VerifiedReport {
                pid: Some(7),
                time: SPEC_NOW + 5,
                body: Ok(ReportBody::Argv {
                    argv: vec!["nvim".to_owned()],
                    cwd: None,
                }),
            }]
        );
    }

    #[test]
    fn token_alphabet_length_uniqueness_and_redacted_debug() {
        let t1 = ResumeToken::generate();
        let t2 = ResumeToken::generate();

        for token in [&t1, &t2] {
            let val = token.env_value();
            assert_eq!(val.len(), 32);
            assert!(val
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
            let dbg = format!("{token:?}");
            assert!(!dbg.contains(val), "Debug leaked token: {dbg}");
        }
        assert_ne!(t1.env_value(), t2.env_value());
    }
}
