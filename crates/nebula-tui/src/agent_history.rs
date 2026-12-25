//! `nebula agent history`: a session's conversation read from the agent CLI's own
//! transcript on this machine — user prompts, assistant prose and tool calls,
//! never thinking, reasoning or text the harness injects. Needs no PTY, so it
//! works for archived and reaped sessions. Transcripts are streamed line by
//! line, keeping only the fields each item needs.

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};

pub const DEFAULT_LIMIT: usize = 50;
pub const MAX_LIMIT: usize = 500;
const OUTPUT_LINES: usize = 20;
const OUTPUT_CHARS: usize = 4000;
const ARGS_CHARS: usize = 200;
/// How far a forked Codex rollout's parents are followed.
const MAX_FORKS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Done,
    Failed,
    /// No result, and the transcript went on past the call: it was cut off.
    Interrupted,
}

impl ToolStatus {
    fn as_str(self) -> &'static str {
        match self {
            ToolStatus::Running => "running",
            ToolStatus::Done => "done",
            ToolStatus::Failed => "failed",
            ToolStatus::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Text {
        id: String,
        role: Role,
        text: String,
        at: Option<String>,
    },
    Tool {
        id: String,
        name: String,
        args: String,
        status: ToolStatus,
        output: String,
        truncated: bool,
        at: Option<String>,
    },
}

impl Item {
    fn id(&self) -> &str {
        match self {
            Item::Text { id, .. } | Item::Tool { id, .. } => id,
        }
    }

    fn set_id(&mut self, next: String) {
        match self {
            Item::Text { id, .. } | Item::Tool { id, .. } => *id = next,
        }
    }

    fn running(&self) -> bool {
        matches!(
            self,
            Item::Tool {
                status: ToolStatus::Running,
                ..
            }
        )
    }

    fn to_json(&self) -> Value {
        match self {
            Item::Text { id, role, text, at } => {
                json!({"id": id, "role": role.as_str(), "text": text, "at": at})
            }
            Item::Tool {
                id,
                name,
                args,
                status,
                output,
                truncated,
                at,
            } => json!({
                "id": id, "role": "tool", "name": name, "args": args,
                "status": status.as_str(),
                "output": output, "truncated": truncated, "at": at,
            }),
        }
    }
}

#[derive(Debug, Default)]
pub struct History {
    pub items: Vec<Item>,
    /// The last turn has not ended: a prompt with no reply yet, a tool call
    /// with no result at the tail, or (Codex) a started task with no completion.
    pub in_progress: bool,
    /// A forked Codex rollout whose parent is not on this machine: the
    /// history starts at the fork.
    pub missing_parent: Option<String>,
}

/// Where each agent CLI keeps its transcripts; the env overrides they honour.
#[derive(Debug, Clone)]
pub struct Homes {
    pub claude: PathBuf,
    pub codex: PathBuf,
    pub pi: PathBuf,
}

impl Homes {
    pub fn from_env() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let var = |k: &str| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        Self {
            claude: var("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude")),
            codex: var("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            pi: var("PI_CODING_AGENT_DIR").unwrap_or_else(|| home.join(".pi/agent")),
        }
    }
}

/// The session as the daemon knows it.
pub struct Session<'a> {
    pub kind: &'a str,
    pub session_id: Option<&'a str>,
    pub cwd: &'a Path,
    /// Epoch ms the nebula row was created (its ULID time); finds a Codex
    /// rollout for rows whose native id was never captured.
    pub created_ms: Option<u64>,
    /// Native ids other rows own, which the Codex fallback must not take.
    pub claimed: &'a HashSet<String>,
    /// Creation times of other hook-less Codex rows in the same checkout: a
    /// rollout one of them could also claim is never assigned.
    pub rivals: &'a [u64],
}

pub fn load(homes: &Homes, s: &Session) -> Result<History> {
    let id = s.session_id.map(safe_id).transpose()?;
    match s.kind {
        "claude" => {
            let id = id.context("this Claude session has no stored session id yet")?;
            claude_history(&claude_file(&homes.claude, s.cwd, id)?)
        }
        "codex" => {
            let file = match id {
                Some(id) => codex_file(&homes.codex, id)?,
                None => codex_file_by_start(&homes.codex, s)?,
            };
            codex_history(&homes.codex, &file)
        }
        "pi" => {
            let id = id.context("this Pi session has no stored session id yet")?;
            pi_history(&pi_file(&homes.pi, s.cwd, id)?)
        }
        other => bail!("history is not available for {other} sessions (claude, codex and pi only)"),
    }
}

/// A native session id becomes part of a file name, so it must be one plain
/// path segment.
fn safe_id(id: &str) -> Result<&str> {
    if id.is_empty() || id == "." || id.contains("..") || id.contains(['/', '\\', '\0']) {
        bail!("session id {id:?} is not a single file name");
    }
    Ok(id)
}

/// One page: up to `limit` items after the item whose id is `after`. The
/// returned cursor never passes a running tool call, so the next page
/// repeats it with its final status (clients replace items by id). Only the
/// trailing block of tool calls can be running (see `Builder::finish`), so a
/// page that reaches one takes that whole block and ends the history: a page
/// with `has_more` always moves the cursor.
pub fn page(h: &History, after: Option<&str>, limit: usize) -> Result<Value> {
    let start = match after {
        None => 0,
        Some(c) => {
            h.items.iter().position(|i| i.id() == c).with_context(|| {
                format!("unknown history cursor {c:?}; start again without --after")
            })? + 1
        }
    };
    let limit = limit.clamp(1, MAX_LIMIT);
    let mut end = (start + limit).min(h.items.len());
    let running = h.items[start..end].iter().position(Item::running);
    if running.is_some() {
        end = h.items.len();
    }
    let items = &h.items[start..end];
    let cursor = match running.unwrap_or(items.len()) {
        0 => after.map(str::to_string),
        n => Some(items[n - 1].id().to_string()),
    };
    let mut page = json!({
        "messages": items.iter().map(Item::to_json).collect::<Vec<_>>(),
        "cursor": cursor,
        "has_more": running.is_none() && end < h.items.len(),
        "in_progress": h.in_progress,
    });
    if let Some(parent) = &h.missing_parent {
        page["missing_fork_parent"] = json!(parent);
    }
    Ok(page)
}

/// Milliseconds in a ULID's 48-bit time prefix.
pub fn ulid_ms(id: &str) -> Option<u64> {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    id.get(..10)?.bytes().try_fold(0u64, |acc, c| {
        let d = ALPHABET.iter().position(|&a| a == c.to_ascii_uppercase())?;
        Some(acc * 32 + d as u64)
    })
}

/// Each line of a JSONL file parsed as `T`, one at a time; lines that do
/// not parse are skipped.
fn records<T: DeserializeOwned>(path: &Path) -> Result<impl Iterator<Item = T>> {
    let f = std::fs::File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(std::io::BufReader::new(f)
        .lines()
        .map_while(|l| l.ok())
        .filter_map(|l| serde_json::from_str::<T>(&l).ok()))
}

fn ts(v: &Value) -> Option<String> {
    v.get("timestamp")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// One line of at most ARGS_CHARS: the field a person recognises a call by
/// (a command, a path, a query), else the compact JSON.
fn summarize_args(input: &Value) -> String {
    const KEYS: [&str; 12] = [
        "command",
        "cmd",
        "file_path",
        "path",
        "pattern",
        "url",
        "query",
        "skill",
        "description",
        "prompt",
        "code",
        "name",
    ];
    let text = match input {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(v @ Value::Object(_)) => return summarize_args(&v),
            _ => s.clone(),
        },
        Value::Object(m) => KEYS
            .iter()
            .find_map(|k| match m.get(*k) {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Array(a)) => Some(
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                _ => None,
            })
            .unwrap_or_else(|| input.to_string()),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match one.char_indices().nth(ARGS_CHARS) {
        Some((at, _)) => format!("{}…", &one[..at]),
        None => one,
    }
}

/// The head of a tool's output, at most OUTPUT_LINES lines and OUTPUT_CHARS
/// chars, and whether anything was cut.
fn clip_output(text: &str) -> (String, bool) {
    let mut out = String::new();
    let mut room = OUTPUT_CHARS;
    for (n, line) in text.lines().enumerate() {
        if n == OUTPUT_LINES {
            return (out, true);
        }
        if n > 0 {
            if room == 0 {
                return (out, true);
            }
            out.push('\n');
            room -= 1;
        }
        match line.char_indices().nth(room) {
            Some((at, _)) => {
                out.push_str(&line[..at]);
                return (out, true);
            }
            None => {
                out.push_str(line);
                room -= line.chars().count();
            }
        }
    }
    (out, false)
}

/// Text of a content field that is a string or a list of text-bearing blocks.
fn block_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Items in transcript order, with each tool call indexed by id until its
/// result arrives.
#[derive(Default)]
struct Builder {
    items: Vec<Item>,
    calls: HashMap<String, usize>,
}

impl Builder {
    /// Adds prose unless it is blank; says whether it did.
    fn text(&mut self, id: String, role: Role, text: &str, at: Option<String>) -> bool {
        if text.trim().is_empty() {
            return false;
        }
        self.items.push(Item::Text {
            id,
            role,
            text: text.to_string(),
            at,
        });
        true
    }

    fn call(&mut self, id: &str, name: &str, args: String, at: Option<String>) {
        self.calls.insert(id.to_string(), self.items.len());
        self.items.push(Item::Tool {
            id: id.to_string(),
            name: name.to_string(),
            args,
            status: ToolStatus::Running,
            output: String::new(),
            truncated: false,
            at,
        });
    }

    /// Settles a call with its clipped output; results for calls never seen
    /// are dropped.
    fn result(&mut self, id: &str, failed: bool, clipped: (String, bool)) {
        if let Some(Item::Tool {
            status,
            output,
            truncated,
            ..
        }) = self.calls.get(id).and_then(|&i| self.items.get_mut(i))
        {
            *status = if failed {
                ToolStatus::Failed
            } else {
                ToolStatus::Done
            };
            (*output, *truncated) = clipped;
        }
    }

    /// A call with no result is still running only when nothing but other
    /// calls (its parallel siblings) follows it, and the turn is not known
    /// to have ended; any other unanswered call was cut off.
    fn finish(mut self, turn_open: Option<bool>) -> History {
        // Codex reuses a call_id for the AgentMessage a question tool emits;
        // the cursor and clients key items by id, so later copies get a suffix.
        let mut emitted = std::collections::HashSet::<String>::new();
        for item in &mut self.items {
            let id = item.id().to_string();
            let mut unique = id.clone();
            let mut n = 1;
            while emitted.contains(&unique) {
                n += 1;
                unique = format!("{id}#{n}");
            }
            if unique != id {
                item.set_id(unique.clone());
            }
            emitted.insert(unique);
        }
        let cut_before = match turn_open {
            Some(false) => self.items.len(),
            _ => self
                .items
                .iter()
                .rposition(|i| matches!(i, Item::Text { .. }))
                .unwrap_or(0),
        };
        for item in &mut self.items[..cut_before] {
            if let Item::Tool { status, .. } = item {
                if *status == ToolStatus::Running {
                    *status = ToolStatus::Interrupted;
                }
            }
        }
        let in_progress = turn_open.unwrap_or_else(|| {
            self.items.iter().any(Item::running)
                || matches!(
                    self.items.last(),
                    Some(Item::Text {
                        role: Role::User,
                        ..
                    })
                )
        });
        History {
            items: self.items,
            in_progress,
            missing_parent: None,
        }
    }
}

/// Claude Code's directory slug for a session cwd: the absolute path with
/// every non-alphanumeric character flattened to `-` (verified against
/// `~/.claude/projects/`, where `/` and `.` both arrive as `-`).
fn slug(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn claude_file(home: &Path, cwd: &Path, id: &str) -> Result<PathBuf> {
    let projects = home.join("projects");
    let name = format!("{id}.jsonl");
    let real = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for dir in [&real, &cwd.to_path_buf()] {
        let file = projects.join(slug(dir)).join(&name);
        if file.is_file() {
            return Ok(file);
        }
    }
    // The session may have moved checkouts since it started.
    if let Ok(dirs) = std::fs::read_dir(&projects) {
        for d in dirs.flatten() {
            let file = d.path().join(&name);
            if file.is_file() {
                return Ok(file);
            }
        }
    }
    bail!("no Claude transcript {name} under {}", projects.display())
}

/// Text Claude Code writes as a user turn that the user did not type.
fn claude_injected(text: &str) -> bool {
    let t = text.trim_start();
    [
        "<local-command-",
        "<command-name>",
        "<command-message>",
        "<task-notification>",
        "<system-reminder>",
        "<user-prompt-submit-hook>",
        "Caveat: The messages below",
        "[Request interrupted",
    ]
    .iter()
    .any(|p| t.starts_with(p))
}

pub fn claude_history(path: &Path) -> Result<History> {
    let mut out = Builder::default();
    let mut seen = HashSet::new();
    for mut e in records::<Value>(path)? {
        let kind = e.get("type").and_then(Value::as_str).unwrap_or("");
        if !matches!(kind, "user" | "assistant")
            || [
                "isMeta",
                "isSidechain",
                "isCompactSummary",
                "isVisibleInTranscriptOnly",
            ]
            .iter()
            .any(|k| e.get(*k).and_then(Value::as_bool) == Some(true))
        {
            continue;
        }
        let is_user = kind == "user";
        let Some(uuid) = e.get("uuid").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        // A resumed session copies earlier entries; keep each once.
        if !seen.insert(uuid.clone()) {
            continue;
        }
        let at = ts(&e);
        let message = e.get_mut("message").map(Value::take).unwrap_or_default();
        let content = message.get("content").unwrap_or(&Value::Null);
        if is_user {
            let mut prompt = Vec::new();
            let mut answers_tool = false;
            match content {
                Value::String(s) => prompt.push(s.as_str()),
                Value::Array(blocks) => {
                    for b in blocks {
                        match b.get("type").and_then(Value::as_str) {
                            Some("text") => prompt.extend(b.get("text").and_then(Value::as_str)),
                            Some("tool_result") => {
                                answers_tool = true;
                                let id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                                let failed =
                                    b.get("is_error").and_then(Value::as_bool) == Some(true);
                                let text = block_text(b.get("content").unwrap_or(&Value::Null));
                                out.result(id, failed, clip_output(&text));
                            }
                            _ => {}
                        }
                    }
                }
                _ => continue,
            }
            let text = prompt.join("\n");
            if !answers_tool && !claude_injected(&text) {
                out.text(uuid, Role::User, &text, at);
            }
            continue;
        }
        if message.get("model").and_then(Value::as_str) == Some("<synthetic>") {
            continue;
        }
        let Value::Array(blocks) = content else {
            continue;
        };
        for (n, b) in blocks.iter().enumerate() {
            match b.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let id = if n == 0 {
                        uuid.clone()
                    } else {
                        format!("{uuid}:{n}")
                    };
                    let text = b.get("text").and_then(Value::as_str).unwrap_or("");
                    out.text(id, Role::Assistant, text, at.clone());
                }
                Some("tool_use") => {
                    let Some(id) = b.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                    let args = summarize_args(b.get("input").unwrap_or(&Value::Null));
                    out.call(id, name, args, at.clone());
                }
                _ => {}
            }
        }
    }
    Ok(out.finish(None))
}

fn walk_jsonl(dir: &Path, suffix: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk_jsonl(&p, suffix, out);
        } else if p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(suffix))
        {
            out.push(p);
        }
    }
}

fn codex_rollouts(home: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for sub in ["sessions", "archived_sessions"] {
        walk_jsonl(&home.join(sub), suffix, &mut out);
    }
    out.sort();
    out
}

fn codex_file(home: &Path, id: &str) -> Result<PathBuf> {
    codex_rollouts(home, &format!("-{id}.jsonl"))
        .into_iter()
        .next()
        .with_context(|| {
            format!(
                "no Codex rollout for session {id} under {}",
                home.join("sessions").display()
            )
        })
}

fn codex_meta(path: &Path) -> Option<Value> {
    let first = records::<Value>(path).ok()?.next()?;
    (first.get("type")?.as_str()? == "session_meta").then(|| first["payload"].clone())
}

/// Milliseconds in a UUIDv7's time prefix (Codex thread ids are v7).
fn uuid7_ms(id: &str) -> Option<u64> {
    let hex: String = id.chars().filter(|c| *c != '-').take(12).collect();
    u64::from_str_radix(&hex, 16).ok()
}

/// Rows from before nebula captured Codex ids: the one unclaimed, unforked
/// `codex` TUI rollout in this checkout that started within two minutes of
/// the row's creation. The TUI is told apart by `originator`, not `source`:
/// launched through the shared app-server, as nebula did then, it records
/// `source: "vscode"` like the VS Code extension ("Codex Desktop") does. Two such rollouts, or another hook-less row that could
/// claim the same one, is an error rather than a guess.
fn codex_file_by_start(home: &Path, s: &Session) -> Result<PathBuf> {
    let created = s
        .created_ms
        .context("this Codex session has no stored session id")?;
    let near = |row: u64, start: u64| start + 2_000 >= row && start <= row + 120_000;
    let cwd = canonical(s.cwd);
    let found: Vec<(String, u64, PathBuf)> = codex_rollouts(home, ".jsonl")
        .into_iter()
        .filter_map(|p| {
            let stem = p.file_stem()?.to_str()?;
            let id = stem.get(stem.len().checked_sub(36)?..)?.to_string();
            let start = uuid7_ms(&id)?;
            (near(created, start) && !s.claimed.contains(&id)).then_some((id, start, p))
        })
        .filter(|(_, _, p)| {
            codex_meta(p).is_some_and(|m| {
                m.get("originator").and_then(Value::as_str) == Some("codex-tui")
                    && m.get("forked_from_id").is_none()
                    && m.get("cwd")
                        .and_then(Value::as_str)
                        .is_some_and(|c| canonical(Path::new(c)) == cwd)
            })
        })
        .collect();
    let [(id, start, file)] = <[_; 1]>::try_from(found).map_err(|found| {
        if found.is_empty() {
            anyhow::anyhow!("this Codex session has no stored session id, and no rollout in its checkout started with it")
        } else {
            let ids: Vec<&str> = found.iter().map(|(id, ..)| id.as_str()).collect();
            anyhow::anyhow!(
                "this Codex session has no stored session id, and rollouts {} all started with it in its checkout; not guessing",
                ids.join(", ")
            )
        }
    })?;
    if s.rivals.iter().any(|&row| near(row, start)) {
        bail!("this Codex session has no stored session id, and rollout {id} could belong to another session started beside it; not guessing");
    }
    Ok(file)
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// The rollouts to read, parents first, each with the ordinal it stops
/// before; and the parent id when a parent is not on this machine.
fn codex_chain(home: &Path, path: &Path) -> (Vec<(PathBuf, Option<u64>)>, Option<String>) {
    let mut chain = vec![(path.to_path_buf(), None)];
    let mut missing = None;
    while chain.len() <= MAX_FORKS {
        let Some(meta) = chain.last().and_then(|(p, _)| codex_meta(p)) else {
            break;
        };
        let Some(parent) = meta.get("forked_from_id").and_then(Value::as_str) else {
            break;
        };
        match safe_id(parent).and_then(|id| codex_file(home, id)) {
            Ok(file) => {
                let cut = meta
                    .get("forked_from_ordinal_exclusive")
                    .and_then(Value::as_u64);
                chain.push((file, cut));
            }
            Err(_) => {
                missing = Some(parent.to_string());
                break;
            }
        }
    }
    chain.reverse();
    (chain, missing)
}

/// The fields of a rollout line the reader uses; the rest (reasoning,
/// encrypted content, instructions) is skipped while parsing.
#[derive(Deserialize)]
struct CodexLine {
    #[serde(rename = "type", default)]
    kind: String,
    timestamp: Option<String>,
    ordinal: Option<u64>,
    #[serde(default)]
    payload: CodexPayload,
}

#[derive(Deserialize, Default)]
struct CodexPayload {
    #[serde(rename = "type", default)]
    kind: String,
    item: Option<Value>,
    message: Option<Value>,
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<Value>,
    input: Option<Value>,
    action: Option<Value>,
    output: Option<Value>,
}

/// Whether a header line reports a non-zero exit, as
/// `Exit code: N` or `Process exited with code N`.
fn failed_exit_line(line: &str) -> bool {
    ["Exit code: ", "Process exited with code "]
        .iter()
        .any(|p| {
            line.find(p).is_some_and(|at| {
                let code: String = line[at + p.len()..]
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '-')
                    .collect();
                !code.is_empty() && code != "0"
            })
        })
}

/// Whether an output body holds a command result with a non-zero
/// `exit_code`: code mode prints each command's result as JSON, one after
/// another or as a list, after an optional truncation note.
fn failed_json_body(mut body: &str) -> bool {
    while let Some(rest) = ["Warning: truncated output", "Total output lines:", "\n"]
        .iter()
        .find(|p| body.starts_with(**p))
        .map(|_| body.split_once('\n').map_or("", |(_, rest)| rest))
    {
        body = rest;
    }
    let failed = |v: &Value| {
        v.get("exit_code")
            .and_then(Value::as_i64)
            .is_some_and(|c| c != 0)
    };
    body.starts_with(['{', '['])
        && serde_json::Deserializer::from_str(body)
            .into_iter::<Value>()
            .map_while(Result::ok)
            .any(|v| match v {
                Value::Array(results) => results.iter().any(failed),
                v => failed(&v),
            })
}

/// A tool output's text, and whether the call failed: `Script failed`, a
/// non-zero exit in the header lines above `Output:` or in a JSON body, or
/// the older JSON envelope's `metadata.exit_code`.
fn codex_output(out: &Value) -> (String, bool) {
    let text = match out {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            // Older rollouts: {"output": "...", "metadata": {"exit_code": n}}.
            Ok(v @ Value::Object(_)) if v.get("output").is_some() => {
                let code = v
                    .pointer("/metadata/exit_code")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                return (block_text(&v["output"]), code != 0);
            }
            _ => s.clone(),
        },
        other => block_text(other),
    };
    let mut at = 0;
    let (head, body) = loop {
        let Some(line) = text[at..].split_inclusive('\n').next() else {
            break (text.lines().next().unwrap_or(""), "");
        };
        if let Some(body) = line.strip_prefix("Output:") {
            break (&text[..at], &text[at + line.len() - body.len()..]);
        }
        at += line.len();
    };
    let failed = head.starts_with("Script failed")
        || head.lines().any(failed_exit_line)
        || failed_json_body(body.trim_start());
    (text, failed)
}

pub fn codex_history(home: &Path, path: &Path) -> Result<History> {
    let (chain, missing_parent) = codex_chain(home, path);
    let mut out = Builder::default();
    let mut turn_open: Option<bool> = None;
    let mut legacy_dupes = HashSet::new();
    let mut n = 0usize;
    for (file, below) in &chain {
        // Current rollouts log each message twice, as an item and as an older
        // event; a rollout with items reads only those. Decided per rollout,
        // because a fork's parent may predate items.
        let mut legacy = Vec::new();
        let mut has_items = false;
        for r in records::<CodexLine>(file)? {
            if below.is_some_and(|b| r.ordinal.is_some_and(|o| o >= b)) {
                continue;
            }
            n += 1;
            let at = r.timestamp;
            let p = r.payload;
            match (r.kind.as_str(), p.kind.as_str()) {
                ("event_msg", "task_started") => turn_open = Some(true),
                ("event_msg", "task_complete" | "turn_aborted") => turn_open = Some(false),
                ("event_msg", "item_completed") => {
                    let Some(item) = &p.item else {
                        continue;
                    };
                    let role = match item.get("type").and_then(Value::as_str) {
                        Some("UserMessage") => Role::User,
                        Some("AgentMessage") => Role::Assistant,
                        _ => continue,
                    };
                    has_items = true;
                    let id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .map_or_else(|| (n - 1).to_string(), str::to_string);
                    out.text(id, role, &block_text(&item["content"]), at);
                }
                ("event_msg", "user_message" | "agent_message") => {
                    let role = if p.kind == "user_message" {
                        Role::User
                    } else {
                        Role::Assistant
                    };
                    let text = p.message.as_ref().and_then(Value::as_str).unwrap_or("");
                    if out.text((n - 1).to_string(), role, text, at) {
                        legacy.push(out.items.len() - 1);
                    }
                }
                ("response_item", "function_call" | "custom_tool_call" | "local_shell_call") => {
                    let Some(id) = &p.call_id else {
                        continue;
                    };
                    let input = p
                        .arguments
                        .as_ref()
                        .or(p.input.as_ref())
                        .or(p.action.as_ref());
                    let args = summarize_args(input.unwrap_or(&Value::Null));
                    out.call(id, p.name.as_deref().unwrap_or("shell"), args, at);
                }
                ("response_item", "function_call_output" | "custom_tool_call_output") => {
                    let (text, failed) = codex_output(p.output.as_ref().unwrap_or(&Value::Null));
                    out.result(
                        p.call_id.as_deref().unwrap_or(""),
                        failed,
                        clip_output(&text),
                    );
                }
                _ => {}
            }
        }
        if has_items {
            legacy_dupes.extend(legacy);
        }
    }
    if !legacy_dupes.is_empty() {
        let mut i = 0;
        out.items.retain(|_| {
            i += 1;
            !legacy_dupes.contains(&(i - 1))
        });
    }
    let mut h = out.finish(turn_open);
    h.missing_parent = missing_parent;
    Ok(h)
}

fn pi_file(home: &Path, cwd: &Path, id: &str) -> Result<PathBuf> {
    let enc = |p: &Path| {
        let s = p.to_string_lossy();
        format!(
            "--{}--",
            s.trim_start_matches('/').replace(['/', '\\', ':'], "-")
        )
    };
    let sessions = home.join("sessions");
    let suffix = format!("_{id}.jsonl");
    // The last place is every checkout's folder, in case this one moved.
    for dir in [
        sessions.join(enc(&canonical(cwd))),
        sessions.join(enc(cwd)),
        sessions.clone(),
    ] {
        let mut found = Vec::new();
        walk_jsonl(&dir, &suffix, &mut found);
        if let Some(f) = found.into_iter().next() {
            return Ok(f);
        }
    }
    bail!("no Pi session file *{suffix} under {}", sessions.display())
}

#[derive(Deserialize)]
struct PiLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    #[serde(rename = "parentId")]
    parent: Option<String>,
    timestamp: Option<Value>,
    message: Option<PiMessage>,
}

#[derive(Deserialize)]
struct PiMessage {
    role: Option<String>,
    #[serde(default)]
    content: Value,
    #[serde(rename = "toolCallId")]
    tool_call: Option<String>,
    #[serde(rename = "isError")]
    is_error: Option<bool>,
}

/// What the Pi reader keeps of an entry until the active branch is known:
/// its place in the tree and its message, already digested and clipped.
struct PiEntry {
    id: String,
    parent: Option<String>,
    at: Option<String>,
    parts: Vec<PiPart>,
}

enum PiPart {
    Text {
        id: String,
        role: Role,
        text: String,
    },
    Call {
        id: String,
        name: String,
        args: String,
    },
    Result {
        call: String,
        failed: bool,
        output: (String, bool),
    },
}

fn pi_parts(id: &str, m: PiMessage) -> Vec<PiPart> {
    match m.role.as_deref() {
        Some("user") => vec![PiPart::Text {
            id: id.to_string(),
            role: Role::User,
            text: block_text(&m.content),
        }],
        Some("assistant") => m
            .content
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(n, b)| {
                let str_of = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => Some(PiPart::Text {
                        id: format!("{id}:{n}"),
                        role: Role::Assistant,
                        text: str_of("text"),
                    }),
                    Some("toolCall") => Some(PiPart::Call {
                        id: str_of("id"),
                        name: str_of("name"),
                        args: summarize_args(b.get("arguments").unwrap_or(&Value::Null)),
                    }),
                    _ => None,
                }
            })
            .collect(),
        Some("toolResult") => vec![PiPart::Result {
            call: m.tool_call.unwrap_or_default(),
            failed: m.is_error == Some(true),
            output: clip_output(&block_text(&m.content)),
        }],
        _ => Vec::new(),
    }
}

pub fn pi_history(path: &Path) -> Result<History> {
    let mut entries = Vec::new();
    for e in records::<PiLine>(path)? {
        let Some(id) = e.id.filter(|_| e.kind.as_deref() != Some("session")) else {
            continue;
        };
        let parts = match (e.kind.as_deref(), e.message) {
            (Some("message"), Some(m)) => pi_parts(&id, m),
            _ => Vec::new(),
        };
        entries.push(PiEntry {
            id,
            parent: e.parent,
            at: e
                .timestamp
                .as_ref()
                .and_then(Value::as_str)
                .map(str::to_string),
            parts,
        });
    }
    // Pi shows the root→leaf path ending at the file's last entry.
    let by_id: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| (e.id.as_str(), i))
        .collect();
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut node = entries.len().checked_sub(1);
    while let Some(i) = node {
        if !seen.insert(i) {
            break;
        }
        chain.push(i);
        node = entries[i]
            .parent
            .as_deref()
            .and_then(|p| by_id.get(p).copied());
    }
    let mut out = Builder::default();
    for &i in chain.iter().rev() {
        let e = &entries[i];
        for part in &e.parts {
            match part {
                PiPart::Text { id, role, text } => {
                    out.text(id.clone(), *role, text, e.at.clone());
                }
                PiPart::Call { id, name, args } => out.call(id, name, args.clone(), e.at.clone()),
                PiPart::Result {
                    call,
                    failed,
                    output,
                } => out.result(call, *failed, output.clone()),
            }
        }
    }
    Ok(out.finish(None))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/history")
    }

    const CLAUDE_ID: &str = "11111111-1111-4111-8111-111111111111";
    const CODEX_ID: &str = "01a00000-0000-7000-8000-000000000001";
    const FORK_ID: &str = "01a00000-0000-7000-8000-000000000002";

    /// "role: text" for prose, "tool name [status] args" for tool calls.
    fn transcript(h: &History) -> Vec<String> {
        h.items
            .iter()
            .map(|i| match i {
                Item::Text { role, text, .. } => format!("{role}: {text}"),
                Item::Tool {
                    name, status, args, ..
                } => format!("tool {name} [{status:?}] {args}"),
            })
            .collect()
    }

    fn tool<'a>(h: &'a History, id: &str) -> &'a Item {
        h.items.iter().find(|i| i.id() == id).unwrap()
    }

    #[test]
    fn slug_flattens_every_non_alphanumeric_to_a_dash() {
        assert_eq!(
            slug(Path::new("/Users/x/Desktop/nebula")),
            "-Users-x-Desktop-nebula"
        );
        assert_eq!(slug(Path::new("/a/.her_dr v2")), "-a--her-dr-v2");
    }

    #[test]
    fn claude_keeps_prompts_prose_and_tool_calls_only() {
        let h = claude_history(&fixtures().join(format!("claude/{CLAUDE_ID}.jsonl"))).unwrap();
        assert_eq!(
            transcript(&h),
            [
                "user: Fix the login bug",
                "assistant: Looking at the login flow.",
                "tool Bash [Failed] cargo test login",
                "assistant: One test fails; fixing it.",
                "tool Read [Done] /src/login.rs",
                "assistant: Fixed.",
                "user: Fix the login bug",
                "assistant: Already fixed.",
                "tool Bash [Running] sleep 100",
            ]
        );
        let ids: Vec<_> = h.items.iter().map(Item::id).collect();
        assert_eq!(
            ids.iter().collect::<HashSet<_>>().len(),
            ids.len(),
            "ids are unique: {ids:?}"
        );
        let Item::Tool {
            output, truncated, ..
        } = tool(&h, "toolu_2")
        else {
            panic!()
        };
        assert!(*truncated);
        assert_eq!(output.lines().count(), OUTPUT_LINES);
        assert!(output.starts_with("line 1\n"));
        let Item::Tool { output, .. } = tool(&h, "toolu_1") else {
            panic!()
        };
        assert!(output.contains("FAILED"));
        assert!(h.in_progress, "the last tool call has no result");
    }

    #[test]
    fn codex_reads_items_and_tool_calls_of_an_open_turn() {
        let homes = fixtures().join("codex");
        let h = codex_history(&homes, &codex_file(&homes, CODEX_ID).unwrap()).unwrap();
        assert_eq!(
            transcript(&h),
            [
                "user: Run the tests",
                "assistant: Running them.",
                "tool exec_command [Failed] cargo test",
                "tool exec [Done] ls src",
                "assistant: Two files.",
                "assistant: The suite fails in boom.",
                "user: Run the tests",
                "tool exec [Running] cargo test",
            ]
        );
        let Item::Tool { output, .. } = tool(&h, "c2") else {
            panic!()
        };
        assert!(output.ends_with("a.rs\nb.rs"), "{output:?}");
        assert!(h.in_progress, "the second task never completed");
    }

    #[test]
    fn a_forked_codex_session_starts_with_its_parent_history() {
        let home = fixtures().join("codex");
        let h = codex_history(&home, &codex_file(&home, FORK_ID).unwrap()).unwrap();
        assert_eq!(
            transcript(&h),
            [
                "user: Run the tests",
                "assistant: Running them.",
                "tool exec_command [Failed] cargo test",
                "tool exec [Done] ls src",
                "assistant: Two files.",
                "assistant: The suite fails in boom.",
                "user: Continue in the fork",
                "assistant: Continued.",
            ]
        );
        assert!(!h.in_progress);
    }

    #[test]
    fn older_codex_rollouts_read_from_message_events() {
        let home = fixtures().join("codex");
        let file = codex_file(&home, "01a00000-0000-7000-8000-000000000003").unwrap();
        let h = codex_history(&home, &file).unwrap();
        assert_eq!(
            transcript(&h),
            [
                "user: List files",
                "tool shell [Failed] ls -la",
                "assistant: No such file."
            ]
        );
    }

    #[test]
    fn pi_reads_the_active_branch() {
        let home = fixtures().join("pi");
        let h = pi_history(&pi_file(&home, Path::new("/work/pi"), "pisession1").unwrap()).unwrap();
        assert_eq!(
            transcript(&h),
            [
                "user: Hello pi",
                "assistant: Reading.",
                "tool read [Done] README.md",
                "assistant: It is a readme.",
            ]
        );
        assert!(!h.in_progress);
    }

    #[test]
    fn a_missing_transcript_is_an_error_naming_the_session() {
        let homes = Homes {
            claude: fixtures().join("claude"),
            codex: fixtures().join("codex"),
            pi: fixtures().join("pi"),
        };
        let claimed = HashSet::new();
        for kind in ["claude", "codex", "pi"] {
            let s = Session {
                kind,
                session_id: Some("22222222-2222-4222-8222-222222222222"),
                cwd: Path::new("/work/proj"),
                created_ms: None,
                claimed: &claimed,
                rivals: &[],
            };
            let err = format!("{:#}", load(&homes, &s).unwrap_err());
            assert!(
                err.contains("22222222-2222-4222-8222-222222222222"),
                "{kind}: {err}"
            );
        }
    }

    #[test]
    fn paging_walks_every_item_once_and_stops_before_a_running_tool() {
        let h = claude_history(&fixtures().join(format!("claude/{CLAUDE_ID}.jsonl"))).unwrap();
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let p = page(&h, cursor.as_deref(), 2).unwrap();
            let ids: Vec<String> = p["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_string())
                .collect();
            let next = p["cursor"].as_str().map(str::to_string);
            if next == cursor {
                assert_eq!(ids, ["toolu_3"], "only the running call repeats");
                assert_eq!(p["messages"][0]["status"], "running");
                assert_eq!(p["in_progress"], true);
                break;
            }
            seen.extend(ids.into_iter().take_while(|id| id != "toolu_3"));
            cursor = next;
        }
        let all: Vec<_> = h.items.iter().map(|i| i.id().to_string()).collect();
        assert_eq!(seen, all[..all.len() - 1]);
        assert!(page(&h, Some("no-such-id"), 2).is_err());
    }

    #[test]
    fn a_codex_row_without_a_stored_id_finds_the_rollout_it_started() {
        let home = fixtures().join("codex");
        let started = uuid7_ms(CODEX_ID).unwrap();
        let find = |claimed: &HashSet<String>, created| {
            codex_file_by_start(
                &home,
                &Session {
                    kind: "codex",
                    session_id: None,
                    cwd: Path::new("/work/proj"),
                    created_ms: Some(created),
                    claimed,
                    rivals: &[],
                },
            )
        };
        let none = HashSet::new();
        let file = find(&none, started - 1_000).unwrap();
        assert!(file
            .to_string_lossy()
            .ends_with(&format!("{CODEX_ID}.jsonl")));
        assert!(find(&HashSet::from([CODEX_ID.to_string()]), started - 1_000).is_err());
        assert!(
            find(&none, started + 600_000).is_err(),
            "too long after the row"
        );
    }

    fn temp_jsonl(dir: &Path, rel: &str, lines: &[Value]) -> PathBuf {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(&path, body.join("\n") + "\n").unwrap();
        path
    }

    /// Pages through the whole history; every page that says has_more must
    /// move the cursor, or a client looping on has_more never ends.
    fn walk_pages(h: &History, limit: usize) -> Vec<String> {
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..=h.items.len() + 1 {
            let p = page(h, cursor.as_deref(), limit).unwrap();
            for m in p["messages"].as_array().unwrap() {
                let id = m["id"].as_str().unwrap().to_string();
                if !seen.contains(&id) {
                    seen.push(id);
                }
            }
            let next = p["cursor"].as_str().map(str::to_string);
            if p["has_more"] != true {
                return seen;
            }
            assert_ne!(next, cursor, "has_more with an unmoved cursor: {p}");
            cursor = next;
        }
        panic!("paging never ended")
    }

    fn claude_user(uuid: &str, content: Value) -> Value {
        json!({"type": "user", "uuid": uuid, "message": {"role": "user", "content": content}})
    }

    fn claude_assistant(uuid: &str, content: Value) -> Value {
        json!({"type": "assistant", "uuid": uuid, "message": {"role": "assistant", "content": content}})
    }

    #[test]
    fn an_unanswered_tool_call_with_later_items_is_interrupted_and_paging_ends() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_jsonl(
            dir.path(),
            "s.jsonl",
            &[
                claude_user("u1", json!("first")),
                claude_assistant(
                    "a1",
                    json!([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "sleep 9"}}]),
                ),
                claude_user("u2", json!("second")),
                claude_assistant("a2", json!([{"type": "text", "text": "Answered."}])),
            ],
        );
        let h = claude_history(&path).unwrap();
        assert_eq!(
            transcript(&h),
            [
                "user: first",
                "tool Bash [Interrupted] sleep 9",
                "user: second",
                "assistant: Answered."
            ]
        );
        assert!(!h.in_progress, "the session answered the last prompt");
        assert_eq!(
            page(&h, None, 10).unwrap()["messages"][1]["status"],
            "interrupted"
        );
        for limit in 1..=4 {
            assert_eq!(
                walk_pages(&h, limit),
                ["u1", "t1", "u2", "a2"],
                "limit {limit}"
            );
        }
    }

    #[test]
    fn parallel_calls_still_running_at_the_tail_page_without_looping() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_jsonl(
            dir.path(),
            "s.jsonl",
            &[
                claude_user("u1", json!("go")),
                claude_assistant(
                    "a1",
                    json!([
                        {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "slow"}},
                        {"type": "tool_use", "id": "t2", "name": "Bash", "input": {"command": "fast"}},
                    ]),
                ),
                claude_user(
                    "r2",
                    json!([{"type": "tool_result", "tool_use_id": "t2", "content": "ok"}]),
                ),
            ],
        );
        let h = claude_history(&path).unwrap();
        assert_eq!(
            transcript(&h),
            [
                "user: go",
                "tool Bash [Running] slow",
                "tool Bash [Done] fast"
            ]
        );
        assert!(h.in_progress);
        for limit in 1..=3 {
            assert_eq!(walk_pages(&h, limit), ["u1", "t1", "t2"], "limit {limit}");
        }
        let tail = page(&h, Some("u1"), 1).unwrap();
        assert_eq!(
            tail["cursor"], "u1",
            "the cursor stays before the running call"
        );
        assert_eq!(tail["has_more"], false);
    }

    #[test]
    fn session_ids_that_are_not_one_file_name_are_refused_before_any_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let homes = Homes {
            claude: dir.path().join("claude"),
            codex: dir.path().join("codex"),
            pi: dir.path().join("pi"),
        };
        let stolen = [claude_user("x1", json!("secret from elsewhere"))];
        temp_jsonl(dir.path(), "claude/evil.jsonl", &stolen);
        temp_jsonl(dir.path(), "claude/projects/other/x.jsonl", &stolen);
        let evil = dir.path().join("claude/evil");
        let claimed = HashSet::new();
        let evil = evil.to_str().unwrap();
        for kind in ["claude", "codex", "pi"] {
            for id in [
                "../../evil",
                "../evil",
                evil,
                "",
                "a/b",
                "a\\b",
                "a\0b",
                "..",
                ".",
            ] {
                let s = Session {
                    kind,
                    session_id: Some(id),
                    cwd: Path::new("/work/proj"),
                    created_ms: None,
                    claimed: &claimed,
                    rivals: &[],
                };
                assert!(load(&homes, &s).is_err(), "{kind} {id:?} was looked up");
            }
        }
    }

    fn uuid7(ms: u64, n: u64) -> String {
        format!("{:08x}-{:04x}-7000-8000-{n:012x}", ms >> 16, ms & 0xffff)
    }

    fn rollout(home: &Path, id: &str, meta: Value, rest: &[Value]) -> PathBuf {
        let mut lines = vec![json!({"type": "session_meta", "payload": meta})];
        lines.extend_from_slice(rest);
        temp_jsonl(
            home,
            &format!("sessions/2026/12/01/rollout-2026-12-01T10-00-00-{id}.jsonl"),
            &lines,
        )
    }

    #[test]
    fn the_codex_start_fallback_takes_only_an_unambiguous_codex_tui_rollout() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&work, &link).unwrap();
        let real = std::fs::canonicalize(&work).unwrap();
        let t = 1_780_000_000_000u64;
        // Before nebula ran codex without the shared app-server, its TUI
        // rollouts said source "vscode"; the VS Code extension is "Codex Desktop".
        let (cli, desktop, exec, twin) = (
            uuid7(t + 1_000, 1),
            uuid7(t + 500, 2),
            uuid7(t + 600, 4),
            uuid7(t + 3_000, 3),
        );
        rollout(
            &home,
            &cli,
            json!({"id": cli, "cwd": link, "source": "vscode", "originator": "codex-tui"}),
            &[],
        );
        rollout(
            &home,
            &desktop,
            json!({"id": desktop, "cwd": real, "source": "vscode", "originator": "Codex Desktop"}),
            &[],
        );
        rollout(
            &home,
            &exec,
            json!({"id": exec, "cwd": real, "source": "exec", "originator": "codex_exec"}),
            &[],
        );
        let none = HashSet::new();
        let find = |claimed: &HashSet<String>, rivals: &[u64]| {
            codex_file_by_start(
                &home,
                &Session {
                    kind: "codex",
                    session_id: None,
                    cwd: &work,
                    created_ms: Some(t),
                    claimed,
                    rivals,
                },
            )
        };
        let found = find(&none, &[]).unwrap();
        assert!(found.to_string_lossy().contains(&cli), "{found:?}");
        let err = format!("{:#}", find(&none, &[t - 30_000]).unwrap_err());
        assert!(
            err.contains(&cli),
            "another hook-less row could claim it: {err}"
        );
        rollout(
            &home,
            &twin,
            json!({"id": twin, "cwd": real, "source": "cli", "originator": "codex-tui"}),
            &[],
        );
        let err = format!("{:#}", find(&none, &[]).unwrap_err());
        assert!(
            err.contains(&cli) && err.contains(&twin),
            "ambiguity names both: {err}"
        );
        let found = find(&HashSet::from([twin.clone()]), &[]).unwrap();
        assert!(found.to_string_lossy().contains(&cli), "{found:?}");
    }

    fn codex_call(id: &str, output: Value) -> [Value; 2] {
        [
            json!({"type": "response_item", "payload": {"type": "function_call", "name": "exec", "arguments": "{}", "call_id": id}}),
            json!({"type": "response_item", "payload": {"type": "function_call_output", "call_id": id, "output": output}}),
        ]
    }

    #[test]
    fn codex_tool_failures_are_read_from_exit_codes_in_the_header_or_json_body() {
        let dir = tempfile::tempdir().unwrap();
        let id = uuid7(1_780_000_000_000, 9);
        let cases = [
            ("json_fail", "Script completed\nWall time 1.2 seconds\nOutput:\n\n{\"chunk_id\":\"ab\",\"exit_code\":101,\"output\":\"test failed\"}", "Failed"),
            ("json_ok", "Script completed\nWall time 1.2 seconds\nOutput:\n\n{\"chunk_id\":\"ab\",\"exit_code\":0,\"output\":\"ok\"}", "Done"),
            ("array_fail", "Script completed\nOutput:\n[{\"exit_code\":0},{\"exit_code\":2}]", "Failed"),
            ("header_fail", "Chunk ID: 1f\nWall time: 0.3 seconds\nProcess exited with code 1\nOutput:\nboom", "Failed"),
            ("header_ok", "Chunk ID: 1f\nWall time: 0.3 seconds\nProcess exited with code 0\nOutput:\nfine", "Done"),
            (
                "concatenated",
                "Script completed\nOutput:\n{\"session_id\":7,\"output\":\"\"}{\"exit_code\":1,\"output\":\"\"}",
                "Failed",
            ),
            (
                "truncation_note",
                "Script completed\nOutput:\nWarning: truncated output (original token count: 9)\nTotal output lines: 8\n\n{\"exit_code\":2,\"output\":\"x\"}",
                "Failed",
            ),
            ("body_mentions", "Script completed\nOutput:\nlog: Process exited with code 3", "Done"),
        ];
        let lines: Vec<Value> = cases
            .iter()
            .flat_map(|(call, out, _)| codex_call(call, json!(out)))
            .collect();
        let path = rollout(
            dir.path(),
            &id,
            json!({"id": id, "cwd": "/w", "source": "cli"}),
            &lines,
        );
        let h = codex_history(dir.path(), &path).unwrap();
        for (call, _, want) in cases {
            let Item::Tool { status, .. } = tool(&h, call) else {
                panic!()
            };
            assert_eq!(format!("{status:?}"), want, "{call}");
        }
    }

    #[test]
    fn items_sharing_a_transcript_id_page_once_each_under_distinct_ids() {
        let mut b = Builder::default();
        b.text("u1".into(), Role::User, "ask me", None);
        b.call("call_q", "request_user_input_async", "q".into(), None);
        b.result("call_q", false, ("ok".into(), false));
        b.text("call_q".into(), Role::Assistant, "Which images?", None);
        b.text("a2".into(), Role::Assistant, "done", None);
        let h = b.finish(Some(false));
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..10 {
            let p = page(&h, cursor.as_deref(), 1).unwrap();
            for m in p["messages"].as_array().unwrap() {
                seen.push(m["id"].as_str().unwrap().to_string());
            }
            if !p["has_more"].as_bool().unwrap() {
                break;
            }
            cursor = p["cursor"].as_str().map(str::to_string);
        }
        assert_eq!(seen.len(), 4, "{seen:?}");
        let unique: std::collections::HashSet<_> = seen.iter().collect();
        assert_eq!(unique.len(), 4, "{seen:?}");
    }

    #[test]
    fn a_generated_suffix_never_collides_with_a_literal_id() {
        let mut b = Builder::default();
        for id in ["x", "x", "x#2", "x"] {
            b.text(id.into(), Role::User, "same", None);
        }
        let h = b.finish(Some(false));
        let ids: Vec<_> = h.items.iter().map(|i| i.id().to_string()).collect();
        assert_eq!(ids, ["x", "x#2", "x#2#2", "x#3"]);
    }

    #[test]
    fn an_over_long_output_line_keeps_its_head() {
        let dir = tempfile::tempdir().unwrap();
        let long = "é".repeat(OUTPUT_CHARS * 2);
        let path = temp_jsonl(
            dir.path(),
            "s.jsonl",
            &[
                claude_assistant(
                    "a1",
                    json!([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}]),
                ),
                claude_user(
                    "r1",
                    json!([{"type": "tool_result", "tool_use_id": "t1", "content": format!("head\n{long}")}]),
                ),
            ],
        );
        let h = claude_history(&path).unwrap();
        let Item::Tool {
            output, truncated, ..
        } = tool(&h, "t1")
        else {
            panic!()
        };
        assert!(*truncated);
        assert!(output.starts_with("head\néé"), "{output:?}");
        assert_eq!(output.chars().count(), OUTPUT_CHARS);
    }

    #[test]
    fn a_fork_whose_parent_is_gone_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let (id, gone) = (uuid7(1_780_000_000_000, 7), uuid7(1_770_000_000_000, 8));
        let path = rollout(
            dir.path(),
            &id,
            json!({"id": id, "cwd": "/w", "source": "cli", "forked_from_id": gone, "forked_from_ordinal_exclusive": 5}),
            &[],
        );
        let h = codex_history(dir.path(), &path).unwrap();
        assert_eq!(page(&h, None, 10).unwrap()["missing_fork_parent"], gone);
    }

    #[test]
    fn a_pi_session_is_found_after_its_checkout_moved() {
        let home = fixtures().join("pi");
        let h = pi_history(&pi_file(&home, Path::new("/moved/elsewhere"), "pisession1").unwrap())
            .unwrap();
        assert_eq!(h.items.len(), 4);
    }

    #[test]
    fn ulid_time_matches_the_generator() {
        let id = nebula_core::AgentId::generate();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert!(now.abs_diff(ulid_ms(id.as_str()).unwrap()) < 5_000);
    }
}
