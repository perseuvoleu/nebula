use crate::pty::PtySession;
use crate::registry::Daemon;
use nebula_core::heartbeat::{
    ActionKind, ActionOutcome, Checkpoint, CheckpointState, HeartbeatAction, HeartbeatReport, Queue,
};
use nebula_core::{AgentId, AgentStatus, SessionRef};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const API_NUDGE: &str =
    "[heartbeat] The last turn ended on a connection/API error. Continue from where you stopped.";

/// Tunables, read once per daemon from the shell heartbeat's variables.
pub(crate) struct Policy {
    pub idle_ms: u64,
    /// Gap before each API-error nudge, from the episode start or the previous nudge.
    pub api_backoff_ms: Vec<u64>,
    pub restart_wait: Duration,
}

impl Policy {
    pub fn from_env() -> Self {
        let milliseconds = |value: &str| {
            let ms = value
                .trim()
                .parse::<u64>()
                .ok()
                .and_then(|v| v.checked_mul(1000));
            if ms.is_none() {
                tracing::warn!(value, "invalid heartbeat duration in seconds");
            }
            ms
        };
        let duration = |name, default| {
            std::env::var(name)
                .ok()
                .and_then(|v| milliseconds(&v))
                .unwrap_or(default)
        };
        let api_backoff_ms = std::env::var("NEBULA_HEARTBEAT_API_BACKOFF_SECONDS")
            .ok()
            .and_then(|v| v.split(',').map(milliseconds).collect::<Option<Vec<_>>>())
            .unwrap_or_else(|| vec![120_000, 300_000, 900_000, 1_800_000]);
        Self {
            idle_ms: duration("NEBULA_HEARTBEAT_IDLE_SECONDS", 1_200_000),
            api_backoff_ms,
            restart_wait: Duration::from_millis(duration("NEBULA_HEARTBEAT_RESTART_WAIT", 20_000)),
        }
    }
}

/// A worker named by a contract under the checkpoint's prompts directory.
#[derive(Clone, Debug)]
pub(crate) struct Worker {
    pub contract: PathBuf,
    pub name: String,
    pub minutes: u64,
    pub ticket: String,
    pub running: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    Continue,
    Restart,
    ApiNudge {
        attempt: usize,
    },
    BudgetNote {
        worker: String,
        minutes: u64,
        ticket: String,
        contract: PathBuf,
    },
}

struct ApiEpisode {
    since_ms: u64,
    sent: usize,
}

/// What earlier passes did, kept in daemon memory by the pass loop.
#[derive(Default)]
pub(crate) struct Ledger {
    api: HashMap<AgentId, ApiEpisode>,
    kicks: HashMap<AgentId, HeartbeatAction>,
    restarts: HashMap<AgentId, u32>,
    waiting: HashSet<AgentId>,
    budget_seen: HashMap<(PathBuf, String), u64>,
    budget_noted: HashSet<(PathBuf, String)>,
}

impl Ledger {
    fn observe(&mut self, rows: &mut [Checkpoint], inputs: &Inputs, now: u64) {
        use CheckpointState as S;
        let mut errors: HashSet<_> = inputs
            .spawned
            .iter()
            .filter(|(_, (_, state))| *state == S::ApiError)
            .map(|(id, _)| id.clone())
            .collect();
        let mut dead = HashSet::new();
        let mut waiting = HashSet::new();
        for row in rows {
            let Some(id) = &row.session_id else {
                continue;
            };
            match row.state {
                S::Idle if row.children_running > 0 => {
                    row.state = S::WaitingOnChildren;
                    row.idle_since_ms = None;
                    waiting.insert(id.clone());
                }
                S::Idle if self.waiting.contains(id) => {
                    row.idle_since_ms = Some(now);
                    self.kicks.remove(id);
                }
                S::Busy | S::Dead => {
                    self.kicks.remove(id);
                    if row.state == S::Dead {
                        dead.insert(id.clone());
                    }
                }
                S::ApiError => {
                    errors.insert(id.clone());
                }
                _ => {}
            }
        }
        self.waiting = waiting;
        self.restarts.retain(|id, _| dead.contains(id));
        self.kicks.retain(|id, kick| {
            inputs
                .revisions
                .get(id)
                .is_some_and(|changed| *changed <= kick.at_ms as i64)
        });
        self.api.retain(|id, _| errors.contains(id));
        for id in errors {
            self.api.entry(id).or_insert(ApiEpisode {
                since_ms: now,
                sent: 0,
            });
        }
    }

    fn nudge_due(&self, id: &AgentId, policy: &Policy, now: u64) -> Option<usize> {
        let episode = self.api.get(id)?;
        let gap = policy.api_backoff_ms.iter().take(4).nth(episode.sent)?;
        (now.saturating_sub(episode.since_ms) >= *gap).then_some(episode.sent + 1)
    }

    fn api_sent(&mut self, id: &AgentId, now: u64) {
        if let Some(episode) = self.api.get_mut(id) {
            episode.sent += 1;
            episode.since_ms = now;
        }
    }
}

/// The one action this pass takes for an observed open queue. Also records
/// what the pass saw: API-error episodes, worker clocks, and waiting leads.
pub(crate) fn decide(
    row: &mut Checkpoint,
    workers: &[Worker],
    ledger: &mut Ledger,
    policy: &Policy,
    now: u64,
) -> Option<Plan> {
    use CheckpointState as S;
    let id = row.session_id.clone()?;
    if row.queue != Some(Queue::Open) {
        return None;
    }
    if matches!(row.state, S::Stale | S::Abandoned | S::Malformed { .. }) {
        return None;
    }
    let mut due = None;
    for w in workers {
        let key = (w.contract.clone(), w.name.clone());
        if !w.running || ledger.budget_noted.contains(&key) {
            continue;
        }
        let seen = *ledger.budget_seen.entry(key).or_insert(now);
        if due.is_none() && now.saturating_sub(seen) > w.minutes * 60_000 {
            due = Some(Plan::BudgetNote {
                worker: w.name.clone(),
                minutes: w.minutes,
                ticket: w.ticket.clone(),
                contract: w.contract.clone(),
            });
        }
    }
    match &row.state {
        S::Dead => return Some(Plan::Restart),
        S::Idle if row.children_running == 0 => {
            let can_kick = ledger.kicks.get(&id).is_none_or(|kick| {
                kick.outcome != ActionOutcome::Sent
                    && kick.attempts < 2
                    && now.saturating_sub(kick.at_ms) >= policy.idle_ms
            });
            if can_kick
                && row
                    .idle_since_ms
                    .is_some_and(|since| now.saturating_sub(since) >= policy.idle_ms)
            {
                return Some(Plan::Continue);
            }
        }
        S::ApiError => {
            if let Some(attempt) = ledger.nudge_due(&id, policy, now) {
                return Some(Plan::ApiNudge { attempt });
            }
        }
        S::NeedsFeedback => return None,
        _ => {}
    }
    due
}

fn millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Workers of every actionable open queue, keyed by its lead. Runs on a blocking worker.
pub(crate) fn workers(daemon: &Daemon, report: &HeartbeatReport) -> HashMap<AgentId, Vec<Worker>> {
    let mut out = HashMap::new();
    let Ok((_, trees, agents, _)) = daemon.store.load_tree() else {
        return out;
    };
    for row in &report.checkpoints {
        let Some(lead) = row.session_id.clone() else {
            continue;
        };
        if row.queue != Some(Queue::Open) {
            continue;
        }
        let Some(dir) = Path::new(&row.path).parent().map(|p| p.join("prompts")) else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut contracts: Vec<_> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("-contract.md"))
            })
            .collect();
        contracts.sort();
        let list: Vec<Worker> = contracts
            .into_iter()
            .filter_map(|contract| {
                let (name, minutes) = read_contract(&contract)?;
                let running = agents.iter().any(|a| {
                    (a.name == name || a.id.as_str() == name)
                        && !a.archived
                        && a.status == AgentStatus::Running
                        && trees
                            .iter()
                            .any(|t| t.id == a.worktree_id && t.project_id == row.project_id)
                });
                let ticket = contract
                    .file_name()?
                    .to_str()?
                    .trim_end_matches("-contract.md")
                    .to_string();
                Some(Worker {
                    contract,
                    name,
                    minutes,
                    ticket,
                    running,
                })
            })
            .collect();
        out.insert(lead, list);
    }
    out
}

fn read_contract(path: &Path) -> Option<(String, u64)> {
    const LIMIT: u64 = 64 * 1024;
    let read = || -> std::io::Result<String> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > LIMIT {
            return Err(std::io::Error::other(
                "expected regular contract of at most 64 KiB",
            ));
        }
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT {
            return Err(std::io::Error::other("contract exceeds 64 KiB"));
        }
        String::from_utf8(bytes).map_err(std::io::Error::other)
    };
    let text = read()
        .inspect_err(|e| tracing::warn!(path = %path.display(), error = %e, "ignoring contract"))
        .ok()?;
    parse_contract(&text)
}

/// The worker's `Session:` and the minutes of `Budget:`: `worker N`, else its first number.
fn parse_contract(text: &str) -> Option<(String, u64)> {
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.trim_end_matches('\r').strip_prefix(key))
            .map(str::trim)
    };
    let name = field("Session:").filter(|s| !s.is_empty())?;
    let budget = field("Budget:")?;
    let source = budget
        .split_once("worker ")
        .map(|(_, rest)| rest)
        .filter(|s| s.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(budget);
    let digits = source.trim_start_matches(|c: char| !c.is_ascii_digit());
    let digits = digits.split(|c: char| !c.is_ascii_digit()).next()?;
    let minutes = digits
        .parse::<u64>()
        .ok()
        .filter(|v| v.checked_mul(60_000).is_some());
    if minutes.is_none() {
        tracing::warn!(name, "invalid or oversized worker budget");
    }
    let minutes = minutes?;
    Some((name.to_string(), minutes))
}

fn continue_prompt(path: &str) -> String {
    format!(
        "[heartbeat] Your turn ended while the queue is still open. Read {path} and continue from its latest entry. End only on Queue: done or Queue: blocked with the reason written down."
    )
}

#[derive(Default)]
pub(crate) struct Inputs {
    pub spawned: std::collections::BTreeMap<AgentId, (String, CheckpointState)>,
    pub revisions: HashMap<AgentId, i64>,
    pub workers: HashMap<AgentId, Vec<Worker>>,
}

enum Predicate<'a> {
    Idle(i64),
    ApiError,
    Budget(&'a str, &'a nebula_core::ProjectId),
    Revived,
}

impl Predicate<'_> {
    fn holds(&self, daemon: &Daemon, id: &AgentId) -> anyhow::Result<bool> {
        let Some(agent) = daemon.store.get_agent(id)? else {
            return Ok(false);
        };
        let state = crate::heartbeat::current_state(daemon, &agent);
        match self {
            Self::Idle(changed) if agent.status_changed_at != *changed => Ok(false),
            Self::Idle(_) | Self::Revived => Ok(state == CheckpointState::Idle
                && crate::heartbeat::running_children(daemon, id)? == 0),
            Self::ApiError => Ok(state == CheckpointState::ApiError),
            Self::Budget(name, project) => {
                let (_, trees, agents, _) = daemon.store.load_tree()?;
                Ok(matches!(
                    state,
                    CheckpointState::Idle | CheckpointState::Busy | CheckpointState::ApiError
                ) && agents.iter().any(|a| {
                    (a.name == *name || a.id.as_str() == *name)
                        && !a.archived
                        && a.status == AgentStatus::Running
                        && trees
                            .iter()
                            .any(|t| t.id == a.worktree_id && &t.project_id == *project)
                }))
            }
        }
    }
}

/// Carry out each open queue's plan, one per session, and record it on the row.
pub(crate) async fn act(
    daemon: &Arc<Daemon>,
    ledger: &mut Ledger,
    policy: &Policy,
    report: &mut HeartbeatReport,
    inputs: &Inputs,
) {
    let mut acted = HashSet::new();
    ledger.observe(&mut report.checkpoints, inputs, millis());
    for row in &mut report.checkpoints {
        let Some(id) = row.session_id.clone() else {
            continue;
        };
        let lead_workers = inputs
            .workers
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let plan = decide(row, lead_workers, ledger, policy, millis());
        let Some(plan) = plan else { continue };
        if !acted.insert(id.clone()) {
            continue;
        }
        let at_ms = millis();
        let (kind, result) = match &plan {
            Plan::Continue => {
                let Some(&changed) = inputs.revisions.get(&id) else {
                    continue;
                };
                (
                    ActionKind::Continue,
                    send(
                        daemon,
                        &id,
                        &continue_prompt(&row.path),
                        Predicate::Idle(changed),
                    )
                    .await,
                )
            }
            Plan::Restart => (
                ActionKind::Restart,
                restart_then_continue(daemon, &id, &row.path, policy.restart_wait).await,
            ),
            Plan::ApiNudge { .. } => {
                let result = nudge_and_record(daemon, ledger, &id, at_ms).await;
                (ActionKind::ApiNudge, result)
            }
            Plan::BudgetNote {
                worker,
                minutes,
                ticket,
                contract,
            } => {
                let text = format!(
                    "[heartbeat] {worker} passed its {minutes}-minute budget on ticket {ticket}; ask it for its checkpoint message or redirect it."
                );
                let result = send(
                    daemon,
                    &id,
                    &text,
                    Predicate::Budget(worker, &row.project_id),
                )
                .await;
                if matches!(
                    result,
                    Some(ActionOutcome::Sent | ActionOutcome::Partial { .. })
                ) {
                    ledger
                        .budget_noted
                        .insert((contract.clone(), worker.clone()));
                }
                (ActionKind::BudgetNote, result)
            }
        };
        let Some(result) = result else {
            continue;
        };
        tracing::info!(session = %id, ?kind, outcome = ?result, "heartbeat action");
        let attempts = match plan {
            Plan::ApiNudge { attempt } => attempt as u32,
            Plan::Continue => ledger.kicks.get(&id).map_or(1, |a| a.attempts + 1),
            Plan::Restart => {
                let attempts = ledger.restarts.entry(id.clone()).or_default();
                *attempts = attempts.saturating_add(1);
                *attempts
            }
            Plan::BudgetNote { .. } => 1,
        };
        let action = HeartbeatAction {
            at_ms,
            kind,
            outcome: result,
            attempts,
        };
        if matches!(kind, ActionKind::Continue | ActionKind::Restart) {
            ledger.kicks.insert(id, action.clone());
        }
        row.last_action = Some(action);
    }
    let mut latest: std::collections::BTreeMap<_, _> = std::mem::take(&mut report.worker_actions)
        .into_iter()
        .filter(|w| inputs.spawned.contains_key(&w.session_id) && !acted.contains(&w.session_id))
        .map(|w| (w.session_id.clone(), w))
        .collect();
    for (id, (name, state)) in &inputs.spawned {
        if *state != CheckpointState::ApiError || acted.contains(id) {
            continue;
        }
        let at_ms = millis();
        let Some(attempt) = ledger.nudge_due(id, policy, at_ms) else {
            continue;
        };
        let Some(outcome) = nudge_and_record(daemon, ledger, id, at_ms).await else {
            continue;
        };
        latest.insert(
            id.clone(),
            nebula_core::heartbeat::WorkerAction {
                session_id: id.clone(),
                session: name.clone(),
                last_action: HeartbeatAction {
                    at_ms,
                    kind: ActionKind::ApiNudge,
                    outcome,
                    attempts: attempt as u32,
                },
            },
        );
    }
    report.worker_actions = latest.into_values().collect();
}

async fn nudge_and_record(
    daemon: &Daemon,
    ledger: &mut Ledger,
    id: &AgentId,
    at_ms: u64,
) -> Option<ActionOutcome> {
    let outcome = api_nudge(daemon, id).await?;
    if !matches!(outcome, ActionOutcome::Failed { .. }) {
        ledger.api_sent(id, at_ms);
    }
    Some(outcome)
}

async fn send(
    daemon: &Daemon,
    id: &AgentId,
    line: &str,
    predicate: Predicate<'_>,
) -> Option<ActionOutcome> {
    let pty = daemon.session(&SessionRef::Agent(id.clone()))?;
    send_to(daemon, id, &pty, line, predicate).await
}

async fn send_to(
    daemon: &Daemon,
    id: &AgentId,
    pty: &Arc<PtySession>,
    line: &str,
    predicate: Predicate<'_>,
) -> Option<ActionOutcome> {
    use crate::registry::{FeedbackPolicy, Undelivered};
    Some(
        match daemon
            .submit_line_if(id, pty, line, FeedbackPolicy::Skip, || {
                predicate.holds(daemon, id)
            })
            .await
        {
            Ok(()) => ActionOutcome::Sent,
            Err(Undelivered::Superseded) => return None,
            Err(e @ Undelivered::Enter(_)) => ActionOutcome::Partial {
                reason: e.to_string(),
            },
            Err(e) => ActionOutcome::Failed {
                reason: e.to_string(),
            },
        },
    )
}

async fn api_nudge(daemon: &Daemon, id: &AgentId) -> Option<ActionOutcome> {
    let kind = match daemon.store.get_agent(id) {
        Ok(agent) => agent?.kind,
        Err(e) => {
            return Some(ActionOutcome::Failed {
                reason: format!("{e:#}"),
            })
        }
    };
    let addr = crate::net_probe::provider_addr(kind);
    if let Err(e) = crate::net_probe::probe(&addr, crate::net_probe::TIMEOUT).await {
        return Some(ActionOutcome::Failed {
            reason: format!("probe {addr}: {e}"),
        });
    }
    send(daemon, id, API_NUDGE, Predicate::ApiError).await
}

async fn restart_then_continue(
    daemon: &Arc<Daemon>,
    id: &AgentId,
    path: &str,
    bound: Duration,
) -> Option<ActionOutcome> {
    let started = millis();
    let pty = match daemon.revive_agent(id) {
        Ok(pty) => pty,
        Err(e) => {
            return Some(ActionOutcome::Failed {
                reason: format!("restart: {e:#}"),
            })
        }
    };
    if !settled(daemon, id, &pty, started, bound).await {
        return Some(ActionOutcome::Partial {
            reason: "restarted; session did not reach a ready prompt".into(),
        });
    }
    Some(
        match send_to(daemon, id, &pty, &continue_prompt(path), Predicate::Revived).await? {
            ActionOutcome::Sent => ActionOutcome::Sent,
            ActionOutcome::Partial { reason } | ActionOutcome::Failed { reason } => {
                ActionOutcome::Partial {
                    reason: format!("restarted; {reason}"),
                }
            }
        },
    )
}

async fn settled(
    daemon: &Daemon,
    id: &AgentId,
    pty: &crate::pty::PtySession,
    started: u64,
    bound: Duration,
) -> bool {
    let mut seq = 0;
    tokio::time::timeout(bound, async {
        loop {
            if pty.was_killed() {
                return false;
            }
            if daemon
                .store
                .get_agent(id)
                .ok()
                .flatten()
                .is_some_and(|agent| {
                    agent.status == AgentStatus::Finished
                        && agent.status_changed_at > started as i64
                })
            {
                return true;
            }
            if pty.screen_since(&mut seq).is_some_and(|screen| {
                screen.rows(0, screen.size().1).any(|row| {
                    row.trim_start()
                        .strip_prefix(['❯', '›', '>'])
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
                })
            }) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nebula_core::ProjectId;

    const MIN: u64 = 60_000;

    fn policy() -> Policy {
        Policy {
            idle_ms: 20 * MIN,
            api_backoff_ms: vec![2 * MIN, 5 * MIN, 15 * MIN, 30 * MIN],
            restart_wait: Duration::from_secs(1),
        }
    }

    fn row(state: CheckpointState) -> Checkpoint {
        Checkpoint {
            path: "/repo/.scratch/e/orchestration.md".into(),
            modified_ms: 0,
            effort: "e".into(),
            project: "repo".into(),
            project_id: ProjectId("p".into()),
            queue: Some(Queue::Open),
            session: Some("lead".into()),
            session_id: Some(AgentId("lead".into())),
            state,
            ..Checkpoint::default()
        }
    }

    fn worker(running: bool) -> Worker {
        Worker {
            contract: "/repo/.scratch/e/prompts/07-contract.md".into(),
            name: "w7".into(),
            minutes: 30,
            ticket: "07".into(),
            running,
        }
    }

    #[test]
    fn idle_lead_is_continued_after_the_idle_window_unless_children_run() {
        use CheckpointState as S;
        let p = policy();
        let mut ledger = Ledger::default();
        let mut idle = row(S::Idle);
        idle.idle_since_ms = Some(0);
        assert_eq!(
            decide(&mut idle.clone(), &[], &mut ledger, &p, 19 * MIN),
            None
        );
        assert_eq!(
            decide(&mut idle.clone(), &[], &mut ledger, &p, 20 * MIN),
            Some(Plan::Continue)
        );
        idle.children_running = 1;
        assert_eq!(decide(&mut idle, &[], &mut ledger, &p, 60 * MIN), None);
        ledger.observe(
            std::slice::from_mut(&mut idle),
            &Inputs::default(),
            60 * MIN,
        );
        assert_eq!(idle.state, S::WaitingOnChildren);
        idle.state = S::Idle;
        idle.children_running = 0;
        ledger.observe(
            std::slice::from_mut(&mut idle),
            &Inputs::default(),
            61 * MIN,
        );
        assert_eq!(decide(&mut idle, &[], &mut ledger, &p, 61 * MIN), None);
        assert_eq!(
            decide(&mut row(S::Dead), &[], &mut ledger, &p, 0),
            Some(Plan::Restart)
        );
        assert_eq!(
            decide(&mut row(S::Busy), &[], &mut ledger, &p, 60 * MIN),
            None
        );
    }

    #[test]
    fn unactionable_checkpoints_get_no_action_even_with_a_worker_over_budget() {
        use CheckpointState as S;
        let p = policy();
        let malformed = || S::Malformed {
            reason: "line 2 is Host:".into(),
        };
        for state in [S::NeedsFeedback, S::Stale, S::Abandoned, malformed()] {
            let mut ledger = Ledger::default();
            let mut r = row(state.clone());
            r.idle_since_ms = Some(0);
            decide(&mut r.clone(), &[worker(true)], &mut ledger, &p, 0);
            assert_eq!(
                decide(&mut r, &[worker(true)], &mut ledger, &p, 600 * MIN),
                None,
                "{state}"
            );
        }
        let mut unresolved = row(malformed());
        unresolved.session_id = None;
        assert_eq!(
            decide(&mut unresolved, &[], &mut Ledger::default(), &p, 0),
            None
        );
        let mut done = row(S::Done);
        done.queue = Some(Queue::Done);
        assert_eq!(decide(&mut done, &[], &mut Ledger::default(), &p, 0), None);
    }

    #[test]
    fn api_error_nudges_follow_the_backoff_and_stop_after_four() {
        use CheckpointState as S;
        let mut p = policy();
        p.api_backoff_ms.push(0);
        let mut ledger = Ledger::default();
        let id = AgentId("lead".into());
        let at = |ledger: &mut Ledger, now| {
            let mut rows = [row(S::ApiError), row(S::Stale)];
            ledger.observe(&mut rows, &Inputs::default(), now);
            decide(&mut rows[0], &[], ledger, &p, now)
        };
        assert_eq!(at(&mut ledger, 0), None);
        assert_eq!(at(&mut ledger, MIN), None);
        assert_eq!(
            at(&mut ledger, 2 * MIN),
            Some(Plan::ApiNudge { attempt: 1 })
        );
        ledger.api_sent(&id, 2 * MIN);
        assert_eq!(at(&mut ledger, 6 * MIN), None);
        assert_eq!(
            at(&mut ledger, 7 * MIN),
            Some(Plan::ApiNudge { attempt: 2 })
        );
        ledger.api_sent(&id, 7 * MIN);
        assert_eq!(
            at(&mut ledger, 22 * MIN),
            Some(Plan::ApiNudge { attempt: 3 })
        );
        ledger.api_sent(&id, 22 * MIN);
        assert_eq!(
            at(&mut ledger, 52 * MIN),
            Some(Plan::ApiNudge { attempt: 4 })
        );
        ledger.api_sent(&id, 52 * MIN);
        assert_eq!(at(&mut ledger, 600 * MIN), None);
        ledger.observe(&mut [row(S::Busy)], &Inputs::default(), 601 * MIN);
        assert_eq!(at(&mut ledger, 602 * MIN), None);
        assert_eq!(
            at(&mut ledger, 604 * MIN),
            Some(Plan::ApiNudge { attempt: 1 })
        );
    }

    #[test]
    fn a_running_worker_past_its_budget_gets_one_note_to_its_lead() {
        use CheckpointState as S;
        let p = policy();
        let mut ledger = Ledger::default();
        let at =
            |ledger: &mut Ledger, w: Worker, now| decide(&mut row(S::Busy), &[w], ledger, &p, now);
        assert_eq!(at(&mut ledger, worker(false), 0), None);
        assert_eq!(at(&mut ledger, worker(true), 10 * MIN), None);
        assert_eq!(at(&mut ledger, worker(true), 40 * MIN), None);
        let note = at(&mut ledger, worker(true), 41 * MIN);
        assert_eq!(
            note,
            Some(Plan::BudgetNote {
                worker: "w7".into(),
                minutes: 30,
                ticket: "07".into(),
                contract: worker(true).contract,
            })
        );
        ledger
            .budget_noted
            .insert((worker(true).contract, "w7".into()));
        assert_eq!(at(&mut ledger, worker(true), 90 * MIN), None);
    }

    #[test]
    fn oversized_contracts_are_ignored_even_with_a_valid_header() {
        let tmp = tempfile::tempdir().unwrap();
        let contract = tmp.path().join("01-contract.md");
        std::fs::write(
            &contract,
            format!("Session: worker\nBudget: 1\n{}", "x".repeat(65_536)),
        )
        .unwrap();
        assert_eq!(read_contract(&contract), None);
    }

    #[test]
    fn unrepresentable_budget_is_ignored() {
        assert_eq!(
            parse_contract("Session: w\nBudget: worker 18446744073709551615"),
            None
        );
    }

    #[test]
    fn contract_budget_prefers_worker_minutes() {
        let contract = "Session: t3 10 heartbeat\r\nBudget: worker 45, reviewer 15\n";
        assert_eq!(
            parse_contract(contract),
            Some(("t3 10 heartbeat".into(), 45))
        );
        assert_eq!(
            parse_contract("Session: w\nBudget: 25 min"),
            Some(("w".into(), 25))
        );
        assert_eq!(parse_contract("Budget: worker 45"), None);
    }
}
