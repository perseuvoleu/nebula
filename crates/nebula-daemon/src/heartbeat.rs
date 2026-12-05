use crate::registry::Daemon;
use nebula_core::heartbeat::{Checkpoint, CheckpointState, HeartbeatReport, Queue, TriggerReason};
use nebula_core::{Agent, AgentStatus, Project, ProjectId, SessionRef, Worktree};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

/// Local heartbeat observations shared with status clients.
pub struct Heartbeat {
    latest: RwLock<HeartbeatReport>,
    trigger: watch::Sender<TriggerReason>,
}

impl Default for Heartbeat {
    fn default() -> Self {
        Self {
            latest: RwLock::default(),
            trigger: watch::channel(TriggerReason::Trigger).0,
        }
    }
}

impl Heartbeat {
    /// Queue an immediate scan. Concurrent requests coalesce to the latest reason.
    pub fn trigger(&self, reason: TriggerReason) {
        self.trigger.send_replace(reason);
    }

    /// Snapshot of the last completed pass.
    pub fn report(&self) -> HeartbeatReport {
        self.latest.read().unwrap().clone()
    }
}

pub(crate) fn start(daemon: Arc<Daemon>) {
    let mut triggers = daemon.heartbeat.trigger.subscribe();
    let period = std::env::var("NEBULA_HEARTBEAT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(300_000)
        .max(50);
    tokio::spawn(async move {
        let mut reason = TriggerReason::Boot;
        loop {
            let d = daemon.clone();
            let pass = tokio::task::spawn_blocking(move || observe(&d, reason));
            tokio::select! {
                _ = daemon.shutdown.cancelled() => break,
                result = pass => match result {
                    Ok(report) => *daemon.heartbeat.latest.write().unwrap() = report,
                    Err(e) => tracing::error!("heartbeat pass failed: {e}"),
                },
            }
            reason = tokio::select! {
                _ = daemon.shutdown.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(period)) => TriggerReason::Interval,
                _ = triggers.changed() => *triggers.borrow_and_update(),
            };
        }
    });
}

fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn observe(daemon: &Daemon, reason: TriggerReason) -> HeartbeatReport {
    let started = Instant::now();
    let now = millis(SystemTime::now());
    let mut report = daemon.heartbeat.report();
    let previous = std::mem::take(&mut report.checkpoints);
    report.errors.clear();
    match daemon.store.load_tree() {
        Ok((projects, trees, agents, _)) => {
            let files = discover(&projects, &trees, &mut report.errors);
            let owners: HashMap<_, _> = trees.iter().map(|t| (&t.id, &t.project_id)).collect();
            for (path, candidates) in files {
                let observed = observe_file(&path, &candidates, &owners, &agents, daemon, now);
                match observed {
                    Ok(Some(mut row)) => {
                        let prior = previous
                            .iter()
                            .find(|p| p.path == path && p.session_id == row.session_id);
                        if row.state == CheckpointState::Idle {
                            row.idle_since_ms =
                                Some(prior.and_then(|p| p.idle_since_ms).unwrap_or(now));
                        }
                        row.last_action = prior.and_then(|p| p.last_action.clone());
                        report.checkpoints.push(row);
                    }
                    Ok(None) => {}
                    Err(e) => report.errors.push(format!("{}: {e}", path.display())),
                }
            }
        }
        Err(e) => report.errors.push(format!("read registry: {e}")),
    }
    report.last_pass_ms = Some(millis(SystemTime::now()));
    report.duration_ms = started.elapsed().as_millis() as u64;
    report.pass_count += 1;
    report.last_trigger = Some(reason);
    report
}

struct Candidate<'a> {
    project: &'a Project,
    effort: String,
}

fn discover<'a>(
    projects: &'a [Project],
    trees: &[Worktree],
    errors: &mut Vec<String>,
) -> BTreeMap<PathBuf, Vec<Candidate<'a>>> {
    let mut files = BTreeMap::new();
    for project in projects.iter().filter(|p| p.host.is_none()) {
        let roots: BTreeSet<_> = trees
            .iter()
            .filter(|t| t.project_id == project.id)
            .map(|t| &t.path)
            .chain(std::iter::once(&project.repo_path))
            .collect();
        for root in roots {
            let scratch = root.join(".scratch");
            let entries = match fs::read_dir(&scratch) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound && root.is_dir() => continue,
                Err(e) => {
                    errors.push(format!("{}: {e}", scratch.display()));
                    continue;
                }
            };
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        errors.push(format!("{}: {e}", scratch.display()));
                        continue;
                    }
                };
                let path = entry.path().join("orchestration.md");
                match path.canonicalize() {
                    Ok(path) => {
                        let owners: &mut Vec<Candidate> = files.entry(path).or_default();
                        if !owners.iter().any(|c| c.project.id == project.id) {
                            owners.push(Candidate {
                                project,
                                effort: entry.file_name().to_string_lossy().into_owned(),
                            });
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) => {}
                    Err(e) => errors.push(format!("{}: {e}", path.display())),
                }
            }
        }
    }
    files
}

fn observe_file(
    path: &Path,
    candidates: &[Candidate],
    owners: &HashMap<&nebula_core::WorktreeId, &ProjectId>,
    agents: &[Agent],
    daemon: &Daemon,
    now: u64,
) -> io::Result<Option<Checkpoint>> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::other("expected regular file"));
    }
    let Some(header) = read_header(path)? else {
        return Ok(None);
    };
    let modified_ms = millis(metadata.modified()?);
    let mut candidate = &candidates[0];
    let mut reason = header.reason;
    let mut state = match header.queue {
        Some(Queue::Done) => CheckpointState::Done,
        Some(Queue::Blocked) => CheckpointState::Blocked,
        _ => CheckpointState::Malformed,
    };
    let mut session_id = None;
    let mut children_running = 0;
    if let Some(name) = &header.session {
        let mut matches = agents.iter().filter_map(|a| {
            if a.id.as_str() != name && &a.name != name {
                return None;
            }
            let owner = owners.get(&a.worktree_id)?;
            candidates
                .iter()
                .find(|c| &c.project.id == *owner)
                .map(|c| (c, a))
        });
        match (matches.next(), matches.next()) {
            (Some((owner, agent)), None) => {
                candidate = owner;
                session_id = Some(agent.id.clone());
                let live = daemon.session(&SessionRef::Agent(agent.id.clone()));
                let stale = now.saturating_sub(modified_ms) > 86_400_000;
                let screen = live.map(|pty| {
                    if agent.archived
                        || stale
                        || matches!(
                            agent.status,
                            AgentStatus::Running | AgentStatus::NeedsFeedback
                        )
                    {
                        return String::new();
                    }
                    let (cols, rows) = pty.size();
                    let (_, bytes) = pty.snapshot(None);
                    let mut parser = vt100::Parser::new(rows, cols, 0);
                    parser.process(&bytes);
                    parser.screen().contents()
                });
                state = classify(agent.archived, stale, agent.status, screen.as_deref());
                children_running = agents
                    .iter()
                    .filter(|a| {
                        a.spawned_by.as_ref() == Some(&agent.id)
                            && !a.archived
                            && a.status == AgentStatus::Running
                            && daemon.is_alive(&SessionRef::Agent(a.id.clone()))
                    })
                    .count();
            }
            (None, _) => reason = Some("session not found".into()),
            _ => reason = Some("ambiguous session".into()),
        }
    }
    Ok(Some(Checkpoint {
        path: path.into(),
        modified_ms,
        effort: candidate.effort.clone(),
        project: candidate.project.name.clone(),
        project_id: candidate.project.id.clone(),
        queue: header.queue,
        session: header.session,
        session_id,
        state,
        reason,
        warnings: header.warnings,
        idle_since_ms: None,
        children_running,
        last_action: None,
    }))
}

#[derive(Default, Debug)]
struct Header {
    queue: Option<Queue>,
    session: Option<String>,
    reason: Option<String>,
    warnings: Vec<String>,
}

fn queue_line(line: &str) -> Option<&str> {
    line.strip_prefix("# ")
        .unwrap_or(line)
        .strip_prefix("Queue:")
}

fn read_header(path: &Path) -> io::Result<Option<Header>> {
    let file = std::fs::File::open(path)?;
    let mut lines = io::BufReader::new(file).lines().take(10);
    let first = lines.next().transpose()?.unwrap_or_default();
    let mut h = Header::default();
    let Some(value) = queue_line(first.trim_end()) else {
        for line in lines {
            if queue_line(&line?).is_some() {
                h.reason = Some("Queue not on line 1".into());
                return Ok(Some(h));
            }
        }
        return Ok(None);
    };
    let value = value.trim_start_matches(' ');
    let end = value
        .find(|c: char| !c.is_alphanumeric() && c != '_')
        .unwrap_or(value.len());
    h.queue = Some(match &value[..end] {
        "open" => Queue::Open,
        "blocked" => Queue::Blocked,
        "done" => Queue::Done,
        "closed" => {
            h.warnings.push("use done".into());
            Queue::Done
        }
        _ => {
            h.reason = Some(format!("unknown Queue value: {value}"));
            return Ok(Some(h));
        }
    });
    if end < value.len() {
        h.warnings.push("trailing text".into());
    }
    if h.queue == Some(Queue::Open) {
        let line = lines.next().transpose()?.unwrap_or_default();
        h.session = line
            .strip_prefix("Session:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if h.session.is_none() {
            let key = if line.trim().is_empty() {
                "empty"
            } else if line.starts_with('#') {
                "heading"
            } else {
                line.split_inclusive(':').next().unwrap_or(&line)
            };
            h.reason = Some(format!("line 2 is {key}; expected Session: <name or id>"));
        }
    }
    Ok(Some(h))
}

fn classify(
    archived: bool,
    stale: bool,
    status: AgentStatus,
    screen: Option<&str>,
) -> CheckpointState {
    use CheckpointState as S;
    if archived {
        return S::Abandoned;
    }
    if stale {
        return S::Stale;
    }
    let Some(screen) = screen else { return S::Dead };
    match status {
        AgentStatus::NeedsFeedback => return S::NeedsFeedback,
        AgentStatus::Running => return S::Busy,
        _ => {}
    }
    for line in screen
        .lines()
        .rev()
        .take(40)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(15)
    {
        let prompt = line.trim_start_matches(|c: char| !c.is_alphanumeric());
        if line.contains("esc to interrupt")
            || ["Working", "Thinking", "Steering"].iter().any(|word| {
                prompt
                    .strip_prefix(word)
                    .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
            })
        {
            return S::Busy;
        }
        let error = line.trim_start_matches(|c: char| c.is_whitespace() || "⎿●⏺".contains(c));
        if error.starts_with("API Error")
            || error.to_ascii_lowercase().starts_with("connection error")
        {
            return S::ApiError;
        }
        if error
            .split_once("Error")
            .is_some_and(|(lead, _)| lead.chars().all(|c| c.is_ascii_alphabetic() || c == ' '))
        {
            return S::Idle;
        }
    }
    S::Idle
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_queue_state_uses_liveness_and_current_prompt() {
        use AgentStatus::{Finished, NeedsFeedback, Running};
        use CheckpointState as S;
        let old_error = format!("API Error: old\n{}> ", "output\n".repeat(15));
        for (archived, stale, status, screen, expected) in [
            (true, true, Finished, None, S::Abandoned),
            (false, true, Finished, None, S::Stale),
            (false, false, Running, None, S::Dead),
            (
                false,
                false,
                NeedsFeedback,
                Some("Working"),
                S::NeedsFeedback,
            ),
            (false, false, Running, Some("> "), S::Busy),
            (
                false,
                false,
                Finished,
                Some("API Error: old\nWorking (12s)"),
                S::Busy,
            ),
            (false, false, Finished, Some("● Thinking…"), S::Busy),
            (false, false, Finished, Some("Steering"), S::Busy),
            (false, false, Finished, Some("esc to interrupt"), S::Busy),
            (
                false,
                false,
                Finished,
                Some(" ⎿ API Error: overloaded\n> "),
                S::ApiError,
            ),
            (
                false,
                false,
                Finished,
                Some("Connection error: timed out"),
                S::ApiError,
            ),
            (false, false, Finished, Some(&old_error), S::Idle),
            (
                false,
                false,
                Finished,
                Some("API Error: old\nError: build failed"),
                S::Idle,
            ),
            (
                false,
                false,
                Finished,
                Some("The API Error banner was fixed"),
                S::Idle,
            ),
        ] {
            assert_eq!(
                classify(archived, stale, status, screen),
                expected,
                "{status:?} {screen:?}"
            );
        }
    }

    #[test]
    fn checkpoint_headers_use_the_first_two_lines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("orchestration.md");
        let read = |s: &str| {
            std::fs::write(&file, s).unwrap();
            read_header(&file).unwrap()
        };
        let open = read("# Queue: open (pending)\r\nSession: Build Lead\r\n").unwrap();
        assert_eq!(open.queue, Some(Queue::Open));
        assert_eq!(open.session.as_deref(), Some("Build Lead"));
        assert!(!open.warnings.is_empty());
        let closed = read("Queue: closed").unwrap();
        assert_eq!(closed.queue, Some(Queue::Done));
        assert!(!closed.warnings.is_empty());
        assert_eq!(read("Queue: blocked").unwrap().queue, Some(Queue::Blocked));
        for key in ["Host:", "Path:", "# heading", ""] {
            let input = format!("Queue: open\n{key}\nSession: wrong");
            let h = read(&input).unwrap();
            assert!(h.session.is_none());
            let diagnostic = h.reason.unwrap();
            let kind = match key {
                "" => "empty",
                "# heading" => "heading",
                key => key,
            };
            assert!(diagnostic.contains(kind), "{diagnostic}");
        }
        assert!(read("Queue: opened").unwrap().reason.is_some());
        assert!(read("heading\nQueue: open").unwrap().reason.is_some());
        assert!(read(&format!("{}Queue: done", "text\n".repeat(10))).is_none());
    }
}
