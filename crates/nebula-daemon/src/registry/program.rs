//! OSC 7501 and 7577 glue between the PTY layer and the daemon: the read-time
//! display merge, the debounced upsert, and the resume book's drain, forget
//! and sweep. Nothing 7501-derived is stored.

use super::Daemon;
use crate::pty::protocols::{status::ProgramState, ProtocolChange};
use crate::pty::PtySession;
use crate::resume::launch::{launcher, Launch};
use crate::resume::ResumeBook;
use nebula_core::{
    Agent, AgentStatus, Entity, ServerEvent, SessionRef, TerminalId, TerminalTab, Worktree,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// At most one status upsert per session per window (the spec's rate limit).
const UPSERT_DEBOUNCE: Duration = Duration::from_millis(100);

pub(super) struct ProgramHub {
    upsert_scheduled: Mutex<HashSet<SessionRef>>,
    book: ResumeBook,
    launch_locks: Mutex<HashMap<TerminalId, Weak<Mutex<()>>>>,
}

impl ProgramHub {
    pub(super) fn new(resume_data_dir: &Path) -> Self {
        Self {
            upsert_scheduled: Mutex::default(),
            book: ResumeBook::new(resume_data_dir),
            launch_locks: Mutex::default(),
        }
    }
}

/// A hook status on the tab wins; the 7501 view fills only an empty one.
/// While a view exists it also hides the 9;4 busy bit.
pub(super) fn decorate_terminal(t: &mut TerminalTab, s: Option<&PtySession>) {
    let view = s.and_then(PtySession::program_status);
    t.busy = view.is_none() && s.and_then(PtySession::progress_busy).unwrap_or(false);
    let Some(view) = view else {
        return;
    };
    if t.status.is_none() {
        if let Some(status) = displayed_status(view.state) {
            t.status = Some(status);
            t.status_changed_at = view.changed_ms;
        }
    }
    t.program_msg = view.msg;
}

/// An agent's status belongs to its hooks; 7501 adds only the message.
pub(super) fn decorate_agent(a: &mut Agent, s: Option<&PtySession>) {
    a.program_msg = s.and_then(PtySession::program_status).and_then(|v| v.msg);
}

fn displayed_status(state: ProgramState) -> Option<AgentStatus> {
    match state {
        ProgramState::Idle => None,
        ProgramState::Working => Some(AgentStatus::Running),
        ProgramState::Blocked => Some(AgentStatus::NeedsFeedback),
        ProgramState::Done => Some(AgentStatus::Finished),
        ProgramState::Error => Some(AgentStatus::Terminated),
    }
}

impl Daemon {
    /// Schedules one upsert per debounce window; the entity is built when the
    /// timer fires, so the latest view wins.
    pub(super) fn on_protocol_change(
        self: &Arc<Self>,
        session: &Arc<PtySession>,
        change: ProtocolChange,
    ) {
        if change.resume {
            self.accept_resume_reports(session);
        }
        if !change.status
            || !self
                .program
                .upsert_scheduled
                .lock()
                .unwrap()
                .insert(session.sref.clone())
        {
            return;
        }
        let (daemon, session) = (self.clone(), session.clone());
        tokio::spawn(async move {
            tokio::time::sleep(UPSERT_DEBOUNCE).await;
            daemon
                .program
                .upsert_scheduled
                .lock()
                .unwrap()
                .remove(&session.sref);
            if daemon.shutdown.is_cancelled() {
                return;
            }
            let _delivery = matches!(session.sref, SessionRef::Agent(_))
                .then(|| daemon.status_delivery.lock().unwrap());
            let entity = match &session.sref {
                SessionRef::Terminal(id) => daemon.terminal_entity(id).map(Entity::Terminal),
                SessionRef::Agent(id) => daemon.agent_entity(id).map(Entity::Agent),
            };
            if let Ok(entity) = entity {
                daemon.broadcast(ServerEvent::EntityUpserted { entity });
            }
        });
    }

    fn accept_resume_reports(&self, session: &Arc<PtySession>) {
        let SessionRef::Terminal(id) = &session.sref else {
            return;
        };
        let worktree = self
            .store
            .get_terminal(id)
            .ok()
            .flatten()
            .and_then(|t| self.store.get_worktree(&t.worktree_id).ok().flatten());
        let (Some(leader), Some(worktree)) = (session.child_pid, worktree) else {
            return;
        };
        let current = || self.current_pty(session);
        if !current() {
            return;
        }
        for report in session.take_resume_reports() {
            self.program
                .book
                .accept(id, report, leader, &worktree.path, current);
        }
    }

    /// Held across a terminal's session check, spawn and insert, so two
    /// first attaches cannot both spawn and the resumed PTY is never replaced.
    pub(super) fn terminal_launch_lock(&self, id: &TerminalId) -> Arc<Mutex<()>> {
        let mut locks = self.program.launch_locks.lock().unwrap();
        if let Some(lock) = locks.get(id).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(Mutex::new(()));
        locks.insert(id.clone(), Arc::downgrade(&lock));
        lock
    }

    pub(super) fn resume_launch(&self, t: &TerminalTab, w: &Worktree) -> Option<Launch> {
        let (command, cwd) = self.program.book.take_launch(&t.id, &w.path)?;
        launcher(&super::user_shell(), &command.argv, &cwd)
    }

    pub(super) fn forget_resume(&self, id: &TerminalId) {
        self.program.book.forget(id);
    }

    pub(crate) fn load_resume_records(&self) {
        self.program
            .book
            .load(|id| !matches!(self.store.get_terminal(id), Ok(None)));
    }

    /// Shutdown SIGHUPs every owner; their records must outlive it.
    pub(crate) fn sweep_resume_owners(&self) {
        if !self.shutdown.is_cancelled() {
            self.program.book.sweep();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::{ProtocolChange, UPSERT_DEBOUNCE};
    use crate::pty::redact::Redactor;
    use crate::pty::PtyEvent;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    use std::sync::atomic::{AtomicBool, Ordering};

    const BUILDING: &str = "Building";
    const VAULT_VALUE: &str = "vault-secret-0123456789";
    const REPORT_WAIT: Duration = Duration::from_secs(5);

    fn daemon() -> Arc<Daemon> {
        daemon_with(DaemonOverrides::default())
    }

    fn resume_daemon() -> (Arc<Daemon>, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon_with(DaemonOverrides {
            resume_data_dir: tmp.path().into(),
            ..DaemonOverrides::default()
        });
        (daemon, tmp)
    }

    fn daemon_with(overrides: DaemonOverrides) -> Arc<Daemon> {
        let daemon = Daemon::with_overrides(
            Arc::new(Store::open_in_memory().unwrap()),
            HookEnv {
                port: 0,
                token: String::new(),
            },
            overrides,
        );
        daemon
            .store
            .insert_project(&Project {
                workspace_id: Default::default(),
                id: ProjectId("p".into()),
                name: "p".into(),
                repo_path: std::env::temp_dir(),
                sort_order: 0,
                divider_after: false,
                divider_label: None,
                divider_before: false,
                divider_before_label: None,
                host: None,
            })
            .unwrap();
        daemon
            .store
            .insert_worktree(&Worktree {
                id: WorktreeId("wt".into()),
                project_id: ProjectId("p".into()),
                path: std::env::temp_dir(),
                branch: "main".into(),
                is_main: true,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            })
            .unwrap();
        daemon
    }

    fn terminal(daemon: &Daemon, id: &str) -> TerminalId {
        terminal_in(daemon, id, &WorktreeId("wt".into()))
    }

    fn terminal_in(daemon: &Daemon, id: &str, worktree: &WorktreeId) -> TerminalId {
        let id = TerminalId(id.into());
        daemon
            .store
            .insert_terminal(&TerminalTab {
                id: id.clone(),
                worktree_id: worktree.clone(),
                name: id.to_string(),
                sort_order: 0,
                alive: false,
                branch: None,
                busy: false,
                status: None,
                status_changed_at: 0,
                program_msg: None,
            })
            .unwrap();
        id
    }

    fn agent(daemon: &Daemon) -> AgentId {
        let id = AgentId("agent".into());
        daemon
            .store
            .insert_agent(&Agent {
                id: id.clone(),
                worktree_id: WorktreeId("wt".into()),
                name: "agent".into(),
                status: AgentStatus::Finished,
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
            })
            .unwrap();
        id
    }

    fn spawn(daemon: &Arc<Daemon>, sref: SessionRef, script: &str) -> Arc<PtySession> {
        spawn_with(daemon, sref, script, None)
    }

    fn spawn_with(
        daemon: &Arc<Daemon>,
        sref: SessionRef,
        script: &str,
        redactor: Option<Redactor>,
    ) -> Arc<PtySession> {
        daemon
            .spawn_session(
                sref,
                SpawnSpec {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), script.into()],
                    cwd: std::env::temp_dir(),
                    env: Vec::new(),
                    scrub_env: Vec::new(),
                    redactor,
                    cols: 80,
                    rows: 24,
                },
            )
            .unwrap()
    }

    fn vault() -> Option<Redactor> {
        Redactor::new(&[("API_KEY".into(), VAULT_VALUE.into())])
    }

    fn report_msg(msg: &str) -> String {
        format!(
            r"printf '\033]7501;state=working:msg={}\033\\';",
            STANDARD.encode(msg)
        )
    }

    fn report(state: &str) -> String {
        format!(r"printf '\033]7501;state={state}:msg=QnVpbGRpbmc=\033\\';")
    }

    async fn terminal_upsert(
        rx: &mut broadcast::Receiver<ServerEvent>,
        id: &TerminalId,
        want: impl Fn(&TerminalTab) -> bool,
    ) -> TerminalTab {
        tokio::time::timeout(REPORT_WAIT, async {
            loop {
                if let ServerEvent::EntityUpserted {
                    entity: Entity::Terminal(t),
                } = rx.recv().await.unwrap()
                {
                    if &t.id == id && want(&t) {
                        return t;
                    }
                }
            }
        })
        .await
        .expect("no matching terminal upsert")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_terminal_7501_report_maps_each_state_onto_the_tab() {
        let daemon = daemon();
        let id = terminal(&daemon, "states");
        let mut rx = daemon.events.subscribe();
        let script: String = ["working", "blocked", "done", "error", "idle"]
            .iter()
            .map(|s| format!("{} sleep 0.3;", report(s)))
            .chain(["sleep 5".to_string()])
            .collect();
        let session = spawn(&daemon, SessionRef::Terminal(id.clone()), &script);
        for want in [
            Some(AgentStatus::Running),
            Some(AgentStatus::NeedsFeedback),
            Some(AgentStatus::Finished),
            Some(AgentStatus::Terminated),
            None,
        ] {
            let tab = terminal_upsert(&mut rx, &id, |t| {
                t.status == want && t.program_msg.is_some()
            })
            .await;
            assert_eq!(tab.program_msg.as_deref(), Some(BUILDING), "{want:?}");
        }
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hook_status_on_the_same_tab_wins_over_7501() {
        let daemon = daemon();
        let id = terminal(&daemon, "hooked");
        daemon
            .store
            .set_terminal_status(&id, Some(AgentStatus::Finished))
            .unwrap();
        let mut rx = daemon.events.subscribe();
        let session = spawn(
            &daemon,
            SessionRef::Terminal(id.clone()),
            &format!("{} sleep 5", report("working")),
        );
        let tab = terminal_upsert(&mut rx, &id, |t| t.program_msg.is_some()).await;
        assert_eq!(tab.status, Some(AgentStatus::Finished));
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_agent_7501_report_sets_only_its_program_msg() {
        let daemon = daemon();
        let id = agent(&daemon);
        let mut rx = daemon.events.subscribe();
        let session = spawn(
            &daemon,
            SessionRef::Agent(id.clone()),
            &format!(r"printf '\033]9;4;3;\007'; {} sleep 5", report("done")),
        );
        let agent = tokio::time::timeout(REPORT_WAIT, async {
            loop {
                if let ServerEvent::EntityUpserted {
                    entity: Entity::Agent(a),
                } = rx.recv().await.unwrap()
                {
                    if a.id == id && a.program_msg.is_some() {
                        return a;
                    }
                }
            }
        })
        .await
        .expect("no agent upsert with a program_msg");
        assert_eq!(agent.program_msg.as_deref(), Some(BUILDING));
        assert_eq!(
            agent.status,
            AgentStatus::Running,
            "the 9;4 busy edge drives the status; 7501 done does not"
        );
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_vault_value_in_a_terminal_7501_msg_is_redacted_in_the_upsert_and_snapshot() {
        let daemon = daemon();
        let id = terminal(&daemon, "vault");
        let mut rx = daemon.events.subscribe();
        let session = spawn_with(
            &daemon,
            SessionRef::Terminal(id.clone()),
            &format!("{} sleep 5", report_msg(&format!("Job: {VAULT_VALUE}"))),
            vault(),
        );
        let tab = terminal_upsert(&mut rx, &id, |t| t.program_msg.is_some()).await;
        assert_eq!(tab.program_msg.as_deref(), Some("Job: [REDACTED:API_KEY]"));
        let ServerEvent::Snapshot { terminals, .. } = daemon.snapshot().unwrap() else {
            panic!("snapshot() returned another event");
        };
        let row = terminals.iter().find(|t| t.id == id).unwrap();
        assert_eq!(row.program_msg.as_deref(), Some("Job: [REDACTED:API_KEY]"));
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_vault_value_in_an_agent_7501_msg_is_redacted_in_the_upsert_and_snapshot() {
        let daemon = daemon();
        let id = agent(&daemon);
        let mut rx = daemon.events.subscribe();
        let session = spawn_with(
            &daemon,
            SessionRef::Agent(id.clone()),
            &format!("{} sleep 5", report_msg(&format!("Job: {VAULT_VALUE}"))),
            vault(),
        );
        let agent = tokio::time::timeout(REPORT_WAIT, async {
            loop {
                if let ServerEvent::EntityUpserted {
                    entity: Entity::Agent(a),
                } = rx.recv().await.unwrap()
                {
                    if a.id == id && a.program_msg.is_some() {
                        return a;
                    }
                }
            }
        })
        .await
        .expect("no agent upsert with a program_msg");
        assert_eq!(
            agent.program_msg.as_deref(),
            Some("Job: [REDACTED:API_KEY]")
        );
        let ServerEvent::Snapshot { agents, .. } = daemon.snapshot().unwrap() else {
            panic!("snapshot() returned another event");
        };
        let row = agents.iter().find(|a| a.id == id).unwrap();
        assert_eq!(row.program_msg.as_deref(), Some("Job: [REDACTED:API_KEY]"));
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ordinary_7501_msg_is_unchanged_under_a_vault() {
        let daemon = daemon();
        let id = terminal(&daemon, "vault-plain");
        let mut rx = daemon.events.subscribe();
        let session = spawn_with(
            &daemon,
            SessionRef::Terminal(id.clone()),
            &format!("{} sleep 5", report("working")),
            vault(),
        );
        let tab = terminal_upsert(&mut rx, &id, |t| t.program_msg.is_some()).await;
        assert_eq!(tab.program_msg.as_deref(), Some(BUILDING));
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_agent_upsert_waits_for_a_hook_delivery_in_flight() {
        let daemon = daemon();
        let id = agent(&daemon);
        let session = spawn(&daemon, SessionRef::Agent(id.clone()), "sleep 5");
        let mut rx = daemon.events.subscribe();
        let released = Arc::new(AtomicBool::new(false));
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let hook = {
            let (daemon, released) = (daemon.clone(), released.clone());
            std::thread::spawn(move || {
                let _delivery = daemon.status_delivery.lock().unwrap();
                held_tx.send(()).unwrap();
                std::thread::sleep(UPSERT_DEBOUNCE * 3);
                released.store(true, Ordering::SeqCst);
            })
        };
        held_rx.recv().unwrap();
        daemon.on_protocol_change(&session, ProtocolChange::ALL);
        tokio::time::timeout(REPORT_WAIT, async {
            loop {
                if let ServerEvent::EntityUpserted {
                    entity: Entity::Agent(a),
                } = rx.recv().await.unwrap()
                {
                    if a.id == id {
                        return;
                    }
                }
            }
        })
        .await
        .expect("no agent upsert");
        assert!(
            released.load(Ordering::SeqCst),
            "the agent upsert was published inside a hook delivery"
        );
        hook.join().unwrap();
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_7501_probe_reads_its_reply_before_the_da1_reply() {
        let daemon = daemon();
        let id = terminal(&daemon, "probe");
        let session = spawn(
            &daemon,
            SessionRef::Terminal(id),
            r"stty raw -echo; printf '\033]7501;?\033\\\033[c'; head -c 85 | cat -v; printf '|'; printf '\033]7501;?\007\033[c'; head -c 85 | cat -v; printf '|end'",
        );
        let replies = r"^[]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth^[\^[[?6c|";
        let deadline = Instant::now() + REPORT_WAIT;
        loop {
            let text = String::from_utf8_lossy(&session.snapshot(None).1).into_owned();
            if text.ends_with("|end") {
                assert_eq!(
                    text.matches(replies).count(),
                    2,
                    "ST and BEL probes: {text:?}"
                );
                break;
            }
            assert!(Instant::now() < deadline, "replies never arrived: {text:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_echoed_7501_reply_is_not_read_back_as_a_query() {
        let daemon = daemon();
        let id = terminal(&daemon, "echo");
        let session = spawn(
            &daemon,
            SessionRef::Terminal(id),
            r"stty echo -ctlecho; printf '\033]7501;?\033\\\033[c'; sleep 0.5; printf '|end'",
        );
        let deadline = Instant::now() + REPORT_WAIT;
        loop {
            let text = String::from_utf8_lossy(&session.snapshot(None).1).into_owned();
            if text.ends_with("|end") {
                let starts: Vec<usize> =
                    text.match_indices("\x1b]7501;?").map(|(i, _)| i).collect();
                assert_eq!(starts.len(), 2, "the query and one echoed reply: {text:?}");
                let da1 = text.find("\x1b[?6c").expect("no DA1 reply echoed");
                assert!(starts[1] < da1, "the 7501 reply precedes DA1: {text:?}");
                break;
            }
            assert!(Instant::now() < deadline, "the probe never ended: {text:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_7501_view_suppresses_the_busy_bit_for_display() {
        let daemon = daemon();
        let id = terminal(&daemon, "busy");
        let mut rx = daemon.events.subscribe();
        let session = spawn(
            &daemon,
            SessionRef::Terminal(id.clone()),
            &format!(
                r"printf '\033]9;4;3;\007'; sleep 0.3; {} sleep 5",
                report("working")
            ),
        );
        terminal_upsert(&mut rx, &id, |t| t.busy).await;
        let tab = terminal_upsert(&mut rx, &id, |t| t.status.is_some()).await;
        assert_eq!(tab.status, Some(AgentStatus::Running));
        assert!(!tab.busy, "9;4 busy is hidden while a 7501 view exists");
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lagged_watcher_reconciles_the_7501_view() {
        let daemon = daemon();
        let id = terminal(&daemon, "lagged");
        let mut rx = daemon.events.subscribe();
        let session = spawn(
            &daemon,
            SessionRef::Terminal(id.clone()),
            &format!("{} sleep 5", report("working")),
        );
        let deadline = Instant::now() + REPORT_WAIT;
        while session.snapshot(None).1.is_empty() {
            assert!(Instant::now() < deadline, "the report never arrived");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        while rx.try_recv().is_ok() {}
        let (tx, lagged) = broadcast::channel(1);
        for _ in 0..2 {
            tx.send(PtyEvent::Output {
                seq: 0,
                data: Vec::new(),
            })
            .unwrap();
        }
        daemon.watch_for_exit(session.clone(), lagged);
        let tab = terminal_upsert(&mut rx, &id, |_| true).await;
        assert_eq!(tab.status, Some(AgentStatus::Running));
        assert_eq!(tab.program_msg.as_deref(), Some(BUILDING));
        drop(tx);
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_replacement_pty_reports_while_the_old_one_is_debounced() {
        let daemon = daemon();
        let id = terminal(&daemon, "replaced");
        let sref = SessionRef::Terminal(id.clone());
        let mut rx = daemon.events.subscribe();
        let old = spawn(&daemon, sref.clone(), "sleep 5");
        daemon.on_protocol_change(&old, ProtocolChange::ALL);
        let new = spawn(&daemon, sref, &format!("{} sleep 5", report("working")));
        let tab = terminal_upsert(&mut rx, &id, |t| t.status.is_some()).await;
        assert_eq!(tab.status, Some(AgentStatus::Running));
        new.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dead_tab_shows_no_7501_status_or_message() {
        let daemon = daemon();
        let id = terminal(&daemon, "dead");
        let mut rx = daemon.events.subscribe();
        spawn(
            &daemon,
            SessionRef::Terminal(id.clone()),
            &format!("{} exit 0", report("working")),
        );
        terminal_upsert(&mut rx, &id, |t| !t.alive).await;
        tokio::time::sleep(UPSERT_DEBOUNCE * 3).await;
        let tab = daemon.terminal_entity(&id).unwrap();
        assert_eq!((tab.status, tab.program_msg), (None, None));
        while let Ok(ev) = rx.try_recv() {
            if let ServerEvent::EntityUpserted {
                entity: Entity::Terminal(t),
            } = ev
            {
                assert_eq!((t.status, t.program_msg), (None, None), "late upsert");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_7501_upsert_fires_after_shutdown() {
        let daemon = daemon();
        let id = terminal(&daemon, "shutdown");
        let mut rx = daemon.events.subscribe();
        let session = spawn(
            &daemon,
            SessionRef::Terminal(id.clone()),
            &format!("{} sleep 5", report("working")),
        );
        daemon.on_protocol_change(&session, ProtocolChange::ALL);
        daemon.shutdown.cancel();
        let upsert = tokio::time::timeout(UPSERT_DEBOUNCE * 5, rx.recv()).await;
        assert!(upsert.is_err(), "upsert after shutdown: {upsert:?}");
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_burst_of_1000_reports_upserts_at_most_ten_times_a_second() {
        let daemon = daemon();
        let id = terminal(&daemon, "burst");
        let mut rx = daemon.events.subscribe();
        let session = spawn(
            &daemon,
            SessionRef::Terminal(id.clone()),
            &format!(
                r"i=0; while [ $i -lt 1000 ]; do {} i=$((i+1)); done; printf '\033]7501;state=done\033\\'; sleep 5",
                report("working")
            ),
        );
        let first = terminal_upsert(&mut rx, &id, |_| true).await;
        let start = Instant::now();
        let mut upserts = 1;
        let mut last = first;
        while last.status != Some(AgentStatus::Finished) {
            last = terminal_upsert(&mut rx, &id, |_| true).await;
            upserts += 1;
        }
        let ceiling = (start.elapsed().as_secs_f64() * 10.0).floor() as usize + 2;
        assert!(
            upserts <= ceiling,
            "{upserts} upserts in {:?}",
            start.elapsed()
        );
        session.kill();
    }

    fn resume_file(daemon: &Daemon, id: &TerminalId) -> PathBuf {
        daemon.program.book.dir().join(format!("{}.json", id.0))
    }

    fn give_resume_file(daemon: &Daemon, id: &TerminalId) -> PathBuf {
        crate::resume::store::save(daemon.program.book.dir(), id, &Default::default()).unwrap();
        resume_file(daemon, id)
    }

    fn pi_report(pid: u32) -> crate::pty::protocols::resume::VerifiedReport {
        use crate::pty::protocols::resume::{ReportBody, VerifiedReport};
        VerifiedReport {
            pid: Some(pid),
            time: 1,
            body: Ok(ReportBody::Argv {
                argv: vec![
                    "pi".into(),
                    "--session".into(),
                    "0b3f2c1d-8e9a-4b5c-9d6e-7f8a9b0c1d2e".into(),
                ],
                cwd: None,
            }),
        }
    }

    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_signed_7577_report_from_a_tab_is_saved_for_that_tab() {
        let (daemon, _tmp) = resume_daemon();
        let id = terminal(&daemon, "reports");
        let session = spawn(
            &daemon,
            SessionRef::Terminal(id.clone()),
            r#"p="pid=$$:time=$(date +%s):argv=cGk=,LS1zZXNzaW9u,MGIzZjJjMWQtOGU5YS00YjVjLTlkNmUtN2Y4YTliMGMxZDJl"; m=$(printf '%s:%s' "$p" "$OSC7577_TOKEN" | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-64); printf '\033]7577;%s:mac=%s\033\\' "$p" "$m"; sleep 5"#,
        );
        let path = resume_file(&daemon, &id);
        let deadline = Instant::now() + REPORT_WAIT;
        while !path.exists() {
            assert!(Instant::now() < deadline, "no resume file at {path:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let saved = crate::resume::store::load_all(daemon.program.book.dir());
        let record = &saved[0].1.records[0];
        assert_eq!(saved[0].0, id);
        assert_eq!(Some(record.owner_pid), session.child_pid);
        assert_eq!(record.reported_argv[0], "pi");
        session.kill();
    }

    #[test]
    fn closing_a_tab_forgets_its_resume_file() {
        let (daemon, _tmp) = resume_daemon();
        let id = terminal(&daemon, "closed");
        let path = give_resume_file(&daemon, &id);
        daemon.close_terminal(&id).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn removing_a_project_forgets_its_tabs_resume_files() {
        let (daemon, _tmp) = resume_daemon();
        let id = terminal(&daemon, "in-project");
        let path = give_resume_file(&daemon, &id);
        daemon.remove_project(&ProjectId("p".into())).unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn deleting_a_worktree_forgets_its_tabs_resume_files() {
        let (daemon, tmp) = resume_daemon();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        ] {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        }
        let EntityId::Project(project) =
            daemon.add_project(&repo, None, false, None).await.unwrap()
        else {
            panic!("add_project returned no project");
        };
        let EntityId::Worktree(wt) = daemon
            .create_worktree(&project, "feat", None)
            .await
            .unwrap()
        else {
            panic!("create_worktree returned no worktree");
        };
        let id = terminal_in(&daemon, "in-worktree", &wt);
        let path = give_resume_file(&daemon, &id);
        daemon.delete_worktree(&wt, true).await.unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn boot_load_drops_resume_files_of_tabs_that_are_gone() {
        let (daemon, _tmp) = resume_daemon();
        let kept = terminal(&daemon, "kept");
        let kept_path = give_resume_file(&daemon, &kept);
        let orphan_path = give_resume_file(&daemon, &TerminalId("orphan".into()));
        daemon.load_resume_records();
        assert!(kept_path.exists());
        assert!(!orphan_path.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_exited_owner_is_swept_after_the_grace_unless_shutdown_began() {
        for shutting_down in [false, true] {
            let (daemon, tmp) = resume_daemon();
            let id = terminal(&daemon, "owner");
            let session = spawn(&daemon, SessionRef::Terminal(id.clone()), "sleep 30");
            let pid = session.child_pid.unwrap();
            daemon
                .program
                .book
                .accept(&id, pi_report(pid), pid, tmp.path(), || true);
            let path = resume_file(&daemon, &id);
            assert!(path.exists(), "the owner's record was saved");
            session.kill();
            let deadline = Instant::now() + REPORT_WAIT;
            while crate::resume::procs::ProcessProbe::info(&crate::resume::procs::SystemProbe, pid)
                .is_some()
            {
                assert!(Instant::now() < deadline, "owner {pid} never exited");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if shutting_down {
                daemon.shutdown.cancel();
            }
            daemon.sweep_resume_owners();
            daemon.program.book.sweep_at(now_ms() + 4_000);
            assert_eq!(
                path.exists(),
                shutting_down,
                "shutting down: {shutting_down}"
            );
        }
    }

    fn uid() -> u32 {
        unsafe { nix::libc::geteuid() }
    }

    fn resumable(tmp: &tempfile::TempDir, id: &TerminalId) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let tool = tmp.path().join("tool");
        let ran = tmp.path().join("ran");
        std::fs::write(
            &tool,
            format!("#!/bin/sh\npwd -P >> '{}'\nexec sleep 30\n", ran.display()),
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            tmp.path().join("resume.json"),
            format!(r#"{{"rules":[{{"program":"{}"}}]}}"#, tool.display()),
        )
        .unwrap();
        let cwd = std::fs::canonicalize(tmp.path()).unwrap().join("work");
        std::fs::create_dir(&cwd).unwrap();
        let record = crate::resume::store::StoredRecord {
            owner_pid: 1,
            owner_start: (1, 0),
            depth: 1,
            uid: uid(),
            reported_argv: vec![tool.display().to_string()],
            cwd: cwd.clone(),
            cwd_from_report: true,
            accepted_time: 1,
            owner_exited_at: None,
        };
        crate::resume::store::save(
            &tmp.path().join("resume"),
            id,
            &crate::resume::store::TerminalFile {
                records: vec![record],
            },
        )
        .unwrap();
        (ran, cwd)
    }

    fn repo_worktree(daemon: &Daemon, tmp: &tempfile::TempDir) -> WorktreeId {
        let repo = tmp.path().join("repo");
        if !repo.exists() {
            std::fs::create_dir(&repo).unwrap();
            let ok = std::process::Command::new("git")
                .args(["init", "-q", "-b", "main"])
                .arg(&repo)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git init");
        }
        let id = WorktreeId("repo".into());
        daemon
            .store
            .insert_worktree(&Worktree {
                id: id.clone(),
                project_id: ProjectId("p".into()),
                path: repo,
                branch: "main".into(),
                is_main: false,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 1,
            })
            .unwrap();
        id
    }

    fn shell_args(session: &PtySession) -> String {
        let out = std::process::Command::new("ps")
            .args(["-o", "args=", "-p"])
            .arg(session.child_pid.unwrap().to_string())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_concurrent_first_attaches_resume_the_program_once_in_its_cwd() {
        let (daemon, tmp) = resume_daemon();
        let id = terminal_in(&daemon, "resumed", &repo_worktree(&daemon, &tmp));
        let (ran, cwd) = resumable(&tmp, &id);
        daemon.load_resume_records();
        let sref = SessionRef::Terminal(id.clone());
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let attaches: Vec<_> = (0..2)
            .map(|_| {
                let (daemon, sref, barrier) = (daemon.clone(), sref.clone(), barrier.clone());
                tokio::task::spawn_blocking(move || {
                    barrier.wait();
                    daemon.ensure_session(&sref, 80, 24).unwrap()
                })
            })
            .collect();
        let mut sessions = Vec::new();
        for attach in attaches {
            sessions.push(attach.await.unwrap());
        }
        assert!(
            Arc::ptr_eq(&sessions[0], &sessions[1]),
            "both attaches got the one resumed session"
        );
        let deadline = Instant::now() + REPORT_WAIT;
        while !ran.exists() {
            assert!(Instant::now() < deadline, "the program never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            std::fs::read_to_string(&ran).unwrap(),
            format!("{}\n", cwd.display())
        );
        assert!(daemon
            .session(&sref)
            .is_some_and(|s| Arc::ptr_eq(&s, &sessions[0])));
        sessions[0].kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_spawn_spends_the_record_so_the_next_boot_gets_a_bare_shell() {
        let (daemon, tmp) = resume_daemon();
        let id = terminal_in(&daemon, "failed", &repo_worktree(&daemon, &tmp));
        let (ran, _) = resumable(&tmp, &id);
        daemon.load_resume_records();
        let sref = SessionRef::Terminal(id.clone());
        daemon.shutdown.cancel();
        assert!(daemon.ensure_session(&sref, 80, 24).is_err());
        assert!(!resume_file(&daemon, &id).exists());

        let rebooted = daemon_with(DaemonOverrides {
            resume_data_dir: tmp.path().into(),
            ..DaemonOverrides::default()
        });
        terminal_in(&rebooted, "failed", &repo_worktree(&rebooted, &tmp));
        rebooted.load_resume_records();
        let session = rebooted.ensure_session(&sref, 80, 24).unwrap();
        assert_eq!(
            shell_args(&session),
            format!("{} -l", super::super::user_shell())
        );
        assert!(!ran.exists());
        session.kill();
    }
}
