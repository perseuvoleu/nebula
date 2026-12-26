//! `nebula rag sync-alert`: what `nebula-rag-sync-alert.service` runs when
//! the sync service fails. It reads the failed run's log, splits it into
//! problems and sends `nh notify` for those not reported yet.
//!
//! The reported problems live in one file, a key per line. An app's problem
//! leaves it when a later sync gets past that app, any other when the next
//! failure is a different one; a successful sync deletes the file
//! (`ExecStartPost=` in the sync unit), so the next failure alerts again.

use crate::sync::{APP_FAILED, APP_PAUSED, RUN_FAILED};
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Longest a problem gets in the notification.
const MAX_TEXT: usize = 300;
/// Longest all of them get together.
const MAX_BODY: usize = 1500;
/// How long journald may lag behind the exit of the process it logs.
const JOURNAL_LAG: Duration = Duration::from_secs(5);
/// A number after one of these words says which error it is.
const CODE_WORDS: &[&str] = &["http", "status", "error", "code", "curl"];

pub fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("rag-sync-reported")
}

pub fn run() -> Result<()> {
    let result = std::env::var("MONITOR_SERVICE_RESULT")
        .context("MONITOR_SERVICE_RESULT unset: systemd runs this as the sync unit's OnFailure=")?;
    // Unset when the process never started.
    let status = std::env::var("MONITOR_EXIT_STATUS").unwrap_or_default();
    let log = std::env::var("MONITOR_INVOCATION_ID")
        .context("MONITOR_INVOCATION_ID unset")
        .and_then(|id| run_log(&id, result == "exit-code" && status == "1"));
    let run = match log {
        Ok(log) => FailedRun::parse(&log, &result, &status),
        Err(e) => {
            eprintln!("{e:#}");
            FailedRun {
                problems: vec!["nebula rag sync failed and its log could not be read".into()],
                reached_every_app: false,
            }
        }
    };

    let state = state_path(&nebula_core::paths::data_dir());
    let reported = read_state(&state)?;
    let current: BTreeSet<String> = run.problems.iter().map(|p| key(p)).collect();
    let mut keep: BTreeSet<String> = reported
        .iter()
        .filter(|k| current.contains(*k) || (k.contains(APP_FAILED) && !run.reached_every_app))
        .cloned()
        .collect();
    let new: Vec<&str> = run
        .problems
        .iter()
        .filter(|p| !reported.contains(&key(p)))
        .map(String::as_str)
        .collect();
    let sent = if new.is_empty() { Ok(()) } else { notify(&new) };
    if sent.is_ok() {
        keep.extend(current);
    }
    write_state(&state, &keep)?;
    sent
}

/// What the run printed. `ends_with_error`: it exited through main's error,
/// whose line may reach the journal after this process starts.
fn run_log(invocation: &str, ends_with_error: bool) -> Result<String> {
    let deadline = Instant::now() + JOURNAL_LAG;
    loop {
        let out = Command::new("journalctl")
            .args(["--user", "--no-pager", "-q", "-o", "cat"])
            .arg(format!("_SYSTEMD_INVOCATION_ID={invocation}"))
            .output()
            .context("run journalctl")?;
        if !out.status.success() {
            bail!(
                "journalctl: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let log = String::from_utf8_lossy(&out.stdout).into_owned();
        if !ends_with_error
            || log.lines().any(|l| l.starts_with("Error: "))
            || Instant::now() >= deadline
        {
            return Ok(log);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

struct FailedRun {
    /// One line each, without credentials.
    problems: Vec<String>,
    /// Else an app missing from `problems` may still be broken.
    reached_every_app: bool,
}

impl FailedRun {
    fn parse(log: &str, result: &str, status: &str) -> Self {
        let mut problems: Vec<String> = log
            .lines()
            .filter(|l| l.contains(APP_FAILED))
            .map(redact)
            .collect();
        let error = log
            .lines()
            .skip_while(|l| !l.starts_with("Error: "))
            .collect::<Vec<_>>()
            .join(" ");
        let error = redact(&error);
        let finished = error.ends_with(RUN_FAILED) && !problems.is_empty();
        if !finished {
            problems.push(if result != "exit-code" {
                format!("nebula rag sync did not finish: {result}")
            } else if error.is_empty() {
                format!("nebula rag sync exited with status {status}")
            } else {
                error
            });
        }
        Self {
            problems,
            reached_every_app: finished && !log.lines().any(|l| l.contains(APP_PAUSED)),
        }
    }
}

/// `text` without URL userinfo, query values and authorization credentials,
/// its whitespace collapsed.
fn redact(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut after_scheme = false;
    for word in cut_authorization(text).split_whitespace() {
        let credential =
            after_scheme && (word.len() >= 16 || word.contains(|c: char| c.is_ascii_digit()));
        out.push(if credential {
            "***".into()
        } else {
            redact_url(word)
        });
        let last = word
            .rsplit(|c: char| !c.is_ascii_alphanumeric())
            .find(|w| !w.is_empty())
            .unwrap_or_default();
        after_scheme = ["bearer", "basic"].contains(&last.to_ascii_lowercase().as_str());
    }
    out.join(" ")
}

/// Everything after `Authorization:` goes: where the credential ends
/// depends on its scheme.
fn cut_authorization(text: &str) -> String {
    const HEADER: &str = "authorization";
    let lower = text.to_ascii_lowercase();
    for (start, _) in lower.match_indices(HEADER) {
        let end = start + HEADER.len();
        let value = text[end..].trim_start_matches(['"', '\'', '\\', ' ']);
        if value.starts_with([':', '=']) {
            return format!("{}: ***", &text[..end]);
        }
    }
    text.to_string()
}

fn redact_url(word: &str) -> String {
    // Up to the last `@`: a password may hold an unescaped `/`.
    let word = match (word.find("://"), word.rfind('@')) {
        // An `@` past a `?` may end a password or sit in the query: show neither.
        (Some(scheme), Some(at)) if scheme < at && word[..at].contains(['?', '#']) => {
            format!("{}://***", &word[..scheme])
        }
        (Some(scheme), Some(at)) if scheme < at => {
            format!("{}://***{}", &word[..scheme], &word[at..])
        }
        _ => word.to_string(),
    };
    let Some(query) = word.find(['?', '#']) else {
        return word;
    };
    let values: Vec<String> = word[query..]
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((name, _)) => format!("{name}=***"),
            None => pair.to_string(),
        })
        .collect();
    format!("{}{}", &word[..query], values.join("&"))
}

/// The identity of a problem: its text without what changes between two
/// occurrences. The app name stays whole, digits included.
fn key(problem: &str) -> String {
    match problem.split_once(APP_FAILED) {
        Some((app, error)) => format!("{app}{APP_FAILED}{}", mask(error)),
        None => mask(problem),
    }
}

/// Numbers (with their unit), dates, addresses and SHAs become `#`; status
/// codes stay.
fn mask(text: &str) -> String {
    let mut out = String::new();
    let mut previous = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if !c.is_ascii_alphanumeric() {
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(rest.len());
        let (word, tail) = rest.split_at(end);
        rest = tail;
        let number = word.bytes().all(|b| b.is_ascii_digit());
        let sha = word.len() >= 7
            && word.bytes().all(|b| b.is_ascii_hexdigit())
            && word.bytes().any(|b| b.is_ascii_digit());
        let volatile = sha || word.as_bytes()[0].is_ascii_digit();
        if !volatile || (number && CODE_WORDS.contains(&previous.as_str())) {
            out.push_str(word);
        } else {
            // `1m 30.5s` and `45s` are the same kind of value.
            let joined = out.trim_end_matches([' ', '.', ':', '-', '+']).len();
            if out[..joined].ends_with('#') {
                out.truncate(joined);
            } else {
                out.push('#');
            }
        }
        previous = word.to_ascii_lowercase();
    }
    out
}

fn notify(problems: &[&str]) -> Result<()> {
    let mut body = String::new();
    for (i, problem) in problems.iter().enumerate() {
        let text: String = problem.chars().take(MAX_TEXT).collect();
        if body.chars().count() + text.chars().count() > MAX_BODY {
            body.push_str(&format!("… and {} more", problems.len() - i));
            break;
        }
        body.push_str(&text);
        body.push('\n');
    }
    let st = Command::new("nh")
        .args(["notify", "--title", "nebula rag sync failed", "--body"])
        .arg(body.trim_end())
        .status()
        .context("run nh")?;
    if !st.success() {
        bail!("nh notify failed ({st}); the next failed sync tries again");
    }
    Ok(())
}

fn read_state(path: &Path) -> Result<BTreeSet<String>> {
    match std::fs::read(path) {
        // Not text: corrupt, and rewritten after this run.
        Ok(bytes) => Ok(String::from_utf8(bytes)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

fn write_state(path: &Path, keys: &BTreeSet<String>) -> Result<()> {
    let text: String = keys.iter().map(|k| format!("{k}\n")).collect();
    let tmp = path.with_extension("tmp");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, path))
        .with_context(|| format!("write {}", path.display()))
}
