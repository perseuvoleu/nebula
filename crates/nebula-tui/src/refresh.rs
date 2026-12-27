//! `nebula refresh`: put the installed binary's daemon in place of the
//! running one and bring its agent sessions back.
//!
//! The command only starts the handoff: a process of its own session, with
//! no parent left, because stopping the daemon ends every PTY, the caller's
//! included. The handoff lists the live sessions, leaves them as a plan,
//! stops the old daemon and starts the new one, which resumes the plan at
//! boot (`nebula-daemon`'s `refresh.rs`).

use crate::ipc;
use anyhow::{anyhow, bail, Context, Result};
use nebula_core::refresh::{self, Plan, Report};
use nebula_core::{build_id, paths, Agent, AgentId, AgentStatus, Project, TerminalTab, Worktree};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::ChildStdout;
use tokio::time::Instant;

/// How long a calling session gets to end its turn before the daemon stops.
const CALLER_TURN_WAIT: Duration = Duration::from_secs(30);

/// A daemon stopping gives each PTY its hangup grace, then up to 10 s to
/// what else still runs.
const STOP_WAIT: Duration = Duration::from_secs(45);

/// The new daemon answers once its sessions are started again.
const START_WAIT: Duration = Duration::from_secs(60);

/// The longest one attempt leaves no daemon listening.
pub(crate) const GAP: Duration = STOP_WAIT.saturating_add(START_WAIT);

/// A client's own older binary may start a daemon in the gap between the
/// two; each attempt stops that one and starts ours.
const START_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Copy, Default)]
pub struct Opts {
    pub dry_run: bool,
    pub no_resume: bool,
}

/// What a refresh does to one live session.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fate {
    /// `cut`: it is mid-turn, and the turn ends with its process.
    Resume {
        cut: bool,
    },
    Skip(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    /// None for a shell tab.
    agent: Option<AgentId>,
    label: String,
    fate: Fate,
}

/// Every session whose process the local daemon holds. A remote project's
/// live in its host's daemon and keep running.
fn live_sessions(
    projects: &[Project],
    worktrees: &[Worktree],
    agents: &[Agent],
    terminals: &[TerminalTab],
) -> Vec<Row> {
    let local = |id: &nebula_core::WorktreeId, name: &str| {
        let w = worktrees.iter().find(|w| &w.id == id)?;
        let p = projects.iter().find(|p| p.id == w.project_id)?;
        p.host
            .is_none()
            .then(|| format!("{}/{}  {name}", p.name, w.branch))
    };
    let agents = agents.iter().filter(|a| a.alive).filter_map(|a| {
        Some(Row {
            agent: Some(a.id.clone()),
            label: format!("{} ({})", local(&a.worktree_id, &a.name)?, a.kind.as_str()),
            fate: match a.session_id {
                Some(_) => Fate::Resume {
                    cut: matches!(a.status, AgentStatus::Running | AgentStatus::NeedsFeedback),
                },
                None => Fate::Skip("no conversation id yet, nothing to resume"),
            },
        })
    });
    let shells = terminals.iter().filter(|t| t.alive).filter_map(|t| {
        Some(Row {
            agent: None,
            label: format!("{} (shell)", local(&t.worktree_id, &t.name)?),
            fate: Fate::Skip("shell tab: what runs in it ends, the tab reopens when attached"),
        })
    });
    agents.chain(shells).collect()
}

fn describe(rows: &[Row], no_resume: bool) -> Vec<String> {
    rows.iter()
        .map(|row| match &row.fate {
            Fate::Resume { .. } if no_resume => format!("  stop    {}", row.label),
            Fate::Resume { cut: true } => {
                format!("  resume  {}  mid-turn: the turn is cut", row.label)
            }
            Fate::Resume { cut: false } => format!("  resume  {}", row.label),
            Fate::Skip(why) => format!("  skip    {}  {why}", row.label),
        })
        .collect()
}

/// How the handoff ended, told to the command that waits on its stdout.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Outcome {
    error: Option<String>,
    /// Lines for the user, also in the log.
    lines: Vec<String>,
}

fn log_path() -> std::path::PathBuf {
    paths::log_dir().join("refresh.log")
}

/// The live sessions, None when no daemon runs.
async fn read_rows() -> Result<Option<Vec<Row>>> {
    if ipc::running_daemon_pid()?.is_none() {
        return Ok(None);
    }
    let (projects, worktrees, agents, terminals) =
        ipc::snapshot_of_any_version(&paths::socket_path()).await?;
    Ok(Some(live_sessions(
        &projects, &worktrees, &agents, &terminals,
    )))
}

/// `nebula refresh`.
pub async fn run(opts: Opts) -> Result<()> {
    if refresh::in_progress() {
        bail!(
            "a refresh is already running — see {}",
            log_path().display()
        );
    }
    let rows = match read_rows().await {
        Ok(rows) => rows,
        // The user gave the sessions up, so not knowing them stops nothing.
        Err(e) if opts.no_resume => {
            eprintln!("nebula: {e:#}");
            None
        }
        Err(e) => {
            return Err(e.context("cannot tell which sessions to resume (`nebula refresh --no-resume` restarts without them)"))
        }
    };
    println!("refresh onto {}", build_id::get());
    for line in describe(rows.as_deref().unwrap_or_default(), opts.no_resume) {
        println!("{line}");
    }
    if opts.dry_run {
        return Ok(());
    }

    std::fs::create_dir_all(paths::runtime_dir())?;
    let caller = ipc::env_agent_id()
        .map(AgentId)
        .filter(|id| rows.iter().flatten().any(|r| r.agent.as_ref() == Some(id)));
    let handoff = spawn_handoff(&caller, opts.no_resume)?;
    if caller.is_some() {
        println!(
            "\nThe daemon restarts when this turn ends, or in {}s. It ends this session too, which \
             comes back on this conversation: end your turn now, and do not run refresh again. \
             The result goes to {}",
            CALLER_TURN_WAIT.as_secs(),
            log_path().display()
        );
        return Ok(());
    }
    wait_for_outcome(handoff).await
}

/// The handoff's stdout ends with it, so one that died is noticed at once.
async fn wait_for_outcome(mut handoff: ChildStdout) -> Result<()> {
    let mut told = Vec::new();
    tokio::time::timeout(GAP * START_ATTEMPTS, handoff.read_to_end(&mut told))
        .await
        .with_context(|| format!("the handoff still runs — see {}", log_path().display()))??;
    let outcome: Outcome = serde_json::from_slice(&told).with_context(|| {
        format!(
            "the handoff ended without a result — see {}",
            log_path().display()
        )
    })?;
    for line in &outcome.lines {
        println!("{line}");
    }
    match outcome.error {
        Some(error) => bail!("{error}"),
        None => Ok(()),
    }
}

/// Start the handoff outside this process's session and family: a CLI that
/// is shut down with its PTY takes its descendants along. The log is only
/// appended to here: it may still belong to a refresh that runs.
fn spawn_handoff(caller: &Option<AgentId>, no_resume: bool) -> Result<ChildStdout> {
    use std::os::unix::process::CommandExt;
    std::fs::create_dir_all(paths::log_dir())?;
    let log = std::fs::File::options()
        .create(true)
        .append(true)
        .open(log_path())?;
    let mut cmd = std::process::Command::new(paths::installed_exe()?);
    cmd.arg("_refresh-handoff");
    if let Some(id) = caller {
        cmd.args(["--after-turn", id.as_str()]);
    }
    if no_resume {
        cmd.arg("--no-resume");
    }
    cmd.current_dir("/")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(log);
    // SAFETY: setsid, fork and _exit are async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            match libc::fork() {
                -1 => Err(std::io::Error::last_os_error()),
                0 => Ok(()),
                _ => libc::_exit(0),
            }
        });
    }
    // The child is the fork's parent, which is gone already.
    let mut child = cmd.spawn().context("start the refresh handoff")?;
    child.wait()?;
    let stdout = child.stdout.take().context("the handoff has no stdout")?;
    Ok(ChildStdout::from_std(stdout)?)
}

/// The detached half (`nebula _refresh-handoff`).
pub async fn run_handoff(after_turn: Option<AgentId>, no_resume: bool) -> Result<()> {
    let lock = refresh::try_lock()?;
    let mut outcome = Outcome::default();
    let ended = match &lock {
        Some(_) => {
            std::fs::File::create(log_path())?;
            hand_off(after_turn, no_resume, &mut outcome).await
        }
        None => Err(anyhow!("not started: another refresh is running")),
    };
    outcome.error = ended.err().map(|e| format!("{e:#}"));
    for line in outcome.lines.iter().chain(&outcome.error) {
        eprintln!("{line}");
    }
    // A caller inside a session does not wait for this.
    let _ = serde_json::to_writer(std::io::stdout(), &outcome);
    Ok(())
}

async fn hand_off(
    after_turn: Option<AgentId>,
    no_resume: bool,
    outcome: &mut Outcome,
) -> Result<()> {
    if let Some(caller) = after_turn {
        wait_for_turn_end(&caller).await;
    }
    let _ = std::fs::remove_file(refresh::plan_path());
    let _ = std::fs::remove_file(refresh::report_path());
    // Read again: turns ended and sessions started since the command ran.
    let rows = match no_resume {
        true => Vec::new(),
        false => read_rows().await?.unwrap_or_default(),
    };
    let sessions: Vec<AgentId> = rows
        .iter()
        .filter(|r| matches!(r.fate, Fate::Resume { .. }))
        .filter_map(|r| r.agent.clone())
        .collect();
    if !sessions.is_empty() {
        refresh::write_json(
            &refresh::plan_path(),
            &Plan {
                build: build_id::get().into(),
                sessions,
            },
        )?;
    }

    let env = daemon_env();
    // A plan nobody took would bring the sessions back after a later `nebula kill`.
    let pid = replace_daemon(&env).await.inspect_err(|_| {
        let _ = std::fs::remove_file(refresh::plan_path());
    })?;
    outcome
        .lines
        .push(format!("daemon {pid} runs {}", build_id::get()));

    let report: Report = refresh::take_json(&refresh::report_path()).unwrap_or_default();
    let label = |id: &AgentId| {
        rows.iter()
            .find(|r| r.agent.as_ref() == Some(id))
            .map_or_else(|| id.to_string(), |r| r.label.clone())
    };
    for id in &report.resumed {
        outcome.lines.push(format!("  resumed  {}", label(id)));
    }
    for (id, why) in &report.failed {
        outcome
            .lines
            .push(format!("  failed   {}  {why}", label(id)));
    }
    for row in &rows {
        if let Fate::Skip(why) = row.fate {
            outcome
                .lines
                .push(format!("  skipped  {}  {why}", row.label));
        }
    }
    let planned = rows
        .iter()
        .filter(|r| matches!(r.fate, Fate::Resume { .. }))
        .count();
    if report.resumed.len() + report.failed.len() < planned {
        bail!("the new daemon left no report on the {planned} sessions it was to resume; attach them to resume");
    }
    Ok(())
}

/// Let the session that asked finish its answer, so its conversation holds
/// the whole turn and its lead hears "finished", not "disconnected".
async fn wait_for_turn_end(caller: &AgentId) {
    let deadline = Instant::now() + CALLER_TURN_WAIT;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(500)).await;
        // A daemon this build cannot read tells nothing: wait the time out.
        let Ok((_, _, agents, _)) = ipc::snapshot_of_any_version(&paths::socket_path()).await
        else {
            continue;
        };
        let running = agents
            .iter()
            .any(|a| &a.id == caller && a.status == AgentStatus::Running);
        if !running {
            return;
        }
    }
}

/// Stop the running daemon and start this build's; its pid once it answers.
/// Only a daemon of another build is ever stopped again: one of ours has
/// already taken the plan.
async fn replace_daemon(env: &[(OsString, OsString)]) -> Result<u32> {
    let exe = paths::installed_exe()?;
    for _ in 0..START_ATTEMPTS {
        ipc::request_daemon_stop().await?;
        if !ipc::daemon_exits_within(STOP_WAIT).await {
            bail!(
                "the old daemon still runs {}s after it was told to stop; run `nebula refresh` again",
                STOP_WAIT.as_secs()
            );
        }
        let mut child = ipc::daemon_command(&exe)
            .env_clear()
            .envs(env.iter().cloned())
            .current_dir("/")
            .spawn()
            .context("start the new daemon")?;
        let deadline = Instant::now() + START_WAIT;
        loop {
            match answering_daemon(&paths::socket_path(), deadline).await {
                Some(Ok(pid)) if running_build() == build_id::get() => return Ok(pid),
                Some(_) => break,
                None => {}
            }
            // Ours is gone and no other daemon is booting.
            if child.try_wait()?.is_some() && ipc::running_daemon_pid()?.is_none() {
                break;
            }
            if Instant::now() >= deadline {
                bail!(
                    "the new daemon does not answer after {}s — check {}",
                    START_WAIT.as_secs(),
                    paths::daemon_log_path().display()
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    bail!(
        "no daemon of build {} came up — check {}",
        build_id::get(),
        paths::daemon_log_path().display()
    )
}

/// The pid of the daemon that answers, an error for one of another protocol
/// version, None while none does. A booting daemon accepts the connection
/// long before it answers on it, so the wait for the answer ends too.
async fn answering_daemon(sock: &Path, deadline: Instant) -> Option<Result<u32>> {
    let answer = async { ipc::handshake(ipc::try_connect(sock).await?).await };
    match tokio::time::timeout_at(deadline, answer).await.ok()? {
        Ok(conn) => Some(Ok(conn.daemon_pid)),
        Err(e) if e.is::<ipc::IncompatibleProtocol>() => Some(Err(e)),
        Err(_) => None,
    }
}

/// The build the answering daemon stamped before it opened its socket.
fn running_build() -> String {
    std::fs::read_to_string(paths::daemon_build_id_path())
        .unwrap_or_default()
        .trim()
        .into()
}

/// What a session sets for its own children. A daemon started from inside
/// one would hand these to every session it spawns.
const SESSION_ENV: [&str; 19] = [
    "OSC7577_TOKEN",
    "NEBULA_AGENT_ID",
    "NEBULA_API_URL",
    "NEBULA_API_TOKEN",
    "AI_AGENT",
    "CLAUDECODE",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_PERSONS_COREDUMP_FILTER",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SSE_PORT",
    "CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS",
];

/// The environment for the new daemon: the old one's where the system shows
/// it (Linux), else this process's, without what a session adds.
fn daemon_env() -> Vec<(OsString, OsString)> {
    let old = ipc::running_daemon_pid().ok().flatten().and_then(environ);
    let mut env = old.unwrap_or_else(|| std::env::vars_os().collect());
    env.retain(|(name, _)| !SESSION_ENV.iter().any(|s| name == s));
    env
}

#[cfg(target_os = "linux")]
fn environ(pid: i32) -> Option<Vec<(OsString, OsString)>> {
    use std::os::unix::ffi::OsStrExt;
    let text = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let env: Vec<_> = text
        .split(|b| *b == 0)
        .filter_map(|var| {
            let at = var.iter().position(|b| *b == b'=')?;
            let part = |bytes| std::ffi::OsStr::from_bytes(bytes).to_owned();
            Some((part(&var[..at]), part(&var[at + 1..])))
        })
        .collect();
    (!env.is_empty()).then_some(env)
}

#[cfg(not(target_os = "linux"))]
fn environ(_pid: i32) -> Option<Vec<(OsString, OsString)>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn from<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> T {
        serde_json::from_value(value).unwrap()
    }

    fn agent(name: &str, worktree: &str, status: &str, more: serde_json::Value) -> Agent {
        let mut row = json!({
            "id": name, "worktree_id": worktree, "name": name, "status": status,
            "archived": false, "session_id": "conv", "sort_order": 0, "alive": true,
        });
        row.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        from(row)
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_that_never_answers_does_not_hold_the_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("sock");
        let _silent = tokio::net::UnixListener::bind(&sock).unwrap();
        let bounded = async {
            let answer = answering_daemon(&sock, Instant::now() + START_WAIT).await;
            assert!(answer.is_none());
            assert!(ipc::snapshot_of_any_version(&sock).await.is_err());
        };
        tokio::time::timeout(START_WAIT * 2, bounded)
            .await
            .expect("still waiting for a daemon that never answers");
    }

    #[test]
    fn only_local_live_conversations_are_resumed() {
        let project = |id: &str, host| {
            from::<Project>(json!({
                "id": id, "name": id, "workspace_id": "default", "repo_path": "/r",
                "sort_order": 0, "divider_after": false, "divider_before": false, "host": host,
            }))
        };
        let worktree = |id: &str, project: &str| {
            from::<Worktree>(json!({
                "id": id, "project_id": project, "path": "/r", "branch": "main",
                "is_main": true, "sort_order": 0,
            }))
        };
        let shell: TerminalTab = from(json!({
            "id": "t", "worktree_id": "here", "name": "tab", "sort_order": 0, "alive": true,
        }));
        let rows = live_sessions(
            &[project("local", None), project("remote", Some("findl"))],
            &[worktree("here", "local"), worktree("there", "remote")],
            &[
                agent("done", "here", "finished", json!({})),
                agent("busy", "here", "running", json!({})),
                agent("asleep", "here", "finished", json!({ "alive": false })),
                agent("blank", "here", "fresh", json!({ "session_id": null })),
                agent("far", "there", "running", json!({})),
            ],
            &[shell],
        );
        let fates: Vec<_> = rows
            .iter()
            .map(|r| {
                let name = r.agent.as_ref().map_or("shell", |id| id.as_str());
                match r.fate {
                    Fate::Resume { cut: true } => (name, "cut"),
                    Fate::Resume { cut: false } => (name, "resume"),
                    Fate::Skip(_) => (name, "skip"),
                }
            })
            .collect();
        assert_eq!(
            fates,
            [
                ("done", "resume"),
                ("busy", "cut"),
                ("blank", "skip"),
                ("shell", "skip"),
            ]
        );
    }
}
