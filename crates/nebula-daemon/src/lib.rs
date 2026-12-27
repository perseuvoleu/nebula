#![allow(
    clippy::disallowed_methods,
    reason = "clippy.toml bans sleeps and wall clock in integration tests only; product code waits and times by design"
)]

#[cfg(test)]
nebula_core::isolate_test_git_env!();

mod artifacts;
pub mod board;
pub mod board_link;
pub mod board_report;
mod checkout_lock;
mod collect;
pub mod config;
pub mod git;
pub mod heartbeat;
mod heartbeat_actions;
pub mod hooks;
pub mod lifecycle;
mod link_retry;
pub mod metrics;
mod net_probe;
pub mod pty;
mod rag_copy;
mod refresh;
pub mod registry;
pub mod relay;
pub mod repetition;
pub mod resume;
pub mod secrets;
pub mod server;
pub mod status;
pub mod stops;
pub mod store;
mod wake;

use anyhow::{bail, Context, Result};
use nebula_core::paths;

const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// A duration in milliseconds that tests shorten through the environment.
fn env_ms(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Entry point for the daemon process (already detached by the launcher,
/// or running with --foreground).
pub fn run_daemon() -> Result<()> {
    std::env::remove_var("OSC7577_TOKEN");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let served = runtime.block_on(serve());
    runtime.shutdown_timeout(SHUTDOWN_GRACE);
    served
}

async fn serve() -> Result<()> {
    let Some(mut lock) = lifecycle::PidfileLock::try_acquire()? else {
        bail!("another nebula daemon is already running");
    };
    // Record which build this daemon runs so installers can tell an
    // up-to-date daemon from a stale one (`nebula _stale-daemon-note`).
    lock.write_buildstamp();
    lifecycle::raise_fd_limit();

    let sock = paths::socket_path();
    lifecycle::unlink_stale_socket(&sock);
    let listener = tokio::net::UnixListener::bind(&sock)
        .with_context(|| format!("bind {}", sock.display()))?;
    tracing::info!(pid = std::process::id(), socket = %sock.display(), "nebula daemon listening");

    let store = std::sync::Arc::new(store::Store::open(&paths::db_path())?);
    // Agents persisted as live had their PTYs die with the previous daemon.
    match registry::sweep_orphans(&store) {
        Ok(0) => {}
        Ok(count) => tracing::info!(count, "boot sweep: marked orphaned agents disconnected"),
        Err(e) => tracing::warn!(error = %e, "boot sweep failed"),
    }
    // Hand-run-CLI statuses on shell tabs died with their PTYs too.
    if let Err(e) = store.sweep_terminal_statuses() {
        tracing::warn!(error = %e, "terminal status sweep failed");
    }

    // Hook receiver: loopback HTTP endpoint the claude hook one-liners hit.
    // It shares the store to answer UserPromptSubmit hooks with the
    // auto-title instruction while a session is still untitled.
    let (hook_env, mut hook_rx) = hooks::start_hook_server(store.clone()).await?;
    tracing::info!(port = hook_env.port, "hook receiver listening");

    let daemon = registry::Daemon::new(store, hook_env);
    daemon.load_resume_records();
    daemon.ensure_relays();
    refresh::boot(&daemon).await;
    let rag_copy = rag_copy::start(daemon.store.clone(), daemon.shutdown.clone());
    board_report::spawn(daemon.clone());
    let heartbeat = heartbeat::start(daemon.clone());
    wake::start(daemon.clone());

    // Drain hook events into the status machines; a payload that reports a
    // cwd inside another worktree of the same project re-homes the agent row.
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            while let Some(hooks::HookDelivery {
                agent_id,
                event,
                session_id,
                cwd,
                transcript_path,
            }) = hook_rx.recv().await
            {
                if let Some(path) = &transcript_path {
                    daemon.record_transcript_path(&agent_id, path);
                }
                let captures_session = event.captures_session();
                daemon.apply_hook_event(&agent_id, event, session_id.clone());
                if let Some(cwd) = &cwd {
                    daemon.reparent_agent_by_cwd(
                        &agent_id,
                        cwd,
                        session_id.as_deref(),
                        captures_session,
                    );
                }
            }
        });
    }

    // Learn which agent CLIs are installed before anyone asks, so a create
    // that has to refuse ("codex was not found on your PATH") answers at once
    // instead of stalling on a login-shell probe.
    {
        let daemon = daemon.clone();
        tokio::spawn(async move { daemon.warm_cli_probes().await });
    }

    // Deferred-finish recheck (held Stops drain to finished after grace).
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let period = env_ms("NEBULA_STATUS_TICK_MS", 30_000).max(50);
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(period));
            loop {
                tokio::select! {
                    _ = daemon.shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        daemon.tick_status_machines();
                        daemon.poll_repetitions();
                        daemon.reap_prewarmed();
                        daemon.auto_archive_stale();
                    }
                }
            }
        });
    }

    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(registry::MENU_POLL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = daemon.shutdown.cancelled() => break,
                    _ = interval.tick() => daemon.poll_menus(std::time::Instant::now()),
                }
            }
        });
    }

    if std::env::var("NEBULA_AUTO_SWEEP_WORKTREES").as_deref() != Ok("0") {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let period = env_ms("NEBULA_AUTO_SWEEP_MS", 15 * 60_000).max(50);
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(period));
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = daemon.shutdown.cancelled() => break,
                    _ = interval.tick() => daemon.auto_sweep_worktrees().await,
                }
            }
        });
    }

    // Idle-session reaper: kill PTYs no client is attached to once they
    // age past `session_idle_timeout` (bounds what prewarmed and
    // walked-away-from sessions cost). Its own loop so tests can speed the
    // sweep up without touching the status-machine cadence.
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let period = env_ms("NEBULA_IDLE_REAP_MS", 15_000).max(50);
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(period));
            loop {
                tokio::select! {
                    _ = daemon.shutdown.cancelled() => break,
                    _ = interval.tick() => daemon.reap_idle_sessions(),
                }
            }
        });
    }

    // Worktrees created, removed, or re-checked-out outside nebula (an agent
    // running `git worktree add`, a manual `git checkout` on the root) should
    // show up without a restart. A cheap mtime probe over the git files those
    // operations touch gates the full `git worktree list` reconcile; the
    // first tick also runs one boot-time sync per project.
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let period = env_ms("NEBULA_WORKTREE_SYNC_MS", 2_000).max(50);
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(period));
            let mut seen: std::collections::HashMap<
                nebula_core::ProjectId,
                Option<std::time::SystemTime>,
            > = std::collections::HashMap::new();
            loop {
                tokio::select! {
                    _ = daemon.shutdown.cancelled() => break,
                    _ = interval.tick() => {}
                }
                // Shell tabs follow their shell's cwd across checkouts —
                // every tick, since the kernel read costs nothing and the
                // shell reports no event of its own.
                daemon.sync_terminal_cwds();
                daemon.sweep_resume_owners();
                let Ok(projects) = daemon.store.projects() else {
                    continue;
                };
                seen.retain(|id, _| projects.iter().any(|p| &p.id == id));
                for project in projects {
                    // A remote anchor's checkouts are the host daemon's to
                    // sync; the relay mirrors them.
                    if project.host.is_some() {
                        continue;
                    }
                    let stamp = worktree_probe_stamp(&project.repo_path);
                    if seen.get(&project.id) == Some(&stamp) {
                        continue;
                    }
                    // The stamp is only recorded on success, so a failed
                    // sync (repo briefly locked, git missing) retries.
                    match daemon.sync_project_worktrees(&project).await {
                        Ok(()) => {
                            seen.insert(project.id.clone(), stamp);
                        }
                        Err(e) => {
                            tracing::warn!(
                                project = %project.name, error = %e, "worktree sync failed"
                            );
                            // A deleted checkout stays gone, so a retry every
                            // tick only forks git and grows the log. Its
                            // return changes the stamp, which syncs again.
                            if !project.repo_path.exists() {
                                seen.insert(project.id.clone(), stamp);
                            }
                        }
                    }
                }
            }
        });
    }

    // SIGTERM/SIGINT → clean shutdown.
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("install SIGTERM handler");
            let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .expect("install SIGINT handler");
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
            tracing::info!("signal received; shutting down");
            daemon.shutdown.cancel();
        });
    }

    server::accept_loop(daemon.clone(), listener).await;

    // Cleanup: kill PTYs, remove the socket. (Status persistence joins in
    // phase 4/5 when the store exists.)
    daemon.kill_all();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), rag_copy).await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), heartbeat).await;
    let _ = std::fs::remove_file(&sock);
    tracing::info!("daemon exited cleanly");
    Ok(())
}

/// Latest mtime across the git files a worktree change touches: the
/// `.git/worktrees` registry (add/remove/prune), each linked checkout's
/// `HEAD` (branch switch inside it), and the root `.git/HEAD` (branch
/// switch on the main checkout). Any of these moving forward means the
/// stored rows may be stale.
fn worktree_probe_stamp(repo_path: &std::path::Path) -> Option<std::time::SystemTime> {
    let git_dir = repo_path.join(".git");
    let mtime = |p: std::path::PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let mut stamps: Vec<std::time::SystemTime> = Vec::new();
    stamps.extend(mtime(git_dir.join("HEAD")));
    stamps.extend(mtime(git_dir.join("worktrees")));
    if let Ok(dir) = std::fs::read_dir(git_dir.join("worktrees")) {
        for entry in dir.flatten() {
            stamps.extend(mtime(entry.path().join("HEAD")));
        }
    }
    stamps.into_iter().max()
}

#[cfg(test)]
pub(crate) mod test_env {
    use std::ffi::OsString;
    use std::sync::{Mutex, MutexGuard};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) struct EnvGuard {
        key: &'static str,
        prev: Option<OsString>,
        _lock: MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        pub(crate) fn set(key: &'static str, val: &str) -> Self {
            let lock = lock();
            let prev = std::env::var_os(key);
            std::env::set_var(key, val);
            Self {
                key,
                prev,
                _lock: lock,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}
