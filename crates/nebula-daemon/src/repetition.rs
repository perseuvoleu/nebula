use nebula_core::AgentId;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const ERROR_THRESHOLD: usize = 3;
pub const SUCCESS_THRESHOLD: usize = 10;
pub const MAX_RESULT_BYTES: usize = 64 * 1024;

pub type Digest = [u8; 32];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreakState {
    pub latest_result_digest: Digest,
    pub is_error: bool,
    pub count: usize,
    pub notified: bool,
    pub tool_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepetitionAlert {
    pub tool_name: String,
    pub count: usize,
    pub is_error: bool,
}

impl RepetitionAlert {
    pub fn outcome_label(&self) -> &'static str {
        if self.is_error {
            "failed"
        } else {
            "succeeded"
        }
    }
}

#[derive(Clone, Debug)]
struct InFlightOp {
    tool_name: String,
    op_digest: Digest,
}

struct BoundedHasher<'a> {
    hasher: &'a mut Sha256,
    remaining: usize,
}

impl<'a> BoundedHasher<'a> {
    fn new(hasher: &'a mut Sha256, limit: usize) -> Self {
        Self {
            hasher,
            remaining: limit,
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        if self.remaining == 0 {
            return;
        }
        let n = bytes.len().min(self.remaining);
        self.hasher.update(&bytes[..n]);
        self.remaining -= n;
    }

    fn exhausted(&self) -> bool {
        self.remaining == 0
    }
}

fn hash_canonical_json(value: &Value, sink: &mut impl FnMut(&[u8])) {
    match value {
        Value::Null => sink(b"null"),
        Value::Bool(true) => sink(b"true"),
        Value::Bool(false) => sink(b"false"),
        Value::Number(n) => sink(n.to_string().as_bytes()),
        Value::String(s) => {
            let escaped = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
            sink(escaped.as_bytes());
        }
        Value::Array(items) => {
            sink(b"[");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    sink(b",");
                }
                hash_canonical_json(item, sink);
            }
            sink(b"]");
        }
        Value::Object(map) => {
            // Sort explicitly so canonicalization does not depend on serde_json's map feature flags.
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
            sink(b"{");
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    sink(b",");
                }
                let escaped = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string());
                sink(escaped.as_bytes());
                sink(b":");
                hash_canonical_json(v, sink);
            }
            sink(b"}");
        }
    }
}

pub fn op_digest(tool_name: &str, args: &Value) -> Digest {
    let mut hasher = Sha256::new();
    hasher.update((tool_name.len() as u64).to_le_bytes());
    hasher.update(tool_name.as_bytes());
    hasher.update(b"\0");
    hash_canonical_json(args, &mut |bytes| hasher.update(bytes));
    hasher.finalize().into()
}

pub fn result_digest(is_error: bool, result: &Value) -> Digest {
    let mut hasher = Sha256::new();
    hasher.update([u8::from(is_error)]);
    let mut bounded = BoundedHasher::new(&mut hasher, MAX_RESULT_BYTES);
    match result {
        Value::Null => {}
        Value::String(s) => bounded.update(s.as_bytes()),
        other => hash_canonical_json(other, &mut |bytes| {
            if !bounded.exhausted() {
                bounded.update(bytes);
            }
        }),
    }
    hasher.finalize().into()
}

pub fn claude_transcript_path(cwd: &Path, claude_session_id: &str) -> Option<PathBuf> {
    if claude_session_id.is_empty() {
        return None;
    }
    let base = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")))?;
    let slug: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    Some(
        base.join("projects")
            .join(slug)
            .join(format!("{claude_session_id}.jsonl")),
    )
}

pub fn format_wake_message(
    agent_name: &str,
    agent_id: &AgentId,
    alert: &RepetitionAlert,
) -> String {
    format!(
        "[nebula] possible repetition in \"{agent_name}\": tool \"{}\" repeated {}x ({}) — nebula agent read {}",
        alert.tool_name,
        alert.count,
        alert.outcome_label(),
        agent_id,
    )
}

#[derive(Default, Debug)]
pub struct SessionTracker {
    transcript_path: Option<PathBuf>,
    offset: u64,
    in_flight: HashMap<String, InFlightOp>,
    streaks: HashMap<Digest, StreakState>,
}

impl SessionTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn streaks(&self) -> &HashMap<Digest, StreakState> {
        &self.streaks
    }

    pub fn record_completion(
        &mut self,
        tool_name: String,
        op: Digest,
        result: Digest,
        is_error: bool,
    ) -> Option<RepetitionAlert> {
        let entry = self.streaks.entry(op).or_insert_with(|| StreakState {
            latest_result_digest: result,
            is_error,
            count: 0,
            notified: false,
            tool_name: tool_name.clone(),
        });
        if entry.count > 0 && entry.latest_result_digest == result && entry.is_error == is_error {
            entry.count += 1;
        } else {
            entry.latest_result_digest = result;
            entry.is_error = is_error;
            entry.count = 1;
            entry.notified = false;
            entry.tool_name = tool_name;
        }
        let threshold = if entry.is_error {
            ERROR_THRESHOLD
        } else {
            SUCCESS_THRESHOLD
        };
        if !entry.notified && entry.count >= threshold {
            entry.notified = true;
            return Some(RepetitionAlert {
                tool_name: entry.tool_name.clone(),
                count: entry.count,
                is_error: entry.is_error,
            });
        }
        None
    }

    pub fn ingest_line(&mut self, line: &str) -> Vec<RepetitionAlert> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            return Vec::new();
        };
        let Some(blocks) = value.pointer("/message/content").and_then(Value::as_array) else {
            return Vec::new();
        };

        let mut alerts = Vec::new();
        for block in blocks {
            let Some(block_type) = block.get("type").and_then(Value::as_str) else {
                continue;
            };
            match block_type {
                "tool_use" => {
                    let Some(id) = block.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(name) = block.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let input = block.get("input").unwrap_or(&Value::Null);
                    let digest = op_digest(name, input);
                    self.in_flight.insert(
                        id.to_string(),
                        InFlightOp {
                            tool_name: name.to_string(),
                            op_digest: digest,
                        },
                    );
                }
                "tool_result" => {
                    let Some(tool_use_id) = block.get("tool_use_id").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(op) = self.in_flight.remove(tool_use_id) else {
                        continue;
                    };
                    let is_error = block
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let content = block.get("content").unwrap_or(&Value::Null);
                    let res_digest = result_digest(is_error, content);
                    if let Some(alert) =
                        self.record_completion(op.tool_name, op.op_digest, res_digest, is_error)
                    {
                        alerts.push(alert);
                    }
                }
                _ => {}
            }
        }
        alerts
    }

    pub fn poll_file(&mut self, path: &Path) -> Vec<RepetitionAlert> {
        if self.transcript_path.as_deref() != Some(path) {
            self.transcript_path = Some(path.to_path_buf());
            self.offset = 0;
            self.in_flight.clear();
        }
        let Ok(mut file) = File::open(path) else {
            return Vec::new();
        };
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            return Vec::new();
        };
        if len < self.offset {
            // Transcript was truncated or replaced; restart from the beginning without stale pairings.
            self.offset = 0;
            self.in_flight.clear();
        }
        if len == self.offset {
            return Vec::new();
        }
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::with_capacity((len - self.offset) as usize);
        if file.read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        // Only consume complete newline-terminated lines so a half-written JSONL record is retried on the next tick.
        let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
            return Vec::new();
        };
        self.offset += (last_nl + 1) as u64;
        let complete = String::from_utf8_lossy(&buf[..=last_nl]);
        let mut alerts = Vec::new();
        for line in complete.lines() {
            alerts.extend(self.ingest_line(line));
        }
        alerts
    }
}

#[derive(Default, Debug)]
pub struct RepetitionDetector {
    sessions: HashMap<AgentId, SessionTracker>,
}

impl RepetitionDetector {
    pub fn poll_session(&mut self, agent_id: &AgentId, path: &Path) -> Vec<RepetitionAlert> {
        self.sessions
            .entry(agent_id.clone())
            .or_default()
            .poll_file(path)
    }

    pub fn retain_sessions(&mut self, active: &HashSet<AgentId>) {
        self.sessions.retain(|id, _| active.contains(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn tool_use_line(id: &str, name: &str, input: Value) -> String {
        json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [{"type": "tool_use", "id": id, "name": name, "input": input}]
            }
        })
        .to_string()
    }

    fn tool_result_line(tool_use_id: &str, content: Value, is_error: bool) -> String {
        json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": content,
                    "is_error": is_error
                }]
            }
        })
        .to_string()
    }

    #[test]
    fn canonical_json_sorts_nested_object_keys() {
        let a = json!({"z": 1, "a": {"d": true, "b": [1, 2], "c": null}});
        let b = json!({"a": {"c": null, "b": [1, 2], "d": true}, "z": 1});
        assert_eq!(op_digest("Bash", &a), op_digest("Bash", &b));

        let reordered_array = json!({"a": {"c": null, "b": [2, 1], "d": true}, "z": 1});
        assert_ne!(op_digest("Bash", &a), op_digest("Bash", &reordered_array));
        assert_ne!(op_digest("Read", &a), op_digest("Bash", &a));
    }

    #[test]
    fn three_identical_failures_trigger_once_and_fourth_does_not_retrigger() {
        let mut tracker = SessionTracker::new();
        let op = op_digest("Bash", &json!({"command": "cargo test"}));
        let res = result_digest(true, &json!("exit code 1"));

        assert_eq!(
            tracker.record_completion("Bash".into(), op, res, true),
            None
        );
        assert_eq!(
            tracker.record_completion("Bash".into(), op, res, true),
            None
        );
        assert_eq!(
            tracker.record_completion("Bash".into(), op, res, true),
            Some(RepetitionAlert {
                tool_name: "Bash".into(),
                count: 3,
                is_error: true,
            })
        );
        assert_eq!(
            tracker.record_completion("Bash".into(), op, res, true),
            None
        );
        assert_eq!(tracker.streaks()[&op].count, 4);
    }

    #[test]
    fn interleaved_failures_do_not_reset_streak() {
        let mut tracker = SessionTracker::new();
        let op_a = op_digest("Bash", &json!({"command": "cmd_a"}));
        let res_a = result_digest(true, &json!("err_a"));
        let op_b = op_digest("Read", &json!({"path": "foo.rs"}));
        let res_b = result_digest(false, &json!("contents"));

        assert_eq!(
            tracker.record_completion("Bash".into(), op_a, res_a, true),
            None
        );
        assert_eq!(
            tracker.record_completion("Read".into(), op_b, res_b, false),
            None
        );
        assert_eq!(
            tracker.record_completion("Bash".into(), op_a, res_a, true),
            None
        );
        assert_eq!(
            tracker.record_completion("Read".into(), op_b, res_b, false),
            None
        );
        assert_eq!(
            tracker.record_completion("Bash".into(), op_a, res_a, true),
            Some(RepetitionAlert {
                tool_name: "Bash".into(),
                count: 3,
                is_error: true,
            })
        );
    }

    #[test]
    fn changed_result_resets_streak_and_allows_new_alert() {
        let mut tracker = SessionTracker::new();
        let op = op_digest("Bash", &json!({"command": "cargo test"}));
        let err_1 = result_digest(true, &json!("error 1"));
        let err_2 = result_digest(true, &json!("error 2"));

        assert_eq!(
            tracker.record_completion("Bash".into(), op, err_1, true),
            None
        );
        assert_eq!(
            tracker.record_completion("Bash".into(), op, err_1, true),
            None
        );
        // Different result resets streak to 1 instead of triggering at 3.
        assert_eq!(
            tracker.record_completion("Bash".into(), op, err_2, true),
            None
        );
        assert_eq!(tracker.streaks()[&op].count, 1);

        assert_eq!(
            tracker.record_completion("Bash".into(), op, err_2, true),
            None
        );
        assert_eq!(
            tracker.record_completion("Bash".into(), op, err_2, true),
            Some(RepetitionAlert {
                tool_name: "Bash".into(),
                count: 3,
                is_error: true,
            })
        );
    }

    #[test]
    fn successful_calls_trigger_at_ten_not_three() {
        let mut tracker = SessionTracker::new();
        let op = op_digest("Read", &json!({"path": "status.txt"}));
        let ok = result_digest(false, &json!("pending"));

        for i in 1..10 {
            assert_eq!(
                tracker.record_completion("Read".into(), op, ok, false),
                None,
                "should not trigger at count {i}"
            );
        }
        assert_eq!(
            tracker.record_completion("Read".into(), op, ok, false),
            Some(RepetitionAlert {
                tool_name: "Read".into(),
                count: 10,
                is_error: false,
            })
        );
        assert_eq!(
            tracker.record_completion("Read".into(), op, ok, false),
            None
        );
    }

    #[test]
    fn incremental_jsonl_reading_advances_cursor_without_recounting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut tracker = SessionTracker::new();

        {
            let mut f = File::create(&path).unwrap();
            writeln!(f, "not valid json").unwrap();
            writeln!(f, r#"{{"type":"system","note":"ignored"}}"#).unwrap();
            writeln!(f, "{}", tool_use_line("t1", "Bash", json!({"cmd": "make"}))).unwrap();
            writeln!(f, "{}", tool_result_line("t1", json!("failed"), true)).unwrap();
            writeln!(f, "{}", tool_use_line("t2", "Bash", json!({"cmd": "make"}))).unwrap();
            writeln!(f, "{}", tool_result_line("t2", json!("failed"), true)).unwrap();
            // Trailing partial line without newline must not advance past it.
            write!(f, "{}", tool_use_line("t3", "Bash", json!({"cmd": "make"}))).unwrap();
        }

        assert!(tracker.poll_file(&path).is_empty());
        let cursor_after_first = tracker.offset();
        assert!(cursor_after_first > 0);

        // Polling again with no new data must not recount the first two failures.
        assert!(tracker.poll_file(&path).is_empty());
        assert_eq!(tracker.offset(), cursor_after_first);

        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(f).unwrap();
            writeln!(f, "{}", tool_result_line("t3", json!("failed"), true)).unwrap();
        }

        let alerts = tracker.poll_file(&path);
        assert_eq!(
            alerts,
            vec![RepetitionAlert {
                tool_name: "Bash".into(),
                count: 3,
                is_error: true,
            }]
        );
        assert!(tracker.offset() > cursor_after_first);
        assert!(tracker.poll_file(&path).is_empty());
    }

    #[test]
    fn result_digest_bounds_to_64kb_and_distinguishes_error_flag() {
        let prefix = "x".repeat(MAX_RESULT_BYTES);
        let a = format!("{prefix}tail-a");
        let b = format!("{prefix}tail-b");
        assert_eq!(
            result_digest(false, &json!(a)),
            result_digest(false, &json!(b)),
            "bytes past 64KB must not change the result digest"
        );
        assert_ne!(
            result_digest(false, &json!(a)),
            result_digest(true, &json!(a)),
            "error flag must change the result digest"
        );
    }
}
