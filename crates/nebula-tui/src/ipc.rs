//! Client-side IPC: connect to the daemon (auto-spawning it when absent) and
//! perform the version handshake.

use anyhow::{bail, Context, Result};
use nebula_core::codec::{read_frame, write_frame};
use nebula_core::{
    paths, AgentId, ClientRequest, ProjectId, SendText, ServerEvent, WorktreeId, PROTOCOL_VERSION,
};
use std::{borrow::Cow, collections::HashMap, path::Path, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, BufReader};
use tokio::net::{unix::OwnedWriteHalf, UnixStream};

pub struct Connection {
    /// Buffered reads: a frame's header and payload come from one syscall.
    pub stream: BufReader<UnixStream>,
    pub daemon_pid: u32,
}

impl Connection {
    /// The socket's two halves; the reader starts with what is already buffered.
    pub fn into_split(self) -> (impl AsyncRead + Send + Unpin, OwnedWriteHalf) {
        let buffered = std::io::Cursor::new(self.stream.buffer().to_vec());
        let (read_half, write_half) = self.stream.into_inner().into_split();
        (BufReader::new(buffered.chain(read_half)), write_half)
    }
}

/// Connect, starting the installed binary's daemon when nothing is listening.
pub async fn connect_or_spawn() -> Result<Connection> {
    handshake(open_or_spawn(Duration::from_secs(3)).await?).await
}

/// A stream to the daemon, started here unless a `nebula refresh` is
/// replacing it: that one starts its own, and this waits for it.
async fn open_or_spawn(boot_wait: Duration) -> Result<UnixStream> {
    let refreshing = nebula_core::refresh::in_progress;
    open_or(&paths::socket_path(), boot_wait, refreshing, spawn_daemon).await
}

async fn open_or(
    sock: &Path,
    boot_wait: Duration,
    refreshing: impl Fn() -> bool,
    spawn: impl Fn() -> Result<()>,
) -> Result<UnixStream> {
    let refreshed_by = tokio::time::Instant::now() + crate::refresh::GAP;
    let mut deadline = None;
    loop {
        let error = match try_connect(sock).await {
            Ok(stream) => return Ok(stream),
            Err(e) => e,
        };
        let now = tokio::time::Instant::now();
        if refreshing() {
            if now >= refreshed_by {
                return Err(error).context("a `nebula refresh` still runs and no daemon came up");
            }
            deadline = None;
        } else {
            match deadline {
                None => {
                    spawn()?;
                    deadline = Some(now + boot_wait);
                }
                Some(at) if now >= at => {
                    return Err(error).with_context(|| {
                        format!(
                            "daemon did not come up on {} — check {}",
                            sock.display(),
                            paths::daemon_log_path().display()
                        )
                    })
                }
                Some(_) => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `nebula proxy`: pump stdin/stdout to this machine's daemon socket, no
/// framing, no handshake — the peer speaks the protocol itself. It is what
/// another nebula's relay runs over `ssh host nebula proxy` to reach this
/// daemon; spawning the daemon when none is listening keeps a fresh host
/// zero-setup. With `connect_only` (the board link) a missing daemon is
/// an error, so a stopped board host takes no write. Exits when either
/// side closes.
pub async fn proxy(connect_only: bool) -> Result<()> {
    let sock = paths::socket_path();
    let mut stream = match try_connect(&sock).await {
        Ok(s) => s,
        Err(e) if connect_only => return Err(e).context("no nebula daemon is running"),
        Err(_) => open_or_spawn(Duration::from_secs(5)).await?,
    };
    let (mut from_daemon, mut to_daemon) = stream.split();
    let (mut stdin, mut stdout) = (tokio::io::stdin(), tokio::io::stdout());
    tokio::select! {
        _ = tokio::io::copy(&mut stdin, &mut to_daemon) => {}
        _ = tokio::io::copy(&mut from_daemon, &mut stdout) => {}
    }
    Ok(())
}

pub(crate) async fn try_connect(sock: &std::path::Path) -> Result<UnixStream> {
    Ok(UnixStream::connect(sock).await?)
}

pub(crate) fn daemon_command(exe: &Path) -> std::process::Command {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("daemon")
        .env_remove("OSC7577_TOKEN")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // New *session*, not just a new process group: besides outliving this
    // client and skipping its terminal signals (Ctrl+C etc.), the daemon must
    // hold no controlling terminal. It shells out to the user's interactive
    // shell (CLI probes, login-shell agent wrap), and an interactive zsh that
    // can reach a tty via /dev/tty grabs its foreground process group —
    // SIGTTIN-stopping the TUI running on this terminal mid-frame.
    unsafe {
        cmd.pre_exec(|| {
            if libc_setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd
}

fn spawn_daemon() -> Result<()> {
    let exe = paths::installed_exe().context("resolve current_exe")?;
    daemon_command(&exe)
        .spawn()
        .context("spawn nebula daemon")?;
    Ok(())
}

/// True when the binary on disk is the build the running daemon was started
/// from, so a client re-execed into it can talk to that daemon.
pub(crate) fn installed_build_is_the_daemons() -> bool {
    let Ok(build) = std::fs::read_to_string(paths::daemon_build_id_path()) else {
        return false;
    };
    let version = paths::installed_exe()
        .and_then(|exe| std::process::Command::new(exe).arg("--version").output());
    !build.trim().is_empty()
        && version.is_ok_and(|v| String::from_utf8_lossy(&v.stdout).contains(build.trim()))
}

// Avoid a libc dependency for one call (same pattern as nebula-core's geteuid).
fn libc_setsid() -> i32 {
    extern "C" {
        fn setsid() -> i32;
    }
    unsafe { setsid() }
}

#[derive(Debug)]
pub(crate) struct IncompatibleProtocol(pub u32);

impl std::fmt::Display for IncompatibleProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let fix = match self.0 > PROTOCOL_VERSION {
            true => "relaunch this client from the upgraded nebula",
            false => "run `nebula refresh` (keeps agent sessions)",
        };
        write!(
            f,
            "daemon speaks protocol v{}, this client v{PROTOCOL_VERSION} — {fix}",
            self.0
        )
    }
}

impl std::error::Error for IncompatibleProtocol {}

pub(crate) async fn handshake(stream: UnixStream) -> Result<Connection> {
    handshake_as(stream, PROTOCOL_VERSION).await
}

async fn handshake_as(stream: UnixStream, protocol_version: u32) -> Result<Connection> {
    let mut stream = BufReader::new(stream);
    write_frame(&mut stream, &ClientRequest::Hello { protocol_version }).await?;
    match read_frame::<ServerEvent, _>(&mut stream).await? {
        Some(ServerEvent::HelloOk { daemon_pid, .. }) => Ok(Connection { stream, daemon_pid }),
        Some(ServerEvent::Incompatible {
            daemon_protocol_version,
        }) => Err(IncompatibleProtocol(daemon_protocol_version).into()),
        other => bail!("unexpected handshake reply: {other:?}"),
    }
}

/// Channel-based IPC handle for the TUI event loop: outbound requests go
/// through `tx`; inbound events arrive on `rx`. Reader/writer tasks own the
/// socket halves.
pub struct IpcChannels {
    pub tx: tokio::sync::mpsc::Sender<ClientRequest>,
    pub rx: tokio::sync::mpsc::Receiver<ServerEvent>,
}

pub fn split_connection(conn: Connection) -> IpcChannels {
    let (mut reader, mut write_half) = conn.into_split();
    let (event_tx, event_rx) = tokio::sync::mpsc::channel::<ServerEvent>(1024);
    let (req_tx, mut req_rx) = tokio::sync::mpsc::channel::<ClientRequest>(256);

    tokio::spawn(async move {
        while let Ok(Some(ev)) = read_frame::<ServerEvent, _>(&mut reader).await {
            if event_tx.send(ev).await.is_err() {
                break;
            }
        }
        // Dropping event_tx closes the channel, signalling disconnect.
    });

    tokio::spawn(async move {
        while let Some(req) = req_rx.recv().await {
            if write_frame(&mut write_half, &req).await.is_err() {
                break;
            }
        }
    });

    IpcChannels {
        tx: req_tx,
        rx: event_rx,
    }
}

/// NEBULA_AGENT_ID when it names a real agent session. Shell tabs export a
/// `term:`-prefixed id (hook routing for hand-run CLIs) that no agent row
/// matches — commands that resolve their own agent treat it as absent.
pub(crate) fn env_agent_id() -> Option<String> {
    std::env::var("NEBULA_AGENT_ID")
        .ok()
        .filter(|v| !v.is_empty() && !v.starts_with("term:"))
}

/// The calling agent session as `(id, name)`, for `nebula diagram new` to
/// record a diagram's owner. The id comes from the environment alone; the
/// name is a best-effort daemon lookup that never blocks or fails the verb.
pub async fn calling_session() -> Option<(String, Option<String>)> {
    let id = env_agent_id()?;
    let lookup = async {
        let stream = try_connect(&paths::socket_path()).await.ok()?;
        let mut conn = handshake(stream).await.ok()?;
        let (_, _, agents) = subscribe_snapshot(&mut conn).await.ok()?;
        agents
            .into_iter()
            .find(|a| a.id.as_str() == id)
            .map(|a| a.name)
    };
    let name = tokio::time::timeout(Duration::from_secs(2), lookup)
        .await
        .ok()
        .flatten();
    Some((id, name))
}

/// One-shot client for `nebula rename`, run from inside an agent session's
/// CLI: resolve the agent from NEBULA_AGENT_ID and ask the daemon to title
/// it. Never spawns a daemon — no daemon means no session worth titling.
///
/// Daemon-reported outcomes (renamed, or "already titled" on the non-force
/// path) both print and exit 0: for the model running this, a declined
/// auto-title is a settled answer, not a failure to retry.
pub async fn rename_current_agent(title: String, force: bool) -> Result<()> {
    let agent_id = env_agent_id().context(
        "NEBULA_AGENT_ID is not set — `nebula rename` only works from inside a \
             nebula agent session",
    )?;
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running — title unchanged");
    };
    let mut conn = handshake(stream).await?;
    let req_id = 1u64;
    let id = AgentId(agent_id);
    let request = if force {
        ClientRequest::RenameAgent {
            req_id,
            id,
            name: title.clone(),
        }
    } else {
        ClientRequest::AutoRenameAgent {
            req_id,
            id,
            name: title.clone(),
        }
    };
    write_frame(&mut conn.stream, &request).await?;
    loop {
        match read_frame::<ServerEvent, _>(&mut conn.stream).await? {
            Some(ServerEvent::Ack { req_id: r, .. }) if r == req_id => {
                println!("session renamed to \"{title}\"");
                return Ok(());
            }
            Some(ServerEvent::Error {
                req_id: Some(r),
                message,
            }) if r == req_id => {
                println!("nebula: {message}");
                return Ok(());
            }
            Some(_) => continue,
            None => bail!("daemon closed the connection before replying"),
        }
    }
}

/// One-shot client for `nebula add <dir>` (and bare `nebula <dir>`): resolve
/// the path locally — the daemon's cwd is not ours, so relative paths must be
/// absolutized here — and ask the daemon to register it as a project. The
/// daemon owns the rest: normalizing to the repo toplevel, naming the project
/// after the directory, rejecting non-repos and duplicates. Spawns a daemon
/// when none is running, same as launching the TUI would.
pub async fn add_project(path: String) -> Result<()> {
    // `host:/path` is a checkout on another machine — nothing to check
    // here; the daemon reads it over ssh (and expands a `~`).
    let (dir, host) = match nebula_core::remote::parse_spec(&path) {
        Some((host, remote_path)) => (std::path::PathBuf::from(remote_path), Some(host)),
        None => {
            let expanded = match (path.strip_prefix("~/"), std::env::var("HOME")) {
                (Some(rest), Ok(home)) => std::path::PathBuf::from(home).join(rest),
                _ => std::path::PathBuf::from(&path),
            };
            let dir = std::fs::canonicalize(&expanded)
                .with_context(|| format!("{} does not exist", expanded.display()))?;
            if !dir.is_dir() {
                bail!("{} is not a directory", dir.display());
            }
            (dir, None)
        }
    };
    let mut conn = connect_or_spawn().await?;
    let req_id = 1u64;
    write_frame(
        &mut conn.stream,
        &ClientRequest::AddProject {
            req_id,
            path: dir.clone(),
            name: None,
            create_missing: false,
            host: host.clone(),
        },
    )
    .await?;
    loop {
        match read_frame::<ServerEvent, _>(&mut conn.stream).await? {
            Some(ServerEvent::Ack { req_id: r, .. }) if r == req_id => {
                match host {
                    Some(h) => println!("added remote project {h}:{}", dir.display()),
                    None => println!("added project {}", dir.display()),
                }
                return Ok(());
            }
            Some(ServerEvent::Error {
                req_id: Some(r),
                message,
            }) if r == req_id => bail!("{message}"),
            Some(_) => continue,
            None => bail!("daemon closed the connection before replying"),
        }
    }
}

/// One `nebula workspace <op>` invocation, resolved and executed against the
/// daemon (spawned when absent, same as `nebula add`).
#[derive(Debug, Clone)]
pub enum WorkspaceOp {
    Add { name: String },
    Open { name: String },
    List,
    Delete { name: String },
    Rename { name: String, new_name: String },
}

/// One-shot client for `nebula workspace …`. Name→id resolution runs off a
/// snapshot (Subscribe's first reply), so the daemon's RPC surface stays
/// id-based for the TUI's picker.
pub async fn run_workspace_op(op: WorkspaceOp) -> Result<()> {
    use nebula_core::{Workspace, WorkspaceId};
    let mut conn = connect_or_spawn().await?;
    write_frame(&mut conn.stream, &ClientRequest::Subscribe).await?;
    let (workspaces, active, projects) = loop {
        match read_frame::<ServerEvent, _>(&mut conn.stream).await? {
            Some(ServerEvent::Snapshot {
                workspaces,
                active_workspace,
                projects,
                ..
            }) => break (workspaces, active_workspace, projects),
            Some(_) => continue,
            None => bail!("daemon closed the connection before sending a snapshot"),
        }
    };
    let resolve = |name: &str| -> Result<WorkspaceId> {
        workspaces
            .iter()
            .find(|w: &&Workspace| w.name == name)
            .map(|w| w.id.clone())
            .with_context(|| {
                let names: Vec<&str> = workspaces.iter().map(|w| w.name.as_str()).collect();
                format!(
                    "no workspace named '{name}' (available: {})",
                    names.join(", ")
                )
            })
    };
    let req_id = 1u64;
    let (request, done): (ClientRequest, String) = match op {
        WorkspaceOp::List => {
            for w in &workspaces {
                let marker = if w.id == active { "*" } else { " " };
                let count = projects.iter().filter(|p| p.workspace_id == w.id).count();
                println!(
                    "{marker} {}  ({count} project{})",
                    w.name,
                    if count == 1 { "" } else { "s" }
                );
            }
            return Ok(());
        }
        WorkspaceOp::Add { name } => (
            ClientRequest::AddWorkspace {
                req_id,
                name: name.clone(),
            },
            format!("workspace '{name}' added — open it with `nebula workspace open {name}`"),
        ),
        WorkspaceOp::Open { name } => (
            ClientRequest::OpenWorkspace {
                req_id,
                id: resolve(&name)?,
            },
            format!("workspace '{name}' opened"),
        ),
        WorkspaceOp::Delete { name } => (
            ClientRequest::RemoveWorkspace {
                req_id,
                id: resolve(&name)?,
            },
            format!("workspace '{name}' deleted"),
        ),
        WorkspaceOp::Rename { name, new_name } => (
            ClientRequest::RenameWorkspace {
                req_id,
                id: resolve(&name)?,
                name: new_name.clone(),
            },
            format!("workspace '{name}' renamed to '{new_name}'"),
        ),
    };
    write_frame(&mut conn.stream, &request).await?;
    loop {
        match read_frame::<ServerEvent, _>(&mut conn.stream).await? {
            Some(ServerEvent::Ack { req_id: r, .. }) if r == req_id => {
                println!("{done}");
                return Ok(());
            }
            Some(ServerEvent::Error {
                req_id: Some(r),
                message,
            }) if r == req_id => bail!("{message}"),
            Some(_) => continue,
            None => bail!("daemon closed the connection before replying"),
        }
    }
}

/// Ask a running daemon to shut down. Ok(false) when none is running.
pub async fn kill_daemon() -> Result<bool> {
    let asked = request_daemon_stop().await?;
    if asked {
        wait_for_daemon_exit().await;
    }
    Ok(asked)
}

/// A daemon that serves answers at once; one that is wedged never does.
const REPLY_WAIT: Duration = Duration::from_secs(10);

/// Tell a running daemon to stop, without waiting for it to.
///
/// A daemon on a different protocol version closes the socket right after
/// the handshake, so `Shutdown` can never reach it — exactly the situation
/// `nebula kill` exists to fix. Fall back to SIGTERM via the pidfile, guarded
/// by the daemon's flock so a stale pid is never signalled.
pub(crate) async fn request_daemon_stop() -> Result<bool> {
    let ask = async {
        let mut conn = handshake(try_connect(&paths::socket_path()).await?).await?;
        write_frame(&mut conn.stream, &ClientRequest::Shutdown).await?;
        anyhow::Ok(())
    };
    if matches!(tokio::time::timeout(REPLY_WAIT, ask).await, Ok(Ok(()))) {
        return Ok(true);
    }
    // Nothing listening — but a wedged or mid-boot daemon may still hold the
    // pidfile lock; the pidfile names it.
    let Some(pid) = running_daemon_pid()? else {
        return Ok(false);
    };
    if send_sigterm(pid) != 0 {
        bail!("failed to signal daemon pid {pid} — kill it manually");
    }
    Ok(true)
}

/// Outcome of `shutdown_if_idle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleShutdown {
    /// Nothing listening on the socket.
    NoDaemon,
    /// The daemon held no live PTYs and was shut down cleanly.
    ShutDown,
    /// Live sessions exist; the daemon was left running.
    SessionsLive { count: usize },
    /// A daemon is listening but its protocol version differs, so its
    /// session state can't be inspected.
    Skewed,
}

/// Shut the daemon down only when it holds no live PTYs — the post-upgrade
/// handoff. An idle daemon can die safely (the next client launch spawns one
/// from the new binary on disk); live sessions would be killed with it, so
/// their daemon is left alone and the restart stays the user's call.
pub async fn shutdown_if_idle() -> Result<IdleShutdown> {
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        return Ok(IdleShutdown::NoDaemon);
    };
    let Ok(mut conn) = handshake(stream).await else {
        return Ok(IdleShutdown::Skewed);
    };
    write_frame(&mut conn.stream, &ClientRequest::Subscribe).await?;
    loop {
        match read_frame::<ServerEvent, _>(&mut conn.stream).await? {
            Some(ServerEvent::Snapshot {
                agents, terminals, ..
            }) => {
                let live = agents.iter().filter(|a| a.alive).count()
                    + terminals.iter().filter(|t| t.alive).count();
                if live > 0 {
                    return Ok(IdleShutdown::SessionsLive { count: live });
                }
                write_frame(&mut conn.stream, &ClientRequest::Shutdown).await?;
                wait_for_daemon_exit().await;
                return Ok(IdleShutdown::ShutDown);
            }
            Some(_) => continue,
            None => bail!("daemon closed the connection before sending a snapshot"),
        }
    }
}

/// The pid of the daemon holding the pidfile's lock; None when none is alive.
pub(crate) fn running_daemon_pid() -> Result<Option<i32>> {
    let path = paths::pidfile_path();
    if !daemon_holds_pidfile_lock(&path) {
        return Ok(None);
    }
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .filter(|pid| *pid > 0)
        .map(Some)
        .context("daemon is running but its pidfile is unreadable — kill it manually")
}

/// Liveness = flock possession (mirrors the daemon's PidfileLock): if we can
/// take the lock ourselves, nobody holds it. Released on drop.
fn daemon_holds_pidfile_lock(path: &std::path::Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    else {
        return false;
    };
    flock_try_exclusive(file.as_raw_fd()) != 0
}

/// Poll until the daemon releases its pidfile lock, so a relaunch right after
/// `nebula kill` can't race the old daemon's teardown.
async fn wait_for_daemon_exit() {
    daemon_exits_within(Duration::from_secs(5)).await;
}

/// True once no daemon holds the pidfile lock, false if one still does.
pub(crate) async fn daemon_exits_within(wait: Duration) -> bool {
    let path = paths::pidfile_path();
    let deadline = tokio::time::Instant::now() + wait;
    while daemon_holds_pidfile_lock(&path) {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

// Tiny extern shims, same dep-light idiom as nebula_core::paths.
fn flock_try_exclusive(fd: i32) -> i32 {
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    unsafe { flock(fd, LOCK_EX | LOCK_NB) }
}

fn send_sigterm(pid: i32) -> i32 {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGTERM: i32 = 15;
    unsafe { kill(pid, SIGTERM) }
}

// ---- agent-facing control verbs (`nebula worktree new`, `nebula agent …`) ----

/// One tree snapshot over an already-handshaken connection: send Subscribe,
/// return the first Snapshot's rows. The connection keeps streaming deltas
/// afterwards, which the control verbs use to catch their own upserts.
pub(crate) async fn subscribe_snapshot(
    conn: &mut Connection,
) -> Result<(
    Vec<nebula_core::Project>,
    Vec<nebula_core::Worktree>,
    Vec<nebula_core::Agent>,
)> {
    let (projects, worktrees, agents, _) = subscribe_snapshot_with_terminals(conn).await?;
    Ok((projects, worktrees, agents))
}

pub(crate) async fn subscribe_snapshot_with_terminals(
    conn: &mut Connection,
) -> Result<(
    Vec<nebula_core::Project>,
    Vec<nebula_core::Worktree>,
    Vec<nebula_core::Agent>,
    Vec<nebula_core::TerminalTab>,
)> {
    write_frame(&mut conn.stream, &ClientRequest::Subscribe).await?;
    loop {
        match read_frame::<ServerEvent, _>(&mut conn.stream).await? {
            Some(ServerEvent::Snapshot {
                projects,
                worktrees,
                agents,
                terminals,
                ..
            }) => return Ok((projects, worktrees, agents, terminals)),
            Some(_) => continue,
            None => bail!("daemon closed the connection before the snapshot"),
        }
    }
}

/// The tree of the daemon at `sock`, asked in the daemon's own protocol
/// version when it is not ours: a refresh replaces an older daemon, and must
/// know its sessions first. An answer this build cannot decode is an error.
pub(crate) async fn snapshot_of_any_version(
    sock: &Path,
) -> Result<(
    Vec<nebula_core::Project>,
    Vec<nebula_core::Worktree>,
    Vec<nebula_core::Agent>,
    Vec<nebula_core::TerminalTab>,
)> {
    let ask = async {
        let mut conn = match handshake(try_connect(sock).await?).await {
            Err(e) => match e.downcast_ref() {
                Some(IncompatibleProtocol(version)) => {
                    handshake_as(try_connect(sock).await?, *version).await?
                }
                None => return Err(e),
            },
            conn => conn?,
        };
        subscribe_snapshot_with_terminals(&mut conn).await
    };
    tokio::time::timeout(REPLY_WAIT, ask)
        .await
        .context("the running daemon does not answer")?
}

/// `--project name@host` split into name and host; `None` for a local name.
/// A bare name means the local project when both exist (the panel's
/// `name @host` spelling, minus the space).
pub fn project_flag_host(flag: Option<&str>) -> Option<(&str, &str)> {
    flag?
        .rsplit_once('@')
        .filter(|(n, h)| !n.is_empty() && !h.is_empty())
}

/// Resolve which project a control verb targets: `--project <name>` wins,
/// otherwise the caller's own session (NEBULA_AGENT_ID) names it.
pub(crate) fn resolve_project(
    projects: &[nebula_core::Project],
    worktrees: &[nebula_core::Worktree],
    agents: &[nebula_core::Agent],
    project_flag: Option<&str>,
) -> Result<nebula_core::Project> {
    if let Some(flag) = project_flag {
        let (name, host) = match project_flag_host(Some(flag)) {
            Some((n, h)) => (n, Some(h)),
            None => (flag, None),
        };
        let mut named = projects.iter().filter(|p| p.name == name);
        let hit = match host {
            Some(h) => named.find(|p| p.host.as_deref() == Some(h)),
            None => {
                let all: Vec<_> = named.collect();
                all.iter()
                    .find(|p| p.host.is_none())
                    .or_else(|| all.first())
                    .copied()
            }
        };
        let hit = hit.with_context(|| {
            format!(
                "no project named \"{flag}\" (have: {})",
                projects
                    .iter()
                    .map(|p| match &p.host {
                        Some(h) => format!("{}@{h}", p.name),
                        None => p.name.clone(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        return Ok(hit.clone());
    }
    let agent_id = env_agent_id()
        .context("not inside a nebula agent session — pass --project <name> to pick the target")?;
    let agent = agents
        .iter()
        .find(|a| a.id.as_str() == agent_id)
        .context("this session's agent row is gone from the daemon")?;
    let worktree = worktrees
        .iter()
        .find(|w| w.id == agent.worktree_id)
        .context("this session's worktree is gone from the daemon")?;
    projects
        .iter()
        .find(|p| p.id == worktree.project_id)
        .context("this session's project is gone from the daemon")
        .cloned()
}

/// The connection closed or timed out after a request went out and before
/// its reply: the request may have taken effect.
#[derive(Debug, PartialEq, Eq)]
pub struct ReplyLost(pub &'static str);

impl std::fmt::Display for ReplyLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ReplyLost {}

pub(crate) const CLOSED: ReplyLost = ReplyLost("daemon closed the connection before replying");

/// The next frame after a request went out. A wait past a minute, a
/// closed connection and a failed or cut read are all [`ReplyLost`].
pub(crate) async fn read_reply(conn: &mut Connection) -> Result<ServerEvent> {
    let read = read_frame::<ServerEvent, _>(&mut conn.stream);
    match tokio::time::timeout(Duration::from_secs(60), read).await {
        Err(_) => Err(ReplyLost("timed out waiting for the daemon's reply").into()),
        Ok(Err(why)) => Err(anyhow::Error::new(why)
            .context(ReplyLost("the connection failed before the daemon replied"))),
        Ok(Ok(None)) => Err(CLOSED.into()),
        Ok(Ok(Some(event))) => Ok(event),
    }
}

/// Await the Ack (or Error) for `req_id`, collecting entity upserts seen on
/// the way; the daemon broadcasts the created row just before the Ack.
pub(crate) async fn await_ack(
    conn: &mut Connection,
    req_id: u64,
    upserts: &mut Vec<nebula_core::Entity>,
) -> Result<Option<nebula_core::EntityId>> {
    loop {
        match read_reply(conn).await? {
            ServerEvent::Ack { req_id: r, created } if r == req_id => return Ok(created),
            ServerEvent::Error {
                req_id: Some(r),
                message,
            } if r == req_id => bail!("{message}"),
            ServerEvent::EntityUpserted { entity } => upserts.push(entity),
            _ => continue,
        }
    }
}

/// `nebula worktree new <name> [--from <ref>] [--project <name>]`.
pub async fn worktree_new(
    name: String,
    from: Option<String>,
    project_flag: Option<String>,
) -> Result<()> {
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;
    let branch = crate::branch_name::slugify(&name);
    if branch.is_empty() {
        bail!("worktree name slugifies to nothing: {name:?}");
    }
    let path = create_worktree_path(&mut conn, &project.id, &branch, from).await?;
    println!(
        "{}",
        serde_json::json!({
            "project": project.name,
            "branch": branch,
            "path": path,
        })
    );
    Ok(())
}

/// Ask the daemon for a worktree on `branch` (created from `base`, or the
/// primary's HEAD) and return the checkout's path once its row lands.
pub(crate) async fn create_worktree_path(
    conn: &mut Connection,
    project: &nebula_core::ProjectId,
    branch: &str,
    base: Option<String>,
) -> Result<Option<String>> {
    let req_id = 1u64;
    write_frame(
        &mut conn.stream,
        &ClientRequest::CreateWorktree {
            req_id,
            project: project.clone(),
            branch: branch.to_string(),
            base,
        },
    )
    .await?;
    let mut upserts = Vec::new();
    let created = await_ack(conn, req_id, &mut upserts).await?;
    let find_path = |upserts: &[nebula_core::Entity]| {
        upserts.iter().find_map(|e| match e {
            nebula_core::Entity::Worktree(w)
                if Some(&nebula_core::EntityId::Worktree(w.id.clone())) == created.as_ref() =>
            {
                Some(w.path.display().to_string())
            }
            _ => None,
        })
    };
    let mut path = find_path(&upserts);
    // The row's upsert can land just after the Ack — give it a moment so
    // the caller (a session about to spawn a worker) gets the path.
    // One deadline owns the whole read loop. A timeout returns an error and
    // the caller abandons this connection; never retry a partially read frame.
    tokio::time::timeout(Duration::from_secs(2), async {
        while path.is_none() {
            let Some(event) = read_frame::<ServerEvent, _>(&mut conn.stream).await? else {
                bail!("connection closed while waiting for the created worktree row");
            };
            if let ServerEvent::EntityUpserted { entity } = event {
                upserts.push(entity);
                path = find_path(&upserts);
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("worktree was acknowledged but its row did not arrive; inspect before retrying")??;
    Ok(path)
}

/// `nebula switch <branch> [--from <base>] [--worktree] [--project <name>]`
/// — land the calling shell on a branch. A branch is *where the project
/// is*: without `--worktree` it is checked out in the primary checkout
/// (created first, like `git checkout -b`, from the branch the caller is
/// on) and the shell `cd`s to the project's own path. `--worktree` gives
/// the branch its own directory instead — the way parallel work runs. A
/// branch always targets primary unless --worktree explicitly selects a
/// separate checkout. Inside a nebula terminal the `cd` is
/// typed into that tab's PTY, so the shell lands there once this command
/// returns; elsewhere the path is printed for the caller to `cd` into.
pub async fn switch(
    branch: String,
    from: Option<String>,
    worktree: bool,
    project_flag: Option<String>,
    stop_busy: bool,
) -> Result<()> {
    let branch = branch.trim().to_string();
    if branch.is_empty() {
        bail!("branch name is empty");
    }
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let project = match resolve_project(&projects, &worktrees, &agents, project_flag.as_deref()) {
        Ok(p) => p,
        // A shell tab (or any shell) names no agent: the checkout the
        // caller stands in picks the project.
        Err(e) => project_owning_cwd(&projects, &worktrees).ok_or(e)?,
    };
    let primary = worktrees
        .iter()
        .find(|w| w.project_id == project.id && w.is_main)
        .context("the project has no primary checkout row")?;
    let existing = worktrees
        .iter()
        .find(|w| w.project_id == project.id && w.branch == branch);
    let local = project.host.is_none();
    let base = from.or_else(|| local.then(current_branch_here).flatten());
    // Host paths must never be interpreted as paths on this CLI's machine.
    // CheckoutPrimary resolves/fetches remote branches on their owning daemon.
    let pre_existing = local && git_branch_exists(&project.repo_path, &branch);
    let mover = calling_session_ref(&agents).filter(|_| local);
    let terminal = match &mover {
        Some(nebula_core::SessionRef::Terminal(id)) => Some(id.0.clone()),
        _ => None,
    };
    let (path, created, checked_out) = match existing.filter(|_| worktree) {
        Some(w) => (Some(w.path.display().to_string()), false, false),
        None if worktree => (
            create_worktree_path(
                &mut conn,
                &project.id,
                &branch,
                base.filter(|_| !pre_existing),
            )
            .await?,
            true,
            false,
        ),
        None => {
            let created_at = if local && !pre_existing {
                Some(git_create_branch(
                    &project.repo_path,
                    &branch,
                    base.as_deref(),
                )?)
            } else {
                None
            };
            let req_id = 1u64;
            write_frame(
                &mut conn.stream,
                &ClientRequest::CheckoutPrimary {
                    req_id,
                    project: project.id.clone(),
                    branch: branch.clone(),
                    mover: mover.clone(),
                    stop_busy,
                },
            )
            .await?;
            let mut upserts = Vec::new();
            if let Err(err) = await_ack(&mut conn, req_id, &mut upserts).await {
                // A lost reply may hide a switch that happened; only a refusal proves the branch unused.
                if let Some(sha) = created_at.filter(|_| err.downcast_ref::<ReplyLost>().is_none())
                {
                    git_delete_branch_at(&project.repo_path, &branch, &sha);
                }
                return Err(with_busy_hint(err, RERUN_WITH_STOP_BUSY));
            }
            (
                Some(primary.path.display().to_string()),
                local && !pre_existing,
                true,
            )
        }
    };
    let Some(path) = path else {
        bail!("the daemon created the checkout but never reported its path");
    };
    if let Some(host) = &project.host {
        // Relay snapshots can retain vanished paths. Verify on the owning host,
        // never against a coincident directory on this CLI's machine.
        let git_dir = std::path::Path::new(&path).join(".git");
        let check = format!(
            "test -e {}",
            nebula_core::remote::ssh_quote(&git_dir.to_string_lossy())
        );
        crate::remote_cli::ssh(host, &check, false).with_context(|| {
            format!("checkout at {host}:{path} is unavailable; restore it or reconnect the host and retry; no cd was sent")
        })?;
    } else if !std::path::Path::new(&path).join(".git").exists() {
        bail!("checkout at {path} is unavailable; restore it and retry; no cd was sent");
    }
    if let Some(id) = &terminal {
        // The shell is blocked on this very command; the tty queues the
        // line and the shell runs it at its next prompt, like typed-ahead
        // input.
        let line = format!("cd '{}'\n", path.replace('\'', "'\\''"));
        write_frame(
            &mut conn.stream,
            &ClientRequest::Input {
                session: nebula_core::SessionRef::Terminal(nebula_core::TerminalId(id.clone())),
                data: line.into_bytes(),
            },
        )
        .await?;
    }
    println!(
        "{}",
        serde_json::json!({
            "project": project.name,
            "branch": branch,
            "path": path,
            "created": created,
            "checked_out_in_primary": checked_out,
            "cd": terminal.is_some(),
        })
    );
    if let Some(host) = &project.host {
        eprintln!("checkout on {host}: {path} (local shell unchanged)");
    } else if terminal.is_none() {
        eprintln!("cd '{path}'");
    }
    Ok(())
}

fn git_branch_exists(repo: &std::path::Path, branch: &str) -> bool {
    std::process::Command::new("git")
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .current_dir(repo)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// `git branch <name> [<base>]` in the repo — no base means the primary's
/// HEAD, like git itself.
fn git_create_branch(repo: &std::path::Path, branch: &str, base: Option<&str>) -> Result<String> {
    let mut args = vec!["branch", branch];
    args.extend(base);
    let out = std::process::Command::new("git")
        .args(&args)
        .current_dir(repo)
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!(
            "git branch {branch} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
        .current_dir(repo)
        .output()
        .context("running git")?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Deletes `branch` only while it still points at `sha`, so a branch someone
/// else moved meanwhile survives.
fn git_delete_branch_at(repo: &std::path::Path, branch: &str, sha: &str) {
    let deleted = std::process::Command::new("git")
        .args(["update-ref", "-d", &format!("refs/heads/{branch}"), sha])
        .current_dir(repo)
        .output()
        .is_ok_and(|o| o.status.success());
    if !deleted {
        eprintln!("left branch {branch} in place: it moved after this switch created it");
    }
}

/// The branch checked out in the current directory; `None` when detached
/// or outside a checkout (the daemon then branches from the primary's
/// HEAD).
fn current_branch_here() -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let name = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// The project whose checkout contains the current directory (deepest
/// match), for verbs run from a plain shell.
fn project_owning_cwd(
    projects: &[nebula_core::Project],
    worktrees: &[nebula_core::Worktree],
) -> Option<nebula_core::Project> {
    let cwd = std::env::current_dir().ok()?;
    let cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);
    let owner = worktrees
        .iter()
        .map(|w| {
            (
                w,
                std::fs::canonicalize(&w.path).unwrap_or_else(|_| w.path.clone()),
            )
        })
        .filter(|(_, p)| cwd.starts_with(p))
        .max_by_key(|(_, p)| p.components().count())?
        .0;
    projects.iter().find(|p| p.id == owner.project_id).cloned()
}

/// Print a removal-style request's verdict lines, then its outcome.
async fn await_report(conn: &mut Connection, req_id: u64) -> Result<()> {
    loop {
        let event = tokio::time::timeout(
            Duration::from_secs(120),
            read_frame::<ServerEvent, _>(&mut conn.stream),
        )
        .await
        .context("timed out waiting for the daemon's reply")??;
        match event {
            Some(ServerEvent::Report { req_id: r, lines }) if r == req_id => {
                for line in lines {
                    println!("{line}");
                }
            }
            Some(ServerEvent::Ack { req_id: r, .. }) if r == req_id => return Ok(()),
            Some(ServerEvent::Error {
                req_id: Some(r),
                message,
            }) if r == req_id => bail!("{message}"),
            Some(_) => continue,
            None => bail!("daemon closed the connection before replying"),
        }
    }
}

/// Check or remove a clean, merged, session-free checkout by stable ID.
pub async fn worktree_delete_safe(
    id: String,
    branch: String,
    path: std::path::PathBuf,
    check: bool,
    with_archived: bool,
    project_flag: Option<String>,
) -> Result<()> {
    let stream = try_connect(&paths::socket_path())
        .await
        .context("no nebula daemon is running")?;
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;
    let worktree = worktrees
        .iter()
        .find(|w| w.id.as_str() == id && w.project_id == project.id)
        .context("Checkout no longer available in this project")?;
    write_frame(
        &mut conn.stream,
        &ClientRequest::CheckWorktreeRemoval {
            req_id: 1,
            id: worktree.id.clone(),
            branch: branch.clone(),
            path: path.clone(),
            delete: !check,
            report: Some(nebula_core::RemovalFlags { with_archived }),
        },
    )
    .await?;
    await_report(&mut conn, 1).await?;
    match check {
        true => println!("verdict: safe to remove (--check: nothing changed)"),
        false => println!("removed {}", path.display()),
    }
    Ok(())
}

/// `nebula worktree prune [--check] [--with-archived] [--project <name>]`.
pub async fn worktree_prune(
    check: bool,
    with_archived: bool,
    project_flag: Option<String>,
) -> Result<()> {
    let stream = try_connect(&paths::socket_path())
        .await
        .context("no nebula daemon is running")?;
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;
    write_frame(
        &mut conn.stream,
        &ClientRequest::PruneWorktrees {
            req_id: 1,
            project: project.id.clone(),
            delete: !check,
            with_archived,
        },
    )
    .await?;
    await_report(&mut conn, 1).await?;
    if check {
        println!("--check: nothing changed; rows marked ok are dropped without --check");
    }
    Ok(())
}

/// `nebula worktree sweep [--dry-run] [--grace-minutes N] [--project <name> | --all]`.
pub async fn worktree_sweep(
    dry_run: bool,
    grace_minutes: u64,
    project_flag: Option<String>,
    all: bool,
) -> Result<()> {
    let stream = try_connect(&paths::socket_path())
        .await
        .context("no nebula daemon is running")?;
    let mut conn = handshake(stream).await?;
    let project = match all {
        true => None,
        false => {
            let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
            let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;
            if project.host.is_some() {
                bail!("sweep runs on the host that owns the checkouts; use the remote project's own nebula");
            }
            Some(project.id)
        }
    };
    write_frame(
        &mut conn.stream,
        &ClientRequest::SweepWorktrees {
            req_id: 1,
            project,
            delete: !dry_run,
            grace_minutes,
        },
    )
    .await?;
    await_report(&mut conn, 1)
        .await
        .context("the daemon may predate `worktree sweep`; restart it with `nebula kill`")
}

/// `nebula worktree delete <name> [--force] [--project <name>]` — the
/// daemon's delete flow, so the checkout AND nebula's row go together
/// (raw `git worktree remove` leaves a ghost row in the Worktrees panel).
pub async fn worktree_delete(sel: String, force: bool, project_flag: Option<String>) -> Result<()> {
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;
    let of_project: Vec<&nebula_core::Worktree> = worktrees
        .iter()
        .filter(|w| w.project_id == project.id)
        .collect();
    // The same selectors `agent new --worktree` takes, minus
    // "root"/"primary" (the main checkout is never deletable).
    let worktree = resolve_worktree(&of_project, &sel, &project.name, false)?;
    if worktree.is_main {
        bail!("cannot delete the primary checkout — remove the project instead");
    }
    // Deleting the worktree kills every session on it — refuse to saw off
    // the branch the caller itself sits on.
    if let Ok(agent_id) = std::env::var("NEBULA_AGENT_ID") {
        if agents
            .iter()
            .any(|a| a.id.as_str() == agent_id && a.worktree_id == worktree.id)
        {
            bail!("that is this session's own worktree — a delete would kill this session");
        }
    }
    let req_id = 1u64;
    write_frame(
        &mut conn.stream,
        &ClientRequest::DeleteWorktree {
            req_id,
            id: worktree.id.clone(),
            force,
        },
    )
    .await?;
    let mut upserts = Vec::new();
    await_ack(&mut conn, req_id, &mut upserts).await?;
    println!(
        "{}",
        serde_json::json!({
            "project": project.name,
            "branch": worktree.branch,
            "deleted": true,
        })
    );
    Ok(())
}

/// Resolve one worktree row of a project by selector: a branch name, a
/// directory name, or (when `allow_primary`) "root"/"primary" for the main
/// checkout ("root" is the historical spelling, kept). A selector that
/// names one row by branch and a *different* row by directory is refused
/// rather than silently picking either — that happens after a branch
/// moves between checkouts (say `feature/x` now on the primary while
/// nebula's `feature-x` checkout sits detached), and a worker landing on
/// the wrong one is exactly the confusion the error prevents.
pub(crate) fn resolve_worktree<'a>(
    of_project: &[&'a nebula_core::Worktree],
    sel: &str,
    project_name: &str,
    allow_primary: bool,
) -> Result<&'a nebula_core::Worktree> {
    let by_branch = of_project.iter().copied().find(|w| w.branch == sel);
    let by_primary = (allow_primary && (sel == "root" || sel == "primary"))
        .then(|| of_project.iter().copied().find(|w| w.is_main))
        .flatten();
    let by_dir = of_project
        .iter()
        .copied()
        .find(|w| w.path.file_name().is_some_and(|n| n == sel));
    let mut hits: Vec<&nebula_core::Worktree> = Vec::new();
    for w in [by_branch, by_primary, by_dir].into_iter().flatten() {
        if !hits.iter().any(|h| h.id == w.id) {
            hits.push(w);
        }
    }
    match hits.as_slice() {
        [one] => Ok(one),
        [] => bail!(
            "no worktree \"{sel}\" in {project_name} (have: {})",
            of_project
                .iter()
                .map(|w| w.branch.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        many => bail!(
            "\"{sel}\" is ambiguous in {project_name}: {} — pass the directory name or the exact branch",
            many.iter()
                .map(|w| format!("{} at {}", w.branch, w.path.display()))
                .collect::<Vec<_>>()
                .join("; ")
        ),
    }
}

fn calling_session_ref(agents: &[nebula_core::Agent]) -> Option<nebula_core::SessionRef> {
    let own = std::env::var("NEBULA_AGENT_ID").ok()?;
    match own.strip_prefix("term:") {
        Some(id) if !id.is_empty() => Some(nebula_core::SessionRef::Terminal(
            nebula_core::TerminalId(id.to_owned()),
        )),
        Some(_) => None,
        None => agents
            .iter()
            .find(|a| a.id.as_str() == own)
            .map(|a| nebula_core::SessionRef::Agent(a.id.clone())),
    }
}

fn switch_first_hint(project: &nebula_core::Project, branch: &str) -> String {
    let selector = match &project.host {
        Some(host) => format!("{}@{host}", project.name),
        None => project.name.clone(),
    };
    format!(
        "run `nebula switch {} --project {} --stop-busy` first, then retry",
        nebula_core::remote::ssh_quote(branch),
        nebula_core::remote::ssh_quote(&selector)
    )
}

const RERUN_WITH_STOP_BUSY: &str = "rerun with --stop-busy to stop them and switch";

fn with_busy_hint(err: anyhow::Error, hint: &str) -> anyhow::Error {
    match err.to_string() {
        m if m.starts_with(nebula_core::BUSY_SESSIONS_REFUSAL) => anyhow::anyhow!("{m}; {hint}"),
        _ => err,
    }
}

/// `nebula worktree checkout <branch>` explicitly switches primary. Refused
/// while other live sessions run on primary unless `stop_busy` confirms
/// stopping them, while primary has uncommitted changes or an untracked file
/// the branch would overwrite, or while the branch has another checkout. A
/// local caller whose session sits on primary moves along with it.
pub async fn worktree_checkout(
    branch: String,
    project_flag: Option<String>,
    stop_busy: bool,
) -> Result<()> {
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents, terminals) =
        subscribe_snapshot_with_terminals(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;
    // The caller's own checkout is the one about to be removed: refuse
    // rather than saw off the branch this session sits on.
    if let Ok(agent_id) = std::env::var("NEBULA_AGENT_ID") {
        let own = agents.iter().find(|a| a.id.as_str() == agent_id);
        if let Some(w) = own.and_then(|a| worktrees.iter().find(|w| w.id == a.worktree_id)) {
            if !w.is_main && w.branch == branch {
                bail!("that is this session's own worktree — run this from the primary checkout");
            }
        }
    }
    let req_id = 1u64;
    write_frame(
        &mut conn.stream,
        &ClientRequest::CheckoutPrimary {
            req_id,
            project: project.id.clone(),
            branch: branch.clone(),
            mover: calling_session_ref(&agents).filter(|caller| {
                let home = match caller {
                    nebula_core::SessionRef::Agent(id) => {
                        agents.iter().find(|a| &a.id == id).map(|a| &a.worktree_id)
                    }
                    nebula_core::SessionRef::Terminal(id) => terminals
                        .iter()
                        .find(|t| &t.id == id)
                        .map(|t| &t.worktree_id),
                };
                worktrees
                    .iter()
                    .any(|w| Some(&w.id) == home && w.is_main && w.project_id == project.id)
                    && project.host.is_none()
            }),
            stop_busy,
        },
    )
    .await?;
    let mut upserts = Vec::new();
    await_ack(&mut conn, req_id, &mut upserts)
        .await
        .map_err(|e| with_busy_hint(e, RERUN_WITH_STOP_BUSY))?;
    let primary = worktrees
        .iter()
        .find(|w| w.project_id == project.id && w.is_main)
        .map(|w| w.path.display().to_string());
    println!(
        "{}",
        serde_json::json!({
            "project": project.name,
            "branch": branch,
            "path": primary,
            "checked_out": true,
        })
    );
    Ok(())
}

/// Resolve one agent of `project` by session name (the name shown in the
/// panels) or by the id `agent new` printed — the shared lookup behind
/// read/send/show/archive/delete/restart.
fn resolve_agent<'a>(
    agents: &'a [nebula_core::Agent],
    worktrees: &'a [nebula_core::Worktree],
    project: &nebula_core::Project,
    name: &str,
) -> Result<(&'a nebula_core::Agent, &'a nebula_core::Worktree)> {
    let in_project = |a: &nebula_core::Agent| {
        worktrees
            .iter()
            .find(|w| w.id == a.worktree_id)
            .filter(|w| w.project_id == project.id)
    };
    agents
        .iter()
        .find_map(|a| {
            if a.name != name && a.id.as_str() != name {
                return None;
            }
            in_project(a).map(|w| (a, w))
        })
        .with_context(|| {
            format!(
                "no agent named \"{name}\" in {} (have: {})",
                project.name,
                agents
                    .iter()
                    .filter(|a| in_project(a).is_some())
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

/// `nebula worktree list [--project <name>] [--all]`: one JSON array of the
/// project's worktrees (or every project's), each with its unarchived
/// sessions — the orchestration surface's map of who lives where.
pub async fn worktree_list(project_flag: Option<String>, all: bool) -> Result<()> {
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let scope = if all {
        None
    } else {
        Some(resolve_project(
            &projects,
            &worktrees,
            &agents,
            project_flag.as_deref(),
        )?)
    };
    let rows = worktree_rows(
        &projects,
        &worktrees,
        &agents,
        scope.as_ref().map(|p| &p.id),
    );
    println!("{}", serde_json::to_string(&rows)?);
    Ok(())
}

/// `nebula agent show <name>`: every field of one session as one JSON
/// object — `agent list`'s row plus model/effort/pinned/timestamps.
pub async fn agent_show(name: String, project_flag: Option<String>) -> Result<()> {
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;
    let (a, w) = resolve_agent(&agents, &worktrees, &project, &name)?;
    let mut row = serde_json::json!({
        "id": a.id.to_string(),
        "name": a.name,
        "kind": a.kind.as_str(),
        "status": a.status.as_str(),
        "status_changed_at": a.status_changed_at,
        "project": project.name,
        "worktree": w.branch,
        "path": w.path.display().to_string(),
        "model": a.model,
        "effort": a.effort,
        "archived": a.archived,
        "pinned": a.pinned,
        "writer": a.writer,
        "code_mode_off": a.code_mode_off,
        "spawned_by": a.spawned_by,
        "card": a.card_id,
        "role": a.role,
        "alive": a.alive,
        // Native CLI session id (claude/codex/cursor/pi) the daemon stored for
        // resume; read-only consumers (the web gateway) map it to native history.
        "session_id": a.session_id,
    });
    if let Some(minutes) = crate::heartbeat_status::silent_minutes().await.get(&a.id) {
        row["silent_minutes"] = (*minutes).into();
    }
    println!("{row}");
    Ok(())
}

/// `nebula agent history <name>`: the session's transcript on this machine as
/// one JSON page. Only the row comes from the daemon, so a session without a
/// PTY (archived, reaped) reads the same.
pub async fn agent_history(
    name: String,
    project_flag: Option<String>,
    after: Option<String>,
    limit: usize,
) -> Result<()> {
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;
    if let Some(host) = &project.host {
        bail!(
            "\"{}\" lives on {host}; its transcript is there: ssh {host} nebula agent history --project {} {name}",
            project.name,
            project.name
        );
    }
    let (a, w) = resolve_agent(&agents, &worktrees, &project, &name)?;
    let claimed = agents
        .iter()
        .filter(|o| o.id != a.id)
        .filter_map(|o| o.session_id.clone())
        .collect();
    let rivals: Vec<u64> = agents
        .iter()
        .filter(|o| o.id != a.id && o.kind == a.kind && o.worktree_id == a.worktree_id)
        .filter(|o| o.session_id.is_none())
        .filter_map(|o| crate::agent_history::ulid_ms(o.id.as_str()))
        .collect();
    let session = crate::agent_history::Session {
        kind: a.kind.as_str(),
        session_id: a.session_id.as_deref(),
        cwd: &w.path,
        created_ms: crate::agent_history::ulid_ms(a.id.as_str()),
        claimed: &claimed,
        rivals: &rivals,
    };
    let history = crate::agent_history::load(&crate::agent_history::Homes::from_env(), &session)
        .with_context(|| format!("history of \"{}\"", a.name))?;
    println!(
        "{}",
        crate::agent_history::page(&history, after.as_deref(), limit)?
    );
    Ok(())
}

/// `nebula agent read <name> [--lines N]`: the session's screen (and
/// scrollback tail) as plain text — rendered daemon-side at the live grid
/// size, so reading never attaches, resizes, or respawns anything. A
/// stopped session prints the screen the daemon saved when it stopped.
pub async fn agent_read(
    name: String,
    lines: Option<usize>,
    project_flag: Option<String>,
) -> Result<()> {
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;
    let (a, _) = resolve_agent(&agents, &worktrees, &project, &name)?;
    let req_id = 1u64;
    write_frame(
        &mut conn.stream,
        &ClientRequest::ReadSession {
            req_id,
            session: nebula_core::SessionRef::Agent(a.id.clone()),
            lines,
        },
    )
    .await?;
    loop {
        let event = tokio::time::timeout(
            Duration::from_secs(30),
            read_frame::<ServerEvent, _>(&mut conn.stream),
        )
        .await
        .context("timed out waiting for the session text")??;
        match event {
            Some(ServerEvent::SessionText {
                req_id: r, text, ..
            }) if r == req_id => {
                println!("{text}");
                return Ok(());
            }
            // A stopped session with no saved screen: point at the respawn.
            Some(ServerEvent::Error {
                req_id: Some(r), ..
            }) if r == req_id && !a.alive => bail!(
                "\"{name}\" holds no live PTY (status: {}) — `nebula agent restart {name}` respawns it",
                a.status.as_str()
            ),
            Some(ServerEvent::Error {
                req_id: Some(r),
                message,
            }) if r == req_id => bail!("{message}"),
            Some(_) => continue,
            None => bail!("daemon closed the connection before replying"),
        }
    }
}

/// The longest single-line text `agent send` types raw. A tty hands a
/// raw-mode reader at most 1,022 bytes per read on macOS, and Claude Code
/// keeps only the last read of an unbracketed burst, so anything that could
/// span two reads goes as a bracketed paste instead.
const RAW_SEND_MAX: usize = 1000;

/// How `agent send` sends `text`, or why it refuses. Text that must go as
/// a bracketed paste is refused unless `paste` asks for one: a Claude
/// worker reads a paste as quoted content, not as an instruction.
pub fn send_payload(text: &str, paste: bool) -> Result<SendText, String> {
    let message = if text.contains('\n') || text.len() > RAW_SEND_MAX {
        if !paste {
            return Err(format!(
                "refusing to send {} bytes{}: it would arrive as a paste, which a worker reads as quoted content, not as an instruction. Write the text to a file under the project's .scratch/ and send `Read <path> and act on it.` (`--file <path>` does that), or pass --paste to send it as a bracketed paste anyway",
                text.len(),
                if text.contains('\n') { " over several lines" } else { "" },
            ));
        }
        SendText::Pasted(text.to_owned())
    } else {
        SendText::Typed(text.to_owned())
    };
    message.validate()?;
    Ok(message)
}

/// An `agent send` the daemon did not report sent. `code` is the exit
/// code its kind maps to, so a caller can tell them apart: 3 unconfirmed,
/// 4 input busy, 5 nothing pending, 6 the session moved on, 1 failed.
#[derive(Debug)]
pub struct NotSent {
    /// The process exit code for this outcome: 3 unconfirmed, 4 input busy,
    /// 5 nothing pending, 6 the session moved on, 1 failed.
    pub code: i32,
    message: String,
}

impl std::fmt::Display for NotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NotSent {}

fn not_sent(name: &str, message: String) -> NotSent {
    let kind = message.split(':').next().unwrap_or_default();
    let (code, hint) = match kind {
        "unconfirmed" => (
            3,
            format!(
                "\n\"{name}\" may still hold the message in its input. Check with `nebula agent read {name}`; \
                 `nebula agent send --resubmit` with the same text presses Enter on it only while the input shows it unchanged"
            ),
        ),
        "input busy" => (
            4,
            format!("\nCheck the input with `nebula agent read {name}`; nothing was sent"),
        ),
        "nothing pending" => (5, String::new()),
        _ => (1, String::new()),
    };
    NotSent {
        code,
        message: format!("{message}{hint}"),
    }
}

/// The one-line pointer `agent send --file` sends instead of the file's text.
/// For a `remote` project the path names a file on that host, so it is sent
/// as given and must be absolute; this machine's filesystem says nothing
/// about it.
pub fn file_pointer(path: &Path, remote: bool) -> Result<String, String> {
    if remote {
        if !path.is_absolute() {
            return Err(format!(
                "--file {}: a remote project needs the file's absolute path on its host. Sync .scratch/ with `nebula sync` or write the file on the host, then pass that absolute path",
                path.display()
            ));
        }
        return Ok(format!("Read {} and act on it.", path.display()));
    }
    let absolute =
        std::fs::canonicalize(path).map_err(|e| format!("--file {}: {e}", path.display()))?;
    if !absolute.is_file() {
        return Err(format!("--file {}: not a regular file", path.display()));
    }
    Ok(format!("Read {} and act on it.", absolute.display()))
}

/// `nebula agent send <name> <text…>`: type a follow-up prompt into a
/// running worker's CLI and submit it — the steering half of delegation
/// (`--prompt` only covers the first task). `text` is the message as
/// [`send_payload`] built it; a refusal or an unconfirmed send comes back
/// as [`NotSent`]. With `expected_status_at` nothing is typed unless the
/// session still waits on the question stamped so; the stamp is read here,
/// just before the request, not under the daemon's lock as an approval's is.
pub async fn agent_send(
    name: String,
    text: SendText,
    resubmit: bool,
    expected_status_at: Option<i64>,
    project_flag: Option<String>,
) -> Result<()> {
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;
    let (a, w) = resolve_agent(&agents, &worktrees, &project, &name)?;
    if !a.alive {
        bail!(
            "\"{name}\" holds no live PTY (status: {}) — `nebula agent restart {name}` respawns it",
            a.status.as_str()
        );
    }
    if expected_status_at.is_some_and(|at| {
        a.status != nebula_core::AgentStatus::NeedsFeedback || a.status_changed_at != at
    }) {
        return Err(NotSent {
            code: 6,
            message: format!(
                "\"{name}\" no longer waits on that question (status: {}); nothing was sent",
                a.status.as_str()
            ),
        }
        .into());
    }
    // "sent" is printed only once the agent's CLI took the message.
    write_frame(
        &mut conn.stream,
        &ClientRequest::SubmitLine {
            req_id: 1,
            id: a.id.clone(),
            project: project.id.clone(),
            text: text.clone(),
            resubmit,
        },
    )
    .await?;
    if let Err(e) = await_ack(&mut conn, 1, &mut Vec::new()).await {
        if e.downcast_ref::<ReplyLost>().is_some() {
            return Err(e);
        }
        return Err(not_sent(&name, format!("{e:#}")).into());
    }
    println!(
        "{}",
        serde_json::json!({
            "name": a.name,
            "worktree": w.branch,
            "sent": text.text(),
        })
    );
    Ok(())
}

/// Some(key) writes one key to the session with this id or, failing that, this
/// name; None deletes the session with this id, never one found by name.
pub async fn agent_action_id(
    target: String,
    key: Option<String>,
    project_flag: Option<String>,
) -> Result<()> {
    let stream = try_connect(&paths::socket_path())
        .await
        .context("no nebula daemon is running")?;
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;
    let open: Vec<_> = agents
        .iter()
        .filter(|a| {
            !a.archived
                && worktrees
                    .iter()
                    .any(|w| w.id == a.worktree_id && w.project_id == project.id)
        })
        .collect();
    let mut matches: Vec<_> = open.iter().filter(|a| a.id.as_str() == target).collect();
    if matches.is_empty() && key.is_some() {
        matches = open.iter().filter(|a| a.name == target).collect();
    }
    let agent = match matches[..] {
        [agent] => agent,
        [] => bail!("Session no longer available in this project"),
        _ => bail!(
            "{} sessions are named \"{target}\" in {}; pass one of their ids: {}",
            matches.len(),
            project.name,
            matches
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let req_id = 1;
    let request = if let Some(key) = key {
        if !agent.alive {
            bail!("Session has no live PTY");
        }
        let data: &[u8] = match key.as_str() {
            "Up" => b"\x1b[A",
            "Down" => b"\x1b[B",
            "Right" => b"\x1b[C",
            "Left" => b"\x1b[D",
            "Enter" => b"\r",
            "Escape" => b"\x1b",
            "Tab" => b"\t",
            _ => bail!("Unsupported terminal key"),
        };
        ClientRequest::InputAcknowledged {
            req_id,
            id: agent.id.clone(),
            project: project.id.clone(),
            data: data.to_vec(),
        }
    } else {
        if std::env::var("NEBULA_AGENT_ID").is_ok_and(|own| own == target) {
            bail!("Cannot delete this session itself");
        }
        ClientRequest::DeleteAgentScoped {
            req_id,
            id: agent.id.clone(),
            project: project.id.clone(),
        }
    };
    write_frame(&mut conn.stream, &request).await?;
    await_ack(&mut conn, req_id, &mut Vec::new()).await?;
    println!("{}", serde_json::json!({"ok": true}));
    Ok(())
}

/// The lifecycle verbs `nebula agent archive|unarchive|delete|restart`
/// share one resolve-then-RPC shape; this enum picks the request.
pub enum AgentCtl {
    /// Kill the PTY, keep the row (archived).
    Archive,
    /// Bring an archived row back (PTY respawns on next attach).
    Unarchive,
    /// Kill the PTY and remove the row entirely.
    Delete,
    /// Respawn the CLI, resuming its stored session when one exists.
    Restart,
}

pub async fn agent_ctl(op: AgentCtl, name: String, project_flag: Option<String>) -> Result<()> {
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;
    let (a, w) = resolve_agent(&agents, &worktrees, &project, &name)?;
    // Archive/delete/restart all kill the PTY — refuse to saw off the
    // session the caller itself runs in (same guard as worktree delete).
    if std::env::var("NEBULA_AGENT_ID").is_ok_and(|id| id == a.id.as_str()) {
        bail!("that is this session itself — it cannot archive/delete/restart its own PTY");
    }
    let req_id = 1u64;
    let (request, verb) = match op {
        AgentCtl::Archive => (
            ClientRequest::ArchiveAgent {
                req_id,
                id: a.id.clone(),
            },
            "archived",
        ),
        AgentCtl::Unarchive => (
            ClientRequest::UnarchiveAgent {
                req_id,
                id: a.id.clone(),
            },
            "unarchived",
        ),
        AgentCtl::Delete => (
            ClientRequest::DeleteAgent {
                req_id,
                id: a.id.clone(),
            },
            "deleted",
        ),
        AgentCtl::Restart => (
            ClientRequest::RestartAgent {
                req_id,
                id: a.id.clone(),
            },
            "restarted",
        ),
    };
    write_frame(&mut conn.stream, &request).await?;
    await_ack(&mut conn, req_id, &mut Vec::new()).await?;
    println!(
        "{}",
        serde_json::json!({
            "name": a.name,
            "worktree": w.branch,
            "result": verb,
        })
    );
    Ok(())
}

/// `nebula agent new` flags, bundled — the CLI surface mirrors the TUI's
/// new-session picker.
pub struct NewAgentOpts {
    pub worktree: Option<String>,
    pub project: Option<String>,
    pub kind: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub name: Option<String>,
    pub prompt: Option<String>,
    /// `--writer` / `--force-writer`: what the spawn claims of the checkout's
    /// writer slot; the owning daemon refuses an `Exclusive` claim while a
    /// live writer holds it.
    pub writer: nebula_core::WriterClaim,
    /// `--writer-wait`: how long a refused `Exclusive` claim keeps retrying
    /// until the owning daemon accepts it.
    pub writer_wait: Duration,
    /// `--no-code-mode`: claude spawns get `CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=0`.
    pub code_mode_off: bool,
    /// `--card REF`: the board card the session works on, checked on the
    /// board before anything spawns.
    pub card: Option<String>,
    /// `--no-card`: the session joins no card, not even its spawner's.
    pub no_card: bool,
    pub role: Option<nebula_core::board::Role>,
    /// The spawning session when `todo run` crossed an ssh hop to get here;
    /// otherwise NEBULA_AGENT_ID on this host.
    pub parent: Option<nebula_core::board::SessionAt>,
    /// `--dispatch ID`: the `todo run` dispatch this spawn fulfils; the
    /// owning daemon answers a repeat with the session it already started.
    pub dispatch: Option<nebula_core::DispatchId>,
    /// A caller-chosen id for replaying this spawn within its project.
    pub client_request_id: Option<String>,
}

/// Session name when the caller passed no `--name`: derived from the
/// delegated task's prompt so the row is findable by search (`/`, ⌘K)
/// from the moment it appears — auto-title stays pending, so the worker
/// may still refine it. Fallback: the first free `agent-N` not in
/// `taken`.
fn default_agent_name(prompt: Option<&str>, taken: &[String]) -> String {
    if let Some(title) = prompt.and_then(crate::branch_name::title_from_prompt) {
        return title;
    }
    let mut n = 1;
    loop {
        let candidate = format!("agent-{n}");
        if !taken.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// `nebula agent new`: spawn a session on the given worktree.
pub async fn agent_new(opts: NewAgentOpts) -> Result<()> {
    println!("{}", spawn_agent(opts).await?);
    Ok(())
}

/// Spawns as `agent new` does and returns the JSON it prints.
pub async fn spawn_agent(opts: NewAgentOpts) -> Result<serde_json::Value> {
    let kind = nebula_core::AgentKind::parse(&opts.kind).with_context(|| {
        format!(
            "unknown agent kind {:?} (claude|codex|cursor|pi|antigravity)",
            opts.kind
        )
    })?;
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, opts.project.as_deref())?;
    if let Some(key) = &opts.client_request_id {
        write_frame(
            &mut conn.stream,
            &ClientRequest::FindClientRequest {
                req_id: 1,
                project: project.id.clone(),
                client_request_id: key.clone(),
            },
        )
        .await?;
        let reply = match await_ack(&mut conn, 1, &mut Vec::new()).await {
            Err(err) if err.downcast_ref::<ReplyLost>() == Some(&CLOSED) => {
                bail!("the daemon may predate --client-request-id; restart it after upgrading");
            }
            reply => reply?,
        };
        if let Some(nebula_core::EntityId::Agent(id)) = reply {
            return spawn_receipt(&mut conn, id.to_string()).await;
        }
    }
    if let Some(dispatch) = &opts.dispatch {
        let executor = project
            .host
            .clone()
            .unwrap_or_else(nebula_core::host::hostname);
        crate::board_cli::check_executor(&mut conn, dispatch, &executor).await?;
    }
    let caller = (env_agent_id().is_some() || opts.card.is_some())
        .then(|| crate::board_cli::Caller::resolve(&projects, &worktrees, &agents))
        .transpose()?;
    let card = match (opts.card.as_deref(), opts.no_card) {
        (Some(text), _) => Some(crate::board_cli::check_card(&mut conn, text).await?),
        (None, true) => None,
        (None, false) => match caller.and_then(|spawner| spawner.card) {
            Some(card) => crate::board_cli::inherited_card(&mut conn, card).await?,
            None => None,
        },
    };
    if let Some(host) = &project.host {
        let cache = paths::log_dir().join("skills-check");
        if let Some(warning) =
            crate::remote_cli::skills_warning(host, &cache, crate::remote_cli::check_skills)
        {
            eprintln!("{warning}");
        }
    }
    let of_project: Vec<&nebula_core::Worktree> = worktrees
        .iter()
        .filter(|w| w.project_id == project.id)
        .collect();
    let (target, expected_branch) = match opts.worktree.as_deref() {
        Some(sel) => match resolve_worktree(&of_project, sel, &project.name, true) {
            Ok(w) => (
                w.clone(),
                (sel != "primary" && sel != "root" && sel == w.branch).then(|| sel.to_owned()),
            ),
            Err(error) => {
                // An explicit checkout selector keeps its meaning, including ambiguity.
                if sel == "root"
                    || sel == "primary"
                    || of_project
                        .iter()
                        .any(|w| w.branch == sel || w.path.file_name().is_some_and(|n| n == sel))
                {
                    return Err(error);
                }
                // A missing selector is branch intent: the owning daemon must
                // use guarded primary resolution, never provision a worktree.
                write_frame(
                    &mut conn.stream,
                    &ClientRequest::ResolveBranchCheckout {
                        req_id: 2,
                        project: project.id.clone(),
                        branch: sel.to_owned(),
                    },
                )
                .await?;
                let mut upserts = Vec::new();
                let created = await_ack(&mut conn, 2, &mut upserts)
                    .await
                    .map_err(|e| with_busy_hint(e, &switch_first_hint(&project, sel)))?;
                let Some(nebula_core::EntityId::Worktree(id)) = created else {
                    bail!("host did not resolve a branch checkout");
                };
                let (_, current, _) = subscribe_snapshot(&mut conn).await?;
                let target = current
                    .into_iter()
                    .find(|w| w.id == id && w.project_id == project.id)
                    .context("host did not report the resolved checkout")?;
                // Keep the original branch intent even if a later snapshot shows
                // a concurrent primary switch. The host must reject that race.
                (target, Some(sel.to_owned()))
            }
        },
        None => bail!("pass --worktree <branch>"),
    };
    let auto_title = opts.name.is_none();
    let name = opts.name.unwrap_or_else(|| {
        let taken: Vec<String> = agents
            .iter()
            .filter(|a| a.worktree_id == target.id)
            .map(|a| a.name.clone())
            .collect();
        default_agent_name(opts.prompt.as_deref(), &taken)
    });
    if opts.writer == nebula_core::WriterClaim::Forced
        && !agents
            .iter()
            .any(|a| a.worktree_id == target.id && nebula_core::holds_writer(a, a.alive))
    {
        eprintln!(
            "warning: --force-writer: no live writer on {}; it is only for a second writer the user approved",
            target.branch
        );
    }
    // The owning daemon stays the judge of the writer mark: a refused claim
    // is retried until it is accepted or --writer-wait runs out, so the
    // protocol, the remote path and older daemons are unchanged.
    let parent = opts.parent.clone().or_else(|| {
        env_agent_id().map(|id| nebula_core::board::SessionAt {
            host: nebula_core::host::hostname(),
            id: AgentId(id),
        })
    });
    if let Some(line) = crate::quota::before_spawn(kind, project.host.as_deref()).await {
        eprintln!("{line}");
    }
    let wait_until = tokio::time::Instant::now() + opts.writer_wait;
    let mut req_id = 10u64;
    let mut announced = false;
    let created = loop {
        req_id += 1;
        write_frame(
            &mut conn.stream,
            &ClientRequest::CreateAgent {
                req_id,
                worktree: target.id.clone(),
                expected_branch: expected_branch.clone(),
                name: name.clone(),
                kind,
                model: opts.model.clone(),
                effort: opts.effort.clone(),
                auto_title,
                prompt: opts.prompt.clone(),
                writer: opts.writer,
                spawned_by: parent.as_ref().map(|p| p.id.clone()),
                code_mode_off: opts.code_mode_off,
                card: card.clone(),
                role: opts.role,
                dispatch: opts.dispatch.clone(),
                spawned_by_host: parent.as_ref().map(|p| p.host.clone()),
                client_request_id: opts.client_request_id.clone(),
            },
        )
        .await?;
        let mut upserts = Vec::new();
        match await_ack(&mut conn, req_id, &mut upserts).await {
            Err(why)
                if nebula_core::board::Refusal::of(&why.to_string())
                    == Some(nebula_core::board::Refusal::WriterHeld)
                    && tokio::time::Instant::now() < wait_until =>
            {
                if !announced {
                    announced = true;
                    let held = why.to_string();
                    eprintln!(
                        "{}; waiting up to {}s for it to exit or be archived (--writer-wait)",
                        held.split(';').next().unwrap_or(&held),
                        opts.writer_wait.as_secs()
                    );
                }
                tokio::time::sleep_until(
                    wait_until.min(tokio::time::Instant::now() + Duration::from_secs(1)),
                )
                .await;
            }
            done => break done?,
        }
    };
    let id = match created {
        Some(nebula_core::EntityId::Agent(id)) => id.to_string(),
        _ => String::new(),
    };
    if opts.dispatch.is_some() || opts.client_request_id.is_some() {
        return spawn_receipt(&mut conn, id).await;
    }
    Ok(serde_json::json!({
        "id": id,
        "name": name,
        "kind": opts.kind,
        "project": project.name,
        "worktree": target.branch,
        "card": card,
        "role": opts.role,
    }))
}

async fn spawn_receipt(conn: &mut Connection, id: String) -> Result<serde_json::Value> {
    let (projects, worktrees, agents) = subscribe_snapshot(conn).await?;
    let unlisted = || format!("the daemon answered with session {id} but does not list it");
    let agent = agents
        .into_iter()
        .find(|a| a.id.as_str() == id)
        .with_context(unlisted)?;
    let worktree = worktrees
        .iter()
        .find(|w| w.id == agent.worktree_id)
        .with_context(unlisted)?;
    let project = projects
        .iter()
        .find(|p| p.id == worktree.project_id)
        .with_context(unlisted)?;
    Ok(serde_json::json!({
        "id": id,
        "name": agent.name,
        "kind": agent.kind.as_str(),
        "project": project.name,
        "worktree": worktree.branch,
        "card": agent.card_id,
        "role": agent.role,
    }))
}

/// `nebula agent list [--project <name>] [--all] [--worktree <branch>]`:
/// one JSON array of the project's sessions (or every project's, with
/// --all), status included — the delegating session's view of its workers.
/// --worktree narrows to one checkout, by branch or directory name.
pub async fn agent_list(
    project_flag: Option<String>,
    all: bool,
    active: bool,
    worktree_flag: Option<String>,
) -> Result<()> {
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let scope = if all {
        None
    } else {
        Some(resolve_project(
            &projects,
            &worktrees,
            &agents,
            project_flag.as_deref(),
        )?)
    };
    let silent = crate::heartbeat_status::silent_minutes().await;
    let rows: Vec<_> = listed_agents(
        &projects,
        &worktrees,
        &agents,
        scope.as_ref().map(|p| &p.id),
    )
    .filter(|(a, worktree, _)| {
        // Same selectors `agent new --worktree` takes.
        !(active && a.archived)
            && worktree_flag.as_deref().is_none_or(|sel| {
                worktree.branch == sel
                    || ((sel == "root" || sel == "primary") && worktree.is_main)
                    || worktree.path.file_name().is_some_and(|n| n == sel)
            })
    })
    .map(|(a, worktree, project)| AgentRow {
        silent_minutes: silent.get(&a.id).copied(),
        ..agent_row(a, worktree, project)
    })
    .collect();
    println!("{}", serde_json::to_string(&rows)?);
    Ok(())
}

/// Every agent with its checkout and project, `scope` naming the one
/// project to keep.
fn listed_agents<'a>(
    projects: &'a [nebula_core::Project],
    worktrees: &'a [nebula_core::Worktree],
    agents: &'a [nebula_core::Agent],
    scope: Option<&'a ProjectId>,
) -> impl Iterator<
    Item = (
        &'a nebula_core::Agent,
        &'a nebula_core::Worktree,
        &'a nebula_core::Project,
    ),
> {
    let by_id: HashMap<_, _> = worktrees.iter().map(|w| (&w.id, w)).collect();
    agents.iter().filter_map(move |a| {
        let worktree = *by_id.get(&a.worktree_id)?;
        let project = projects.iter().find(|p| p.id == worktree.project_id)?;
        scope
            .is_none_or(|scope| &project.id == scope)
            .then_some((a, worktree, project))
    })
}

fn worktree_rows<'a>(
    projects: &'a [nebula_core::Project],
    worktrees: &'a [nebula_core::Worktree],
    agents: &'a [nebula_core::Agent],
    scope: Option<&ProjectId>,
) -> Vec<WorktreeRow<'a>> {
    let mut sessions: HashMap<_, Vec<_>> = HashMap::new();
    for a in agents {
        sessions.entry(&a.worktree_id).or_default().push(a);
    }
    worktrees
        .iter()
        .filter(|w| scope.is_none_or(|scope| &w.project_id == scope))
        .filter_map(|w| {
            let project = projects.iter().find(|p| p.id == w.project_id)?;
            let here = sessions.get(&w.id).into_iter().flatten().copied();
            Some(worktree_row(w, project, here))
        })
        .collect()
}

/// `agent list`'s row. Fields are alphabetical, the order the output has.
#[derive(serde::Serialize)]
struct AgentRow<'a> {
    alive: bool,
    archived: bool,
    code_mode_off: bool,
    host: Option<&'a str>,
    id: &'a AgentId,
    kind: &'a str,
    name: &'a str,
    path: Cow<'a, str>,
    project: &'a str,
    session_id: Option<&'a str>,
    /// Present only while the session works without visible activity.
    #[serde(skip_serializing_if = "Option::is_none")]
    silent_minutes: Option<u64>,
    spawned_by: Option<&'a AgentId>,
    status: &'a str,
    status_changed_at: i64,
    worktree: &'a str,
    writer: bool,
}

fn agent_row<'a>(
    a: &'a nebula_core::Agent,
    worktree: &'a nebula_core::Worktree,
    project: &'a nebula_core::Project,
) -> AgentRow<'a> {
    AgentRow {
        alive: a.alive,
        archived: a.archived,
        code_mode_off: a.code_mode_off,
        host: project.host.as_deref(),
        id: &a.id,
        kind: a.kind.as_str(),
        name: &a.name,
        path: worktree.path.to_string_lossy(),
        project: &project.name,
        session_id: a.session_id.as_deref(),
        silent_minutes: None,
        spawned_by: a.spawned_by.as_ref(),
        status: a.status.as_str(),
        status_changed_at: a.status_changed_at,
        worktree: &worktree.branch,
        writer: a.writer,
    }
}

/// `worktree list`'s row, alphabetical like [`AgentRow`].
#[derive(serde::Serialize)]
struct WorktreeRow<'a> {
    branch: &'a str,
    created_from: Option<&'a str>,
    host: Option<&'a str>,
    id: &'a WorktreeId,
    is_main: bool,
    path: Cow<'a, str>,
    pinned: bool,
    project: &'a str,
    sessions: Vec<WorktreeSession<'a>>,
}

#[derive(serde::Serialize)]
struct WorktreeSession<'a> {
    alive: bool,
    kind: &'a str,
    name: &'a str,
    status: &'a str,
}

fn worktree_row<'a>(
    w: &'a nebula_core::Worktree,
    project: &'a nebula_core::Project,
    agents: impl IntoIterator<Item = &'a nebula_core::Agent>,
) -> WorktreeRow<'a> {
    WorktreeRow {
        branch: &w.branch,
        created_from: w.created_from.as_deref(),
        host: project.host.as_deref(),
        id: &w.id,
        is_main: w.is_main,
        path: w.path.to_string_lossy(),
        pinned: w.pinned,
        project: &project.name,
        sessions: agents
            .into_iter()
            .filter(|a| a.worktree_id == w.id && !a.archived)
            .map(|a| WorktreeSession {
                alive: a.alive,
                kind: a.kind.as_str(),
                name: &a.name,
                status: a.status.as_str(),
            })
            .collect(),
    }
}

/// The first line of `nebula events`, alphabetical like its rows.
#[derive(serde::Serialize)]
struct Snapshot<'a> {
    agents: Vec<AgentRow<'a>>,
    r#type: &'static str,
    version: &'a str,
    worktrees: Vec<WorktreeRow<'a>>,
}

pub(crate) struct Watch {
    projects: Vec<nebula_core::Project>,
    worktrees: Vec<nebula_core::Worktree>,
    agents: Vec<nebula_core::Agent>,
    scope: Option<nebula_core::ProjectId>,
    active: bool,
}

impl Watch {
    fn project_in_scope(&self, id: &nebula_core::ProjectId) -> Option<&nebula_core::Project> {
        if self.scope.as_ref().is_some_and(|scope| scope != id) {
            return None;
        }
        self.projects.iter().find(|p| &p.id == id)
    }

    fn agent_row<'a>(&'a self, a: &'a nebula_core::Agent) -> Option<AgentRow<'a>> {
        if self.active && a.archived {
            return None;
        }
        let worktree = self.worktrees.iter().find(|w| w.id == a.worktree_id)?;
        let project = self.project_in_scope(&worktree.project_id)?;
        Some(agent_row(a, worktree, project))
    }

    fn worktree_row<'a>(&'a self, w: &'a nebula_core::Worktree) -> Option<WorktreeRow<'a>> {
        let project = self.project_in_scope(&w.project_id)?;
        Some(worktree_row(w, project, &self.agents))
    }

    fn agent_shown(&self, id: &AgentId) -> bool {
        self.agents
            .iter()
            .find(|a| &a.id == id)
            .and_then(|a| self.agent_row(a))
            .is_some()
    }

    fn worktree_shown(&self, id: &nebula_core::WorktreeId) -> bool {
        self.worktrees
            .iter()
            .find(|w| &w.id == id)
            .and_then(|w| self.worktree_row(w))
            .is_some()
    }

    fn snapshot<'a>(&'a self, version: &'a str) -> Snapshot<'a> {
        let (projects, worktrees, agents) = (&self.projects, &self.worktrees, &self.agents);
        let scope = self.scope.as_ref();
        Snapshot {
            agents: listed_agents(projects, worktrees, agents, scope)
                .filter(|(a, ..)| !(self.active && a.archived))
                .map(|(a, worktree, project)| agent_row(a, worktree, project))
                .collect(),
            r#type: "snapshot",
            version,
            worktrees: worktree_rows(projects, worktrees, agents, scope),
        }
    }

    pub(crate) fn apply(&mut self, event: ServerEvent) -> Vec<serde_json::Value> {
        use nebula_core::{Entity, EntityId};
        match event {
            ServerEvent::EntityUpserted {
                entity: Entity::Agent(agent),
            } => {
                let was_shown = self.agent_shown(&agent.id);
                let line = self
                    .agent_row(&agent)
                    .map(|row| serde_json::json!({"type": "agent", "agent": row}));
                let id = agent.id.to_string();
                match self.agents.iter_mut().find(|a| a.id == agent.id) {
                    Some(old) => *old = agent,
                    None => self.agents.push(agent),
                }
                match line {
                    Some(line) => vec![line],
                    None if was_shown => vec![removed_line(id)],
                    None => vec![],
                }
            }
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(worktree),
            } => {
                let line = self
                    .worktree_row(&worktree)
                    .map(|row| serde_json::json!({"type": "worktree", "worktree": row}));
                match self.worktrees.iter_mut().find(|w| w.id == worktree.id) {
                    Some(old) => *old = worktree,
                    None => self.worktrees.push(worktree),
                }
                line.into_iter().collect()
            }
            ServerEvent::EntityUpserted {
                entity: Entity::Project(project),
            } => {
                match self.projects.iter_mut().find(|p| p.id == project.id) {
                    Some(old) => *old = project,
                    None => self.projects.push(project),
                }
                vec![]
            }
            ServerEvent::StatusChanged {
                agent,
                status,
                changed_at,
            } => {
                let Some(a) = self.agents.iter_mut().find(|a| a.id == agent) else {
                    return vec![];
                };
                a.status = status;
                a.status_changed_at = changed_at;
                self.agent_shown(&agent)
                    .then(|| {
                        serde_json::json!({
                            "type": "status",
                            "id": agent.to_string(),
                            "status": status.as_str(),
                            "changed_at": changed_at,
                        })
                    })
                    .into_iter()
                    .collect()
            }
            ServerEvent::EntityRemoved {
                id: EntityId::Agent(id),
            } => self.remove_agents(|a| a.id == id),
            ServerEvent::EntityRemoved {
                id: EntityId::Worktree(id),
            } => self.remove_worktrees(|w| w.id == id),
            ServerEvent::EntityRemoved {
                id: EntityId::Project(id),
            } => {
                let lines = self.remove_worktrees(|w| w.project_id == id);
                self.projects.retain(|p| p.id != id);
                lines
            }
            _ => vec![],
        }
    }

    // The daemon announces only the removed parent; its children go with it.
    fn remove_worktrees(
        &mut self,
        gone: impl Fn(&nebula_core::Worktree) -> bool,
    ) -> Vec<serde_json::Value> {
        let ids: Vec<_> = self
            .worktrees
            .iter()
            .filter(|w| gone(w))
            .map(|w| w.id.clone())
            .collect();
        let mut lines = self.remove_agents(|a| ids.contains(&a.worktree_id));
        lines.extend(
            ids.iter()
                .filter(|id| self.worktree_shown(id))
                .map(|id| removed_line(id.0.clone())),
        );
        self.worktrees.retain(|w| !ids.contains(&w.id));
        lines
    }

    fn remove_agents(
        &mut self,
        gone: impl Fn(&nebula_core::Agent) -> bool,
    ) -> Vec<serde_json::Value> {
        let lines = self
            .agents
            .iter()
            .filter(|a| gone(a) && self.agent_row(a).is_some())
            .map(|a| removed_line(a.id.to_string()))
            .collect();
        self.agents.retain(|a| !gone(a));
        lines
    }
}

fn removed_line(id: String) -> serde_json::Value {
    serde_json::json!({"type": "removed", "id": id})
}

/// `nebula events [--follow] --json [--active] [--project <name>|--all]`:
/// contract C1 of the fleet-infra spec. A snapshot line; with `follow`, then
/// one JSON line per delta in scope and a ping every 15 s. Exits 0 when stdin
/// closes or stdout's reader goes away, with an error when the daemon link
/// drops.
pub async fn events(
    project_flag: Option<String>,
    all: bool,
    active: bool,
    follow: bool,
    version: String,
) -> Result<()> {
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, worktrees, agents) = subscribe_snapshot(&mut conn).await?;
    let scope = if all {
        None
    } else {
        Some(resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?.id)
    };
    let watch = Watch {
        projects,
        worktrees,
        agents,
        scope,
        active,
    };
    if !print_line(&watch.snapshot(&version))? || !follow {
        return Ok(());
    }
    let (stdin_tx, stdin_closed) = tokio::sync::oneshot::channel::<()>();
    // A plain thread: a blocking stdin read would hold up tokio's shutdown.
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let _ = stdin_tx.send(());
    });
    stream_deltas(conn, watch, stdin_closed, print_line).await
}

async fn stream_deltas(
    conn: Connection,
    mut watch: Watch,
    mut stdin_closed: tokio::sync::oneshot::Receiver<()>,
    mut emit: impl FnMut(&serde_json::Value) -> Result<bool>,
) -> Result<()> {
    let IpcChannels {
        tx: _requests,
        rx: mut events,
    } = split_connection(conn);
    let period = Duration::from_secs(15);
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    loop {
        let lines = tokio::select! {
            event = events.recv() => match event {
                Some(event) => watch.apply(event),
                None => bail!("the nebula daemon closed the connection"),
            },
            _ = ping.tick() => vec![serde_json::json!({"type": "ping", "at": crate::app::now_ms()})],
            _ = &mut stdin_closed => return Ok(()),
        };
        for line in &lines {
            if !emit(line)? {
                return Ok(());
            }
        }
    }
}

fn print_line(line: &impl serde::Serialize) -> Result<bool> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let mut line = serde_json::to_vec(line)?;
    line.push(b'\n');
    match out.write_all(&line).and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// A worker has settled once it is out of the busy states: `fresh` (spawned,
/// first turn not started) and `running` both mean "still working" from the
/// delegator's seat; everything else (finished, needs_feedback,
/// terminated, disconnected) is something to act on.
fn agent_settled(status: nebula_core::AgentStatus) -> bool {
    !matches!(
        status,
        nebula_core::AgentStatus::Fresh | nebula_core::AgentStatus::Running
    )
}

/// Why `agent wait` stopped short of its timeout.
pub enum WaitEnd {
    Settled,
    /// A message was submitted to the waiting session itself.
    Message,
}

/// `nebula agent wait [<name>...] [--any] [--timeout <secs>] [--project <name>]`:
/// block until the named workers settle (with --any, until the first one
/// does) — or, with no names, until every unarchived worker of the target
/// project has. Also returns once a message is sent to the calling session.
/// Prints the settled targets as JSON (same shape as `agent list`); errors
/// out past --timeout. Composes the existing Subscribe stream (snapshot +
/// StatusChanged / EntityUpserted deltas) and the inbox file the session's
/// daemon appends to, so no protocol bump — works against a running daemon
/// (one older than the inbox just never ends a wait early).
pub async fn agent_wait(
    names: Vec<String>,
    any: bool,
    timeout_secs: u64,
    project_flag: Option<String>,
) -> Result<WaitEnd> {
    let self_id = std::env::var("NEBULA_AGENT_ID")
        .ok()
        .filter(|v| !v.is_empty());
    // Measured before any await: a message submitted while this wait is
    // still connecting is newer than the baseline and ends it. Anything
    // older reached the session before it called `agent wait`.
    let inbox = self_id.as_deref().map(paths::inbox_path);
    let inbox_len = |inbox: &Option<std::path::PathBuf>| {
        inbox
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| m.len())
    };
    let inbox_start = inbox_len(&inbox);
    let sock = paths::socket_path();
    let Ok(stream) = try_connect(&sock).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    let (projects, mut worktrees, mut agents) = subscribe_snapshot(&mut conn).await?;
    let project = resolve_project(&projects, &worktrees, &agents, project_flag.as_deref())?;

    let in_project = |a: &nebula_core::Agent, worktrees: &[nebula_core::Worktree]| {
        worktrees
            .iter()
            .any(|w| w.id == a.worktree_id && w.project_id == project.id)
    };
    // Which agents to wait on: the named ones, or every unarchived worker of
    // the project (the caller's own session excluded).
    let targets: Vec<nebula_core::AgentId> = if names.is_empty() {
        agents
            .iter()
            .filter(|a| {
                in_project(a, &worktrees)
                    && !a.archived
                    && self_id.as_deref() != Some(a.id.as_str())
            })
            .map(|a| a.id.clone())
            .collect()
    } else {
        names
            .iter()
            .map(|name| {
                agents
                    .iter()
                    .find(|a| {
                        (a.name == *name || a.id.as_str() == name) && in_project(a, &worktrees)
                    })
                    .map(|a| a.id.clone())
                    .with_context(|| {
                        format!(
                            "no agent named \"{name}\" in {} (have: {})",
                            project.name,
                            agents
                                .iter()
                                .filter(|a| in_project(a, &worktrees))
                                .map(|a| a.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })
            })
            .collect::<Result<_>>()?
    };

    // Keep the subscription's view of the world current until every target
    // settles (a removed row counts as settled — there is nothing left to
    // wait for). StatusChanged is the signal that matters; upserts keep
    // names/worktrees fresh for the final JSON.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let pending = |agents: &[nebula_core::Agent]| -> Vec<String> {
        targets
            .iter()
            .filter_map(|id| agents.iter().find(|a| &a.id == id))
            .filter(|a| !agent_settled(a.status))
            .map(|a| a.name.clone())
            .collect()
    };
    let done = |agents: &[nebula_core::Agent]| {
        let pending = pending(agents).len();
        pending == 0 || (any && pending < targets.len())
    };
    // Frames come off a reader task so the inbox check below can interrupt
    // the wait without cancelling a half-read frame.
    let (frame_tx, mut frames) = tokio::sync::mpsc::unbounded_channel();
    let mut stream = conn.stream;
    tokio::spawn(async move {
        loop {
            let frame = read_frame::<ServerEvent, _>(&mut stream).await;
            let last = !matches!(frame, Ok(Some(_)));
            if frame_tx.send(frame).is_err() || last {
                break;
            }
        }
    });
    let mut inbox_tick = tokio::time::interval(Duration::from_millis(500));
    let end = loop {
        if done(&agents) {
            break WaitEnd::Settled;
        }
        if inbox_len(&inbox) > inbox_start {
            break WaitEnd::Message;
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "timed out after {timeout_secs}s waiting for: {}",
                pending(&agents).join(", ")
            );
        }
        let event = tokio::select! {
            frame = frames.recv() => frame.context("daemon connection reader stopped")??,
            _ = inbox_tick.tick() => continue,
            _ = tokio::time::sleep_until(deadline) => continue,
        };
        match event {
            Some(ServerEvent::StatusChanged { agent, status, .. }) => {
                if let Some(a) = agents.iter_mut().find(|a| a.id == agent) {
                    a.status = status;
                }
            }
            Some(ServerEvent::EntityUpserted { entity }) => match entity {
                nebula_core::Entity::Agent(a) => {
                    match agents.iter_mut().find(|old| old.id == a.id) {
                        Some(old) => *old = a,
                        None => agents.push(a),
                    }
                }
                nebula_core::Entity::Worktree(w) => {
                    match worktrees.iter_mut().find(|old| old.id == w.id) {
                        Some(old) => *old = w,
                        None => worktrees.push(w),
                    }
                }
                _ => {}
            },
            Some(ServerEvent::EntityRemoved {
                id: nebula_core::EntityId::Agent(id),
            }) => agents.retain(|a| a.id != id),
            Some(_) => {}
            None => bail!("daemon closed the connection while waiting"),
        }
    };

    let rows: Vec<serde_json::Value> = targets
        .iter()
        .filter_map(|id| {
            let a = agents
                .iter()
                .find(|a| &a.id == id && agent_settled(a.status))?;
            let worktree = worktrees.iter().find(|w| w.id == a.worktree_id)?;
            Some(serde_json::json!({
                "id": a.id.to_string(),
                "name": a.name,
                "kind": a.kind.as_str(),
                "status": a.status.as_str(),
                "project": project.name,
                "worktree": worktree.branch,
                "path": worktree.path.display().to_string(),
                "archived": a.archived,
                "writer": a.writer,
                "code_mode_off": a.code_mode_off,
                "spawned_by": a.spawned_by,
                "session_id": a.session_id,
            }))
        })
        .collect();
    println!("{}", serde_json::Value::Array(rows));
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_first_hint_names_the_resolved_project_and_host() {
        let project = |name: &str, host: Option<&str>| nebula_core::Project {
            workspace_id: Default::default(),
            id: nebula_core::ProjectId("p".into()),
            name: name.into(),
            repo_path: "/srv/app".into(),
            sort_order: 0,
            divider_after: false,
            divider_before: false,
            divider_label: None,
            divider_before_label: None,
            host: host.map(str::to_owned),
        };
        assert_eq!(
            switch_first_hint(&project("nebula", Some("findl")), "feature"),
            "run `nebula switch 'feature' --project 'nebula@findl' --stop-busy` first, then retry"
        );
        assert_eq!(
            switch_first_hint(&project("my app", None), "it's"),
            "run `nebula switch 'it'\\''s' --project 'my app' --stop-busy` first, then retry"
        );
    }

    /// Delegating with `--prompt` and no `--name` gets a session named
    /// after the task, not `agent-N` — the name is what the user searches
    /// by.
    #[test]
    fn unnamed_prompted_agents_are_named_after_the_task() {
        assert_eq!(
            default_agent_name(
                Some("please fix the login redirect flow"),
                &["agent-1".into(), "agent-2".into(), "agent-3".into()]
            ),
            "Fix Login Redirect Flow"
        );
    }

    /// Numbered fallbacks take the first FREE slot among the taken names —
    /// a deleted agent-2 is reused, an existing agent-3 is never
    /// duplicated.
    #[test]
    fn no_prompt_or_empty_prompt_falls_back_to_numbered_names() {
        assert_eq!(default_agent_name(None, &["agent-1".into()]), "agent-2");
        assert_eq!(default_agent_name(Some("the…"), &[]), "agent-1");
        assert_eq!(
            default_agent_name(None, &["agent-1".into(), "agent-3".into()]),
            "agent-2"
        );
    }

    #[test]
    fn a_send_goes_raw_up_to_1000_bytes_on_one_line() {
        let line = "x".repeat(1000);
        assert_eq!(send_payload(&line, false), Ok(SendText::Typed(line)));
    }

    #[test]
    fn a_send_past_1000_bytes_or_with_a_newline_is_refused_and_names_the_pointer() {
        for text in ["x".repeat(1001), "two\nlines".to_string()] {
            let why = send_payload(&text, false).unwrap_err();
            assert!(
                why.contains(".scratch/") && why.contains("Read <path> and act on it."),
                "{why}"
            );
        }
    }

    #[test]
    fn paste_sends_long_or_multi_line_text_as_one_bracketed_paste() {
        let long = "x".repeat(1001);
        assert_eq!(
            send_payload(&long, true).map(|m| m.bytes()),
            Ok(format!("\x1b[200~{long}\x1b[201~").into_bytes())
        );
        assert_eq!(
            send_payload("two\nlines", true).map(|m| m.bytes()),
            Ok(b"\x1b[200~two\nlines\x1b[201~".to_vec())
        );
    }

    #[test]
    fn send_file_to_a_remote_project_points_at_the_hosts_absolute_path_as_given() {
        let remote = project_flag_host(Some("nebula@findl")).is_some();
        assert_eq!(
            file_pointer(
                Path::new("/home/nebula/nowhere-on-this-laptop/msg.md"),
                remote
            ),
            Ok("Read /home/nebula/nowhere-on-this-laptop/msg.md and act on it.".to_string())
        );
    }

    #[test]
    fn send_file_to_a_remote_project_refuses_a_relative_path_and_names_the_fix() {
        let remote = project_flag_host(Some("nebula@findl")).is_some();
        let why = file_pointer(Path::new(".scratch/msg.md"), remote).unwrap_err();
        assert!(
            why.contains("nebula sync") && why.contains("absolute path"),
            "{why}"
        );
    }

    #[test]
    fn send_file_to_a_local_project_checks_and_canonicalizes_the_file_here() {
        for flag in [None, Some("nebula"), Some("@findl"), Some("nebula@")] {
            assert_eq!(project_flag_host(flag), None, "{flag:?}");
        }
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert_eq!(
            file_pointer(&manifest, false),
            Ok(format!(
                "Read {} and act on it.",
                manifest.canonicalize().unwrap().display()
            ))
        );
        assert!(file_pointer(
            Path::new("/home/nebula/nowhere-on-this-laptop/msg.md"),
            false
        )
        .is_err());
        assert!(file_pointer(Path::new(env!("CARGO_MANIFEST_DIR")), false).is_err());
    }

    fn watch_project(id: &str, name: &str) -> nebula_core::Project {
        nebula_core::Project {
            workspace_id: Default::default(),
            id: nebula_core::ProjectId(id.into()),
            name: name.into(),
            repo_path: format!("/srv/{name}").into(),
            sort_order: 0,
            divider_after: false,
            divider_before: false,
            divider_label: None,
            divider_before_label: None,
            host: None,
        }
    }

    fn watch_worktree(id: &str, project: &str) -> nebula_core::Worktree {
        nebula_core::Worktree {
            id: nebula_core::WorktreeId(id.into()),
            project_id: nebula_core::ProjectId(project.into()),
            path: format!("/srv/{id}").into(),
            branch: format!("branch-{id}"),
            is_main: false,
            created_from: None,
            pinned: false,
            for_branch: false,
            sort_order: 0,
        }
    }

    fn watch_agent(id: &str, worktree: &str, archived: bool) -> nebula_core::Agent {
        nebula_core::Agent {
            id: AgentId(id.into()),
            worktree_id: nebula_core::WorktreeId(worktree.into()),
            name: format!("agent {id}"),
            status: nebula_core::AgentStatus::Finished,
            archived,
            archived_at: 0,
            pinned: false,
            status_changed_at: 0,
            kind: Default::default(),
            model: None,
            effort: None,
            session_id: None,
            sort_order: 0,
            alive: !archived,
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

    fn watch(scope: Option<&str>, active: bool) -> Watch {
        Watch {
            projects: vec![watch_project("p1", "app"), watch_project("p2", "ops")],
            worktrees: vec![watch_worktree("w1", "p1"), watch_worktree("w2", "p2")],
            agents: vec![
                watch_agent("a1", "w1", false),
                watch_agent("a2", "w1", true),
                watch_agent("a3", "w2", false),
            ],
            scope: scope.map(|s| nebula_core::ProjectId(s.into())),
            active,
        }
    }

    fn ids(rows: &serde_json::Value) -> Vec<&str> {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn the_watch_snapshot_carries_the_version_and_list_rows_in_scope() {
        let all = serde_json::json!(watch(None, false).snapshot("nebula 9.9.9 (abc)"));
        assert_eq!(all["type"], "snapshot");
        assert_eq!(all["version"], "nebula 9.9.9 (abc)");
        assert_eq!(ids(&all["agents"]), ["a1", "a2", "a3"]);
        assert_eq!(ids(&all["worktrees"]), ["w1", "w2"]);
        assert_eq!(all["agents"][0]["project"], "app");
        assert_eq!(all["agents"][0]["worktree"], "branch-w1");
        assert_eq!(all["worktrees"][0]["sessions"][0]["name"], "agent a1");

        let app = serde_json::json!(watch(Some("p1"), false).snapshot("v"));
        assert_eq!(ids(&app["agents"]), ["a1", "a2"]);
        assert_eq!(ids(&app["worktrees"]), ["w1"]);
    }

    #[test]
    fn an_active_watch_leaves_archived_agents_out_of_the_snapshot() {
        let snap = serde_json::json!(watch(None, true).snapshot("v"));
        assert_eq!(ids(&snap["agents"]), ["a1", "a3"]);
    }

    #[test]
    fn a_status_change_becomes_a_status_line() {
        let mut w = watch(None, false);
        let line = w.apply(ServerEvent::StatusChanged {
            agent: AgentId("a1".into()),
            status: nebula_core::AgentStatus::Running,
            changed_at: 1234,
        });
        assert_eq!(
            line,
            vec![
                serde_json::json!({"type": "status", "id": "a1", "status": "running", "changed_at": 1234})
            ]
        );
        let snap = serde_json::json!(w.snapshot("v"));
        assert_eq!(snap["agents"][0]["status"], "running");
        assert_eq!(snap["agents"][0]["status_changed_at"], 1234);
    }

    #[test]
    fn events_outside_the_scope_print_nothing() {
        let mut w = watch(Some("p1"), false);
        assert!(w
            .apply(ServerEvent::StatusChanged {
                agent: AgentId("a3".into()),
                status: nebula_core::AgentStatus::Running,
                changed_at: 1,
            })
            .is_empty());
        let mut renamed = watch_agent("a3", "w2", false);
        renamed.name = "elsewhere".into();
        assert!(w
            .apply(ServerEvent::EntityUpserted {
                entity: nebula_core::Entity::Agent(renamed)
            })
            .is_empty());
    }

    #[test]
    fn an_agent_upsert_prints_its_list_row() {
        let mut w = watch(None, false);
        let mut renamed = watch_agent("a1", "w1", false);
        renamed.name = "renamed".into();
        let line = w
            .apply(ServerEvent::EntityUpserted {
                entity: nebula_core::Entity::Agent(renamed),
            })
            .remove(0);
        assert_eq!(line["type"], "agent");
        assert_eq!(line["agent"]["id"], "a1");
        assert_eq!(line["agent"]["name"], "renamed");
        assert_eq!(line["agent"]["project"], "app");
    }

    #[test]
    fn a_worktree_upsert_prints_its_list_row() {
        let mut w = watch(None, false);
        let line = w
            .apply(ServerEvent::EntityUpserted {
                entity: nebula_core::Entity::Worktree(watch_worktree("w3", "p2")),
            })
            .remove(0);
        assert_eq!(line["type"], "worktree");
        assert_eq!(line["worktree"]["id"], "w3");
        assert_eq!(line["worktree"]["project"], "ops");
    }

    #[test]
    fn archiving_under_active_removes_the_agent_and_plain_watch_prints_the_row() {
        let archived = || nebula_core::Entity::Agent(watch_agent("a1", "w1", true));
        let mut plain = watch(None, false);
        let line = plain
            .apply(ServerEvent::EntityUpserted { entity: archived() })
            .remove(0);
        assert_eq!(line["agent"]["archived"], true);

        let mut active = watch(None, true);
        assert_eq!(
            active.apply(ServerEvent::EntityUpserted { entity: archived() }),
            vec![serde_json::json!({"type": "removed", "id": "a1"})]
        );
        assert!(active
            .apply(ServerEvent::EntityUpserted { entity: archived() })
            .is_empty());
        assert!(active
            .apply(ServerEvent::StatusChanged {
                agent: AgentId("a1".into()),
                status: nebula_core::AgentStatus::Running,
                changed_at: 1,
            })
            .is_empty());
    }

    #[test]
    fn a_removed_entity_prints_a_removed_line_once() {
        let mut w = watch(None, false);
        let removed = || ServerEvent::EntityRemoved {
            id: nebula_core::EntityId::Agent(AgentId("a3".into())),
        };
        assert_eq!(
            w.apply(removed()),
            vec![serde_json::json!({"type": "removed", "id": "a3"})]
        );
        assert!(w.apply(removed()).is_empty());
        assert_eq!(
            w.apply(ServerEvent::EntityRemoved {
                id: nebula_core::EntityId::Worktree(nebula_core::WorktreeId("w2".into())),
            }),
            vec![serde_json::json!({"type": "removed", "id": "w2"})]
        );
    }

    #[test]
    fn removing_a_worktree_or_project_removes_its_shown_sessions_too() {
        let removed = |id: &str| serde_json::json!({"type": "removed", "id": id});
        let mut active = watch(None, true);
        assert_eq!(
            active.apply(ServerEvent::EntityRemoved {
                id: nebula_core::EntityId::Worktree(nebula_core::WorktreeId("w1".into())),
            }),
            vec![removed("a1"), removed("w1")]
        );

        let mut plain = watch(None, false);
        assert_eq!(
            plain.apply(ServerEvent::EntityRemoved {
                id: nebula_core::EntityId::Project(nebula_core::ProjectId("p2".into())),
            }),
            vec![removed("a3"), removed("w2")]
        );
        let snap = serde_json::json!(plain.snapshot("v"));
        assert_eq!(ids(&snap["agents"]), ["a1", "a2"]);
        assert_eq!(ids(&snap["worktrees"]), ["w1"]);
    }

    #[tokio::test]
    async fn an_event_sent_with_the_handshake_reply_survives_the_split() {
        use tokio::io::AsyncWriteExt;
        let (client, mut daemon) = tokio::net::UnixStream::pair().unwrap();
        let event = ServerEvent::StatusChanged {
            agent: AgentId("a1".into()),
            status: nebula_core::AgentStatus::Finished,
            changed_at: 7,
        };
        let hello = ServerEvent::HelloOk {
            protocol_version: PROTOCOL_VERSION,
            daemon_pid: 42,
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &hello).await.unwrap();
        write_frame(&mut bytes, &event).await.unwrap();
        daemon.write_all(&bytes).await.unwrap();
        let conn = handshake(client).await.unwrap();
        assert_eq!(conn.daemon_pid, 42);
        let mut channels = split_connection(conn);
        let got = tokio::time::timeout(Duration::from_secs(5), channels.rx.recv()).await;
        assert!(
            matches!(&got, Ok(Some(ServerEvent::StatusChanged { agent, .. })) if agent.as_str() == "a1"),
            "{got:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_frame_split_across_a_ping_still_arrives_whole() {
        use tokio::io::AsyncWriteExt;
        let (client, mut daemon) = tokio::net::UnixStream::pair().unwrap();
        let (_stdin_open, stdin_closed) = tokio::sync::oneshot::channel();
        let (tx, mut lines) = tokio::sync::mpsc::unbounded_channel();
        let conn = Connection {
            stream: BufReader::new(client),
            daemon_pid: 0,
        };
        tokio::spawn(stream_deltas(
            conn,
            watch(None, false),
            stdin_closed,
            move |line| Ok(tx.send(line.clone()).is_ok()),
        ));
        let mut frame = Vec::new();
        write_frame(
            &mut frame,
            &ServerEvent::StatusChanged {
                agent: AgentId("a1".into()),
                status: nebula_core::AgentStatus::Running,
                changed_at: 7,
            },
        )
        .await
        .unwrap();
        let (head, tail) = frame.split_at(6);
        daemon.write_all(head).await.unwrap();
        assert_eq!(lines.recv().await.unwrap()["type"], "ping");
        daemon.write_all(tail).await.unwrap();
        let line = tokio::time::timeout(Duration::from_secs(5), lines.recv())
            .await
            .expect("the split frame never came out")
            .expect("follow ended on the split frame");
        assert_eq!(line["type"], "status");
        assert_eq!(line["changed_at"], 7);
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_gives_up_on_a_refresh_that_never_ends() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("sock");
        let spawn = || panic!("started a daemon beside the refresh's");
        let opened = open_or(&sock, Duration::from_secs(3), || true, spawn);
        let error = tokio::time::timeout(crate::refresh::GAP * 2, opened)
            .await
            .expect("still waiting for the refresh")
            .unwrap_err();
        assert!(error.to_string().contains("refresh"), "{error:#}");
    }

    #[tokio::test]
    async fn a_daemon_of_an_older_protocol_still_lists_its_sessions() {
        const OLDER: u32 = PROTOCOL_VERSION - 1;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                while let Ok(Some(request)) = read_frame::<ClientRequest, _>(&mut client).await {
                    let reply = match request {
                        ClientRequest::Hello {
                            protocol_version: OLDER,
                        } => ServerEvent::HelloOk {
                            protocol_version: OLDER,
                            daemon_pid: 7,
                        },
                        ClientRequest::Hello { .. } => ServerEvent::Incompatible {
                            daemon_protocol_version: OLDER,
                        },
                        _ => ServerEvent::Snapshot {
                            workspaces: vec![],
                            active_workspace: Default::default(),
                            projects: vec![],
                            worktrees: vec![],
                            agents: vec![],
                            terminals: vec![nebula_core::TerminalTab {
                                id: nebula_core::TerminalId("t".into()),
                                worktree_id: WorktreeId("w".into()),
                                name: "tab".into(),
                                sort_order: 0,
                                alive: true,
                                busy: false,
                                status: None,
                                status_changed_at: 0,
                                branch: None,
                                program_msg: None,
                            }],
                            pr_seen: vec![],
                            ui_state: None,
                        },
                    };
                    write_frame(&mut client, &reply).await.unwrap();
                }
            }
        });
        let (_, _, _, terminals) = snapshot_of_any_version(&sock).await.unwrap();
        assert_eq!(terminals[0].name, "tab");
    }

    #[test]
    fn spawn_daemon_strips_osc7577_token() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("env.txt");
        let script = dir.path().join("fake-nebula");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf 'TOK:%s:END' \"${{OSC7577_TOKEN:-}}\" > '{}'\n",
                out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut child = {
            let _guard = crate::test_env::EnvGuard::set("OSC7577_TOKEN", "leak");
            daemon_command(&script).spawn().unwrap()
        };
        let status = child.wait().unwrap();
        assert!(status.success(), "fake-nebula exited with {status}");
        let contents = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            contents, "TOK::END",
            "OSC7577_TOKEN leaked into spawned daemon"
        );
    }
}
