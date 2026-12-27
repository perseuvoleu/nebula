//! The daemon's world: persisted entity tree + live PTY sessions, and the
//! operations the IPC surface exposes over them.

mod menu;
mod program;
mod send;

use menu::Left;
pub(crate) use menu::{MenuWatch, MENU_POLL};
pub(crate) use send::QUEUE_WAIT as SEND_QUEUE_WAIT;

use crate::board::now_ms as epoch_ms;
use crate::checkout_lock::CheckoutLocks;
use crate::git;
use crate::hooks::{self, HookEnv};
use crate::pty::{PtySession, PtySignal, SpawnSpec};
use crate::status::{AgentStatusMachine, Effect, HookEvent};
use crate::store::{Store, WakeEdge, WakeState};
use anyhow::{bail, Context, Result};
use nebula_core::ClientRequest;
use nebula_core::{
    Agent, AgentId, AgentKind, AgentStatus, Entity, EntityId, Project, ProjectId, ServerEvent,
    SessionRef, TerminalId, TerminalTab, TodoId, Workspace, WorkspaceId, Worktree, WorktreeId,
    WriterClaim, BUSY_SESSIONS_REFUSAL, WRITER_HELD_REFUSAL,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

/// A warm agent CLI older than this is reaped — it holds memory and its
/// conversation context grows stale.
const PREWARM_MAX_AGE: Duration = Duration::from_secs(15 * 60);
/// A live same-spec warm CLI older than this is recycled (killed and
/// re-booted fresh) when its slot is re-requested, instead of being kept.
/// Clients keep-warm the selected worktree on a cadence shorter than
/// `PREWARM_MAX_AGE - PREWARM_RECYCLE_AGE`, so a slot they still care about
/// is always refreshed before the reaper can empty it.
const PREWARM_RECYCLE_AGE: Duration = Duration::from_secs(10 * 60);
/// Hook events buffered on a warm session before its row exists (oldest
/// dropped beyond this).
const PREWARM_HOOK_BUFFER_CAP: usize = 64;
/// Lines (scrollback tail plus screen) kept when a stopped session's
/// screen is saved for `ReadSession`.
const SAVED_SCREEN_LINES: usize = 200;

const PARENT_WAKE_WINDOW: Duration = Duration::from_secs(2);
const RESUMED_PROMPT_WAIT: Duration = Duration::from_secs(30);
/// Further attempts at a wake that failed before its line was typed, each
/// after twice the previous backoff, starting at the batching window.
const WAKE_RETRIES: u32 = 3;
/// How often a wait on a session re-reads it: a killed PTY sends no event.
const PTY_RECHECK: Duration = Duration::from_secs(1);

struct ParentBatch {
    deadline: tokio::time::Instant,
    edges: Vec<WakeEdge>,
    /// Leading edges whose eligibility was settled when their batch closed,
    /// so a queue reopened while the wake waits does not drop them.
    settled: usize,
}

impl ParentBatch {
    /// Drop each settled edge whose child has a newer edge still pending.
    fn withdraw_superseded(&mut self) {
        let pending = self.edges.split_off(self.settled);
        let newer: HashSet<_> = pending.iter().map(|e| &e.id).collect();
        self.edges.retain(|e| !newer.contains(&e.id));
        self.settled = self.edges.len();
        self.edges.extend(pending);
    }
}

/// Ends a client write even when it unwinds, so a held heartbeat never sees
/// a write that no longer runs.
struct ClientWrite<'a> {
    daemon: &'a Daemon,
    pty: &'a PtySession,
}

impl Drop for ClientWrite<'_> {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        let _delivery = self.daemon.status_delivery.lock().unwrap();
        self.pty.last_client_input_at.store(epoch_ms(), Relaxed);
        self.pty.client_writes.fetch_sub(1, Relaxed);
    }
}

/// A wake batch once its unsettled edges are settled.
enum Settled {
    /// Nothing was left, so the batch is gone.
    Removed,
    /// Only edges that arrived during the check, each waiting for its window.
    Waiting,
    /// A nonempty settled prefix to deliver.
    Ready,
}

#[cfg(test)]
type OpenQueueProbe = Arc<dyn Fn(&Arc<Daemon>, &HashSet<AgentId>) + Send + Sync>;

/// Boot sweep: agents whose PTYs died with the previous daemon are marked
/// disconnected, and the wakes they owe are held in the same transaction.
pub(crate) fn sweep_orphans(store: &Store) -> Result<usize> {
    let owed: Vec<_> = store
        .orphaned_agents()?
        .into_iter()
        .filter_map(|(id, prior)| {
            owed_wake(store, &id, AgentStatus::Disconnected, Some(prior)).unwrap_or_else(|e| {
                tracing::warn!(%id, error = %e, "could not owe a swept agent's wake");
                None
            })
        })
        .collect();
    store.sweep_disconnected(&owed)
}

/// The turn this edge reports cut is still over: the child has a new PTY,
/// and nobody prompted it since.
fn cut_turn_stands(edge: &WakeEdge, child: &Agent) -> bool {
    child.status == AgentStatus::Fresh && edge.status == AgentStatus::Disconnected
}

/// The wake a child's move to `status` owes its lead: a settle, or a turn
/// cut short.
fn owed_wake(
    store: &Store,
    id: &AgentId,
    status: AgentStatus,
    prior: Option<AgentStatus>,
) -> Result<Option<(AgentId, WakeEdge)>> {
    let parked_mid_turn =
        status == AgentStatus::Disconnected && prior == Some(AgentStatus::Running);
    if !settles(status) && !parked_mid_turn {
        return Ok(None);
    }
    let child = store.get_agent(id)?.context("missing settled child")?;
    let Some(parent) = child.spawned_by.clone() else {
        return Ok(None);
    };
    let Some(parent_row) = store.get_agent(&parent)?.filter(|p| !p.archived) else {
        return Ok(None);
    };
    let project_of = |agent: &Agent| -> Result<ProjectId> {
        Ok(store
            .get_worktree(&agent.worktree_id)?
            .context("missing checkout")?
            .project_id)
    };
    let child_project = project_of(&child)?;
    let project = if child_project == project_of(&parent_row)? {
        None
    } else {
        Some(
            store
                .get_project(&child_project)?
                .context("missing child project")?
                .name,
        )
    };
    Ok(Some((
        parent,
        WakeEdge {
            id: id.clone(),
            name: child.name,
            status,
            project,
            host: None,
            changed_at: 0,
            generation: 0,
        },
    )))
}

/// Whether a failed submission may have put its line in the lead's input.
fn typed(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<Undelivered>(),
        Some(
            Undelivered::Partial(_)
                | Undelivered::Enter(_)
                | Undelivered::Unconfirmed
                | Undelivered::Attached
        )
    )
}

fn settles(status: AgentStatus) -> bool {
    matches!(
        status,
        AgentStatus::Finished | AgentStatus::NeedsFeedback | AgentStatus::Terminated
    )
}

/// Enter typed into codex mid-turn leaves the line in its composer; its Stop
/// is authoritative, so a line waits the turn out, though never past
/// `codex_until`: a missed Stop must not hold it forever.
fn mid_codex_turn(row: &Agent, codex_until: tokio::time::Instant) -> bool {
    row.kind == AgentKind::Codex
        && row.status == AgentStatus::Running
        && tokio::time::Instant::now() < codex_until
}

fn input_contains(screen: &vt100::Screen, line: &str) -> bool {
    let rows: Vec<_> = screen.rows(0, screen.size().1).collect();
    let compact = |text: &str| {
        text.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
    };
    let needle = compact(line);
    if let Some(first) = rows.iter().rposition(|row| has_prompt(row)) {
        let mut end = first + 1;
        while end < rows.len()
            && (screen.row_wrapped((end - 1) as u16)
                || (rows[end].starts_with(' ') && !rows[end].trim().is_empty()))
        {
            end += 1;
        }
        if compact(&rows[first..end].concat()).contains(&needle) {
            return true;
        }
    }
    let (row, _) = screen.cursor_position();
    let mut first = row;
    while first > 0 && screen.row_wrapped(first - 1) {
        first -= 1;
    }
    compact(&screen.contents_between(first, 0, row, screen.size().1)).contains(&needle)
}

fn has_prompt(row: &str) -> bool {
    row.trim_start()
        .strip_prefix(['❯', '›', '>'])
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// A restarted agent has displayed a prompt on its cursor row.
pub(crate) fn at_prompt(screen: &vt100::Screen) -> bool {
    screen
        .rows(0, screen.size().1)
        .nth(usize::from(screen.cursor_position().0))
        .is_some_and(|row| has_prompt(&row))
}

fn line_character(c: &char) -> bool {
    !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}')
}

fn shell_word(text: &str) -> String {
    if !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
    {
        return text.to_owned();
    }
    let mut quoted = String::from('"');
    for ch in text.chars().filter(line_character) {
        if matches!(ch, '"' | '\\' | '$' | '`') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

fn wake_line(all_edges: &[WakeEdge]) -> String {
    const MAX_BYTES: usize = 999;
    let mut edges: Vec<&WakeEdge> = Vec::new();
    for edge in all_edges {
        match edges.iter_mut().find(|seen| seen.id == edge.id) {
            Some(seen) => *seen = edge,
            None => edges.push(edge),
        }
    }
    let project_flag = |project: &Option<String>| {
        project
            .as_deref()
            .map_or(String::new(), |p| format!(" --project {}", shell_word(p)))
    };
    let read = format!(
        " — nebula agent read {}{}",
        edges[0].id,
        project_flag(&edges[0].project)
    );
    let list_scope = match edges.iter().map(|e| &e.project).collect::<HashSet<_>>() {
        projects if projects.len() > 1 => " --all".to_owned(),
        projects => project_flag(projects.into_iter().next().unwrap()),
    };
    let list = format!("nebula agent list{list_scope} --active");
    let mut line = if edges.len() == 1 {
        "[nebula] worker ".to_owned()
    } else {
        format!("[nebula] {} workers settled: ", edges.len())
    };
    for (i, edge) in edges.iter().enumerate() {
        let remaining = edges.len() - i - 1;
        let overflow = format!(" … +{remaining} more — {list}");
        let suffix = if remaining == 0 { &read } else { &overflow };
        let separator = if i == 0 { "" } else { ", " };
        let status = edge.status.as_str();
        let mut name = String::new();
        for ch in edge.name.chars().filter(line_character) {
            if matches!(ch, '"' | '\\' | '$' | '`') {
                name.push('\\');
            }
            name.push(ch);
            if name.len() >= MAX_BYTES {
                break;
            }
        }
        let fixed = line.len() + separator.len() + 3 + status.len() + suffix.len();
        if fixed + name.len() > MAX_BYTES {
            if i > 0 {
                return format!("{line} … +{} more — {list}", remaining + 1);
            }
            let available = MAX_BYTES.saturating_sub(fixed);
            if available < '…'.len_utf8() {
                return "[nebula] workers settled — nebula agent list --all --active".to_owned();
            }
            let end = name.floor_char_boundary(available - '…'.len_utf8());
            return format!("{line}\"{}…\" {status}{suffix}", &name[..end]);
        }
        line.push_str(&format!("{separator}\"{name}\" {status}"));
    }
    line.push_str(&read);
    line
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeedbackPolicy {
    Wait,
    Skip,
}

/// One write of a guarded line.
#[derive(Clone, Copy, PartialEq)]
enum Frame<'a> {
    Text(&'a str),
    /// Ctrl-U, over an input proven to hold only a stale line.
    Clear,
    Enter,
}

/// How far a guarded line got before it stopped.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Undelivered {
    #[error("action is no longer applicable")]
    Superseded,
    #[error("text delivery failed: {0:#}")]
    Text(anyhow::Error),
    #[error("text written but submission unconfirmed: {0:#}")]
    Enter(anyhow::Error),
    #[error("text partly written: {0:#}")]
    Partial(anyhow::Error),
    #[error("unconfirmed")]
    Unconfirmed,
    #[error("attached, user input since the turn ended")]
    Attached,
    /// The session turned busy after the submission lock was taken; nothing
    /// was typed, and the sender waits again outside the lock.
    #[error("session not ready for input")]
    NotReady,
}

/// What a sender's predicate held on, read outside the delivery lock.
pub(crate) struct Seen {
    /// Ring position before the predicate rendered the screen.
    pub end_seq: u64,
    pub status_changed_at: i64,
    /// The predicate read the screen, so any later output invalidates it.
    pub screen_bound: bool,
    pub related: Related,
}

pub(crate) enum Related {
    None,
    Worker(AgentId, i64),
    Children(crate::heartbeat::SettledChildren),
}

impl Related {
    fn unchanged(&self, daemon: &Daemon, lead: &AgentId) -> Result<bool> {
        Ok(match self {
            Self::None => true,
            Self::Worker(id, changed) => daemon.store.get_agent(id)?.is_some_and(|a| {
                !a.archived && a.status == AgentStatus::Running && a.status_changed_at == *changed
            }),
            Self::Children(observed) => observed.unchanged(daemon, lead)?,
        })
    }
}

pub(crate) enum Gate {
    Open,
    Closed,
    Held(Seen),
}

/// A pre-spawned agent CLI waiting to be adopted by the next CreateAgent for
/// the same (worktree, kind). The PTY lives in the normal sessions map under
/// a pre-generated agent id, so its NEBULA_AGENT_ID env is already the id
/// the adopted row will use. Hook events that arrive before the row exists
/// (SessionStart carries the resume session id) are buffered here and
/// replayed at adoption.
struct PrewarmEntry {
    agent_id: AgentId,
    spawned_at: Instant,
    /// Model/effort the warm CLI booted with; a CreateAgent asking for a
    /// different spec can't adopt it (the CLI is already running the wrong
    /// model), so the entry is discarded instead.
    model: Option<String>,
    effort: Option<String>,
    buffered_hooks: Vec<(HookEvent, Option<String>)>,
}

/// Terminal tabs export `NEBULA_AGENT_ID` with this prefix on their
/// TerminalId, so an agent CLI run by hand inside the shell reports
/// through the globally-installed hooks and the daemon can route those
/// events onto the terminal's own status instead of an agent row.
pub const TERMINAL_HOOK_PREFIX: &str = "term:";

/// The board link a `CreateAgent` stores on the session's row.
#[derive(Debug, Clone, Default)]
pub struct CardLink {
    pub card: Option<TodoId>,
    pub role: Option<nebula_core::board::Role>,
    pub dispatch: Option<nebula_core::DispatchId>,
    /// The host the spawner runs on; None means this one.
    pub parent_host: Option<String>,
}

pub struct Daemon {
    /// Cached checkpoint observations and immediate-pass scheduling for this daemon.
    pub heartbeat: crate::heartbeat::Heartbeat,
    /// Runtime handoff reservations and accepted prompt notifications.
    pub(crate) collect_owners: Mutex<HashSet<AgentId>>,
    pub(crate) collect_events: broadcast::Sender<crate::collect::CollectEvent>,
    /// Orders source-side prompt/status delivery with guarded collect input.
    status_delivery: Mutex<()>,
    agent_lifecycle: Mutex<HashMap<AgentId, std::sync::Weak<Mutex<()>>>>,
    parent_batches: Mutex<HashMap<AgentId, ParentBatch>>,
    /// Held wakes whose child's relayed host is down, by lead.
    parked_wakes: Mutex<Vec<(AgentId, WakeEdge)>>,
    /// Runs as a wake's open-queue lookup starts, so a test can act while it runs.
    #[cfg(test)]
    open_queue_probe: Mutex<Option<OpenQueueProbe>>,
    sessions: Mutex<HashMap<SessionRef, Arc<PtySession>>>,
    pty_watchdogs: Mutex<Vec<std::thread::JoinHandle<()>>>,
    status_machines: Mutex<HashMap<AgentId, AgentStatusMachine>>,
    /// Status machines for agent CLIs run by hand inside shell tabs (hook
    /// events arriving under a `term:<id>` agent id). Dropped, and the
    /// persisted status cleared, when the tab's PTY dies.
    terminal_status_machines: Mutex<HashMap<TerminalId, AgentStatusMachine>>,
    pub hook_env: HookEnv,
    /// Shared with the hook HTTP server, which reads agent rows to decide
    /// auto-title injection.
    pub store: Arc<Store>,
    /// Entity/status deltas fanned out to every subscribed client.
    pub events: broadcast::Sender<ServerEvent>,
    pub shutdown: tokio_util::sync::CancellationToken,
    /// Serializes worktree create/delete with the background auto-sync so
    /// a checkout is never adopted twice while its row is mid-insert.
    worktree_ops: tokio::sync::Mutex<()>,
    /// Orders physical checkout changes against session creation/resume.
    checkout_locks: CheckoutLocks,
    /// Makes a writer spawn's holder check and its row insert one step.
    writer_claims: tokio::sync::Mutex<()>,
    stop_deadline: Duration,
    /// How long a line waits out a running codex turn before it is typed anyway.
    codex_turn_wait: Duration,
    agent_cmd_override: Option<String>,
    secrets_override: Option<crate::secrets::SecretsConfig>,
    /// Warm agent CLIs awaiting adoption, at most one per (worktree, kind).
    prewarmed: Mutex<HashMap<(WorktreeId, AgentKind), PrewarmEntry>>,
    /// Cached `command -v` results per CLI so a missing binary doesn't get
    /// re-probed (login shell spawn) on every prewarm request.
    cli_probes: Mutex<HashMap<AgentKind, (bool, Instant)>>,
    /// How many client connections are attached per session — a session
    /// with attachments is "in view" and exempt from idle reaping.
    attach_counts: Mutex<HashMap<SessionRef, usize>>,
    /// When each live session was last "looked at": spawned, prewarmed,
    /// attached, detached, or refreshed by the reaper while attached. The
    /// idle reaper kills sessions whose stamp ages past
    /// `session_idle_timeout`.
    session_interest: Mutex<HashMap<SessionRef, Instant>>,
    /// Last hook-reported cwd per agent, recorded only for payloads that
    /// passed the foreign-session gate. An agent that walks into a checkout
    /// nebula hasn't adopted yet leaves its cwd here, so the worktree sync
    /// can finish the re-home once the row exists.
    last_cwd: Mutex<HashMap<AgentId, PathBuf>>,
    transcript_paths: Mutex<HashMap<AgentId, PathBuf>>,
    repetition_detector: Mutex<crate::repetition::RepetitionDetector>,
    /// One relay per remote host with projects here: mirrors that host
    /// daemon's tree for those projects and forwards our clients' requests
    /// to it (see `relay.rs`).
    relays: Mutex<HashMap<String, Arc<crate::relay::Relay>>>,
    pub(crate) board_link: crate::board_link::LinkSlot,
    /// On the board host: which hosts hold a report connection open.
    pub(crate) host_links: crate::board::HostLinks,
    program: program::ProgramHub,
    stops: crate::stops::StopStore,
}

impl Daemon {
    pub fn new(store: Arc<Store>, hook_env: HookEnv) -> Arc<Self> {
        Self::with_overrides(
            store,
            hook_env,
            DaemonOverrides {
                agent_cmd: std::env::var("NEBULA_AGENT_CMD").ok(),
                ..DaemonOverrides::default()
            },
        )
    }

    /// A daemon built with `overrides` in place of `Daemon::new`'s defaults.
    pub fn with_overrides(
        store: Arc<Store>,
        hook_env: HookEnv,
        overrides: DaemonOverrides,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(1024);
        Arc::new(Self {
            heartbeat: Default::default(),
            collect_owners: Mutex::new(HashSet::new()),
            collect_events: broadcast::channel(1024).0,
            status_delivery: Mutex::new(()),
            agent_lifecycle: Mutex::default(),
            parent_batches: Mutex::new(HashMap::new()),
            parked_wakes: Mutex::default(),
            #[cfg(test)]
            open_queue_probe: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            pty_watchdogs: Mutex::default(),
            status_machines: Mutex::new(HashMap::new()),
            terminal_status_machines: Mutex::new(HashMap::new()),
            hook_env,
            store,
            events,
            shutdown: tokio_util::sync::CancellationToken::new(),
            worktree_ops: tokio::sync::Mutex::new(()),
            checkout_locks: CheckoutLocks::default(),
            writer_claims: tokio::sync::Mutex::new(()),
            stop_deadline: overrides.stop_deadline,
            codex_turn_wait: overrides.codex_turn_wait,
            agent_cmd_override: overrides.agent_cmd,
            secrets_override: overrides.secrets,
            prewarmed: Mutex::new(HashMap::new()),
            cli_probes: Mutex::new(HashMap::new()),
            attach_counts: Mutex::new(HashMap::new()),
            session_interest: Mutex::new(HashMap::new()),
            last_cwd: Mutex::new(HashMap::new()),
            transcript_paths: Mutex::new(HashMap::new()),
            repetition_detector: Mutex::new(crate::repetition::RepetitionDetector::default()),
            relays: Mutex::new(HashMap::new()),
            board_link: Default::default(),
            host_links: Default::default(),
            program: program::ProgramHub::new(&overrides.resume_data_dir),
            stops: crate::stops::StopStore::new(&overrides.resume_data_dir),
        })
    }

    // ---- relays ----

    /// Relays follow the anchors: one per host that has an anchor here,
    /// refreshed when anchors change, torn down (ssh and all) when a host's
    /// last anchor goes. Called at boot and after any anchor add/remove.
    pub fn ensure_relays(self: &Arc<Self>) {
        let Ok(projects) = self.store.projects() else {
            return;
        };
        let hosts: std::collections::HashSet<String> =
            projects.iter().filter_map(|p| p.host.clone()).collect();
        let mut relays = self.relays.lock().unwrap();
        for host in &hosts {
            match relays.get(host) {
                Some(relay) => relay.refresh_anchors(self),
                None => {
                    tracing::info!(host = %host, "starting relay");
                    let relay = crate::relay::Relay::spawn(self.clone(), host.clone());
                    relays.insert(host.clone(), relay);
                }
            }
        }
        let gone: Vec<String> = relays
            .keys()
            .filter(|h| !hosts.contains(*h))
            .cloned()
            .collect();
        for host in &gone {
            tracing::info!(host = %host, "stopping relay: no anchors left");
            if let Some(relay) = relays.remove(host) {
                relay.stop(self);
            }
        }
        drop(relays);
        for host in gone {
            for (parent, edge) in self.take_parked_wakes(&host) {
                tracing::info!(%parent, child = %edge.id, %host, "releasing a wake parked for a removed host");
                self.advance_wakes(&parent, &[edge], WakeState::Done);
            }
        }
    }

    /// Removing a mirrored project row means "stop showing this host's
    /// checkout here", never "delete it on the host": the local anchors it
    /// covers go, and the relay takes the rows back.
    fn detach_mirrored_project(self: &Arc<Self>, id: &ProjectId) -> Option<Result<()>> {
        let relays = self.relays.lock().unwrap();
        let (host, root) = relays.values().find_map(|r| {
            let m = r.mirror.lock().unwrap();
            m.projects
                .iter()
                .find(|p| &p.id == id)
                .map(|p| (r.host.clone(), p.repo_path.clone()))
        })?;
        drop(relays);
        Some((|| {
            let projects = self.store.projects()?;
            for anchor in projects
                .iter()
                .filter(|p| p.host.as_deref() == Some(&host) && p.repo_path.starts_with(&root))
            {
                self.store.delete_project(&anchor.id)?;
            }
            self.ensure_relays();
            Ok(())
        })())
    }

    /// The relay whose mirror a request addresses, if any.
    pub fn relay_for_request(&self, req: &ClientRequest) -> Option<Arc<crate::relay::Relay>> {
        let relays = self.relays.lock().unwrap();
        relays.values().find(|r| r.owns_request(req)).cloned()
    }

    /// Whether a session is mirrored from some host (its PTY isn't here).
    pub fn is_mirrored_session(&self, sref: &SessionRef) -> bool {
        self.relays
            .lock()
            .unwrap()
            .values()
            .any(|r| r.owns_session(sref))
    }

    /// Mirrored entities, for the snapshot. The local `host:/path` rows
    /// stay hidden: the host's own project row (stamped with the host)
    /// stands in for them.
    fn mirrored(&self) -> Vec<crate::relay::Mirror> {
        self.relays
            .lock()
            .unwrap()
            .values()
            .map(|r| r.mirror.lock().unwrap().clone())
            .collect()
    }

    // ---- status machine plumbing ----

    /// Feed one hook (or synthetic) event through the agent's status machine
    /// and apply the resulting effects (persist + broadcast).
    pub fn apply_hook_event(
        self: &Arc<Self>,
        agent_id: &AgentId,
        event: HookEvent,
        session_id: Option<String>,
    ) {
        // A `term:`-prefixed id is a shell tab's hook env: the event drives
        // the terminal's own status, not an agent row.
        if let Some(tid) = agent_id.as_str().strip_prefix(TERMINAL_HOOK_PREFIX) {
            self.apply_terminal_hook_event(&TerminalId(tid.to_string()), event, session_id);
            return;
        }
        self.apply_agent_hook_if(agent_id, event, session_id, || true);
    }

    /// Whether the event reached the session's row.
    fn apply_agent_hook_if(
        self: &Arc<Self>,
        agent_id: &AgentId,
        event: HookEvent,
        session_id: Option<String>,
        is_current: impl FnOnce() -> bool,
    ) -> bool {
        let (probe, turn) = match self.status_machines.lock().unwrap().get(agent_id) {
            Some(m) => (m.wants_command_probe(&event), m.turn()),
            None => (
                matches!(event, HookEvent::Stop | HookEvent::Progress { busy: false }),
                0,
            ),
        };
        let command_running = probe.then(|| self.agent_command_running(agent_id));
        let _delivery = self.status_delivery.lock().unwrap();
        if !is_current() {
            return false;
        }
        let submitted = matches!(event, HookEvent::UserPromptSubmit);
        enum Outcome {
            Effects(Vec<Effect>),
            UnknownAgent(HookEvent, Option<String>),
        }
        let outcome = {
            let mut machines = self.status_machines.lock().unwrap();
            let machine = match machines.entry(agent_id.clone()) {
                std::collections::hash_map::Entry::Occupied(e) => Some(e.into_mut()),
                std::collections::hash_map::Entry::Vacant(slot) => {
                    // Lazily seed from the persisted row.
                    match self.store.get_agent(agent_id) {
                        Ok(Some(agent)) => Some(
                            slot.insert(
                                AgentStatusMachine::for_kind(
                                    agent.status,
                                    agent.session_id,
                                    agent.kind,
                                )
                                .spawned(agent.spawned_by.is_some()),
                            ),
                        ),
                        _ => None,
                    }
                }
            };
            match machine {
                Some(m) => {
                    let now = Instant::now();
                    let sid = session_id.as_deref();
                    Outcome::Effects(
                        match command_running.filter(|_| m.wants_command_probe(&event)) {
                            Some(running) => m.handle_probed(event, sid, running, turn, now),
                            None => m.handle(event, sid, now),
                        },
                    )
                }
                None => Outcome::UnknownAgent(event, session_id),
            }
        };
        match outcome {
            Outcome::Effects(effects) => {
                self.apply_status_effects(agent_id, effects);
                // UserPromptSubmit is a session-capturing event, always
                // accepted for a known row. PTY progress may already have
                // set Running, leaving no SetStatus effect for this hook.
                if submitted {
                    let _ = self
                        .collect_events
                        .send(crate::collect::CollectEvent::Prompt(agent_id.clone()));
                }
                true
            }
            // The menu watcher offers it again until the row exists; a
            // buffered copy could outlive the menu.
            Outcome::UnknownAgent(HookEvent::Menu { .. }, _) => false,
            // Ids with no row are prewarmed sessions (buffer for replay at
            // adoption) or stale env / deleted agents (dropped, as before).
            Outcome::UnknownAgent(event, session_id) => {
                self.buffer_prewarm_hook(agent_id, event, session_id);
                false
            }
        }
    }

    fn agent_command_running(&self, id: &AgentId) -> bool {
        self.agents_command_running(vec![id.clone()])
            .pop()
            .is_some_and(|(_, running)| running)
    }

    fn agents_command_running(&self, ids: Vec<AgentId>) -> Vec<(AgentId, bool)> {
        let pids: Vec<(AgentId, Option<Option<u32>>)> = {
            let sessions = self.sessions.lock().unwrap();
            ids.into_iter()
                .map(|id| {
                    let pid = sessions
                        .get(&SessionRef::Agent(id.clone()))
                        .map(|session| session.child_pid);
                    (id, pid)
                })
                .collect()
        };
        if pids.iter().all(|(_, pid)| pid.is_none()) {
            return pids.into_iter().map(|(id, _)| (id, false)).collect();
        }
        let parents = command_parents();
        pids.into_iter()
            .map(|(id, pid)| {
                let running = pid.is_some_and(|pid| has_command_child(pid, parents.as_ref()));
                (id, running)
            })
            .collect()
    }

    fn buffer_prewarm_hook(
        &self,
        agent_id: &AgentId,
        event: HookEvent,
        session_id: Option<String>,
    ) {
        let mut pool = self.prewarmed.lock().unwrap();
        if let Some(entry) = pool.values_mut().find(|e| &e.agent_id == agent_id) {
            if entry.buffered_hooks.len() >= PREWARM_HOOK_BUFFER_CAP {
                entry.buffered_hooks.remove(0);
            }
            entry.buffered_hooks.push((event, session_id));
        }
    }

    /// Deferred-finish recheck across all machines (runs on a timer).
    pub fn tick_status_machines(self: &Arc<Self>) {
        let held: Vec<AgentId> = {
            let machines = self.status_machines.lock().unwrap();
            machines
                .iter()
                .filter(|(_, m)| m.command_held())
                .map(|(id, _)| id.clone())
                .collect()
        };
        let probes = self.agents_command_running(held);
        let _delivery = self.status_delivery.lock().unwrap();
        let now = Instant::now();
        let ticked: Vec<(AgentId, Vec<Effect>)> = {
            let mut machines = self.status_machines.lock().unwrap();
            for (id, running) in probes {
                if let Some(m) = machines.get_mut(&id) {
                    m.handle(HookEvent::CommandProbe { running }, None, now);
                }
            }
            machines
                .iter_mut()
                .map(|(id, m)| (id.clone(), m.tick(now)))
                .collect()
        };
        for (id, effects) in ticked {
            self.apply_status_effects(&id, effects);
        }
        let ticked: Vec<(TerminalId, Vec<Effect>)> = {
            let mut machines = self.terminal_status_machines.lock().unwrap();
            machines
                .iter_mut()
                .map(|(id, m)| (id.clone(), m.tick(now)))
                .collect()
        };
        for (id, effects) in ticked {
            self.apply_terminal_status_effects(&id, effects);
        }
    }

    pub fn record_transcript_path(&self, agent_id: &AgentId, path: &str) {
        if !path.is_empty() {
            self.transcript_paths
                .lock()
                .unwrap()
                .insert(agent_id.clone(), PathBuf::from(path));
        }
    }

    pub fn poll_repetitions(self: &Arc<Self>) {
        let Ok((projects, worktrees, agents, _)) = self.store.load_tree() else {
            return;
        };
        let local_projects: HashSet<_> = projects
            .iter()
            .filter(|p| p.host.is_none())
            .map(|p| &p.id)
            .collect();
        let local_worktrees: HashMap<_, _> = worktrees
            .iter()
            .filter(|w| local_projects.contains(&w.project_id))
            .map(|w| (&w.id, PathBuf::from(&w.path)))
            .collect();
        let active: HashSet<AgentId> = agents
            .iter()
            .filter(|a| !a.archived && local_worktrees.contains_key(&a.worktree_id))
            .map(|a| a.id.clone())
            .collect();
        {
            self.repetition_detector
                .lock()
                .unwrap()
                .retain_sessions(&active);
            self.transcript_paths
                .lock()
                .unwrap()
                .retain(|id, _| active.contains(id));
        }

        let mut triggered = Vec::new();
        for agent in agents.iter().filter(|a| {
            !a.archived
                && a.status == AgentStatus::Running
                && local_worktrees.contains_key(&a.worktree_id)
        }) {
            let path = self
                .transcript_paths
                .lock()
                .unwrap()
                .get(&agent.id)
                .cloned()
                .or_else(|| {
                    if agent.kind != AgentKind::Claude {
                        return None;
                    }
                    let sid = agent.session_id.as_deref()?;
                    let cwd = self
                        .last_cwd
                        .lock()
                        .unwrap()
                        .get(&agent.id)
                        .cloned()
                        .or_else(|| local_worktrees.get(&agent.worktree_id).cloned())?;
                    crate::repetition::claude_transcript_path(&cwd, sid)
                });
            let Some(path) = path else {
                continue;
            };
            let alerts = self
                .repetition_detector
                .lock()
                .unwrap()
                .poll_session(&agent.id, &path);
            for alert in alerts {
                tracing::warn!(
                    agent_id = %agent.id,
                    agent_name = %agent.name,
                    tool = %alert.tool_name,
                    count = alert.count,
                    outcome = alert.outcome_label(),
                    "possible tool repetition detected"
                );
                if let Some(parent) = agent.spawned_by.clone() {
                    let line =
                        crate::repetition::format_wake_message(&agent.name, &agent.id, &alert);
                    triggered.push((parent, line));
                }
            }
        }

        for (parent, line) in triggered {
            let parent_live = matches!(
                self.store.get_agent(&parent),
                Ok(Some(row)) if !row.archived
            );
            if !parent_live {
                continue;
            }
            let daemon = self.clone();
            tokio::spawn(async move {
                daemon.deliver_repetition_wake(parent, line).await;
            });
        }
    }

    async fn deliver_repetition_wake(self: &Arc<Self>, parent: AgentId, line: String) {
        let pty = match self.wake_session(&parent).await {
            Ok(pty) => pty,
            Err(e) => {
                tracing::warn!(%parent, error = %e, "repetition wake could not open parent session");
                return;
            }
        };
        match self
            .submit_line_if(&parent, &pty, &line, FeedbackPolicy::Wait, || {
                Ok(Gate::Open)
            })
            .await
        {
            Ok(()) => tracing::info!(%parent, "repetition wake delivered"),
            Err(e) => tracing::warn!(%parent, error = %e, "repetition wake failed"),
        }
    }

    /// Feed a shell tab's hook event (its env reports as `term:<id>`)
    /// through the terminal's status machine. Ids with no terminal row
    /// (deleted tab, stale env copied elsewhere) are dropped.
    fn apply_terminal_hook_event(
        &self,
        id: &TerminalId,
        event: HookEvent,
        session_id: Option<String>,
    ) {
        let effects = {
            let mut machines = self.terminal_status_machines.lock().unwrap();
            match machines.entry(id.clone()) {
                std::collections::hash_map::Entry::Occupied(e) => {
                    e.into_mut()
                        .handle(event, session_id.as_deref(), Instant::now())
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    match self.store.get_terminal(id) {
                        Ok(Some(term)) => slot
                            .insert(AgentStatusMachine::new(
                                term.status.unwrap_or(AgentStatus::Fresh),
                                None,
                            ))
                            .handle(event, session_id.as_deref(), Instant::now()),
                        _ => return,
                    }
                }
            }
        };
        self.apply_terminal_status_effects(id, effects);
    }

    fn apply_terminal_status_effects(&self, id: &TerminalId, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::SetStatus(status) => {
                    if let Err(e) = self.store.set_terminal_status(id, Some(status)) {
                        tracing::warn!(error = %e, "persist terminal status failed");
                    }
                    // Terminals have no StatusChanged lane — the upsert
                    // carries the new status like any other terminal edit.
                    let _ = self.broadcast_terminal(id);
                }
                // A hand-run CLI's resume id belongs to nobody: there is no
                // agent row to resume it from.
                Effect::SaveSessionId(_) => {}
            }
        }
    }

    /// The tab's shell died — whatever CLI reported status inside it is
    /// gone too: drop its machine and clear the persisted status.
    fn clear_terminal_status(&self, id: &TerminalId) {
        self.terminal_status_machines.lock().unwrap().remove(id);
        if let Err(e) = self.store.set_terminal_status(id, None) {
            tracing::warn!(error = %e, "clear terminal status failed");
        }
    }

    fn apply_status_effects(self: &Arc<Self>, agent_id: &AgentId, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::SetStatus(status) => {
                    let prior = self
                        .store
                        .get_agent(agent_id)
                        .ok()
                        .flatten()
                        .map(|a| a.status);
                    let owed =
                        owed_wake(&self.store, agent_id, status, prior).unwrap_or_else(|e| {
                            tracing::warn!(%agent_id, error = %e, "could not queue parent wake");
                            None
                        });
                    let changed_at = match self
                        .store
                        .set_agent_status_holding(agent_id, status, owed)
                    {
                        Ok((stamp, held)) => {
                            if let Some(pty) = self.session(&SessionRef::Agent(agent_id.clone())) {
                                // A send watches the screen for menus itself.
                                if status == AgentStatus::NeedsFeedback
                                    && !self.only_a_menu_holds(agent_id)
                                {
                                    pty.feedback_interrupted
                                        .store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                                pty.last_client_input_at
                                    .store(i64::MIN, std::sync::atomic::Ordering::Relaxed);
                            }
                            if let Some((parent, edge)) = held {
                                self.schedule_wake(parent, edge, false);
                            }
                            stamp
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "persist status failed");
                            epoch_ms()
                        }
                    };
                    self.broadcast(ServerEvent::StatusChanged {
                        agent: agent_id.clone(),
                        status,
                        changed_at,
                    });
                    let _ = self
                        .collect_events
                        .send(crate::collect::CollectEvent::Status(
                            agent_id.clone(),
                            status,
                        ));
                }
                Effect::SaveSessionId(sid) => {
                    if let Err(e) = self.store.set_agent_session_id(agent_id, Some(&sid)) {
                        tracing::warn!(error = %e, "persist session id failed");
                    }
                }
            }
        }
    }

    /// A mirrored child's status delta from its host: the parent's own
    /// daemon is the one with its row, so every other viewer skips it.
    pub(crate) fn queue_relayed_wake(
        self: &Arc<Self>,
        child: &Agent,
        status: AgentStatus,
        project: String,
        host: &str,
    ) {
        let Some(parent) = child.spawned_by.clone().filter(|_| settles(status)) else {
            return;
        };
        match self.store.get_agent(&parent) {
            Ok(Some(row)) if !row.archived => self.enqueue_wake(
                parent,
                WakeEdge {
                    id: child.id.clone(),
                    name: child.name.clone(),
                    status,
                    project: Some(project),
                    host: Some(host.to_owned()),
                    changed_at: child.status_changed_at,
                    generation: 0,
                },
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!(%parent, error = %e, "could not queue parent wake"),
        }
    }

    /// Schedule every wake the store holds for a lead; run once at boot. A
    /// wake the previous daemon had started typing may have reached its lead
    /// already, so it is dropped rather than typed a second time.
    pub(crate) fn replay_held_wakes(self: &Arc<Self>) {
        match self.store.held_wakes() {
            Ok(held) => {
                for (parent, edge, state) in held {
                    if state == WakeState::Typing {
                        tracing::warn!(%parent, child = %edge.id, "dropping a wake the previous daemon may have typed");
                        self.advance_wakes(&parent, &[edge], WakeState::Done);
                    } else {
                        self.schedule_wake(parent, edge, state == WakeState::Settled);
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "could not read held wakes"),
        }
    }

    /// The relay to `host` has its snapshot: wakes parked for its children go again.
    pub(crate) fn replay_parked_wakes(self: &Arc<Self>, host: &str) {
        for (parent, edge) in self.take_parked_wakes(host) {
            self.schedule_wake(parent, edge, true);
        }
    }

    fn take_parked_wakes(&self, host: &str) -> Vec<(AgentId, WakeEdge)> {
        let mut parked = self.parked_wakes.lock().unwrap();
        let (taken, kept) = std::mem::take(&mut *parked)
            .into_iter()
            .partition(|(_, edge)| edge.host.as_deref() == Some(host));
        *parked = kept;
        taken
    }

    fn enqueue_wake(self: &Arc<Self>, parent: AgentId, mut edge: WakeEdge) {
        match self.store.hold_wake(&parent, &edge) {
            Ok(generation) => edge.generation = generation,
            Err(e) => tracing::warn!(%parent, error = %e, "could not record parent wake"),
        }
        self.schedule_wake(parent, edge, false);
    }

    /// Every lead's held wakes, for `GetDaemonInfo`.
    pub(crate) fn held_wakes(&self) -> Vec<nebula_core::heartbeat::HeldWake> {
        match self.store.held_wakes() {
            Ok(held) => held
                .into_iter()
                .map(|(lead, edge, _)| nebula_core::heartbeat::HeldWake {
                    lead_id: lead,
                    child_id: edge.id,
                    child: edge.name,
                    status: edge.status,
                    project: edge.project,
                    changed_at_ms: edge.changed_at,
                })
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "could not read held wakes");
                Vec::new()
            }
        }
    }

    fn advance_wakes(&self, parent: &AgentId, edges: &[WakeEdge], state: WakeState) {
        if let Err(e) = self.store.advance_wakes(parent, edges, state) {
            tracing::warn!(%parent, error = %e, ?state, "could not record parent wakes");
        }
    }

    /// Move the settled edges whose child runs on a relayed host without a
    /// current snapshot and is not mirrored out of the batch: they stay held
    /// and go again when that host's snapshot arrives. The parked list is
    /// locked before the hosts are read, so a snapshot that lands meanwhile
    /// replays what this call parks.
    fn park_unmirrored(&self, parent: &AgentId) -> Settled {
        let mut parked_wakes = self.parked_wakes.lock().unwrap();
        let down: HashMap<String, HashSet<AgentId>> = self
            .relays
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, relay)| !relay.synced())
            .map(|(host, relay)| {
                let mirror = relay.mirror.lock().unwrap();
                (
                    host.clone(),
                    mirror.agents.iter().map(|a| a.id.clone()).collect(),
                )
            })
            .collect();
        let awaits_host = |edge: &WakeEdge| {
            edge.host
                .as_ref()
                .and_then(|host| down.get(host))
                .is_some_and(|mirrored| !mirrored.contains(&edge.id))
        };
        let mut batches = self.parent_batches.lock().unwrap();
        let batch = batches.get_mut(parent).unwrap();
        let pending = batch.edges.split_off(batch.settled);
        let (parked, ready): (Vec<_>, Vec<_>) = std::mem::take(&mut batch.edges)
            .into_iter()
            .partition(awaits_host);
        batch.edges = ready;
        batch.settled = batch.edges.len();
        batch.edges.extend(pending);
        if !parked.is_empty() {
            tracing::info!(%parent, count = parked.len(), "parent wake waits for its host");
            parked_wakes.extend(parked.into_iter().map(|edge| (parent.clone(), edge)));
        }
        settled_state(&mut batches, parent)
    }

    /// Add an edge to its lead's batch: a `settled` one joins the prefix
    /// that skips the open-queue check.
    fn schedule_wake(self: &Arc<Self>, parent: AgentId, edge: WakeEdge, settled: bool) {
        let mut batches = self.parent_batches.lock().unwrap();
        let start = !batches.contains_key(&parent);
        let batch = batches
            .entry(parent.clone())
            .or_insert_with(|| ParentBatch {
                deadline: tokio::time::Instant::now(),
                edges: Vec::new(),
                settled: 0,
            });
        if batch.edges.len() == batch.settled {
            batch.deadline = batch
                .deadline
                .max(tokio::time::Instant::now() + PARENT_WAKE_WINDOW);
        }
        if settled {
            batch.edges.insert(batch.settled, edge);
            batch.settled += 1;
        } else {
            batch.edges.push(edge);
        }
        if start {
            let daemon = self.clone();
            tokio::spawn(async move { daemon.flush_parent_batches(parent).await });
        }
    }

    async fn flush_parent_batches(self: &Arc<Self>, parent: AgentId) {
        let mut failures = 0;
        loop {
            let deadline = self.parent_batches.lock().unwrap()[&parent].deadline;
            tokio::time::sleep_until(deadline).await;
            match self.settle_wake_batch(&parent).await {
                Settled::Removed => return,
                Settled::Waiting => continue,
                Settled::Ready => {}
            }
            match self.park_unmirrored(&parent) {
                Settled::Removed => return,
                Settled::Waiting => continue,
                Settled::Ready => tracing::info!(%parent, "parent wake eligible"),
            }
            let pty = self.wake_session(&parent).await;
            let codex_until = tokio::time::Instant::now() + self.codex_turn_wait;
            let target = match &pty {
                Ok(pty) => self
                    .lock_ready(&parent, pty, codex_until)
                    .await
                    .map(|submission| (pty, submission)),
                Err(e) => Err(anyhow::anyhow!("{e:#}")),
            };
            match self.settle_wake_batch(&parent).await {
                Settled::Removed => return,
                Settled::Waiting => continue,
                Settled::Ready => {}
            }
            match self.park_unmirrored(&parent) {
                Settled::Removed => return,
                Settled::Waiting => continue,
                Settled::Ready => {}
            }
            let edges: Vec<_> = {
                let mut batches = self.parent_batches.lock().unwrap();
                let batch = batches.get_mut(&parent).unwrap();
                batch.withdraw_superseded();
                let settled = std::mem::take(&mut batch.settled);
                batch.edges.drain(..settled).collect()
            };
            if edges.is_empty() {
                continue;
            }
            let result = match target {
                Ok((pty, _submission)) => {
                    self.submit_wake(&parent, pty, edges.clone(), codex_until)
                        .await
                }
                Err(error) => Err(error),
            };
            let outcome = match result {
                Ok(()) => WakeState::Done,
                Err(e)
                    if matches!(e.downcast_ref(), Some(Undelivered::NotReady))
                        || (failures < WAKE_RETRIES && self.wake_retryable(&parent, &e)) =>
                {
                    self.advance_wakes(&parent, &edges, WakeState::Settled);
                    let not_ready = matches!(e.downcast_ref(), Some(Undelivered::NotReady));
                    if !not_ready {
                        failures += 1;
                        tracing::warn!(%parent, error = %e, attempt = failures, "parent wake failed, retrying");
                    }
                    let mut batches = self.parent_batches.lock().unwrap();
                    let batch = batches.get_mut(&parent).unwrap();
                    let mut retry = edges;
                    batch.settled += retry.len();
                    retry.append(&mut batch.edges);
                    batch.edges = retry;
                    batch.deadline = match not_ready {
                        true => tokio::time::Instant::now(),
                        false => {
                            tokio::time::Instant::now()
                                + PARENT_WAKE_WINDOW * 2u32.pow(failures - 1)
                        }
                    };
                    continue;
                }
                Err(e) if !typed(&e) && self.shutdown.is_cancelled() => {
                    tracing::info!(%parent, error = %e, "parent wake held for the next daemon");
                    WakeState::Settled
                }
                Err(e) if matches!(e.downcast_ref(), Some(Undelivered::Partial(_))) => {
                    tracing::warn!(%parent, error = %e, "parent wake partly typed");
                    WakeState::Done
                }
                Err(e) => {
                    tracing::warn!(%parent, error = %e, "parent wake dropped");
                    WakeState::Done
                }
            };
            self.advance_wakes(&parent, &edges, outcome);
            failures = 0;
            let mut batches = self.parent_batches.lock().unwrap();
            if batches[&parent].edges.is_empty() {
                batches.remove(&parent);
                return;
            }
        }
    }

    /// Settle the unsettled edges: a child's newer transition replaces its
    /// settled edge, and the finishes of children that own an open queue are
    /// dropped, since such a lead keeps working on its own. Edges arriving
    /// meanwhile stay unsettled for their own window.
    async fn settle_wake_batch(self: &Arc<Self>, parent: &AgentId) -> Settled {
        let fresh = {
            let mut batches = self.parent_batches.lock().unwrap();
            let batch = batches.get_mut(parent).unwrap();
            batch.withdraw_superseded();
            batch.edges.split_off(batch.settled)
        };
        let unfiltered = fresh.clone();
        let fresh = self.filter_quiet_finishes(fresh).await;
        let quiet: Vec<_> = unfiltered
            .into_iter()
            .filter(|e| !fresh.contains(e))
            .collect();
        self.advance_wakes(parent, &quiet, WakeState::Done);
        self.advance_wakes(parent, &fresh, WakeState::Settled);
        let mut batches = self.parent_batches.lock().unwrap();
        let batch = batches.get_mut(parent).unwrap();
        let later = batch.edges.split_off(batch.settled);
        batch.edges.extend(fresh);
        batch.settled = batch.edges.len();
        batch.edges.extend(later);
        batch.withdraw_superseded();
        settled_state(&mut batches, parent)
    }

    async fn filter_quiet_finishes(self: &Arc<Self>, mut edges: Vec<WakeEdge>) -> Vec<WakeEdge> {
        let last: HashMap<_, _> = edges.iter().map(|e| (&e.id, e.status)).collect();
        let finished: HashSet<_> = last
            .into_iter()
            .filter(|(_, status)| *status == AgentStatus::Finished)
            .map(|(id, _)| id.clone())
            .collect();
        if finished.is_empty() {
            return edges;
        }
        let daemon = self.clone();
        let owners = tokio::task::spawn_blocking(move || daemon.open_queue_owners(&finished)).await;
        match owners {
            Ok(Ok(owners)) => edges.retain(|e| !owners.contains(&e.id)),
            Ok(Err(e)) => tracing::warn!(error = %e, "could not read open queues for a wake"),
            Err(e) => tracing::warn!(error = %e, "open queue lookup for a wake panicked"),
        }
        edges
    }

    fn open_queue_owners(
        self: &Arc<Self>,
        finished: &HashSet<AgentId>,
    ) -> Result<HashSet<AgentId>> {
        #[cfg(test)]
        if let Some(probe) = self.open_queue_probe.lock().unwrap().clone() {
            probe(self, finished);
        }
        crate::heartbeat::open_queue_owners(self, finished)
    }

    /// A failed wake is tried again while its parent is unarchived and the
    /// daemon runs, unless its line was already typed: a second copy would
    /// stack in the input.
    fn wake_retryable(&self, parent: &AgentId, error: &anyhow::Error) -> bool {
        !typed(error)
            && !self.shutdown.is_cancelled()
            && self
                .store
                .get_agent(parent)
                .ok()
                .flatten()
                .is_some_and(|p| !p.archived)
    }

    /// The parent's PTY, resuming a reaped or parked one the way `nebula
    /// agent send` does; a resumed CLI gets until its prompt shows before
    /// the wake is typed.
    async fn wake_session(self: &Arc<Self>, parent: &AgentId) -> Result<Arc<PtySession>> {
        let sref = SessionRef::Agent(parent.clone());
        if let Some(pty) = self.session(&sref) {
            return Ok(pty);
        }
        let pty = self.ensure_session(&sref, 80, 24)?;
        self.wait_for_prompt(&pty).await;
        Ok(pty)
    }

    /// Give a resumed CLI time to show its prompt before anything is typed.
    pub(crate) async fn wait_for_prompt(&self, pty: &Arc<PtySession>) {
        let mut screens = pty.screen_updates();
        let _ = tokio::time::timeout(RESUMED_PROMPT_WAIT, async {
            while self.current_pty(pty) && !screens.changed().is_some_and(at_prompt) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
    }

    async fn ready_session(
        &self,
        session: &AgentId,
        pty: &Arc<PtySession>,
        codex_until: tokio::time::Instant,
    ) -> Result<()> {
        let mut events = self.events.subscribe();
        loop {
            let row = self.store.get_agent(session)?.context("missing session")?;
            anyhow::ensure!(!row.archived, "session archived");
            anyhow::ensure!(self.current_pty(pty), "session PTY stopped");
            let mid_codex_turn = mid_codex_turn(&row, codex_until);
            if row.status != AgentStatus::NeedsFeedback && !mid_codex_turn && !pty.menu_on_screen()
            {
                return Ok(());
            }
            loop {
                tokio::select! {
                    _ = self.shutdown.cancelled() => bail!("daemon shutting down"),
                    _ = tokio::time::sleep_until(codex_until), if mid_codex_turn => break,
                    _ = tokio::time::sleep(PTY_RECHECK) => break,
                    event = events.recv() => match event {
                        Ok(ServerEvent::StatusChanged { agent, .. }) if &agent == session => break,
                        Ok(ServerEvent::EntityUpserted { entity: Entity::Agent(a) }) if &a.id == session => break,
                        Ok(ServerEvent::EntityRemoved { id: EntityId::Agent(id) }) if &id == session => break,
                        Err(broadcast::error::RecvError::Lagged(_)) => break,
                        Err(broadcast::error::RecvError::Closed) => bail!("daemon event stream closed"),
                        _ => {}
                    }
                }
            }
        }
    }

    /// A wake's child, here or on a relayed host.
    fn wake_child(&self, id: &AgentId) -> Result<Option<Agent>> {
        Ok(self.store.get_agent(id)?.or_else(|| {
            self.mirrored()
                .into_iter()
                .find_map(|mirror| mirror.agents.into_iter().find(|a| &a.id == id))
        }))
    }

    async fn submit_wake(
        &self,
        parent: &AgentId,
        pty: &Arc<PtySession>,
        edges: Vec<WakeEdge>,
        codex_until: tokio::time::Instant,
    ) -> Result<()> {
        let (mut visible, mut omitted) = (Vec::new(), Vec::new());
        for edge in edges {
            match self.wake_child(&edge.id)? {
                Some(child) if child.archived => {
                    tracing::info!(%parent, child = %edge.id, "omitting archived child from wake");
                    omitted.push(edge);
                }
                // Started again since the edge was queued: its next
                // settle queues a fresh edge.
                Some(child)
                    if matches!(child.status, AgentStatus::Fresh | AgentStatus::Running)
                        && !cut_turn_stands(&edge, &child) =>
                {
                    tracing::info!(%parent, child = %edge.id, status = %child.status.as_str(), "omitting a child that started again from wake");
                    omitted.push(edge);
                }
                Some(_) => visible.push(edge),
                None => {
                    tracing::info!(%parent, child = %edge.id, "omitting deleted child from wake");
                    omitted.push(edge);
                }
            }
        }
        self.advance_wakes(parent, &omitted, WakeState::Done);
        if visible.is_empty() {
            return Ok(());
        }
        let line = wake_line(&visible);
        let record = |state| {
            self.store
                .advance_wakes(parent, &visible, state)
                .context("could not record a wake")
        };
        let current = || {
            let mut still = Vec::new();
            for edge in &visible {
                let reported = match self.wake_child(&edge.id)? {
                    // Parking a finished child changes nothing it reported.
                    Some(child) if !child.archived => {
                        child.status == edge.status
                            || child.status == AgentStatus::Disconnected
                            || cut_turn_stands(edge, &child)
                    }
                    _ => false,
                };
                if reported {
                    still.push(edge.clone());
                }
            }
            Ok((!still.is_empty()).then(|| wake_line(&still)))
        };
        self.submit_locked(
            parent,
            pty,
            &line,
            FeedbackPolicy::Wait,
            Gate::Open,
            codex_until,
            &record,
            &current,
        )
        .await?;
        let children = visible.iter().map(|e| &e.id).collect::<HashSet<_>>().len();
        tracing::info!(%parent, children, "parent wake delivered");
        Ok(())
    }

    /// Submit one printable line to the specified PTY, checking feedback before each frame.
    #[cfg(test)]
    async fn submit_line(
        &self,
        id: &AgentId,
        pty: &Arc<PtySession>,
        line: &str,
        feedback: FeedbackPolicy,
    ) -> std::result::Result<(), Undelivered> {
        self.submit_line_if(id, pty, line, feedback, || Ok(Gate::Open))
            .await
    }

    pub(crate) async fn submit_line_if(
        &self,
        id: &AgentId,
        pty: &Arc<PtySession>,
        line: &str,
        feedback: FeedbackPolicy,
        gate: impl Fn() -> Result<Gate>,
    ) -> std::result::Result<(), Undelivered> {
        let codex_until = tokio::time::Instant::now() + self.codex_turn_wait;
        loop {
            let _submission = match feedback {
                FeedbackPolicy::Skip
                    if pty
                        .waiting_senders
                        .load(std::sync::atomic::Ordering::SeqCst)
                        > 0 =>
                {
                    return Err(Undelivered::Superseded)
                }
                FeedbackPolicy::Skip => pty
                    .submission
                    .try_lock()
                    .map_err(|_| Undelivered::Superseded)?,
                FeedbackPolicy::Wait => self
                    .lock_ready(id, pty, codex_until)
                    .await
                    .map_err(Undelivered::Text)?,
            };
            let gate = gate().map_err(Undelivered::Text)?;
            match self
                .submit_locked(
                    id,
                    pty,
                    line,
                    feedback,
                    gate,
                    codex_until,
                    &|_| Ok(()),
                    &|| Ok(Some(line.to_owned())),
                )
                .await
            {
                Err(Undelivered::NotReady) => continue,
                result => return result,
            }
        }
    }

    /// The PTY's submission lock, taken once the session is ready for
    /// input, so a sender waiting out feedback or a Codex turn never holds
    /// it while a `nebula agent send` waits behind it.
    async fn lock_ready<'a>(
        &self,
        id: &AgentId,
        pty: &'a Arc<PtySession>,
        codex_until: tokio::time::Instant,
    ) -> Result<tokio::sync::MutexGuard<'a, ()>> {
        struct Waiting<'a>(&'a PtySession);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0
                    .waiting_senders
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        pty.waiting_senders
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _waiting = Waiting(pty);
        loop {
            self.ready_session(id, pty, codex_until).await?;
            let submission = pty.submission.lock().await;
            let row = self.store.get_agent(id)?.context("missing session")?;
            if row.status != AgentStatus::NeedsFeedback
                && !mid_codex_turn(&row, codex_until)
                && !pty.menu_on_screen()
            {
                return Ok(submission);
            }
        }
    }

    pub(crate) fn current_pty(&self, pty: &Arc<PtySession>) -> bool {
        !pty.was_killed()
            && self
                .session(&pty.sref)
                .is_some_and(|p| Arc::ptr_eq(&p, pty))
    }

    #[allow(clippy::too_many_arguments)]
    async fn submit_locked(
        &self,
        id: &AgentId,
        pty: &Arc<PtySession>,
        line: &str,
        feedback: FeedbackPolicy,
        gate: Gate,
        codex_until: tokio::time::Instant,
        record: &(dyn Fn(WakeState) -> Result<()> + Sync),
        current: &(dyn Fn() -> Result<Option<String>> + Sync),
    ) -> std::result::Result<(), Undelivered> {
        use std::sync::atomic::Ordering::Relaxed;
        if !line.chars().all(|c| line_character(&c)) {
            return Err(Undelivered::Text(anyhow::anyhow!(
                "line contains a control character"
            )));
        }
        let input_count_at_text = std::sync::atomic::AtomicU64::new(0);
        // `proven_at`: the client input count a menu's leftovers were read at.
        let write = |frame: Frame, proven_at: Option<u64>| {
            let enter = frame == Frame::Enter;
            let failed = if enter {
                Undelivered::Enter
            } else {
                Undelivered::Text
            };
            let _delivery = self.status_delivery.lock().unwrap();
            if !self.current_pty(pty) {
                return Err(if enter {
                    Undelivered::Enter(anyhow::anyhow!("session PTY stopped before the Enter"))
                } else {
                    Undelivered::Superseded
                });
            }
            let row = self
                .store
                .get_agent(id)
                .map_err(failed)?
                .context("missing session")
                .map_err(failed)?;
            if row.archived {
                return Err(failed(anyhow::anyhow!("session archived")));
            }
            if row.status == AgentStatus::NeedsFeedback
                || (!enter && mid_codex_turn(&row, codex_until))
                || pty.menu_on_screen()
                || proven_at.is_some_and(|count| {
                    pty.client_input_count.load(Relaxed) != count
                        || pty.client_writes.load(Relaxed) > 0
                })
            {
                return Ok(None);
            }
            if enter && pty.feedback_interrupted.load(Relaxed) {
                return Err(failed(anyhow::anyhow!(
                    "feedback interrupted the submission"
                )));
            }
            match &gate {
                Gate::Closed => return Err(Undelivered::Superseded),
                Gate::Held(seen) => {
                    if self.attached(&pty.sref)
                        && (pty.client_writes.load(Relaxed) > 0
                            || pty.last_client_input_at.load(Relaxed) >= row.status_changed_at)
                    {
                        return Err(Undelivered::Attached);
                    }
                    if !enter
                        && (row.status_changed_at != seen.status_changed_at
                            || (seen.screen_bound && pty.end_seq() != seen.end_seq)
                            || !seen.related.unchanged(self, id).map_err(failed)?)
                    {
                        return Err(Undelivered::Superseded);
                    }
                }
                Gate::Open => {}
            }
            if enter {
                if pty.client_input_count.load(Relaxed) != input_count_at_text.load(Relaxed) {
                    return Err(Undelivered::Enter(anyhow::anyhow!(
                        "client input interrupted the submission"
                    )));
                }
            } else {
                record(WakeState::Typing).map_err(Undelivered::Text)?;
                input_count_at_text.store(pty.client_input_count.load(Relaxed), Relaxed);
                pty.feedback_interrupted.store(false, Relaxed);
            }
            let data = match frame {
                Frame::Text(text) => text.as_bytes(),
                Frame::Clear => b"\x15",
                Frame::Enter => b"\r",
            };
            pty.type_input(data).map_err(|e| {
                match e.downcast_ref::<crate::pty::InputStopped>() {
                    Some(stopped) if stopped.sent > 0 => Undelivered::Partial(e),
                    _ => failed(e),
                }
            })?;
            crate::server::note_submitted(&pty.sref, data);
            Ok(Some(row))
        };
        if write(Frame::Text(line), None)?.is_none() {
            return Err(match feedback {
                FeedbackPolicy::Skip => Undelivered::Superseded,
                FeedbackPolicy::Wait => Undelivered::NotReady,
            });
        }
        let mut screens = pty.screen_updates();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let mut seen = screens.changed().is_some_and(|s| input_contains(s, line));
        let mut prompts = self.collect_events.subscribe();
        let mut line = line.to_owned();
        let mut proven_at = None;
        let mut line_waits = true;
        let before = loop {
            if line_waits {
                if let Some(row) = write(Frame::Enter, proven_at)? {
                    break row;
                }
            }
            if feedback == FeedbackPolicy::Skip
                || (proven_at.is_none() && !self.menu_opened(pty).await)
            {
                return Err(Undelivered::Enter(anyhow::anyhow!(
                    "feedback interrupted the submission"
                )));
            }
            record(WakeState::Settled).map_err(Undelivered::Text)?;
            let (left, count) = self
                .left_by_menu(id, pty, &line, codex_until, &mut prompts)
                .await
                .map_err(Undelivered::Text)?;
            let now = current().map_err(Undelivered::Text)?;
            proven_at = Some(count);
            line_waits = false;
            match (left, now) {
                (Left::Submitted, _) | (Left::Nothing, None) => return Ok(()),
                (Left::Line, Some(now)) if now == line => {
                    record(WakeState::Typing).map_err(Undelivered::Text)?;
                    input_count_at_text.store(count, Relaxed);
                }
                // The line is stale. The next pass types what is still true,
                // once the input reads empty.
                (Left::Line, now) => {
                    if write(Frame::Clear, proven_at)?.is_some() && now.is_none() {
                        return Ok(());
                    }
                    continue;
                }
                (Left::Nothing, Some(now)) => {
                    line = now;
                    if write(Frame::Text(&line), proven_at)?.is_none() {
                        continue;
                    }
                    proven_at = None;
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
            line_waits = true;
            seen |= screens.changed().is_some_and(|s| input_contains(s, &line));
        };
        let confirmed = async {
            loop {
                if !self.current_pty(pty) {
                    return Err(Undelivered::Enter(anyhow::anyhow!(
                        "session PTY stopped after the Enter"
                    )));
                }
                let current = self
                    .store
                    .get_agent(id)
                    .map_err(Undelivered::Enter)?
                    .context("missing session")
                    .map_err(Undelivered::Enter)?;
                if current.status == AgentStatus::Running
                    && (current.status != before.status
                        || current.status_changed_at != before.status_changed_at)
                {
                    return Ok(());
                }
                while let Ok(event) = prompts.try_recv() {
                    if matches!(event, crate::collect::CollectEvent::Prompt(agent) if &agent == id)
                    {
                        return Ok(());
                    }
                }
                if let Some(screen) = screens.changed() {
                    let pending = input_contains(screen, &line);
                    if seen && !pending {
                        return Ok(());
                    }
                    seen |= pending;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), confirmed)
            .await
            .unwrap_or(Err(Undelivered::Unconfirmed))
    }

    /// Read-only source validation for clean collection, including parked
    /// branch writers. Runs on the owning daemon, not the relay mirror.
    pub fn inspect_collect(&self, worktree: &WorktreeId, branch: &str) -> Result<()> {
        let _delivery = self.status_delivery.lock().unwrap();
        let row = self
            .store
            .get_worktree(worktree)?
            .context("source checkout disappeared")?;
        if row.branch != branch {
            bail!("source checkout changed branch; refresh and retry");
        }
        let (agents, terminals) = self.writers_on(&row, branch)?;
        let owners: Vec<_> = agents.iter().filter(|a| a.alive && !a.archived).collect();
        if owners.len() > 1
            || owners.iter().any(|a| {
                self.collect_owners.lock().unwrap().contains(&a.id)
                    || &a.worktree_id != worktree
                    || a.status != AgentStatus::Finished
                    || a.branch.as_deref().is_some_and(|b| b != branch)
            })
            || !terminals.is_empty()
        {
            bail!("source has busy, ambiguous, or parked writers; settle its sessions before collecting");
        }
        Ok(())
    }

    /// Every session on `checkout`, or on another checkout of its project
    /// while that one or the session's memory is on `branch`.
    fn writers_on(
        &self,
        checkout: &Worktree,
        branch: &str,
    ) -> Result<(Vec<Agent>, Vec<TerminalTab>)> {
        let ServerEvent::Snapshot {
            worktrees,
            mut agents,
            mut terminals,
            ..
        } = self.snapshot()?
        else {
            unreachable!()
        };
        let owns = |wid: &WorktreeId, remembered: Option<&str>| {
            wid == &checkout.id
                || worktrees.iter().any(|w| {
                    &w.id == wid
                        && w.project_id == checkout.project_id
                        && (w.branch == branch || remembered == Some(branch))
                })
        };
        agents.retain(|a| owns(&a.worktree_id, a.branch.as_deref()));
        terminals.retain(|t| owns(&t.worktree_id, t.branch.as_deref()));
        Ok((agents, terminals))
    }

    /// Validate source ownership and atomically check status before writing
    /// handoff input. Called on the source daemon, never its cached mirror.
    pub(crate) fn collect_input(
        &self,
        id: &AgentId,
        worktree: &WorktreeId,
        branch: &str,
        revision: i64,
        data: &[u8],
    ) -> Result<()> {
        let _delivery = self.status_delivery.lock().unwrap();
        let machines = self.status_machines.lock().unwrap();
        let agent = self.agent_entity(id)?;
        if agent.archived
            || !agent.alive
            || agent.status != AgentStatus::Finished
            || agent.status_changed_at != revision
            || &agent.worktree_id != worktree
            || machines
                .get(id)
                .is_some_and(|m| m.status() != AgentStatus::Finished)
        {
            bail!("source owner changed or is busy; inspect its session and retry");
        }
        let row = self
            .store
            .get_worktree(worktree)?
            .context("source checkout disappeared")?;
        if row.branch != branch || agent.branch.as_deref().is_some_and(|b| b != branch) {
            bail!("source checkout/owner changed branch; retry after inspecting ownership");
        }
        let (agents, terminals) = self.writers_on(&row, branch)?;
        if agents.iter().any(|a| &a.id != id && a.alive && !a.archived) || !terminals.is_empty() {
            bail!("multiple source writers; settle ownership before collecting");
        }
        let pty = self
            .session(&SessionRef::Agent(id.clone()))
            .context("source PTY disappeared")?;
        if pty.menu_on_screen() {
            bail!("a menu holds the source session's screen; answer it and retry");
        }
        pty.write_input(data)?;
        Ok(())
    }

    pub fn broadcast(&self, ev: ServerEvent) {
        let _ = self.events.send(ev);
    }

    /// Deliver an interactive client's Input frame to its current PTY.
    pub(crate) fn client_input(&self, session: &SessionRef, data: &[u8]) -> Result<()> {
        self.client_write(session, data, PtySession::write_input)
            .map(|_| ())
    }

    /// Deliver a key a client wants acknowledged (`agent key`), whole or not
    /// at all. It counts as client input, so a send never claims the input
    /// after it.
    pub(crate) fn acknowledged_input(&self, session: &SessionRef, data: &[u8]) -> Result<()> {
        self.client_write(session, data, PtySession::write_input_whole)?
            .context("Session has no live PTY")
    }

    /// Writes client input, counted under `status_delivery` so a send's
    /// ownership check sees it; `None` when the session has no live PTY.
    fn client_write(
        &self,
        session: &SessionRef,
        data: &[u8],
        write: fn(&PtySession, &[u8]) -> Result<()>,
    ) -> Result<Option<()>> {
        use std::sync::atomic::Ordering::Relaxed;
        let pty = {
            let _delivery = self.status_delivery.lock().unwrap();
            self.session(session).inspect(|pty| {
                pty.client_input_count.fetch_add(1, Relaxed);
                pty.client_writes.fetch_add(1, Relaxed);
                pty.last_client_input_at.store(epoch_ms(), Relaxed);
            })
        };
        let Some(pty) = pty else {
            return Ok(None);
        };
        {
            let _writing = ClientWrite {
                daemon: self,
                pty: &pty,
            };
            write(&pty, data)?;
        }
        crate::server::note_submitted(session, data);
        Ok(Some(()))
    }

    pub fn session(&self, sref: &SessionRef) -> Option<Arc<PtySession>> {
        self.sessions.lock().unwrap().get(sref).cloned()
    }

    pub fn is_alive(&self, sref: &SessionRef) -> bool {
        self.sessions.lock().unwrap().contains_key(sref)
    }

    /// (session, child pid) for every live PTY — the metrics reading's input.
    pub fn session_pids(&self) -> Vec<(SessionRef, u32)> {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(sref, s)| s.child_pid.map(|pid| (sref.clone(), pid)))
            .collect()
    }

    pub fn remove_session(&self, sref: &SessionRef) -> Option<Arc<PtySession>> {
        self.session_interest.lock().unwrap().remove(sref);
        self.sessions.lock().unwrap().remove(sref)
    }

    fn pending_pty_stops(&self) -> std::sync::MutexGuard<'_, Vec<std::thread::JoinHandle<()>>> {
        let mut watchdogs = self.pty_watchdogs.lock().unwrap();
        watchdogs.retain(|watchdog| !watchdog.is_finished());
        watchdogs
    }

    pub fn kill_session(&self, sref: &SessionRef) {
        let mut watchdogs = self.pending_pty_stops();
        if let Some(s) = self.remove_session(sref) {
            self.save_screen(&s);
            watchdogs.extend(s.kill());
        }
    }

    /// Wait for every live or stopping PTY to exit or receive SIGKILL.
    pub fn kill_all(&self) {
        let mut watchdogs = self.pending_pty_stops();
        let sessions: Vec<Arc<PtySession>> = self
            .sessions
            .lock()
            .unwrap()
            .drain()
            .map(|(_, s)| s)
            .collect();
        for s in sessions {
            self.save_screen(&s);
            watchdogs.extend(s.kill());
        }
        let pending = std::mem::take(&mut *watchdogs);
        drop(watchdogs);
        for watchdog in pending {
            watchdog.join().expect("pty kill watchdog panicked");
        }
    }

    /// Keep the stopping session's screen on disk for `ReadSession`. Rows
    /// without a store entry (the prewarm pool) are never read back.
    fn save_screen(&self, session: &PtySession) {
        if self.session_worktree(&session.sref).is_none() {
            return;
        }
        let (_, data) = session.snapshot(None);
        let (cols, rows) = session.size();
        let text = crate::pty::render::ring_to_text(&data, cols, rows, Some(SAVED_SCREEN_LINES));
        let path = nebula_core::paths::saved_screen_path(&session.sref);
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&path, text));
        if let Err(e) = written {
            tracing::warn!(session = ?session.sref, error = %e, "could not save the last screen");
        }
    }

    fn forget_screen(sref: &SessionRef) {
        let _ = std::fs::remove_file(nebula_core::paths::saved_screen_path(sref));
    }

    // ---- attach tracking & idle reaping ----

    pub(crate) fn attached(&self, sref: &SessionRef) -> bool {
        self.attach_counts.lock().unwrap().contains_key(sref)
    }

    /// A client attached to `sref` (the server dedupes re-attaches per
    /// connection). While any attachment exists, the session counts as
    /// "in view".
    pub fn note_attached(&self, sref: &SessionRef) {
        *self
            .attach_counts
            .lock()
            .unwrap()
            .entry(sref.clone())
            .or_insert(0) += 1;
        self.touch_session(sref);
    }

    /// A client detached from `sref` (or its connection dropped). Restamps
    /// the session so the idle clock starts at "stopped looking", not at
    /// spawn time.
    pub fn note_detached(&self, sref: &SessionRef) {
        let mut counts = self.attach_counts.lock().unwrap();
        if let Some(n) = counts.get_mut(sref) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                counts.remove(sref);
            }
        }
        drop(counts);
        self.touch_session(sref);
    }

    /// Stamp `sref` as just-looked-at for the idle reaper.
    fn touch_session(&self, sref: &SessionRef) {
        self.session_interest
            .lock()
            .unwrap()
            .insert(sref.clone(), Instant::now());
    }

    /// Kill idle sessions no client is attached to, per
    /// `session_idle_timeout` — this bounds what prewarming and
    /// walked-away-from sessions cost. "In view" = attached (main pane or
    /// split), not the whole worktree: workers pile up on the primary, so a
    /// worktree-wide rule would keep hundreds of them alive. Attached
    /// sessions get their stamps refreshed instead, and detach stamps too,
    /// so the full timeout starts only when the user leaves the tab.
    /// Spared regardless of age: pinned agents (the user's "never kill
    /// this" mark — a schedule or loop is invisible to the status machine),
    /// agents that are running, waiting on feedback, or still have a command
    /// running (a background job outlives the turn that started it),
    /// terminals with a command running, and prewarm-pool sessions
    /// (`reap_prewarmed` owns those). A reaped session revives on the next
    /// attach or prewarm; agents resume their conversation.
    pub fn reap_idle_sessions(self: &Arc<Self>) {
        if let Some(timeout) = crate::config::Config::load().session_idle_timeout() {
            self.reap_sessions_idle_for(timeout);
        }
    }

    fn reap_sessions_idle_for(self: &Arc<Self>, timeout: Duration) {
        let sessions: Vec<(SessionRef, Arc<PtySession>)> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let attached: std::collections::HashSet<SessionRef> =
            self.attach_counts.lock().unwrap().keys().cloned().collect();
        let now = Instant::now();
        for (sref, session) in sessions {
            // No store row = prewarm-pool session (or deleted mid-sweep).
            if self.session_worktree(&sref).is_none() {
                continue;
            }
            if attached.contains(&sref) {
                self.touch_session(&sref);
                continue;
            }
            let age = {
                let mut interest = self.session_interest.lock().unwrap();
                // A missing stamp (session predating the map) starts aging now.
                now.duration_since(*interest.entry(sref.clone()).or_insert(now))
            };
            if age < timeout {
                continue;
            }
            let spared = match &sref {
                SessionRef::Agent(id) => match self.store.get_agent(id).ok().flatten() {
                    // Pinned = the user marked it worth keeping (schedules,
                    // loops the status can't see) — never reap.
                    Some(agent) => {
                        agent.pinned
                            || matches!(
                                agent.status,
                                AgentStatus::Running | AgentStatus::NeedsFeedback
                            )
                            || agent_has_command_child(&session)
                            || self.awaits_children(id)
                            || self.parent_batches.lock().unwrap().contains_key(id)
                    }
                    // Row vanished mid-sweep: its delete kills the PTY anyway.
                    None => true,
                },
                SessionRef::Terminal(_) => shell_has_children(&session),
            };
            if spared {
                continue;
            }
            tracing::info!(session = ?sref, idle_secs = age.as_secs(), "reaping idle session");
            self.kill_session(&sref);
            let _ = self.broadcast_session(&sref);
        }
    }

    /// A parent with a live child must stay up for the child's wake. A local
    /// or mirrored child without a live PTY never settles on its own, so it
    /// does not count.
    fn awaits_children(&self, id: &AgentId) -> bool {
        let unsettled = |status: &AgentStatus, archived: bool| {
            !archived && matches!(status, AgentStatus::Fresh | AgentStatus::Running)
        };
        let local = self.store.child_revisions(id).is_ok_and(|children| {
            children.iter().any(|(child, (_, status, archived))| {
                unsettled(status, *archived) && self.is_alive(&SessionRef::Agent(child.clone()))
            })
        });
        local
            || self.mirrored().iter().flat_map(|m| &m.agents).any(|child| {
                child.spawned_by.as_ref() == Some(id)
                    && child.alive
                    && unsettled(&child.status, child.archived)
            })
    }

    /// The worktree a session's row lives under; None when the row is gone
    /// or never existed (prewarm pool).
    fn session_worktree(&self, sref: &SessionRef) -> Option<WorktreeId> {
        match sref {
            SessionRef::Agent(id) => self
                .store
                .get_agent(id)
                .ok()
                .flatten()
                .map(|a| a.worktree_id),
            SessionRef::Terminal(id) => self
                .store
                .get_terminal(id)
                .ok()
                .flatten()
                .map(|t| t.worktree_id),
        }
    }

    // ---- snapshot ----

    pub fn snapshot(&self) -> Result<ServerEvent> {
        let (mut projects, mut worktrees, mut agents, mut terminals) = self.store.load_tree()?;
        // Remote projects are shown through their host daemon's rows.
        projects.retain(|p| p.host.is_none());
        for m in self.mirrored() {
            projects.extend(m.projects);
            worktrees.extend(m.worktrees);
            agents.extend(m.agents);
            terminals.extend(m.terminals);
        }
        {
            let sessions = self.sessions.lock().unwrap();
            // Mirrored rows keep the liveness their host reported.
            for a in &mut agents {
                if self.is_mirrored_session(&SessionRef::Agent(a.id.clone())) {
                    continue;
                }
                a.alive = sessions.contains_key(&SessionRef::Agent(a.id.clone()));
                program::decorate_agent(
                    a,
                    sessions.get(&SessionRef::Agent(a.id.clone())).map(|s| &**s),
                );
            }
            for t in &mut terminals {
                let sref = SessionRef::Terminal(t.id.clone());
                if self.is_mirrored_session(&sref) {
                    continue;
                }
                t.alive = sessions.contains_key(&sref);
                program::decorate_terminal(t, sessions.get(&sref).map(|s| &**s));
            }
        }
        Ok(ServerEvent::Snapshot {
            workspaces: self.store.load_workspaces()?,
            active_workspace: self.store.active_workspace_id()?,
            projects,
            worktrees,
            agents,
            terminals,
            pr_seen: self.store.load_pr_seen()?,
            ui_state: self.store.load_ui_state()?,
        })
    }

    fn agent_entity(&self, id: &AgentId) -> Result<Agent> {
        let mut agent = self.store.get_agent(id)?.context("agent not found")?;
        let session = self.session(&SessionRef::Agent(id.clone()));
        agent.alive = session.is_some();
        program::decorate_agent(&mut agent, session.as_deref());
        Ok(agent)
    }

    fn terminal_entity(&self, id: &TerminalId) -> Result<TerminalTab> {
        let mut term = self.store.get_terminal(id)?.context("terminal not found")?;
        let sref = SessionRef::Terminal(id.clone());
        let sessions = self.sessions.lock().unwrap();
        term.alive = sessions.contains_key(&sref);
        program::decorate_terminal(&mut term, sessions.get(&sref).map(|s| &**s));
        Ok(term)
    }

    fn broadcast_agent(&self, id: &AgentId) -> Result<()> {
        let entity = Entity::Agent(self.agent_entity(id)?);
        self.broadcast(ServerEvent::EntityUpserted { entity });
        Ok(())
    }

    fn broadcast_terminal(&self, id: &TerminalId) -> Result<()> {
        let entity = Entity::Terminal(self.terminal_entity(id)?);
        self.broadcast(ServerEvent::EntityUpserted { entity });
        Ok(())
    }

    fn broadcast_session(&self, sref: &SessionRef) -> Result<()> {
        match sref {
            SessionRef::Agent(id) => self.broadcast_agent(id),
            SessionRef::Terminal(id) => self.broadcast_terminal(id),
        }
    }

    // ---- workspaces ----

    /// Validated, trimmed workspace name, checked for collisions (excluding
    /// `except` on renames).
    fn checked_workspace_name(&self, name: &str, except: Option<&WorkspaceId>) -> Result<String> {
        let name = name.trim();
        if name.is_empty() {
            bail!("workspace name is empty");
        }
        if let Some(existing) = self.store.workspace_by_name(name)? {
            if Some(&existing) != except {
                bail!("a workspace named '{name}' already exists");
            }
        }
        Ok(name.to_string())
    }

    /// Create a workspace. Does not open it — `workspace open` stays a
    /// separate, explicit step.
    pub fn add_workspace(self: &Arc<Self>, name: &str) -> Result<EntityId> {
        let name = self.checked_workspace_name(name, None)?;
        let workspace = Workspace {
            id: WorkspaceId::generate(),
            name,
        };
        self.store.insert_workspace(&workspace)?;
        self.broadcast(ServerEvent::EntityUpserted {
            entity: Entity::Workspace(workspace.clone()),
        });
        Ok(EntityId::Workspace(workspace.id))
    }

    pub fn rename_workspace(self: &Arc<Self>, id: &WorkspaceId, name: &str) -> Result<()> {
        let mut workspace = self
            .store
            .get_workspace(id)?
            .context("workspace not found")?;
        workspace.name = self.checked_workspace_name(name, Some(id))?;
        self.store.rename_workspace(id, &workspace.name)?;
        self.broadcast(ServerEvent::EntityUpserted {
            entity: Entity::Workspace(workspace),
        });
        Ok(())
    }

    /// Delete a workspace. Only empty ones go — its projects are the user's
    /// to move or remove first — and never the last one. Deleting the open
    /// workspace opens another one first so clients always have a live scope.
    pub fn remove_workspace(self: &Arc<Self>, id: &WorkspaceId) -> Result<()> {
        self.store
            .get_workspace(id)?
            .context("workspace not found")?;
        let projects = self.store.count_workspace_projects(id)?;
        if projects > 0 {
            bail!(
                "workspace still has {projects} project{} — remove them first",
                if projects == 1 { "" } else { "s" }
            );
        }
        if self.store.count_workspaces()? <= 1 {
            bail!("cannot delete the last workspace");
        }
        if self.store.active_workspace_id()? == *id {
            let fallback = self
                .store
                .load_workspaces()?
                .into_iter()
                .find(|w| &w.id != id)
                .context("no workspace left to open")?;
            self.store.set_active_workspace(&fallback.id)?;
            self.broadcast(ServerEvent::ActiveWorkspaceChanged { id: fallback.id });
        }
        self.store.delete_workspace(id)?;
        self.broadcast(ServerEvent::EntityRemoved {
            id: EntityId::Workspace(id.clone()),
        });
        Ok(())
    }

    /// Make `id` the open workspace (daemon-global; every client follows).
    pub fn open_workspace(self: &Arc<Self>, id: &WorkspaceId) -> Result<()> {
        self.store
            .get_workspace(id)?
            .context("workspace not found")?;
        if self.store.active_workspace_id()? == *id {
            return Ok(()); // already open
        }
        self.store.set_active_workspace(id)?;
        self.broadcast(ServerEvent::ActiveWorkspaceChanged { id: id.clone() });
        Ok(())
    }

    // ---- projects ----

    pub async fn add_project(
        self: &Arc<Self>,
        path: &Path,
        name: Option<String>,
        create_missing: bool,
        host: Option<String>,
    ) -> Result<EntityId> {
        // A remote checkout is an *anchor*: the host's own daemon adopts
        // the repo (normalizing to its toplevel, rejecting non-repos) once
        // the relay hands it the path, and mirrors everything back. Nothing
        // to probe from here beyond a `~`, which only the remote shell can
        // expand.
        if let Some(host) = host {
            let path = if path.starts_with("~") {
                let rest = path.strip_prefix("~").unwrap_or(path);
                git::remote_home(&host)
                    .await
                    .with_context(|| format!("resolve ~ on {host}"))?
                    .join(rest)
            } else {
                path.to_path_buf()
            };
            let workspace_id = self.store.active_workspace_id()?;
            if self
                .store
                .project_in_workspace_on(&path, &workspace_id, Some(&host))?
                .is_some()
            {
                bail!(
                    "project already added to this workspace: {host}:{}",
                    path.display()
                );
            }
            let name = name.unwrap_or_else(|| {
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "project".into())
            });
            let project = Project {
                id: ProjectId::generate(),
                name,
                workspace_id,
                repo_path: path,
                sort_order: self.store.next_project_sort_order()?,
                divider_after: false,
                divider_label: None,
                divider_before: false,
                divider_before_label: None,
                host: Some(host),
            };
            self.store.insert_project(&project)?;
            self.ensure_relays();
            // A local checkout of the same project lends the new anchor
            // its `.env`s — the host's clone has none — in the background,
            // and never over ones the host already has.
            let projects = self.store.projects()?;
            if let Some(twin) = projects.iter().find(|p| {
                p.host.is_none() && p.name == project.name && p.workspace_id == project.workspace_id
            }) {
                let local = twin.repo_path.clone();
                let host = project.host.clone().unwrap_or_default();
                let remote = project.repo_path.clone();
                tokio::task::spawn_blocking(move || {
                    let result = nebula_core::envfiles::list_local(&local).and_then(|files| {
                        nebula_core::envfiles::push(&local, &host, &remote, &files, false)
                    });
                    match result {
                        Ok(p) => tracing::info!(
                            host,
                            sent = p.sent.len(),
                            kept = p.kept.len(),
                            "env files pushed to the new anchor"
                        ),
                        Err(error) => tracing::warn!(host, error = %error, "env files not pushed"),
                    }
                });
            }
            return Ok(EntityId::Project(project.id));
        }
        if create_missing && !path.exists() {
            tokio::fs::create_dir_all(path)
                .await
                .with_context(|| format!("create {}", path.display()))?;
            if crate::config::Config::load().git_init_on_create {
                git::init(path).await?;
            }
        }
        // "not a git repository" is the right explanation only when git ran and
        // said no — if git itself is missing, that message blames the wrong
        // thing, so let git.rs's own diagnosis through untouched.
        let toplevel = git::repo_toplevel(path).await.map_err(|e| {
            if git::is_missing(&e) {
                e
            } else {
                e.context(format!("{} is not a git repository", path.display()))
            }
        })?;
        // New projects land in whichever workspace is open; the same repo
        // may be added to any number of workspaces, just not twice to one.
        let workspace_id = self.store.active_workspace_id()?;
        if self
            .store
            .project_in_workspace(&toplevel, &workspace_id)?
            .is_some()
        {
            bail!(
                "project already added to this workspace: {}",
                toplevel.display()
            );
        }
        let name = name.unwrap_or_else(|| {
            toplevel
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "project".into())
        });
        let project = Project {
            id: ProjectId::generate(),
            name,
            workspace_id,
            repo_path: toplevel.clone(),
            sort_order: self.store.next_project_sort_order()?,
            divider_after: false,
            divider_label: None,
            divider_before: false,
            divider_before_label: None,
            host: None,
        };
        self.store.insert_project(&project)?;
        self.broadcast(ServerEvent::EntityUpserted {
            entity: Entity::Project(project.clone()),
        });

        // Main checkout is modeled as a worktree row; adopt pre-existing
        // worktrees too so `nebula` matches reality on day one.
        let entries = git::list_worktrees(&toplevel).await.unwrap_or_default();
        let mut first = true;
        for entry in entries {
            let created_from = if first {
                None
            } else {
                git::branch_creation_base(&toplevel, &entry.branch)
                    .await
                    .filter(|b| b != &entry.branch)
            };
            let worktree = Worktree {
                id: WorktreeId::generate(),
                project_id: project.id.clone(),
                path: entry.path.clone(),
                branch: entry.branch,
                is_main: first,
                created_from,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            };
            first = false;
            self.store.insert_worktree(&worktree)?;
            self.broadcast(ServerEvent::EntityUpserted {
                entity: Entity::Worktree(worktree),
            });
        }
        Ok(EntityId::Project(project.id))
    }

    pub fn remove_project(self: &Arc<Self>, id: &ProjectId) -> Result<()> {
        if let Some(result) = self.detach_mirrored_project(id) {
            return result;
        }
        // Kill any live sessions under this project first.
        let (all_projects, worktrees, agents, terminals) = self.store.load_tree()?;
        // Divider bookkeeping is per-workspace: the list clients see is the
        // removed project's workspace, so its neighbors are found there.
        let projects = in_workspace_of(id, all_projects);
        let remote = projects.iter().any(|p| &p.id == id && p.host.is_some());
        // The leading divider belongs to the list, not the top project:
        // removing that project hands it down to the next one.
        if let (Some(first), Some(second)) = (projects.first(), projects.get(1)) {
            if &first.id == id && first.divider_before {
                let mut heir = second.clone();
                heir.divider_before = true;
                heir.divider_before_label = first.divider_before_label.clone();
                self.store.set_project_position(&heir)?;
                self.broadcast(ServerEvent::EntityUpserted {
                    entity: Entity::Project(heir),
                });
            }
        }
        let wt_ids: Vec<WorktreeId> = worktrees
            .into_iter()
            .filter(|w| &w.project_id == id)
            .map(|w| w.id)
            .collect();
        self.end_sessions_in(&wt_ids, &agents, &terminals);
        // Removing a project only forgets it in nebula — never touches disk.
        self.store.delete_project(id)?;
        if remote {
            self.ensure_relays();
        }
        self.broadcast(ServerEvent::EntityRemoved {
            id: EntityId::Project(id.clone()),
        });
        Ok(())
    }

    /// Kill every session of these checkouts, warm ones included, for good.
    fn end_sessions_in(
        &self,
        checkouts: &[WorktreeId],
        agents: &[Agent],
        terminals: &[TerminalTab],
    ) {
        for a in agents.iter().filter(|a| checkouts.contains(&a.worktree_id)) {
            let sref = SessionRef::Agent(a.id.clone());
            self.kill_session(&sref);
            Self::forget_screen(&sref);
        }
        for t in terminals
            .iter()
            .filter(|t| checkouts.contains(&t.worktree_id))
        {
            let sref = SessionRef::Terminal(t.id.clone());
            self.kill_session(&sref);
            Self::forget_screen(&sref);
            self.forget_resume(&t.id);
        }
        self.kill_prewarmed_in(checkouts);
    }

    /// Move a project `delta` rows in the displayed list, where dividers
    /// occupy rows of their own (clamped at the edges). A project steps into
    /// the gap beside a divider before it swaps with the next project, so
    /// repeated single-row moves can park it directly above or below a
    /// divider — including below a divider that ends up above the whole
    /// list (the leading divider). Sort orders are rewritten to the display
    /// index for every project, which also normalizes legacy all-zero
    /// orders on first use.
    pub fn move_project(self: &Arc<Self>, id: &ProjectId, delta: i64) -> Result<()> {
        let all_projects = self.store.projects()?;
        // Reorders happen within the project's workspace — the list clients
        // actually see. Other workspaces' rows keep their sort orders; the
        // rewrite below only renumbers this workspace's slice, which stays
        // correctly interleaved because clients filter before ordering.
        let projects = in_workspace_of(id, all_projects);
        #[derive(Clone, PartialEq)]
        enum Row {
            Project(ProjectId),
            Divider(Option<String>),
        }
        let mut rows: Vec<Row> = Vec::new();
        if let Some(first) = projects.first() {
            if first.divider_before {
                rows.push(Row::Divider(first.divider_before_label.clone()));
            }
        }
        for p in &projects {
            rows.push(Row::Project(p.id.clone()));
            if p.divider_after {
                rows.push(Row::Divider(p.divider_label.clone()));
            }
        }
        let Some(pos) = rows
            .iter()
            .position(|r| matches!(r, Row::Project(pid) if pid == id))
        else {
            bail!("project not found");
        };
        let mut target = (pos as i64 + delta).clamp(0, rows.len() as i64 - 1) as usize;
        let rows = loop {
            let mut moved = rows.clone();
            let row = moved.remove(pos);
            moved.insert(target, row);
            // Two dividers can't share a gap: a move that would leave them
            // stacked (no project left between) pushes one row further so
            // the keystroke still lands the project across, or no-ops at
            // the edge.
            let stacked = moved
                .windows(2)
                .any(|w| matches!(w, [Row::Divider(_), Row::Divider(_)]));
            if !stacked && moved != rows {
                break moved;
            }
            let next = (target as i64 + delta.signum()).clamp(0, rows.len() as i64 - 1) as usize;
            if next == target {
                return Ok(());
            }
            target = next;
        };
        type Position = (i64, bool, Option<String>, bool, Option<String>);
        fn position(p: &Project) -> Position {
            (
                p.sort_order,
                p.divider_after,
                p.divider_label.clone(),
                p.divider_before,
                p.divider_before_label.clone(),
            )
        }
        let before: HashMap<ProjectId, Position> = projects
            .iter()
            .map(|p| (p.id.clone(), position(p)))
            .collect();
        let mut by_id: HashMap<ProjectId, Project> =
            projects.into_iter().map(|p| (p.id.clone(), p)).collect();
        let mut ordered: Vec<Project> = Vec::new();
        let mut leading: Option<Option<String>> = None;
        for row in rows {
            match row {
                Row::Project(pid) => {
                    let mut project = by_id.remove(&pid).expect("row ids come from projects");
                    project.sort_order = ordered.len() as i64;
                    project.divider_after = false;
                    project.divider_label = None;
                    project.divider_before = false;
                    project.divider_before_label = None;
                    ordered.push(project);
                }
                Row::Divider(label) => match ordered.last_mut() {
                    Some(owner) => {
                        owner.divider_after = true;
                        owner.divider_label = label;
                    }
                    // Ahead of every project: the leading divider, re-owned
                    // by whichever project ends up on top.
                    None => leading = Some(label),
                },
            }
        }
        if let Some(label) = leading {
            let first = ordered.first_mut().expect("rows contain every project");
            first.divider_before = true;
            first.divider_before_label = label;
        }
        for project in &ordered {
            if before.get(&project.id) != Some(&position(project)) {
                self.store.set_project_position(project)?;
                self.broadcast(ServerEvent::EntityUpserted {
                    entity: Entity::Project(project.clone()),
                });
            }
        }
        Ok(())
    }

    /// Set or clear one of a project's dividers. `before` addresses the
    /// leading divider (drawn above the whole list) — only the first
    /// project can carry that one.
    pub fn set_project_divider(
        self: &Arc<Self>,
        id: &ProjectId,
        before: bool,
        present: bool,
        label: Option<String>,
    ) -> Result<()> {
        let mut project = self.store.get_project(id)?.context("project not found")?;
        if before && present {
            let projects = self.store.projects()?;
            // "First" within the project's workspace — the list clients see.
            let first = projects
                .iter()
                .find(|p| p.workspace_id == project.workspace_id)
                .map(|p| &p.id);
            if first != Some(id) {
                bail!("only the first project can hold the leading divider");
            }
        }
        // A removed divider keeps no label.
        let label = if present {
            label.filter(|l| !l.trim().is_empty())
        } else {
            None
        };
        let slot = if before {
            (
                &mut project.divider_before,
                &mut project.divider_before_label,
            )
        } else {
            (&mut project.divider_after, &mut project.divider_label)
        };
        if (*slot.0, &*slot.1) == (present, &label) {
            return Ok(());
        }
        *slot.0 = present;
        *slot.1 = label;
        self.store.set_project_position(&project)?;
        self.broadcast(ServerEvent::EntityUpserted {
            entity: Entity::Project(project),
        });
        Ok(())
    }

    /// Move project `id`'s divider (`before` picks which one) to the
    /// neighboring gap (sign of `delta`; one step per call). The divider
    /// under the first project can hop above it — the leading divider —
    /// and back down. No-op past the list's edges or when the destination
    /// gap already has a divider — two dividers can't share a gap.
    pub fn move_divider(self: &Arc<Self>, id: &ProjectId, before: bool, delta: i64) -> Result<()> {
        if delta == 0 {
            return Ok(());
        }
        let all_projects = self.store.projects()?;
        // Neighbors live in the project's workspace — the list clients see.
        let projects = in_workspace_of(id, all_projects);
        let Some(index) = projects.iter().position(|p| &p.id == id) else {
            bail!("project not found");
        };
        let down = delta.signum() > 0;
        if before {
            if index != 0 || !projects[0].divider_before {
                bail!("project has no leading divider");
            }
            if !down {
                return Ok(()); // already above everything
            }
            // Hop from above the first project to below it.
            if projects[0].divider_after {
                return Ok(());
            }
            let label = projects[0].divider_before_label.clone();
            self.set_project_divider(id, true, false, None)?;
            self.set_project_divider(id, false, true, label)?;
            return Ok(());
        }
        if !projects[index].divider_after {
            bail!("project has no divider");
        }
        let label = projects[index].divider_label.clone();
        if index == 0 && !down {
            // Hop from below the first project to above it.
            if projects[0].divider_before {
                return Ok(());
            }
            self.set_project_divider(id, false, false, None)?;
            self.set_project_divider(id, true, true, label)?;
            return Ok(());
        }
        let neighbor = index as i64 + delta.signum();
        let Some(neighbor) = usize::try_from(neighbor).ok().and_then(|i| projects.get(i)) else {
            return Ok(()); // no project on that side
        };
        if neighbor.divider_after {
            return Ok(());
        }
        let neighbor_id = neighbor.id.clone();
        self.set_project_divider(id, false, false, None)?;
        self.set_project_divider(&neighbor_id, false, true, label)?;
        Ok(())
    }

    // ---- worktrees ----

    /// Resolve an existing branch onto this host's guarded primary checkout.
    /// The lifecycle lock serializes switches; branch intent never creates a WT.
    pub async fn resolve_branch_checkout(
        self: &Arc<Self>,
        project_id: &ProjectId,
        branch: &str,
    ) -> Result<EntityId> {
        let _ops = self.worktree_ops.lock().await;
        let project = self
            .store
            .get_project(project_id)?
            .context("project not found")?;
        // Remote ids must have been routed to their owning daemon by the relay.
        if project.host.is_some() {
            bail!("host checkout is unavailable; reconnect the host and retry");
        }
        if branch.trim().is_empty() || !git::branch_exists(&project.repo_path, branch).await {
            bail!("branch \"{branch}\" does not exist on this host; create or fetch it explicitly first");
        }
        self.checkout_primary_locked(project_id, branch, None, false)
            .await?;
        let worktrees = self.store.worktrees()?;
        let primary = worktrees
            .into_iter()
            .find(|w| w.project_id == *project_id && w.is_main)
            .context("primary checkout not found")?;
        self.broadcast(ServerEvent::EntityUpserted {
            entity: Entity::Worktree(primary.clone()),
        });
        Ok(EntityId::Worktree(primary.id))
    }

    /// Create an explicitly requested task worktree, preserving existing branch behavior.
    pub async fn create_worktree(
        self: &Arc<Self>,
        project_id: &ProjectId,
        branch: &str,
        base: Option<&str>,
    ) -> Result<EntityId> {
        if branch.trim().is_empty() {
            bail!("branch name is empty");
        }
        let _ops = self.worktree_ops.lock().await;
        self.create_worktree_locked(project_id, branch, base).await
    }

    async fn create_worktree_locked(
        self: &Arc<Self>,
        project_id: &ProjectId,
        branch: &str,
        base: Option<&str>,
    ) -> Result<EntityId> {
        let project = self
            .store
            .get_project(project_id)?
            .context("project not found")?;
        if project.host.is_some() {
            bail!("host checkout is unavailable; reconnect the host and retry");
        }
        let seed_primary = if crate::config::Config::load().seed_node_modules {
            match self.store.get_primary_worktree_path(project_id) {
                Ok(Some(primary)) => Some(primary),
                Ok(None) => {
                    tracing::warn!(
                        project = %project.name,
                        "node_modules seed skipped: primary checkout is not registered"
                    );
                    None
                }
                Err(error) => {
                    tracing::warn!(
                        project = %project.name,
                        error = %error,
                        "node_modules seed skipped: could not read primary checkout"
                    );
                    None
                }
            }
        } else {
            None
        };
        // Lineage for the panel's tree lines: an explicit base wins;
        // otherwise a pre-existing branch remembers its creation base in
        // the reflog, and a branch minted right here branches from the
        // root checkout's HEAD (which `git worktree add` reads too).
        let pre_existing = git::branch_exists(&project.repo_path, branch).await;
        // Capture display lineage before creating the task branch. A full
        // commit pin at the primary tip inherits the primary's branch name;
        // do not guess among other refs (siblings may share that same tip).
        // Git still receives the original base, so its commit stays pinned.
        let display_base = if let Some(b) = base {
            let is_oid = matches!(b.len(), 40 | 64) && b.bytes().all(|c| c.is_ascii_hexdigit());
            if !pre_existing && is_oid && !git::branch_exists(&project.repo_path, b).await {
                match git::current_branch(&project.repo_path).await {
                    Ok(primary) if !primary.starts_with("detached@") => {
                        match git::branch_tip(&project.repo_path, &primary).await {
                            Some(tip) if tip.eq_ignore_ascii_case(b) => Some(primary),
                            _ => Some(b.to_owned()),
                        }
                    }
                    _ => Some(b.to_owned()),
                }
            } else {
                Some(b.to_owned())
            }
        } else {
            None
        };
        let path = git::add_worktree(&project.repo_path, branch, base).await?;
        // The root checkout's `.env`s come along — synchronously, they are
        // tiny, and a session started right after must find them.
        match git::seed_env_files(&project.repo_path, &path).await {
            Ok(files) if !files.is_empty() => {
                tracing::info!(project = %project.name, count = files.len(), "env files seeded")
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(project = %project.name, error = %error, "env files not seeded")
            }
        }
        if let Some(primary) = seed_primary {
            git::seed_node_modules_in_background(&primary, &path);
        }
        let created_from = match display_base {
            Some(b) => Some(b),
            None if pre_existing => git::branch_creation_base(&project.repo_path, branch).await,
            None => git::current_branch(&project.repo_path)
                .await
                .ok()
                .filter(|b| !b.starts_with("detached@")),
        }
        .filter(|b| b != branch);
        let worktree = Worktree {
            id: WorktreeId::generate(),
            project_id: project_id.clone(),
            path,
            branch: branch.to_string(),
            is_main: false,
            created_from,
            pinned: false,
            // Preserve explicit worktree metadata; deletion policy is unchanged.
            for_branch: pre_existing,
            sort_order: 0,
        };
        self.store.insert_worktree(&worktree)?;
        self.broadcast(ServerEvent::EntityUpserted {
            entity: Entity::Worktree(worktree.clone()),
        });
        Ok(EntityId::Worktree(worktree.id))
    }

    /// The sessions criterion of a safe removal. Archived agents and exited
    /// terminals go with the checkout only under `with_archived`; live or
    /// unarchived sessions always refuse. Returns what removal would delete.
    fn removal_sessions(
        &self,
        id: &WorktreeId,
        agents: &[Agent],
        terminals: &[TerminalTab],
        with_archived: bool,
    ) -> (git::Verdict, Vec<SessionRef>) {
        let mut live = 0;
        let mut unarchived = 0;
        let mut archived = 0;
        let mut finished = 0;
        let mut leftovers = Vec::new();
        for a in agents.iter().filter(|a| a.worktree_id == *id) {
            let sref = SessionRef::Agent(a.id.clone());
            if self.is_alive(&sref) {
                live += 1;
            } else if !a.archived {
                unarchived += 1;
            } else {
                archived += 1;
                leftovers.push(sref);
            }
        }
        for t in terminals.iter().filter(|t| t.worktree_id == *id) {
            let sref = SessionRef::Terminal(t.id.clone());
            if self.is_alive(&sref) {
                live += 1;
            } else {
                finished += 1;
                leftovers.push(sref);
            }
        }
        let stored = format!("{archived} archived session(s) and {finished} finished terminal(s)");
        let verdict = if live + unarchived > 0 {
            git::Verdict::Refuse(format!("Sessions still exist: {live} live, {unarchived} stopped but not archived (and {stored}); stop and archive or delete them first"))
        } else if leftovers.is_empty() {
            git::Verdict::Pass("none".into())
        } else if !with_archived {
            git::Verdict::Refuse(format!("Sessions still exist: {stored}; pass --with-archived to delete them with the checkout"))
        } else {
            git::Verdict::Pass(format!("{stored} go with it (--with-archived)"))
        };
        (verdict, leftovers)
    }

    fn delete_sessions(self: &Arc<Self>, srefs: &[SessionRef]) -> Result<()> {
        for sref in srefs {
            match sref {
                SessionRef::Agent(id) => self.delete_agent(id)?,
                SessionRef::Terminal(id) => self.close_terminal(id)?,
            }
        }
        Ok(())
    }

    /// Unlike legacy delete, never stops user sessions; the branch goes only
    /// when its base contains it.
    /// Every criterion is evaluated and reported; removal needs all to pass.
    // Checkout lifecycle operations take worktree_ops before exclusive execution.
    // Create/move/reparent/prewarm hold shared execution so no session can arrive
    // between the safety check and removal; ordinary reconciliation can continue.
    pub async fn check_worktree_removal(
        self: &Arc<Self>,
        id: &WorktreeId,
        branch: &str,
        path: &Path,
        delete: bool,
        with_archived: bool,
    ) -> Result<RemovalReport> {
        let _ops = self.worktree_ops.lock().await;
        let _execution = self
            .checkout_locks
            .change(id, format!("removing checkout \"{branch}\""))
            .await;
        let w = self
            .store
            .get_worktree(id)?
            .context("Checkout no longer available")?;
        let project = self
            .store
            .get_project(&w.project_id)?
            .context("Project unavailable")?;
        if w.is_main
            || matches!(w.branch.as_str(), "main" | "master")
            || w.path == project.repo_path
        {
            bail!("Primary checkout and main/master are protected");
        }
        if w.branch != branch || w.path != path {
            bail!("Checkout changed; refresh before confirming");
        }
        if git::current_branch(path).await? != branch {
            bail!("Checkout branch changed; refresh before confirming");
        }
        git::safe_remove_worktree(&project.repo_path, &w.path, false).await?;
        let mut report = RemovalReport::default();
        report.push(
            "checkout",
            git::Verdict::Pass(format!("{} on {branch}", w.path.display())),
        );
        report.push("files", git::removal_files(&project.repo_path, path).await?);
        match git::merge_baseline(&project.repo_path, w.created_from.as_deref()).await {
            Some(base) => {
                report.push("base", git::Verdict::Pass(format!("{} (from {})", base.short(), base.source)));
                report.push("merged", git::merged_into(path, &base.refname).await?);
            }
            None => report.push("base", git::Verdict::Refuse("Unmerged commits: no merge baseline (created_from, nebula.base, remote default branch or main/master)".into())),
        }
        let (_, _, agents, terminals) = self.store.load_tree()?;
        let (verdict, leftovers) = self.removal_sessions(id, &agents, &terminals, with_archived);
        report.push("sessions", verdict);
        let settle = |delete| {
            git::settle_branch(
                &project.repo_path,
                branch,
                w.created_from.as_deref(),
                path,
                delete,
            )
        };
        let outcome = if !report.refusals.is_empty() {
            "kept — the checkout stays".to_owned()
        } else if !delete {
            settle(false).await
        } else if let Err(e) = git::keep_scratch(&project.repo_path, path).await {
            report.push(
                "files",
                git::Verdict::Refuse(format!(
                    "could not copy .scratch/ into the primary checkout: {e:#}"
                )),
            );
            "kept — the checkout stays".to_owned()
        } else {
            git::safe_remove_worktree(&project.repo_path, &w.path, true).await?;
            self.delete_sessions(&leftovers)?;
            self.kill_prewarmed_in(std::slice::from_ref(id));
            self.store.delete_worktree(id)?;
            self.broadcast(ServerEvent::EntityRemoved {
                id: EntityId::Worktree(id.clone()),
            });
            settle(true).await
        };
        report.lines.push(format!("branch: {outcome}"));
        Ok(report)
    }

    /// Drop rows whose checkout directory and git worktree entry are both
    /// gone. The sync keeps such a row while sessions point at it; here
    /// archived ones go with it under `with_archived`, live ones never do.
    pub async fn prune_worktrees(
        self: &Arc<Self>,
        project_id: &ProjectId,
        delete: bool,
        with_archived: bool,
    ) -> Result<RemovalReport> {
        let _ops = self.worktree_ops.lock().await;
        let project = self
            .store
            .get_project(project_id)?
            .context("Project unavailable")?;
        if project.host.is_some() {
            bail!("prune runs on the host that owns the checkouts; use the remote project's own nebula");
        }
        let entries = git::list_worktrees(&project.repo_path).await?;
        let worktrees = self.store.worktrees()?;
        let mut report = RemovalReport::default();
        for w in worktrees
            .iter()
            .filter(|w| w.project_id == *project_id && !w.is_main)
        {
            let registered = entries.iter().any(|e| e.path == w.path);
            if w.path.exists() {
                continue;
            }
            if registered {
                report.push(&format!("ghost {} {}", w.branch, w.path.display()),
                    git::Verdict::Refuse("checkout directory is gone but git still lists it; run `git worktree prune` first".into()));
                continue;
            }
            let _execution = self
                .checkout_locks
                .change(&w.id, format!("pruning checkout \"{}\"", w.branch))
                .await;
            let (_, _, agents, terminals) = self.store.load_tree()?;
            let (verdict, leftovers) =
                self.removal_sessions(&w.id, &agents, &terminals, with_archived);
            let removable = matches!(verdict, git::Verdict::Pass(_));
            report.push(&format!("ghost {} {}", w.branch, w.path.display()), verdict);
            if delete && removable {
                self.delete_sessions(&leftovers)?;
                self.store.delete_worktree(&w.id)?;
                self.broadcast(ServerEvent::EntityRemoved {
                    id: EntityId::Worktree(w.id.clone()),
                });
            }
        }
        if report.lines.is_empty() {
            report
                .lines
                .push("no ghost rows: every row has its checkout or git worktree entry".into());
        }
        Ok(report)
    }

    /// `nebula worktree sweep` and the daemon's periodic pass: every unpinned
    /// linked checkout idle past `grace` goes through the safe removal with
    /// its archived sessions; any refusal or error keeps it.
    pub async fn sweep_worktrees(
        self: &Arc<Self>,
        project: Option<&ProjectId>,
        delete: bool,
        grace: Duration,
    ) -> Result<RemovalReport> {
        let (projects, worktrees, agents, terminals) = self.store.load_tree()?;
        let now = epoch_ms();
        let verb = if delete { "removed" } else { "would remove" };
        let (mut removed, mut kept) = (0, 0);
        let mut report = RemovalReport::default();
        for w in &worktrees {
            let Some(p) = projects.iter().find(|p| p.id == w.project_id) else {
                continue;
            };
            if w.is_main || project.is_some_and(|id| *id != p.id) || p.host.is_some() {
                continue;
            }
            let idle = now - last_activity(w, &agents, &terminals);
            let outcome = if w.pinned {
                Err("pinned".to_owned())
            } else if idle < grace.as_millis() as i64 {
                Err(format!(
                    "active {}m ago, within the {}m grace",
                    idle / 60_000,
                    grace.as_secs() / 60
                ))
            } else {
                match self
                    .check_worktree_removal(&w.id, &w.branch, &w.path, delete, true)
                    .await
                {
                    Ok(r) if r.refusals.is_empty() => {
                        Ok(r.lines.last().cloned().unwrap_or_default())
                    }
                    Ok(r) => Err(r.refusals.join("; ")),
                    Err(e) => Err(format!("{e:#}")),
                }
            };
            let label = format!("{}/{}", p.name, w.branch);
            match outcome {
                Ok(branch) => {
                    removed += 1;
                    report
                        .lines
                        .push(format!("{verb} {label} ({}) — {branch}", w.path.display()));
                }
                Err(why) => {
                    kept += 1;
                    report.lines.push(format!("kept {label}: {why}"));
                }
            }
        }
        report
            .lines
            .push(format!("sweep: {verb} {removed}, kept {kept}"));
        Ok(report)
    }

    /// The periodic pass: `NEBULA_AUTO_SWEEP_WORKTREES=0` turns it off.
    pub async fn auto_sweep_worktrees(self: &Arc<Self>) {
        match self.sweep_worktrees(None, true, AUTO_SWEEP_GRACE).await {
            Ok(report) => {
                for line in report.lines.iter().filter(|l| l.starts_with("removed ")) {
                    tracing::info!("auto-sweep {line}");
                }
            }
            Err(e) => tracing::warn!(error = %e, "auto-sweep failed"),
        }
    }

    pub async fn delete_worktree(self: &Arc<Self>, id: &WorktreeId, force: bool) -> Result<()> {
        let _ops = self.worktree_ops.lock().await;
        let label = match self.store.get_worktree(id)? {
            Some(w) => format!("removing checkout \"{}\"", w.branch),
            None => "removing a checkout".to_owned(),
        };
        let _execution = self.checkout_locks.change(id, label).await;
        let worktree = self.store.get_worktree(id)?.context("worktree not found")?;
        if worktree.is_main {
            bail!("cannot delete the main checkout — remove the project instead");
        }
        let project = self
            .store
            .get_project(&worktree.project_id)?
            .context("project not found")?;

        // A row presenting as a branch deletes as one. When the branch was
        // created in place inside a pre-existing checkout (the path isn't
        // nebula's dir for this branch), the checkout reverts to the
        // recorded base and the row survives — sessions keep running; only
        // the branch goes away.
        if worktree.for_branch
            && worktree.path != git::worktree_dir(&project.repo_path, &worktree.branch)
        {
            self.require_checkout_unoccupied(id)?;
            let base = worktree.created_from.clone();
            let target = base.as_deref().unwrap_or("-");
            // A dirty checkout can make the plain revert refuse (changes
            // that conflict with the base). The confirm dialog warned; a
            // forced delete retries discarding them.
            match git::checkout(&worktree.path, target).await {
                Err(_) if force => git::checkout_forced(&worktree.path, target).await?,
                r => r?,
            }
            if let Err(e) = git::delete_branch(&project.repo_path, &worktree.branch).await {
                tracing::warn!(
                    branch = %worktree.branch, error = %e,
                    "checkout reverted but the branch survived"
                );
            }
            let now = git::current_branch(&worktree.path)
                .await
                .unwrap_or_else(|_| worktree.branch.clone());
            self.store.update_worktree_branch(id, &now)?;
            // The stored base described the deleted branch, not the one the
            // checkout reverted to.
            self.store.set_worktree_created_from(id, None)?;
            self.store.set_worktree_for_branch(id, false)?;
            let updated = self.store.get_worktree(id)?.context("worktree not found")?;
            self.broadcast(ServerEvent::EntityUpserted {
                entity: Entity::Worktree(updated),
            });
            return Ok(());
        }

        // Kill sessions living in this worktree.
        let (_, _, agents, terminals) = self.store.load_tree()?;
        self.end_sessions_in(std::slice::from_ref(id), &agents, &terminals);

        git::remove_worktree(&project.repo_path, &worktree.path, force).await?;
        self.store.delete_worktree(id)?;
        self.broadcast(ServerEvent::EntityRemoved {
            id: EntityId::Worktree(id.clone()),
        });
        // The checkout existed to host sessions on a branch the user made
        // as a branch: deleting the row means deleting the branch too,
        // unmerged commits included — the confirm dialog warned.
        if worktree.for_branch {
            if let Err(e) = git::delete_branch(&project.repo_path, &worktree.branch).await {
                tracing::warn!(
                    branch = %worktree.branch, error = %e,
                    "checkout removed but the branch survived"
                );
            }
        } else {
            let outcome = git::settle_branch(
                &project.repo_path,
                &worktree.branch,
                worktree.created_from.as_deref(),
                &worktree.path,
                true,
            )
            .await;
            if outcome.starts_with("kept — deleting it failed") {
                tracing::warn!(branch = %worktree.branch, outcome, "checkout removed");
            } else {
                tracing::info!(branch = %worktree.branch, outcome, "checkout removed");
            }
        }
        Ok(())
    }

    pub fn set_worktree_pinned(self: &Arc<Self>, id: &WorktreeId, pinned: bool) -> Result<()> {
        self.store.set_worktree_pinned(id, pinned)?;
        let worktree = self.store.get_worktree(id)?.context("worktree not found")?;
        self.broadcast(ServerEvent::EntityUpserted {
            entity: Entity::Worktree(worktree),
        });
        Ok(())
    }

    /// Move primary to `branch`. Refused, before any session is stopped, when
    /// `branch` exists neither here nor on origin, primary has uncommitted
    /// tracked changes, an untracked file would block the checkout, `branch`
    /// already has a linked checkout, or a live session other than `mover`
    /// sits on primary and `stop_busy` is false (the error then starts with
    /// `BUSY_SESSIONS_REFUSAL` and lists every one of them).
    /// Otherwise every other session on primary, warm PTYs included, has its
    /// PTY stopped and its child waited for before the checkout; stopped rows
    /// keep their conversation and the branch they were on. Only `mover`
    /// keeps running and follows `branch`.
    pub async fn checkout_primary(
        self: &Arc<Self>,
        project_id: &ProjectId,
        branch: &str,
        mover: Option<&SessionRef>,
        stop_busy: bool,
    ) -> Result<()> {
        let _ops = self.worktree_ops.lock().await;
        self.checkout_primary_locked(project_id, branch, mover, stop_busy)
            .await
    }

    /// Caller holds worktree_ops; never reacquire it through the public wrapper.
    async fn checkout_primary_locked(
        self: &Arc<Self>,
        project_id: &ProjectId,
        branch: &str,
        mover: Option<&SessionRef>,
        stop_busy: bool,
    ) -> Result<()> {
        let branch = branch.trim();
        if branch.is_empty() {
            bail!("branch name is empty");
        }
        let primary_id = self
            .store
            .project_worktrees(project_id)?
            .into_iter()
            .find(|w| w.is_main)
            .map(|w| w.id)
            .context("primary checkout not found")?;
        let _execution = self
            .checkout_locks
            .change(&primary_id, format!("switching primary to \"{branch}\""))
            .await;
        let project = self
            .store
            .get_project(project_id)?
            .context("project not found")?;
        if project.host.is_some() {
            bail!("host checkout is unavailable; reconnect the host and retry");
        }
        self.reconcile_project_worktrees(&project).await?;
        let checkouts = self.store.worktrees()?;
        let primary = checkouts
            .iter()
            .find(|w| w.project_id == *project_id && w.is_main)
            .context("primary checkout not found")?;
        let current = git::current_branch(&primary.path).await?;
        if current == branch {
            return Ok(());
        }
        let moving_agent = match mover {
            Some(SessionRef::Agent(id)) => Some(id),
            _ => None,
        };
        if let Some(holder) = self.live_writer(&primary.id, moving_agent)? {
            bail!("\"{holder}\" {WRITER_HELD_REFUSAL} {current}; only it may move primary to \"{branch}\", so wait for it or archive it, then retry");
        }
        if let Some(session) = mover {
            let owner = match session {
                SessionRef::Agent(id) => self.store.get_agent(id)?.map(|a| a.worktree_id),
                SessionRef::Terminal(id) => self.store.get_terminal(id)?.map(|t| t.worktree_id),
            };
            if owner.as_ref() != Some(&primary.id) {
                bail!("only a session in the primary checkout may move itself with that checkout");
            }
        }
        if !git::branch_exists(&project.repo_path, branch).await {
            // Not here yet — a branch pushed from another machine can be
            // fetched into place; one that was never pushed cannot.
            if let Err(e) = git::fetch_branch(&project.repo_path, branch).await {
                tracing::debug!(branch, error = %e, "fetch from origin failed");
                bail!("no branch \"{branch}\" here or on origin — push it first, then retry");
            }
        }
        let worktrees = self.store.worktrees()?;
        let parked: Vec<&Worktree> = worktrees
            .iter()
            .filter(|w| w.project_id == *project_id && !w.is_main && w.branch == branch)
            .collect();
        if let Some(w) = parked.first() {
            bail!(
                "branch \"{branch}\" already has a checkout at {}; primary was not switched. Explicitly select it with --worktree, or free the parked branch before retrying",
                w.path.display()
            );
        }
        let dirty = git::uncommitted_count(&primary.path).await?;
        if dirty > 0 {
            let files = if dirty == 1 { "file" } else { "files" };
            bail!("primary has {dirty} uncommitted {files} on \"{current}\"; commit them before switching to \"{branch}\"");
        }
        if let Some(path) = git::untracked_blocking_checkout(&primary.path, branch).await? {
            bail!("untracked \"{path}\" in primary would be overwritten by \"{branch}\"; move or commit it before switching");
        }
        let occupants = self.primary_occupants(&primary.id, mover)?;
        if !occupants.is_empty() && !stop_busy {
            let stopping: Vec<String> = occupants.iter().map(Occupant::describe).collect();
            bail!(
                "{BUSY_SESSIONS_REFUSAL} \"{current}\"; switching to \"{branch}\" stops {}",
                stopping.join(", ")
            );
        }
        let mut stops: Vec<Stop> = self
            .prewarmed_in(&primary.id)
            .into_iter()
            .map(|(sref, session)| Stop {
                sref,
                label: "a warm agent PTY".to_owned(),
                session,
                kind: StopKind::Warm,
            })
            .collect();
        for occupant in &occupants {
            if let Some(session) = self.session(&occupant.sref) {
                stops.push(Stop {
                    sref: occupant.sref.clone(),
                    label: occupant.describe(),
                    session,
                    kind: StopKind::Park,
                });
            }
        }
        for stop in &stops {
            if let StopKind::Park = stop.kind {
                self.stamp_branch(&stop.sref, &current)?;
            }
        }
        {
            let mut watchdogs = self.pending_pty_stops();
            watchdogs.extend(stops.iter().filter_map(|stop| stop.session.kill()));
        }
        self.finish_stops(stops, &current).await?;
        git::checkout(&project.repo_path, branch).await?;
        // The main row's branch label follows the checkout via reconcile.
        self.reconcile_project_worktrees(&project).await?;
        // Stopped sessions retain expected affinity for safe resume validation.
        // A sole caller explicitly moving itself updates that expectation.
        if let Some(mover) = mover {
            self.follow_branch(mover, branch)?;
        }
        Ok(())
    }

    async fn finish_stops(self: &Arc<Self>, mut stops: Vec<Stop>, branch: &str) -> Result<()> {
        let started = Instant::now();
        loop {
            stops.retain(|stop| {
                let running = child_running(&stop.session);
                if !running {
                    self.finalize_stop(stop);
                }
                running
            });
            if stops.is_empty() {
                return Ok(());
            }
            if started.elapsed() >= self.stop_deadline {
                let labels: Vec<&str> = stops.iter().map(|s| s.label.as_str()).collect();
                bail!(
                    "{} still running; primary stays on \"{branch}\"",
                    labels.join(", ")
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn finalize_stop(self: &Arc<Self>, stop: &Stop) {
        self.unregister_if_current(&stop.sref, &stop.session);
        match stop.kind {
            StopKind::Park => self.publish_session_end(&stop.sref, SessionEnd::Parked),
            StopKind::Warm => self
                .prewarmed
                .lock()
                .unwrap()
                .retain(|_, e| SessionRef::Agent(e.agent_id.clone()) != stop.sref),
        }
    }

    fn unregister_if_current(&self, sref: &SessionRef, session: &Arc<PtySession>) -> bool {
        let removed = {
            let mut sessions = self.sessions.lock().unwrap();
            let current = sessions.get(sref).is_some_and(|s| Arc::ptr_eq(s, session));
            if current {
                sessions.remove(sref);
            }
            current
        };
        if removed {
            self.session_interest.lock().unwrap().remove(sref);
        }
        removed
    }

    async fn wait_for_checkout_change(&self, sref: &SessionRef) {
        let worktree = self.session_worktree(sref).or_else(|| {
            let SessionRef::Agent(agent) = sref else {
                return None;
            };
            let pool = self.prewarmed.lock().unwrap();
            pool.iter()
                .find(|(_, e)| &e.agent_id == agent)
                .map(|((worktree, _), _)| worktree.clone())
        });
        if let Some(id) = worktree {
            drop(self.checkout_locks.session(&id).await);
        }
    }

    fn primary_occupants(
        &self,
        primary: &WorktreeId,
        mover: Option<&SessionRef>,
    ) -> Result<Vec<Occupant>> {
        let (_, _, agents, terminals) = self.store.load_tree()?;
        let agents = agents
            .iter()
            .filter(|a| &a.worktree_id == primary)
            .filter_map(|a| {
                let sref = SessionRef::Agent(a.id.clone());
                self.is_alive(&sref).then(|| Occupant {
                    sref,
                    name: a.name.clone(),
                    status: Some(a.status),
                })
            });
        let terminals = terminals
            .iter()
            .filter(|t| &t.worktree_id == primary)
            .filter_map(|t| {
                let sref = SessionRef::Terminal(t.id.clone());
                self.is_alive(&sref).then(|| Occupant {
                    sref,
                    name: t.name.clone(),
                    status: None,
                })
            });
        Ok(agents
            .chain(terminals)
            .filter(|o| Some(&o.sref) != mover)
            .collect())
    }

    fn stamp_branch(&self, sref: &SessionRef, branch: &str) -> Result<()> {
        match sref {
            SessionRef::Agent(id) => {
                if self
                    .store
                    .get_agent(id)?
                    .is_some_and(|a| a.branch.is_none())
                {
                    self.store.set_agent_branch(id, Some(branch))?;
                }
            }
            SessionRef::Terminal(id) => {
                if self
                    .store
                    .get_terminal(id)?
                    .is_some_and(|t| t.branch.is_none())
                {
                    self.store.set_terminal_branch(id, Some(branch))?;
                }
            }
        }
        Ok(())
    }

    fn publish_session_end(self: &Arc<Self>, sref: &SessionRef, end: SessionEnd) {
        match (sref, end) {
            (SessionRef::Agent(id), SessionEnd::Exited(exit_code)) => {
                self.apply_hook_event(id, HookEvent::SessionEnded { exit_code }, None);
            }
            (SessionRef::Agent(id), SessionEnd::Parked) => {
                self.apply_hook_event(id, HookEvent::Parked, None);
            }
            (SessionRef::Terminal(id), _) => self.clear_terminal_status(id),
        }
        let _ = self.broadcast_session(sref);
    }

    /// Refuse to invalidate any live PTY, including finished agents and warm sessions.
    fn require_checkout_unoccupied(&self, id: &WorktreeId) -> Result<()> {
        let (_, _, agents, terminals) = self.store.load_tree()?;
        let occupied = agents
            .iter()
            .filter(|a| &a.worktree_id == id)
            .map(|a| SessionRef::Agent(a.id.clone()))
            .chain(
                terminals
                    .iter()
                    .filter(|t| &t.worktree_id == id)
                    .map(|t| SessionRef::Terminal(t.id.clone())),
            )
            .any(|s| self.is_alive(&s));
        let warm = self
            .prewarmed
            .lock()
            .unwrap()
            .iter()
            .any(|((w, _), entry)| {
                w == id && self.is_alive(&SessionRef::Agent(entry.agent_id.clone()))
            });
        if occupied || warm {
            bail!("primary checkout has another live session; close the other sessions or let warm PTYs expire, then retry (finished agents and shells still count); no worktree was created");
        }
        Ok(())
    }

    /// Read Git at the execution boundary, not only the periodically reconciled row.
    /// A legacy mismatch requires explicit recovery; changing metadata cannot move a PTY.
    fn validate_execution_branch(&self, worktree: &Worktree, recorded: Option<&str>) -> Result<()> {
        let project = self
            .store
            .get_project(&worktree.project_id)?
            .context("project not found")?;
        if project.host.is_some() {
            bail!("execution belongs to another host; reconnect that host and retry");
        }
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&worktree.path)
            .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
            .output()
            .context("validate session checkout with git")?;
        if !output.status.success() {
            bail!("cannot resume in {}: checkout is missing or detached; restore its branch checkout explicitly first", worktree.path.display());
        }
        let actual = String::from_utf8(output.stdout)?.trim().to_owned();
        let expected = recorded.unwrap_or(&worktree.branch);
        if actual != expected {
            bail!("session expects branch \"{expected}\" but {} is on \"{actual}\"; live processes are unchanged. Restore that checkout to \"{expected}\" after explicitly closing other live sessions, or open a new session on \"{expected}\"", worktree.path.display());
        }
        Ok(())
    }

    /// Record the branch a sole caller explicitly moved its checkout onto.
    fn follow_branch(self: &Arc<Self>, session: &SessionRef, branch: &str) -> Result<()> {
        let entity = match session {
            SessionRef::Agent(id) => {
                if self.store.get_agent(id)?.is_none() {
                    return Ok(());
                }
                self.store.set_agent_branch(id, Some(branch))?;
                Entity::Agent(self.agent_entity(id)?)
            }
            SessionRef::Terminal(id) => {
                if self.store.get_terminal(id)?.is_none() {
                    return Ok(());
                }
                self.store.set_terminal_branch(id, Some(branch))?;
                Entity::Terminal(self.terminal_entity(id)?)
            }
        };
        self.broadcast(ServerEvent::EntityUpserted { entity });
        Ok(())
    }

    /// Reconcile a project's worktree rows with `git worktree list` so
    /// checkouts made outside nebula (an agent running `git worktree add`,
    /// manual CLI use) appear without a restart. Adopts unknown checkouts;
    /// refreshes the branch on known rows after an in-place checkout;
    /// drops rows whose checkout vanished — except the main row and rows
    /// that still have sessions, which the user must delete deliberately.
    pub async fn sync_project_worktrees(self: &Arc<Self>, project: &Project) -> Result<()> {
        let adopted = {
            let _ops = self.worktree_ops.lock().await;
            self.reconcile_project_worktrees(project).await?
        };
        // Outside the ops lock: the replay only touches agent rows, and a
        // just-adopted checkout is exactly where a session that ran
        // `git worktree add` itself already lives.
        if adopted {
            self.reparent_agents_by_last_cwd(project);
        }
        Ok(())
    }

    /// The reconcile half of `sync_project_worktrees`. Returns whether any
    /// checkout was newly adopted.
    async fn reconcile_project_worktrees(self: &Arc<Self>, project: &Project) -> Result<bool> {
        let mut adopted = false;
        let entries = git::list_worktrees(&project.repo_path).await?;
        let (_, worktrees, agents, terminals) = self.store.load_tree()?;
        let ours: Vec<&Worktree> = worktrees
            .iter()
            .filter(|w| w.project_id == project.id)
            .collect();
        for entry in entries.iter().filter(|e| !e.settling) {
            if let Some(known) = ours.iter().find(|w| w.path == entry.path) {
                // Branch switched in place (checkout on the root or inside a
                // linked worktree): refresh the stored name so the row tracks
                // reality instead of the branch at adoption time.
                let mut updated = (*known).clone();
                let mut changed = false;
                if known.branch != entry.branch {
                    self.store
                        .update_worktree_branch(&known.id, &entry.branch)?;
                    updated.branch = entry.branch.clone();
                    changed = true;
                    // The checkout now hosts a branch the user switched to
                    // (or created) in its terminal — not the worktree they
                    // asked for by name. The row presents as a branch from
                    // here on, like a checkout created for one.
                    if !known.is_main && !known.for_branch {
                        self.store.set_worktree_for_branch(&known.id, true)?;
                        updated.for_branch = true;
                    }
                }
                // Rows from before lineage was recorded (or adopted without
                // it) backfill from the reflog, so the panel's tree lines
                // appear without recreating the worktree. An in-place branch
                // switch re-derives too — the stored base described the old
                // branch. The primary checkout gets the same treatment: the
                // branch it holds nests under the branch it was cut from,
                // so `nebula switch` on the primary keeps the tree intact.
                if known.created_from.is_none() || changed {
                    let mut base =
                        git::branch_creation_base(&project.repo_path, &entry.branch).await;
                    if base.is_none() && known.branch != entry.branch {
                        // `checkout -b` from an implicit HEAD logs only
                        // `Created from HEAD`. The sync watched the switch,
                        // so the branch this checkout sat on IS that HEAD —
                        // claimed only when the creation sha still matches
                        // its tip, so switching to some old branch never
                        // invents lineage.
                        let created_at =
                            git::branch_creation_sha_from_head(&project.repo_path, &entry.branch)
                                .await;
                        let old_tip = git::branch_tip(&project.repo_path, &known.branch).await;
                        if created_at.is_some() && created_at == old_tip {
                            base = Some(known.branch.clone());
                        }
                    }
                    let base = base.filter(|b| b != &entry.branch);
                    if base != known.created_from {
                        // A switch onto a branch with no recorded base
                        // clears the old one rather than keeping a
                        // lineage that described the previous branch.
                        self.store
                            .set_worktree_created_from(&known.id, base.as_deref())?;
                        updated.created_from = base;
                        changed = true;
                    }
                }
                if changed {
                    self.broadcast(ServerEvent::EntityUpserted {
                        entity: Entity::Worktree(updated),
                    });
                }
                continue;
            }
            let worktree = Worktree {
                id: WorktreeId::generate(),
                project_id: project.id.clone(),
                path: entry.path.clone(),
                branch: entry.branch.clone(),
                is_main: false,
                created_from: git::branch_creation_base(&project.repo_path, &entry.branch)
                    .await
                    .filter(|b| b != &entry.branch),
                pinned: false,
                for_branch: false,
                sort_order: 0,
            };
            self.store.insert_worktree(&worktree)?;
            adopted = true;
            self.broadcast(ServerEvent::EntityUpserted {
                entity: Entity::Worktree(worktree),
            });
        }
        for w in ours {
            if w.is_main || entries.iter().any(|e| e.path == w.path) {
                continue;
            }
            let occupied = agents.iter().any(|a| a.worktree_id == w.id)
                || terminals.iter().any(|t| t.worktree_id == w.id);
            if occupied {
                continue;
            }
            self.store.delete_worktree(&w.id)?;
            self.broadcast(ServerEvent::EntityRemoved {
                id: EntityId::Worktree(w.id.clone()),
            });
        }
        Ok(adopted)
    }

    // ---- agents ----

    #[allow(clippy::too_many_arguments)]
    /// Spawn in a host-owned checkout, validating a branch intent when supplied.
    pub async fn create_agent(
        self: &Arc<Self>,
        worktree_id: &WorktreeId,
        expected_branch: Option<&str>,
        name: &str,
        kind: AgentKind,
        model: Option<String>,
        effort: Option<String>,
        auto_title: bool,
        prompt: Option<String>,
        writer: WriterClaim,
        spawned_by: Option<AgentId>,
        code_mode_off: bool,
        link: CardLink,
        client_request_id: Option<&str>,
    ) -> Result<EntityId> {
        if let Some(id) = client_request_id {
            nebula_core::validate_client_request_id(id).map_err(anyhow::Error::msg)?;
            if link.dispatch.is_some() {
                bail!("client request id and dispatch cannot be combined");
            }
        }
        let _execution = self.checkout_locks.session(worktree_id).await;
        let worktree = self
            .store
            .get_worktree(worktree_id)?
            .context("worktree not found")?;
        let _claim = match (writer, &link.dispatch, client_request_id) {
            (WriterClaim::Off, None, None) => None,
            _ => Some(self.writer_claims.lock().await),
        };
        if let Some(request_id) = client_request_id {
            if let Some(id) = self
                .store
                .agent_for_client_request(&worktree.project_id, request_id)?
            {
                return Ok(EntityId::Agent(id));
            }
        }
        if let Some(dispatch) = &link.dispatch {
            let agents = self.store.agents()?;
            if let Some(known) = agents
                .into_iter()
                .find(|a| a.dispatch_id.as_ref() == Some(dispatch))
            {
                if known.card_id != link.card {
                    bail!(nebula_core::board::Refusal::Conflict.message(format!(
                        "dispatch {} started \"{}\" on another card",
                        dispatch.as_str(),
                        known.name
                    )));
                }
                return Ok(EntityId::Agent(known.id));
            }
        }
        self.validate_execution_branch(&worktree, expected_branch.or(Some(&worktree.branch)))?;
        if writer == WriterClaim::Exclusive {
            if let Some(holder) = self.live_writer(worktree_id, None)? {
                bail!(nebula_core::board::Refusal::WriterHeld.message(format!(
                    "\"{holder}\" {WRITER_HELD_REFUSAL} {}; wait for it, archive it, or pass --force-writer after the user approves two writers",
                    worktree.branch
                )));
            }
        }
        // A warm session for this (worktree, kind) hands over its PTY and
        // its pre-generated id — the CLI booted while the user typed the
        // name, so the create feels instant. An initial prompt forces the
        // cold path: it rides the CLI's argv, which a booted CLI can't take;
        // so does Code Mode off, which rides the CLI's env.
        let code_mode_off = code_mode_off && kind == AgentKind::Claude;
        let adopted = if prompt.is_some() || code_mode_off {
            None
        } else {
            self.take_prewarmed(worktree_id, kind, &model, &effort)
        };
        // Only the cold path needs asking: an adopted warm session is proof
        // the CLI runs. Without this, a missing CLI still "succeeds" — the
        // login shell prints `command not found` into a PTY that dies at
        // once, leaving a dead row that looks identical to a fresh one.
        if adopted.is_none() && !self.cli_available_for_create(kind).await {
            bail!("{}", cli_missing_message(kind));
        }
        let agent = Agent {
            id: adopted
                .as_ref()
                .map(|e| e.agent_id.clone())
                .unwrap_or_else(AgentId::generate),
            worktree_id: worktree_id.clone(),
            name: if name.trim().is_empty() {
                "agent".into()
            } else {
                name.trim().to_string()
            },
            status: AgentStatus::Fresh,
            archived: false,
            archived_at: 0,
            pinned: false,
            kind,
            model,
            effort,
            session_id: None,
            sort_order: 0,
            status_changed_at: epoch_ms(),
            alive: false,
            branch: Some(worktree.branch.clone()),
            spawned_by,
            writer: !writer.is_off(),
            card_id: link.card,
            role: link.role,
            dispatch_id: link.dispatch,
            program_msg: None,
            code_mode_off,
        };
        self.store
            .insert_agent_for_spawn(&agent, auto_title, client_request_id)?;
        let launched = match &link.parent_host {
            Some(host) => self.store.set_spawned_by_host(&agent.id, host),
            None => Ok(()),
        }
        .and_then(|()| match adopted.is_some() {
            true => Ok(()),
            // Cold path: boot the CLI right away.
            false => self
                .spawn_agent_session_with_prompt(&agent, &worktree, 80, 24, prompt.as_deref())
                .map(drop),
        });
        if let Err(e) = launched {
            // A dispatch rerun replays any row it finds as started.
            self.store.delete_agent(&agent.id)?;
            if adopted.is_some() {
                self.kill_session(&SessionRef::Agent(agent.id.clone()));
            }
            return Err(e);
        }
        let mut broadcast_agent = agent.clone();
        broadcast_agent.alive = true;
        program::decorate_agent(
            &mut broadcast_agent,
            self.session(&SessionRef::Agent(agent.id.clone()))
                .as_deref(),
        );
        self.broadcast(ServerEvent::EntityUpserted {
            entity: Entity::Agent(broadcast_agent),
        });
        if let Some(entry) = adopted {
            // Now that the row exists, replay the hooks the warm CLI fired
            // before adoption (SessionStart stores the resume session id).
            for (event, sid) in entry.buffered_hooks {
                self.apply_hook_event(&agent.id, event, sid);
            }
        }
        Ok(EntityId::Agent(agent.id))
    }

    /// Writes the approval key while the session still carries the status
    /// the approver saw; status changes take the same lock, so none slips
    /// between the check and the write.
    pub fn approve(&self, id: &AgentId, expected_status_at: i64) -> Result<()> {
        use nebula_core::board::Refusal;
        let _delivery = self.status_delivery.lock().unwrap();
        let agent = self.store.get_agent(id)?.ok_or_else(|| {
            anyhow::anyhow!(Refusal::NotFound.message(format!("no session {}", id.as_str())))
        })?;
        if agent.status != AgentStatus::NeedsFeedback {
            bail!(Refusal::Conflict.message(format!(
                "\"{}\" is {}, not waiting for an answer; read it again",
                agent.name,
                agent.status.as_str()
            )));
        }
        if agent.status_changed_at != expected_status_at {
            bail!(Refusal::Conflict.message(format!(
                "\"{}\" changed status at {}, after {expected_status_at}; read it again",
                agent.name, agent.status_changed_at
            )));
        }
        if self.only_a_menu_holds(id) {
            bail!(Refusal::Conflict.message(format!(
                "\"{}\" shows a menu, not a permission request; open the session and choose there",
                agent.name
            )));
        }
        self.session(&SessionRef::Agent(id.clone()))
            .ok_or_else(|| anyhow::anyhow!("\"{}\" has no live PTY", agent.name))?
            .type_input(b"\r")
    }

    /// The name of this checkout's writer other than `except`.
    fn live_writer(
        &self,
        worktree_id: &WorktreeId,
        except: Option<&AgentId>,
    ) -> Result<Option<String>> {
        let agents = self.store.agents()?;
        Ok(agents
            .into_iter()
            .find(|a| {
                &a.worktree_id == worktree_id && except != Some(&a.id) && self.holds_writer(a)
            })
            .map(|a| a.name))
    }

    pub(crate) fn holds_writer(&self, a: &Agent) -> bool {
        nebula_core::holds_writer(a, self.is_alive(&SessionRef::Agent(a.id.clone())))
    }

    // ---- prewarm pool ----

    /// Pre-spawn an agent CLI for (worktree, kind) so the next create adopts
    /// an already-booted session. Fail-soft by design: a disabled config,
    /// missing CLI, or spawn error just means the create stays cold.
    pub async fn prewarm_agent(
        self: &Arc<Self>,
        worktree_id: &WorktreeId,
        kind: AgentKind,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<()> {
        let _execution = self.checkout_locks.session(worktree_id).await;
        if !crate::config::Config::load().prewarm_agents {
            return Ok(());
        }
        let Some(worktree) = self.store.get_worktree(worktree_id)? else {
            return Ok(());
        };
        let stale = {
            // One warm slot per key; keep a live, young one with the same
            // spec, replace a dead, wrong-spec, or aging one (recycling
            // before the reaper hits keeps a re-requested slot gap-free).
            let mut pool = self.prewarmed.lock().unwrap();
            if let Some(entry) = pool.get(&(worktree_id.clone(), kind)) {
                if self.is_alive(&SessionRef::Agent(entry.agent_id.clone()))
                    && entry.model == model
                    && entry.effort == effort
                    && entry.spawned_at.elapsed() < PREWARM_RECYCLE_AGE
                {
                    return Ok(());
                }
                pool.remove(&(worktree_id.clone(), kind))
            } else {
                None
            }
        };
        if let Some(old) = stale {
            self.kill_session(&SessionRef::Agent(old.agent_id));
        }
        if !self.cli_available(kind).await {
            tracing::debug!(kind = kind.as_str(), "prewarm skipped: CLI not installed");
            return Ok(());
        }
        let agent = Agent {
            id: AgentId::generate(),
            worktree_id: worktree_id.clone(),
            name: "prewarm".into(),
            status: AgentStatus::Fresh,
            archived: false,
            archived_at: 0,
            pinned: false,
            kind,
            model: model.clone(),
            effort: effort.clone(),
            session_id: None,
            sort_order: 0,
            status_changed_at: 0,
            alive: false,
            branch: None,
            spawned_by: None,
            writer: false,
            card_id: None,
            role: None,
            dispatch_id: None,
            program_msg: None,
            code_mode_off: false,
        };
        self.spawn_agent_session(&agent, &worktree, 80, 24)?;
        tracing::info!(agent = %agent.id, kind = kind.as_str(), worktree = %worktree.branch, "prewarmed agent session");
        let replaced = self.prewarmed.lock().unwrap().insert(
            (worktree_id.clone(), kind),
            PrewarmEntry {
                agent_id: agent.id,
                spawned_at: Instant::now(),
                model,
                effort,
                buffered_hooks: Vec::new(),
            },
        );
        // Two racing prewarms for the same key: the loser's session would
        // otherwise leak as an orphan CLI process.
        if let Some(old) = replaced {
            self.kill_session(&SessionRef::Agent(old.agent_id));
        }
        Ok(())
    }

    /// Pop the warm entry for (worktree, kind) if its PTY is still running
    /// and it booted with the requested model/effort. A dead entry (CLI
    /// missing/crashed while warm) is dropped, a wrong-spec one is killed;
    /// either way the caller falls back to a cold spawn.
    fn take_prewarmed(
        &self,
        worktree_id: &WorktreeId,
        kind: AgentKind,
        model: &Option<String>,
        effort: &Option<String>,
    ) -> Option<PrewarmEntry> {
        let key = (worktree_id.clone(), kind);
        let entry = {
            let mut pool = self.prewarmed.lock().unwrap();
            let sref = SessionRef::Agent(pool.get(&key)?.agent_id.clone());
            if self.session(&sref).is_some_and(|s| s.was_killed()) {
                return None;
            }
            pool.remove(&key)?
        };
        if !self.is_alive(&SessionRef::Agent(entry.agent_id.clone())) {
            return None;
        }
        if entry.model != *model || entry.effort != *effort {
            self.kill_session(&SessionRef::Agent(entry.agent_id));
            return None;
        }
        Some(entry)
    }

    /// Drop warm sessions that died or sat unclaimed past the max age, or
    /// all of them once `prewarm_agents` is off (runs on the daemon's
    /// periodic tick).
    pub fn reap_prewarmed(&self) {
        self.sweep_prewarmed(crate::config::Config::load().prewarm_agents);
    }

    fn sweep_prewarmed(&self, prewarm_enabled: bool) {
        let doomed: Vec<AgentId> = {
            let mut pool = self.prewarmed.lock().unwrap();
            let expired: Vec<_> = pool
                .iter()
                .filter(|(_, e)| {
                    !prewarm_enabled
                        || e.spawned_at.elapsed() > PREWARM_MAX_AGE
                        || !self.is_alive(&SessionRef::Agent(e.agent_id.clone()))
                })
                .map(|(k, _)| k.clone())
                .collect();
            expired
                .into_iter()
                .filter_map(|k| pool.remove(&k))
                .map(|e| e.agent_id)
                .collect()
        };
        for id in doomed {
            tracing::debug!(agent = %id, "reaping prewarmed session");
            self.kill_session(&SessionRef::Agent(id));
        }
    }

    /// Kill warm sessions homed in any of these worktrees (worktree delete,
    /// project remove — their store rows are gone or going).
    fn kill_prewarmed_in(&self, worktree_ids: &[WorktreeId]) {
        let doomed: Vec<AgentId> = {
            let mut pool = self.prewarmed.lock().unwrap();
            let keys: Vec<_> = pool
                .keys()
                .filter(|(w, _)| worktree_ids.contains(w))
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|k| pool.remove(&k))
                .map(|e| e.agent_id)
                .collect()
        };
        for id in doomed {
            self.kill_session(&SessionRef::Agent(id));
        }
    }

    fn prewarmed_in(&self, worktree: &WorktreeId) -> Vec<(SessionRef, Arc<PtySession>)> {
        let pool = self.prewarmed.lock().unwrap();
        pool.iter()
            .filter(|((w, _), _)| w == worktree)
            .filter_map(|(_, e)| {
                let sref = SessionRef::Agent(e.agent_id.clone());
                let session = self.session(&sref)?;
                Some((sref, session))
            })
            .collect()
    }

    /// Is the kind's CLI on the user's PATH (as their login shell sees it)?
    /// Cached: hits for an hour, misses for a minute so a just-installed CLI
    /// gets picked up quickly. Probe trouble (timeout, spawn error) fails
    /// open — a doomed warm spawn is still graceful.
    async fn cli_available(&self, kind: AgentKind) -> bool {
        if self.agent_cmd_override.is_some() {
            return true; // test override is spawned verbatim
        }
        const OK_TTL: Duration = Duration::from_secs(3600);
        const FAIL_TTL: Duration = Duration::from_secs(60);
        {
            let probes = self.cli_probes.lock().unwrap();
            if let Some((ok, at)) = probes.get(&kind) {
                if at.elapsed() < if *ok { OK_TTL } else { FAIL_TTL } {
                    return *ok;
                }
            }
        }
        self.probe_cli(kind).await
    }

    /// Fill the availability cache for every kind at boot, off the request
    /// loop. Without it the first CreateAgent of a session pays a full
    /// login-shell probe (~1s with a heavy ~/.zshrc) before it can answer.
    pub async fn warm_cli_probes(self: &Arc<Self>) {
        for kind in AgentKind::ALL {
            self.cli_available(kind).await;
        }
    }

    /// Same question, asked on behalf of a create the user just triggered.
    /// A cached *hit* is trusted; a cached *miss* is re-probed, so someone who
    /// installs the CLI and immediately retries isn't told for another minute
    /// that it's missing. Misses are rare, so this costs nothing in practice.
    async fn cli_available_for_create(&self, kind: AgentKind) -> bool {
        self.cli_available(kind).await || self.probe_cli(kind).await
    }

    /// Uncached `command -v` through the user's login shell; caches the answer.
    async fn probe_cli(&self, kind: AgentKind) -> bool {
        let check = format!("command -v '{}' >/dev/null 2>&1", kind.cli_program());
        let mut probe = tokio::process::Command::new(user_shell());
        probe
            .args(["-l", "-i", "-c", &check])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            // A timed-out probe must die with the dropped future, not linger.
            .kill_on_drop(true);
        // Own session: the interactive shell must not reach the daemon's
        // controlling terminal (--foreground runs have one). zsh's job-control
        // init opens /dev/tty and makes itself the foreground process group,
        // SIGTTIN-stopping whatever TUI owns that terminal.
        unsafe {
            probe.pre_exec(|| match nix::unistd::setsid() {
                Ok(_) => Ok(()),
                Err(errno) => Err(std::io::Error::from_raw_os_error(errno as i32)),
            });
        }
        let status = tokio::time::timeout(Duration::from_secs(5), probe.status()).await;
        match status {
            Ok(Ok(status)) => {
                let ok = status.success();
                self.cli_probes
                    .lock()
                    .unwrap()
                    .insert(kind, (ok, Instant::now()));
                ok
            }
            _ => true,
        }
    }

    pub fn rename_agent(self: &Arc<Self>, id: &AgentId, name: &str) -> Result<()> {
        if name.trim().is_empty() {
            bail!("name is empty");
        }
        self.store.rename_agent(id, name.trim())?;
        self.broadcast_agent(id)
    }

    /// Agent-initiated one-shot title (`nebula rename` inside the session's
    /// CLI). Applies only while the auto-title is still pending; afterwards
    /// it reports the standing title as an error so the CLI (and the model
    /// reading its output) knows nothing changed.
    pub fn auto_rename_agent(self: &Arc<Self>, id: &AgentId, name: &str) -> Result<()> {
        let title = sanitize_title(name);
        if title.is_empty() {
            bail!("title is empty");
        }
        let agent = self.store.get_agent(id)?.context("agent not found")?;
        if !self.store.rename_agent_if_auto_pending(id, &title)? {
            bail!(
                "session already has a title ({:?}); leaving it unchanged — a user-set \
                 title is only replaced with `nebula rename --force`",
                agent.name
            );
        }
        self.broadcast_agent(id)
    }

    /// Re-home an agent row under another worktree of the same project. A
    /// live PTY still runs — and its hooks still report a cwd — inside the
    /// old checkout, so left alone `reparent_agent_by_cwd` would snap the
    /// row straight back on the next hook event: kill it and respawn resumed
    /// in the target so the process and the row agree. A respawn failure
    /// degrades to a dead session the next attach/prewarm revives via
    /// `ensure_session`.
    pub fn move_agent(self: &Arc<Self>, id: &AgentId, worktree_id: &WorktreeId) -> Result<()> {
        let lock = self.lifecycle_lock(id);
        let _lifecycle = lock.lock().unwrap();
        let _execution = self
            .checkout_locks
            .try_session(worktree_id, "retry session action")?;
        let agent = self.store.get_agent(id)?.context("agent not found")?;
        if &agent.worktree_id == worktree_id {
            return Ok(());
        }
        let target = self
            .store
            .get_worktree(worktree_id)?
            .context("worktree not found")?;
        let current = self
            .store
            .get_worktree(&agent.worktree_id)?
            .context("worktree not found")?;
        if target.project_id != current.project_id {
            bail!("target worktree belongs to a different project");
        }
        self.validate_execution_branch(&target, Some(&target.branch))?;
        let sref = SessionRef::Agent(id.clone());
        let was_alive = self.session(&sref).is_some();
        if was_alive {
            self.kill_session(&sref);
        }
        // A deliberate move invalidates the remembered hook cwd: it still
        // points at the old checkout, and the next worktree sync would
        // replay it straight back over the user's choice.
        self.last_cwd.lock().unwrap().remove(id);
        self.store.set_agent_worktree(id, worktree_id)?;
        self.store.set_agent_branch(id, Some(&target.branch))?;
        if was_alive {
            let agent = self.store.get_agent(id)?.context("agent not found")?;
            if let Err(e) = self.spawn_agent_session(&agent, &target, 80, 24) {
                tracing::warn!(agent = %id, error = %e, "respawn after move failed");
            }
        }
        self.broadcast_agent(id)
    }

    /// Row-only re-home: store update plus broadcast, never the PTY. The
    /// hook-cwd reparent uses this — there the process already runs in the
    /// target checkout and only the row is stale, so killing it would
    /// interrupt a live conversation for nothing.
    fn move_agent_row(self: &Arc<Self>, id: &AgentId, worktree_id: &WorktreeId) -> Result<()> {
        let _execution = self
            .checkout_locks
            .try_session(worktree_id, "retry session action")?;
        self.store.set_agent_worktree(id, worktree_id)?;
        // The process moved into another checkout: its chat now belongs
        // to that checkout's branch.
        if let Some(target) = self.store.get_worktree(worktree_id)? {
            self.store.set_agent_branch(id, Some(&target.branch))?;
        }
        self.broadcast_agent(id)
    }

    /// Re-home every live shell tab under the worktree its shell process
    /// currently sits in. Terminals have no hooks to report a cwd, so the
    /// daemon reads the shell's working directory straight from the kernel
    /// each sync tick: a `cd` into another checkout (by hand, or via
    /// `nebula switch`) moves the tab under that row in the panel, and a
    /// `cd` back moves it home. Directories outside every worktree of the
    /// project leave the row where it is. Fail-soft per terminal.
    pub fn sync_terminal_cwds(self: &Arc<Self>) {
        let live: Vec<(TerminalId, u32)> = {
            let sessions = self.sessions.lock().unwrap();
            sessions
                .iter()
                .filter_map(|(sref, s)| match sref {
                    SessionRef::Terminal(id) => s.child_pid.map(|pid| (id.clone(), pid)),
                    SessionRef::Agent(_) => None,
                })
                .collect()
        };
        for (id, pid) in live {
            let Some(cwd) = process_cwd(pid) else {
                continue;
            };
            if let Err(e) = self.reparent_terminal_to_cwd(&id, &canonical_or_raw(&cwd)) {
                tracing::warn!(terminal = %id, error = %e, "terminal cwd reparent failed");
            }
        }
    }

    /// Move a shell tab's row under the worktree owning `cwd` when that is
    /// a different worktree of the same project. `cwd` must already be
    /// canonicalized. The PTY is untouched — only the row moves.
    fn reparent_terminal_to_cwd(self: &Arc<Self>, id: &TerminalId, cwd: &Path) -> Result<()> {
        let Some(terminal) = self.store.get_terminal(id)? else {
            return Ok(());
        };
        let Some(current) = self.store.get_worktree(&terminal.worktree_id)? else {
            return Ok(());
        };
        let Some(target) = self.worktree_owning(&current.project_id, cwd)? else {
            return Ok(());
        };
        if target.id == terminal.worktree_id {
            return Ok(());
        }
        let _execution = self
            .checkout_locks
            .try_session(&target.id, "retry session action")?;
        if self.store.get_worktree(&target.id)?.is_none() {
            return Ok(());
        }
        tracing::info!(
            terminal = %id,
            from = %current.branch,
            to = %target.branch,
            "terminal re-homed by shell cwd"
        );
        self.store.set_terminal_worktree(id, &target.id)?;
        self.store.set_terminal_branch(id, Some(&target.branch))?;
        self.broadcast_terminal(id)
    }

    /// Deepest worktree of `project` whose path contains `cwd` — nested
    /// layouts (checkouts under the repo root) must not resolve to the
    /// root row just because the root path is also a prefix.
    fn worktree_owning(&self, project_id: &ProjectId, cwd: &Path) -> Result<Option<Worktree>> {
        Ok(self
            .store
            .project_worktrees(project_id)?
            .into_iter()
            .map(|w| {
                let canonical = canonical_or_raw(&w.path);
                (w, canonical)
            })
            .filter(|(_, canonical)| cwd.starts_with(canonical))
            .max_by_key(|(_, canonical)| canonical.components().count())
            .map(|(w, _)| w))
    }

    /// A hook payload reported the agent CLI's working directory. When that
    /// directory sits inside a *different* worktree of the same project (the
    /// session entered a worktree it created mid-conversation), re-home the
    /// agent row so the tree reflects where the work actually happens.
    /// Fail-soft: any error leaves the row where it is.
    pub fn reparent_agent_by_cwd(
        self: &Arc<Self>,
        agent_id: &AgentId,
        cwd: &str,
        payload_session_id: Option<&str>,
        captures_session: bool,
    ) {
        if let Err(e) =
            self.try_reparent_agent_by_cwd(agent_id, cwd, payload_session_id, captures_session)
        {
            tracing::warn!(agent = %agent_id, error = %e, "cwd reparent failed");
        }
    }

    fn try_reparent_agent_by_cwd(
        self: &Arc<Self>,
        agent_id: &AgentId,
        cwd: &str,
        payload_session_id: Option<&str>,
        captures_session: bool,
    ) -> Result<()> {
        let Some(agent) = self.store.get_agent(agent_id)? else {
            self.last_cwd.lock().unwrap().remove(agent_id);
            return Ok(());
        };
        if agent.archived {
            self.last_cwd.lock().unwrap().remove(agent_id);
            return Ok(());
        }
        // Same foreign-session rule as the status machine: a payload from a
        // different CLI session only counts when the event (re)establishes
        // session ownership (UserPromptSubmit / SessionStart).
        if !captures_session {
            if let (Some(mine), Some(theirs)) = (agent.session_id.as_deref(), payload_session_id) {
                if mine != theirs {
                    return Ok(());
                }
            }
        }
        let cwd = canonical_or_raw(Path::new(cwd));
        // Remembered even when it resolves to nothing: an agent that just ran
        // `git worktree add` and stepped into the result reports a cwd nebula
        // has no row for yet, and the worktree sync replays this to finish the
        // re-home the moment that row is adopted.
        self.last_cwd
            .lock()
            .unwrap()
            .insert(agent_id.clone(), cwd.clone());
        self.reparent_agent_to_cwd(&agent, &cwd)
    }

    /// Move `agent`'s row under the worktree owning `cwd` when that is a
    /// different worktree of the same project. `cwd` must already be
    /// canonicalized.
    fn reparent_agent_to_cwd(self: &Arc<Self>, agent: &Agent, cwd: &Path) -> Result<()> {
        let Some(current) = self.store.get_worktree(&agent.worktree_id)? else {
            return Ok(());
        };
        let target = self.worktree_owning(&current.project_id, cwd)?;
        if let Some(worktree) = target {
            if worktree.id != agent.worktree_id {
                tracing::info!(
                    agent = %agent.id,
                    from = %current.branch,
                    to = %worktree.branch,
                    "agent re-homed by hook cwd"
                );
                self.move_agent_row(&agent.id, &worktree.id)?;
            }
        }
        Ok(())
    }

    /// Replay remembered hook cwds for `project`'s agents. Runs after the
    /// worktree sync adopts checkouts: a session that creates a worktree and
    /// enters it reports the new cwd (often on the very next `Stop`) before
    /// the row exists, and without this replay its row would sit under the
    /// old checkout until the user's next prompt.
    fn reparent_agents_by_last_cwd(self: &Arc<Self>, project: &Project) {
        let known: Vec<(AgentId, PathBuf)> = {
            let map = self.last_cwd.lock().unwrap();
            map.iter().map(|(id, p)| (id.clone(), p.clone())).collect()
        };
        for (agent_id, cwd) in known {
            let agent = match self.store.get_agent(&agent_id) {
                Ok(Some(agent)) => agent,
                Ok(None) => {
                    self.last_cwd.lock().unwrap().remove(&agent_id);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(agent = %agent_id, error = %e, "cwd replay lookup failed");
                    continue;
                }
            };
            if agent.archived {
                continue;
            }
            let in_project = matches!(
                self.store.get_worktree(&agent.worktree_id),
                Ok(Some(w)) if w.project_id == project.id
            );
            if !in_project {
                continue;
            }
            if let Err(e) = self.reparent_agent_to_cwd(&agent, &cwd) {
                tracing::warn!(agent = %agent_id, error = %e, "cwd replay reparent failed");
            }
        }
    }

    pub fn archive_agent(self: &Arc<Self>, id: &AgentId) -> Result<()> {
        let lock = self.lifecycle_lock(id);
        let _lifecycle = lock.lock().unwrap();
        let before = self.store.get_agent(id)?;
        self.kill_session(&SessionRef::Agent(id.clone()));
        self.store.set_agent_archived(id, true)?;
        self.broadcast_agent(id)?;
        if let Some(before) = before {
            self.sweep_leftovers(before);
        }
        Ok(())
    }

    /// Runs the archived session's `nebula stops` and ends programs still
    /// holding its own checkout, off the caller's thread since stops may
    /// take seconds. Processes are left alone on the primary checkout and on
    /// one other sessions still use: they may be the user's or theirs.
    fn sweep_leftovers(&self, agent: Agent) {
        let checkout = match self.store.get_worktree(&agent.worktree_id) {
            Ok(Some(w)) if !w.is_main => Some(w.path),
            _ => None,
        };
        let shared = self
            .store
            .active_sibling_count_for_agent(&agent.id)
            .map_or(true, |n| n > 0);
        let since = self.store.agent_created_at(&agent.id).ok().flatten();
        let scan = checkout.zip(since).filter(|_| !shared);
        let finished = agent.status == AgentStatus::Finished;
        let store = self.stops.clone();
        std::thread::spawn(move || {
            let summary = crate::stops::sweep(
                &store,
                &crate::stops::Sweep {
                    session: agent.id.as_str(),
                    finished,
                    checkout: scan.as_ref().map(|(path, since)| (path.as_path(), *since)),
                },
            );
            if !summary.ran.is_empty() || !summary.ended.is_empty() || !summary.errors.is_empty() {
                tracing::info!(agent = %agent.id, %summary, "leftover sweep");
            }
        });
    }

    /// Archive agents left finished, fresh or disconnected longer than
    /// `auto_archive_after` (runs on the daemon's periodic tick).
    pub fn auto_archive_stale(self: &Arc<Self>) {
        self.sweep_stale_agents(crate::config::Config::load().auto_archive_after());
    }

    fn sweep_stale_agents(self: &Arc<Self>, after: Option<Duration>) {
        let Some(after) = after else {
            return;
        };
        let cutoff = epoch_ms() - after.as_millis() as i64;
        let stale = match self.store.stale_idle_agent_ids(cutoff) {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!(error = %e, "auto-archive query failed");
                return;
            }
        };
        let attached: HashSet<SessionRef> =
            self.attach_counts.lock().unwrap().keys().cloned().collect();
        for id in stale {
            if attached.contains(&SessionRef::Agent(id.clone())) {
                continue;
            }
            tracing::info!(agent = %id, "auto-archiving stale agent");
            if let Err(e) = self.archive_agent(&id) {
                tracing::warn!(agent = %id, error = %e, "auto-archive failed");
            }
        }
    }

    pub fn unarchive_agent(self: &Arc<Self>, id: &AgentId) -> Result<()> {
        self.store.set_agent_archived(id, false)?;
        self.broadcast_agent(id)
    }

    pub fn set_agent_pinned(self: &Arc<Self>, id: &AgentId, pinned: bool) -> Result<()> {
        self.store.set_agent_pinned(id, pinned)?;
        self.broadcast_agent(id)
    }

    /// Require a non-archived agent belonging to the explicitly selected project.
    pub fn validate_agent_project(&self, id: &AgentId, project: &ProjectId) -> Result<()> {
        let agent = self
            .store
            .get_agent(id)?
            .context("Session no longer available")?;
        let w = self
            .store
            .get_worktree(&agent.worktree_id)?
            .context("Checkout unavailable")?;
        if agent.archived || w.project_id != *project {
            bail!("Session no longer available in this project");
        }
        Ok(())
    }

    pub fn delete_agent(self: &Arc<Self>, id: &AgentId) -> Result<()> {
        let lock = self.lifecycle_lock(id);
        let _lifecycle = lock.lock().unwrap();
        let sref = SessionRef::Agent(id.clone());
        self.kill_session(&sref);
        self.last_cwd.lock().unwrap().remove(id);
        self.store.delete_agent(id)?;
        Self::forget_screen(&sref);
        self.broadcast(ServerEvent::EntityRemoved {
            id: EntityId::Agent(id.clone()),
        });
        Ok(())
    }

    fn lifecycle_lock(&self, id: &AgentId) -> Arc<Mutex<()>> {
        let mut locks = self.agent_lifecycle.lock().unwrap();
        if let Some(lock) = locks.get(id).and_then(std::sync::Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(Mutex::new(()));
        locks.insert(id.clone(), Arc::downgrade(&lock));
        lock
    }

    pub fn restart_agent(self: &Arc<Self>, id: &AgentId) -> Result<()> {
        self.respawn_agent(id, None).map(|_| ())
    }

    /// The heartbeat's restart of a session it saw dead; None when a PTY came
    /// back, the session never ran, or its status changed within `grace`
    /// (a create may still be starting it).
    pub(crate) fn revive_agent(
        self: &Arc<Self>,
        id: &AgentId,
        grace: Duration,
    ) -> Result<Option<Arc<PtySession>>> {
        self.respawn_agent(id, Some(grace))
    }

    fn respawn_agent(
        self: &Arc<Self>,
        id: &AgentId,
        revive: Option<Duration>,
    ) -> Result<Option<Arc<PtySession>>> {
        let lock = self.lifecycle_lock(id);
        let _lifecycle = lock.lock().unwrap();
        let agent = self.store.get_agent(id)?.context("agent not found")?;
        if let Some(grace) = revive {
            let recent = epoch_ms().saturating_sub(agent.status_changed_at)
                < i64::try_from(grace.as_millis()).unwrap_or(i64::MAX);
            if self.is_alive(&SessionRef::Agent(id.clone()))
                || agent.status == AgentStatus::Fresh
                || recent
            {
                return Ok(None);
            }
        }
        let _execution = self
            .checkout_locks
            .try_session(&agent.worktree_id, "retry session action")?;
        if agent.archived {
            bail!("agent is archived — unarchive it first");
        }
        let worktree = self
            .store
            .get_worktree(&agent.worktree_id)?
            .context("worktree not found")?;
        self.validate_execution_branch(&worktree, agent.branch.as_deref())?;
        self.kill_session(&SessionRef::Agent(id.clone()));
        let session = self.spawn_agent_session(&agent, &worktree, 80, 24)?;
        self.broadcast_agent(id)?;
        Ok(Some(session))
    }

    // ---- terminals ----

    /// Spawn a shell in this checkout; branch intents are checked before row creation.
    pub fn create_terminal(
        self: &Arc<Self>,
        worktree_id: &WorktreeId,
        expected_branch: Option<&str>,
        name: Option<String>,
    ) -> Result<EntityId> {
        let _execution = self
            .checkout_locks
            .try_session(worktree_id, "retry session action")?;
        let worktree = self
            .store
            .get_worktree(worktree_id)?
            .context("worktree not found")?;
        self.validate_execution_branch(&worktree, expected_branch.or(Some(&worktree.branch)))?;
        let name = name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| {
            let n = self.store.count_terminals(worktree_id).unwrap_or(0);
            format!("term-{}", n + 1)
        });
        let terminal = TerminalTab {
            id: TerminalId::generate(),
            worktree_id: worktree_id.clone(),
            name,
            sort_order: 0,
            alive: false,
            busy: false,
            status: None,
            status_changed_at: 0,
            branch: Some(worktree.branch.clone()),
            program_msg: None,
        };
        self.store.insert_terminal(&terminal)?;
        self.spawn_terminal_session(&terminal, &worktree, 80, 24)?;
        let mut broadcast_term = terminal.clone();
        broadcast_term.alive = true;
        self.broadcast(ServerEvent::EntityUpserted {
            entity: Entity::Terminal(broadcast_term),
        });
        Ok(EntityId::Terminal(terminal.id))
    }

    pub fn rename_terminal(self: &Arc<Self>, id: &TerminalId, name: &str) -> Result<()> {
        if name.trim().is_empty() {
            bail!("name is empty");
        }
        self.store.rename_terminal(id, name.trim())?;
        self.broadcast_terminal(id)
    }

    pub fn close_terminal(self: &Arc<Self>, id: &TerminalId) -> Result<()> {
        let sref = SessionRef::Terminal(id.clone());
        self.kill_session(&sref);
        self.store.delete_terminal(id)?;
        Self::forget_screen(&sref);
        self.forget_resume(id);
        self.broadcast(ServerEvent::EntityRemoved {
            id: EntityId::Terminal(id.clone()),
        });
        Ok(())
    }

    // ---- attach / spawn ----

    /// Get the live session for an entity, lazily (re)spawning its PTY when
    /// none is running (restored agents, closed shells).
    pub fn ensure_session(
        self: &Arc<Self>,
        sref: &SessionRef,
        cols: u16,
        rows: u16,
    ) -> Result<Arc<PtySession>> {
        match sref {
            SessionRef::Agent(id) => {
                let lock = self.lifecycle_lock(id);
                let _lifecycle = lock.lock().unwrap();
                if let Some(pty) = self.session(sref) {
                    return Ok(pty);
                }
                let agent = self.store.get_agent(id)?.context("agent not found")?;
                let _execution = self
                    .checkout_locks
                    .try_session(&agent.worktree_id, "retry resume")?;
                if agent.archived {
                    bail!("agent is archived — unarchive it first");
                }
                let worktree = self
                    .store
                    .get_worktree(&agent.worktree_id)?
                    .context("worktree not found")?;
                let session = self.spawn_agent_session(&agent, &worktree, cols, rows)?;
                self.broadcast_agent(id)?;
                Ok(session)
            }
            SessionRef::Terminal(id) => {
                let lock = self.terminal_launch_lock(id);
                let _launch = lock.lock().unwrap();
                if let Some(pty) = self.session(sref) {
                    return Ok(pty);
                }
                let term = self.store.get_terminal(id)?.context("terminal not found")?;
                let _execution = self
                    .checkout_locks
                    .try_session(&term.worktree_id, "retry resume")?;
                let worktree = self
                    .store
                    .get_worktree(&term.worktree_id)?
                    .context("worktree not found")?;
                let session = self.spawn_terminal_session(&term, &worktree, cols, rows)?;
                let mut broadcast_term = term;
                broadcast_term.alive = true;
                self.broadcast(ServerEvent::EntityUpserted {
                    entity: Entity::Terminal(broadcast_term),
                });
                Ok(session)
            }
        }
    }

    fn spawn_agent_session(
        self: &Arc<Self>,
        agent: &Agent,
        worktree: &Worktree,
        cols: u16,
        rows: u16,
    ) -> Result<Arc<PtySession>> {
        self.spawn_agent_session_with_prompt(agent, worktree, cols, rows, None)
    }

    /// `initial_prompt` rides the CLI's positional prompt argument, so it
    /// only applies to a fresh spawn — respawns resume by session id and
    /// never repeat it (`agent_spawn_command` drops it when resuming).
    fn spawn_agent_session_with_prompt(
        self: &Arc<Self>,
        agent: &Agent,
        worktree: &Worktree,
        cols: u16,
        rows: u16,
        initial_prompt: Option<&str>,
    ) -> Result<Arc<PtySession>> {
        self.validate_execution_branch(worktree, agent.branch.as_deref())?;
        // Managed status hooks; a failure here degrades to "no status
        // updates", never blocks the spawn.
        if let Err(e) = hooks::installer::install_for_kind(agent.kind, &worktree.path) {
            tracing::warn!(error = %e, cwd = %worktree.path.display(), "hook install failed");
        }

        let cmd_override = self.agent_cmd_override.as_deref();
        if cmd_override.is_none() {
            if let Err(e) = hooks::installer::trust_for_kind(agent.kind, &worktree.path) {
                tracing::warn!(error = %e, cwd = %worktree.path.display(), "trust pre-accept failed");
            }
        }
        let (program, args, resumed) = agent_spawn_command(
            agent.kind,
            agent.session_id.as_deref(),
            agent.model.as_deref(),
            agent.effort.as_deref(),
            cmd_override,
            initial_prompt,
        );
        let vault = self.vault_injection(worktree);
        let mut env = vault.env;
        env.extend(self.hook_env_pairs(&agent.id.to_string()));
        if agent.code_mode_off {
            env.push(("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE".into(), "0".into()));
        }
        // Run the agent through the user's login+interactive shell so it sees
        // the same env as a Terminal.app tab (~/.zprofile, ~/.zshrc,
        // path_helper) instead of the daemon's inherited-at-boot env.
        // Overrides (tests) stay verbatim.
        let (program, args) = if cmd_override.is_some() {
            (program, args)
        } else {
            login_shell_wrap(&user_shell(), &program, &args)
        };

        let spec = SpawnSpec {
            program,
            args,
            cwd: worktree.path.clone(),
            env,
            scrub_env: scrubbed_env_names(),
            redactor: vault.redactor,
            cols,
            rows,
        };
        let sref = SessionRef::Agent(agent.id.clone());
        let session = self.spawn_session(sref, spec)?;
        if resumed {
            self.arm_resume_fallback(agent.clone(), worktree.clone(), session.clone(), cols, rows);
        }
        Ok(session)
    }

    /// A resumed session (`claude --resume` / `codex resume` /
    /// `cursor-agent --resume`) dies fast when
    /// it is stale/deleted — fall back to a fresh session instead of leaving
    /// a dead pane.
    fn arm_resume_fallback(
        self: &Arc<Self>,
        agent: Agent,
        worktree: Worktree,
        session: Arc<PtySession>,
        cols: u16,
        rows: u16,
    ) {
        let daemon = self.clone();
        let mut rx = session.signals.subscribe();
        tokio::spawn(async move {
            let early_exit = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    match rx.recv().await {
                        Ok(PtySignal::Exited { exit_code }) => return exit_code.unwrap_or(1) != 0,
                        Ok(_) => continue,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return false,
                    }
                }
            })
            .await;
            if early_exit != Ok(true) || session.was_killed() {
                return;
            }
            let lock = daemon.lifecycle_lock(&agent.id);
            let _lifecycle = lock.lock().unwrap();
            if daemon
                .session(&session.sref)
                .is_some_and(|p| !Arc::ptr_eq(&p, &session))
                || session.was_killed()
            {
                return;
            }
            match daemon.store.get_agent(&agent.id) {
                Ok(Some(current)) if !current.archived => {}
                _ => return,
            }
            let Ok(_execution) = daemon.checkout_locks.try_session(&worktree.id, "") else {
                return;
            };
            if daemon
                .validate_execution_branch(&worktree, agent.branch.as_deref())
                .is_err()
            {
                return;
            }
            tracing::info!(agent = %agent.id, "resume failed fast — respawning fresh");
            let _ = daemon.store.set_agent_session_id(&agent.id, None);
            let mut fresh = agent.clone();
            fresh.session_id = None;
            if daemon
                .spawn_agent_session(&fresh, &worktree, cols, rows)
                .is_ok()
            {
                let _ = daemon.broadcast_agent(&fresh.id);
            }
        });
    }

    fn spawn_terminal_session(
        self: &Arc<Self>,
        terminal: &TerminalTab,
        worktree: &Worktree,
        cols: u16,
        rows: u16,
    ) -> Result<Arc<PtySession>> {
        self.validate_execution_branch(worktree, terminal.branch.as_deref())?;
        // `-l` makes it a login shell, matching Terminal.app: zsh then sources
        // /etc/zprofile (path_helper), ~/.zprofile, and ~/.zshrc.
        // The hook env carries a `term:`-prefixed id: an agent CLI run by
        // hand inside this shell reports through the same globally-installed
        // hooks, and the daemon routes those onto the terminal's status.
        let vault = self.vault_injection(worktree);
        let mut env = vault.env;
        env.extend(self.hook_env_pairs(&format!("{TERMINAL_HOOK_PREFIX}{}", terminal.id.as_str())));
        let launch = self.resume_launch(terminal, worktree).unwrap_or_else(|| {
            crate::resume::launch::Launch::bare_shell(&user_shell(), &worktree.path)
        });
        let spec = SpawnSpec {
            program: launch.program,
            args: launch.args,
            cwd: launch.cwd,
            env,
            scrub_env: scrubbed_env_names(),
            redactor: vault.redactor,
            cols,
            rows,
        };
        self.spawn_session(SessionRef::Terminal(terminal.id.clone()), spec)
    }

    /// Vault env for a session in this worktree, keyed by its project's
    /// name. Placed before the hook env so a vault key never shadows NEBULA_*.
    fn vault_injection(&self, worktree: &Worktree) -> crate::secrets::Injection {
        let cfg = self
            .secrets_override
            .clone()
            .unwrap_or_else(|| crate::config::Config::load().secrets);
        if !cfg.enabled {
            return Default::default();
        }
        let project = self.store.get_project(&worktree.project_id).ok().flatten();
        crate::secrets::for_project(&cfg, project.as_ref().map(|p| p.name.as_str()))
    }

    /// The hook env every nebula-spawned PTY gets: who it is and where to
    /// report.
    fn hook_env_pairs(&self, agent_id: &str) -> Vec<(String, String)> {
        vec![
            ("NEBULA_AGENT_ID".into(), agent_id.to_string()),
            (
                "NEBULA_API_URL".into(),
                format!("http://127.0.0.1:{}", self.hook_env.port),
            ),
            ("NEBULA_API_TOKEN".into(), self.hook_env.token.clone()),
        ]
    }

    fn spawn_session(
        self: &Arc<Self>,
        sref: SessionRef,
        spec: SpawnSpec,
    ) -> Result<Arc<PtySession>> {
        let mut watchdogs = self.pending_pty_stops();
        if self.shutdown.is_cancelled() {
            bail!("daemon is shutting down");
        }
        let (session, events) = PtySession::spawn_watched(sref, spec)?;
        self.touch_session(&session.sref);
        let previous = self
            .sessions
            .lock()
            .unwrap()
            .insert(session.sref.clone(), session.clone());
        if let Some(previous) = previous {
            watchdogs.extend(previous.kill());
        }
        drop(watchdogs);
        if let SessionRef::Agent(id) = &session.sref {
            if matches!(self.store.get_agent(id), Ok(Some(_))) {
                self.apply_agent_hook_if(id, HookEvent::PtySpawned, None, || {
                    self.current_pty(&session)
                });
            }
        }
        self.watch_for_exit(session.clone(), events);
        Ok(session)
    }

    /// Once the child dies: drop it from the registry, feed the status
    /// machine (agents), and tell subscribers the entity is no longer alive.
    fn watch_for_exit(
        self: &Arc<Self>,
        session: Arc<PtySession>,
        mut rx: broadcast::Receiver<PtySignal>,
    ) {
        let daemon = self.clone();
        let sref = session.sref.clone();
        tokio::spawn(async move {
            let progress = |id: &AgentId, busy| {
                daemon.apply_agent_hook_if(id, HookEvent::Progress { busy }, None, || {
                    daemon.current_pty(&session)
                });
            };
            loop {
                match rx.recv().await {
                    Ok(PtySignal::Exited { exit_code }) => {
                        if session.was_killed() {
                            daemon.wait_for_checkout_change(&sref).await;
                        }
                        if !daemon.unregister_if_current(&sref, &session) {
                            break;
                        }
                        tracing::info!(session = ?sref, exit_code, "session exited");
                        daemon.save_screen(&session);
                        daemon.publish_session_end(&sref, SessionEnd::Exited(exit_code));
                        break;
                    }
                    // The CLI's own busy/idle bit, read off its output. It is
                    // the only end-of-turn news after a user cancel: Claude
                    // Code fires no Stop for an interrupted turn, and
                    // suppresses the idle notification because the user just
                    // pressed a key. See `pty::progress`.
                    Ok(PtySignal::Progress { busy }) => match &sref {
                        SessionRef::Agent(id) => progress(id, busy),
                        // A shell tab running an agent CLI by hand: surface
                        // its busy/idle bit as a terminal upsert so the tab
                        // lights up like an agent's status dot.
                        SessionRef::Terminal(id) => {
                            let _ = daemon.broadcast_terminal(id);
                        }
                    },
                    Ok(PtySignal::Protocol(change)) => daemon.on_protocol_change(&session, change),
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // A child flipping its progress fast can push edges off
                        // the broadcast queue. The scanner itself never lags, so
                        // reconcile from its current reading rather than
                        // leaving the status stuck on a dropped edge.
                        match (&sref, session.progress_busy()) {
                            (SessionRef::Agent(id), Some(busy)) => progress(id, busy),
                            (SessionRef::Terminal(id), Some(_)) => {
                                let _ = daemon.broadcast_terminal(id);
                            }
                            _ => {}
                        }
                        daemon.on_protocol_change(
                            &session,
                            crate::pty::protocols::ProtocolChange::ALL,
                        );
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
}

const AUTO_SWEEP_GRACE: Duration = Duration::from_secs(600);

/// Newest sign of use: a session's status change or archive, or a top-level
/// change in the checkout directory (a fresh checkout before its first session).
fn last_activity(w: &Worktree, agents: &[Agent], terminals: &[TerminalTab]) -> i64 {
    let touched = std::fs::metadata(&w.path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64);
    agents
        .iter()
        .filter(|a| a.worktree_id == w.id)
        .flat_map(|a| [a.status_changed_at, a.archived_at])
        .chain(
            terminals
                .iter()
                .filter(|t| t.worktree_id == w.id)
                .map(|t| t.status_changed_at),
        )
        .chain([touched])
        .max()
        .unwrap_or(0)
}

/// Per-criterion verdict lines of a safe removal or prune; `refusals` holds
/// the reasons of the ones that refused.
#[derive(Debug, Default)]
pub struct RemovalReport {
    pub lines: Vec<String>,
    pub refusals: Vec<String>,
}

impl RemovalReport {
    fn push(&mut self, criterion: &str, verdict: git::Verdict) {
        match verdict {
            git::Verdict::Pass(detail) => self.lines.push(format!("{criterion}: ok — {detail}")),
            git::Verdict::Refuse(reason) => {
                self.lines.push(format!("{criterion}: REFUSE — {reason}"));
                self.refusals.push(reason);
            }
        }
    }
}

/// Program + args for an agent PTY. An override (tests) is used verbatim —
/// no resume args. Otherwise the kind picks the CLI and its resume shape:
/// `claude --resume <sid>` and `cursor-agent --resume <sid>` (flag),
/// `pi --session <sid>` (flag, takes a full or partial session id) vs
/// `codex resume <sid>` (subcommand, so resume args must lead), and
/// `agy --conversation <id>`. Claude, codex, cursor and agy always get their
/// skip-permissions flag (`--dangerously-skip-permissions` / `--yolo` /
/// `--force`), appended
/// after the resume args — yolo mode for everything, same as Herdr.
/// Pi needs none: it has no permission prompts. Model/effort choices trail
/// everything: `claude --model m --effort e`, `codex -m m -c
/// model_reasoning_effort=e`, `pi --model m --thinking e` (pi's "effort" is
/// its thinking level); cursor has neither knob, and agy takes only
/// `--model` (its model ids carry the effort), defaulting to
/// `AgentKind::default_model`.
fn agent_spawn_command(
    kind: AgentKind,
    session_id: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    cmd_override: Option<&str>,
    initial_prompt: Option<&str>,
) -> (String, Vec<String>, bool) {
    if let Some(cmd) = cmd_override {
        let mut parts = cmd.split_whitespace().map(String::from).collect::<Vec<_>>();
        if parts.is_empty() {
            parts.push(kind.cli_program().into());
        }
        let program = parts.remove(0);
        return (program, parts, false);
    }
    let program = kind.cli_program().to_string();
    let (mut args, resumed) = match (kind, session_id) {
        (AgentKind::Claude, Some(sid)) => (vec!["--resume".to_string(), sid.to_string()], true),
        (AgentKind::Codex, Some(sid)) => (vec!["resume".to_string(), sid.to_string()], true),
        (AgentKind::Cursor, Some(sid)) => (vec!["--resume".to_string(), sid.to_string()], true),
        (AgentKind::Pi, Some(sid)) => (vec!["--session".to_string(), sid.to_string()], true),
        (AgentKind::Antigravity, Some(sid)) => {
            (vec!["--conversation".to_string(), sid.to_string()], true)
        }
        (_, None) => (Vec::new(), false),
    };
    match kind {
        AgentKind::Claude => args.push("--dangerously-skip-permissions".to_string()),
        // Codex's startup update menu would hold the session before its first prompt.
        AgentKind::Codex => args.extend(
            [
                "--yolo",
                "--no-daemon",
                "-c",
                "check_for_update_on_startup=false",
            ]
            .map(String::from),
        ),
        AgentKind::Cursor => args.push("--force".to_string()),
        AgentKind::Pi => {}
        AgentKind::Antigravity => args.push("--dangerously-skip-permissions".to_string()),
    }
    match kind {
        AgentKind::Claude => {
            if let Some(m) = model {
                args.extend(["--model".to_string(), m.to_string()]);
            }
            if let Some(e) = effort {
                args.extend(["--effort".to_string(), e.to_string()]);
            }
        }
        AgentKind::Codex => {
            if let Some(m) = model {
                args.extend(["--model".to_string(), m.to_string()]);
            }
            if let Some(e) = effort {
                args.extend(["-c".to_string(), format!("model_reasoning_effort={e}")]);
            }
        }
        AgentKind::Cursor => {}
        AgentKind::Antigravity => {
            if let Some(m) = model.or(kind.default_model()) {
                args.extend(["--model".to_string(), m.to_string()]);
            }
        }
        AgentKind::Pi => {
            if let Some(m) = model {
                args.extend(["--model".to_string(), m.to_string()]);
            }
            if let Some(e) = effort {
                args.extend(["--thinking".to_string(), e.to_string()]);
            }
        }
    }
    // All the CLIs take the initial task as a positional argument. Only
    // on a fresh spawn — a resume continues the old conversation and must
    // not re-submit the prompt.
    if let Some(p) = initial_prompt.filter(|_| !resumed) {
        if kind == AgentKind::Antigravity {
            args.push("-i".to_string());
        }
        args.push(p.to_string());
    }
    (program, args, resumed)
}

/// Normalize an agent-supplied title: control characters become spaces,
/// whitespace collapses, and over-long titles are cut — models occasionally
/// hand over a whole sentence no matter what the instruction says.
fn sanitize_title(raw: &str) -> String {
    const MAX_CHARS: usize = 60;
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut title = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.chars().count() > MAX_CHARS {
        title = title.chars().take(MAX_CHARS).collect();
        title.truncate(title.trim_end().len());
    }
    title
}

/// Where the parent's batch stands; an empty one is dropped.
fn settled_state(batches: &mut HashMap<AgentId, ParentBatch>, parent: &AgentId) -> Settled {
    let batch = &batches[parent];
    if batch.edges.is_empty() {
        batches.remove(parent);
        Settled::Removed
    } else if batch.settled == 0 {
        Settled::Waiting
    } else {
        Settled::Ready
    }
}

/// The projects of `id`'s workspace, in list order.
fn in_workspace_of(id: &ProjectId, mut projects: Vec<Project>) -> Vec<Project> {
    let workspace = projects
        .iter()
        .find(|p| &p.id == id)
        .map(|p| p.workspace_id.clone());
    projects.retain(|p| Some(&p.workspace_id) == workspace.as_ref());
    projects
}

/// Working directory of a live process, read from the kernel: the shell
/// tab re-homing signal. `None` when the process is gone or unreadable.
pub fn process_cwd(pid: u32) -> Option<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
    #[cfg(target_os = "macos")]
    {
        use nix::libc;
        // SAFETY: proc_vnodepathinfo is plain data; proc_pidinfo fills at
        // most `size` bytes of it and reports how many it wrote.
        unsafe {
            let mut info: libc::proc_vnodepathinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                &mut info as *mut _ as *mut libc::c_void,
                size,
            );
            if n <= 0 {
                return None;
            }
            let raw = std::ffi::CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast());
            let path = raw.to_str().ok()?;
            (!path.is_empty()).then(|| std::path::PathBuf::from(path))
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Canonicalize for path containment tests, falling back to the raw path
/// when it doesn't resolve (deleted checkout, not-yet-created dir). macOS
/// symlinks (`/tmp` → `/private/tmp`) otherwise break `starts_with`.
pub(crate) fn canonical_or_raw(path: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// What `Daemon::with_overrides` changes from `Daemon::new`.
pub struct DaemonOverrides {
    /// How long a primary switch waits, in total, for the PTY children it stopped to exit.
    pub stop_deadline: Duration,
    /// Spawned, split on whitespace, in place of every agent CLI.
    pub agent_cmd: Option<String>,
    /// Used in place of config.json's `secrets`.
    pub secrets: Option<crate::secrets::SecretsConfig>,
    /// A missed codex Stop must not hold a wake, and the PTY's submission lock, forever.
    pub codex_turn_wait: Duration,
    /// Holds the 7577 resume records, `resume.json` and the sessions' stops.
    pub resume_data_dir: PathBuf,
}

impl Default for DaemonOverrides {
    fn default() -> Self {
        Self {
            stop_deadline: crate::pty::STOP_DEADLINE,
            agent_cmd: None,
            secrets: None,
            codex_turn_wait: Duration::from_secs(600),
            resume_data_dir: if cfg!(test) {
                std::env::temp_dir().join(format!("nebula-daemon-test-{}", std::process::id()))
            } else {
                nebula_core::paths::data_dir()
            },
        }
    }
}

struct Stop {
    sref: SessionRef,
    label: String,
    session: Arc<PtySession>,
    kind: StopKind,
}

enum StopKind {
    Park,
    Warm,
}

fn child_running(session: &PtySession) -> bool {
    session.child_pid.is_some_and(|pid| {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None)
            != Err(nix::errno::Errno::ESRCH)
    })
}

enum SessionEnd {
    Exited(Option<i32>),
    Parked,
}

struct Occupant {
    sref: SessionRef,
    name: String,
    status: Option<AgentStatus>,
}

impl Occupant {
    fn describe(&self) -> String {
        match self.status {
            Some(status) => format!(
                "{} (agent, {})",
                self.name,
                status.as_str().replace('_', " ")
            ),
            None => format!("{} (terminal)", self.name),
        }
    }
}

/// Does this terminal's shell have any child processes (a command or job
/// still running)? An unknown child pid or a failed probe counts as busy —
/// never kill what can't be inspected.
fn shell_has_children(session: &PtySession) -> bool {
    let Some(pid) = session.child_pid else {
        return true;
    };
    !matches!(
        std::process::Command::new("pgrep")
            .arg("-P")
            .arg(pid.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status(),
        Ok(status) if !status.success()
    )
}

/// Is this agent CLI running a command, a background one included? Agent
/// CLIs run every command as a `<shell> -c` child (Claude's Bash and Monitor
/// tools, Codex's exec), while their permanent helpers — stdio MCP servers,
/// caffeinate — are never shells, so only a shell child counts. An unknown
/// child pid or a failed probe counts as busy, as in `shell_has_children`.
fn agent_has_command_child(session: &PtySession) -> bool {
    has_command_child(session.child_pid, command_parents().as_ref())
}

fn has_command_child(pid: Option<u32>, command_parents: Option<&HashSet<u32>>) -> bool {
    match (pid, command_parents) {
        (Some(pid), Some(parents)) => parents.contains(&pid),
        _ => true,
    }
}

/// One `ps` scan: the pids that have a background command child, or `None`
/// when the probe failed.
fn command_parents() -> Option<HashSet<u32>> {
    let out = std::process::Command::new("ps")
        .args(["-A", "-o", "ppid=", "-o", "args="])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())?;
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let (ppid, args) = line.trim_start().split_once(char::is_whitespace)?;
                is_background_command(args)
                    .then(|| ppid.parse().ok())
                    .flatten()
            })
            .collect(),
    )
}

/// Claude runs nebula's own hooks as `<shell> -c` children too, and wraps
/// its session-long helpers (`git fsmonitor--daemon`) in a stdin watcher.
fn is_background_command(args: &str) -> bool {
    is_shell_command(args.split_whitespace())
        && !crate::hooks::installer::is_nebula_hook_command(args)
        && !args.contains("watcher=$!; (read -r _ <&3; kill 0)")
}

/// `argv` is a POSIX-ish shell running a command string: `zsh -c …`,
/// `bash -lc …`.
fn is_shell_command<'a>(mut argv: impl Iterator<Item = &'a str>) -> bool {
    let shell = argv
        .next()
        .and_then(|arg0| arg0.rsplit('/').next())
        .unwrap_or_default()
        .trim_start_matches('-');
    matches!(shell, "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish")
        && argv.next().is_some_and(|flag| {
            flag.starts_with('-') && !flag.starts_with("--") && flag.contains('c')
        })
}

fn user_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())
}

/// Why a create was refused when the agent CLI isn't installed. One line —
/// the TUI shows it in the footer flash, which truncates. Unlike git (which
/// the daemon runs with its own inherited PATH), agent CLIs are spawned
/// through the user's login shell, so a fresh install is picked up on the
/// next try with no daemon restart.
fn cli_missing_message(kind: AgentKind) -> String {
    format!(
        "{} was not found on your PATH — install it, then try again.",
        kind.cli_program()
    )
}

/// Wrap `program args…` in a login + interactive shell (`$SHELL -l -i -c
/// 'exec …'`) so the child gets the user's real environment — ~/.zprofile
/// and ~/.zshrc on zsh — rather than the daemon's. `exec` keeps the child
/// as the PTY's direct process (exit codes and signals pass through).
fn login_shell_wrap(shell: &str, program: &str, args: &[String]) -> (String, Vec<String>) {
    let mut cmdline = String::from("exec");
    for part in std::iter::once(program).chain(args.iter().map(String::as_str)) {
        cmdline.push_str(" '");
        cmdline.push_str(&part.replace('\'', "'\\''"));
        cmdline.push('\'');
    }
    (
        shell.to_string(),
        vec!["-l".into(), "-i".into(), "-c".into(), cmdline],
    )
}

/// Env vars that must never leak into plain terminals (and are re-set
/// explicitly for agent PTYs). The Code Mode switch is inherited from
/// whichever session auto-started the daemon, so nebula sets it only for
/// `--no-code-mode` agents. The vault bootstrap vars go too, always.
pub fn scrubbed_env_names() -> Vec<String> {
    let mut names = vec![
        "NEBULA_AGENT_ID".into(),
        "NEBULA_API_URL".into(),
        "NEBULA_API_TOKEN".into(),
        "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE".into(),
        "OSC7577_TOKEN".into(),
    ];
    names.extend(crate::secrets::bootstrap_env_names());
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(id: &str, status: AgentStatus, project: Option<&str>) -> WakeEdge {
        WakeEdge {
            id: AgentId(id.into()),
            name: id.into(),
            status,
            project: project.map(str::to_owned),
            host: None,
            changed_at: 0,
            generation: 0,
        }
    }

    #[test]
    fn wake_commands_name_the_child_project_when_it_differs_from_the_parent() {
        let read = wake_line(&[edge("c1", AgentStatus::Finished, Some("other proj"))]);
        assert!(
            read.ends_with(r#"— nebula agent read c1 --project "other proj""#),
            "{read}"
        );
        let many: Vec<_> = (0..40)
            .map(|i| WakeEdge {
                name: "x".repeat(60),
                ..edge(&format!("c{i}"), AgentStatus::Finished, Some("other"))
            })
            .collect();
        let list = wake_line(&many);
        assert!(
            list.ends_with("— nebula agent list --project other --active"),
            "{list}"
        );
        let mut mixed = many;
        mixed[0].project = None;
        let list = wake_line(&mixed);
        assert!(
            list.ends_with("— nebula agent list --all --active"),
            "{list}"
        );
    }

    #[test]
    fn a_child_with_several_edges_in_one_window_is_one_worker_with_its_latest_status() {
        let one = wake_line(&[
            edge("a", AgentStatus::NeedsFeedback, None),
            edge("a", AgentStatus::Finished, None),
        ]);
        assert_eq!(one, r#"[nebula] worker "a" finished — nebula agent read a"#);
        let two = wake_line(&[
            edge("a", AgentStatus::NeedsFeedback, None),
            edge("b", AgentStatus::Terminated, None),
            edge("a", AgentStatus::Finished, None),
        ]);
        assert_eq!(
            two,
            r#"[nebula] 2 workers settled: "a" finished, "b" terminated — nebula agent read a"#
        );
    }

    #[test]
    fn wake_with_an_oversized_project_still_has_a_usable_command() {
        let project = "p".repeat(1000);
        let line = wake_line(&[edge("child", AgentStatus::Finished, Some(&project))]);
        assert!(line.len() <= 999);
        assert!(line.ends_with("nebula agent list --all --active"));
    }

    #[test]
    fn wake_summaries_fit_one_pty_line_and_count_omitted_children() {
        let edges: Vec<_> = (0..20)
            .map(|i| WakeEdge {
                id: AgentId(format!("child-{i}")),
                name: format!("w{i}\n\r\x1b{}", "🌙".repeat(60)),
                status: AgentStatus::Finished,
                project: None,
                host: None,
                changed_at: 0,
                generation: 0,
            })
            .collect();
        let line = wake_line(&edges);
        assert!(line.len() < 1000, "{} bytes", line.len());
        assert!(!line.chars().any(char::is_control));
        assert!(line.contains("w2🌙"));
        assert!(
            line.ends_with("… +17 more — nebula agent list --active"),
            "{line}"
        );
        let single = wake_line(&[WakeEdge {
            id: AgentId("only".into()),
            name: "🌙".repeat(1000),
            status: AgentStatus::NeedsFeedback,
            project: None,
            host: None,
            changed_at: 0,
            generation: 0,
        }]);
        assert!(single.len() < 1000);
        assert!(single.ends_with("…\" needs_feedback — nebula agent read only"));
    }

    #[test]
    fn spawn_command_per_kind_resume_shapes() {
        // Fresh sessions: CLI plus its skip-permissions flag.
        assert_eq!(
            agent_spawn_command(AgentKind::Claude, None, None, None, None, None),
            (
                "claude".into(),
                vec!["--dangerously-skip-permissions".to_string()],
                false
            )
        );
        // An initial prompt rides as the positional arg on a fresh spawn —
        // and is dropped on a resume, which continues the old conversation.
        assert_eq!(
            agent_spawn_command(
                AgentKind::Claude,
                None,
                None,
                None,
                None,
                Some("do the task")
            ),
            (
                "claude".into(),
                vec![
                    "--dangerously-skip-permissions".to_string(),
                    "do the task".to_string()
                ],
                false
            )
        );
        let (_, resumed_args, resumed) = agent_spawn_command(
            AgentKind::Claude,
            Some("sid"),
            None,
            None,
            None,
            Some("do it"),
        );
        assert!(resumed);
        assert!(
            !resumed_args.contains(&"do it".to_string()),
            "resume must not re-submit the prompt: {resumed_args:?}"
        );
        // Codex runs its turns in its own process, not the shared app-server,
        // so hooks carry this session's env and the reaper sees its commands.
        for sid in [None, Some("sid-2")] {
            let (_, codex_args, _) =
                agent_spawn_command(AgentKind::Codex, sid, None, None, None, None);
            assert!(
                codex_args.contains(&"--no-daemon".to_string()),
                "codex must spawn without the shared app-server: {codex_args:?}"
            );
        }
        // Codex/cursor run in skip-permissions mode too.
        assert_eq!(
            agent_spawn_command(AgentKind::Codex, None, None, None, None, None),
            (
                "codex".into(),
                vec![
                    "--yolo".to_string(),
                    "--no-daemon".to_string(),
                    "-c".to_string(),
                    "check_for_update_on_startup=false".to_string()
                ],
                false
            )
        );
        // Cursor's agent CLI is `cursor-agent`, not `cursor` (the editor).
        assert_eq!(
            agent_spawn_command(AgentKind::Cursor, None, None, None, None, None),
            ("cursor-agent".into(), vec!["--force".to_string()], false)
        );
        // Pi has no permission prompts, so no skip flag either.
        assert_eq!(
            agent_spawn_command(AgentKind::Pi, None, None, None, None, None),
            ("pi".into(), vec![], false)
        );
        // Claude resumes with a flag; codex with a subcommand (order matters).
        assert_eq!(
            agent_spawn_command(AgentKind::Claude, Some("sid-1"), None, None, None, None),
            (
                "claude".into(),
                vec![
                    "--resume".to_string(),
                    "sid-1".to_string(),
                    "--dangerously-skip-permissions".to_string()
                ],
                true
            )
        );
        // Skip-permissions flags trail the resume args.
        assert_eq!(
            agent_spawn_command(AgentKind::Codex, Some("sid-2"), None, None, None, None),
            (
                "codex".into(),
                vec![
                    "resume".to_string(),
                    "sid-2".to_string(),
                    "--yolo".to_string(),
                    "--no-daemon".to_string(),
                    "-c".to_string(),
                    "check_for_update_on_startup=false".to_string()
                ],
                true
            )
        );
        assert_eq!(
            agent_spawn_command(AgentKind::Cursor, Some("sid-3"), None, None, None, None),
            (
                "cursor-agent".into(),
                vec![
                    "--resume".to_string(),
                    "sid-3".to_string(),
                    "--force".to_string()
                ],
                true
            )
        );
        // Pi resumes with `--session <id>` (its `--resume` is an
        // interactive picker, not an id flag).
        assert_eq!(
            agent_spawn_command(AgentKind::Pi, Some("sid-4"), None, None, None, None),
            (
                "pi".into(),
                vec!["--session".to_string(), "sid-4".to_string()],
                true
            )
        );
        // Override wins for both kinds and never gets resume args.
        assert_eq!(
            agent_spawn_command(
                AgentKind::Claude,
                Some("sid"),
                None,
                None,
                Some("/bin/sh -i"),
                None
            ),
            ("/bin/sh".into(), vec!["-i".to_string()], false)
        );
        assert_eq!(
            agent_spawn_command(
                AgentKind::Codex,
                Some("sid"),
                None,
                None,
                Some("/bin/sh"),
                None
            ),
            ("/bin/sh".into(), vec![], false)
        );
    }

    #[test]
    fn spawn_command_antigravity_pins_a_model_and_keeps_the_prompt_interactive() {
        assert_eq!(
            agent_spawn_command(
                AgentKind::Antigravity,
                None,
                None,
                None,
                None,
                Some("do it")
            ),
            (
                "agy".into(),
                vec![
                    "--dangerously-skip-permissions".to_string(),
                    "--model".to_string(),
                    "gemini-4-neon-medium".to_string(),
                    "-i".to_string(),
                    "do it".to_string()
                ],
                false
            )
        );
        assert_eq!(
            agent_spawn_command(
                AgentKind::Antigravity,
                Some("conv-1"),
                Some("claude-opus-5-5-high"),
                None,
                None,
                Some("do it")
            ),
            (
                "agy".into(),
                vec![
                    "--conversation".to_string(),
                    "conv-1".to_string(),
                    "--dangerously-skip-permissions".to_string(),
                    "--model".to_string(),
                    "claude-opus-5-5-high".to_string()
                ],
                true
            )
        );
    }

    #[test]
    fn spawn_command_model_and_effort_flags() {
        // Claude gets --model/--effort; either alone works.
        assert_eq!(
            agent_spawn_command(
                AgentKind::Claude,
                None,
                Some("opus"),
                Some("high"),
                None,
                None
            ),
            (
                "claude".into(),
                vec![
                    "--dangerously-skip-permissions".to_string(),
                    "--model".to_string(),
                    "opus".to_string(),
                    "--effort".to_string(),
                    "high".to_string()
                ],
                false
            )
        );
        assert_eq!(
            agent_spawn_command(AgentKind::Claude, None, None, Some("max"), None, None),
            (
                "claude".into(),
                vec![
                    "--dangerously-skip-permissions".to_string(),
                    "--effort".to_string(),
                    "max".to_string()
                ],
                false
            )
        );
        // Codex takes --model plus a config override for effort, after --yolo.
        assert_eq!(
            agent_spawn_command(
                AgentKind::Codex,
                None,
                Some("gpt-5.5"),
                Some("high"),
                None,
                None
            ),
            (
                "codex".into(),
                vec![
                    "--yolo".to_string(),
                    "--no-daemon".to_string(),
                    "-c".to_string(),
                    "check_for_update_on_startup=false".to_string(),
                    "--model".to_string(),
                    "gpt-5.5".to_string(),
                    "-c".to_string(),
                    "model_reasoning_effort=high".to_string()
                ],
                false
            )
        );
        // Resume keeps the model/effort flags (a fallback fresh spawn needs
        // them, and the CLIs accept them alongside resume).
        assert_eq!(
            agent_spawn_command(
                AgentKind::Claude,
                Some("sid"),
                Some("sonnet"),
                None,
                None,
                None
            ),
            (
                "claude".into(),
                vec![
                    "--resume".to_string(),
                    "sid".to_string(),
                    "--dangerously-skip-permissions".to_string(),
                    "--model".to_string(),
                    "sonnet".to_string()
                ],
                true
            )
        );
        // Cursor has no model/effort knobs — choices are ignored.
        assert_eq!(
            agent_spawn_command(AgentKind::Cursor, None, Some("m"), Some("e"), None, None),
            ("cursor-agent".into(), vec!["--force".to_string()], false)
        );
        // Pi's effort rides its --thinking flag.
        assert_eq!(
            agent_spawn_command(
                AgentKind::Pi,
                None,
                Some("gpt-5.5"),
                Some("high"),
                None,
                None
            ),
            (
                "pi".into(),
                vec![
                    "--model".to_string(),
                    "gpt-5.5".to_string(),
                    "--thinking".to_string(),
                    "high".to_string()
                ],
                false
            )
        );
        // Override still wins over everything.
        assert_eq!(
            agent_spawn_command(
                AgentKind::Claude,
                None,
                Some("opus"),
                None,
                Some("/bin/sh"),
                None
            ),
            ("/bin/sh".into(), vec![], false)
        );
    }

    #[test]
    fn login_shell_wrap_quotes_and_execs() {
        let (program, args) = login_shell_wrap(
            "/bin/zsh",
            "claude",
            &["--resume".to_string(), "sid-1".to_string()],
        );
        assert_eq!(program, "/bin/zsh");
        assert_eq!(
            args,
            vec!["-l", "-i", "-c", "exec 'claude' '--resume' 'sid-1'"]
        );
        // Single quotes in an arg survive the wrapping.
        let (_, args) = login_shell_wrap("/bin/zsh", "echo", &["it's".to_string()]);
        assert_eq!(args[3], r"exec 'echo' 'it'\''s'");
    }

    fn test_daemon() -> Arc<Daemon> {
        test_daemon_with(DaemonOverrides::default())
    }

    fn test_daemon_stopping(stop_deadline: Duration) -> Arc<Daemon> {
        test_daemon_with(DaemonOverrides {
            stop_deadline,
            ..DaemonOverrides::default()
        })
    }

    fn test_daemon_with(overrides: DaemonOverrides) -> Arc<Daemon> {
        Daemon::with_overrides(
            Arc::new(Store::open_in_memory().unwrap()),
            HookEnv {
                port: 0,
                token: String::new(),
            },
            overrides,
        )
    }

    fn seed_projects(daemon: &Daemon, names: &[&str]) {
        for (i, name) in names.iter().enumerate() {
            daemon
                .store
                .insert_project(&Project {
                    workspace_id: Default::default(),
                    id: ProjectId((*name).into()),
                    name: (*name).into(),
                    repo_path: format!("/tmp/{name}").into(),
                    sort_order: i as i64,
                    divider_after: false,
                    divider_label: None,
                    divider_before: false,
                    divider_before_label: None,
                    host: None,
                })
                .unwrap();
        }
    }

    /// (name, divider_after, divider_label) in display order.
    fn layout(daemon: &Daemon) -> Vec<(String, bool, Option<String>)> {
        let (projects, _, _, _) = daemon.store.load_tree().unwrap();
        projects
            .into_iter()
            .map(|p| (p.name, p.divider_after, p.divider_label))
            .collect()
    }

    /// The leading divider: `Some(label)` when the list has one. Also
    /// asserts the invariant that only the first project ever carries it.
    fn leading(daemon: &Daemon) -> Option<Option<String>> {
        let (projects, _, _, _) = daemon.store.load_tree().unwrap();
        for p in projects.iter().skip(1) {
            assert!(
                !p.divider_before,
                "leading divider drifted off the first project"
            );
        }
        let first = projects.first()?;
        first
            .divider_before
            .then(|| first.divider_before_label.clone())
    }

    fn names(daemon: &Daemon) -> Vec<String> {
        layout(daemon).into_iter().map(|(n, _, _)| n).collect()
    }

    #[test]
    fn move_project_reorders_and_normalizes_sort_orders() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["a", "b", "c", "d"]);

        daemon.move_project(&ProjectId("d".into()), -2).unwrap();
        assert_eq!(names(&daemon), ["a", "d", "b", "c"]);
        let (projects, _, _, _) = daemon.store.load_tree().unwrap();
        assert_eq!(
            projects.iter().map(|p| p.sort_order).collect::<Vec<_>>(),
            [0, 1, 2, 3]
        );

        // Edge moves clamp to no-ops.
        daemon.move_project(&ProjectId("a".into()), -1).unwrap();
        daemon.move_project(&ProjectId("c".into()), 5).unwrap();
        assert_eq!(names(&daemon), ["a", "d", "b", "c"]);
    }

    #[test]
    fn moves_step_one_visual_row_so_projects_park_beside_dividers() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["a", "b", "c", "d"]);
        // Groups: [a b] [c d], labeled "work".
        daemon
            .set_project_divider(&ProjectId("b".into()), false, true, Some("work".into()))
            .unwrap();

        // First press: c crosses the divider into the first group without
        // swapping past b — the divider (and its label) keeps marking the
        // same gap, now below c.
        daemon.move_project(&ProjectId("c".into()), -1).unwrap();
        assert_eq!(
            layout(&daemon),
            [
                ("a".to_string(), false, None),
                ("b".to_string(), false, None),
                ("c".to_string(), true, Some("work".to_string())),
                ("d".to_string(), false, None),
            ]
        );

        // Second press: c swaps with b like any project-to-project move.
        daemon.move_project(&ProjectId("c".into()), -1).unwrap();
        assert_eq!(
            layout(&daemon),
            [
                ("a".to_string(), false, None),
                ("c".to_string(), false, None),
                ("b".to_string(), true, Some("work".to_string())),
                ("d".to_string(), false, None),
            ]
        );

        // Moving down retraces the same two steps back to the start.
        daemon.move_project(&ProjectId("c".into()), 1).unwrap();
        daemon.move_project(&ProjectId("c".into()), 1).unwrap();
        assert_eq!(
            layout(&daemon),
            [
                ("a".to_string(), false, None),
                ("b".to_string(), true, Some("work".to_string())),
                ("c".to_string(), false, None),
                ("d".to_string(), false, None),
            ]
        );
    }

    #[test]
    fn top_project_crossing_its_divider_leaves_it_leading() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["a", "b"]);
        daemon
            .set_project_divider(&ProjectId("a".into()), false, true, Some("work".into()))
            .unwrap();

        // a steps below its own divider, which stays put above the whole
        // list — the leading divider, label intact.
        daemon.move_project(&ProjectId("a".into()), 1).unwrap();
        assert_eq!(names(&daemon), ["a", "b"]);
        assert_eq!(leading(&daemon), Some(Some("work".to_string())));
        assert!(layout(&daemon).iter().all(|(_, divider, _)| !divider));

        // The next press swaps a past b like any project move; the leading
        // divider stays on top, now owned by b.
        daemon.move_project(&ProjectId("a".into()), 1).unwrap();
        assert_eq!(names(&daemon), ["b", "a"]);
        assert_eq!(leading(&daemon), Some(Some("work".to_string())));

        // Moving a back up retraces both steps.
        daemon.move_project(&ProjectId("a".into()), -1).unwrap();
        assert_eq!(names(&daemon), ["a", "b"]);
        assert_eq!(leading(&daemon), Some(Some("work".to_string())));
        daemon.move_project(&ProjectId("a".into()), -1).unwrap();
        assert_eq!(leading(&daemon), None);
        assert_eq!(
            layout(&daemon)[0],
            ("a".to_string(), true, Some("work".to_string()))
        );
    }

    #[test]
    fn move_divider_hops_above_the_first_project_and_back() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["a", "b"]);
        daemon
            .set_project_divider(&ProjectId("a".into()), false, true, Some("work".into()))
            .unwrap();

        // Up from under a: the divider crosses onto the top slot.
        daemon
            .move_divider(&ProjectId("a".into()), false, -1)
            .unwrap();
        assert_eq!(leading(&daemon), Some(Some("work".to_string())));
        assert!(layout(&daemon).iter().all(|(_, divider, _)| !divider));

        // Up again clamps — it is already above everything.
        daemon
            .move_divider(&ProjectId("a".into()), true, -1)
            .unwrap();
        assert_eq!(leading(&daemon), Some(Some("work".to_string())));

        // Down: back under a.
        daemon
            .move_divider(&ProjectId("a".into()), true, 1)
            .unwrap();
        assert_eq!(leading(&daemon), None);
        assert_eq!(
            layout(&daemon)[0],
            ("a".to_string(), true, Some("work".to_string()))
        );
    }

    #[test]
    fn leading_divider_blocks_on_a_stacked_gap() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["a", "b"]);
        daemon
            .set_project_divider(&ProjectId("a".into()), true, true, Some("top".into()))
            .unwrap();
        daemon
            .set_project_divider(&ProjectId("a".into()), false, true, Some("mid".into()))
            .unwrap();

        // Neither divider can move onto the other's gap.
        daemon
            .move_divider(&ProjectId("a".into()), true, 1)
            .unwrap();
        daemon
            .move_divider(&ProjectId("a".into()), false, -1)
            .unwrap();
        assert_eq!(leading(&daemon), Some(Some("top".to_string())));
        assert_eq!(
            layout(&daemon)[0],
            ("a".to_string(), true, Some("mid".to_string()))
        );

        // And the project pinched between them can't move either — that
        // would stack the dividers into one gap.
        daemon.move_project(&ProjectId("a".into()), 1).unwrap();
        daemon.move_project(&ProjectId("a".into()), -1).unwrap();
        assert_eq!(names(&daemon), ["a", "b"]);
        assert_eq!(leading(&daemon), Some(Some("top".to_string())));
    }

    #[test]
    fn removing_the_top_project_hands_the_leading_divider_down() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["a", "b"]);
        daemon
            .set_project_divider(&ProjectId("a".into()), true, true, Some("work".into()))
            .unwrap();

        daemon.remove_project(&ProjectId("a".into())).unwrap();
        assert_eq!(names(&daemon), ["b"]);
        assert_eq!(leading(&daemon), Some(Some("work".to_string())));
    }

    #[test]
    fn move_divider_steps_between_projects_and_keeps_its_label() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["a", "b", "c"]);
        daemon
            .set_project_divider(&ProjectId("a".into()), false, true, Some("work".into()))
            .unwrap();

        // Down: the divider hops from under a to under b, label intact.
        daemon
            .move_divider(&ProjectId("a".into()), false, 1)
            .unwrap();
        assert_eq!(
            layout(&daemon),
            [
                ("a".to_string(), false, None),
                ("b".to_string(), true, Some("work".to_string())),
                ("c".to_string(), false, None),
            ]
        );

        // Back up under a (the top hop has its own test).
        daemon
            .move_divider(&ProjectId("b".into()), false, -1)
            .unwrap();
        assert_eq!(
            layout(&daemon)[0],
            ("a".to_string(), true, Some("work".to_string()))
        );

        // Down past the last project clamps.
        daemon
            .move_divider(&ProjectId("a".into()), false, 1)
            .unwrap();
        daemon
            .move_divider(&ProjectId("b".into()), false, 1)
            .unwrap();
        daemon
            .move_divider(&ProjectId("c".into()), false, 1)
            .unwrap();
        assert_eq!(
            layout(&daemon)[2],
            ("c".to_string(), true, Some("work".to_string()))
        );
    }

    #[test]
    fn move_divider_blocks_on_a_neighboring_divider() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["a", "b"]);
        daemon
            .set_project_divider(&ProjectId("a".into()), false, true, Some("one".into()))
            .unwrap();
        daemon
            .set_project_divider(&ProjectId("b".into()), false, true, Some("two".into()))
            .unwrap();

        // Neither divider can move onto the other's gap.
        daemon
            .move_divider(&ProjectId("a".into()), false, 1)
            .unwrap();
        daemon
            .move_divider(&ProjectId("b".into()), false, -1)
            .unwrap();
        assert_eq!(
            layout(&daemon),
            [
                ("a".to_string(), true, Some("one".to_string())),
                ("b".to_string(), true, Some("two".to_string())),
            ]
        );
    }

    #[test]
    fn relabeling_keeps_divider_and_removal_drops_label() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["a", "b"]);
        daemon
            .set_project_divider(&ProjectId("a".into()), false, true, Some("work".into()))
            .unwrap();

        daemon
            .set_project_divider(&ProjectId("a".into()), false, true, Some("play".into()))
            .unwrap();
        assert_eq!(layout(&daemon)[0].2.as_deref(), Some("play"));
        daemon
            .set_project_divider(&ProjectId("a".into()), false, false, Some("ignored".into()))
            .unwrap();
        assert!(layout(&daemon)
            .iter()
            .all(|(_, divider, label)| !divider && label.is_none()));
    }

    fn seed_worktree(daemon: &Daemon, project: &str, id: &str, path: &str, is_main: bool) {
        daemon
            .store
            .insert_worktree(&Worktree {
                id: WorktreeId(id.into()),
                project_id: ProjectId(project.into()),
                path: path.into(),
                branch: id.into(),
                is_main,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            })
            .unwrap();
    }

    #[test]
    fn archiving_a_session_runs_its_stops_and_ends_what_holds_its_own_checkout() {
        let data = tempfile::tempdir().unwrap();
        let daemon = test_daemon_with(DaemonOverrides {
            resume_data_dir: data.path().to_path_buf(),
            ..DaemonOverrides::default()
        });
        let checkout = tempfile::tempdir().unwrap();
        let checkout_path = checkout.path().canonicalize().unwrap();
        seed_projects(&daemon, &["p"]);
        seed_worktree(&daemon, "p", "w1", checkout_path.to_str().unwrap(), false);
        seed_agent(&daemon, "a1", "w1", None);
        daemon
            .stops
            .add_stop(
                "a1",
                "marker",
                "touch stopped",
                checkout_path.to_str().unwrap(),
            )
            .unwrap();
        // The holder must start a full second after the session, the
        // resolution of ps's start times.
        std::thread::sleep(Duration::from_millis(2100));
        let held = checkout_path.join("held.txt");
        std::fs::write(&held, "x").unwrap();
        let mut holder = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::fs::File::open(held).unwrap())
            .spawn()
            .unwrap();

        daemon.archive_agent(&AgentId("a1".into())).unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let ended = loop {
            if let Some(status) = holder.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "the holder outlived the archive");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(std::os::unix::process::ExitStatusExt::signal(&ended).is_some());
        assert!(checkout_path.join("stopped").exists());
    }

    fn seed_agent(daemon: &Daemon, id: &str, worktree: &str, session_id: Option<&str>) {
        daemon
            .store
            .insert_agent(&Agent {
                id: AgentId(id.into()),
                worktree_id: WorktreeId(worktree.into()),
                name: id.into(),
                status: AgentStatus::Running,
                archived: false,
                archived_at: 0,
                pinned: false,
                kind: AgentKind::Claude,
                model: None,
                effort: None,
                session_id: session_id.map(str::to_string),
                sort_order: 0,
                status_changed_at: 0,
                alive: false,
                branch: None,
                spawned_by: None,
                writer: false,
                card_id: None,
                role: None,
                dispatch_id: None,
                program_msg: None,
                code_mode_off: false,
            })
            .unwrap();
    }

    fn seed_terminal(daemon: &Daemon, id: &str, worktree: &str) {
        daemon
            .store
            .insert_terminal(&TerminalTab {
                id: TerminalId(id.into()),
                worktree_id: WorktreeId(worktree.into()),
                name: id.into(),
                sort_order: 0,
                alive: false,
                branch: None,
                busy: false,
                status: None,
                status_changed_at: 0,
                program_msg: None,
            })
            .unwrap();
    }

    fn terminal_worktree(daemon: &Daemon, id: &str) -> String {
        daemon
            .store
            .get_terminal(&TerminalId(id.into()))
            .unwrap()
            .unwrap()
            .worktree_id
            .to_string()
    }

    fn agent_worktree(daemon: &Daemon, id: &str) -> String {
        daemon
            .store
            .get_agent(&AgentId(id.into()))
            .unwrap()
            .unwrap()
            .worktree_id
            .to_string()
    }

    #[test]
    fn move_agent_rehomes_row_and_broadcasts() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["p"]);
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let feat = tmp.path().join("feat");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "root"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        git_in(
            &repo,
            &["worktree", "add", "-b", "feat", feat.to_str().unwrap()],
        );
        seed_worktree(&daemon, "p", "root", repo.to_str().unwrap(), true);
        seed_worktree(&daemon, "p", "feat", feat.to_str().unwrap(), false);
        seed_agent(&daemon, "a1", "root", None);
        let mut rx = daemon.events.subscribe();

        daemon
            .move_agent(&AgentId("a1".into()), &WorktreeId("feat".into()))
            .unwrap();
        assert_eq!(agent_worktree(&daemon, "a1"), "feat");
        match rx.try_recv().unwrap() {
            ServerEvent::EntityUpserted {
                entity: Entity::Agent(a),
            } => assert_eq!(a.worktree_id.to_string(), "feat"),
            other => panic!("expected agent upsert, got {other:?}"),
        }

        // Moving to the worktree it already lives in is a silent no-op.
        daemon
            .move_agent(&AgentId("a1".into()), &WorktreeId("feat".into()))
            .unwrap();
        assert!(rx.try_recv().is_err(), "no broadcast for a no-op move");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_move_waits_for_the_agent_lifecycle_before_stopping_its_session() {
        let daemon = test_daemon_with(DaemonOverrides {
            agent_cmd: Some("sleep 60".into()),
            ..DaemonOverrides::default()
        });
        seed_projects(&daemon, &["p"]);
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let feat = tmp.path().join("feat");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "root"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        git_in(
            &repo,
            &["worktree", "add", "-b", "feat", feat.to_str().unwrap()],
        );
        seed_worktree(&daemon, "p", "root", repo.to_str().unwrap(), true);
        seed_worktree(&daemon, "p", "feat", feat.to_str().unwrap(), false);
        let id = AgentId("a1".into());
        seed_agent(&daemon, id.as_str(), "root", None);
        let sref = SessionRef::Agent(id.clone());
        spawn_live(&daemon, sref.clone(), &repo, "exec sleep 60");
        let original = daemon.session(&sref).unwrap();
        let (mover, stopped_while_held) = {
            let lock = daemon.lifecycle_lock(&id);
            let _held = lock.lock().unwrap();
            let (daemon, id) = (daemon.clone(), id.clone());
            let mover = tokio::task::spawn_blocking(move || {
                daemon.move_agent(&id, &WorktreeId("feat".into()))
            });
            std::thread::sleep(Duration::from_millis(300));
            (mover, original.was_killed())
        };
        mover.await.unwrap().unwrap();
        original.kill();
        daemon.kill_session(&sref);
        assert!(
            !stopped_while_held,
            "move stopped the session while another lifecycle change held it"
        );
        assert_eq!(agent_worktree(&daemon, "a1"), "feat");
    }

    fn seed_pending_agent(daemon: &Daemon, id: &str, worktree: &str) {
        daemon
            .store
            .insert_agent_for_spawn(
                &Agent {
                    id: AgentId(id.into()),
                    worktree_id: WorktreeId(worktree.into()),
                    name: format!("{id}-default"),
                    status: AgentStatus::Fresh,
                    archived: false,
                    archived_at: 0,
                    pinned: false,
                    kind: AgentKind::Claude,
                    model: None,
                    effort: None,
                    session_id: None,
                    sort_order: 0,
                    status_changed_at: 0,
                    alive: false,
                    branch: None,
                    spawned_by: None,
                    writer: false,
                    card_id: None,
                    role: None,
                    dispatch_id: None,
                    program_msg: None,
                    code_mode_off: false,
                },
                true,
                None,
            )
            .unwrap();
    }

    #[test]
    fn auto_rename_applies_once_and_defers_to_user_titles() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["p"]);
        seed_worktree(&daemon, "p", "root", "/nebula-test/p", true);
        seed_pending_agent(&daemon, "a1", "root");
        let mut rx = daemon.events.subscribe();

        // First agent attempt lands, sanitized, and is broadcast.
        daemon
            .auto_rename_agent(&AgentId("a1".into()), "  Fix   Login\tRedirect  ")
            .unwrap();
        match rx.try_recv().unwrap() {
            ServerEvent::EntityUpserted {
                entity: Entity::Agent(a),
            } => assert_eq!(a.name, "Fix Login Redirect"),
            other => panic!("expected agent upsert, got {other:?}"),
        }

        // A second attempt is declined with a settled, informative error.
        let err = daemon
            .auto_rename_agent(&AgentId("a1".into()), "Another Title")
            .unwrap_err();
        assert!(err.to_string().contains("already has a title"), "{err}");
        assert_eq!(
            daemon
                .store
                .get_agent(&AgentId("a1".into()))
                .unwrap()
                .unwrap()
                .name,
            "Fix Login Redirect"
        );

        // A user rename beats a pending auto-title: the CLI's later attempt
        // must not clobber it.
        seed_pending_agent(&daemon, "a2", "root");
        daemon
            .rename_agent(&AgentId("a2".into()), "my session")
            .unwrap();
        let err = daemon
            .auto_rename_agent(&AgentId("a2".into()), "Model Title")
            .unwrap_err();
        assert!(err.to_string().contains("already has a title"), "{err}");

        // Garbage titles are rejected outright.
        assert!(daemon
            .auto_rename_agent(&AgentId("a1".into()), " \u{7}\n ")
            .is_err());
        // Unknown agents report cleanly.
        let err = daemon
            .auto_rename_agent(&AgentId("ghost".into()), "Some Title")
            .unwrap_err();
        assert!(err.to_string().contains("agent not found"), "{err}");
    }

    #[test]
    fn sanitize_title_collapses_and_caps() {
        assert_eq!(
            sanitize_title(" Fix   Login\u{7}Redirect \n"),
            "Fix Login Redirect"
        );
        assert_eq!(sanitize_title("\u{1b}[31m"), "[31m");
        assert_eq!(sanitize_title("   "), "");
        let long = "word ".repeat(30);
        assert!(sanitize_title(&long).chars().count() <= 60);
        assert!(!sanitize_title(&long).ends_with(' '));
    }

    #[test]
    fn move_agent_rejects_cross_project_targets() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["p", "q"]);
        seed_worktree(&daemon, "p", "p-root", "/nebula-test/p", true);
        seed_worktree(&daemon, "q", "q-root", "/nebula-test/q", true);
        seed_agent(&daemon, "a1", "p-root", None);

        let err = daemon
            .move_agent(&AgentId("a1".into()), &WorktreeId("q-root".into()))
            .unwrap_err();
        assert!(err.to_string().contains("different project"));
        assert_eq!(agent_worktree(&daemon, "a1"), "p-root");
    }

    #[test]
    fn terminal_follows_its_shell_cwd_between_checkouts() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["p", "q"]);
        seed_worktree(&daemon, "p", "root", "/nebula-test/p", true);
        seed_worktree(&daemon, "p", "feat", "/nebula-test/p/.wt/feat", false);
        seed_worktree(&daemon, "q", "q-root", "/nebula-test/q", true);
        seed_terminal(&daemon, "t1", "root");
        let t1 = TerminalId("t1".into());

        // A subdirectory of the root checkout is home already.
        daemon
            .reparent_terminal_to_cwd(&t1, Path::new("/nebula-test/p/src"))
            .unwrap();
        assert_eq!(terminal_worktree(&daemon, "t1"), "root");
        // `cd` into the nested worktree moves the tab under it (deepest
        // match wins over the root prefix).
        daemon
            .reparent_terminal_to_cwd(&t1, Path::new("/nebula-test/p/.wt/feat/src"))
            .unwrap();
        assert_eq!(terminal_worktree(&daemon, "t1"), "feat");
        // …and `cd` back moves it home again.
        daemon
            .reparent_terminal_to_cwd(&t1, Path::new("/nebula-test/p"))
            .unwrap();
        assert_eq!(terminal_worktree(&daemon, "t1"), "root");
        // Outside every checkout, and inside another project, the row
        // stays put.
        daemon
            .reparent_terminal_to_cwd(&t1, Path::new("/elsewhere"))
            .unwrap();
        daemon
            .reparent_terminal_to_cwd(&t1, Path::new("/nebula-test/q/src"))
            .unwrap();
        assert_eq!(terminal_worktree(&daemon, "t1"), "root");
    }

    #[test]
    fn process_cwd_reads_our_own_working_directory() {
        let me = std::process::id();
        let cwd = process_cwd(me).expect("own cwd is readable");
        assert_eq!(
            canonical_or_raw(&cwd),
            canonical_or_raw(&std::env::current_dir().unwrap())
        );
        // A pid nobody owns reads as nothing rather than garbage.
        assert!(process_cwd(u32::MAX - 1).is_none());
    }

    #[test]
    fn reparent_by_cwd_picks_deepest_matching_worktree() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["p"]);
        // Nested layout: the linked checkout lives under the repo root, so
        // both paths are prefixes of a cwd inside it — deepest must win.
        seed_worktree(&daemon, "p", "root", "/nebula-test/p", true);
        seed_worktree(&daemon, "p", "feat", "/nebula-test/p/.wt/feat", false);
        seed_agent(&daemon, "a1", "root", None);

        // cwd inside the root checkout (but outside the nested worktree)
        // keeps the agent where it is.
        daemon.reparent_agent_by_cwd(&AgentId("a1".into()), "/nebula-test/p/src", None, false);
        assert_eq!(agent_worktree(&daemon, "a1"), "root");

        // cwd inside the nested worktree re-homes it there.
        daemon.reparent_agent_by_cwd(
            &AgentId("a1".into()),
            "/nebula-test/p/.wt/feat/src",
            None,
            false,
        );
        assert_eq!(agent_worktree(&daemon, "a1"), "feat");

        // cwd outside every worktree is ignored.
        daemon.reparent_agent_by_cwd(&AgentId("a1".into()), "/elsewhere", None, false);
        assert_eq!(agent_worktree(&daemon, "a1"), "feat");
    }

    /// Regression: a session that creates a worktree and steps into it
    /// reports the new cwd *before* the sync has adopted a row for it (the
    /// `Stop` hook fires long before the next 2s sync tick). The cwd must be
    /// remembered and replayed on adoption, or the row sits under the old
    /// checkout until the user's next prompt.
    #[tokio::test]
    async fn worktree_sync_replays_a_cwd_reported_before_adoption() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);

        let daemon = test_daemon();
        let project = Project {
            workspace_id: Default::default(),
            id: ProjectId("p".into()),
            name: "p".into(),
            repo_path: repo.clone(),
            sort_order: 0,
            divider_after: false,
            divider_label: None,
            divider_before: false,
            divider_before_label: None,
            host: None,
        };
        daemon.store.insert_project(&project).unwrap();
        seed_worktree(&daemon, "p", "root", &repo.to_string_lossy(), true);
        seed_agent(&daemon, "a1", "root", Some("s1"));

        // The agent creates a sibling worktree and walks into it. The hook
        // lands first: no row exists yet, so nothing moves.
        let feat = root.join("repo-worktrees").join("feat");
        git_in(
            &repo,
            &["worktree", "add", &feat.to_string_lossy(), "-b", "feat"],
        );
        daemon.reparent_agent_by_cwd(
            &AgentId("a1".into()),
            &feat.to_string_lossy(),
            Some("s1"),
            false,
        );
        assert_eq!(agent_worktree(&daemon, "a1"), "root");

        // The sync adopts the checkout and replays the remembered cwd.
        daemon.sync_project_worktrees(&project).await.unwrap();
        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        let adopted = worktrees
            .iter()
            .find(|w| w.branch == "feat")
            .expect("feat worktree adopted");
        assert_eq!(agent_worktree(&daemon, "a1"), adopted.id.to_string());

        // A deliberate move back must survive the next adoption: the move
        // drops the remembered cwd, so replaying it can't overrule the user.
        daemon
            .move_agent(&AgentId("a1".into()), &WorktreeId("root".into()))
            .unwrap();
        let other = root.join("repo-worktrees").join("other");
        git_in(
            &repo,
            &["worktree", "add", &other.to_string_lossy(), "-b", "other"],
        );
        daemon.sync_project_worktrees(&project).await.unwrap();
        assert_eq!(agent_worktree(&daemon, "a1"), "root");
    }

    /// A worktree row that never recorded its lineage (created before
    /// nebula stored bases, or via a base-less create for an existing
    /// branch) backfills `created_from` from the branch's reflog on the
    /// next sync — the panel's tree line appears without recreating the
    /// checkout. Adoption of an unknown checkout derives it the same way.
    #[tokio::test]
    async fn worktree_sync_backfills_lineage_from_the_reflog() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        git_in(&repo, &["branch", "dad", "main"]);
        let dad = root.join("repo-worktrees").join("dad");
        git_in(&repo, &["worktree", "add", &dad.to_string_lossy(), "dad"]);

        let daemon = test_daemon();
        let project = Project {
            workspace_id: Default::default(),
            id: ProjectId("p".into()),
            name: "p".into(),
            repo_path: repo.clone(),
            sort_order: 0,
            divider_after: false,
            divider_label: None,
            divider_before: false,
            divider_before_label: None,
            host: None,
        };
        daemon.store.insert_project(&project).unwrap();
        seed_worktree(&daemon, "p", "root", &repo.to_string_lossy(), true);
        daemon
            .store
            .insert_worktree(&Worktree {
                id: WorktreeId("wt-dad".into()),
                project_id: ProjectId("p".into()),
                path: dad.clone(),
                branch: "dad".into(),
                is_main: false,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            })
            .unwrap();

        daemon.sync_project_worktrees(&project).await.unwrap();
        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        let row = worktrees.iter().find(|w| w.branch == "dad").unwrap();
        assert_eq!(row.created_from.as_deref(), Some("main"));

        // An unknown checkout adopted by the sync gets its lineage at
        // adoption time, not just on the backfill pass.
        git_in(&repo, &["branch", "kid", "dad"]);
        let kid = root.join("repo-worktrees").join("kid");
        git_in(&repo, &["worktree", "add", &kid.to_string_lossy(), "kid"]);
        daemon.sync_project_worktrees(&project).await.unwrap();
        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        let row = worktrees.iter().find(|w| w.branch == "kid").unwrap();
        assert_eq!(row.created_from.as_deref(), Some("dad"));
    }

    /// `git worktree prune` deletes a checkout's admin dir file by file, and
    /// a listing taken in between reports `HEAD 0000…` on a detached HEAD.
    /// A sync that lands there must not rename the row after that half-gone
    /// state.
    #[tokio::test]
    async fn worktree_sync_keeps_the_branch_of_a_checkout_git_is_half_way_through_pruning() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        let ghost = root.join("repo-worktrees").join("ghost");
        git_in(
            &repo,
            &["worktree", "add", &ghost.to_string_lossy(), "-b", "ghost"],
        );

        let daemon = test_daemon();
        let project = Project {
            workspace_id: Default::default(),
            id: ProjectId("p".into()),
            name: "p".into(),
            repo_path: repo.clone(),
            sort_order: 0,
            divider_after: false,
            divider_label: None,
            divider_before: false,
            divider_before_label: None,
            host: None,
        };
        daemon.store.insert_project(&project).unwrap();
        seed_worktree(&daemon, "p", "root", &repo.to_string_lossy(), true);
        daemon.sync_project_worktrees(&project).await.unwrap();

        std::fs::remove_dir_all(&ghost).unwrap();
        std::fs::remove_file(repo.join(".git/worktrees/ghost/HEAD")).unwrap();
        daemon.sync_project_worktrees(&project).await.unwrap();

        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        let row = worktrees.iter().find(|w| w.path == ghost).unwrap();
        assert_eq!(row.branch, "ghost");
        assert!(!row.for_branch);

        git_in(&repo, &["worktree", "prune"]);
        daemon.sync_project_worktrees(&project).await.unwrap();
        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        assert!(worktrees.iter().all(|w| w.path != ghost));
    }

    #[tokio::test]
    async fn worktree_sync_adopts_an_orphan_worktree_with_its_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);

        let daemon = test_daemon();
        let project = Project {
            workspace_id: Default::default(),
            id: ProjectId("p".into()),
            name: "p".into(),
            repo_path: repo.clone(),
            sort_order: 0,
            divider_after: false,
            divider_label: None,
            divider_before: false,
            divider_before_label: None,
            host: None,
        };
        daemon.store.insert_project(&project).unwrap();
        seed_worktree(&daemon, "p", "root", &repo.to_string_lossy(), true);
        daemon.sync_project_worktrees(&project).await.unwrap();

        let orph = root.join("repo-worktrees").join("orph");
        git_in(
            &repo,
            &[
                "worktree",
                "add",
                "--orphan",
                "-b",
                "orph",
                &orph.to_string_lossy(),
            ],
        );
        daemon.sync_project_worktrees(&project).await.unwrap();

        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        let row = worktrees.iter().find(|w| w.path == orph).unwrap();
        assert_eq!(row.branch, "orph");
    }

    /// `create_worktree` records lineage even without an explicit base: an
    /// existing branch keeps its reflog base, a fresh branch records the
    /// root checkout's HEAD it was cut from.
    #[tokio::test]
    async fn checkout_primary_preserves_a_parked_checkout_and_its_stopped_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        git_in(&repo, &["branch", "feat", "main"]);

        let daemon = test_daemon();
        let pid = ProjectId("p".into());
        let project = Project {
            workspace_id: Default::default(),
            id: pid.clone(),
            name: "p".into(),
            repo_path: repo.clone(),
            sort_order: 0,
            divider_after: false,
            divider_before: false,
            divider_label: None,
            divider_before_label: None,
            host: None,
        };
        daemon.store.insert_project(&project).unwrap();
        daemon
            .store
            .insert_worktree(&Worktree {
                id: WorktreeId("root".into()),
                project_id: pid.clone(),
                path: repo.clone(),
                branch: "main".into(),
                is_main: true,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            })
            .unwrap();
        daemon.create_worktree(&pid, "feat", None).await.unwrap();
        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        let parked = worktrees
            .iter()
            .find(|w| w.branch == "feat")
            .unwrap()
            .clone();
        assert!(parked.path.exists());

        // git itself refuses the plain checkout while the branch is parked.
        assert!(git::checkout(&repo, "feat").await.is_err());

        seed_agent(&daemon, "stopped", parked.id.as_str(), Some("conversation"));
        seed_terminal(&daemon, "idle", "root");
        let idle = SessionRef::Terminal(TerminalId("idle".into()));
        spawn_live(&daemon, idle.clone(), &repo, "exec sleep 60");
        let err = daemon
            .checkout_primary(&pid, "feat", None, false)
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Explicitly select it with --worktree"));
        assert!(daemon.is_alive(&idle), "the parked refusal stops nothing");
        daemon.kill_session(&idle);
        let ServerEvent::Snapshot {
            worktrees, agents, ..
        } = daemon.snapshot().unwrap()
        else {
            panic!()
        };
        assert!(parked.path.exists(), "existing checkout survives");
        assert!(worktrees.iter().any(|w| w.id == parked.id));
        assert!(
            agents
                .iter()
                .any(|a| a.id.as_str() == "stopped"
                    && a.session_id.as_deref() == Some("conversation"))
        );
        assert_eq!(git::current_branch(&repo).await.unwrap(), "main");

        // Unknown branch: refused, nothing touched.
        assert!(daemon
            .checkout_primary(&pid, "nope", None, false)
            .await
            .is_err());

        // A branch that only origin has (pushed from another machine) is
        // fetched into place and checked out — the "run on findl from a
        // branch findl never saw" case.
        let origin = root.join("origin.git");
        git_in(
            &root,
            &[
                "clone",
                "--bare",
                "-q",
                repo.to_str().unwrap(),
                "origin.git",
            ],
        );
        git_in(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git_in(&origin, &["branch", "pushed", "main"]);
        assert!(!git::branch_exists(&repo, "pushed").await);
        daemon
            .checkout_primary(&pid, "pushed", None, false)
            .await
            .unwrap();
        assert_eq!(git::current_branch(&repo).await.unwrap(), "pushed");
        // Still unknown everywhere: the error says what to do.
        let err = daemon
            .checkout_primary(&pid, "nope", None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("push it first"), "{err}");
    }

    /// Explicit primary movement retains stopped sessions' resume expectations;
    /// only the caller changes affinity, and
    /// the main row records the branch it was cut from (so the panel keeps
    /// it under its parent). Switching back onto a base-less branch clears
    /// the stale lineage.
    #[tokio::test]
    async fn checkout_primary_preserves_stopped_resume_affinity_but_updates_the_mover() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        git_in(&repo, &["branch", "feat", "main"]);

        let daemon = test_daemon();
        let pid = ProjectId("p".into());
        daemon
            .store
            .insert_project(&Project {
                workspace_id: Default::default(),
                id: pid.clone(),
                name: "p".into(),
                repo_path: repo.clone(),
                sort_order: 0,
                divider_after: false,
                divider_before: false,
                divider_label: None,
                divider_before_label: None,
                host: None,
            })
            .unwrap();
        daemon
            .store
            .insert_worktree(&Worktree {
                id: WorktreeId("root".into()),
                project_id: pid.clone(),
                path: repo.clone(),
                branch: "main".into(),
                is_main: true,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            })
            .unwrap();
        for id in ["mover", "stays"] {
            seed_agent(&daemon, id, "root", None);
            daemon
                .store
                .set_agent_branch(&AgentId(id.into()), Some("main"))
                .unwrap();
        }
        seed_terminal(&daemon, "shell", "root");
        daemon
            .store
            .set_terminal_branch(&TerminalId("shell".into()), Some("main"))
            .unwrap();

        let mover = SessionRef::Agent(AgentId("mover".into()));
        daemon
            .checkout_primary(&pid, "feat", Some(&mover), false)
            .await
            .unwrap();

        let branch_of = |id: &str| {
            daemon
                .store
                .get_agent(&AgentId(id.into()))
                .unwrap()
                .unwrap()
                .branch
        };
        assert_eq!(branch_of("mover").as_deref(), Some("feat"), "follows");
        assert_eq!(branch_of("stays").as_deref(), Some("main"), "left behind");
        assert_eq!(
            daemon
                .store
                .get_terminal(&TerminalId("shell".into()))
                .unwrap()
                .unwrap()
                .branch
                .as_deref(),
            Some("main")
        );
        let main = daemon
            .store
            .get_worktree(&WorktreeId("root".into()))
            .unwrap()
            .unwrap();
        assert_eq!(main.branch, "feat");
        assert_eq!(
            main.created_from.as_deref(),
            Some("main"),
            "the primary records the branch it was cut from"
        );

        daemon
            .checkout_primary(&pid, "main", None, false)
            .await
            .unwrap();
        let main = daemon
            .store
            .get_worktree(&WorktreeId("root".into()))
            .unwrap()
            .unwrap();
        assert_eq!(main.branch, "main");
        assert_eq!(
            main.created_from, None,
            "no base: the old lineage is cleared"
        );
        assert_eq!(
            branch_of("mover").as_deref(),
            Some("feat"),
            "no mover this time"
        );
    }

    async fn primary_with_feat() -> (tempfile::TempDir, PathBuf, Arc<Daemon>, ProjectId, Worktree) {
        primary_with_feat_on(test_daemon()).await
    }

    async fn primary_with_feat_on(
        daemon: Arc<Daemon>,
    ) -> (tempfile::TempDir, PathBuf, Arc<Daemon>, ProjectId, Worktree) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "main\n").unwrap();
        std::fs::write(repo.join("lib.rs"), "main\n").unwrap();
        git_in(&repo, &["add", "."]);
        git_in(&repo, &["commit", "-m", "init"]);
        git_in(&repo, &["checkout", "-b", "feat"]);
        std::fs::write(repo.join("notes.txt"), "feat\n").unwrap();
        git_in(&repo, &["add", "notes.txt"]);
        git_in(&repo, &["commit", "-m", "notes"]);
        git_in(&repo, &["checkout", "main"]);
        let EntityId::Project(pid) = daemon.add_project(&repo, None, false, None).await.unwrap()
        else {
            panic!()
        };
        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        let primary = worktrees.into_iter().find(|w| w.is_main).unwrap();
        (tmp, repo, daemon, pid, primary)
    }

    fn spawn_live(daemon: &Arc<Daemon>, sref: SessionRef, cwd: &Path, script: &str) -> u32 {
        let session = daemon.spawn_session(
            sref,
            SpawnSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: cwd.to_path_buf(),
                env: Vec::new(),
                scrub_env: Vec::new(),
                redactor: None,
                cols: 80,
                rows: 24,
            },
        );
        session.unwrap().child_pid.unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn heartbeat_revival_and_concurrent_attaches_share_one_process() {
        let daemon = test_daemon_with(DaemonOverrides {
            agent_cmd: Some("sleep 60".into()),
            ..DaemonOverrides::default()
        });
        let (_tmp, _repo, daemon, _, wt) = primary_with_feat_on(daemon).await;
        let id = AgentId("lead".into());
        seed_agent(&daemon, id.as_str(), wt.id.as_str(), None);
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut jobs = Vec::new();
        for index in 0..4 {
            let (daemon, id, barrier) = (daemon.clone(), id.clone(), barrier.clone());
            jobs.push(tokio::task::spawn_blocking(move || {
                barrier.wait();
                if index == 0 {
                    daemon.revive_agent(&id, Duration::ZERO).ok().flatten()
                } else {
                    Some(
                        daemon
                            .ensure_session(&SessionRef::Agent(id), 80, 24)
                            .unwrap(),
                    )
                }
            }));
        }
        let mut sessions = Vec::new();
        for job in jobs {
            sessions.extend(job.await.unwrap());
        }
        let first = sessions[0].child_pid;
        let same = sessions.iter().all(|pty| pty.child_pid == first);
        for session in sessions {
            session.kill();
        }
        assert!(same, "concurrent callers started different processes");
    }

    fn heartbeat_session(
        script: &str,
    ) -> (tempfile::TempDir, Arc<Daemon>, AgentId, Arc<PtySession>) {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = test_daemon();
        let id = AgentId("lead".into());
        seed_projects(&daemon, &["p"]);
        seed_worktree(&daemon, "p", "w", tmp.path().to_str().unwrap(), true);
        seed_agent(&daemon, id.as_str(), "w", None);
        let sref = SessionRef::Agent(id.clone());
        spawn_live(&daemon, sref.clone(), tmp.path(), script);
        let pty = daemon.session(&sref).unwrap();
        (tmp, daemon, id, pty)
    }

    fn prompt_agent() -> (tempfile::TempDir, Option<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sh");
        std::fs::write(
            &path,
            "printf '❯ '\nwhile IFS= read -r l; do printf '%s\\n' \"$l\" >> \"$(dirname \"$0\")/received\"; printf '❯ '; done\n",
        )
        .unwrap();
        let cmd = format!("/bin/sh {}", path.display());
        (dir, Some(cmd))
    }

    fn seed_child(daemon: &Daemon, parent: &AgentId, name: &str) -> AgentId {
        let child = AgentId(name.into());
        daemon
            .store
            .insert_agent(&Agent {
                id: child.clone(),
                name: name.into(),
                status: AgentStatus::Running,
                session_id: None,
                spawned_by: Some(parent.clone()),
                ..daemon.store.get_agent(parent).unwrap().unwrap()
            })
            .unwrap();
        child
    }

    async fn log_shows(path: &Path, shows: &str) -> String {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let text = std::fs::read_to_string(path).unwrap_or_default();
                if text.contains(shows) {
                    break text;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "never received {shows:?}; got {:?}",
                std::fs::read_to_string(path).unwrap_or_default()
            )
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_resumes_a_stopped_parent_and_reaches_it() {
        let (agent_dir, agent) = prompt_agent();
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        let received = log_shows(
            &agent_dir.path().join("received"),
            r#"[nebula] worker "child" finished"#,
        )
        .await;
        let resumed = daemon.is_alive(&SessionRef::Agent(lead));
        daemon.kill_all();
        assert!(resumed, "the parent session was not resumed");
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    /// Whether the idle reaper spares a finished lead whose child is in
    /// `unsettled`, with a live (pinned, so never reaped itself) PTY or none.
    fn reaper_spares_lead(unsettled: AgentStatus, child_live: bool, archived: bool) -> bool {
        let (tmp, daemon, lead, pty) = heartbeat_session("exec sleep 60");
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon.store.set_agent_status(&child, unsettled).unwrap();
        daemon
            .store
            .board_transaction(|tx| {
                tx.execute(
                    "UPDATE agents SET pinned = 1, archived = ?1 WHERE id = 'child'",
                    [archived],
                )?;
                Ok(())
            })
            .unwrap();
        if child_live {
            spawn_live(
                &daemon,
                SessionRef::Agent(child),
                tmp.path(),
                "exec sleep 60",
            );
        }
        daemon.reap_sessions_idle_for(Duration::ZERO);
        let spared = daemon.is_alive(&pty.sref);
        daemon.kill_all();
        spared
    }

    #[tokio::test]
    async fn the_idle_reaper_spares_a_parent_with_a_wake_on_its_way() {
        let (tmp, daemon, lead, pty) = heartbeat_session("stty -echo; exec cat > received");
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        daemon.reap_sessions_idle_for(Duration::ZERO);
        let spared = daemon.is_alive(&pty.sref);
        let received = log_shows(&tmp.path().join("received"), r#""child" finished"#).await;
        daemon.kill_all();
        assert!(spared, "reaped inside the wake window");
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_whose_parent_stops_before_delivery_is_retried() {
        let (agent_dir, agent) = prompt_agent();
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        let sref = SessionRef::Agent(lead.clone());
        daemon.ensure_session(&sref, 80, 24).unwrap();
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::NeedsFeedback)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_millis(500)).await;
        daemon.kill_session(&sref);
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let received = log_shows(
            &agent_dir.path().join("received"),
            r#"[nebula] worker "child" finished"#,
        )
        .await;
        daemon.kill_all();
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_owed_when_the_daemon_stopped_reaches_its_lead_after_a_restart() {
        let (agent_dir, agent) = prompt_agent();
        let overrides = || DaemonOverrides {
            agent_cmd: agent.clone(),
            ..DaemonOverrides::default()
        };
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(overrides())).await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::NeedsFeedback)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_millis(500)).await;
        daemon.shutdown.cancel();
        tokio::time::sleep(Duration::from_millis(500)).await;
        daemon.kill_all();
        let restarted = Daemon::with_overrides(
            daemon.store.clone(),
            HookEnv {
                port: 0,
                token: String::new(),
            },
            overrides(),
        );
        restarted
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        restarted.replay_held_wakes();
        let received = log_shows(
            &agent_dir.path().join("received"),
            r#"[nebula] worker "child" finished"#,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let held = restarted.store.held_wakes().unwrap();
        restarted.kill_all();
        assert_eq!(received.lines().count(), 1, "{received}");
        assert!(held.is_empty(), "a delivered wake is still held: {held:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refresh_resumes_its_sessions_and_tells_the_lead_whose_turn_it_cut() {
        let (agent_dir, agent) = prompt_agent();
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        sweep_orphans(&daemon.store).unwrap();
        let gone = AgentId("gone".into());

        let report =
            crate::refresh::resume(&daemon, vec![lead.clone(), gone.clone(), child.clone()]).await;

        let received = log_shows(
            &agent_dir.path().join("received"),
            r#"[nebula] worker "child" disconnected"#,
        )
        .await;
        let alive = |id: &AgentId| daemon.is_alive(&SessionRef::Agent(id.clone()));
        let back = [alive(&lead), alive(&child)];
        daemon.kill_all();
        assert_eq!(received.lines().count(), 1, "{received}");
        assert_eq!(back, [true, true]);
        assert_eq!(report.resumed, [lead, child]);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, gone);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lead_hears_nothing_of_a_question_parked_with_its_worker() {
        let (agent_dir, agent) = prompt_agent();
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        let asking = seed_child(&daemon, &lead, "asking");
        let done = seed_child(&daemon, &lead, "done");
        for (child, status) in [
            (&asking, AgentStatus::NeedsFeedback),
            (&done, AgentStatus::Finished),
        ] {
            daemon.store.set_agent_status(child, status).unwrap();
            let (parent, edge) = owed_wake(&daemon.store, child, status, None)
                .unwrap()
                .unwrap();
            daemon.store.hold_wake(&parent, &edge).unwrap();
        }
        daemon.apply_hook_event(&asking, HookEvent::Parked, None);
        daemon
            .ensure_session(&SessionRef::Agent(asking), 80, 24)
            .unwrap();
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();

        daemon.replay_held_wakes();

        let received = log_shows(&agent_dir.path().join("received"), r#""done" finished"#).await;
        daemon.kill_all();
        assert!(!received.contains("asking"), "{received}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refresh_tells_the_lead_of_a_question_it_had_not_heard_yet() {
        let (agent_dir, agent) = prompt_agent();
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let asking = seed_child(&daemon, &lead, "asking");
        let status = AgentStatus::NeedsFeedback;
        daemon.store.set_agent_status(&asking, status).unwrap();
        let (parent, edge) = owed_wake(&daemon.store, &asking, status, None)
            .unwrap()
            .unwrap();
        daemon.store.hold_wake(&parent, &edge).unwrap();
        sweep_orphans(&daemon.store).unwrap();

        crate::refresh::resume(&daemon, vec![lead, asking]).await;

        let received = log_shows(
            &agent_dir.path().join("received"),
            r#"[nebula] worker "asking" disconnected"#,
        )
        .await;
        daemon.kill_all();
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refresh_keeps_the_session_a_client_attached_first() {
        let (_agent_dir, agent) = prompt_agent();
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let id = AgentId("open".into());
        seed_agent(&daemon, id.as_str(), wt.id.as_str(), Some("conversation"));
        let attached = daemon
            .ensure_session(&SessionRef::Agent(id.clone()), 80, 24)
            .unwrap();

        crate::refresh::resume(&daemon, vec![id]).await;

        let kept = daemon.current_pty(&attached);
        daemon.kill_all();
        assert!(kept, "the attached session was restarted");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_child_mid_turn_stays_owed_when_the_daemon_dies_again_before_waking_its_lead() {
        let (agent_dir, agent) = prompt_agent();
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        seed_child(&daemon, &lead, "child");
        let asking = seed_child(&daemon, &lead, "asking");
        daemon
            .store
            .set_agent_status(&asking, AgentStatus::NeedsFeedback)
            .unwrap();
        sweep_orphans(&daemon.store).unwrap();
        sweep_orphans(&daemon.store).unwrap();
        daemon.replay_held_wakes();
        let received = log_shows(
            &agent_dir.path().join("received"),
            r#"[nebula] worker "child" disconnected"#,
        )
        .await;
        daemon.kill_all();
        assert_eq!(received.lines().count(), 1, "{received}");
        assert!(!received.contains("asking"), "{received}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_relayed_wake_waits_for_its_hosts_first_snapshot() {
        use nebula_core::codec::{read_frame, write_frame};
        let (tmp, daemon, lead, _pty) = heartbeat_session("stty -echo; exec cat > received");
        let repo = Path::new("/srv/repo");
        daemon
            .add_project(repo, None, false, Some("remote".into()))
            .await
            .unwrap();
        let (relay, mut requests) = crate::relay::Relay::detached("remote");
        daemon
            .relays
            .lock()
            .unwrap()
            .insert("remote".into(), relay.clone());
        let ServerEvent::Snapshot {
            workspaces,
            active_workspace,
            pr_seen,
            ui_state,
            ..
        } = daemon.snapshot().unwrap()
        else {
            panic!()
        };
        let project = Project {
            id: ProjectId("host-project".into()),
            repo_path: repo.into(),
            host: None,
            ..daemon.store.load_tree().unwrap().0.remove(0)
        };
        let worktree = Worktree {
            id: WorktreeId("host-checkout".into()),
            project_id: project.id.clone(),
            path: repo.into(),
            branch: "main".into(),
            is_main: true,
            created_from: None,
            pinned: false,
            for_branch: false,
            sort_order: 0,
        };
        let child = Agent {
            id: AgentId("remote-child".into()),
            name: "child".into(),
            worktree_id: worktree.id.clone(),
            status: AgentStatus::Finished,
            spawned_by: Some(lead.clone()),
            ..daemon.agent_entity(&lead).unwrap()
        };
        let snapshot = ServerEvent::Snapshot {
            workspaces,
            active_workspace,
            projects: vec![project],
            worktrees: vec![worktree],
            agents: vec![child.clone()],
            terminals: Vec::new(),
            pr_seen,
            ui_state,
        };
        daemon
            .store
            .hold_wake(
                &lead,
                &WakeEdge {
                    id: child.id.clone(),
                    name: "child".into(),
                    status: AgentStatus::Finished,
                    project: Some("repo@remote".into()),
                    host: Some("remote".into()),
                    changed_at: 1,
                    generation: 0,
                },
            )
            .unwrap();
        daemon.replay_held_wakes();
        let (transport, mut host) = tokio::io::duplex(1 << 16);
        let (read, write) = tokio::io::split(transport);
        let pump = tokio::spawn({
            let (relay, daemon) = (relay.clone(), daemon.clone());
            async move {
                crate::relay::pump_transport(
                    &relay,
                    &daemon,
                    &mut requests,
                    read,
                    write,
                    Duration::from_secs(5),
                )
                .await
            }
        });
        let hello_ok = ServerEvent::HelloOk {
            protocol_version: nebula_core::PROTOCOL_VERSION,
            daemon_pid: 7,
        };
        assert!(matches!(
            read_frame::<ClientRequest, _>(&mut host).await.unwrap(),
            Some(ClientRequest::Hello { .. })
        ));
        write_frame(&mut host, &hello_ok).await.unwrap();
        assert!(matches!(
            read_frame::<ClientRequest, _>(&mut host).await.unwrap(),
            Some(ClientRequest::Subscribe)
        ));
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_secs(1)).await;
        let early = std::fs::read_to_string(tmp.path().join("received")).unwrap_or_default();
        let held_before_snapshot = daemon.held_wakes().len();
        write_frame(&mut host, &snapshot).await.unwrap();
        let answering = tokio::spawn(async move {
            while let Ok(Some(request)) = read_frame::<ClientRequest, _>(&mut host).await {
                if matches!(request, ClientRequest::Hello { .. }) {
                    let _ = write_frame(&mut host, &hello_ok).await;
                }
            }
        });
        let received = log_shows(&tmp.path().join("received"), r#""child" finished"#).await;
        let held = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let held = daemon.held_wakes();
                if held.is_empty() {
                    break held;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| daemon.held_wakes());
        pump.abort();
        answering.abort();
        daemon.kill_all();
        assert_eq!(early, "", "typed before the host's snapshot had the child");
        assert_eq!(
            held_before_snapshot, 1,
            "the wake was not held for the host"
        );
        assert_eq!(received.lines().count(), 1, "{received}");
        assert!(held.is_empty(), "a delivered wake is still held: {held:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_typed_when_the_daemon_stopped_is_not_typed_again_after_a_restart() {
        let agent_dir = tempfile::tempdir().unwrap();
        let script = agent_dir.path().join("agent.sh");
        std::fs::write(
            &script,
            "stty -echo\nprintf '❯ '\nwhile IFS= read -r l; do printf '%s\\n' \"$l\" >> \"$(dirname \"$0\")/received\"; done\n",
        )
        .unwrap();
        let overrides = || DaemonOverrides {
            agent_cmd: Some(format!("/bin/sh {}", script.display())),
            ..DaemonOverrides::default()
        };
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(overrides())).await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        let received_path = agent_dir.path().join("received");
        log_shows(&received_path, r#"[nebula] worker "child" finished"#).await;
        daemon.shutdown.cancel();
        let restarted = Daemon::with_overrides(
            daemon.store.clone(),
            HookEnv {
                port: 0,
                token: String::new(),
            },
            overrides(),
        );
        restarted.replay_held_wakes();
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_secs(4)).await;
        let received = std::fs::read_to_string(&received_path).unwrap();
        let held = restarted.held_wakes();
        daemon.kill_all();
        restarted.kill_all();
        assert_eq!(received.lines().count(), 1, "{received}");
        assert!(held.is_empty(), "an ambiguous wake is still held: {held:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_found_eligible_before_a_restart_stays_eligible_after_it() {
        let (agent_dir, agent) = prompt_agent();
        let overrides = || DaemonOverrides {
            agent_cmd: agent.clone(),
            ..DaemonOverrides::default()
        };
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(overrides())).await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::NeedsFeedback)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_millis(500)).await;
        open_queue(&wt.path, &child);
        daemon.shutdown.cancel();
        tokio::time::sleep(Duration::from_millis(500)).await;
        daemon.kill_all();
        let restarted = Daemon::with_overrides(
            daemon.store.clone(),
            HookEnv {
                port: 0,
                token: String::new(),
            },
            overrides(),
        );
        restarted
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        restarted.replay_held_wakes();
        let received = log_shows(
            &agent_dir.path().join("received"),
            r#"[nebula] worker "child" finished"#,
        )
        .await;
        restarted.kill_all();
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_whose_parent_pty_stops_between_its_text_and_enter_is_not_held_again() {
        let (tmp, daemon, lead, pty) =
            heartbeat_session("stty raw -echo; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        let received = tmp.path().join("received");
        tokio::time::timeout(Duration::from_secs(10), async {
            while !std::fs::read_to_string(&received)
                .unwrap_or_default()
                .contains(r#""child" finished"#)
            {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the wake's text never reached the lead");
        daemon.shutdown.cancel();
        daemon.kill_session(&pty.sref);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let text = std::fs::read_to_string(&received).unwrap();
        let held = daemon.held_wakes();
        daemon.kill_all();
        assert!(!text.contains('\r'), "the Enter beat the kill: {text:?}");
        assert!(
            held.is_empty(),
            "a typed wake is held for the next daemon: {held:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_waiting_out_feedback_before_its_first_byte_survives_a_restart() {
        let (agent_dir, agent) = prompt_agent();
        let overrides = || DaemonOverrides {
            agent_cmd: agent.clone(),
            ..DaemonOverrides::default()
        };
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(overrides())).await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        let pty = daemon
            .ensure_session(&SessionRef::Agent(lead.clone()), 80, 24)
            .unwrap();
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::NeedsFeedback)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon
            .store
            .set_agent_status(&child, AgentStatus::Finished)
            .unwrap();
        let mut wake = edge("child", AgentStatus::Finished, None);
        wake.generation = daemon.store.hold_wake(&lead, &wake).unwrap();
        let submission = tokio::spawn({
            let (daemon, lead) = (daemon.clone(), lead.clone());
            async move {
                daemon
                    .submit_wake(&lead, &pty, vec![wake], tokio::time::Instant::now())
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        submission.abort();
        daemon.kill_all();
        let restarted = Daemon::with_overrides(
            daemon.store.clone(),
            HookEnv {
                port: 0,
                token: String::new(),
            },
            overrides(),
        );
        restarted
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        restarted.replay_held_wakes();
        let received = log_shows(
            &agent_dir.path().join("received"),
            r#"[nebula] worker "child" finished"#,
        )
        .await;
        restarted.kill_all();
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_the_lead_is_not_ready_for_stays_settled_and_is_delivered_later() {
        let (agent_dir, agent) = prompt_agent();
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        let pty = daemon
            .ensure_session(&SessionRef::Agent(lead.clone()), 80, 24)
            .unwrap();
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::NeedsFeedback)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon
            .store
            .set_agent_status(&child, AgentStatus::Finished)
            .unwrap();
        let mut wake = edge("child", AgentStatus::Finished, None);
        wake.generation = daemon.store.hold_wake(&lead, &wake).unwrap();
        daemon
            .store
            .advance_wakes(&lead, std::slice::from_ref(&wake), WakeState::Settled)
            .unwrap();
        let result = daemon
            .submit_wake(&lead, &pty, vec![wake], tokio::time::Instant::now())
            .await;
        assert!(
            matches!(
                result.as_ref().map_err(|e| e.downcast_ref()),
                Err(Some(Undelivered::NotReady))
            ),
            "{result:?}"
        );
        assert!(!typed(result.as_ref().unwrap_err()));
        let states: Vec<_> = daemon
            .store
            .held_wakes()
            .unwrap()
            .into_iter()
            .map(|(_, _, state)| state)
            .collect();
        assert_eq!(states, [WakeState::Settled]);
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        daemon.replay_held_wakes();
        let received = log_shows(
            &agent_dir.path().join("received"),
            r#"[nebula] worker "child" finished"#,
        )
        .await;
        let held = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let held = daemon.held_wakes();
                if held.is_empty() {
                    break held;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| daemon.held_wakes());
        daemon.kill_all();
        assert_eq!(received.lines().count(), 1, "{received}");
        assert!(held.is_empty(), "a delivered wake is still held: {held:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_settled_wake_arriving_during_a_failed_submission_stays_settled_for_the_retry() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let (agent_dir, agent) = prompt_agent();
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        let sref = SessionRef::Agent(lead.clone());
        daemon.ensure_session(&sref, 80, 24).unwrap();
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let [first, second, sibling] =
            ["first", "second", "sibling"].map(|name| seed_child(&daemon, &lead, name));
        let blocked = Arc::new(AtomicBool::new(false));
        probe_open_queues(&daemon, {
            let (blocked, first, second, lead) =
                (blocked.clone(), first.clone(), second.clone(), lead.clone());
            move |daemon, finished| {
                if finished.contains(&first) {
                    daemon.apply_hook_event(&second, HookEvent::Stop, None);
                } else if finished.contains(&second) && !blocked.swap(true, SeqCst) {
                    daemon
                        .store
                        .set_agent_status(&lead, AgentStatus::NeedsFeedback)
                        .unwrap();
                }
            }
        });
        daemon.apply_hook_event(&first, HookEvent::Stop, None);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !blocked.load(SeqCst) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the submission never met feedback");
        tokio::time::sleep(Duration::from_millis(500)).await;
        daemon
            .store
            .set_agent_status(&sibling, AgentStatus::Finished)
            .unwrap();
        open_queue(&wt.path, &sibling);
        daemon.parked_wakes.lock().unwrap().push((
            lead.clone(),
            WakeEdge {
                host: Some("remote".into()),
                ..edge("sibling", AgentStatus::Finished, None)
            },
        ));
        daemon.replay_parked_wakes("remote");
        daemon.kill_session(&sref);
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let received = log_shows(&agent_dir.path().join("received"), "workers settled").await;
        daemon.kill_all();
        assert!(received.contains(r#""sibling" finished"#), "{received}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removing_a_hosts_last_project_releases_the_wakes_parked_for_it() {
        let (tmp, daemon, lead, _pty) = heartbeat_session("stty -echo; exec cat > received");
        let EntityId::Project(anchor) = daemon
            .add_project(Path::new("/srv/repo"), None, false, Some("remote".into()))
            .await
            .unwrap()
        else {
            panic!("adding a project did not return its id");
        };
        let (relay, _requests) = crate::relay::Relay::detached("remote");
        if let Some(spawned) = daemon.relays.lock().unwrap().insert("remote".into(), relay) {
            spawned.stop(&daemon);
        }
        daemon
            .store
            .hold_wake(
                &lead,
                &WakeEdge {
                    host: Some("remote".into()),
                    ..edge("remote-child", AgentStatus::Finished, Some("repo@remote"))
                },
            )
            .unwrap();
        daemon.replay_held_wakes();
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_secs(1)).await;
        let parked = daemon.held_wakes().len();
        daemon.remove_project(&anchor).unwrap();
        let held = daemon.held_wakes();
        let received = std::fs::read_to_string(tmp.path().join("received")).unwrap_or_default();
        daemon.kill_all();
        assert_eq!(parked, 1, "the wake was not parked for its host");
        assert!(
            held.is_empty(),
            "a wake is parked for a host with no projects: {held:?}"
        );
        assert_eq!(received, "");
    }

    #[tokio::test]
    async fn releasing_a_wake_keeps_the_newer_one_that_replaced_it() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["p"]);
        seed_worktree(&daemon, "p", "w", "/tmp/w", true);
        seed_agent(&daemon, "lead", "w", None);
        let lead = AgentId("lead".into());
        let mut first = edge("child", AgentStatus::Finished, None);
        first.generation = daemon.store.hold_wake(&lead, &first).unwrap();
        let mut second = edge("child", AgentStatus::NeedsFeedback, None);
        second.generation = daemon.store.hold_wake(&lead, &second).unwrap();
        daemon
            .store
            .advance_wakes(&lead, &[first], WakeState::Done)
            .unwrap();
        let held: Vec<_> = daemon.held_wakes().into_iter().map(|w| w.status).collect();
        assert_eq!(held, [AgentStatus::NeedsFeedback]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_whose_parent_exits_after_the_enter_is_not_typed_again() {
        let agent_dir = tempfile::tempdir().unwrap();
        let script = agent_dir.path().join("agent.sh");
        std::fs::write(
            &script,
            "stty -echo\nprintf '❯ '\nIFS= read -r l\nprintf '%s\\n' \"$l\" >> \"$(dirname \"$0\")/received\"\n",
        )
        .unwrap();
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: Some(format!("/bin/sh {}", script.display())),
                ..DaemonOverrides::default()
            }))
            .await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        daemon
            .ensure_session(&SessionRef::Agent(lead.clone()), 80, 24)
            .unwrap();
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        let received_path = agent_dir.path().join("received");
        log_shows(&received_path, r#"[nebula] worker "child" finished"#).await;
        tokio::time::sleep(PARENT_WAKE_WINDOW * 3 + Duration::from_secs(5)).await;
        let received = std::fs::read_to_string(&received_path).unwrap();
        daemon.kill_all();
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    fn probe_open_queues(
        daemon: &Daemon,
        probe: impl Fn(&Arc<Daemon>, &HashSet<AgentId>) + Send + Sync + 'static,
    ) {
        *daemon.open_queue_probe.lock().unwrap() = Some(Arc::new(probe));
    }

    fn open_queue(root: &Path, lead: &AgentId) {
        let effort = root.join(".scratch").join(lead.as_str());
        std::fs::create_dir_all(&effort).unwrap();
        std::fs::write(
            effort.join("orchestration.md"),
            format!("Queue: open\nSession: {}\n", lead.as_str()),
        )
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_finish_arriving_while_a_wake_is_checked_waits_for_its_own_check() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let (tmp, daemon, lead, pty) =
            heartbeat_session("stty raw -echo; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        let [plain, late, sublead] =
            ["plain", "late", "sublead"].map(|name| seed_child(&daemon, &lead, name));
        open_queue(tmp.path(), &sublead);
        let (arrived, sublead_checked) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        probe_open_queues(&daemon, {
            let (arrived, sublead_checked) = (arrived.clone(), sublead_checked.clone());
            let (late, sublead) = (late.clone(), sublead.clone());
            move |daemon, finished| {
                if finished.contains(&late) && !arrived.swap(true, SeqCst) {
                    daemon.apply_hook_event(&sublead, HookEvent::Stop, None);
                }
                if finished.contains(&sublead) {
                    sublead_checked.store(true, SeqCst);
                }
            }
        });
        daemon.apply_hook_event(&lead, HookEvent::PermissionRequest, None);
        daemon.apply_hook_event(&plain, HookEvent::Stop, None);
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_millis(500)).await;
        daemon.apply_hook_event(&late, HookEvent::Stop, None);
        daemon.apply_hook_event(&lead, HookEvent::UserPromptSubmit, None);
        let checked_alone = tokio::time::timeout(Duration::from_secs(20), async {
            while !sublead_checked.load(SeqCst) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let received = std::fs::read_to_string(tmp.path().join("received")).unwrap_or_default();
        daemon.kill_session(&pty.sref);
        assert!(arrived.load(SeqCst), "late was never checked");
        assert!(
            received.contains(r#""plain""#) && received.contains(r#""late""#),
            "{received}"
        );
        assert!(!received.contains("sublead"), "{received}");
        assert!(checked_alone.is_ok(), "the late finish was never checked");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quiet_finishes_arriving_during_their_check_leave_a_parked_parent_parked() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let (_agent_dir, agent) = prompt_agent();
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let [first, second] = ["first", "second"].map(|name| seed_child(&daemon, &lead, name));
        open_queue(&wt.path, &first);
        open_queue(&wt.path, &second);
        let scans = Arc::new(AtomicUsize::new(0));
        probe_open_queues(&daemon, {
            let (scans, first) = (scans.clone(), first.clone());
            move |daemon, finished| {
                scans.fetch_add(1, SeqCst);
                if finished.contains(&first) {
                    daemon.apply_hook_event(&second, HookEvent::Stop, None);
                }
            }
        });
        daemon.apply_hook_event(&first, HookEvent::Stop, None);
        tokio::time::sleep(PARENT_WAKE_WINDOW * 3).await;
        let resumed = daemon.session(&SessionRef::Agent(lead.clone())).is_some();
        let held = daemon.held_wakes();
        daemon.kill_all();
        assert!(!resumed, "a parent was resumed for quiet finishes only");
        assert_eq!(scans.load(SeqCst), 2);
        assert!(held.is_empty(), "a quiet finish is still held: {held:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_child_finishing_quietly_after_asking_for_help_withdraws_the_request() {
        let (tmp, daemon, lead, pty) =
            heartbeat_session("stty raw -echo; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        let sublead = seed_child(&daemon, &lead, "sublead");
        open_queue(tmp.path(), &sublead);
        daemon.apply_hook_event(&lead, HookEvent::PermissionRequest, None);
        daemon.apply_hook_event(&sublead, HookEvent::PermissionRequest, None);
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_millis(500)).await;
        daemon.apply_hook_event(&sublead, HookEvent::UserPromptSubmit, None);
        daemon.apply_hook_event(&sublead, HookEvent::Stop, None);
        daemon.apply_hook_event(&lead, HookEvent::UserPromptSubmit, None);
        tokio::time::sleep(PARENT_WAKE_WINDOW * 2).await;
        let received = std::fs::read_to_string(tmp.path().join("received")).unwrap_or_default();
        daemon.kill_session(&pty.sref);
        assert_eq!(received, "");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_for_help_withdrawn_while_a_wake_is_checked_is_not_delivered() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let (tmp, daemon, lead, pty) =
            heartbeat_session("stty raw -echo; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        let [plain, late, sublead] =
            ["plain", "late", "sublead"].map(|name| seed_child(&daemon, &lead, name));
        open_queue(tmp.path(), &sublead);
        let (withdrawn, sublead_checked) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        probe_open_queues(&daemon, {
            let (withdrawn, sublead_checked) = (withdrawn.clone(), sublead_checked.clone());
            let (late, sublead) = (late.clone(), sublead.clone());
            move |daemon, finished| {
                if finished.contains(&late) && !withdrawn.swap(true, SeqCst) {
                    daemon.apply_hook_event(&sublead, HookEvent::UserPromptSubmit, None);
                    daemon.apply_hook_event(&sublead, HookEvent::Stop, None);
                }
                if finished.contains(&sublead) {
                    sublead_checked.store(true, SeqCst);
                }
            }
        });
        daemon.apply_hook_event(&lead, HookEvent::PermissionRequest, None);
        daemon.apply_hook_event(&sublead, HookEvent::PermissionRequest, None);
        daemon.apply_hook_event(&plain, HookEvent::Stop, None);
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_millis(500)).await;
        daemon.apply_hook_event(&late, HookEvent::Stop, None);
        daemon.apply_hook_event(&lead, HookEvent::UserPromptSubmit, None);
        let checked = tokio::time::timeout(Duration::from_secs(20), async {
            while !sublead_checked.load(SeqCst) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let received = std::fs::read_to_string(tmp.path().join("received")).unwrap_or_default();
        daemon.kill_session(&pty.sref);
        assert!(withdrawn.load(SeqCst), "late was never checked");
        assert!(
            received.contains(r#""plain""#) && received.contains(r#""late""#),
            "{received}"
        );
        assert!(!received.contains("sublead"), "{received}");
        assert!(checked.is_ok(), "the newer finish was never checked");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_partly_typed_into_a_stalled_lead_is_not_typed_again() {
        let (tmp, daemon, lead, pty) = heartbeat_session(
            "stty raw -echo; printf ready; until [ -e go ]; do sleep 0.05; done; dd bs=1 count=20 of=/dev/null 2>/dev/null; printf drained; until [ -e flush ]; do sleep 0.05; done; exec cat > received",
        );
        screen_until(&pty, |s| s.contains("ready")).await;
        while pty.type_input(b"x").is_ok() {}
        std::fs::write(tmp.path().join("go"), "").unwrap();
        screen_until(&pty, |s| s.contains("drained")).await;
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::Finished)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_secs(1)).await;
        std::fs::write(tmp.path().join("flush"), "").unwrap();
        let log = tmp.path().join("received");
        let typed = || {
            let received = std::fs::read(&log).unwrap_or_default();
            let filler = received.iter().take_while(|&&b| b == b'x').count();
            String::from_utf8_lossy(&received[filler..]).into_owned()
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        let cut = typed();
        tokio::time::sleep(PARENT_WAKE_WINDOW * 3).await;
        let later = typed();
        daemon.kill_all();
        let wake = wake_line(&[edge("child", AgentStatus::Finished, None)]);
        assert!(
            !cut.is_empty() && cut.len() < wake.len() && wake.starts_with(&cut),
            "{cut:?} is not a strict prefix of {wake:?}"
        );
        assert_eq!(later, cut);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_cut_short_by_shutdown_is_dropped_without_retries() {
        let (_agent_dir, agent) = prompt_agent();
        let (_tmp, _repo, daemon, _, wt) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let lead = AgentId("lead".into());
        seed_agent(&daemon, lead.as_str(), wt.id.as_str(), Some("conversation"));
        let sref = SessionRef::Agent(lead.clone());
        daemon.ensure_session(&sref, 80, 24).unwrap();
        daemon
            .store
            .set_agent_status(&lead, AgentStatus::NeedsFeedback)
            .unwrap();
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_millis(500)).await;
        daemon.shutdown.cancel();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let queued = daemon.parent_batches.lock().unwrap().contains_key(&lead);
        daemon.kill_all();
        assert!(
            !queued,
            "the wake is still queued for a retry after shutdown"
        );
    }

    #[tokio::test]
    async fn the_idle_reaper_spares_a_parent_only_while_a_mirrored_child_is_alive() {
        for alive in [true, false] {
            let (_tmp, daemon, lead, pty) = heartbeat_session("exec sleep 60");
            daemon
                .store
                .set_agent_status(&lead, AgentStatus::Finished)
                .unwrap();
            let (relay, _requests) = crate::relay::Relay::detached("remote");
            relay.mirror.lock().unwrap().agents.push(Agent {
                id: AgentId("remote-child".into()),
                status: AgentStatus::Running,
                spawned_by: Some(lead.clone()),
                alive,
                ..daemon.agent_entity(&lead).unwrap()
            });
            daemon.relays.lock().unwrap().insert("remote".into(), relay);
            daemon.reap_sessions_idle_for(Duration::ZERO);
            let spared = daemon.is_alive(&pty.sref);
            daemon.kill_all();
            assert_eq!(spared, alive, "mirrored child alive: {alive}");
        }
    }

    #[tokio::test]
    async fn the_idle_reaper_spares_a_parent_only_while_a_live_child_is_unsettled() {
        for unsettled in [AgentStatus::Fresh, AgentStatus::Running] {
            assert!(
                reaper_spares_lead(unsettled, true, false),
                "reaped with a live {unsettled:?} child"
            );
            assert!(
                !reaper_spares_lead(unsettled, false, false),
                "spared for a dead {unsettled:?} child"
            );
            assert!(
                !reaper_spares_lead(unsettled, true, true),
                "spared for an archived {unsettled:?} child"
            );
        }
        assert!(
            !reaper_spares_lead(AgentStatus::Finished, true, false),
            "spared for a finished child"
        );
    }

    #[tokio::test]
    async fn a_live_agent_attaches_while_its_checkout_is_changing() {
        let (_tmp, daemon, id, pty) = heartbeat_session("exec sleep 60");
        let _changing = daemon
            .checkout_locks
            .change(&WorktreeId("w".into()), "switching primary".into())
            .await;
        let attached = daemon.ensure_session(&SessionRef::Agent(id), 80, 24);
        daemon.kill_session(&pty.sref);
        assert!(Arc::ptr_eq(&attached.unwrap(), &pty));
    }

    #[tokio::test]
    async fn heartbeat_rejects_multiline_text_before_writing() {
        let (tmp, daemon, id, pty) = heartbeat_session("cat > received");
        let result = daemon
            .submit_line(&id, &pty, "unsafe\nsecond", FeedbackPolicy::Skip)
            .await;
        assert!(matches!(result, Err(Undelivered::Text(_))));
        daemon
            .submit_line(&id, &pty, "safe", FeedbackPolicy::Skip)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while std::fs::read(tmp.path().join("received")).unwrap_or_default() != b"safe\n" {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        daemon.kill_session(&pty.sref);
    }

    #[tokio::test]
    async fn a_line_a_running_agent_accepts_is_confirmed_by_its_prompt_hook() {
        let (tmp, daemon, id, pty) =
            heartbeat_session("stty -echo; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        let log = tmp.path().join("received");
        let (result, ()) = tokio::join!(
            daemon.submit_line(&id, &pty, "wake", FeedbackPolicy::Wait),
            async {
                log_shows(&log, "wake\n").await;
                daemon.apply_hook_event(&id, HookEvent::UserPromptSubmit, None);
            }
        );
        daemon.kill_session(&pty.sref);
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn a_claude_prompt_drawn_with_a_no_break_space_holds_the_wrapped_line() {
        let line = "[nebula] worker \"reviewer of the wake path\" finished — nebula agent read 01M9MR2R1XKRHWX1QCGJ8BNVVN";
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process("❯\u{a0}".as_bytes());
        assert!(at_prompt(parser.screen()), "an empty NBSP prompt");
        let (head, tail) = line.split_at(70);
        parser.process(format!("{head}\r\n  {tail}").as_bytes());
        assert!(input_contains(parser.screen(), line));
    }

    #[tokio::test]
    async fn a_wake_to_a_codex_parent_mid_turn_waits_for_its_stop() {
        let daemon = test_daemon();
        let (tmp, lead, pty) = running_codex_lead(&daemon);
        let sref = pty.sref.clone();
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        let log = tmp.path().join("received");
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_secs(1)).await;
        let typed_mid_turn = std::fs::read_to_string(&log).unwrap_or_default();
        daemon.apply_hook_event(&lead, HookEvent::Stop, None);
        let received = log_shows(&log, r#"[nebula] worker "child" finished"#).await;
        daemon.kill_session(&sref);
        assert_eq!(typed_mid_turn, "", "typed into the running turn");
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    fn running_codex_lead(daemon: &Arc<Daemon>) -> (tempfile::TempDir, AgentId, Arc<PtySession>) {
        let tmp = tempfile::tempdir().unwrap();
        seed_projects(daemon, &["p"]);
        seed_worktree(daemon, "p", "w", tmp.path().to_str().unwrap(), true);
        seed_agent(daemon, "lead", "w", None);
        let lead = AgentId("lead".into());
        daemon
            .store
            .board_transaction(|tx| {
                tx.execute("UPDATE agents SET kind = 'codex' WHERE id = 'lead'", [])?;
                Ok(())
            })
            .unwrap();
        let sref = SessionRef::Agent(lead.clone());
        spawn_live(
            daemon,
            sref.clone(),
            tmp.path(),
            "stty -echo; exec cat > received",
        );
        let pty = daemon.session(&sref).unwrap();
        (tmp, lead, pty)
    }

    #[tokio::test]
    async fn a_line_to_a_codex_agent_mid_turn_waits_for_its_stop() {
        let daemon = test_daemon();
        let (tmp, lead, pty) = running_codex_lead(&daemon);
        let log = tmp.path().join("received");
        let (_, (typed_mid_turn, received)) = tokio::join!(
            daemon.submit_line(&lead, &pty, "wake", FeedbackPolicy::Wait),
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let typed_mid_turn = std::fs::read_to_string(&log).unwrap_or_default();
                daemon.apply_hook_event(&lead, HookEvent::Stop, None);
                (typed_mid_turn, log_shows(&log, "wake\n").await)
            }
        );
        daemon.kill_session(&pty.sref);
        assert_eq!(typed_mid_turn, "", "typed into the running turn");
        assert_eq!(received, "wake\n");
    }

    #[tokio::test]
    async fn a_wake_to_a_codex_parent_whose_turn_never_ends_is_typed_after_the_cap() {
        let daemon = test_daemon_with(DaemonOverrides {
            codex_turn_wait: Duration::from_secs(1),
            ..DaemonOverrides::default()
        });
        let (tmp, lead, pty) = running_codex_lead(&daemon);
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        let received = log_shows(&tmp.path().join("received"), r#""child" finished"#).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[tokio::test]
    async fn a_child_whose_pty_dies_before_it_starts_wakes_its_parent() {
        let (tmp, daemon, lead, _pty) = heartbeat_session("stty -echo; exec cat > received");
        let child = seed_child(&daemon, &lead, "child");
        daemon
            .store
            .set_agent_status(&child, AgentStatus::Fresh)
            .unwrap();
        spawn_live(
            &daemon,
            SessionRef::Agent(child.clone()),
            tmp.path(),
            "exit 0",
        );
        let received = log_shows(&tmp.path().join("received"), r#""child" terminated"#).await;
        daemon.kill_all();
        assert_eq!(agent_row(&daemon, &child).status, AgentStatus::Terminated);
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[tokio::test]
    async fn a_child_parked_mid_turn_wakes_its_parent() {
        let (tmp, daemon, lead, _pty) = heartbeat_session("stty -echo; exec cat > received");
        let child = seed_child(&daemon, &lead, "child");
        let child_session = SessionRef::Agent(child.clone());
        spawn_live(&daemon, child_session.clone(), tmp.path(), "exec sleep 60");
        daemon.publish_session_end(&child_session, SessionEnd::Parked);
        let received = log_shows(&tmp.path().join("received"), r#""child" disconnected"#).await;
        daemon.kill_all();
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[tokio::test]
    async fn a_child_parked_before_its_first_turn_does_not_wake_its_parent() {
        let (tmp, daemon, lead, _pty) = heartbeat_session("stty -echo; exec cat > received");
        let child = seed_child(&daemon, &lead, "child");
        daemon
            .store
            .set_agent_status(&child, AgentStatus::Fresh)
            .unwrap();
        let child_session = SessionRef::Agent(child.clone());
        spawn_live(&daemon, child_session.clone(), tmp.path(), "exec sleep 60");
        daemon.publish_session_end(&child_session, SessionEnd::Parked);
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_secs(1)).await;
        let received = std::fs::read_to_string(tmp.path().join("received")).unwrap_or_default();
        daemon.kill_all();
        assert_eq!(agent_row(&daemon, &child).status, AgentStatus::Disconnected);
        assert_eq!(received, "", "woke the parent for a child that never ran");
    }

    #[tokio::test]
    async fn a_wake_skips_a_child_that_started_again_before_delivery() {
        let (tmp, daemon, lead, _pty) = heartbeat_session("stty -echo; exec cat > received");
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        daemon.apply_hook_event(&child, HookEvent::UserPromptSubmit, None);
        let log = tmp.path().join("received");
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_secs(1)).await;
        let stale = std::fs::read_to_string(&log).unwrap_or_default();
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        let received = log_shows(&log, r#""child" finished"#).await;
        daemon.kill_all();
        assert_eq!(stale, "", "woke the parent for a child that runs again");
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[tokio::test]
    async fn a_finished_child_parked_before_delivery_still_wakes_its_parent() {
        let (tmp, daemon, lead, _pty) = heartbeat_session("stty -echo; exec cat > received");
        let child = seed_child(&daemon, &lead, "child");
        let child_session = SessionRef::Agent(child.clone());
        spawn_live(&daemon, child_session.clone(), tmp.path(), "exec sleep 60");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        daemon.publish_session_end(&child_session, SessionEnd::Parked);
        let received = log_shows(&tmp.path().join("received"), r#""child" finished"#).await;
        daemon.kill_all();
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[tokio::test]
    async fn heartbeat_yields_a_submission_another_sender_holds() {
        let (tmp, daemon, id, pty) = heartbeat_session("cat > received");
        let (wake, kick) = tokio::join!(
            daemon.submit_line(&id, &pty, "wake", FeedbackPolicy::Wait),
            daemon.submit_line(&id, &pty, "kick", FeedbackPolicy::Skip),
        );
        wake.unwrap();
        let log = tmp.path().join("received");
        let received = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let text = std::fs::read_to_string(&log).unwrap_or_default();
                if !text.is_empty() {
                    break text;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        daemon.kill_session(&pty.sref);
        assert!(matches!(kick, Err(Undelivered::Superseded)), "{kick:?}");
        assert_eq!(received, "wake\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stopped_parent_with_a_full_pty_allows_other_status_changes() {
        let (_tmp, daemon, parent, pty) = heartbeat_session(
            "stty raw -echo; printf ready; dd bs=1 count=1 of=/dev/null 2>/dev/null; printf filled; kill -STOP $$; exec cat >/dev/null",
        );
        screen_until(&pty, |s| s.contains("ready")).await;
        let fill = tokio::task::spawn_blocking({
            let pty = pty.clone();
            move || pty.write_input(&vec![b'x'; 1024 * 1024])
        });
        screen_until(&pty, |s| s.contains("filled")).await;
        let child = AgentId("child".into());
        daemon
            .store
            .insert_agent(&Agent {
                id: child.clone(),
                name: "child".into(),
                spawned_by: Some(parent.clone()),
                ..daemon.agent_entity(&parent).unwrap()
            })
            .unwrap();
        let other = AgentId("other".into());
        seed_agent(&daemon, other.as_str(), "w", None);
        daemon.apply_hook_event(&child, HookEvent::PermissionRequest, None);
        let (send, received) = std::sync::mpsc::channel();
        let observer = daemon.clone();
        let status = std::thread::spawn(move || {
            std::thread::sleep(PARENT_WAKE_WINDOW + Duration::from_millis(300));
            observer.apply_hook_event(&other, HookEvent::PermissionRequest, None);
            let ServerEvent::Snapshot { agents, .. } = observer.snapshot().unwrap() else {
                unreachable!()
            };
            let settled = [child, other].iter().all(|id| {
                agents
                    .iter()
                    .any(|a| &a.id == id && a.status == AgentStatus::NeedsFeedback)
            });
            let _ = send.send(settled);
        });
        let result = received.recv_timeout(PARENT_WAKE_WINDOW + Duration::from_secs(2));
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pty.child_pid.unwrap() as i32),
            nix::sys::signal::Signal::SIGCONT,
        )
        .unwrap();
        status.join().unwrap();
        let filled = fill.await.unwrap();
        daemon.kill_session(&pty.sref);
        assert!(result.expect("stalled parent held up another session"));
        filled.unwrap();
    }

    const MENU: &[u8] = include_bytes!("registry/fixtures/codex-0.177.1-update.bin");

    /// A CLI that draws whichever of `menu` and `blank` was last named on
    /// its stdin, over a session row in `status`.
    async fn menu_cli(
        id: &str,
        status: Option<AgentStatus>,
    ) -> (tempfile::TempDir, Arc<Daemon>, AgentId, Arc<PtySession>) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("menu"), MENU).unwrap();
        std::fs::write(tmp.path().join("blank"), "\x1b[2J\x1b[H\x1b[?25hblank").unwrap();
        let daemon = test_daemon();
        seed_projects(&daemon, &["p"]);
        seed_worktree(&daemon, "p", "w", tmp.path().to_str().unwrap(), true);
        let id = AgentId(id.into());
        if let Some(status) = status {
            seed_agent(&daemon, id.as_str(), "w", None);
            daemon.store.set_agent_status(&id, status).unwrap();
        }
        let sref = SessionRef::Agent(id.clone());
        spawn_live(
            &daemon,
            sref.clone(),
            tmp.path(),
            "stty -echo; printf ready; while read -r f; do case $f in *menu) cat menu ;; *) cat blank ;; esac; done",
        );
        let pty = daemon.session(&sref).unwrap();
        screen_until(&pty, |s| s.contains("ready")).await;
        (tmp, daemon, id, pty)
    }

    async fn draw(pty: &PtySession, screen: &str) {
        pty.write_input(format!("{screen}\n").as_bytes()).unwrap();
        let shows = if screen == "menu" {
            "enter continue"
        } else {
            "blank"
        };
        let other = if screen == "menu" {
            "blank"
        } else {
            "enter continue"
        };
        screen_until(pty, |s| s.contains(shows) && !s.contains(other)).await;
    }

    fn status_at(daemon: &Arc<Daemon>, id: &AgentId, now: Instant) -> AgentStatus {
        daemon.poll_menus(now);
        daemon.store.get_agent(id).unwrap().unwrap().status
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_menu_counts_after_its_hold_and_recovers_after_two_samples_without_it() {
        use AgentStatus::{Fresh, NeedsFeedback};
        let (_tmp, daemon, id, pty) = menu_cli("a", Some(Fresh)).await;
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        draw(&pty, "menu").await;
        assert_eq!(status_at(&daemon, &id, at(0)), Fresh);
        assert_eq!(status_at(&daemon, &id, at(4)), Fresh);
        draw(&pty, "blank").await;
        assert_eq!(
            status_at(&daemon, &id, at(5)),
            Fresh,
            "gone within its hold"
        );
        draw(&pty, "menu").await;
        assert_eq!(
            status_at(&daemon, &id, at(6)),
            Fresh,
            "the hold starts over"
        );
        assert_eq!(status_at(&daemon, &id, at(11)), NeedsFeedback);
        draw(&pty, "blank").await;
        assert_eq!(status_at(&daemon, &id, at(12)), NeedsFeedback);
        draw(&pty, "menu").await;
        assert_eq!(status_at(&daemon, &id, at(13)), NeedsFeedback, "redrawn");
        draw(&pty, "blank").await;
        assert_eq!(status_at(&daemon, &id, at(14)), NeedsFeedback);
        assert_eq!(status_at(&daemon, &id, at(15)), Fresh);
        daemon.kill_all();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn client_input_starts_a_menus_hold_over() {
        use AgentStatus::{Fresh, NeedsFeedback};
        let (_tmp, daemon, id, pty) = menu_cli("a", Some(Fresh)).await;
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        draw(&pty, "menu").await;
        for secs in [0, 4, 8, 12] {
            daemon.client_input(&pty.sref, b"x").unwrap();
            assert_eq!(status_at(&daemon, &id, at(secs)), Fresh, "{secs}s");
        }
        assert_eq!(status_at(&daemon, &id, at(16)), Fresh);
        assert_eq!(status_at(&daemon, &id, at(17)), NeedsFeedback);
        daemon.client_input(&pty.sref, b"x").unwrap();
        assert_eq!(status_at(&daemon, &id, at(18)), NeedsFeedback);
        daemon.kill_all();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_menu_that_settled_before_its_row_existed_is_reported_once_it_does() {
        use AgentStatus::{Fresh, NeedsFeedback};
        let (_tmp, daemon, id, pty) = menu_cli("late", None).await;
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        draw(&pty, "menu").await;
        daemon.poll_menus(at(0));
        daemon.poll_menus(at(5));
        seed_agent(&daemon, id.as_str(), "w", None);
        daemon.store.set_agent_status(&id, Fresh).unwrap();
        assert_eq!(status_at(&daemon, &id, at(6)), NeedsFeedback);
        daemon.kill_all();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_menu_that_left_during_adoption_does_not_hold_the_adopted_session() {
        use AgentStatus::Fresh;
        let (_tmp, daemon, id, pty) = menu_cli("warm", None).await;
        let key = (WorktreeId("w".into()), AgentKind::Claude);
        daemon.prewarmed.lock().unwrap().insert(
            key.clone(),
            PrewarmEntry {
                agent_id: id.clone(),
                spawned_at: Instant::now(),
                model: None,
                effort: None,
                buffered_hooks: Vec::new(),
            },
        );
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        draw(&pty, "menu").await;
        daemon.poll_menus(at(0));
        daemon.poll_menus(at(5));
        let adopted = daemon.prewarmed.lock().unwrap().remove(&key).unwrap();
        draw(&pty, "blank").await;
        daemon.poll_menus(at(6));
        daemon.poll_menus(at(7));
        seed_agent(&daemon, id.as_str(), "w", None);
        daemon.store.set_agent_status(&id, Fresh).unwrap();
        for (event, sid) in adopted.buffered_hooks {
            daemon.apply_hook_event(&id, event, sid);
        }
        assert_eq!(status_at(&daemon, &id, at(8)), Fresh);
        assert_eq!(status_at(&daemon, &id, at(9)), Fresh);
        daemon.kill_all();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approve_answers_a_permission_prompt_and_no_other_menu() {
        let (tmp, daemon, id, pty) = heartbeat_session("sleep 30");
        daemon.kill_session(&pty.sref);
        std::fs::write(tmp.path().join("menu"), MENU).unwrap();
        daemon
            .store
            .set_agent_status(&id, AgentStatus::Fresh)
            .unwrap();
        let sref = SessionRef::Agent(id.clone());
        spawn_live(
            &daemon,
            sref.clone(),
            tmp.path(),
            "stty raw -echo; cat menu; exec cat > received",
        );
        let pty = daemon.session(&sref).unwrap();
        screen_until(&pty, |s| s.contains("enter continue")).await;
        let t0 = Instant::now();
        daemon.poll_menus(t0);
        assert_eq!(
            status_at(&daemon, &id, t0 + Duration::from_secs(5)),
            AgentStatus::NeedsFeedback
        );
        let approve = || {
            let row = daemon.store.get_agent(&id).unwrap().unwrap();
            daemon.approve(&id, row.status_changed_at)
        };
        assert!(approve().is_err(), "approved a start-up menu");
        daemon.apply_hook_event(&id, HookEvent::PermissionRequest, None);
        approve().unwrap();
        let received = received_until(&tmp.path().join("received"), |b| b.contains(&b'\r')).await;
        daemon.kill_all();
        assert_eq!(
            received.iter().filter(|b| **b == b'\r').count(),
            1,
            "{received:?}"
        );
    }

    /// The bytes a wake wrote, without the replies the daemon sent to the
    /// fixture's terminal queries, which all start with an escape.
    fn typed_bytes(received: &[u8]) -> String {
        let text = String::from_utf8_lossy(received).into_owned();
        match text.find("[nebula]") {
            Some(at) => text[at..].split('\x1b').next().unwrap().to_owned(),
            None => text.matches('\r').collect(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nothing_the_daemon_types_reaches_a_menu_and_the_wake_follows_it() {
        let (tmp, daemon, lead, pty) = heartbeat_session("sleep 30");
        daemon.kill_session(&pty.sref);
        std::fs::write(tmp.path().join("menu"), MENU).unwrap();
        // A background job reads /dev/null in a non-interactive shell, so the drawing half runs there.
        spawn_live(
            &daemon,
            pty.sref.clone(),
            tmp.path(),
            "stty raw -echo; cat menu; { while [ ! -e go ]; do sleep 0.05; done; printf '\\033[2J\\033[H\\033[?25h❯ '; } & exec cat > received",
        );
        let pty = daemon.session(&pty.sref).unwrap();
        screen_until(&pty, |s| s.contains("enter continue")).await;
        let idle = HookEvent::Notification {
            notification_type: Some("idle_prompt".into()),
        };
        daemon.apply_hook_event(&lead, idle, None);
        let revision = daemon
            .store
            .get_agent(&lead)
            .unwrap()
            .unwrap()
            .status_changed_at;
        let nudge = daemon
            .submit_line(&lead, &pty, "nudge", FeedbackPolicy::Skip)
            .await;
        assert!(matches!(nudge, Err(Undelivered::Superseded)), "{nudge:?}");
        let branch = daemon
            .store
            .get_worktree(&WorktreeId("w".into()))
            .unwrap()
            .unwrap()
            .branch;
        let collected = daemon
            .collect_input(&lead, &WorktreeId("w".into()), &branch, revision, b"\r")
            .unwrap_err();
        assert!(collected.to_string().contains("menu"), "{collected:#}");
        let child = seed_child(&daemon, &lead, "child");
        daemon.apply_hook_event(&child, HookEvent::Stop, None);
        tokio::time::sleep(PARENT_WAKE_WINDOW + Duration::from_millis(1500)).await;
        let log = tmp.path().join("received");
        let before = std::fs::read(&log).unwrap_or_default();
        let held = daemon.held_wakes().len();
        std::fs::write(tmp.path().join("go"), "").unwrap();
        let after = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let text = typed_bytes(&std::fs::read(&log).unwrap_or_default());
                if text.starts_with("[nebula]") && text.ends_with('\r') {
                    break text;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        daemon.kill_all();
        assert_eq!(typed_bytes(&before), "", "typed into the menu");
        assert_eq!(held, 1);
        assert_eq!(
            after.expect("the wake was lost"),
            "[nebula] worker \"child\" finished — nebula agent read child\r"
        );
    }

    const WAKE: &str = "[nebula] worker \"child\" finished — nebula agent read child";
    const DRAFT: &str = "please wait";

    /// A lead whose CLI opened a menu over a wake's text before its Enter.
    struct CaughtWake {
        _bin: tempfile::TempDir,
        tmp: tempfile::TempDir,
        daemon: Arc<Daemon>,
        lead: AgentId,
        pty: Arc<PtySession>,
    }

    impl CaughtWake {
        /// `hook`: the CLI reports the menu as a permission request.
        async fn open(mode: &str, hook: bool) -> Self {
            Self::open_with(mode, hook, &["child"], WAKE).await
        }

        async fn open_with(mode: &str, hook: bool, children: &[&str], wake: &str) -> Self {
            let (_bin, tmp, daemon, lead, pty) = composer_session(0, true, mode, "");
            screen_until(&pty, |s| s.contains('›') || s.contains("input:")).await;
            daemon.apply_hook_event(&lead, HookEvent::Stop, None);
            for name in children {
                let child = seed_child(&daemon, &lead, name);
                daemon.apply_hook_event(&child, HookEvent::Stop, None);
            }
            let caught = Self {
                _bin,
                tmp,
                daemon,
                lead,
                pty,
            };
            caught.input_until(|input| input == wake).await;
            if hook {
                caught.hook(HookEvent::PermissionRequest);
            }
            screen_until(&caught.pty, |s| s.contains("enter confirm")).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(caught.input(), wake, "typed into the menu");
            caught
        }

        fn hook(&self, event: HookEvent) {
            self.daemon.apply_hook_event(&self.lead, event, None);
        }

        fn child_starts_again(&self, name: &str) {
            self.daemon
                .apply_hook_event(&AgentId(name.into()), HookEvent::UserPromptSubmit, None);
        }

        /// The wake is over, and the CLI read `input` and was given `submitted`.
        async fn ends_with(self, input: &str, submitted: &str) {
            tokio::time::sleep(Duration::from_secs(3)).await;
            self.queue_empties().await;
            self.daemon.kill_session(&self.pty.sref);
            assert_eq!(self.input(), input);
            assert_eq!(received(&self.tmp, "submitted"), submitted);
        }

        /// A wake leaves the queue once the CLI showed it took the line, or
        /// 5 s after an Enter whose line never got on screen.
        async fn queue_empties(&self) {
            let emptied = tokio::time::timeout(Duration::from_secs(10), async {
                while !self.daemon.held_wakes().is_empty() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            assert!(emptied.await.is_ok(), "{:?}", self.daemon.held_wakes());
        }

        fn key(&self, data: &str) {
            self.daemon
                .client_input(&self.pty.sref, data.as_bytes())
                .unwrap();
        }

        fn approve(&self) {
            let row = self.daemon.store.get_agent(&self.lead).unwrap().unwrap();
            self.daemon
                .approve(&self.lead, row.status_changed_at)
                .unwrap();
        }

        fn input(&self) -> String {
            received(&self.tmp, "input")
        }

        async fn input_until(&self, matches: impl Fn(&str) -> bool) {
            let reached = tokio::time::timeout(Duration::from_secs(6), async {
                while !matches(&self.input()) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            assert!(reached.await.is_ok(), "input stayed {:?}", self.input());
        }

        /// The wake waits on the queue while the input stays `input`.
        async fn stays_queued(&self, input: &str) {
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert_eq!(self.input(), input);
            let held = self.daemon.store.held_wakes().unwrap();
            let states: Vec<_> = held.into_iter().map(|(_, _, state)| state).collect();
            assert_eq!(states, [WakeState::Settled]);
        }

        async fn delivered_once(self, input: &str) {
            self.input_until(|now| now.len() >= input.len()).await;
            self.queue_empties().await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            self.daemon.kill_session(&self.pty.sref);
            assert_eq!(self.input(), input);
            assert_eq!(received(&self.tmp, "submitted"), format!("{WAKE}\n"));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_left_whole_by_an_approved_request_gets_its_one_enter() {
        for mode in ["menu-keep", "menu-late"] {
            let caught = CaughtWake::open(mode, true).await;
            caught.approve();
            tokio::time::sleep(Duration::from_millis(200)).await;
            caught.hook(HookEvent::Stop);
            caught.delivered_once(&format!("{WAKE}\r\r")).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_draft_that_replaced_a_wake_after_an_approval_is_left_alone() {
        let caught = CaughtWake::open("menu-keep", true).await;
        caught.approve();
        caught.hook(HookEvent::Stop);
        tokio::time::sleep(Duration::from_millis(250)).await;
        caught.key(&format!("\x15{DRAFT}"));
        let drafted = format!("{WAKE}\r\x15{DRAFT}");
        caught.stays_queued(&drafted).await;
        caught.key("\x15");
        caught
            .delivered_once(&format!("{drafted}\x15{WAKE}\r"))
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_draft_begun_after_a_menu_lost_the_wake_is_left_alone() {
        let caught = CaughtWake::open("menu-drop", false).await;
        caught.key("\r");
        tokio::time::sleep(Duration::from_millis(250)).await;
        caught.key(DRAFT);
        let drafted = format!("{WAKE}\r{DRAFT}");
        caught.stays_queued(&drafted).await;
        caught.key("\x15");
        caught
            .delivered_once(&format!("{drafted}\x15{WAKE}\r"))
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_a_menu_lost_is_typed_again_into_the_empty_input() {
        let caught = CaughtWake::open("menu-drop", false).await;
        caught.key("\r");
        caught.delivered_once(&format!("{WAKE}\r{WAKE}\r")).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_the_user_submitted_after_an_approval_is_not_typed_again() {
        let caught = CaughtWake::open("menu-keep", true).await;
        caught.approve();
        caught.hook(HookEvent::Stop);
        tokio::time::sleep(Duration::from_millis(250)).await;
        caught.key("\r");
        caught.input_until(|input| input.ends_with("\r\r")).await;
        caught.hook(HookEvent::UserPromptSubmit);
        caught.hook(HookEvent::Stop);
        caught
            .ends_with(&format!("{WAKE}\r\r"), &format!("{WAKE}\n"))
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_a_menu_lost_skips_a_child_that_started_again_behind_a_draft() {
        let caught = CaughtWake::open("menu-drop", false).await;
        caught.key("\r");
        tokio::time::sleep(Duration::from_millis(250)).await;
        caught.key(DRAFT);
        let drafted = format!("{WAKE}\r{DRAFT}");
        caught.stays_queued(&drafted).await;
        caught.child_starts_again("child");
        caught.key("\x15");
        caught.ends_with(&format!("{drafted}\x15"), "").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_line_that_went_stale_under_a_menu_is_cleared() {
        let caught = CaughtWake::open("menu-keep", false).await;
        caught.child_starts_again("child");
        caught.key("\r");
        caught.ends_with(&format!("{WAKE}\r\x15"), "").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wake_left_by_a_menu_names_only_the_children_still_settled() {
        let both =
            "[nebula] 2 workers settled: \"a\" finished, \"b\" finished — nebula agent read a";
        let one = "[nebula] worker \"b\" finished — nebula agent read b";
        for (mode, clear) in [("menu-keep", "\x15"), ("menu-drop", "")] {
            let caught = CaughtWake::open_with(mode, false, &["a", "b"], both).await;
            caught.child_starts_again("a");
            caught.key("\r");
            caught
                .ends_with(&format!("{both}\r{clear}{one}\r"), &format!("{one}\n"))
                .await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_input_that_cannot_be_read_after_a_menu_gets_nothing() {
        let caught = CaughtWake::open("menu-bare", false).await;
        caught.key("\r");
        caught.stays_queued(&format!("{WAKE}\r")).await;
        caught.daemon.kill_session(&caught.pty.sref);
    }

    #[tokio::test]
    async fn a_send_withholds_its_enter_from_a_menu_its_text_met() {
        let (_bin, tmp, daemon, id, pty) = composer_session(0, true, "menu-bare", "");
        screen_until(&pty, |s| s.contains("input:")).await;
        let kind = send_kind(&daemon, &id, &pty, "hello", false, false).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(kind, "unconfirmed");
        assert_eq!(received(&tmp, "input"), "hello");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paste_larger_than_the_input_queue_reaches_a_slow_reader_whole() {
        let (tmp, daemon, _id, pty) =
            heartbeat_session("stty raw -echo; printf ready; sleep 1; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        let paste = [b"\x1b[200~".as_slice(), &[b'x'; 64 * 1024], b"\x1b[201~"].concat();
        let written = tokio::task::spawn_blocking({
            let (daemon, sref, paste) = (daemon.clone(), pty.sref.clone(), paste.clone());
            move || daemon.client_input(&sref, &paste)
        })
        .await
        .unwrap();
        let received =
            received_until(&tmp.path().join("received"), |b| b.len() >= paste.len()).await;
        daemon.kill_session(&pty.sref);
        written.unwrap();
        assert_eq!(received, paste);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_line_cut_short_by_a_stalled_reader_is_reported_as_partial() {
        let (tmp, daemon, id, pty) = heartbeat_session(
            "stty raw -echo; printf ready; until [ -e go ]; do sleep 0.05; done; dd bs=1 count=100 of=/dev/null 2>/dev/null; printf drained; exec sleep 60",
        );
        screen_until(&pty, |s| s.contains("ready")).await;
        while pty.type_input(b"x").is_ok() {}
        std::fs::write(tmp.path().join("go"), "").unwrap();
        screen_until(&pty, |s| s.contains("drained")).await;
        let result = daemon
            .submit_line(&id, &pty, &"y".repeat(400), FeedbackPolicy::Skip)
            .await;
        daemon.kill_session(&pty.sref);
        assert!(matches!(result, Err(Undelivered::Partial(_))), "{result:?}");
    }

    #[tokio::test]
    async fn a_dialog_opened_after_wake_eligibility_receives_no_wake_bytes() {
        let (tmp, daemon, parent, pty) =
            heartbeat_session("stty raw -echo; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        seed_agent(&daemon, "child", "w", None);
        daemon
            .store
            .set_agent_status(&AgentId("child".into()), AgentStatus::Finished)
            .unwrap();
        let now = tokio::time::Instant::now();
        daemon.ready_session(&parent, &pty, now).await.unwrap();
        daemon.apply_hook_event(&parent, HookEvent::PermissionRequest, None);
        let wake = || {
            daemon.submit_wake(
                &parent,
                &pty,
                vec![edge("child", AgentStatus::Finished, None)],
                now,
            )
        };
        let during = wake().await;
        assert!(
            matches!(
                during.as_ref().map_err(|e| e.downcast_ref()),
                Err(Some(Undelivered::NotReady))
            ),
            "{during:?}"
        );
        let log = tmp.path().join("received");
        daemon.client_input(&pty.sref, b"!").unwrap();
        assert_eq!(received_until(&log, |b| b.contains(&b'!')).await, b"!");
        daemon.apply_hook_event(&parent, HookEvent::UserPromptSubmit, None);
        let (_, after) = tokio::join!(received_until(&log, |b| b.ends_with(b"\r")), wake());
        daemon.kill_session(&pty.sref);
        assert!(std::fs::read(&log).unwrap().starts_with(b"!"));
        assert!(
            !matches!(
                after.as_ref().map_err(|e| e.downcast_ref()),
                Err(Some(Undelivered::NotReady))
            ),
            "{after:?}"
        );
    }

    #[tokio::test]
    async fn a_wake_waiting_for_feedback_is_the_only_line_submitted() {
        let (tmp, daemon, id, pty) = heartbeat_session("cat > received");
        daemon.apply_hook_event(&id, HookEvent::PermissionRequest, None);
        let (wake, kick) = tokio::join!(
            biased;
            daemon.submit_line(&id, &pty, "wake", FeedbackPolicy::Wait),
            async {
                daemon.apply_hook_event(&id, HookEvent::UserPromptSubmit, None);
                daemon.submit_line(&id, &pty, "kick", FeedbackPolicy::Skip).await
            }
        );
        assert_eq!(
            std::fs::read(tmp.path().join("received")).unwrap(),
            b"wake\n"
        );
        wake.unwrap();
        assert!(matches!(kick, Err(Undelivered::Superseded)), "{kick:?}");
        daemon.kill_session(&pty.sref);
    }

    #[tokio::test]
    async fn a_feedback_dialog_between_wake_frames_withholds_enter_even_after_it_closes() {
        let (tmp, daemon, id, pty) =
            heartbeat_session("stty -icanon; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        let (wake, ()) = tokio::join!(
            daemon.submit_line(&id, &pty, "wake", FeedbackPolicy::Wait),
            async {
                screen_until(&pty, |s| s.contains("wake")).await;
                daemon.apply_hook_event(&id, HookEvent::PermissionRequest, None);
                daemon.apply_hook_event(&id, HookEvent::UserPromptSubmit, None);
            }
        );
        assert_eq!(std::fs::read(tmp.path().join("received")).unwrap(), b"wake");
        assert!(matches!(wake, Err(Undelivered::Enter(_))), "{wake:?}");
        daemon.kill_session(&pty.sref);
    }

    #[tokio::test]
    async fn heartbeat_restart_never_types_into_a_replacement_pty() {
        use crate::heartbeat_actions::{act, Ledger, Policy};
        use nebula_core::heartbeat::{Checkpoint, CheckpointState, HeartbeatReport, Queue};
        let daemon = test_daemon_with(DaemonOverrides {
            agent_cmd: Some("sleep 60".into()),
            ..DaemonOverrides::default()
        });
        let (_repo_dir, repo, daemon, _, wt) = primary_with_feat_on(daemon).await;
        let id = AgentId("lead".into());
        seed_agent(&daemon, id.as_str(), wt.id.as_str(), None);
        let sref = SessionRef::Agent(id.clone());
        let mut report = HeartbeatReport::default();
        report.checkpoints.push(Checkpoint {
            session_id: Some(id),
            queue: Some(Queue::Open),
            state: CheckpointState::Dead,
            ..Checkpoint::default()
        });
        let replace = async {
            let original = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(pty) = daemon.remove_session(&sref) {
                        break pty;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("heartbeat did not restart the session");
            spawn_live(&daemon, sref.clone(), &repo, "cat > replacement");
            original
        };
        let mut ledger = Ledger::default();
        let policy = Policy {
            restart_wait: Duration::from_secs(1),
            ..Policy::from_env()
        };
        let workers = Default::default();
        let (_, original) = tokio::join!(
            act(&daemon, &mut ledger, &policy, &mut report, &workers),
            replace
        );
        original.kill();
        daemon.kill_session(&sref);
        assert_eq!(report.checkpoints[0].last_action, None);
        assert!(std::fs::read(repo.join("replacement"))
            .unwrap_or_default()
            .is_empty());
    }

    #[tokio::test]
    async fn heartbeat_records_nothing_when_a_dead_session_is_alive_again() {
        use crate::heartbeat_actions::{act, Ledger, Policy};
        use nebula_core::heartbeat::{Checkpoint, CheckpointState, HeartbeatReport, Queue};
        let (_tmp, daemon, id, pty) = heartbeat_session("exec sleep 60");
        let mut report = HeartbeatReport::default();
        report.checkpoints.push(Checkpoint {
            session_id: Some(id),
            queue: Some(Queue::Open),
            state: CheckpointState::Dead,
            ..Checkpoint::default()
        });
        act(
            &daemon,
            &mut Ledger::default(),
            &Policy::from_env(),
            &mut report,
            &Default::default(),
        )
        .await;
        daemon.kill_session(&pty.sref);
        assert_eq!(report.checkpoints[0].last_action, None);
    }

    #[tokio::test]
    async fn heartbeat_revives_no_session_that_never_ran_or_changed_status_recently() {
        use crate::heartbeat_actions::{act, Ledger, Policy};
        use nebula_core::heartbeat::{Checkpoint, CheckpointState, HeartbeatReport, Queue};
        let daemon = test_daemon_with(DaemonOverrides {
            agent_cmd: Some("sleep 60".into()),
            ..DaemonOverrides::default()
        });
        let (_tmp, _repo, daemon, _, wt) = primary_with_feat_on(daemon).await;
        let id = AgentId("lead".into());
        seed_agent(&daemon, id.as_str(), wt.id.as_str(), None);
        let policy = Policy::from_env();
        for status in [AgentStatus::Fresh, AgentStatus::Finished] {
            daemon.store.set_agent_status(&id, status).unwrap();
            let mut report = HeartbeatReport::default();
            report.checkpoints.push(Checkpoint {
                session_id: Some(id.clone()),
                queue: Some(Queue::Open),
                state: CheckpointState::Dead,
                ..Checkpoint::default()
            });
            act(
                &daemon,
                &mut Ledger::default(),
                &policy,
                &mut report,
                &Default::default(),
            )
            .await;
            let revived = daemon.remove_session(&SessionRef::Agent(id.clone()));
            if let Some(pty) = &revived {
                pty.kill();
            }
            assert!(revived.is_none(), "{status:?} session was revived");
            assert_eq!(report.checkpoints[0].last_action, None, "{status:?}");
        }
    }

    #[tokio::test]
    async fn heartbeat_keeps_its_ledger_through_a_pass_that_could_not_read_the_registry() {
        use crate::heartbeat_actions::{act, Inputs, Ledger, Policy};
        use nebula_core::heartbeat::{Checkpoint, CheckpointState, HeartbeatReport, Queue};
        let (tmp, daemon, id, pty) = heartbeat_session("cat > received");
        let idle = || {
            let mut report = HeartbeatReport::default();
            report.checkpoints.push(Checkpoint {
                session_id: Some(id.clone()),
                queue: Some(Queue::Open),
                state: CheckpointState::Idle,
                idle_since_ms: Some(0),
                ..Checkpoint::default()
            });
            report
        };
        let mut inputs = Inputs::default();
        let changed = daemon
            .store
            .set_agent_status(&id, AgentStatus::Finished)
            .unwrap();
        inputs.revisions.insert(id.clone(), changed);
        let failed = Inputs {
            registry_failed: true,
            ..Inputs::default()
        };
        let mut ledger = Ledger::default();
        let policy = Policy::from_env();
        act(&daemon, &mut ledger, &policy, &mut idle(), &inputs).await;
        act(
            &daemon,
            &mut ledger,
            &policy,
            &mut HeartbeatReport::default(),
            &failed,
        )
        .await;
        let mut after = idle();
        act(&daemon, &mut ledger, &policy, &mut after, &inputs).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(after.checkpoints[0].last_action, None);
        let received = std::fs::read_to_string(tmp.path().join("received")).unwrap();
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[test]
    fn heartbeat_contract_names_its_running_namesake_and_reports_an_ambiguous_one() {
        use crate::heartbeat_actions::workers;
        use nebula_core::heartbeat::{Checkpoint, HeartbeatReport, Queue};
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("registry.db");
        let daemon = Daemon::new(
            Arc::new(Store::open(&db).unwrap()),
            HookEnv {
                port: 0,
                token: String::new(),
            },
        );
        seed_projects(&daemon, &["p"]);
        seed_worktree(&daemon, "p", "w", tmp.path().to_str().unwrap(), true);
        for id in ["a-finished", "b-running"] {
            seed_agent(&daemon, id, "w", None);
            daemon
                .store
                .rename_agent(&AgentId(id.into()), "worker")
                .unwrap();
        }
        let earlier = AgentId("a-finished".into());
        daemon
            .store
            .set_agent_status(&earlier, AgentStatus::Finished)
            .unwrap();
        std::fs::create_dir_all(tmp.path().join("prompts")).unwrap();
        std::fs::write(
            tmp.path().join("prompts/01-contract.md"),
            "Session: worker\nBudget: 5\n",
        )
        .unwrap();
        let mut report = HeartbeatReport::default();
        report.checkpoints.push(Checkpoint {
            path: tmp.path().join("orchestration.md").display().to_string(),
            project_id: ProjectId("p".into()),
            session_id: Some(AgentId("lead".into())),
            queue: Some(Queue::Open),
            ..Checkpoint::default()
        });
        let path = report.checkpoints[0].path.clone();
        let observed = daemon.store.load_tree().unwrap();
        daemon
            .store
            .set_agent_status(&earlier, AgentStatus::Running)
            .unwrap();
        let ambiguous = daemon.store.load_tree().unwrap();
        rusqlite::Connection::open(db)
            .unwrap()
            .execute("ALTER TABLE projects RENAME TO unavailable", [])
            .unwrap();
        let named =
            |report: &mut HeartbeatReport, snapshot: &crate::store::TreeRows| -> Vec<String> {
                workers(&snapshot.1, &snapshot.2, report)
                    .get(&path)
                    .into_iter()
                    .flatten()
                    .map(|w| w.id.to_string())
                    .collect()
            };
        assert_eq!(named(&mut report, &observed), ["b-running"]);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(named(&mut report, &ambiguous).is_empty());
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    }

    #[tokio::test]
    async fn heartbeat_restart_waits_for_the_live_composer_not_a_transcript_prompt() {
        use crate::heartbeat_actions::{act, Ledger, Policy};
        use nebula_core::heartbeat::{
            ActionOutcome, Checkpoint, CheckpointState, HeartbeatReport, Queue,
        };
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("resume");
        std::fs::write(
            &script,
            "printf '> earlier prompt\\r\\nresuming\\r\\n'; exec cat > typed",
        )
        .unwrap();
        let daemon = test_daemon_with(DaemonOverrides {
            agent_cmd: Some(format!("sh {}", script.display())),
            ..DaemonOverrides::default()
        });
        let (_repo_dir, repo, daemon, _, wt) = primary_with_feat_on(daemon).await;
        let id = AgentId("lead".into());
        seed_agent(&daemon, id.as_str(), wt.id.as_str(), None);
        daemon
            .store
            .set_agent_status(&id, AgentStatus::Finished)
            .unwrap();
        let mut report = HeartbeatReport::default();
        report.checkpoints.push(Checkpoint {
            session_id: Some(id.clone()),
            queue: Some(Queue::Open),
            state: CheckpointState::Dead,
            ..Checkpoint::default()
        });
        let policy = Policy {
            restart_wait: Duration::from_secs(1),
            revive_grace: Duration::ZERO,
            ..Policy::from_env()
        };
        act(
            &daemon,
            &mut Ledger::default(),
            &policy,
            &mut report,
            &Default::default(),
        )
        .await;
        daemon.kill_session(&SessionRef::Agent(id));
        assert!(std::fs::read(repo.join("typed"))
            .unwrap_or_default()
            .is_empty());
        assert!(matches!(
            report.checkpoints[0].last_action.as_ref().unwrap().outcome,
            ActionOutcome::Partial { .. }
        ));
    }

    #[tokio::test]
    async fn every_spawned_child_loses_the_infisical_bootstrap_vars_with_the_vault_on_or_off() {
        std::env::set_var("INFISICAL_NEBULA_SCRUB_PROBE", "bootstrap");
        let mut seen = Vec::new();
        for enabled in [false, true] {
            let (_tmp, repo, daemon, _pid, primary) =
                primary_with_feat_on(test_daemon_with(DaemonOverrides {
                    agent_cmd: Some("sh flags".into()),
                    secrets: Some(crate::secrets::SecretsConfig {
                        enabled,
                        ..Default::default()
                    }),
                    ..DaemonOverrides::default()
                }))
                .await;
            std::fs::write(
                repo.join("flags"),
                "echo probe=${INFISICAL_NEBULA_SCRUB_PROBE+present}, agent=${NEBULA_AGENT_ID+present}, end",
            )
            .unwrap();
            seed_agent(&daemon, "lead", primary.id.as_str(), None);
            let pty = daemon
                .ensure_session(&SessionRef::Agent(AgentId("lead".into())), 80, 24)
                .unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let text = loop {
                let text = String::from_utf8_lossy(&pty.snapshot(None).1).into_owned();
                if text.contains(", end") || std::time::Instant::now() > deadline {
                    break text;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            assert!(
                text.contains("agent=present,"),
                "vault {enabled}: no flags line"
            );
            seen.push((enabled, text.contains("probe=present,")));
        }
        assert_eq!(seen, [(false, false), (true, false)]);
    }

    #[tokio::test]
    async fn heartbeat_predicate_runs_outside_the_delivery_lock() {
        let (_tmp, daemon, id, pty) = heartbeat_session("cat > received");
        let free = std::sync::atomic::AtomicBool::new(false);
        daemon
            .submit_line_if(&id, &pty, "kick", FeedbackPolicy::Skip, || {
                free.store(
                    daemon.status_delivery.try_lock().is_ok(),
                    std::sync::atomic::Ordering::SeqCst,
                );
                Ok(Gate::Open)
            })
            .await
            .unwrap();
        daemon.kill_session(&pty.sref);
        assert!(free.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn heartbeat_drops_a_delivery_when_output_follows_its_predicate() {
        let (tmp, daemon, id, pty) = heartbeat_session("cat > received");
        let changed = daemon
            .store
            .get_agent(&id)
            .unwrap()
            .unwrap()
            .status_changed_at;
        let result = daemon
            .submit_line_if(&id, &pty, "kick", FeedbackPolicy::Skip, || {
                let seen = Seen {
                    end_seq: pty.end_seq(),
                    status_changed_at: changed,
                    screen_bound: true,
                    related: Related::None,
                };
                pty.write_input(b"x").unwrap();
                for _ in 0..100 {
                    if pty.end_seq() != seen.end_seq {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(Gate::Held(seen))
            })
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        daemon.kill_session(&pty.sref);
        assert!(matches!(result, Err(Undelivered::Superseded)), "{result:?}");
        assert!(std::fs::read(tmp.path().join("received"))
            .unwrap_or_default()
            .is_empty());
    }

    #[tokio::test]
    async fn heartbeat_drops_a_continue_when_a_child_starts_after_its_predicate() {
        use crate::heartbeat_actions::Predicate;
        let (tmp, daemon, id, pty) =
            heartbeat_session("stty -icanon; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        let changed = daemon
            .store
            .set_agent_status(&id, AgentStatus::Finished)
            .unwrap();
        let child = AgentId("child".into());
        daemon
            .store
            .insert_agent(&Agent {
                id: child.clone(),
                spawned_by: Some(id.clone()),
                ..daemon.store.get_agent(&id).unwrap().unwrap()
            })
            .unwrap();
        let child_session = SessionRef::Agent(child.clone());
        spawn_live(&daemon, child_session.clone(), tmp.path(), "cat");
        let result = daemon
            .submit_line_if(&id, &pty, "kick", FeedbackPolicy::Skip, || {
                let gate = Predicate::Idle(changed).gate(&daemon, &id, &pty)?;
                daemon.apply_hook_event(&child, HookEvent::UserPromptSubmit, None);
                Ok(gate)
            })
            .await;
        daemon.kill_session(&child_session);
        daemon.kill_session(&pty.sref);
        assert!(std::fs::read(tmp.path().join("received"))
            .unwrap()
            .is_empty());
        assert!(matches!(result, Err(Undelivered::Superseded)), "{result:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn heartbeat_drops_a_continue_when_a_pi_child_draws_working_before_text() {
        use crate::heartbeat_actions::Predicate;
        let (tmp, daemon, id, pty) =
            heartbeat_session("stty raw -echo; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        let changed = daemon
            .store
            .set_agent_status(&id, AgentStatus::Finished)
            .unwrap();
        let child = AgentId("child".into());
        daemon
            .store
            .insert_agent(&Agent {
                id: child.clone(),
                kind: AgentKind::Pi,
                spawned_by: Some(id.clone()),
                ..daemon.store.get_agent(&id).unwrap().unwrap()
            })
            .unwrap();
        let session = SessionRef::Agent(child);
        spawn_live(
            &daemon,
            session.clone(),
            tmp.path(),
            "read x; printf 'Working (1s • esc to interrupt)'; exec cat",
        );
        let child_pty = daemon.session(&session).unwrap();
        let result = daemon
            .submit_line_if(&id, &pty, "kick", FeedbackPolicy::Skip, || {
                let gate = Predicate::Idle(changed).gate(&daemon, &id, &pty)?;
                child_pty.write_input(b"start\r")?;
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(screen_until(&child_pty, |s| {
                        s.contains("Working (1s • esc to interrupt)")
                    }))
                });
                Ok(gate)
            })
            .await;
        daemon.kill_session(&session);
        daemon.kill_session(&pty.sref);
        assert!(std::fs::read(tmp.path().join("received"))
            .unwrap()
            .is_empty());
        assert!(matches!(result, Err(Undelivered::Superseded)), "{result:?}");
    }

    #[tokio::test]
    async fn heartbeat_submits_its_continue_when_a_child_changes_between_text_and_enter() {
        use crate::heartbeat_actions::Predicate;
        for events in [
            &[HookEvent::UserPromptSubmit][..],
            &[HookEvent::UserPromptSubmit, HookEvent::Stop][..],
        ] {
            let (tmp, daemon, id, pty) =
                heartbeat_session("stty -icanon; printf ready; exec cat > received");
            screen_until(&pty, |s| s.contains("ready")).await;
            let changed = daemon
                .store
                .set_agent_status(&id, AgentStatus::Finished)
                .unwrap();
            let child = AgentId("child".into());
            daemon
                .store
                .insert_agent(&Agent {
                    id: child.clone(),
                    spawned_by: Some(id.clone()),
                    ..daemon.store.get_agent(&id).unwrap().unwrap()
                })
                .unwrap();
            let child_session = SessionRef::Agent(child.clone());
            spawn_live(&daemon, child_session.clone(), tmp.path(), "cat");
            let log = tmp.path().join("received");
            let (result, ()) = tokio::join!(
                daemon.submit_line_if(&id, &pty, "kick", FeedbackPolicy::Skip, || {
                    Predicate::Idle(changed).gate(&daemon, &id, &pty)
                }),
                async {
                    tokio::time::timeout(Duration::from_secs(3), async {
                        while std::fs::read(&log).unwrap_or_default() != b"kick" {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .expect("the text frame reached the PTY");
                    for event in events {
                        daemon.apply_hook_event(&child, event.clone(), None);
                    }
                }
            );
            daemon
                .submit_line(&id, &pty, "wake", FeedbackPolicy::Skip)
                .await
                .ok();
            daemon.kill_session(&child_session);
            daemon.kill_session(&pty.sref);
            assert!(
                !matches!(result, Err(Undelivered::Superseded)),
                "{events:?}: {result:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&log).unwrap(),
                "kick\nwake\n",
                "{events:?}"
            );
        }
    }

    #[tokio::test]
    async fn heartbeat_drops_a_budget_note_when_the_worker_finishes_after_its_predicate() {
        use crate::heartbeat_actions::Predicate;
        let (tmp, daemon, id, pty) =
            heartbeat_session("stty -icanon; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        seed_agent(&daemon, "worker", "w", None);
        let worker = AgentId("worker".into());
        let result = daemon
            .submit_line_if(&id, &pty, "note", FeedbackPolicy::Skip, || {
                let gate = Predicate::Budget(&worker).gate(&daemon, &id, &pty)?;
                daemon
                    .store
                    .set_agent_status(&worker, AgentStatus::Finished)?;
                Ok(gate)
            })
            .await;
        daemon.kill_session(&pty.sref);
        assert!(std::fs::read(tmp.path().join("received"))
            .unwrap()
            .is_empty());
        assert!(matches!(result, Err(Undelivered::Superseded)), "{result:?}");
    }

    fn idle_report(id: &AgentId) -> nebula_core::heartbeat::HeartbeatReport {
        use nebula_core::heartbeat::{Checkpoint, CheckpointState, HeartbeatReport, Queue};
        let mut report = HeartbeatReport::default();
        report.checkpoints.push(Checkpoint {
            session_id: Some(id.clone()),
            queue: Some(Queue::Open),
            state: CheckpointState::Idle,
            idle_since_ms: Some(0),
            ..Checkpoint::default()
        });
        report
    }

    async fn screen_until(pty: &PtySession, shows: impl Fn(&str) -> bool) {
        let mut screens = pty.screen_updates();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if screens.changed().is_some_and(|s| shows(&s.contents())) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("screen never showed the expected text");
    }

    async fn received_until(path: &Path, matches: impl Fn(&[u8]) -> bool) -> Vec<u8> {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let bytes = std::fs::read(path).unwrap_or_default();
                if matches(&bytes) {
                    return bytes;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("PTY did not receive expected input")
    }

    fn finished_revisions(daemon: &Daemon, id: &AgentId) -> crate::heartbeat_actions::Inputs {
        let changed = daemon
            .store
            .set_agent_status(id, AgentStatus::Finished)
            .unwrap();
        crate::heartbeat_actions::Inputs {
            revisions: [(id.clone(), changed)].into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn heartbeat_skips_attached_client_input_until_the_next_status_change() {
        use crate::heartbeat_actions::{act, Ledger, Policy};
        use nebula_core::heartbeat::ActionOutcome;
        let (tmp, daemon, id, pty) = heartbeat_session(
            "stty -echo; printf ready; read x; stty echo; touch accepted; exec cat > received",
        );
        screen_until(&pty, |s| s.contains("ready")).await;
        daemon.note_attached(&pty.sref);
        let inputs = finished_revisions(&daemon, &id);
        daemon.client_input(&pty.sref, b"user\r").unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !tmp.path().join("accepted").exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut ledger = Ledger::default();
        let policy = Policy::from_env();
        let mut drafting = idle_report(&id);
        act(&daemon, &mut ledger, &policy, &mut drafting, &inputs).await;
        daemon.apply_hook_event(&id, HookEvent::UserPromptSubmit, None);
        let inputs = finished_revisions(&daemon, &id);
        let mut cleared = idle_report(&id);
        act(&daemon, &mut ledger, &policy, &mut cleared, &inputs).await;
        daemon.kill_session(&pty.sref);
        let outcome = |report: &nebula_core::heartbeat::HeartbeatReport| {
            report.checkpoints[0].last_action.clone().map(|a| a.outcome)
        };
        assert!(
            matches!(outcome(&drafting), Some(ActionOutcome::Skipped { .. })),
            "{:?}",
            outcome(&drafting)
        );
        assert_eq!(outcome(&cleared), Some(ActionOutcome::Sent));
        let received = std::fs::read_to_string(tmp.path().join("received")).unwrap();
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_attached_paste_straddling_stop_gets_no_enter_from_the_heartbeat() {
        let (tmp, daemon, id, pty) = heartbeat_session(
            "stty raw -echo; printf ready; until [ -e go ]; do sleep 0.05; done; exec cat > received",
        );
        screen_until(&pty, |s| s.contains("ready")).await;
        daemon.note_attached(&pty.sref);
        let paste = vec![b'x'; 1024 * 1024];
        let pasting = tokio::task::spawn_blocking({
            let (daemon, sref, paste) = (daemon.clone(), pty.sref.clone(), paste.clone());
            move || daemon.client_input(&sref, &paste)
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!pasting.is_finished(), "the paste never stalled");
        daemon.apply_status_effects(&id, vec![Effect::SetStatus(AgentStatus::Finished)]);
        std::fs::write(tmp.path().join("go"), "").unwrap();
        pasting.await.unwrap().unwrap();
        let changed = daemon
            .store
            .get_agent(&id)
            .unwrap()
            .unwrap()
            .status_changed_at;
        let result = daemon
            .submit_line_if(&id, &pty, "kick", FeedbackPolicy::Skip, || {
                Ok(Gate::Held(Seen {
                    end_seq: pty.end_seq(),
                    status_changed_at: changed,
                    screen_bound: false,
                    related: Related::None,
                }))
            })
            .await;
        let log = tmp.path().join("received");
        received_until(&log, |b| b.len() >= paste.len()).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let received = std::fs::read(&log).unwrap();
        daemon.kill_session(&pty.sref);
        assert!(
            !received.contains(&b'\r'),
            "the heartbeat submitted the paste"
        );
        assert!(matches!(result, Err(Undelivered::Attached)), "{result:?}");
    }

    #[tokio::test]
    async fn heartbeat_withholds_budget_enter_after_a_client_edit_and_stop() {
        use crate::heartbeat_actions::Predicate;
        let (tmp, daemon, id, pty) =
            heartbeat_session("stty raw -echo; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        seed_agent(&daemon, "worker", "w", None);
        let worker = AgentId("worker".into());
        daemon.note_attached(&pty.sref);
        daemon.apply_hook_event(&id, HookEvent::UserPromptSubmit, None);
        let log = tmp.path().join("received");
        let (result, ()) = tokio::join!(
            daemon.submit_line_if(&id, &pty, "budget note", FeedbackPolicy::Skip, || {
                Predicate::Budget(&worker).gate(&daemon, &id, &pty)
            }),
            async {
                received_until(&log, |s| s == b"budget note").await;
                daemon.client_input(&pty.sref, b" draft").unwrap();
                daemon.apply_hook_event(&id, HookEvent::Stop, None);
            }
        );
        let bytes = received_until(&log, |s| s.starts_with(b"budget note draft")).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(bytes, b"budget note draft");
        assert!(
            matches!(result, Err(Undelivered::Enter(_) | Undelivered::Attached)),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn heartbeat_stops_before_enter_when_an_attached_client_edits_mid_submission() {
        use crate::heartbeat_actions::{act, Ledger, Policy};
        use nebula_core::heartbeat::ActionOutcome;
        let (tmp, daemon, id, pty) =
            heartbeat_session("stty -icanon -echo; printf '› '; exec cat > received");
        let log = tmp.path().join("received");
        screen_until(&pty, |s| s.contains('›')).await;
        let inputs = finished_revisions(&daemon, &id);
        let mut report = idle_report(&id);
        let (mut ledger, policy) = (Ledger::default(), Policy::from_env());
        daemon.note_attached(&pty.sref);
        let edit = async {
            received_until(&log, |s| s.starts_with(b"[heartbeat]")).await;
            daemon.client_input(&pty.sref, b" edit").unwrap();
        };
        tokio::join!(
            act(&daemon, &mut ledger, &policy, &mut report, &inputs),
            edit
        );
        let bytes = received_until(&log, |s| s.windows(5).any(|w| w == b" edit")).await;
        daemon.kill_session(&pty.sref);
        let outcome = report.checkpoints[0].last_action.clone().map(|a| a.outcome);
        assert!(
            matches!(outcome, Some(ActionOutcome::Skipped { .. })),
            "{outcome:?}"
        );
        assert!(
            bytes.ends_with(b" edit") && !bytes.contains(&b'\n'),
            "{bytes:?}"
        );
    }

    const COMPOSER: &str = r##"import os, sys, time, tty
tty.setraw(0)
swallow, echo, mode, line = int(sys.argv[1]), sys.argv[2] == '1', sys.argv[3], sys.argv[4].encode()
opens, menu = mode.startswith('menu'), False
def draw():
    os.write(1, b'\r\x1b[K' + (b'input: ' if mode.endswith('bare') else b'\xe2\x80\xba ') + line)
draw()
while True:
    data = os.read(0, 65536)
    open('input', 'ab').write(data)
    if mode == 'lag':
        time.sleep(0.1)
    if menu:
        if b'\r' in data:
            menu, line = False, b'' if mode == 'menu-drop' else line
            os.write(1, b'\x1b[2J\x1b[H\x1b[?25h')
            draw()
        continue
    if data.startswith(b'\x1b[200~'):
        line += b'[Pasted text #1 +2 lines]' if mode == 'chip' else data[6:-6]
        draw()
        data = data[data.index(b'\x1b[201~') + 6:]
    for b in data:
        if b == 13 and swallow:
            swallow -= 1
            draw()
        elif b == 21:
            line = b''
            draw()
        elif b == 13 and mode == 'exit':
            sys.exit(1)
        elif b == 13:
            open('submitted', 'ab').write(line + b'\n')
            line = b''
            if mode == 'slow':
                time.sleep(2)
            if mode == 'hide':
                os.write(1, b'\x1b[?25l')
                time.sleep(2)
            os.write(1, b'\r\n')
            draw()
        elif b >= 32:
            line += bytes([b])
            if echo:
                draw()
    if opens:
        opens, menu = False, True
        time.sleep(0.4 if mode == 'menu-late' else 0)
        os.write(1, b'\x1b[2J\x1b[H\x1b[?25l\xe2\x80\xba 1. Allow\r\n  2. Deny\r\n\r\n  enter confirm')
"##;

    /// A raw-mode composer on a `›` row. It keeps the text through its first
    /// `swallow` Enters and repaints it, the way Codex keeps an Enter it reads as
    /// part of a typed burst; `echo` off shows nothing typed; `mode` `slow` takes
    /// two seconds to repaint after a submit, `hide` only hides the cursor for
    /// those two seconds, `lag` echoes 100 ms late, `bare` draws no prompt
    /// marker, `exit` ends on Enter, `chip` shows a paste as a placeholder;
    /// `menu-…` opens a menu over the first text it reads until an Enter, then
    /// shows that text again (`menu-late` opens it 400 ms later, `menu-bare`
    /// draws no prompt marker) or has lost it (`menu-drop`);
    /// Ctrl-U clears the input;
    /// `draft` is text already in the input.
    fn composer_session(
        swallow: usize,
        echo: bool,
        mode: &str,
        draft: &str,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<Daemon>,
        AgentId,
        Arc<PtySession>,
    ) {
        let bin = tempfile::tempdir().unwrap();
        let path = bin.path().join("composer.py");
        std::fs::write(&path, COMPOSER).unwrap();
        let (tmp, daemon, id, pty) = heartbeat_session(&format!(
            "exec python3 {} {swallow} {} {mode} '{draft}'",
            path.display(),
            u8::from(echo)
        ));
        (bin, tmp, daemon, id, pty)
    }

    async fn composer_ready(pty: &PtySession) {
        screen_until(pty, |s| s.contains('\u{203a}')).await;
    }

    fn received(tmp: &tempfile::TempDir, name: &str) -> String {
        String::from_utf8_lossy(&std::fs::read(tmp.path().join(name)).unwrap_or_default())
            .into_owned()
    }

    async fn send_kind(
        daemon: &Daemon,
        id: &AgentId,
        pty: &Arc<PtySession>,
        text: &str,
        paste: bool,
        resubmit: bool,
    ) -> String {
        let text = match paste {
            true => nebula_core::SendText::Pasted(text.into()),
            false => nebula_core::SendText::Typed(text.into()),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        match daemon
            .submit_message(id, pty, &text, resubmit, deadline)
            .await
        {
            Ok(()) => "sent".into(),
            Err(e) => e.to_string().split(':').next().unwrap().into(),
        }
    }

    #[tokio::test]
    async fn a_message_the_composer_kept_gets_no_second_enter() {
        let (_bin, tmp, daemon, id, pty) = composer_session(1, true, "submit", "");
        composer_ready(&pty).await;
        let kind = send_kind(&daemon, &id, &pty, "hello codex", false, false).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(kind, "unconfirmed");
        assert_eq!(received(&tmp, "submitted"), "");
        assert_eq!(received(&tmp, "input"), "hello codex\r");
    }

    #[tokio::test]
    async fn a_cli_that_takes_the_enter_and_clears_late_gets_no_second_enter() {
        let (_bin, tmp, daemon, id, pty) = composer_session(0, true, "hide", "");
        composer_ready(&pty).await;
        let kind = send_kind(&daemon, &id, &pty, "hello", false, false).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(kind, "sent");
        assert_eq!(received(&tmp, "input"), "hello\r");
    }

    #[tokio::test]
    async fn an_input_box_the_reader_does_not_know_gets_the_message_and_one_enter_unconfirmed() {
        let (_bin, tmp, daemon, id, pty) = composer_session(0, true, "bare", "");
        screen_until(&pty, |s| s.contains("input:")).await;
        let kind = send_kind(&daemon, &id, &pty, "hello", false, false).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(kind, "unconfirmed");
        assert_eq!(received(&tmp, "submitted"), "hello\n");
        assert_eq!(received(&tmp, "input"), "hello\r");
    }

    #[tokio::test]
    async fn client_input_after_an_unconfirmed_send_leaves_nothing_to_resubmit() {
        let (_bin, tmp, daemon, id, pty) = composer_session(5, true, "submit", "");
        composer_ready(&pty).await;
        let first = send_kind(&daemon, &id, &pty, "hello", false, false).await;
        assert_eq!(first, "unconfirmed");
        daemon.client_input(&pty.sref, b"\x01").unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let again = send_kind(&daemon, &id, &pty, "hello", false, true).await;
        daemon.kill_session(&pty.sref);
        assert!(again.starts_with("nothing pending"), "{again}");
        assert_eq!(received(&tmp, "input"), "hello\r\x01");
    }

    async fn input_until(tmp: &tempfile::TempDir, done: impl Fn(&str) -> bool) {
        while !done(&received(tmp, "input")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_draft_a_user_replaces_while_a_send_waits_is_never_submitted_as_the_send() {
        let (_bin, tmp, daemon, id, pty) = composer_session(1, true, "chip", "");
        composer_ready(&pty).await;
        let user = async {
            input_until(&tmp, |i| i.ends_with('\r')).await;
            daemon.client_input(&pty.sref, b"\x15").unwrap();
            screen_until(&pty, |s| !s.contains("Pasted")).await;
            daemon
                .client_input(&pty.sref, b"\x1b[200~new\x1b[201~")
                .unwrap();
        };
        let (first, ()) =
            tokio::join!(send_kind(&daemon, &id, &pty, "one\ntwo", true, false), user);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let again = send_kind(&daemon, &id, &pty, "one\ntwo", true, true).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(first, "unconfirmed");
        assert!(again.starts_with("nothing pending"), "{again}");
        assert_eq!(received(&tmp, "submitted"), "");
    }

    #[tokio::test]
    async fn a_user_clearing_the_input_after_the_enter_is_no_sign_the_cli_took_it() {
        let (_bin, tmp, daemon, id, pty) = composer_session(1, true, "submit", "");
        composer_ready(&pty).await;
        let user = async {
            input_until(&tmp, |i| i.ends_with('\r')).await;
            daemon.client_input(&pty.sref, b"\x15").unwrap();
        };
        let (kind, ()) = tokio::join!(send_kind(&daemon, &id, &pty, "hello", false, false), user);
        daemon.kill_session(&pty.sref);
        assert_eq!(kind, "unconfirmed");
        assert_eq!(received(&tmp, "submitted"), "");
    }

    #[tokio::test]
    async fn an_acknowledged_key_after_an_unconfirmed_send_leaves_nothing_to_resubmit() {
        let (_bin, tmp, daemon, id, pty) = composer_session(1, true, "submit", "");
        composer_ready(&pty).await;
        let first = send_kind(&daemon, &id, &pty, "hello", false, false).await;
        assert_eq!(first, "unconfirmed");
        daemon.acknowledged_input(&pty.sref, b"\x1b").unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let again = send_kind(&daemon, &id, &pty, "hello", false, true).await;
        daemon.kill_session(&pty.sref);
        assert!(again.starts_with("nothing pending"), "{again}");
        assert_eq!(received(&tmp, "input"), "hello\r\x1b");
    }

    #[tokio::test]
    async fn a_send_right_after_a_users_keys_waits_to_see_them_and_types_nothing() {
        let (_bin, tmp, daemon, id, pty) = composer_session(0, true, "lag", "");
        composer_ready(&pty).await;
        daemon.client_input(&pty.sref, b"mine").unwrap();
        let kind = send_kind(&daemon, &id, &pty, "hello", false, false).await;
        daemon.kill_session(&pty.sref);
        assert!(kind.starts_with("input busy"), "{kind}");
        assert_eq!(received(&tmp, "input"), "mine");
    }

    #[tokio::test]
    async fn a_message_left_in_the_composer_is_unconfirmed_and_a_resubmit_only_presses_enter() {
        let (_bin, tmp, daemon, id, pty) = composer_session(1, true, "submit", "");
        composer_ready(&pty).await;
        let first = send_kind(&daemon, &id, &pty, "hello codex", false, false).await;
        assert_eq!(first, "unconfirmed");
        assert_eq!(received(&tmp, "submitted"), "");
        let again = send_kind(&daemon, &id, &pty, "hello codex", false, true).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(again, "sent");
        assert_eq!(received(&tmp, "submitted"), "hello codex\n");
        assert_eq!(received(&tmp, "input"), "hello codex\r\r");
    }

    #[tokio::test]
    async fn a_send_refuses_an_input_that_holds_another_draft() {
        let (_bin, tmp, daemon, id, pty) = composer_session(0, true, "submit", "do not deploy");
        screen_until(&pty, |s| s.contains("do not deploy")).await;
        let kind = send_kind(&daemon, &id, &pty, "unrelated", false, false).await;
        daemon.kill_session(&pty.sref);
        assert!(kind.starts_with("input busy"), "{kind}");
        assert_eq!(received(&tmp, "input"), "");
    }

    #[tokio::test]
    async fn a_resubmit_never_types_and_presses_nothing_on_a_draft_that_is_not_its_own() {
        let (_bin, tmp, daemon, id, pty) = composer_session(0, true, "submit", "do not deploy");
        screen_until(&pty, |s| s.contains("do not deploy")).await;
        let kind = send_kind(&daemon, &id, &pty, "deploy", false, true).await;
        assert!(kind.starts_with("nothing pending"), "{kind}");
        let (_bin2, tmp2, daemon2, id2, pty2) = composer_session(0, true, "submit", "");
        composer_ready(&pty2).await;
        let empty = send_kind(&daemon2, &id2, &pty2, "hello", false, true).await;
        daemon.kill_session(&pty.sref);
        daemon2.kill_session(&pty2.sref);
        assert!(empty.starts_with("nothing pending"), "{empty}");
        assert_eq!(received(&tmp, "input"), "");
        assert_eq!(received(&tmp2, "input"), "");
    }

    #[tokio::test]
    async fn a_whitespace_only_message_is_refused_before_typing() {
        let (_bin, tmp, daemon, id, pty) = composer_session(0, true, "submit", "");
        composer_ready(&pty).await;
        let kind = send_kind(&daemon, &id, &pty, "   ", false, false).await;
        daemon.kill_session(&pty.sref);
        assert!(kind.starts_with("failed"), "{kind}");
        assert_eq!(received(&tmp, "input"), "");
    }

    #[tokio::test]
    async fn a_message_the_input_never_shows_gets_no_enter() {
        let (_bin, tmp, daemon, id, pty) = composer_session(0, false, "submit", "");
        composer_ready(&pty).await;
        let kind = send_kind(&daemon, &id, &pty, "hello", false, false).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(kind, "unconfirmed");
        assert_eq!(received(&tmp, "input"), "hello");
    }

    #[tokio::test]
    async fn a_composer_that_repaints_late_gets_exactly_one_enter() {
        let (_bin, tmp, daemon, id, pty) = composer_session(0, true, "slow", "");
        composer_ready(&pty).await;
        let kind = send_kind(&daemon, &id, &pty, "hello", false, false).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(kind, "sent");
        assert_eq!(received(&tmp, "input"), "hello\r");
    }

    #[tokio::test]
    async fn a_cli_that_exits_on_the_enter_is_not_reported_sent() {
        let (_bin, _tmp, daemon, id, pty) = composer_session(0, true, "exit", "");
        composer_ready(&pty).await;
        let kind = send_kind(&daemon, &id, &pty, "hello", false, false).await;
        assert!(kind.starts_with("failed"), "{kind}");
    }

    #[tokio::test]
    async fn a_resubmit_presses_enter_after_feedback_came_and_went() {
        let (_bin, tmp, daemon, id, pty) = composer_session(1, true, "submit", "");
        composer_ready(&pty).await;
        let first = send_kind(&daemon, &id, &pty, "hello", false, false).await;
        assert_eq!(first, "unconfirmed");
        pty.feedback_interrupted
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let again = send_kind(&daemon, &id, &pty, "hello", false, true).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(again, "sent");
        assert_eq!(received(&tmp, "submitted"), "hello\n");
    }

    #[tokio::test]
    async fn a_resubmit_of_a_paste_shown_as_a_chip_never_pastes_again() {
        let (_bin, tmp, daemon, id, pty) = composer_session(1, true, "chip", "");
        composer_ready(&pty).await;
        let first = send_kind(&daemon, &id, &pty, "one\ntwo\nthree", true, false).await;
        assert_eq!(first, "unconfirmed");
        let again = send_kind(&daemon, &id, &pty, "one\ntwo\nthree", true, true).await;
        daemon.kill_session(&pty.sref);
        assert_eq!(again, "sent");
        assert_eq!(
            received(&tmp, "input"),
            "\x1b[200~one\ntwo\nthree\x1b[201~\r\r"
        );
    }

    #[tokio::test]
    async fn a_send_does_not_queue_behind_a_wake_waiting_for_feedback() {
        let (_bin, tmp, daemon, id, pty) = composer_session(0, true, "submit", "");
        composer_ready(&pty).await;
        daemon
            .store
            .set_agent_status(&id, AgentStatus::NeedsFeedback)
            .unwrap();
        let waker = daemon.clone();
        let (wake_id, wake_pty) = (id.clone(), pty.clone());
        let wake = tokio::spawn(async move {
            waker
                .submit_line(&wake_id, &wake_pty, "wake", FeedbackPolicy::Wait)
                .await
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let kind = tokio::time::timeout(
            Duration::from_secs(15),
            send_kind(&daemon, &id, &pty, "hello", false, false),
        )
        .await;
        wake.abort();
        daemon.kill_session(&pty.sref);
        assert_eq!(kind.as_deref(), Ok("sent"));
        assert_eq!(received(&tmp, "submitted"), "hello\n");
    }

    #[tokio::test]
    async fn a_send_queued_past_its_deadline_types_nothing() {
        let (_bin, tmp, daemon, id, pty) = composer_session(0, true, "submit", "");
        composer_ready(&pty).await;
        let held = pty.submission.lock().await;
        let kind = tokio::time::timeout(
            Duration::from_secs(15),
            send_kind(&daemon, &id, &pty, "hello", false, false),
        )
        .await;
        drop(held);
        tokio::time::sleep(Duration::from_millis(300)).await;
        daemon.kill_session(&pty.sref);
        assert!(
            kind.as_deref().is_ok_and(|k| k.starts_with("input busy")),
            "{kind:?}"
        );
        assert_eq!(received(&tmp, "input"), "");
    }

    #[test]
    fn a_line_the_composer_wraps_itself_still_reads_as_typed_input() {
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process(
            "› [heartbeat] the first half of a\r\n  line the composer wrapped\r\n  ? for shortcuts"
                .as_bytes(),
        );
        assert!(input_contains(
            parser.screen(),
            "[heartbeat] the first half of a line the composer wrapped"
        ));
    }

    #[tokio::test]
    async fn heartbeat_never_sends_a_second_enter_for_a_line_it_never_saw() {
        let (tmp, daemon, id, pty) =
            heartbeat_session("stty -icanon -echo; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        daemon
            .store
            .set_agent_status(&id, AgentStatus::Finished)
            .unwrap();
        let log = tmp.path().join("received");
        let (result, ()) = tokio::join!(
            daemon.submit_line(&id, &pty, "wake", FeedbackPolicy::Wait),
            async {
                received_until(&log, |s| s == b"wake").await;
                daemon
                    .store
                    .set_agent_status(&id, AgentStatus::Running)
                    .unwrap();
            }
        );
        daemon.kill_session(&pty.sref);
        assert!(
            matches!(result, Err(Undelivered::Unconfirmed)),
            "{result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("received")).unwrap(),
            "wake\n"
        );
    }

    #[tokio::test]
    async fn heartbeat_screen_poll_only_returns_new_output() {
        let (_tmp, daemon, id, pty) = heartbeat_session("cat");
        daemon
            .submit_line(&id, &pty, "hello", FeedbackPolicy::Skip)
            .await
            .unwrap();
        let mut screens = pty.screen_updates();
        assert!(screens.changed().unwrap().contents().contains("hello"));
        assert!(screens.changed().is_none());
        daemon.kill_session(&pty.sref);
    }

    #[tokio::test]
    async fn heartbeat_drops_a_continue_if_the_session_runs_after_observation() {
        use crate::heartbeat_actions::{act, Ledger, Policy};
        use nebula_core::heartbeat::{Checkpoint, CheckpointState, HeartbeatReport, Queue};
        let (tmp, daemon, id, pty) = heartbeat_session("cat > received");
        let mut report = HeartbeatReport::default();
        report.checkpoints.push(Checkpoint {
            session_id: Some(id.clone()),
            queue: Some(Queue::Open),
            state: CheckpointState::Idle,
            idle_since_ms: Some(0),
            ..Checkpoint::default()
        });
        let mut inputs = crate::heartbeat_actions::Inputs::default();
        inputs.revisions.insert(
            id.clone(),
            daemon
                .store
                .get_agent(&id)
                .unwrap()
                .unwrap()
                .status_changed_at,
        );
        daemon
            .store
            .set_agent_status(&id, AgentStatus::Running)
            .unwrap();
        act(
            &daemon,
            &mut Ledger::default(),
            &Policy::from_env(),
            &mut report,
            &inputs,
        )
        .await;
        daemon.kill_session(&pty.sref);
        assert!(report.checkpoints[0].last_action.is_none());
        assert!(std::fs::read(tmp.path().join("received"))
            .unwrap_or_default()
            .is_empty());
    }

    #[tokio::test]
    async fn heartbeat_writes_nothing_more_after_a_withheld_budget_enter() {
        use crate::heartbeat_actions::{act, Inputs, Ledger, Policy, Worker};
        use nebula_core::heartbeat::{ActionOutcome, CheckpointState, HeartbeatReport};
        let (tmp, daemon, id, pty) =
            heartbeat_session("stty -icanon; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        seed_agent(&daemon, "worker", "w", None);
        let mut report = idle_report(&id);
        let row = &mut report.checkpoints[0];
        row.state = CheckpointState::Busy;
        let inputs = Inputs {
            workers: [(
                row.path.clone(),
                vec![Worker {
                    id: AgentId("worker".into()),
                    name: "worker".into(),
                    minutes: 0,
                    ticket: "01".into(),
                    running: true,
                }],
            )]
            .into(),
            ..Default::default()
        };
        let mut ledger = Ledger::default();
        let policy = Policy::from_env();
        act(
            &daemon,
            &mut ledger,
            &policy,
            &mut HeartbeatReport::default(),
            &inputs,
        )
        .await;
        let start = epoch_ms();
        while epoch_ms() <= start {
            tokio::task::yield_now().await;
        }
        tokio::join!(
            act(&daemon, &mut ledger, &policy, &mut report, &inputs),
            async {
                screen_until(&pty, |s| s.contains("[heartbeat]")).await;
                daemon.apply_hook_event(&id, HookEvent::PermissionRequest, None);
                daemon.apply_hook_event(&id, HookEvent::UserPromptSubmit, None);
            }
        );
        let log = tmp.path().join("received");
        let first = report.checkpoints[0].last_action.clone().unwrap();
        assert!(
            matches!(first.outcome, ActionOutcome::Partial { .. }),
            "{first:?}"
        );
        assert_eq!(first.attempts, 1);
        for _ in 0..2 {
            act(&daemon, &mut ledger, &policy, &mut report, &inputs).await;
        }
        daemon.kill_session(&pty.sref);
        assert_eq!(report.checkpoints[0].last_action.as_ref(), Some(&first));
        let received = std::fs::read_to_string(log).unwrap();
        assert_eq!(received.matches("[heartbeat]").count(), 1, "{received}");
        assert!(!received.contains('\n'), "{received}");
    }

    #[tokio::test]
    async fn heartbeat_sends_no_second_continue_after_an_unconfirmed_one() {
        use crate::heartbeat_actions::{act, Inputs, Ledger, Policy};
        use nebula_core::heartbeat::ActionOutcome;
        let (tmp, daemon, id, pty) =
            heartbeat_session("stty -echo; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        let changed = daemon
            .store
            .set_agent_status(&id, AgentStatus::Finished)
            .unwrap();
        let mut report = idle_report(&id);
        let inputs = Inputs {
            revisions: [(id.clone(), changed)].into(),
            ..Inputs::default()
        };
        let mut ledger = Ledger::default();
        let policy = Policy {
            idle_ms: 0,
            ..Policy::from_env()
        };
        for _ in 0..2 {
            let tick = epoch_ms();
            while epoch_ms() <= tick {
                tokio::task::yield_now().await;
            }
            act(&daemon, &mut ledger, &policy, &mut report, &inputs).await;
        }
        daemon.kill_session(&pty.sref);
        let action = report.checkpoints[0].last_action.clone().unwrap();
        assert!(
            matches!(action.outcome, ActionOutcome::Partial { .. }),
            "{action:?}"
        );
        assert_eq!(action.attempts, 1);
        let received = std::fs::read_to_string(tmp.path().join("received")).unwrap();
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    #[tokio::test]
    async fn heartbeat_sends_an_unconfirmed_budget_note_once_per_worker_across_contracts() {
        use crate::heartbeat_actions::{act, workers, Inputs, Ledger, Policy};
        use nebula_core::heartbeat::{
            ActionOutcome, Checkpoint, CheckpointState, HeartbeatReport, Queue,
        };
        let (tmp, daemon, id, pty) =
            heartbeat_session("stty -echo; printf ready; exec cat > received");
        screen_until(&pty, |s| s.contains("ready")).await;
        seed_agent(&daemon, "worker", "w", None);
        let mut report = HeartbeatReport::default();
        for effort in ["a", "b"] {
            let dir = tmp.path().join(effort);
            std::fs::create_dir_all(dir.join("prompts")).unwrap();
            report.checkpoints.push(Checkpoint {
                path: dir.join("orchestration.md").display().to_string(),
                project_id: ProjectId("p".into()),
                session_id: Some(id.clone()),
                queue: Some(Queue::Open),
                state: CheckpointState::Busy,
                ..Checkpoint::default()
            });
        }
        for ticket in ["01", "02"] {
            std::fs::write(
                tmp.path().join(format!("a/prompts/{ticket}-contract.md")),
                "Session: worker\nBudget: 0\n",
            )
            .unwrap();
        }
        let (_, trees, agents, _) = daemon.store.load_tree().unwrap();
        let inputs = Inputs {
            workers: workers(&trees, &agents, &mut report),
            ..Inputs::default()
        };
        let mut ledger = Ledger::default();
        let policy = Policy::from_env();
        for _ in 0..4 {
            let tick = epoch_ms();
            while epoch_ms() <= tick {
                tokio::task::yield_now().await;
            }
            act(&daemon, &mut ledger, &policy, &mut report, &inputs).await;
        }
        daemon.kill_session(&pty.sref);
        assert!(report.checkpoints[1].last_action.is_none());
        let action = report.checkpoints[0].last_action.clone().unwrap();
        assert!(
            matches!(action.outcome, ActionOutcome::Partial { .. }),
            "{action:?}"
        );
        assert_eq!(action.attempts, 1);
        let received = std::fs::read_to_string(tmp.path().join("received")).unwrap();
        assert_eq!(received.lines().count(), 1, "{received}");
        assert!(
            received.lines().all(|l| l.contains("ticket 01")),
            "{received}"
        );
    }

    #[tokio::test]
    async fn heartbeat_screen_keeps_visible_input_as_consumed_output_leaves_scrollback() {
        let (_tmp, daemon, _, pty) = heartbeat_session(
            "stty -echo; printf '› waiting'; while read step; do dd if=/dev/zero bs=262144 count=1 2>/dev/null; printf '%s' \"$step\"; done"
        );
        let mut screens = pty.screen_updates();
        for i in 0..=4 {
            let marker = if i == 0 {
                "waiting".into()
            } else {
                format!("step{i}")
            };
            if i > 0 {
                pty.write_input(format!("{marker}\r").as_bytes()).unwrap();
            }
            let text = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(screen) = screens.changed() {
                        let text = screen.contents();
                        if text.contains(&marker) {
                            break text;
                        }
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(text.contains("› waiting"), "{text}");
        }
        daemon.kill_session(&pty.sref);
    }

    async fn process_exits(pid: u32) -> bool {
        for _ in 0..50 {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success();
            if !alive {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_dirty_primary_refuses_the_switch_before_stopping_anything() {
        let (_tmp, repo, daemon, pid, primary) = primary_with_feat().await;
        seed_terminal(&daemon, "shell", primary.id.as_str());
        let shell = SessionRef::Terminal(TerminalId("shell".into()));
        spawn_live(&daemon, shell.clone(), &repo, "exec sleep 60");
        std::fs::write(repo.join("README.md"), "edited\n").unwrap();
        std::fs::write(repo.join("lib.rs"), "staged\n").unwrap();
        git_in(&repo, &["add", "lib.rs"]);
        std::fs::write(repo.join("scratch.txt"), "untracked\n").unwrap();

        let err = daemon
            .checkout_primary(&pid, "feat", None, true)
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "primary has 2 uncommitted files on \"main\"; commit them before switching to \"feat\""
        );
        assert_eq!(git::current_branch(&repo).await.unwrap(), "main");
        assert!(daemon.is_alive(&shell));
        daemon.kill_session(&shell);
    }

    #[tokio::test]
    async fn an_untracked_file_the_target_tracks_refuses_the_switch_before_stopping_anything() {
        let (_tmp, repo, daemon, pid, primary) = primary_with_feat().await;
        seed_terminal(&daemon, "shell", primary.id.as_str());
        let shell = SessionRef::Terminal(TerminalId("shell".into()));
        spawn_live(&daemon, shell.clone(), &repo, "exec sleep 60");
        std::fs::write(repo.join("notes.txt"), "mine\n").unwrap();

        let err = daemon
            .checkout_primary(&pid, "feat", None, true)
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "untracked \"notes.txt\" in primary would be overwritten by \"feat\"; move or commit it before switching"
        );
        assert_eq!(git::current_branch(&repo).await.unwrap(), "main");
        assert_eq!(
            std::fs::read_to_string(repo.join("notes.txt")).unwrap(),
            "mine\n"
        );
        assert!(daemon.is_alive(&shell));
        daemon.kill_session(&shell);
    }

    #[tokio::test]
    async fn an_untracked_path_colliding_with_a_target_directory_or_file_refuses_before_stopping_anything(
    ) {
        for (target, tracked, untracked) in [
            ("dir-target", "assets/icon.png", "assets"),
            ("file-target", "assets", "assets/local.txt"),
        ] {
            let (_tmp, repo, daemon, pid, primary) = primary_with_feat().await;
            git_in(&repo, &["checkout", "-b", target]);
            let tracked_path = repo.join(tracked);
            std::fs::create_dir_all(tracked_path.parent().unwrap()).unwrap();
            std::fs::write(&tracked_path, "tracked\n").unwrap();
            git_in(&repo, &["add", tracked]);
            git_in(&repo, &["commit", "-m", target]);
            git_in(&repo, &["checkout", "main"]);
            let untracked_path = repo.join(untracked);
            std::fs::create_dir_all(untracked_path.parent().unwrap()).unwrap();
            std::fs::write(&untracked_path, "mine\n").unwrap();
            seed_terminal(&daemon, "shell", primary.id.as_str());
            let shell = SessionRef::Terminal(TerminalId("shell".into()));
            spawn_live(&daemon, shell.clone(), &repo, "exec sleep 60");

            let err = daemon
                .checkout_primary(&pid, target, None, true)
                .await
                .unwrap_err();

            assert_eq!(
                err.to_string(),
                format!("untracked \"assets\" in primary would be overwritten by \"{target}\"; move or commit it before switching")
            );
            assert_eq!(git::current_branch(&repo).await.unwrap(), "main");
            assert_eq!(std::fs::read_to_string(&untracked_path).unwrap(), "mine\n");
            assert!(
                daemon.is_alive(&shell),
                "{target}: the shell survives the refusal"
            );
            daemon.kill_session(&shell);
        }
    }

    async fn until_running_sleep(pid: u32) {
        for _ in 0..50 {
            let out = std::process::Command::new("ps")
                .args(["-o", "comm=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            if String::from_utf8_lossy(&out.stdout)
                .trim()
                .ends_with("sleep")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{pid} never reached its sleep");
    }

    fn process_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    #[tokio::test]
    async fn the_checkout_waits_until_a_session_ignoring_hangup_is_gone() {
        let (_tmp, repo, daemon, pid, primary) = primary_with_feat().await;
        seed_terminal(&daemon, "stubborn", primary.id.as_str());
        let shell = SessionRef::Terminal(TerminalId("stubborn".into()));
        let shell_pid = spawn_live(&daemon, shell, &repo, "trap '' HUP; exec sleep 60");

        daemon
            .checkout_primary(&pid, "feat", None, true)
            .await
            .unwrap();

        assert!(
            !process_alive(shell_pid),
            "checked out while the session still ran"
        );
        assert_eq!(git::current_branch(&repo).await.unwrap(), "feat");
    }

    #[tokio::test]
    async fn parking_a_just_resumed_agent_keeps_its_conversation() {
        let (_tmp, repo, daemon, _pid, primary) = primary_with_feat().await;
        seed_agent(
            &daemon,
            "resumed",
            primary.id.as_str(),
            Some("conversation"),
        );
        let id = AgentId("resumed".into());
        daemon.store.set_agent_branch(&id, Some("main")).unwrap();
        let agent = SessionRef::Agent(id.clone());
        spawn_live(&daemon, agent.clone(), &repo, "exec sleep 60");
        let row = daemon.store.get_agent(&id).unwrap().unwrap();
        daemon.arm_resume_fallback(row, primary, daemon.session(&agent).unwrap(), 80, 24);

        daemon.kill_session(&agent);
        daemon.publish_session_end(&agent, SessionEnd::Parked);
        tokio::time::sleep(Duration::from_millis(2500)).await;

        let ServerEvent::Snapshot { agents, .. } = daemon.snapshot().unwrap() else {
            panic!()
        };
        daemon.kill_all();
        let resumed = agents.iter().find(|a| a.id == id).unwrap();
        assert_eq!(resumed.session_id.as_deref(), Some("conversation"));
    }

    fn agent_status(daemon: &Daemon, id: &str) -> AgentStatus {
        let ServerEvent::Snapshot { agents, .. } = daemon.snapshot().unwrap() else {
            panic!()
        };
        agents.iter().find(|a| a.id.as_str() == id).unwrap().status
    }

    #[tokio::test]
    async fn a_parked_busy_agent_reads_stopped_and_counts_as_busy_again_once_resumed() {
        let (_tmp, repo, daemon, pid, primary) = primary_with_feat().await;
        seed_agent(&daemon, "runner", primary.id.as_str(), Some("conversation"));
        let agent = SessionRef::Agent(AgentId("runner".into()));
        spawn_live(&daemon, agent.clone(), &repo, "exec sleep 60");

        daemon
            .checkout_primary(&pid, "feat", None, true)
            .await
            .unwrap();
        assert_eq!(agent_status(&daemon, "runner"), AgentStatus::Disconnected);

        daemon
            .checkout_primary(&pid, "main", None, false)
            .await
            .unwrap();
        spawn_live(&daemon, agent.clone(), &repo, "exec sleep 60");
        daemon.apply_hook_event(
            &AgentId("runner".into()),
            HookEvent::Progress { busy: true },
            None,
        );
        assert_eq!(agent_status(&daemon, "runner"), AgentStatus::Running);
        daemon.kill_all();
    }

    #[tokio::test]
    async fn a_survivor_that_exits_after_the_timeout_ends_as_a_natural_exit_and_is_resumable() {
        let (_tmp, repo, daemon, pid, primary) =
            primary_with_feat_on(test_daemon_stopping(Duration::from_millis(500))).await;
        seed_agent(&daemon, "runner", primary.id.as_str(), Some("conversation"));
        seed_terminal(&daemon, "shell", primary.id.as_str());
        let agent = SessionRef::Agent(AgentId("runner".into()));
        let shell = SessionRef::Terminal(TerminalId("shell".into()));
        spawn_live(&daemon, agent.clone(), &repo, "trap '' HUP; exec sleep 1.5");
        spawn_live(&daemon, shell.clone(), &repo, "trap '' HUP; exec sleep 1.5");
        let dead = daemon.session(&shell).unwrap();

        let err = daemon
            .checkout_primary(&pid, "feat", None, true)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .ends_with("still running; primary stays on \"main\""),
            "{err}"
        );

        for _ in 0..50 {
            if !daemon.is_alive(&agent) && !daemon.is_alive(&shell) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let ServerEvent::Snapshot {
            agents, terminals, ..
        } = daemon.snapshot().unwrap()
        else {
            panic!()
        };
        let runner = agents.iter().find(|a| a.id.as_str() == "runner").unwrap();
        assert!(!runner.alive, "the exited survivor no longer reads alive");
        assert_eq!(runner.status, AgentStatus::Finished);
        assert_eq!(runner.branch.as_deref(), Some("main"));
        assert_eq!(runner.session_id.as_deref(), Some("conversation"));
        let tab = terminals.iter().find(|t| t.id.as_str() == "shell").unwrap();
        assert!(!tab.alive);
        assert_eq!(tab.branch.as_deref(), Some("main"));
        let resumed = daemon.ensure_session(&shell, 80, 24).unwrap();
        assert!(!Arc::ptr_eq(&dead, &resumed), "resume spawns a new PTY");
        assert!(daemon.is_alive(&shell));
        daemon.kill_all();
    }

    fn stand_in_agent(stubborn_spawns: &[usize]) -> (tempfile::TempDir, Option<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sh");
        let stubborn: Vec<String> = stubborn_spawns.iter().map(|n| n.to_string()).collect();
        let script = format!(
            r#"d=$(dirname "$0"); i=1
while ! mkdir "$d/spawn-$i" 2>/dev/null; do i=$((i+1)); done
case " {} " in *" $i "*) trap '' HUP; exec sleep 2;; esac
exec sleep 60
"#,
            stubborn.join(" ")
        );
        std::fs::write(&path, script).unwrap();
        let cmd = format!("/bin/sh {}", path.display());
        (dir, Some(cmd))
    }

    fn pid_of(daemon: &Daemon, sref: &SessionRef) -> Option<u32> {
        daemon
            .session_pids()
            .into_iter()
            .find_map(|(s, pid)| (&s == sref).then_some(pid))
    }

    async fn warm_pid(daemon: &Arc<Daemon>, primary: &WorktreeId) -> u32 {
        daemon
            .prewarm_agent(primary, AgentKind::Claude, None, None)
            .await
            .unwrap();
        let pids = daemon.session_pids();
        assert_eq!(pids.len(), 1, "one warm PTY: {pids:?}");
        until_running_sleep(pids[0].1).await;
        pids[0].1
    }

    async fn create_on(daemon: &Arc<Daemon>, primary: &WorktreeId, name: &str) -> SessionRef {
        let EntityId::Agent(id) = daemon
            .create_agent(
                primary,
                None,
                name,
                AgentKind::Claude,
                None,
                None,
                false,
                None,
                WriterClaim::Off,
                None,
                false,
                CardLink::default(),
                None,
            )
            .await
            .unwrap()
        else {
            panic!()
        };
        SessionRef::Agent(id)
    }

    async fn spawn_writer(
        daemon: &Arc<Daemon>,
        checkout: &WorktreeId,
        name: &str,
        writer: WriterClaim,
    ) -> Result<AgentId> {
        let id = daemon
            .create_agent(
                checkout,
                None,
                name,
                AgentKind::Claude,
                None,
                None,
                false,
                None,
                writer,
                None,
                false,
                CardLink::default(),
                None,
            )
            .await?;
        let EntityId::Agent(id) = id else { panic!() };
        Ok(id)
    }

    fn agent_row(daemon: &Daemon, id: &AgentId) -> Agent {
        let ServerEvent::Snapshot { agents, .. } = daemon.snapshot().unwrap() else {
            unreachable!()
        };
        agents.into_iter().find(|a| &a.id == id).unwrap()
    }

    async fn checkout_with_live_writer() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<Daemon>,
        WorktreeId,
        AgentId,
    ) {
        let (script, agent) = stand_in_agent(&[]);
        let (tmp, _repo, daemon, _pid, primary) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let holder = spawn_writer(&daemon, &primary.id, "holder", WriterClaim::Exclusive)
            .await
            .unwrap();
        (tmp, script, daemon, primary.id, holder)
    }

    #[tokio::test]
    async fn client_request_replays_while_another_writer_holds_the_checkout() {
        let (_tmp, _script, daemon, checkout, _holder) = checkout_with_live_writer().await;
        let create = |writer| {
            daemon.create_agent(
                &checkout,
                None,
                "worker",
                AgentKind::Claude,
                None,
                None,
                false,
                None,
                writer,
                None,
                false,
                CardLink::default(),
                Some("request-42"),
            )
        };
        let original = create(WriterClaim::Off).await.unwrap();
        assert_eq!(create(WriterClaim::Exclusive).await.unwrap(), original);
        daemon.kill_all();
    }

    #[tokio::test]
    async fn a_second_writer_is_refused_while_the_holder_lives() {
        let (_tmp, _script, daemon, checkout, _holder) = checkout_with_live_writer().await;
        let err = spawn_writer(&daemon, &checkout, "second", WriterClaim::Exclusive)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "writer held: \"holder\" is the writer on main; wait for it, archive it, or pass --force-writer after the user approves two writers"
        );
        let ServerEvent::Snapshot { agents, .. } = daemon.snapshot().unwrap() else {
            unreachable!()
        };
        assert!(
            agents.iter().all(|a| a.name != "second"),
            "a refused spawn leaves no row"
        );
        daemon.kill_all();
    }

    #[tokio::test]
    async fn a_forced_writer_spawns_beside_the_live_holder() {
        let (_tmp, _script, daemon, checkout, _holder) = checkout_with_live_writer().await;
        let second = spawn_writer(&daemon, &checkout, "second", WriterClaim::Forced)
            .await
            .unwrap();
        assert!(agent_row(&daemon, &second).writer);
        daemon.kill_all();
    }

    #[tokio::test]
    async fn archiving_the_holder_frees_the_writer_slot() {
        let (_tmp, _script, daemon, checkout, holder) = checkout_with_live_writer().await;
        daemon.archive_agent(&holder).unwrap();
        spawn_writer(&daemon, &checkout, "next", WriterClaim::Exclusive)
            .await
            .unwrap();
        daemon.kill_all();
    }

    #[tokio::test]
    async fn an_unarchived_holder_comes_back_without_the_writer_mark() {
        let (_tmp, _script, daemon, checkout, holder) = checkout_with_live_writer().await;
        daemon.archive_agent(&holder).unwrap();
        let next = spawn_writer(&daemon, &checkout, "next", WriterClaim::Exclusive)
            .await
            .unwrap();
        daemon.unarchive_agent(&holder).unwrap();
        assert!(!agent_row(&daemon, &holder).writer);
        assert!(agent_row(&daemon, &next).writer);
        daemon.kill_all();
    }

    #[tokio::test]
    async fn a_spawn_without_writer_ignores_the_holder() {
        let (_tmp, _script, daemon, checkout, _holder) = checkout_with_live_writer().await;
        let reviewer = spawn_writer(&daemon, &checkout, "reviewer", WriterClaim::Off)
            .await
            .unwrap();
        assert!(!agent_row(&daemon, &reviewer).writer);
        daemon.kill_all();
    }

    #[tokio::test]
    async fn a_settled_writer_on_primary_refuses_another_movers_switch_but_not_its_own() {
        let (_tmp, _script, daemon, checkout, holder) = checkout_with_live_writer().await;
        let pid = daemon
            .store
            .load_tree()
            .unwrap()
            .1
            .into_iter()
            .find(|w| w.id == checkout)
            .unwrap()
            .project_id;
        let other = create_on(&daemon, &checkout, "other").await;
        daemon.apply_hook_event(&holder, HookEvent::Stop, None);
        let holder_ref = SessionRef::Agent(holder.clone());
        daemon.kill_session(&holder_ref);
        assert!(!daemon.is_alive(&holder_ref));
        assert_eq!(agent_row(&daemon, &holder).status, AgentStatus::Finished);

        let repo = daemon.store.get_project(&pid).unwrap().unwrap().repo_path;
        std::fs::write(repo.join("README.md"), "writer edits").unwrap();
        for stop_busy in [false, true] {
            let err = daemon
                .checkout_primary(&pid, "feat", Some(&other), stop_busy)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("\"holder\" is the writer on main"),
                "--stop-busy {stop_busy}: {err}"
            );
        }
        assert_eq!(git::current_branch(&repo).await.unwrap(), "main");

        git_in(&repo, &["restore", "README.md"]);
        daemon
            .checkout_primary(&pid, "feat", Some(&holder_ref), true)
            .await
            .unwrap();
        assert_eq!(git::current_branch(&repo).await.unwrap(), "feat");
        daemon.kill_all();
    }

    #[tokio::test]
    async fn a_holder_mid_turn_keeps_the_slot_across_a_daemon_restart() {
        for (turn, status) in [
            (HookEvent::UserPromptSubmit, AgentStatus::Running),
            (HookEvent::PermissionRequest, AgentStatus::NeedsFeedback),
        ] {
            let (_tmp, _script, daemon, checkout, holder) = checkout_with_live_writer().await;
            daemon.apply_hook_event(&holder, turn, None);
            assert_eq!(agent_row(&daemon, &holder).status, status);
            daemon.kill_all();
            sweep_orphans(&daemon.store).unwrap();
            let restarted = Daemon::with_overrides(
                daemon.store.clone(),
                HookEnv {
                    port: 0,
                    token: String::new(),
                },
                DaemonOverrides::default(),
            );
            assert_eq!(
                agent_row(&restarted, &holder).status,
                AgentStatus::Disconnected
            );
            let err = spawn_writer(&restarted, &checkout, "second", WriterClaim::Exclusive)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("\"holder\" is the writer on main"),
                "{status:?}: {err}"
            );
            restarted.kill_all();
        }
    }

    #[tokio::test]
    async fn a_healthy_warm_pty_is_adopted_and_a_timed_out_one_is_waited_for_by_the_retry() {
        let (_script, agent) = stand_in_agent(&[2]);
        let (_tmp, repo, daemon, pid, primary) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                stop_deadline: Duration::from_millis(1500),
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;

        let healthy = warm_pid(&daemon, &primary.id).await;
        let adopted = create_on(&daemon, &primary.id, "adopted").await;
        assert_eq!(
            pid_of(&daemon, &adopted),
            Some(healthy),
            "the warm PTY was adopted"
        );
        daemon.kill_session(&adopted);

        let stopping = warm_pid(&daemon, &primary.id).await;
        let err = daemon
            .checkout_primary(&pid, "feat", None, false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "a warm agent PTY still running; primary stays on \"main\""
        );
        let cold = create_on(&daemon, &primary.id, "cold").await;
        assert_ne!(
            pid_of(&daemon, &cold),
            Some(stopping),
            "adopted a PTY being stopped"
        );
        daemon.kill_session(&cold);

        daemon
            .checkout_primary(&pid, "feat", None, false)
            .await
            .unwrap();
        assert!(
            !process_alive(stopping),
            "the retry waited for the warm PTY"
        );
        assert_eq!(git::current_branch(&repo).await.unwrap(), "feat");
    }

    #[tokio::test]
    async fn a_failed_parent_host_write_stops_the_adopted_warm_pty() {
        let (_script, agent) = stand_in_agent(&[]);
        let (_tmp, _repo, daemon, _pid, primary) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                stop_deadline: Duration::from_millis(1500),
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let warm = warm_pid(&daemon, &primary.id).await;
        daemon
            .store
            .board_transaction(|tx| {
                tx.execute_batch(
                    "CREATE TEMP TRIGGER no_parent_host BEFORE UPDATE OF spawned_by_host ON agents
                     BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END",
                )?;
                Ok(())
            })
            .unwrap();
        let created = daemon
            .create_agent(
                &primary.id,
                None,
                "child",
                AgentKind::Claude,
                None,
                None,
                false,
                None,
                WriterClaim::Off,
                None,
                false,
                CardLink {
                    parent_host: Some("far".into()),
                    ..CardLink::default()
                },
                None,
            )
            .await;
        assert!(created.is_err(), "{created:?}");
        assert!(
            process_exits(warm).await,
            "the adopted warm PTY outlived its deleted row"
        );
        daemon.kill_all();
    }

    #[tokio::test]
    async fn an_adopted_warm_agent_is_created_with_its_7501_message() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("agent.sh");
        std::fs::write(
            &script,
            r"printf '\033]7501;state=working:msg=QnVpbGRpbmc=\033\\'; exec sleep 60",
        )
        .unwrap();
        let (_tmp, _repo, daemon, _pid, primary) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: Some(format!("/bin/sh {}", script.display())),
                ..DaemonOverrides::default()
            }))
            .await;
        daemon
            .prewarm_agent(&primary.id, AgentKind::Claude, None, None)
            .await
            .unwrap();
        let warm = daemon.session_pids()[0].0.clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        while daemon
            .session(&warm)
            .and_then(|s| s.program_status())
            .and_then(|v| v.msg)
            .is_none()
        {
            assert!(Instant::now() < deadline, "the warm CLI never reported");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut rx = daemon.events.subscribe();
        let created = create_on(&daemon, &primary.id, "child").await;
        assert_eq!(created, warm, "the create adopted the warm PTY");
        let delta = loop {
            if let ServerEvent::EntityUpserted {
                entity: Entity::Agent(a),
            } = rx.try_recv().unwrap()
            {
                break a;
            }
        };
        let ServerEvent::Snapshot { agents, .. } = daemon.snapshot().unwrap() else {
            panic!()
        };
        let fresh = agents.into_iter().find(|a| a.id == delta.id).unwrap();
        assert_eq!(delta.program_msg.as_deref(), Some("Building"));
        assert_eq!(format!("{delta:?}"), format!("{fresh:?}"));
        daemon.kill_all();
    }

    #[tokio::test]
    async fn a_dispatch_retried_after_a_failed_parent_host_write_starts_a_live_session() {
        let (_script, agent) = stand_in_agent(&[]);
        let (_tmp, _repo, daemon, _pid, primary) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                stop_deadline: Duration::from_millis(1500),
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        let fail_write = |on: bool| {
            daemon
                .store
                .board_transaction(|tx| {
                    tx.execute_batch(match on {
                        true => "CREATE TEMP TRIGGER no_parent_host BEFORE UPDATE OF spawned_by_host ON agents
                                 BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END",
                        false => "DROP TRIGGER no_parent_host",
                    })?;
                    Ok(())
                })
                .unwrap()
        };
        let create = || {
            daemon.create_agent(
                &primary.id,
                None,
                "worker",
                AgentKind::Claude,
                None,
                None,
                false,
                None,
                WriterClaim::Off,
                None,
                false,
                CardLink {
                    dispatch: Some(nebula_core::DispatchId("d1".into())),
                    parent_host: Some("far".into()),
                    ..CardLink::default()
                },
                None,
            )
        };
        fail_write(true);
        assert!(create().await.is_err());
        fail_write(false);
        let EntityId::Agent(id) = create().await.unwrap() else {
            panic!("not an agent")
        };
        assert!(
            daemon.is_alive(&SessionRef::Agent(id)),
            "the retry replayed a never-launched row as started"
        );
        daemon.kill_all();
    }

    #[tokio::test]
    async fn a_resume_that_falls_back_publishes_the_respawned_agent() {
        let (_script, agent) = stand_in_agent(&[]);
        let (_tmp, repo, daemon, _pid, primary) =
            primary_with_feat_on(test_daemon_with(DaemonOverrides {
                agent_cmd: agent,
                ..DaemonOverrides::default()
            }))
            .await;
        seed_agent(&daemon, "stale", primary.id.as_str(), Some("gone"));
        let id = AgentId("stale".into());
        daemon
            .store
            .set_agent_status(&id, AgentStatus::Disconnected)
            .unwrap();
        let row = daemon.store.get_agent(&id).unwrap().unwrap();
        let agent = SessionRef::Agent(id.clone());
        spawn_live(&daemon, agent.clone(), &repo, "sleep 0.3; exit 1");
        let mut events = daemon.events.subscribe();
        daemon.arm_resume_fallback(row, primary, daemon.session(&agent).unwrap(), 80, 24);

        let upsert = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(ServerEvent::EntityUpserted {
                    entity: Entity::Agent(a),
                }) = events.recv().await
                {
                    if a.id == id && a.alive {
                        return (a.status, a.alive);
                    }
                }
            }
        })
        .await
        .expect("the fallback respawned the agent");
        daemon.kill_all();
        assert_eq!(upsert, (AgentStatus::Fresh, true));
    }

    #[tokio::test]
    async fn a_stopped_session_reaches_subscribers_as_parked_and_not_alive() {
        let (_tmp, repo, daemon, pid, primary) = primary_with_feat().await;
        seed_agent(&daemon, "runner", primary.id.as_str(), Some("conversation"));
        seed_terminal(&daemon, "shell", primary.id.as_str());
        spawn_live(
            &daemon,
            SessionRef::Agent(AgentId("runner".into())),
            &repo,
            "exec sleep 60",
        );
        spawn_live(
            &daemon,
            SessionRef::Terminal(TerminalId("shell".into())),
            &repo,
            "exec sleep 60",
        );
        let mut events = daemon.events.subscribe();

        daemon
            .checkout_primary(&pid, "feat", None, true)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        let (mut agent, mut tab, mut statuses) = (None, None, Vec::new());
        while let Ok(event) = events.try_recv() {
            match event {
                ServerEvent::EntityUpserted {
                    entity: Entity::Agent(a),
                } if a.id.as_str() == "runner" => agent = Some((a.alive, a.status)),
                ServerEvent::EntityUpserted {
                    entity: Entity::Terminal(t),
                } if t.id.as_str() == "shell" => tab = Some(t.alive),
                ServerEvent::StatusChanged { agent, status, .. } if agent.as_str() == "runner" => {
                    statuses.push(status)
                }
                _ => {}
            }
        }
        assert_eq!(agent, Some((false, AgentStatus::Disconnected)));
        assert_eq!(tab, Some(false));
        assert_eq!(statuses, [AgentStatus::Disconnected]);
    }

    #[tokio::test]
    async fn a_session_outlasting_the_deadline_refuses_the_switch_and_the_others_are_still_parked()
    {
        let (_tmp, repo, daemon, pid, primary) =
            primary_with_feat_on(test_daemon_stopping(Duration::from_secs(1))).await;
        seed_agent(&daemon, "done", primary.id.as_str(), Some("conversation"));
        daemon
            .store
            .set_agent_status(&AgentId("done".into()), AgentStatus::Finished)
            .unwrap();
        seed_terminal(&daemon, "stubborn", primary.id.as_str());
        let done = SessionRef::Agent(AgentId("done".into()));
        let stubborn = SessionRef::Terminal(TerminalId("stubborn".into()));
        spawn_live(&daemon, done.clone(), &repo, "exec sleep 60");
        let stubborn_pid = spawn_live(
            &daemon,
            stubborn.clone(),
            &repo,
            "trap '' HUP; exec sleep 1.5",
        );

        let err = daemon
            .checkout_primary(&pid, "feat", None, true)
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "stubborn (terminal) still running; primary stays on \"main\""
        );
        assert_eq!(git::current_branch(&repo).await.unwrap(), "main");
        let ServerEvent::Snapshot {
            agents, terminals, ..
        } = daemon.snapshot().unwrap()
        else {
            panic!()
        };
        let parked = agents.iter().find(|a| a.id.as_str() == "done").unwrap();
        assert!(!parked.alive);
        assert_eq!(parked.branch.as_deref(), Some("main"));
        let survivor = terminals
            .iter()
            .find(|t| t.id.as_str() == "stubborn")
            .unwrap();
        assert!(survivor.alive, "a survivor stays visible as alive");

        daemon
            .checkout_primary(&pid, "feat", None, true)
            .await
            .unwrap();
        assert!(
            !process_alive(stubborn_pid),
            "the retry waited for the survivor"
        );
        assert_eq!(git::current_branch(&repo).await.unwrap(), "feat");
    }

    #[tokio::test]
    async fn every_parked_agent_reads_stopped_and_ignores_late_hooks_until_respawned() {
        let (_tmp, repo, daemon, pid, primary) = primary_with_feat().await;
        for (id, status) in [
            ("fresh", AgentStatus::Fresh),
            ("done", AgentStatus::Finished),
        ] {
            seed_agent(&daemon, id, primary.id.as_str(), Some(id));
            daemon
                .store
                .set_agent_status(&AgentId(id.into()), status)
                .unwrap();
            spawn_live(
                &daemon,
                SessionRef::Agent(AgentId(id.into())),
                &repo,
                "exec sleep 60",
            );
        }

        daemon
            .checkout_primary(&pid, "feat", None, true)
            .await
            .unwrap();

        for id in ["fresh", "done"] {
            assert_eq!(agent_status(&daemon, id), AgentStatus::Disconnected, "{id}");
            for late in [
                HookEvent::UserPromptSubmit,
                HookEvent::PermissionRequest,
                HookEvent::Stop,
            ] {
                daemon.apply_hook_event(&AgentId(id.into()), late.clone(), Some(id.into()));
                assert_eq!(
                    agent_status(&daemon, id),
                    AgentStatus::Disconnected,
                    "{id} after a late {late:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_finished_agent_and_an_idle_shell_need_confirmation_and_stay_on_their_branch() {
        let (_tmp, repo, daemon, pid, primary) = primary_with_feat().await;
        seed_agent(&daemon, "done", primary.id.as_str(), Some("conversation"));
        daemon
            .store
            .set_agent_status(&AgentId("done".into()), AgentStatus::Finished)
            .unwrap();
        seed_terminal(&daemon, "shell", primary.id.as_str());
        let agent = SessionRef::Agent(AgentId("done".into()));
        let shell = SessionRef::Terminal(TerminalId("shell".into()));
        let agent_pid = spawn_live(&daemon, agent.clone(), &repo, "exec sleep 60");
        let shell_pid = spawn_live(&daemon, shell.clone(), &repo, "exec sleep 60");

        let err = daemon
            .checkout_primary(&pid, "feat", None, false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "primary has sessions on \"main\"; switching to \"feat\" stops done (agent, finished), shell (terminal)"
        );
        assert!(daemon.is_alive(&agent) && daemon.is_alive(&shell));
        daemon
            .checkout_primary(&pid, "feat", None, true)
            .await
            .unwrap();

        assert_eq!(git::current_branch(&repo).await.unwrap(), "feat");
        assert!(!daemon.is_alive(&agent) && !daemon.is_alive(&shell));
        assert!(
            process_exits(agent_pid).await,
            "agent process still running"
        );
        assert!(
            process_exits(shell_pid).await,
            "shell process still running"
        );
        let ServerEvent::Snapshot {
            agents, terminals, ..
        } = daemon.snapshot().unwrap()
        else {
            panic!()
        };
        let done = agents.iter().find(|a| a.id.as_str() == "done").unwrap();
        assert_eq!(done.branch.as_deref(), Some("main"));
        assert_eq!(done.session_id.as_deref(), Some("conversation"));
        assert!(!done.archived && !done.alive);
        let tab = terminals.iter().find(|t| t.id.as_str() == "shell").unwrap();
        assert_eq!(tab.branch.as_deref(), Some("main"));
        assert!(!tab.alive);
    }

    #[tokio::test]
    async fn a_shell_running_a_command_needs_confirmation_before_the_switch() {
        let (_tmp, repo, daemon, pid, primary) = primary_with_feat().await;
        seed_terminal(&daemon, "build", primary.id.as_str());
        let shell = SessionRef::Terminal(TerminalId("build".into()));
        let shell_pid = spawn_live(&daemon, shell.clone(), &repo, "sleep 60; true");
        tokio::time::sleep(Duration::from_millis(200)).await;

        let err = daemon
            .checkout_primary(&pid, "feat", None, false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "primary has sessions on \"main\"; switching to \"feat\" stops build (terminal)"
        );
        assert!(daemon.is_alive(&shell));

        daemon
            .checkout_primary(&pid, "feat", None, true)
            .await
            .unwrap();
        assert!(!process_alive(shell_pid));
        assert_eq!(git::current_branch(&repo).await.unwrap(), "feat");
    }

    #[tokio::test]
    async fn a_running_agent_needs_confirmation_before_the_switch() {
        let (_tmp, repo, daemon, pid, primary) = primary_with_feat().await;
        seed_agent(&daemon, "runner", primary.id.as_str(), Some("conversation"));
        let agent = SessionRef::Agent(AgentId("runner".into()));
        let agent_pid = spawn_live(&daemon, agent.clone(), &repo, "exec sleep 60");
        seed_terminal(&daemon, "shell", primary.id.as_str());
        let shell = SessionRef::Terminal(TerminalId("shell".into()));
        spawn_live(&daemon, shell.clone(), &repo, "exec sleep 60");

        let err = daemon
            .checkout_primary(&pid, "feat", None, false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "primary has sessions on \"main\"; switching to \"feat\" stops runner (agent, running), shell (terminal)"
        );
        assert!(daemon.is_alive(&agent) && daemon.is_alive(&shell));
        assert_eq!(git::current_branch(&repo).await.unwrap(), "main");
        let err = daemon
            .resolve_branch_checkout(&pid, "feat")
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with(BUSY_SESSIONS_REFUSAL), "{err}");
        assert!(daemon.is_alive(&agent));

        daemon
            .checkout_primary(&pid, "feat", None, true)
            .await
            .unwrap();
        assert_eq!(git::current_branch(&repo).await.unwrap(), "feat");
        assert!(
            process_exits(agent_pid).await,
            "agent process still running"
        );
        let ServerEvent::Snapshot { agents, .. } = daemon.snapshot().unwrap() else {
            panic!()
        };
        let runner = agents.iter().find(|a| a.id.as_str() == "runner").unwrap();
        assert_eq!(runner.session_id.as_deref(), Some("conversation"));
        assert_eq!(runner.branch.as_deref(), Some("main"));
        assert!(!runner.archived);
    }

    #[tokio::test]
    async fn create_worktree_seeds_the_primary_env_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join(".gitignore"), ".env*\nnode_modules/\n").unwrap();
        git_in(&repo, &["add", ".gitignore"]);
        git_in(&repo, &["commit", "-q", "-m", "init"]);
        std::fs::write(repo.join(".env"), "A=1").unwrap();
        std::fs::create_dir_all(repo.join("apps/web")).unwrap();
        std::fs::write(repo.join("apps/web/.env.local"), "B=2").unwrap();
        std::fs::create_dir_all(repo.join("node_modules/x")).unwrap();
        std::fs::write(repo.join("node_modules/x/.env"), "nope").unwrap();

        let daemon = test_daemon();
        let pid = ProjectId("p".into());
        daemon
            .store
            .insert_project(&Project {
                workspace_id: Default::default(),
                id: pid.clone(),
                name: "p".into(),
                repo_path: repo.clone(),
                sort_order: 0,
                divider_after: false,
                divider_before: false,
                divider_label: None,
                divider_before_label: None,
                host: None,
            })
            .unwrap();
        daemon
            .store
            .insert_worktree(&Worktree {
                id: WorktreeId("root".into()),
                project_id: pid.clone(),
                path: repo.clone(),
                branch: "main".into(),
                is_main: true,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            })
            .unwrap();
        daemon.create_worktree(&pid, "feat", None).await.unwrap();
        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        let wt = worktrees.iter().find(|w| w.branch == "feat").unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.path.join(".env")).unwrap(),
            "A=1"
        );
        assert_eq!(
            std::fs::read_to_string(wt.path.join("apps/web/.env.local")).unwrap(),
            "B=2"
        );
        assert!(
            !wt.path.join("node_modules").exists(),
            "dependency dirs stay out"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_worktree_delete_in_flight_blocks_only_its_own_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-q", "-m", "init"]);
        let daemon = test_daemon();
        let EntityId::Project(project) =
            daemon.add_project(&repo, None, false, None).await.unwrap()
        else {
            panic!()
        };
        let EntityId::Worktree(primary) = daemon
            .resolve_branch_checkout(&project, "main")
            .await
            .unwrap()
        else {
            panic!()
        };
        let EntityId::Worktree(doomed) = daemon
            .create_worktree(&project, "doomed", None)
            .await
            .unwrap()
        else {
            panic!()
        };
        let doomed_path = daemon.store.get_worktree(&doomed).unwrap().unwrap().path;
        // `git status` inside the doomed checkout parks on this fsmonitor hook
        // until the test releases it: a slow delete, held mid-flight.
        let started = root.join("started");
        let release = root.join("release");
        let hook = root.join("fsmonitor.sh");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\nexit 1\n",
                started.display(),
                release.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        git_in(&repo, &["config", "extensions.worktreeConfig", "true"]);
        git_in(
            &doomed_path,
            &[
                "config",
                "--worktree",
                "core.fsmonitor",
                &hook.to_string_lossy(),
            ],
        );
        let deleting = {
            let daemon = daemon.clone();
            let (id, path) = (doomed.clone(), doomed_path.clone());
            tokio::spawn(async move {
                daemon
                    .check_worktree_removal(&id, "doomed", &path, true, false)
                    .await
            })
        };
        let wait = Instant::now();
        while !started.exists() {
            assert!(
                wait.elapsed() < Duration::from_secs(10),
                "delete never reached git status"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let opened = daemon.create_terminal(&primary, Some("main"), None);
        let refused = daemon.create_terminal(&doomed, None, None);
        std::fs::write(&release, "").unwrap();
        deleting.await.unwrap().unwrap();

        let EntityId::Terminal(shell) =
            opened.expect("a delete of another checkout must not block primary")
        else {
            panic!()
        };
        daemon.close_terminal(&shell).unwrap();
        let err = refused.expect_err("the checkout being deleted takes no new session");
        assert!(
            err.to_string().contains("removing checkout \"doomed\""),
            "the refusal names the operation: {err}"
        );
    }

    #[tokio::test]
    async fn create_worktree_derives_a_base_when_none_is_given() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        git_in(&repo, &["branch", "dad", "main"]);

        let daemon = test_daemon();
        let project = Project {
            workspace_id: Default::default(),
            id: ProjectId("p".into()),
            name: "p".into(),
            repo_path: repo.clone(),
            sort_order: 0,
            divider_after: false,
            divider_label: None,
            divider_before: false,
            divider_before_label: None,
            host: None,
        };
        daemon.store.insert_project(&project).unwrap();

        // Existing branch, no base passed (the agent-on-branch path).
        daemon
            .create_worktree(&ProjectId("p".into()), "dad", None)
            .await
            .unwrap();
        // Fresh branch, no base passed: cut from the root HEAD (main).
        daemon
            .create_worktree(&ProjectId("p".into()), "fresh", None)
            .await
            .unwrap();

        // Pinning the primary's commit must retain the same display parent,
        // including when multiple sibling task branches already share that tip.
        let sha = git::branch_tip(&repo, "main").await.unwrap();
        for task in ["pinned-one", "pinned-two"] {
            daemon
                .create_worktree(&project.id, task, Some(&sha))
                .await
                .unwrap();
        }
        daemon
            .create_worktree(&project.id, "explicit-dad", Some("dad"))
            .await
            .unwrap();
        git_in(&repo, &["commit", "--allow-empty", "-m", "advance"]);
        daemon
            .create_worktree(&project.id, "historical", Some(&sha))
            .await
            .unwrap();

        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        let base = |branch: &str| {
            worktrees
                .iter()
                .find(|w| w.branch == branch)
                .unwrap()
                .created_from
                .clone()
        };
        assert_eq!(base("dad").as_deref(), Some("main"));
        assert_eq!(base("fresh").as_deref(), Some("main"));
        assert_eq!(base("pinned-one").as_deref(), Some("main"));
        assert_eq!(base("pinned-two").as_deref(), Some("main"));
        assert_eq!(base("explicit-dad").as_deref(), Some("dad"));
        assert_eq!(base("historical").as_deref(), Some(sha.as_str()));
        assert_eq!(
            git::branch_tip(&repo, "pinned-one").await.as_deref(),
            Some(sha.as_str())
        );
        // Identity: checking out a pre-existing branch keeps it a branch;
        // a branch minted by the worktree flow is a worktree.
        let for_branch = |branch: &str| {
            worktrees
                .iter()
                .find(|w| w.branch == branch)
                .unwrap()
                .for_branch
        };
        assert!(for_branch("dad"), "existing branch keeps branch identity");
        assert!(!for_branch("fresh"), "minted branch is a worktree");
    }

    /// An in-place `checkout -b` inside a known checkout: the sync flips
    /// the row to the new branch, marks it a branch row (`for_branch`),
    /// and — though git logged only `Created from HEAD` — records the
    /// branch the checkout sat on as the base. Deleting that row then
    /// deletes the BRANCH: the checkout reverts to the base and the row
    /// survives as the worktree it was.
    #[tokio::test]
    async fn in_place_checkout_b_presents_and_deletes_as_a_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        git_in(&repo, &["branch", "dad", "main"]);
        let dad = root.join("repo-worktrees").join("dad");
        git_in(&repo, &["worktree", "add", &dad.to_string_lossy(), "dad"]);

        let daemon = test_daemon();
        let project = Project {
            workspace_id: Default::default(),
            id: ProjectId("p".into()),
            name: "p".into(),
            repo_path: repo.clone(),
            sort_order: 0,
            divider_after: false,
            divider_label: None,
            divider_before: false,
            divider_before_label: None,
            host: None,
        };
        daemon.store.insert_project(&project).unwrap();
        daemon
            .store
            .insert_worktree(&Worktree {
                id: WorktreeId("wt-dad".into()),
                project_id: ProjectId("p".into()),
                path: dad.clone(),
                branch: "dad".into(),
                is_main: false,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            })
            .unwrap();

        git_in(&dad, &["checkout", "-b", "feat"]);
        daemon.sync_project_worktrees(&project).await.unwrap();
        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        let row = worktrees
            .iter()
            .find(|w| w.id == WorktreeId("wt-dad".into()))
            .unwrap();
        assert_eq!(row.branch, "feat", "row tracks the in-place switch");
        assert!(
            row.for_branch,
            "a branch made in the terminal stays a branch"
        );
        assert_eq!(
            row.created_from.as_deref(),
            Some("dad"),
            "implicit-HEAD creation links back to the branch the checkout sat on"
        );

        daemon
            .delete_worktree(&WorktreeId("wt-dad".into()), true)
            .await
            .unwrap();
        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        let row = worktrees
            .iter()
            .find(|w| w.id == WorktreeId("wt-dad".into()))
            .expect("the pre-existing checkout's row survives a branch delete");
        assert_eq!(row.branch, "dad", "checkout reverted to the base");
        assert!(!row.for_branch, "back to the worktree it was");
        assert_eq!(row.created_from, None, "the base described the dead branch");
        assert!(dad.exists(), "the checkout stays on disk");
        let feat = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["branch", "--list", "feat"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&feat.stdout).trim().is_empty(),
            "the branch itself is gone"
        );
    }

    /// The in-place branch delete on a DIRTY checkout: uncommitted changes
    /// that conflict with the base make the plain revert refuse; a forced
    /// delete (the confirm dialog warned) retries with `checkout -f`.
    #[tokio::test]
    async fn forced_in_place_branch_delete_discards_conflicting_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        git_in(&repo, &["branch", "dad", "main"]);
        let dad = root.join("repo-worktrees").join("dad");
        git_in(&repo, &["worktree", "add", &dad.to_string_lossy(), "dad"]);

        let daemon = test_daemon();
        let project = Project {
            workspace_id: Default::default(),
            id: ProjectId("p".into()),
            name: "p".into(),
            repo_path: repo.clone(),
            sort_order: 0,
            divider_after: false,
            divider_label: None,
            divider_before: false,
            divider_before_label: None,
            host: None,
        };
        daemon.store.insert_project(&project).unwrap();
        daemon
            .store
            .insert_worktree(&Worktree {
                id: WorktreeId("wt-dad".into()),
                project_id: ProjectId("p".into()),
                path: dad.clone(),
                branch: "dad".into(),
                is_main: false,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            })
            .unwrap();

        git_in(&dad, &["checkout", "-b", "feat"]);
        daemon.sync_project_worktrees(&project).await.unwrap();
        // A file committed on feat, then edited again: reverting to dad
        // (which lacks it) conflicts, so a plain `git checkout` refuses.
        std::fs::write(dad.join("f.txt"), "committed").unwrap();
        git_in(&dad, &["add", "f.txt"]);
        git_in(&dad, &["commit", "-m", "feat work"]);
        std::fs::write(dad.join("f.txt"), "uncommitted").unwrap();

        daemon
            .delete_worktree(&WorktreeId("wt-dad".into()), true)
            .await
            .unwrap();
        let (_, worktrees, _, _) = daemon.store.load_tree().unwrap();
        let row = worktrees
            .iter()
            .find(|w| w.id == WorktreeId("wt-dad".into()))
            .expect("the pre-existing checkout's row survives");
        assert_eq!(row.branch, "dad", "forced revert landed on the base");
        assert!(
            !dad.join("f.txt").exists(),
            "the conflicting uncommitted file went with the branch"
        );
    }

    async fn merged_branch_fixture(root: &Path) -> (Arc<Daemon>, PathBuf, WorktreeId, PathBuf) {
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-q", "-m", "init"]);
        let daemon = test_daemon();
        let EntityId::Project(project) =
            daemon.add_project(&repo, None, false, None).await.unwrap()
        else {
            panic!()
        };
        let EntityId::Worktree(id) = daemon
            .create_worktree(&project, "feat", None)
            .await
            .unwrap()
        else {
            panic!()
        };
        let path = daemon.store.get_worktree(&id).unwrap().unwrap().path;
        std::fs::write(path.join("f.txt"), "feat work").unwrap();
        git_in(&path, &["add", "f.txt"]);
        git_in(&path, &["commit", "-q", "-m", "feat work"]);
        (daemon, repo, id, path)
    }

    fn branch_exists(repo: &Path, branch: &str) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .status()
            .unwrap()
            .success()
    }

    fn branch_line(report: &RemovalReport) -> &str {
        report
            .lines
            .iter()
            .find(|l| l.starts_with("branch: "))
            .unwrap_or_else(|| panic!("no branch line in {:?}", report.lines))
    }

    fn idle_agent(worktree: &WorktreeId, archived: bool) -> Agent {
        Agent {
            id: AgentId::generate(),
            worktree_id: worktree.clone(),
            name: "done".into(),
            status: AgentStatus::Fresh,
            archived,
            archived_at: 0,
            pinned: false,
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            session_id: None,
            sort_order: 0,
            status_changed_at: 0,
            alive: false,
            branch: None,
            spawned_by: None,
            writer: false,
            card_id: None,
            role: None,
            dispatch_id: None,
            program_msg: None,
            code_mode_off: false,
        }
    }

    #[tokio::test]
    async fn sweep_removes_a_merged_idle_checkout_with_its_archived_session_and_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["merge", "-q", "--ff-only", "feat"]);
        let archived = idle_agent(&id, true);
        daemon.store.insert_agent(&archived).unwrap();

        daemon
            .sweep_worktrees(None, true, Duration::ZERO)
            .await
            .unwrap();

        assert!(!path.exists(), "the checkout is removed");
        assert!(
            !branch_exists(&repo, "feat"),
            "the merged branch is deleted"
        );
        assert!(daemon.store.get_worktree(&id).unwrap().is_none());
        let (_, _, agents, _) = daemon.store.load_tree().unwrap();
        assert!(
            agents.iter().all(|a| a.id != archived.id),
            "the archived session goes with it"
        );
    }

    #[tokio::test]
    async fn delete_safe_copies_scratch_to_primary_and_drops_agent_leftovers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["merge", "-q", "--ff-only", "feat"]);
        std::fs::write(repo.join(".git/info/exclude"), ".verify/\n").unwrap();
        let put = |rel: &str, body: &str| {
            let file = path.join(rel);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, body).unwrap();
        };
        put(".scratch/feat/plan.md", "from the checkout");
        put(".scratch/verify/state/run.json", "{}");
        put(".scratch/shared.md", "older checkout copy");
        put(".e2e/report.json", "{}");
        put(".e2e/artifacts/shot.png", "png");
        put(".verify/artifacts/log.txt", "log");
        put(
            ".claude/settings.local.json",
            r#"{"permissions":{"allow":["Bash"]}}"#,
        );
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(path.join(".scratch/shared.md"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        std::fs::create_dir_all(repo.join(".scratch")).unwrap();
        std::fs::write(repo.join(".scratch/shared.md"), "newer primary copy").unwrap();

        let report = daemon
            .check_worktree_removal(&id, "feat", &path, true, false)
            .await
            .unwrap();

        assert!(report.refusals.is_empty(), "{:?}", report.lines);
        assert!(
            report
                .lines
                .iter()
                .any(|l| l.starts_with("files: ok") && l.contains(".scratch")),
            "the files line says .scratch goes to the primary: {:?}",
            report.lines
        );
        assert!(!path.exists(), "the checkout is removed");
        let read = |rel: &str| std::fs::read_to_string(repo.join(rel)).unwrap();
        assert_eq!(read(".scratch/feat/plan.md"), "from the checkout");
        assert_eq!(read(".scratch/verify/state/run.json"), "{}");
        assert_eq!(read(".scratch/shared.md"), "newer primary copy");
        assert!(!repo.join(".e2e").exists() && !repo.join(".verify").exists());
    }

    #[tokio::test]
    async fn delete_safe_still_refuses_other_untracked_files_beside_scratch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["merge", "-q", "--ff-only", "feat"]);
        std::fs::create_dir_all(path.join(".scratch")).unwrap();
        std::fs::write(path.join(".scratch/plan.md"), "plan").unwrap();
        std::fs::write(path.join("notes.txt"), "keep me").unwrap();

        let report = daemon
            .check_worktree_removal(&id, "feat", &path, true, false)
            .await
            .unwrap();

        let files = report
            .lines
            .iter()
            .find(|l| l.starts_with("files:"))
            .unwrap();
        assert!(
            files.starts_with("files: REFUSE") && files.contains("notes.txt"),
            "{files}"
        );
        assert!(!files.contains("plan.md"), "{files}");
        assert!(
            path.join(".scratch/plan.md").exists(),
            "the checkout stays whole"
        );
        assert!(
            !repo.join(".scratch/plan.md").exists(),
            "nothing is copied on a refusal"
        );
    }

    #[tokio::test]
    async fn sweep_keeps_pinned_unmerged_dirty_occupied_and_recent_checkouts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, pinned, pinned_path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["merge", "-q", "--ff-only", "feat"]);
        daemon.set_worktree_pinned(&pinned, true).unwrap();
        let project = daemon
            .store
            .get_worktree(&pinned)
            .unwrap()
            .unwrap()
            .project_id;
        let checkout = |name: &'static str| {
            let daemon = daemon.clone();
            let project = project.clone();
            async move {
                let EntityId::Worktree(id) =
                    daemon.create_worktree(&project, name, None).await.unwrap()
                else {
                    panic!()
                };
                let path = daemon.store.get_worktree(&id).unwrap().unwrap().path;
                (id, path)
            }
        };
        let (_, unmerged) = checkout("unmerged").await;
        std::fs::write(unmerged.join("only.txt"), "only here").unwrap();
        git_in(&unmerged, &["add", "only.txt"]);
        git_in(&unmerged, &["commit", "-q", "-m", "only here"]);
        let (_, dirty) = checkout("dirty").await;
        std::fs::write(dirty.join("draft.rs"), "fn main() {}").unwrap();
        let (occupied_id, occupied) = checkout("occupied").await;
        daemon
            .store
            .insert_agent(&idle_agent(&occupied_id, false))
            .unwrap();
        let (_, idle) = checkout("idle").await;

        daemon
            .sweep_worktrees(Some(&project), true, Duration::from_secs(600))
            .await
            .unwrap();
        assert!(idle.exists(), "a checkout touched within the grace stays");

        daemon
            .sweep_worktrees(Some(&project), true, Duration::ZERO)
            .await
            .unwrap();
        assert!(!idle.exists(), "past the grace the same checkout goes");
        for (kept, branch) in [
            (&pinned_path, "feat"),
            (&unmerged, "unmerged"),
            (&dirty, "dirty"),
            (&occupied, "occupied"),
        ] {
            assert!(kept.exists(), "{branch} keeps its checkout");
            assert!(branch_exists(&repo, branch), "{branch} keeps its branch");
        }
        assert!(dirty.join("draft.rs").exists());
    }

    #[tokio::test]
    async fn safe_removal_deletes_a_branch_its_base_contains() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["merge", "-q", "--ff-only", "feat"]);
        git_in(&repo, &["config", "branch.feat.merge", "refs/heads/old"]);

        let report = daemon
            .check_worktree_removal(&id, "feat", &path, true, false)
            .await
            .unwrap();

        assert!(report.refusals.is_empty(), "{:?}", report.lines);
        assert!(!path.exists(), "the checkout is removed");
        assert!(
            !branch_exists(&repo, "feat"),
            "the merged branch is deleted"
        );
        git_in(&repo, &["branch", "feat"]);
        assert!(
            !std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["config", "--get", "branch.feat.merge"])
                .status()
                .unwrap()
                .success(),
            "a recreated feat inherits no upstream"
        );
        assert!(
            branch_line(&report).starts_with("branch: deleted"),
            "{:?}",
            report.lines
        );
    }

    #[tokio::test]
    async fn safe_removal_keeps_a_squash_merged_branch_and_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["merge", "-q", "--squash", "feat"]);
        git_in(&repo, &["commit", "-q", "-m", "squashed feat"]);

        let report = daemon
            .check_worktree_removal(&id, "feat", &path, true, false)
            .await
            .unwrap();

        assert!(report.refusals.is_empty(), "{:?}", report.lines);
        assert!(!path.exists(), "the squash-merged checkout is removed");
        assert!(branch_exists(&repo, "feat"), "its commits stay reachable");
        let line = branch_line(&report);
        assert!(
            line.starts_with("branch: kept") && line.contains("not an ancestor of main"),
            "{line}"
        );
    }

    #[tokio::test]
    async fn safe_removal_check_reports_the_branch_outcome_and_changes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["merge", "-q", "--ff-only", "feat"]);

        let report = daemon
            .check_worktree_removal(&id, "feat", &path, false, false)
            .await
            .unwrap();

        assert!(report.refusals.is_empty(), "{:?}", report.lines);
        assert!(path.exists(), "--check keeps the checkout");
        assert!(branch_exists(&repo, "feat"), "--check keeps the branch");
        assert!(
            branch_line(&report).starts_with("branch: would be deleted"),
            "{:?}",
            report.lines
        );
    }

    #[tokio::test]
    async fn worktree_delete_drops_a_merged_branch_and_keeps_an_unmerged_one() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, merged, _) = merged_branch_fixture(&root).await;
        let project = daemon
            .store
            .get_worktree(&merged)
            .unwrap()
            .unwrap()
            .project_id;
        let EntityId::Worktree(unmerged) = daemon
            .create_worktree(&project, "unmerged", None)
            .await
            .unwrap()
        else {
            panic!()
        };
        let unmerged_path = daemon.store.get_worktree(&unmerged).unwrap().unwrap().path;
        git_in(
            &unmerged_path,
            &["commit", "--allow-empty", "-q", "-m", "only here"],
        );
        git_in(&repo, &["merge", "-q", "--ff-only", "feat"]);

        daemon.delete_worktree(&merged, false).await.unwrap();
        daemon.delete_worktree(&unmerged, false).await.unwrap();

        assert!(
            !branch_exists(&repo, "feat"),
            "an ancestor of its base is deleted"
        );
        assert!(
            branch_exists(&repo, "unmerged"),
            "unmerged commits keep their branch"
        );
    }

    async fn assert_safe_removal_keeps_feat(
        daemon: &Arc<Daemon>,
        id: &WorktreeId,
        path: &Path,
        repo: &Path,
        why: &str,
    ) {
        let report = daemon
            .check_worktree_removal(id, "feat", path, true, false)
            .await
            .unwrap();

        assert!(report.refusals.is_empty(), "{:?}", report.lines);
        assert!(!path.exists(), "the checkout is removed");
        assert_eq!(branch_line(&report), format!("branch: kept — {why}"));
        assert!(branch_exists(repo, "feat"), "the branch survives");
    }

    #[tokio::test]
    async fn safe_removal_keeps_a_branch_checked_out_elsewhere() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["merge", "-q", "--ff-only", "feat"]);
        let other = root.join("other");
        git_in(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-f",
                other.to_str().unwrap(),
                "feat",
            ],
        );

        let why = format!("still checked out at {}", other.display());
        assert_safe_removal_keeps_feat(&daemon, &id, &path, &repo, &why).await;
    }

    #[tokio::test]
    async fn safe_removal_keeps_the_branch_named_as_the_base() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["merge", "-q", "--ff-only", "feat"]);
        git_in(&repo, &["config", "nebula.base", "feat"]);

        assert_safe_removal_keeps_feat(&daemon, &id, &path, &repo, "feat is the base").await;
    }

    #[tokio::test]
    async fn safe_removal_keeps_a_branch_its_base_only_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["branch", "-m", "main", "trunk"]);
        git_in(
            &repo,
            &["symbolic-ref", "refs/heads/alias", "refs/heads/feat"],
        );
        git_in(&repo, &["config", "nebula.base", "alias"]);

        assert_safe_removal_keeps_feat(&daemon, &id, &path, &repo, "the base alias is feat itself")
            .await;
    }

    #[tokio::test]
    async fn safe_removal_keeps_a_branch_only_a_remote_tracking_ref_contains() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["branch", "-m", "main", "trunk"]);
        git_in(
            &repo,
            &[
                "update-ref",
                "refs/remotes/origin/parent",
                "refs/heads/feat",
            ],
        );
        git_in(&repo, &["config", "nebula.base", "origin/parent"]);

        assert_safe_removal_keeps_feat(
            &daemon,
            &id,
            &path,
            &repo,
            "origin/parent is not a local branch or a remote default branch",
        )
        .await;
    }

    #[tokio::test]
    async fn safe_removal_check_refuses_a_locked_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["merge", "-q", "--ff-only", "feat"]);
        git_in(&repo, &["worktree", "lock", path.to_str().unwrap()]);

        let err = daemon
            .check_worktree_removal(&id, "feat", &path, false, false)
            .await
            .expect_err("--check refuses what the real run refuses");

        assert!(err.to_string().contains("locked"), "{err}");
        assert!(path.exists() && branch_exists(&repo, "feat"));
    }

    #[tokio::test]
    async fn worktree_delete_keeps_a_symbolic_ref_branch_and_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["merge", "-q", "--ff-only", "feat"]);
        git_in(
            &repo,
            &["symbolic-ref", "refs/heads/feat", "refs/heads/main"],
        );

        daemon.delete_worktree(&id, false).await.unwrap();

        assert!(!path.exists(), "the checkout is removed");
        assert!(branch_exists(&repo, "main"), "the symref target survives");
        assert!(branch_exists(&repo, "feat"), "the symref survives");
    }

    #[tokio::test]
    async fn safe_removal_keeps_a_branch_only_another_tracker_of_its_base_contains() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["branch", "-m", "main", "trunk"]);
        git_in(&repo, &["cherry-pick", "feat"]);
        git_in(&repo, &["update-ref", "refs/remotes/origin/parent", "HEAD"]);
        git_in(&repo, &["reset", "-q", "--hard", "HEAD~1"]);
        git_in(&repo, &["config", "remote.origin.url", "/nonexistent"]);
        git_in(
            &repo,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        );
        git_in(&repo, &["branch", "parent", "trunk"]);
        git_in(&repo, &["branch", "aaa", "feat"]);
        for tracker in ["aaa", "parent"] {
            git_in(
                &repo,
                &["config", &format!("branch.{tracker}.remote"), "origin"],
            );
            git_in(
                &repo,
                &[
                    "config",
                    &format!("branch.{tracker}.merge"),
                    "refs/heads/parent",
                ],
            );
        }
        git_in(&repo, &["config", "nebula.base", "parent"]);

        assert_safe_removal_keeps_feat(
            &daemon,
            &id,
            &path,
            &repo,
            "origin/parent is not a local branch or a remote default branch",
        )
        .await;
    }

    #[tokio::test]
    async fn safe_removal_keeps_a_branch_a_remote_head_outside_its_remote_contains() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (daemon, repo, id, path) = merged_branch_fixture(&root).await;
        git_in(&repo, &["branch", "-m", "main", "trunk"]);
        git_in(&repo, &["update-ref", "refs/stash", "refs/heads/feat"]);
        git_in(
            &repo,
            &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/stash"],
        );

        assert_safe_removal_keeps_feat(
            &daemon,
            &id,
            &path,
            &repo,
            "refs/stash is not a local branch or a remote default branch",
        )
        .await;
    }

    /// The replay is scoped to the synced project and skips archived rows.
    #[test]
    fn cwd_replay_skips_other_projects_and_archived_agents() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["p", "q"]);
        seed_worktree(&daemon, "p", "p-root", "/nebula-test/p", true);
        seed_worktree(&daemon, "q", "q-root", "/nebula-test/q", true);
        seed_worktree(&daemon, "q", "q-feat", "/nebula-test/q-feat", false);
        seed_agent(&daemon, "a1", "q-root", None);
        seed_agent(&daemon, "a2", "q-root", None);

        // Both agents report a cwd inside q-feat before it exists...
        daemon
            .store
            .delete_worktree(&WorktreeId("q-feat".into()))
            .unwrap();
        daemon.reparent_agent_by_cwd(&AgentId("a1".into()), "/nebula-test/q-feat", None, false);
        daemon.reparent_agent_by_cwd(&AgentId("a2".into()), "/nebula-test/q-feat", None, false);
        seed_worktree(&daemon, "q", "q-feat", "/nebula-test/q-feat", false);

        // ...but a replay for project p touches neither.
        let p = daemon
            .store
            .get_project(&ProjectId("p".into()))
            .unwrap()
            .unwrap();
        daemon.reparent_agents_by_last_cwd(&p);
        assert_eq!(agent_worktree(&daemon, "a1"), "q-root");

        // Archived agents stay put; live ones re-home.
        daemon
            .store
            .set_agent_archived(&AgentId("a2".into()), true)
            .unwrap();
        let q = daemon
            .store
            .get_project(&ProjectId("q".into()))
            .unwrap()
            .unwrap();
        daemon.reparent_agents_by_last_cwd(&q);
        assert_eq!(agent_worktree(&daemon, "a1"), "q-feat");
        assert_eq!(agent_worktree(&daemon, "a2"), "q-root");
    }

    #[tokio::test]
    async fn branch_checkout_resolution_switches_primary_and_refuses_parked_branches() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "feature"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        git_in(&repo, &["branch", "manual"]);
        std::fs::write(repo.join(".gitignore"), ".env\n").unwrap();
        git_in(&repo, &["add", ".gitignore"]);
        git_in(&repo, &["commit", "-m", "ignore env"]);
        git_in(&repo, &["branch", "main"]);
        std::fs::write(repo.join(".env"), "ISOLATION=ready\n").unwrap();
        std::fs::write(repo.join("dirty"), "preserved").unwrap();
        let manual = tmp.path().join("custom-checkout");
        git_in(
            &repo,
            &["worktree", "add", manual.to_str().unwrap(), "manual"],
        );
        let daemon = test_daemon();
        let EntityId::Project(project) =
            daemon.add_project(&repo, None, false, None).await.unwrap()
        else {
            panic!()
        };
        let EntityId::Worktree(primary) = daemon
            .resolve_branch_checkout(&project, "feature")
            .await
            .unwrap()
        else {
            panic!()
        };
        let (left, right) = tokio::join!(
            daemon.resolve_branch_checkout(&project, "main"),
            daemon.resolve_branch_checkout(&project, "main"),
        );
        let id = left.unwrap();
        assert_eq!(id, right.unwrap(), "racing callers reuse one checkout");
        let EntityId::Worktree(main) = id else {
            panic!()
        };
        assert_eq!(main, primary);
        let err = daemon
            .resolve_branch_checkout(&project, "manual")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already has a checkout"), "{err}");
        let ServerEvent::Snapshot { worktrees, .. } = daemon.snapshot().unwrap() else {
            panic!()
        };
        let main_path = &worktrees.iter().find(|w| w.id == main).unwrap().path;
        assert_eq!(worktrees.len(), 2);
        assert_eq!(git::list_worktrees(&repo).await.unwrap().len(), 2);
        assert_eq!(
            worktrees.iter().find(|w| w.id == primary).unwrap().path,
            repo.canonicalize().unwrap()
        );
        assert_eq!(main_path, &repo.canonicalize().unwrap());
        assert_eq!(
            std::fs::read_to_string(main_path.join(".env")).unwrap(),
            "ISOLATION=ready\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("dirty")).unwrap(),
            "preserved"
        );
        assert!(daemon
            .resolve_branch_checkout(&project, "does-not-exist")
            .await
            .is_err());
        assert!(!git::branch_exists(&repo, "does-not-exist").await);
        assert_eq!(git::current_branch(&repo).await.unwrap(), "main");
        assert!(!git::worktree_dir(&repo, "main").exists());
        assert!(git::branch_exists(&repo, "main").await);
        assert!(manual.exists());
        // The same-named branch in another host/project never shares an identity.
        let mut remote = daemon.store.get_project(&project).unwrap().unwrap();
        remote.id = ProjectId("offline-host".into());
        remote.host = Some("findl".into());
        remote.repo_path = tmp.path().join("offline/repo");
        daemon.store.insert_project(&remote).unwrap();
        let err = daemon
            .resolve_branch_checkout(&remote.id, "feature")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("host checkout is unavailable"));
    }

    #[tokio::test]
    async fn a_remote_project_at_the_same_path_leaves_the_local_ones_git_here() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-qb", "main"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let daemon = Daemon::new(
            Arc::new(Store::open(&tmp.path().join("state.sqlite")).unwrap()),
            HookEnv {
                port: 0,
                token: String::new(),
            },
        );
        let EntityId::Project(local) = daemon.add_project(&repo, None, false, None).await.unwrap()
        else {
            panic!("no project id");
        };
        let path = daemon.store.get_project(&local).unwrap().unwrap().repo_path;
        let EntityId::Project(anchor) = daemon
            .add_project(&path, None, false, Some("findl.nebula-test.invalid".into()))
            .await
            .unwrap()
        else {
            panic!("no project id");
        };

        let EntityId::Worktree(id) = daemon.create_worktree(&local, "feat", None).await.unwrap()
        else {
            panic!("no worktree id");
        };
        let checkout = daemon.store.get_worktree(&id).unwrap().unwrap().path;
        assert_eq!(git::current_branch(&checkout).await.unwrap(), "feat");

        let err = daemon
            .create_worktree(&anchor, "other", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("host checkout is unavailable"));
        assert!(!git::branch_exists(&path, "other").await);
    }

    /// A checkout is host + absolute path: the same path on two hosts is
    /// two projects, while the same host and path twice is still a duplicate.
    #[tokio::test]
    async fn remote_projects_on_different_hosts_may_share_a_path() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = Daemon::new(
            Arc::new(Store::open(&tmp.path().join("state.sqlite")).unwrap()),
            HookEnv {
                port: 0,
                token: String::new(),
            },
        );
        let path = Path::new("/home/andrei/vela-hub-fork");
        for host in ["findl.nebula-test.invalid", "leaseweb.nebula-test.invalid"] {
            daemon
                .add_project(path, None, false, Some(host.into()))
                .await
                .unwrap_or_else(|e| panic!("add {host}:{}: {e:#}", path.display()));
        }
        assert!(daemon
            .add_project(path, None, false, Some("findl.nebula-test.invalid".into()))
            .await
            .is_err());
        let (projects, ..) = daemon.store.load_tree().unwrap();
        let mut listed: Vec<_> = projects
            .iter()
            .map(|p| (p.host.as_deref(), p.repo_path.as_path()))
            .collect();
        listed.sort();
        assert_eq!(
            listed,
            vec![
                (Some("findl.nebula-test.invalid"), path),
                (Some("leaseweb.nebula-test.invalid"), path),
            ]
        );
    }

    #[tokio::test]
    async fn legacy_resume_requires_recovery_and_a_moving_shell_keeps_its_pty() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        git_in(&repo, &["branch", "feature"]);
        let db = tmp.path().join("state.sqlite");
        let daemon = Daemon::new(
            Arc::new(Store::open(&db).unwrap()),
            HookEnv {
                port: 0,
                token: String::new(),
            },
        );
        let EntityId::Project(project) =
            daemon.add_project(&repo, None, false, None).await.unwrap()
        else {
            panic!()
        };
        let EntityId::Worktree(primary) = daemon
            .resolve_branch_checkout(&project, "main")
            .await
            .unwrap()
        else {
            panic!()
        };
        // Deterministic inter-request race: resolution selected main, an explicit
        // switch ran before creation. Branch-bound creation must reject the new HEAD.
        daemon
            .checkout_primary(&project, "feature", None, false)
            .await
            .unwrap();
        let err = daemon
            .create_terminal(&primary, Some("main"), None)
            .unwrap_err();
        assert!(err.to_string().contains("expects branch \"main\""));
        let err = daemon
            .create_agent(
                &primary,
                Some("main"),
                "racer",
                AgentKind::Claude,
                None,
                None,
                false,
                None,
                WriterClaim::Off,
                None,
                false,
                CardLink::default(),
                None,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("expects branch \"main\""));
        // Explicit physical selectors retain their documented meaning.
        let EntityId::Terminal(physical) = daemon.create_terminal(&primary, None, None).unwrap()
        else {
            panic!()
        };
        daemon.close_terminal(&physical).unwrap();
        daemon
            .checkout_primary(&project, "main", None, false)
            .await
            .unwrap();
        seed_agent(
            &daemon,
            "legacy",
            primary.as_str(),
            Some("saved-conversation"),
        );
        daemon
            .store
            .set_agent_branch(&AgentId("legacy".into()), Some("main"))
            .unwrap();
        seed_terminal(&daemon, "legacy-shell", primary.as_str());
        daemon
            .store
            .set_terminal_branch(&TerminalId("legacy-shell".into()), Some("main"))
            .unwrap();
        // Persisted metadata can disagree with disk after external Git operations.
        git_in(&repo, &["checkout", "feature"]);
        drop(daemon);
        let daemon = Daemon::new(
            Arc::new(Store::open(&db).unwrap()),
            HookEnv {
                port: 0,
                token: String::new(),
            },
        );
        for session in [
            SessionRef::Agent(AgentId("legacy".into())),
            SessionRef::Terminal(TerminalId("legacy-shell".into())),
        ] {
            let err = daemon
                .ensure_session(&session, 80, 24)
                .err()
                .expect("resume must refuse mismatched files");
            assert!(err.to_string().contains("expects branch \"main\""), "{err}");
            assert!(!daemon.is_alive(&session));
        }
        let err = daemon.restart_agent(&AgentId("legacy".into())).unwrap_err();
        assert!(err.to_string().contains("expects branch \"main\""), "{err}");
        let ServerEvent::Snapshot { agents, .. } = daemon.snapshot().unwrap() else {
            panic!()
        };
        assert_eq!(agents[0].session_id.as_deref(), Some("saved-conversation"));
        // Explicitly restoring the files makes a stopped shell resumable again.
        git_in(&repo, &["checkout", "main"]);
        let id = TerminalId("idle".into());
        seed_terminal(&daemon, id.as_str(), primary.as_str());
        let idle = SessionRef::Terminal(id.clone());
        spawn_live(&daemon, idle.clone(), &repo, "exec sleep 60");
        let refusals = [
            daemon
                .checkout_primary(&project, "feature", None, false)
                .await
                .unwrap_err(),
            daemon
                .resolve_branch_checkout(&project, "feature")
                .await
                .unwrap_err(),
        ];
        for err in refusals {
            assert_eq!(
                err.to_string(),
                "primary has sessions on \"main\"; switching to \"feature\" stops idle (terminal)"
            );
        }
        assert!(daemon.is_alive(&idle));
        assert_eq!(git::current_branch(&repo).await.unwrap(), "main");
        daemon
            .checkout_primary(&project, "feature", None, true)
            .await
            .unwrap();
        assert!(
            !daemon.is_alive(&idle),
            "the confirmed switch stopped the idle shell"
        );
        assert_eq!(git::current_branch(&repo).await.unwrap(), "feature");
        assert_eq!(git::list_worktrees(&repo).await.unwrap().len(), 1);
        assert!(!git::worktree_dir(&repo, "feature").exists());
        daemon.close_terminal(&id).unwrap();
        daemon
            .checkout_primary(&project, "main", None, false)
            .await
            .unwrap();
        let shell = SessionRef::Terminal(TerminalId("legacy-shell".into()));
        let live = daemon.ensure_session(&shell, 80, 24).unwrap();
        // A sole calling shell may deliberately move itself and keep its PTY.
        daemon
            .checkout_primary(&project, "feature", Some(&shell), false)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(
            &live,
            &daemon.ensure_session(&shell, 80, 24).unwrap()
        ));
        let ServerEvent::Snapshot { terminals, .. } = daemon.snapshot().unwrap() else {
            panic!()
        };
        assert_eq!(terminals[0].branch.as_deref(), Some("feature"));
        daemon
            .close_terminal(&TerminalId("legacy-shell".into()))
            .unwrap();
    }

    fn git_in(repo: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn reparent_by_cwd_ignores_foreign_sessions_unless_capturing() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["p"]);
        seed_worktree(&daemon, "p", "root", "/nebula-test/p", true);
        seed_worktree(&daemon, "p", "feat", "/nebula-test/p-feat", false);
        seed_agent(&daemon, "a1", "root", Some("s1"));

        // A different session id on a non-capturing event (a nested claude
        // launched inside the agent's PTY) must not move the row.
        daemon.reparent_agent_by_cwd(
            &AgentId("a1".into()),
            "/nebula-test/p-feat",
            Some("s2"),
            false,
        );
        assert_eq!(agent_worktree(&daemon, "a1"), "root");

        // A capturing event (re)establishes ownership, so it may move it.
        daemon.reparent_agent_by_cwd(
            &AgentId("a1".into()),
            "/nebula-test/p-feat",
            Some("s2"),
            true,
        );
        assert_eq!(agent_worktree(&daemon, "a1"), "feat");
    }

    #[test]
    fn agent_command_children_are_shells_and_helpers_are_not() {
        // Command lines seen under live agents (`ps -o args=`), 2026-10-22.
        for command in [
            "/bin/zsh -c source /Users/u/.claude/shell-snapshots/snapshot-zsh-1792669510354-vg2mom.sh 2>/dev/null || true",
            "/bin/zsh -c sleep 40 && echo probe-ok",
            "/bin/bash -lc cargo test",
            "sh -c sleep 30; true",
        ] {
            assert!(is_shell_command(command.split_whitespace()), "{command}");
        }
        for helper in [
            "caffeinate -i -t 300",
            "npm exec mcp-remote https://mcp.exa.ai/mcp",
            "node /Users/u/.nvm/versions/node/v22.23.2/bin/rea mcp",
            "/Applications/ChatGPT.app/Contents/Resources/cua_node/bin/node_repl",
            "/opt/homebrew/Caskroom/codex/0.162.1/bin/codex-code-mode-host",
            "/bin/zsh -l",
            "bash --login",
            "sleep 30",
        ] {
            assert!(!is_shell_command(helper.split_whitespace()), "{helper}");
        }
    }

    #[test]
    fn nebula_hook_delivery_is_not_a_background_command() {
        for shell in ["/bin/sh", "/bin/bash", "/bin/zsh"] {
            let hook = crate::hooks::installer::hook_command("claude", "Stop");
            let args = format!("{shell} -c {hook}");
            assert!(!is_background_command(&args), "{args}");
        }
        assert!(is_background_command(
            "/bin/zsh -c sleep 40 && echo probe-ok"
        ));
    }

    #[test]
    fn claude_helper_wrapper_is_not_a_background_command() {
        // Claude Code keeps `git fsmonitor--daemon` alive under this wrapper
        // for the whole session (seen 2026-12-12); holding a Stop on it pins
        // the agent on running.
        let wrapper = r#"/bin/sh -c exec 3<&0; "$@" & watcher=$!; (read -r _ <&3; kill 0) & stopper=$!; wait $watcher; kill $stopper sh /opt/homebrew/bin/git -c core.fsmonitor= fsmonitor--daemon run"#;
        assert!(!is_background_command(wrapper));
    }

    #[test]
    fn cli_missing_message_names_the_binary_not_the_kind() {
        // Cursor ships its agent as `cursor-agent`; naming the kind would
        // send the user off to install the wrong thing.
        assert!(cli_missing_message(AgentKind::Cursor).starts_with("cursor-agent was not found"));
        assert!(cli_missing_message(AgentKind::Claude).starts_with("claude was not found"));
        assert!(cli_missing_message(AgentKind::Codex).starts_with("codex was not found"));
        assert!(cli_missing_message(AgentKind::Pi).starts_with("pi was not found"));
        assert!(cli_missing_message(AgentKind::Antigravity).starts_with("agy was not found"));
        // No "restart nebula": agent CLIs are spawned through the user's
        // login shell, so a fresh install is picked up on the next try.
        for kind in AgentKind::ALL {
            let msg = cli_missing_message(kind);
            assert!(msg.contains("try again"), "{msg}");
            assert!(!msg.contains("restart"), "{msg}");
        }
    }

    #[test]
    fn prewarm_pool_buffers_hooks_and_drops_dead_entries() {
        let daemon = test_daemon();
        let key = (WorktreeId("w1".into()), AgentKind::Claude);
        daemon.prewarmed.lock().unwrap().insert(
            key.clone(),
            PrewarmEntry {
                agent_id: AgentId("warm-1".into()),
                spawned_at: Instant::now(),
                model: None,
                effort: None,
                buffered_hooks: Vec::new(),
            },
        );

        // Hooks for the warm (row-less) id are buffered on the entry, not
        // dropped; hooks for unrelated unknown ids still vanish quietly.
        daemon.apply_hook_event(
            &AgentId("warm-1".into()),
            HookEvent::SessionStart { source: None },
            Some("sid-9".into()),
        );
        daemon.apply_hook_event(&AgentId("stranger".into()), HookEvent::Stop, None);
        {
            let pool = daemon.prewarmed.lock().unwrap();
            let entry = pool.get(&key).unwrap();
            assert_eq!(entry.buffered_hooks.len(), 1);
            assert_eq!(
                entry.buffered_hooks[0],
                (
                    HookEvent::SessionStart { source: None },
                    Some("sid-9".to_string())
                )
            );
        }

        // The buffer is bounded: overflow drops the oldest.
        for i in 0..(PREWARM_HOOK_BUFFER_CAP + 5) {
            daemon.apply_hook_event(
                &AgentId("warm-1".into()),
                HookEvent::Notification {
                    notification_type: Some(format!("n{i}")),
                },
                None,
            );
        }
        assert_eq!(
            daemon
                .prewarmed
                .lock()
                .unwrap()
                .get(&key)
                .unwrap()
                .buffered_hooks
                .len(),
            PREWARM_HOOK_BUFFER_CAP
        );

        // No live PTY backs the entry, so take() refuses it (create falls
        // back to a cold spawn) and reap clears it out.
        assert!(daemon
            .take_prewarmed(&WorktreeId("w1".into()), AgentKind::Claude, &None, &None)
            .is_none());
        assert!(daemon.prewarmed.lock().unwrap().is_empty());

        daemon.prewarmed.lock().unwrap().insert(
            key.clone(),
            PrewarmEntry {
                agent_id: AgentId("warm-2".into()),
                spawned_at: Instant::now(),
                model: None,
                effort: None,
                buffered_hooks: Vec::new(),
            },
        );
        daemon.reap_prewarmed();
        assert!(daemon.prewarmed.lock().unwrap().is_empty());
    }

    #[test]
    fn auto_archive_takes_only_stale_idle_unpinned_unattached_agents() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["p"]);
        seed_worktree(&daemon, "p", "w1", "/nebula-test/p", true);
        let day_ms = 24 * 3_600_000;
        let old = epoch_ms() - day_ms - 60_000;
        let recent = epoch_ms() - 60_000;
        let rows = [
            ("old-finished", AgentStatus::Finished, old, false),
            ("old-fresh", AgentStatus::Fresh, old, false),
            ("old-disconnected", AgentStatus::Disconnected, old, false),
            ("recent-finished", AgentStatus::Finished, recent, false),
            ("old-pinned", AgentStatus::Finished, old, true),
            ("old-running", AgentStatus::Running, old, false),
            ("old-feedback", AgentStatus::NeedsFeedback, old, false),
            ("old-attached", AgentStatus::Finished, old, false),
        ];
        for (id, status, stamp, pinned) in rows {
            daemon
                .store
                .insert_agent(&Agent {
                    id: AgentId(id.into()),
                    worktree_id: WorktreeId("w1".into()),
                    name: id.into(),
                    status,
                    archived: false,
                    archived_at: 0,
                    pinned,
                    kind: AgentKind::Claude,
                    model: None,
                    effort: None,
                    session_id: None,
                    sort_order: 0,
                    status_changed_at: stamp,
                    alive: false,
                    branch: None,
                    spawned_by: None,
                    writer: false,
                    card_id: None,
                    role: None,
                    dispatch_id: None,
                    program_msg: None,
                    code_mode_off: false,
                })
                .unwrap();
        }
        daemon.note_attached(&SessionRef::Agent(AgentId("old-attached".into())));
        let archived = |d: &Daemon| -> Vec<String> {
            let mut ids: Vec<String> = d
                .store
                .load_tree()
                .unwrap()
                .2
                .into_iter()
                .filter(|a| a.archived)
                .map(|a| a.id.0)
                .collect();
            ids.sort();
            ids
        };

        daemon.sweep_stale_agents(None);
        assert!(archived(&daemon).is_empty(), "\"off\" archives nothing");

        daemon.sweep_stale_agents(Some(Duration::from_secs(24 * 3600)));
        assert_eq!(
            archived(&daemon),
            vec!["old-disconnected", "old-finished", "old-fresh"]
        );
    }

    #[tokio::test]
    async fn disabled_prewarm_drains_live_pool() {
        let daemon = test_daemon();
        let cwd = tempfile::tempdir().unwrap();
        let warm = AgentId("warm-live".into());
        let pid = spawn_live(
            &daemon,
            SessionRef::Agent(warm.clone()),
            cwd.path(),
            "exec sleep 60",
        );
        daemon.prewarmed.lock().unwrap().insert(
            (WorktreeId("w1".into()), AgentKind::Claude),
            PrewarmEntry {
                agent_id: warm.clone(),
                spawned_at: Instant::now(),
                model: None,
                effort: None,
                buffered_hooks: Vec::new(),
            },
        );

        daemon.sweep_prewarmed(true);
        assert_eq!(
            daemon.prewarmed.lock().unwrap().len(),
            1,
            "young live slot kept"
        );

        daemon.sweep_prewarmed(false);
        assert!(daemon.prewarmed.lock().unwrap().is_empty());
        assert!(process_exits(pid).await, "warm CLI killed");
    }

    #[test]
    fn kill_prewarmed_in_scopes_to_worktrees() {
        let daemon = test_daemon();
        for (wt, id) in [("w1", "a"), ("w2", "b")] {
            daemon.prewarmed.lock().unwrap().insert(
                (WorktreeId(wt.into()), AgentKind::Codex),
                PrewarmEntry {
                    agent_id: AgentId(id.into()),
                    spawned_at: Instant::now(),
                    model: None,
                    effort: None,
                    buffered_hooks: Vec::new(),
                },
            );
        }
        daemon.kill_prewarmed_in(&[WorktreeId("w1".into())]);
        let pool = daemon.prewarmed.lock().unwrap();
        assert_eq!(pool.len(), 1);
        assert!(pool.contains_key(&(WorktreeId("w2".into()), AgentKind::Codex)));
    }

    #[test]
    fn reparent_by_cwd_skips_archived_agents() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["p"]);
        seed_worktree(&daemon, "p", "root", "/nebula-test/p", true);
        seed_worktree(&daemon, "p", "feat", "/nebula-test/p-feat", false);
        seed_agent(&daemon, "a1", "root", None);
        daemon
            .store
            .set_agent_archived(&AgentId("a1".into()), true)
            .unwrap();

        daemon.reparent_agent_by_cwd(&AgentId("a1".into()), "/nebula-test/p-feat", None, false);
        assert_eq!(agent_worktree(&daemon, "a1"), "root");
    }

    // ---- workspaces ----

    #[test]
    fn workspace_lifecycle_add_open_rename_delete() {
        let daemon = test_daemon();
        let EntityId::Workspace(id) = daemon.add_workspace(" client ").unwrap() else {
            panic!("add returns the workspace id");
        };
        // Name is trimmed; duplicates (trimmed) and blanks are refused.
        assert_eq!(
            daemon.store.get_workspace(&id).unwrap().unwrap().name,
            "client"
        );
        assert!(daemon.add_workspace("client").is_err());
        assert!(daemon.add_workspace("   ").is_err());

        // Adding never opens; open does (and re-opening is a quiet no-op).
        assert_eq!(
            daemon.store.active_workspace_id().unwrap().as_str(),
            "default"
        );
        daemon.open_workspace(&id).unwrap();
        assert_eq!(daemon.store.active_workspace_id().unwrap(), id);
        daemon.open_workspace(&id).unwrap();
        assert!(daemon.open_workspace(&WorkspaceId("ghost".into())).is_err());

        // Rename keeps names unique (a rename to itself is fine).
        daemon.rename_workspace(&id, "acme").unwrap();
        daemon.rename_workspace(&id, "acme").unwrap();
        assert!(daemon.rename_workspace(&id, "default").is_err());

        // Deleting the open workspace opens the surviving one first.
        daemon.remove_workspace(&id).unwrap();
        assert_eq!(
            daemon.store.active_workspace_id().unwrap().as_str(),
            "default"
        );
        assert!(daemon.store.get_workspace(&id).unwrap().is_none());

        // The last workspace can't go.
        assert!(daemon
            .remove_workspace(&WorkspaceId("default".into()))
            .is_err());
    }

    #[test]
    fn workspace_with_projects_refuses_deletion() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["p"]); // lands in 'default'
        let EntityId::Workspace(empty) = daemon.add_workspace("empty").unwrap() else {
            panic!("add returns the workspace id");
        };
        let err = daemon
            .remove_workspace(&WorkspaceId("default".into()))
            .unwrap_err();
        assert!(
            err.to_string().contains("1 project"),
            "helpful refusal: {err}"
        );
        // An empty, closed workspace deletes cleanly.
        daemon.remove_workspace(&empty).unwrap();
    }

    /// Reorders only see the project's own workspace: a move never swaps
    /// across workspaces, and other workspaces' sort orders stay untouched.
    #[test]
    fn move_project_is_scoped_to_the_workspace() {
        let daemon = test_daemon();
        seed_projects(&daemon, &["a", "b"]); // default ws, sort 0 and 1
        let EntityId::Workspace(other) = daemon.add_workspace("other").unwrap() else {
            panic!("add returns the workspace id");
        };
        daemon
            .store
            .insert_project(&Project {
                workspace_id: other.clone(),
                id: ProjectId("x".into()),
                name: "x".into(),
                repo_path: "/tmp/x".into(),
                sort_order: 1, // interleaves between a and b globally
                divider_after: false,
                divider_label: None,
                divider_before: false,
                divider_before_label: None,
                host: None,
            })
            .unwrap();

        daemon.move_project(&ProjectId("a".into()), 1).unwrap();
        let (projects, _, _, _) = daemon.store.load_tree().unwrap();
        let default_order: Vec<&str> = projects
            .iter()
            .filter(|p| p.workspace_id.as_str() == "default")
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(default_order, ["b", "a"], "a swapped with b, not x");
        let x = projects.iter().find(|p| p.name == "x").unwrap();
        assert_eq!(x.sort_order, 1, "other workspace untouched");
    }
}
