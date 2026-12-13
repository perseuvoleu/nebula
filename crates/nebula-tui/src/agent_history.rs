//! `nebula agent history`: a session's conversation read from the agent CLI's own
//! transcript on this machine — user prompts, assistant prose and tool calls,
//! never thinking, reasoning or text the harness injects. Needs no PTY, so it
//! works for archived and reaped sessions.

use anyhow::{bail, Context, Result};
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
pub enum ToolStatus {
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Text {
        id: String,
        role: &'static str,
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
                json!({"id": id, "role": role, "text": text, "at": at})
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
                "status": match status {
                    ToolStatus::Running => "running",
                    ToolStatus::Done => "done",
                    ToolStatus::Failed => "failed",
                },
                "output": output, "truncated": truncated, "at": at,
            }),
        }
    }
}

#[derive(Debug, Default)]
pub struct History {
    pub items: Vec<Item>,
    /// The last turn has not ended: a prompt with no reply yet, a tool call
    /// with no result, or (Codex) a started task with no completion.
    pub in_progress: bool,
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
}

pub fn load(homes: &Homes, s: &Session) -> Result<History> {
    match s.kind {
        "claude" => {
            let id = s
                .session_id
                .context("this Claude session has no stored session id yet")?;
            claude_history(&claude_file(&homes.claude, s.cwd, id)?)
        }
        "codex" => {
            let file = match s.session_id {
                Some(id) => codex_file(&homes.codex, id)?,
                None => codex_file_by_start(&homes.codex, s)?,
            };
            codex_history(&homes.codex, &file)
        }
        "pi" => {
            let id = s
                .session_id
                .context("this Pi session has no stored session id yet")?;
            pi_history(&pi_file(&homes.pi, s.cwd, id)?)
        }
        other => bail!("history is not available for {other} sessions (claude, codex and pi only)"),
    }
}

/// One page: up to `limit` items after the item whose id is `after`. The
/// returned cursor never passes a running tool call, so the next page
/// repeats it with its final status (clients replace items by id).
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
    let end = (start + limit).min(h.items.len());
    let items = &h.items[start..end];
    let settled = items.iter().position(Item::running).unwrap_or(items.len());
    let cursor = match settled {
        0 => after.map(str::to_string),
        n => Some(items[n - 1].id().to_string()),
    };
    Ok(json!({
        "messages": items.iter().map(Item::to_json).collect::<Vec<_>>(),
        "cursor": cursor,
        "has_more": end < h.items.len(),
        "in_progress": h.in_progress,
    }))
}

/// Milliseconds in a ULID's 48-bit time prefix.
pub fn ulid_ms(id: &str) -> Option<u64> {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    id.get(..10)?.bytes().try_fold(0u64, |acc, c| {
        let d = ALPHABET.iter().position(|&a| a == c.to_ascii_uppercase())?;
        Some(acc * 32 + d as u64)
    })
}

fn lines(path: &Path) -> Result<impl Iterator<Item = Value>> {
    let f = std::fs::File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(std::io::BufReader::new(f)
        .lines()
        .map_while(|l| l.ok())
        .filter_map(|l| serde_json::from_str::<Value>(&l).ok()))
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

/// The head of a tool's output, and whether anything was cut.
fn clip_output(text: &str) -> (String, bool) {
    let mut out = String::new();
    let mut cut = false;
    for (n, line) in text.lines().enumerate() {
        if n == OUTPUT_LINES || out.len() + line.len() > OUTPUT_CHARS {
            cut = true;
            break;
        }
        if n > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    (out, cut)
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

/// Settles a tool call; results for calls never seen are dropped.
fn finish(items: &mut [Item], index: &HashMap<String, usize>, id: &str, failed: bool, text: &str) {
    if let Some(Item::Tool {
        status,
        output,
        truncated,
        ..
    }) = index.get(id).map(|&i| &mut items[i])
    {
        *status = if failed {
            ToolStatus::Failed
        } else {
            ToolStatus::Done
        };
        (*output, *truncated) = clip_output(text);
    }
}

fn tail_open(items: &[Item]) -> bool {
    items.iter().any(Item::running) || matches!(items.last(), Some(Item::Text { role: "user", .. }))
}

fn claude_file(home: &Path, cwd: &Path, id: &str) -> Result<PathBuf> {
    let projects = home.join("projects");
    let name = format!("{id}.jsonl");
    let real = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for dir in [&real, &cwd.to_path_buf()] {
        let file = projects.join(crate::transcript::slug(dir)).join(&name);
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
    let mut items = Vec::new();
    let mut tools: HashMap<String, usize> = HashMap::new();
    let mut seen = HashSet::new();
    for e in lines(path)? {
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
        let Some(uuid) = e.get("uuid").and_then(Value::as_str) else {
            continue;
        };
        // A resumed session copies earlier entries; keep each once.
        if !seen.insert(uuid.to_string()) {
            continue;
        }
        let at = ts(&e);
        let message = e.get("message").cloned().unwrap_or(Value::Null);
        let content = message.get("content").cloned().unwrap_or(Value::Null);
        if kind == "user" {
            let blocks = match &content {
                Value::String(s) => vec![json!({"type": "text", "text": s})],
                Value::Array(a) => a.clone(),
                _ => continue,
            };
            let mut prompt = Vec::new();
            let mut answers_tool = false;
            for b in &blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => prompt.extend(b.get("text").and_then(Value::as_str)),
                    Some("tool_result") => {
                        answers_tool = true;
                        let id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                        let failed = b.get("is_error").and_then(Value::as_bool) == Some(true);
                        let text = block_text(b.get("content").unwrap_or(&Value::Null));
                        finish(&mut items, &tools, id, failed, &text);
                    }
                    _ => {}
                }
            }
            let text = prompt.join("\n");
            if !answers_tool && !text.trim().is_empty() && !claude_injected(&text) {
                items.push(Item::Text {
                    id: uuid.to_string(),
                    role: "user",
                    text,
                    at,
                });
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
                    let text = b.get("text").and_then(Value::as_str).unwrap_or("");
                    if !text.trim().is_empty() {
                        let id = if n == 0 {
                            uuid.to_string()
                        } else {
                            format!("{uuid}:{n}")
                        };
                        items.push(Item::Text {
                            id,
                            role: "assistant",
                            text: text.to_string(),
                            at: at.clone(),
                        });
                    }
                }
                Some("tool_use") => {
                    let Some(id) = b.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    tools.insert(id.to_string(), items.len());
                    items.push(Item::Tool {
                        id: id.to_string(),
                        name: b
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        args: summarize_args(b.get("input").unwrap_or(&Value::Null)),
                        status: ToolStatus::Running,
                        output: String::new(),
                        truncated: false,
                        at: at.clone(),
                    });
                }
                _ => {}
            }
        }
    }
    let in_progress = tail_open(&items);
    Ok(History { items, in_progress })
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
    let first = lines(path).ok()?.next()?;
    (first.get("type")?.as_str()? == "session_meta").then(|| first["payload"].clone())
}

/// Milliseconds in a UUIDv7's time prefix (Codex thread ids are v7).
fn uuid7_ms(id: &str) -> Option<u64> {
    let hex: String = id.chars().filter(|c| *c != '-').take(12).collect();
    u64::from_str_radix(&hex, 16).ok()
}

/// Rows from before nebula captured Codex ids: the first unclaimed,
/// unforked rollout in this checkout that started within two minutes of
/// the row's creation.
fn codex_file_by_start(home: &Path, s: &Session) -> Result<PathBuf> {
    let created = s
        .created_ms
        .context("this Codex session has no stored session id")?;
    let cwd = s.cwd.to_string_lossy();
    codex_rollouts(home, ".jsonl")
        .into_iter()
        .filter_map(|p| {
            let stem = p.file_stem()?.to_str()?;
            let id = stem.get(stem.len().checked_sub(36)?..)?.to_string();
            let start = uuid7_ms(&id)?;
            (start + 2_000 >= created && start <= created + 120_000 && !s.claimed.contains(&id))
                .then_some((start, p))
        })
        .filter(|(_, p)| {
            codex_meta(p).is_some_and(|m| {
                m.get("cwd").and_then(Value::as_str) == Some(&*cwd) && m.get("forked_from_id").is_none()
            })
        })
        .min_by_key(|(start, _)| *start)
        .map(|(_, p)| p)
        .context("this Codex session has no stored session id, and no rollout in its checkout started with it")
}

/// The rollout's records with the parents' history first when it is a fork.
fn codex_records(home: &Path, path: &Path, depth: usize, below: Option<u64>) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    if let Some(meta) = codex_meta(path) {
        if let Some(parent) = meta.get("forked_from_id").and_then(Value::as_str) {
            if depth < MAX_FORKS {
                if let Ok(file) = codex_file(home, parent) {
                    let cut = meta
                        .get("forked_from_ordinal_exclusive")
                        .and_then(Value::as_u64);
                    out = codex_records(home, &file, depth + 1, cut)?;
                }
            }
        }
    }
    out.extend(lines(path)?.filter(|r| {
        below.is_none_or(|b| {
            r.get("ordinal")
                .and_then(Value::as_u64)
                .is_none_or(|o| o < b)
        })
    }));
    Ok(out)
}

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
    let failed = text.starts_with("Script failed")
        || text.lines().next().is_some_and(|l| {
            l.strip_prefix("Exit code: ")
                .or_else(|| l.strip_prefix("Process exited with code "))
                .is_some_and(|c| c.trim() != "0")
        });
    (text, failed)
}

pub fn codex_history(home: &Path, path: &Path) -> Result<History> {
    let records = codex_records(home, path, 0, None)?;
    let items_api = records.iter().any(|r| {
        r.pointer("/payload/type").and_then(Value::as_str) == Some("item_completed")
            && matches!(
                r.pointer("/payload/item/type").and_then(Value::as_str),
                Some("UserMessage" | "AgentMessage")
            )
    });
    let mut items = Vec::new();
    let mut tools: HashMap<String, usize> = HashMap::new();
    let mut turn_open: Option<bool> = None;
    for (n, r) in records.iter().enumerate() {
        let at = ts(r);
        let p = &r["payload"];
        let ptype = p.get("type").and_then(Value::as_str).unwrap_or("");
        match (r.get("type").and_then(Value::as_str).unwrap_or(""), ptype) {
            ("event_msg", "task_started") => turn_open = Some(true),
            ("event_msg", "task_complete" | "turn_aborted") => turn_open = Some(false),
            ("event_msg", "item_completed") if items_api => {
                let item = &p["item"];
                let role = match item.get("type").and_then(Value::as_str) {
                    Some("UserMessage") => "user",
                    Some("AgentMessage") => "assistant",
                    _ => continue,
                };
                let text = block_text(&item["content"]);
                if !text.trim().is_empty() {
                    let id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .map_or_else(|| format!("{n}"), str::to_string);
                    items.push(Item::Text { id, role, text, at });
                }
            }
            ("event_msg", "user_message" | "agent_message") if !items_api => {
                let text = p.get("message").and_then(Value::as_str).unwrap_or("");
                if !text.trim().is_empty() {
                    let role = if ptype == "user_message" {
                        "user"
                    } else {
                        "assistant"
                    };
                    items.push(Item::Text {
                        id: format!("{n}"),
                        role,
                        text: text.to_string(),
                        at,
                    });
                }
            }
            ("response_item", "function_call" | "custom_tool_call" | "local_shell_call") => {
                let Some(id) = p.get("call_id").and_then(Value::as_str) else {
                    continue;
                };
                let input = p
                    .get("arguments")
                    .or_else(|| p.get("input"))
                    .or_else(|| p.get("action"));
                tools.insert(id.to_string(), items.len());
                items.push(Item::Tool {
                    id: id.to_string(),
                    name: p
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("shell")
                        .to_string(),
                    args: summarize_args(input.unwrap_or(&Value::Null)),
                    status: ToolStatus::Running,
                    output: String::new(),
                    truncated: false,
                    at,
                });
            }
            ("response_item", "function_call_output" | "custom_tool_call_output") => {
                let id = p.get("call_id").and_then(Value::as_str).unwrap_or("");
                let (text, failed) = codex_output(p.get("output").unwrap_or(&Value::Null));
                finish(&mut items, &tools, id, failed, &text);
            }
            _ => {}
        }
    }
    let in_progress = turn_open.unwrap_or_else(|| tail_open(&items));
    Ok(History { items, in_progress })
}

fn pi_file(home: &Path, cwd: &Path, id: &str) -> Result<PathBuf> {
    let real = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let enc = |p: &Path| {
        let s = p.to_string_lossy();
        format!(
            "--{}--",
            s.trim_start_matches('/').replace(['/', '\\', ':'], "-")
        )
    };
    let suffix = format!("_{id}.jsonl");
    for dir in [enc(&real), enc(cwd)] {
        let mut found = Vec::new();
        walk_jsonl(&home.join("sessions").join(dir), &suffix, &mut found);
        if let Some(f) = found.into_iter().next() {
            return Ok(f);
        }
    }
    bail!(
        "no Pi session file *{suffix} under {}",
        home.join("sessions").display()
    )
}

pub fn pi_history(path: &Path) -> Result<History> {
    let entries: Vec<Value> = lines(path)?
        .filter(|e| {
            e.get("type").and_then(Value::as_str) != Some("session") && e.get("id").is_some()
        })
        .collect();
    // Pi shows the root→leaf path ending at the file's last entry.
    let by_id: HashMap<&str, &Value> = entries
        .iter()
        .filter_map(|e| Some((e["id"].as_str()?, e)))
        .collect();
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut node = entries.last();
    while let Some(e) = node {
        let id = e["id"].as_str().unwrap_or("");
        if !seen.insert(id) {
            break;
        }
        chain.push(e);
        node = e
            .get("parentId")
            .and_then(Value::as_str)
            .and_then(|p| by_id.get(p).copied());
    }
    chain.reverse();
    let mut items = Vec::new();
    let mut tools: HashMap<String, usize> = HashMap::new();
    for e in chain {
        if e.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let id = e["id"].as_str().unwrap_or("").to_string();
        let at = ts(e);
        let m = &e["message"];
        match m.get("role").and_then(Value::as_str) {
            Some("user") => {
                let text = block_text(&m["content"]);
                if !text.trim().is_empty() {
                    items.push(Item::Text {
                        id,
                        role: "user",
                        text,
                        at,
                    });
                }
            }
            Some("assistant") => {
                for (n, b) in m["content"].as_array().into_iter().flatten().enumerate() {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            let text = b.get("text").and_then(Value::as_str).unwrap_or("");
                            if !text.trim().is_empty() {
                                items.push(Item::Text {
                                    id: format!("{id}:{n}"),
                                    role: "assistant",
                                    text: text.to_string(),
                                    at: at.clone(),
                                });
                            }
                        }
                        Some("toolCall") => {
                            let call = b
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            tools.insert(call.clone(), items.len());
                            items.push(Item::Tool {
                                id: call,
                                name: b
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                args: summarize_args(b.get("arguments").unwrap_or(&Value::Null)),
                                status: ToolStatus::Running,
                                output: String::new(),
                                truncated: false,
                                at: at.clone(),
                            });
                        }
                        _ => {}
                    }
                }
            }
            Some("toolResult") => {
                let call = m.get("toolCallId").and_then(Value::as_str).unwrap_or("");
                let failed = m.get("isError").and_then(Value::as_bool) == Some(true);
                finish(&mut items, &tools, call, failed, &block_text(&m["content"]));
            }
            _ => {}
        }
    }
    let in_progress = tail_open(&items);
    Ok(History { items, in_progress })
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
