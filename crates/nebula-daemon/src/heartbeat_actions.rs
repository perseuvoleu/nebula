use crate::pty::PtySession;
use crate::registry::{Daemon, Gate, Related, Seen};
use nebula_core::heartbeat::{
    ActionKind, ActionOutcome, Checkpoint, CheckpointState, HeartbeatAction, HeartbeatReport, Queue,
};
use nebula_core::{AgentId, AgentStatus, SessionRef};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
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
    /// How long a dead session's status must have been still before a restart.
    pub revive_grace: Duration,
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
            revive_grace: Duration::from_millis(duration(
                "NEBULA_HEARTBEAT_REVIVE_GRACE_SECONDS",
                30_000,
            )),
        }
    }
}

/// A worker named by a contract under the checkpoint's prompts directory.
#[derive(Clone, Debug)]
pub(crate) struct Worker {
    pub id: AgentId,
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
        worker_id: AgentId,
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
    budgets: HashMap<AgentId, BudgetClock>,
}

struct BudgetClock {
    since_ms: u64,
    attempts: u32,
    delivered: bool,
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
        for worker in inputs.workers.values().flatten().filter(|w| w.running) {
            self.budgets
                .entry(worker.id.clone())
                .or_insert(BudgetClock {
                    since_ms: now,
                    attempts: 0,
                    delivered: false,
                });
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

    fn record(
        &mut self,
        id: &AgentId,
        plan: &Plan,
        at_ms: u64,
        outcome: ActionOutcome,
    ) -> HeartbeatAction {
        let skipped = matches!(outcome, ActionOutcome::Skipped { .. });
        let (kind, attempts) = match plan {
            Plan::ApiNudge { attempt } => {
                if matches!(outcome, ActionOutcome::Sent | ActionOutcome::Partial { .. }) {
                    let episode = self.api.get_mut(id).expect("planned API-error episode");
                    episode.sent = *attempt;
                    episode.since_ms = at_ms;
                }
                (ActionKind::ApiNudge, *attempt as u32)
            }
            Plan::Continue => (
                ActionKind::Continue,
                self.kicks.get(id).map_or(1, |a| a.attempts + 1),
            ),
            Plan::Restart => {
                let attempts = self.restarts.entry(id.clone()).or_default();
                if !skipped {
                    *attempts = attempts.saturating_add(1);
                }
                (
                    ActionKind::Restart,
                    attempts.saturating_add(u32::from(skipped)),
                )
            }
            Plan::BudgetNote { worker_id, .. } => {
                let budget = self
                    .budgets
                    .get_mut(worker_id)
                    .expect("observed worker budget");
                if !skipped {
                    budget.attempts = budget.attempts.saturating_add(1);
                    budget.delivered = outcome == ActionOutcome::Sent;
                }
                (
                    ActionKind::BudgetNote,
                    budget.attempts.saturating_add(u32::from(skipped)),
                )
            }
        };
        let action = HeartbeatAction {
            kind,
            at_ms,
            attempts,
            outcome,
        };
        if !skipped && matches!(kind, ActionKind::Continue | ActionKind::Restart) {
            self.kicks.insert(id.clone(), action.clone());
        }
        tracing::info!(session = %id, ?action, "heartbeat action");
        action
    }
}

fn decide(
    row: &Checkpoint,
    workers: &[Worker],
    ledger: &Ledger,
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
    workers.iter().find_map(|worker| {
        let budget = ledger.budgets.get(&worker.id)?;
        (worker.running
            && !budget.delivered
            && budget.attempts < 2
            && now.saturating_sub(budget.since_ms) > worker.minutes * 60_000)
            .then(|| Plan::BudgetNote {
                worker: worker.name.clone(),
                worker_id: worker.id.clone(),
                minutes: worker.minutes,
                ticket: worker.ticket.clone(),
            })
    })
}

fn millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Contract workers keyed by the canonical checkpoint path; an ambiguous
/// contract session is reported in the pass errors and names no worker.
pub(crate) fn workers(
    trees: &[nebula_core::Worktree],
    agents: &[nebula_core::Agent],
    report: &mut HeartbeatReport,
) -> HashMap<String, Vec<Worker>> {
    let mut out = HashMap::new();
    let mut errors = Vec::new();
    for row in &report.checkpoints {
        if row.session_id.is_none() || row.queue != Some(Queue::Open) {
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
                let candidates: Vec<_> = agents
                    .iter()
                    .filter(|a| {
                        (a.name == name || a.id.as_str() == name)
                            && !a.archived
                            && trees
                                .iter()
                                .any(|t| t.id == a.worktree_id && t.project_id == row.project_id)
                    })
                    .collect();
                let running: Vec<_> = candidates
                    .iter()
                    .copied()
                    .filter(|a| a.status == AgentStatus::Running)
                    .collect();
                let agent = match (running.as_slice(), candidates.as_slice()) {
                    ([agent], _) | ([], [agent]) => *agent,
                    (_, []) => return None,
                    _ => {
                        errors.push(crate::heartbeat::bounded(format!(
                            "{}: Session {name} matches {} unarchived sessions",
                            contract.display(),
                            candidates.len()
                        )));
                        return None;
                    }
                };
                let ticket = contract
                    .file_name()?
                    .to_str()?
                    .trim_end_matches("-contract.md")
                    .to_string();
                Some(Worker {
                    id: agent.id.clone(),
                    name,
                    minutes,
                    ticket,
                    running: agent.status == AgentStatus::Running,
                })
            })
            .collect();
        out.insert(row.path.clone(), list);
    }
    report.errors.extend(errors);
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
    pub workers: HashMap<String, Vec<Worker>>,
    pub registry_failed: bool,
}

pub(crate) enum Predicate<'a> {
    Idle(i64),
    ApiError,
    Budget(&'a AgentId),
}

impl Predicate<'_> {
    pub(crate) fn gate(
        &self,
        daemon: &Daemon,
        id: &AgentId,
        pty: &PtySession,
    ) -> anyhow::Result<Gate> {
        let end_seq = pty.end_seq();
        let Some(agent) = daemon.store.get_agent(id)? else {
            return Ok(Gate::Closed);
        };
        let state = crate::heartbeat::current_state(daemon, &agent);
        let related = match self {
            Self::Idle(changed)
                if state == CheckpointState::Idle && agent.status_changed_at == *changed =>
            {
                let Some(children) = crate::heartbeat::settled_children(daemon, id)? else {
                    return Ok(Gate::Closed);
                };
                Related::Children(children)
            }
            Self::ApiError if state == CheckpointState::ApiError => Related::None,
            Self::Budget(worker)
                if matches!(
                    state,
                    CheckpointState::Busy | CheckpointState::Idle | CheckpointState::ApiError
                ) =>
            {
                let Some(worker) = daemon
                    .store
                    .get_agent(worker)?
                    .filter(|a| !a.archived && a.status == AgentStatus::Running)
                else {
                    return Ok(Gate::Closed);
                };
                Related::Worker(worker.id, worker.status_changed_at)
            }
            _ => return Ok(Gate::Closed),
        };
        Ok(Gate::Held(Seen {
            end_seq,
            status_changed_at: agent.status_changed_at,
            screen_bound: !matches!(self, Self::Budget(_)),
            related,
        }))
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
    if inputs.registry_failed {
        return;
    }
    let mut acted = HashSet::new();
    ledger.observe(&mut report.checkpoints, inputs, millis());
    for row in &mut report.checkpoints {
        let Some(id) = row.session_id.clone() else {
            continue;
        };
        let lead_workers = inputs
            .workers
            .get(&row.path)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let plan = decide(row, lead_workers, ledger, policy, millis());
        let Some(plan) = plan else { continue };
        if !acted.insert(id.clone()) {
            continue;
        }
        let mut at_ms = millis();
        let result = match &plan {
            Plan::Continue => {
                let Some(&changed) = inputs.revisions.get(&id) else {
                    continue;
                };
                send(
                    daemon,
                    &id,
                    &continue_prompt(&row.path),
                    Predicate::Idle(changed),
                )
                .await
            }
            Plan::Restart => {
                restart_then_continue(daemon, &id, &row.path, policy, &mut at_ms).await
            }
            Plan::ApiNudge { .. } => api_nudge(daemon, &id).await,
            Plan::BudgetNote {
                worker,
                minutes,
                ticket,
                worker_id,
            } => {
                let text = format!(
                    "[heartbeat] {worker} passed its {minutes}-minute budget on ticket {ticket}; ask it for its checkpoint message or redirect it."
                );
                send(daemon, &id, &text, Predicate::Budget(worker_id)).await
            }
        };
        if let Some(outcome) = result {
            row.last_action = Some(ledger.record(&id, &plan, at_ms, outcome));
        }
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
        let Some(outcome) = api_nudge(daemon, id).await else {
            continue;
        };
        latest.insert(
            id.clone(),
            nebula_core::heartbeat::WorkerAction {
                session_id: id.clone(),
                session: name.clone(),
                last_action: ledger.record(id, &Plan::ApiNudge { attempt }, at_ms, outcome),
            },
        );
    }
    report.worker_actions = latest.into_values().collect();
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
                predicate.gate(daemon, id, pty)
            })
            .await
        {
            Ok(()) => ActionOutcome::Sent,
            Err(Undelivered::Superseded) => return None,
            Err(e @ Undelivered::Attached) => ActionOutcome::Skipped {
                reason: e.to_string(),
            },
            Err(e @ (Undelivered::Enter(_) | Undelivered::Unconfirmed)) => ActionOutcome::Partial {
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
    policy: &Policy,
    at_ms: &mut u64,
) -> Option<ActionOutcome> {
    let pty = match daemon.revive_agent(id, policy.revive_grace) {
        Ok(Some(pty)) => pty,
        Ok(None) => return None,
        Err(e) => {
            return Some(ActionOutcome::Failed {
                reason: format!("restart: {e:#}"),
            })
        }
    };
    let revision = match ready_revision(daemon, id, &pty, *at_ms, policy.restart_wait).await {
        Ok(revision) => revision?,
        Err(_) if !daemon.current_pty(&pty) => return None,
        Err(_) => {
            return Some(ActionOutcome::Partial {
                reason: "restarted; session did not reach a ready prompt".into(),
            })
        }
    };
    *at_ms = millis();
    Some(
        match send_to(
            daemon,
            id,
            &pty,
            &continue_prompt(path),
            Predicate::Idle(revision),
        )
        .await?
        {
            outcome @ (ActionOutcome::Sent | ActionOutcome::Skipped { .. }) => outcome,
            ActionOutcome::Partial { reason } | ActionOutcome::Failed { reason } => {
                ActionOutcome::Partial {
                    reason: format!("restarted; {reason}"),
                }
            }
        },
    )
}

async fn ready_revision(
    daemon: &Daemon,
    id: &AgentId,
    pty: &Arc<PtySession>,
    started: u64,
    bound: Duration,
) -> Result<Option<i64>, tokio::time::error::Elapsed> {
    let mut screens = pty.screen_updates();
    tokio::time::timeout(bound, async {
        loop {
            if !daemon.current_pty(pty) {
                return None;
            }
            let agent = daemon.store.get_agent(id).ok()??;
            if agent.status == AgentStatus::Finished && agent.status_changed_at > started as i64 {
                return Some(agent.status_changed_at);
            }
            if screens
                .changed()
                .is_some_and(|screen| crate::registry::composer(screen).is_some())
            {
                return Some(agent.status_changed_at);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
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
            revive_grace: Duration::from_secs(30),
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
            id: AgentId("worker-id".into()),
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
        assert_eq!(decide(&idle.clone(), &[], &ledger, &p, 19 * MIN), None);
        assert_eq!(
            decide(&idle.clone(), &[], &ledger, &p, 20 * MIN),
            Some(Plan::Continue)
        );
        idle.children_running = 1;
        assert_eq!(decide(&idle, &[], &ledger, &p, 60 * MIN), None);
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
        assert_eq!(decide(&idle, &[], &ledger, &p, 61 * MIN), None);
        assert_eq!(
            decide(&row(S::Dead), &[], &ledger, &p, 0),
            Some(Plan::Restart)
        );
        assert_eq!(decide(&row(S::Busy), &[], &ledger, &p, 60 * MIN), None);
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
            let mut inputs = Inputs::default();
            inputs.workers.insert(r.path.clone(), vec![worker(true)]);
            ledger.observe(&mut [r.clone()], &inputs, 0);
            assert_eq!(
                decide(&r, &[worker(true)], &ledger, &p, 600 * MIN),
                None,
                "{state}"
            );
        }
        let mut unresolved = row(malformed());
        unresolved.session_id = None;
        assert_eq!(decide(&unresolved, &[], &Ledger::default(), &p, 0), None);
        let mut done = row(S::Done);
        done.queue = Some(Queue::Done);
        assert_eq!(decide(&done, &[], &Ledger::default(), &p, 0), None);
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
            decide(&rows[0], &[], ledger, &p, now)
        };
        assert_eq!(at(&mut ledger, 0), None);
        assert_eq!(at(&mut ledger, MIN), None);
        assert_eq!(
            at(&mut ledger, 2 * MIN),
            Some(Plan::ApiNudge { attempt: 1 })
        );
        ledger.record(
            &id,
            &Plan::ApiNudge { attempt: 1 },
            2 * MIN,
            ActionOutcome::Sent,
        );
        assert_eq!(at(&mut ledger, 6 * MIN), None);
        assert_eq!(
            at(&mut ledger, 7 * MIN),
            Some(Plan::ApiNudge { attempt: 2 })
        );
        ledger.record(
            &id,
            &Plan::ApiNudge { attempt: 2 },
            7 * MIN,
            ActionOutcome::Sent,
        );
        assert_eq!(
            at(&mut ledger, 22 * MIN),
            Some(Plan::ApiNudge { attempt: 3 })
        );
        ledger.record(
            &id,
            &Plan::ApiNudge { attempt: 3 },
            22 * MIN,
            ActionOutcome::Sent,
        );
        assert_eq!(
            at(&mut ledger, 52 * MIN),
            Some(Plan::ApiNudge { attempt: 4 })
        );
        ledger.record(
            &id,
            &Plan::ApiNudge { attempt: 4 },
            52 * MIN,
            ActionOutcome::Sent,
        );
        assert_eq!(at(&mut ledger, 600 * MIN), None);
        ledger.observe(&mut [row(S::Busy)], &Inputs::default(), 601 * MIN);
        assert_eq!(at(&mut ledger, 602 * MIN), None);
        assert_eq!(
            at(&mut ledger, 604 * MIN),
            Some(Plan::ApiNudge { attempt: 1 })
        );
    }

    #[test]
    fn planning_alone_never_starts_a_worker_budget_clock() {
        let p = policy();
        let ledger = Ledger::default();
        let r = row(CheckpointState::Busy);
        for now in [0, 60 * MIN] {
            assert_eq!(decide(&r, &[worker(true)], &ledger, &p, now), None);
        }
    }

    #[test]
    fn a_running_worker_past_its_budget_gets_one_note_to_its_lead() {
        use CheckpointState as S;
        let p = policy();
        let mut ledger = Ledger::default();
        let at = |ledger: &mut Ledger, w: Worker, now| {
            let r = row(S::Busy);
            let mut inputs = Inputs::default();
            inputs.workers.insert(r.path.clone(), vec![w.clone()]);
            ledger.observe(&mut [r.clone()], &inputs, now);
            decide(&r, &[w], ledger, &p, now)
        };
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
                worker_id: worker(true).id,
            })
        );
        ledger.record(
            &AgentId("lead".into()),
            &note.unwrap(),
            41 * MIN,
            ActionOutcome::Sent,
        );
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
