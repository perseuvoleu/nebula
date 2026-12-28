use crate::pty::{render::ring_to_text, PtySession};
use crate::registry::Daemon;
use crate::wake::Wake;
use nebula_core::heartbeat::{
    Checkpoint, CheckpointState, HeartbeatReport, Queue, SilentAgent, TriggerReason,
};
use nebula_core::{Agent, AgentId, AgentStatus, Project, ProjectId, SessionRef, Worktree};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Display;
use std::fs;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const MAX_DIAGNOSTIC_CHARS: usize = 300;
const MAX_ERRORS: usize = 50;
/// Shorter silences are ordinary: a build or a test run prints nothing for
/// minutes. `NEBULA_SILENT_AFTER_MS` overrides it.
const SILENT_AFTER_MS: u64 = 10 * 60_000;

/// Local heartbeat observations shared with status clients.
pub struct Heartbeat {
    latest: RwLock<HeartbeatReport>,
    pending_wake: Mutex<Option<Wake>>,
    trigger: watch::Sender<TriggerReason>,
    /// The screen of each working session, as of the last pass.
    screens: Mutex<HashMap<AgentId, SeenScreen>>,
}

impl Default for Heartbeat {
    fn default() -> Self {
        Self {
            latest: RwLock::new(HeartbeatReport {
                acting: true,
                ..HeartbeatReport::default()
            }),
            pending_wake: Default::default(),
            trigger: watch::channel(TriggerReason::Trigger).0,
            screens: Default::default(),
        }
    }
}

impl Heartbeat {
    /// Queue an immediate scan. Concurrent requests coalesce to the latest reason.
    pub fn trigger(&self, reason: TriggerReason) {
        self.trigger.send_replace(reason);
    }

    /// Store a wake observation and trigger the pass that publishes it.
    pub(crate) fn wake(&self, observation: Wake) {
        let mut pending = self.pending_wake.lock().unwrap();
        *pending = Some(observation);
        self.trigger.send_replace(TriggerReason::Wake);
    }

    fn next_pass(
        &self,
        triggers: &mut watch::Receiver<TriggerReason>,
    ) -> (TriggerReason, Option<Wake>) {
        let mut pending = self.pending_wake.lock().unwrap();
        let reason = *triggers.borrow_and_update();
        match pending.take() {
            Some(wake) => (TriggerReason::Wake, Some(wake)),
            None => (reason, None),
        }
    }

    fn publish(&self, mut report: HeartbeatReport, wake: Option<Wake>) {
        if let Some(wake) = wake {
            wake.fill_report(&mut report);
        }
        *self.latest.write().unwrap() = report;
    }

    /// Snapshot of the last completed pass.
    pub fn report(&self) -> HeartbeatReport {
        self.latest.read().unwrap().clone()
    }
}

pub(crate) fn start(daemon: Arc<Daemon>) -> tokio::task::JoinHandle<()> {
    let mut triggers = daemon.heartbeat.trigger.subscribe();
    let period = crate::env_ms("NEBULA_HEARTBEAT_MS", 300_000).max(50);
    let policy = crate::heartbeat_actions::Policy::from_env();
    tokio::spawn(async move {
        let mut pass: (_, Option<Wake>) = (TriggerReason::Boot, None);
        let mut ledger = crate::heartbeat_actions::Ledger::default();
        loop {
            let (reason, wake) = pass;
            let started = Instant::now();
            let d = daemon.clone();
            match tokio::task::spawn_blocking(move || observe(&d, reason)).await {
                Ok((mut report, workers)) => {
                    let act = crate::heartbeat_actions::act(
                        &daemon,
                        &mut ledger,
                        &policy,
                        &mut report,
                        &workers,
                    );
                    tokio::select! {
                        _ = daemon.shutdown.cancelled() => break,
                        _ = act => {}
                    }
                    report.last_pass_ms = Some(millis(SystemTime::now()));
                    report.duration_ms = started.elapsed().as_millis() as u64;
                    daemon.heartbeat.publish(report, wake);
                    daemon.poll_repetitions();
                }
                Err(e) => tracing::error!("heartbeat pass failed: {e}"),
            }
            pass = tokio::select! {
                _ = daemon.shutdown.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(period)) => (TriggerReason::Interval, None),
                _ = triggers.changed() => daemon.heartbeat.next_pass(&mut triggers),
            };
        }
    })
}

fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn bounded(mut text: String) -> String {
    if let Some((end, _)) = text.char_indices().nth(MAX_DIAGNOSTIC_CHARS) {
        text.truncate(end);
        text.push('…');
    }
    text
}

fn push_error(errors: &mut Vec<String>, path: &Path, e: impl Display) {
    errors.push(bounded(format!("{}: {e}", path.display())));
}

fn cap_errors(errors: &mut Vec<String>) {
    if errors.len() > MAX_ERRORS {
        let more = errors.len() - MAX_ERRORS;
        errors.truncate(MAX_ERRORS);
        errors.push(format!("+{more} more"));
    }
}

fn idle_since(prior: Option<u64>, status_changed_at: i64, now: u64) -> u64 {
    prior.map_or(now, |since| {
        since.max(u64::try_from(status_changed_at).unwrap_or(0))
    })
}

fn observe(
    daemon: &Daemon,
    reason: TriggerReason,
) -> (HeartbeatReport, crate::heartbeat_actions::Inputs) {
    let mut inputs = crate::heartbeat_actions::Inputs::default();
    let now = millis(SystemTime::now());
    let mut report = daemon.heartbeat.report();
    let previous = std::mem::take(&mut report.checkpoints);
    report.errors.clear();
    match daemon.store.load_tree() {
        Ok((projects, trees, agents, _)) => {
            inputs
                .revisions
                .extend(agents.iter().map(|a| (a.id.clone(), a.status_changed_at)));
            follow_screens(daemon, &agents, reason, now);
            let files = discover(&projects, &trees, &mut report.errors, &daemon.shutdown);
            let owners: HashMap<_, _> = trees.iter().map(|t| (&t.id, &t.project_id)).collect();
            let session = |id: &AgentId| daemon.session(&SessionRef::Agent(id.clone()));
            let local_trees: std::collections::HashSet<_> = trees
                .iter()
                .filter(|t| {
                    projects
                        .iter()
                        .any(|p| p.id == t.project_id && p.host.is_none())
                })
                .map(|t| &t.id)
                .collect();
            for agent in agents.iter().filter(|a| {
                a.spawned_by.is_some() && !a.archived && local_trees.contains(&a.worktree_id)
            }) {
                if let Some(pty) = session(&agent.id).filter(|p| !p.was_killed()) {
                    inputs.spawned.insert(
                        agent.id.clone(),
                        (agent.name.clone(), classify(agent, false, Some(pty))),
                    );
                }
            }
            for (path, candidates) in files {
                match observe_file(&path, &candidates, &owners, &agents, &session, now) {
                    Ok(Some(mut row)) => {
                        let prior = previous
                            .iter()
                            .find(|p| p.path == row.path && p.session_id == row.session_id);
                        if row.state == CheckpointState::Idle {
                            let changed = agents
                                .iter()
                                .find(|a| row.session_id.as_ref() == Some(&a.id))
                                .map_or(0, |a| a.status_changed_at);
                            row.idle_since_ms = Some(idle_since(
                                prior.and_then(|p| p.idle_since_ms),
                                changed,
                                now,
                            ));
                        }
                        row.last_action = prior.and_then(|p| p.last_action.clone());
                        report.checkpoints.push(row);
                    }
                    Ok(None) => {}
                    Err(e) => push_error(&mut report.errors, &path, e),
                }
            }
            inputs.workers = crate::heartbeat_actions::workers(&trees, &agents, &mut report);
        }
        Err(e) => {
            inputs.registry_failed = true;
            report.errors.push(bounded(format!("read registry: {e}")));
        }
    }
    cap_errors(&mut report.errors);
    report.pass_count += 1;
    report.last_trigger = Some(reason);
    (report, inputs)
}

/// Finished children that heartbeat resolves as owners of open local checkpoints.
pub(crate) fn open_queue_owners(
    daemon: &Daemon,
    finished: &HashSet<AgentId>,
) -> anyhow::Result<HashSet<AgentId>> {
    let (projects, trees, agents, _) = daemon.store.load_tree()?;
    let owners: HashMap<_, _> = trees.iter().map(|t| (&t.id, &t.project_id)).collect();
    let projects_with_finishes: HashSet<_> = agents
        .iter()
        .filter(|a| finished.contains(&a.id))
        .filter_map(|a| owners.get(&a.worktree_id).copied())
        .collect();
    if projects_with_finishes.is_empty() {
        return Ok(HashSet::new());
    }
    let files = discover(&projects, &trees, &mut Vec::new(), &daemon.shutdown);
    Ok(files
        .into_iter()
        .filter_map(|(path, candidates)| {
            if !candidates
                .iter()
                .any(|c| projects_with_finishes.contains(&c.project.id))
            {
                return None;
            }
            let (header, _) = read_checkpoint(&path).ok()??;
            if header.queue != Some(Queue::Open) {
                return None;
            }
            let (_, agent) =
                resolve_session(header.session.as_deref()?, &candidates, &owners, &agents).ok()?;
            finished.contains(&agent.id).then(|| agent.id.clone())
        })
        .collect())
}

pub(crate) fn current_state(daemon: &Daemon, agent: &Agent) -> CheckpointState {
    classify(
        agent,
        false,
        daemon.session(&SessionRef::Agent(agent.id.clone())),
    )
}

enum ChildScreen {
    Absent(SessionRef),
    Live(Arc<PtySession>, u64),
}

pub(crate) struct SettledChildren {
    revisions: crate::store::ChildRevisions,
    screens: Vec<ChildScreen>,
}

impl SettledChildren {
    /// Check that the same child rows and PTY output still support the continue.
    pub(crate) fn unchanged(&self, daemon: &Daemon, lead: &AgentId) -> anyhow::Result<bool> {
        Ok(daemon.store.child_revisions(lead)? == self.revisions
            && self.screens.iter().all(|screen| match screen {
                ChildScreen::Absent(session) => !daemon.is_alive(session),
                ChildScreen::Live(pty, end_seq) => {
                    daemon.current_pty(pty) && pty.end_seq() == *end_seq
                }
            }))
    }
}

pub(crate) fn settled_children(
    daemon: &Daemon,
    id: &AgentId,
) -> anyhow::Result<Option<SettledChildren>> {
    let agents = daemon.store.agents()?;
    let mut revisions = crate::store::ChildRevisions::new();
    let mut screens = Vec::new();
    for child in agents.iter().filter(|a| a.spawned_by.as_ref() == Some(id)) {
        let session = SessionRef::Agent(child.id.clone());
        let pty = daemon.session(&session);
        screens.push(match &pty {
            Some(pty) => ChildScreen::Live(pty.clone(), pty.end_seq()),
            None => ChildScreen::Absent(session),
        });
        if classify(child, false, pty) == CheckpointState::Busy {
            return Ok(None);
        }
        revisions.insert(
            child.id.clone(),
            (child.status_changed_at, child.status, child.archived),
        );
    }
    Ok(Some(SettledChildren { revisions, screens }))
}

struct Candidate<'a> {
    project: &'a Project,
    effort: String,
}

fn discover<'a>(
    projects: &'a [Project],
    trees: &[Worktree],
    errors: &mut Vec<String>,
    cancel: &CancellationToken,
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
            if cancel.is_cancelled() {
                return files;
            }
            let scratch = root.join(".scratch");
            let entries = match fs::read_dir(&scratch) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound && root.is_dir() => continue,
                Err(e) => {
                    push_error(errors, &scratch, e);
                    continue;
                }
            };
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        push_error(errors, &scratch, e);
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
                        ) && fs::symlink_metadata(&path).is_err() => {}
                    Err(e) => push_error(errors, &path, e),
                }
            }
        }
    }
    files
}

trait Screen {
    fn text(&self) -> String;
}

impl Screen for Arc<PtySession> {
    fn text(&self) -> String {
        let (cols, rows) = self.size();
        let (_, bytes) = self.snapshot(None);
        ring_to_text(&bytes, cols, rows, Some(40))
    }
}

impl Screen for &str {
    fn text(&self) -> String {
        (*self).into()
    }
}

fn resolve<'a, T>(
    matches: impl Iterator<Item = (T, &'a Agent)>,
) -> Result<(T, &'a Agent), &'static str> {
    let (mut live, mut archived): (Vec<_>, Vec<_>) = matches.partition(|(_, a)| !a.archived);
    if live.len() > 1 {
        return Err("ambiguous session");
    }
    archived.sort_by_key(|(_, a)| a.archived_at);
    live.pop()
        .or_else(|| archived.pop())
        .ok_or("session not found")
}

fn resolve_session<'a, 'b>(
    name: &str,
    candidates: &'a [Candidate<'b>],
    owners: &HashMap<&nebula_core::WorktreeId, &ProjectId>,
    agents: &'a [Agent],
) -> Result<(&'a Candidate<'b>, &'a Agent), &'static str> {
    let matches = agents.iter().filter_map(|a| {
        if a.id.as_str() != name && a.name != name {
            return None;
        }
        let owner = owners.get(&a.worktree_id)?;
        candidates
            .iter()
            .find(|c| &c.project.id == *owner)
            .map(|c| (c, a))
    });
    resolve(matches)
}

fn children_running<S: Screen>(
    lead: &AgentId,
    agents: &[Agent],
    session: &impl Fn(&AgentId) -> Option<S>,
) -> usize {
    agents
        .iter()
        .filter(|a| a.spawned_by.as_ref() == Some(lead))
        .filter(|a| classify(a, false, session(&a.id)) == CheckpointState::Busy)
        .count()
}

fn observe_file<S: Screen>(
    path: &Path,
    candidates: &[Candidate],
    owners: &HashMap<&nebula_core::WorktreeId, &ProjectId>,
    agents: &[Agent],
    session: &impl Fn(&AgentId) -> Option<S>,
    now: u64,
) -> io::Result<Option<Checkpoint>> {
    let Some((header, metadata)) = read_checkpoint(path)? else {
        return Ok(None);
    };
    let modified_ms = millis(metadata.modified()?);
    let mut candidate = &candidates[0];
    let mut state = match header.queue {
        Some(Queue::Done) => CheckpointState::Done,
        Some(Queue::Blocked) => CheckpointState::Blocked,
        _ => CheckpointState::Malformed {
            reason: header.reason.unwrap_or_default(),
        },
    };
    let mut session_id = None;
    let mut children = 0;
    if let Some(name) = &header.session {
        match resolve_session(name, candidates, owners, agents) {
            Ok((owner, agent)) => {
                candidate = owner;
                session_id = Some(agent.id.clone());
                let stale = now.saturating_sub(modified_ms) > 86_400_000;
                state = classify(agent, stale, session(&agent.id));
                children = children_running(&agent.id, agents, session);
            }
            Err(reason) => {
                state = CheckpointState::Malformed {
                    reason: reason.into(),
                }
            }
        }
    }
    Ok(Some(Checkpoint {
        path: path.to_string_lossy().into_owned(),
        modified_ms,
        effort: candidate.effort.clone(),
        project: candidate.project.name.clone(),
        project_id: candidate.project.id.clone(),
        queue: header.queue,
        session: header.session.map(bounded),
        session_id,
        state,
        warnings: header.warnings,
        idle_since_ms: None,
        children_running: children,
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

fn read_checkpoint(path: &Path) -> io::Result<Option<(Header, fs::Metadata)>> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::other("expected regular file"));
    }
    Ok(read_header(path)?.map(|header| (header, metadata)))
}

fn read_header(path: &Path) -> io::Result<Option<Header>> {
    let file = std::fs::File::open(path)?;
    let mut lines = io::BufReader::new(file).lines().take(10);
    let first = lines.next().transpose()?.unwrap_or_default();
    let mut h = Header::default();
    let first = first.trim_end();
    let Some(value) = first
        .strip_prefix("# ")
        .unwrap_or(first)
        .strip_prefix("Queue:")
    else {
        for line in lines {
            if line?.starts_with("Queue:") {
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
            h.reason = Some(bounded(format!("unknown Queue value: {value}")));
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
            h.reason = Some(bounded(format!(
                "line 2 is {key}; expected Session: <name or id>"
            )));
        }
    }
    Ok(Some(h))
}

fn activity(line: &str) -> bool {
    for group in line.split('(').skip(1) {
        if let Some((timer, _)) = group.split_once(" • esc to interrupt)") {
            if !timer.trim().is_empty()
                && timer.split_whitespace().all(|part| {
                    part.strip_suffix(['h', 'm', 's']).is_some_and(|digits| {
                        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                    })
                })
            {
                return true;
            }
        }
    }
    let Some(status) = line
        .trim_start()
        .strip_prefix(|c: char| "•●⏺·✢✳✶✻✽".contains(c) || ('⠁'..='⣿').contains(&c))
    else {
        return false;
    };
    ["Working", "Thinking", "Steering"].iter().any(|word| {
        status.trim_start().strip_prefix(word).is_some_and(|rest| {
            rest.is_empty()
                || rest.starts_with('…')
                || rest.starts_with("...")
                || rest
                    .trim_start()
                    .strip_prefix('(')
                    .is_some_and(|timer| timer.starts_with(|c: char| c.is_ascii_digit()))
        })
    })
}

fn classify(agent: &Agent, stale: bool, session: Option<impl Screen>) -> CheckpointState {
    use CheckpointState as S;
    if agent.archived {
        return S::Abandoned;
    }
    if stale {
        return S::Stale;
    }
    let Some(session) = session else {
        return S::Dead;
    };
    match agent.status {
        AgentStatus::NeedsFeedback => return S::NeedsFeedback,
        AgentStatus::Running => return S::Busy,
        _ => {}
    }
    for line in session
        .text()
        .lines()
        .rev()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(15)
    {
        if activity(line) {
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

/// What a working session's screen said, and the pass that first saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SeenScreen {
    words: String,
    since_ms: u64,
}

impl SeenScreen {
    fn next(prior: Option<&Self>, words: String, now: u64) -> Self {
        let since_ms = prior
            .filter(|p| p.words == words)
            .map_or(now, |p| p.since_ms);
        Self { words, since_ms }
    }

    fn silent(&self, now: u64, after_ms: u64) -> bool {
        now.saturating_sub(self.since_ms) >= after_ms
    }
}

/// The screen without what a stuck CLI keeps animating: spinner glyphs,
/// timers and token counters.
fn words(screen: &str) -> String {
    screen
        .split_whitespace()
        .filter(|word| !word.contains(|c: char| c.is_ascii_digit()))
        .map(|word| {
            word.chars()
                .filter(|c| c.is_alphabetic())
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The words on screen of a session in a turn; `None` when it is not working.
/// `classify` keeps calling it busy, since heartbeat actions follow that state.
fn working_screen(daemon: &Daemon, agent: &Agent) -> Option<String> {
    if agent.archived || agent.status != AgentStatus::Running {
        return None;
    }
    daemon
        .session(&SessionRef::Agent(agent.id.clone()))
        .filter(|pty| !pty.was_killed())
        .map(|pty| words(&pty.read_text(Some(40)).2))
}

fn follow_screens(daemon: &Daemon, agents: &[Agent], reason: TriggerReason, now: u64) {
    let mut screens = daemon.heartbeat.screens.lock().unwrap();
    if matches!(reason, TriggerReason::Wake) {
        // The machine slept, not the agents.
        screens.clear();
    }
    let seen = agents
        .iter()
        .filter_map(|agent| {
            let words = working_screen(daemon, agent)?;
            let screen = SeenScreen::next(screens.get(&agent.id), words, now);
            Some((agent.id.clone(), screen))
        })
        .collect();
    *screens = seen;
}

/// Working local sessions silent past the threshold, their screens read
/// again now so one that moved since the last pass is left out.
pub(crate) fn silent_agents(daemon: &Daemon) -> anyhow::Result<Vec<SilentAgent>> {
    let now = millis(SystemTime::now());
    let after_ms = crate::env_ms("NEBULA_SILENT_AFTER_MS", SILENT_AFTER_MS);
    let mut silent = daemon.heartbeat.screens.lock().unwrap().clone();
    silent.retain(|_, screen| screen.silent(now, after_ms));
    if silent.is_empty() {
        return Ok(Vec::new());
    }
    Ok(daemon
        .store
        .agents()?
        .into_iter()
        .filter_map(|agent| {
            let screen = silent.get(&agent.id)?;
            (working_screen(daemon, &agent)? == screen.words).then_some(SilentAgent {
                since_ms: screen.since_ms,
                session_id: agent.id,
                session: agent.name,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(id: &str, status: AgentStatus) -> Agent {
        serde_json::from_value(serde_json::json!({
            "id": id, "worktree_id": "w", "name": "lead", "status": status,
            "archived": false, "session_id": null, "sort_order": 0, "alive": true,
        }))
        .unwrap()
    }

    fn project(root: &Path) -> Project {
        serde_json::from_value(serde_json::json!({
            "id": "p", "name": "repo", "repo_path": root, "sort_order": 0,
            "divider_after": false, "divider_label": null,
            "divider_before": false, "divider_before_label": null,
        }))
        .unwrap()
    }

    #[test]
    fn open_queue_state_uses_liveness_and_current_prompt() {
        use AgentStatus::{Finished, NeedsFeedback, Running};
        use CheckpointState as S;
        let old_error = format!("API Error: old\n{}> ", "output\n".repeat(15));
        let mut archived = agent("a", Finished);
        archived.archived = true;
        assert_eq!(classify(&archived, true, None::<&str>), S::Abandoned);
        assert_eq!(
            classify(&agent("a", Finished), true, None::<&str>),
            S::Stale
        );
        assert_eq!(classify(&agent("a", Running), false, None::<&str>), S::Dead);
        for (status, screen, expected) in [
            (NeedsFeedback, "Working", S::NeedsFeedback),
            (Running, "> ", S::Busy),
            (Finished, "API Error: old\n• Working (12s)", S::Busy),
            (Finished, "• Working (3s • esc to interrupt)", S::Busy),
            (Finished, "● Thinking…", S::Busy),
            (Finished, "⠋ Working...", S::Busy),
            (Finished, "  • Steering", S::Busy),
            (Finished, "✻ Thinking…", S::Busy),
            (Finished, "(3s • esc to interrupt)", S::Busy),
            (Finished, "Press esc to interrupt the build.", S::Idle),
            (Finished, "• Working (from home) is fine.", S::Idle),
            (Finished, "> Thinking…", S::Idle),
            (Finished, "Steering", S::Idle),
            (Finished, "esc to interrupt", S::Idle),
            (Finished, "Working tree is clean\n> ", S::Idle),
            (
                Finished,
                "● Thinking about it, the fix is small.\n> ",
                S::Idle,
            ),
            (Finished, " ⎿ API Error: overloaded\n> ", S::ApiError),
            (Finished, "Connection error: timed out", S::ApiError),
            (Finished, &old_error, S::Idle),
            (Finished, "API Error: old\nError: build failed", S::Idle),
            (Finished, "The API Error banner was fixed", S::Idle),
        ] {
            assert_eq!(
                classify(&agent("a", status), false, Some(screen)),
                expected,
                "{status:?} {screen:?}"
            );
        }
    }

    #[test]
    fn a_ticking_spinner_is_silence_and_new_output_is_activity() {
        const MIN: u64 = 60_000;
        let at = |prior: Option<&SeenScreen>, screen: &str, minute: u64| {
            SeenScreen::next(prior, words(screen), minute * MIN)
        };
        let first = at(None, "● Bash(make)\n✻ Crunching… (59s · ↓ 980 tokens)", 0);
        let later = at(
            Some(&first),
            "● Bash(make)\n✢ Crunching… (9m 59s · ↓ 4.1k tokens)",
            10,
        );
        assert!(
            !later.silent(10 * MIN - 1, SILENT_AFTER_MS),
            "under the threshold"
        );
        assert!(
            later.silent(10 * MIN, SILENT_AFTER_MS),
            "only the spinner moved"
        );
        let moved = at(
            Some(&later),
            "● Bash(make)\n  ⎿ Compiling serde\n✻ Crunching… (12m 4s)",
            12,
        );
        assert!(
            !moved.silent(12 * MIN, SILENT_AFTER_MS),
            "a new line restarts the count"
        );
        assert!(moved.silent(22 * MIN, SILENT_AFTER_MS));
    }

    #[test]
    fn a_wake_reaches_status_only_through_its_own_pass() {
        let heartbeat = Heartbeat::default();
        let mut triggers = heartbeat.trigger.subscribe();
        heartbeat.wake(Wake {
            at: UNIX_EPOCH + Duration::from_secs(1_000),
            slept: Duration::from_secs(600),
            network: nebula_core::heartbeat::NetworkState::Reachable,
            wait: Duration::from_secs(2),
        });
        heartbeat.trigger(TriggerReason::Trigger);
        heartbeat.publish(HeartbeatReport::default(), None);
        assert_eq!(
            heartbeat.report().last_wake_ms,
            None,
            "an interval pass published the wake"
        );
        let (reason, wake) = heartbeat.next_pass(&mut triggers);
        assert!(matches!(reason, TriggerReason::Wake), "{reason:?}");
        heartbeat.publish(HeartbeatReport::default(), wake);
        let report = heartbeat.report();
        assert_eq!(report.last_wake_ms, Some(1_000_000));
        assert_eq!(report.sleep_duration_ms, Some(600_000));
        assert_eq!(report.network_wait_ms, Some(2_000));
    }

    #[test]
    fn idle_episode_restarts_after_a_turn_between_passes() {
        let t0 = 1_000_000_000;
        assert_eq!(idle_since(None, 0, t0), t0, "first idle pass");
        assert_eq!(idle_since(Some(t0), t0 as i64 - 500, t0 + 300_000), t0);
        assert_eq!(
            idle_since(Some(t0), 0, t0 + 300_000),
            t0,
            "unknown change time"
        );
        assert_eq!(
            idle_since(Some(t0), t0 as i64 + 180_000, t0 + 300_000),
            t0 + 180_000,
            "turn between passes"
        );
    }

    #[test]
    fn children_running_counts_live_children_that_work() {
        use AgentStatus::{Finished, Running};
        let lead = AgentId("lead".into());
        let child = |id: &str, status, archived, by: &AgentId| {
            let mut a = agent(id, status);
            a.archived = archived;
            a.spawned_by = Some(by.clone());
            a
        };
        let other = AgentId("other".into());
        let agents = [
            child("pi", Finished, false, &lead),
            child("claude", Running, false, &lead),
            child("done", Finished, false, &lead),
            child("dead", Running, false, &lead),
            child("archived", Running, true, &lead),
            child("foreign", Running, false, &other),
        ];
        let screens: HashMap<&str, &str> = [
            ("pi", "• Working (12s)"),
            ("claude", "> "),
            ("done", "Press esc to interrupt the build."),
            ("archived", "> "),
            ("foreign", "> "),
        ]
        .into();
        let session = |id: &AgentId| screens.get(id.as_str()).copied();
        assert_eq!(children_running(&lead, &agents, &session), 2);
    }

    #[test]
    fn session_resolves_among_unarchived_rows_first() {
        use AgentStatus::Finished;
        let named = |id: &str, archived: bool, archived_at: i64| {
            let mut a = agent(id, Finished);
            a.archived = archived;
            a.archived_at = archived_at;
            a
        };
        let pick = |agents: &[Agent]| {
            resolve(agents.iter().map(|a| ((), a))).map(|(_, a)| a.id.as_str().to_owned())
        };
        let old = named("old", true, 1);
        let newer = named("newer", true, 2);
        let live = named("live", false, 0);
        assert_eq!(pick(&[old.clone(), live.clone()]), Ok("live".into()));
        assert_eq!(pick(&[old.clone(), newer.clone()]), Ok("newer".into()));
        assert_eq!(
            pick(&[live.clone(), live.clone()]),
            Err("ambiguous session")
        );
        assert_eq!(pick(&[]), Err("session not found"));
        assert_eq!(
            classify(&old, false, None::<&str>),
            CheckpointState::Abandoned
        );
    }

    #[test]
    fn discovery_reports_dangling_checkpoints_and_caps_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let scratch = tmp.path().join(".scratch");
        let dangling = scratch.join("dangling");
        std::fs::create_dir_all(&dangling).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("gone"), dangling.join("orchestration.md"))
            .unwrap();
        std::fs::create_dir_all(scratch.join("notes")).unwrap();
        let projects = [project(tmp.path())];
        let mut errors = Vec::new();
        let files = discover(&projects, &[], &mut errors, &CancellationToken::new());
        assert!(files.is_empty());
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("dangling"), "{errors:?}");

        let mut errors: Vec<String> = (0..60).map(|i| i.to_string()).collect();
        cap_errors(&mut errors);
        assert_eq!(errors.len(), MAX_ERRORS + 1);
        assert_eq!(errors.last().unwrap(), "+10 more");
    }

    #[test]
    fn a_cancelled_pass_stops_before_the_next_root() {
        let tmp = tempfile::tempdir().unwrap();
        let effort = tmp.path().join(".scratch/e");
        std::fs::create_dir_all(&effort).unwrap();
        std::fs::write(effort.join("orchestration.md"), "Queue: done").unwrap();
        let projects = [project(tmp.path())];
        let cancel = CancellationToken::new();
        assert_eq!(discover(&projects, &[], &mut Vec::new(), &cancel).len(), 1);
        cancel.cancel();
        assert!(discover(&projects, &[], &mut Vec::new(), &cancel).is_empty());
    }

    #[test]
    fn malformed_checkpoint_bounds_the_reported_session_selector() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("orchestration.md");
        let prefix = "界".repeat(300);
        fs::write(&file, format!("Queue: open\nSession: {prefix}missing")).unwrap();
        let candidate = Candidate {
            project: &project(dir.path()),
            effort: "effort".into(),
        };
        let row = observe_file(
            &file,
            &[candidate],
            &HashMap::new(),
            &[],
            &|_| None::<&str>,
            0,
        )
        .unwrap()
        .unwrap();
        assert!(matches!(row.state, CheckpointState::Malformed { .. }));
        assert_eq!(row.session, Some(format!("{prefix}…")));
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
        let long = read(&format!("Queue: {}", "x".repeat(5000)))
            .unwrap()
            .reason
            .unwrap();
        assert!(
            long.chars().count() <= MAX_DIAGNOSTIC_CHARS + 1,
            "{}",
            long.len()
        );
        assert!(read("heading\nQueue: open").unwrap().reason.is_some());
        assert!(read("intro\n# Queue: design notes").is_none());
        assert!(read(&format!("{}Queue: done", "text\n".repeat(10))).is_none());
    }
}
