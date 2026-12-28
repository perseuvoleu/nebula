//! End-to-end daemon tests over the real IPC surface: entity CRUD, PTY
//! attach/detach with scrollback replay, git worktree ops, and persistence
//! across a daemon restart.

mod common;

use common::{git, nebula_cmd};
use nebula_core::codec::{read_frame, write_frame};
use nebula_core::{
    AgentKind, ClientRequest, Entity, EntityId, ServerEvent, SessionRef, WriterClaim,
    PROTOCOL_VERSION,
};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::UnixStream;

nebula_core::isolate_test_git_env!();

struct TestEnv {
    tmp: tempfile::TempDir,
    runtime_dir: PathBuf,
}

/// A test daemon that is killed when dropped, so a test that panics before
/// its Shutdown cannot leave the daemon (and the fds it inherited) behind.
struct DaemonChild(std::process::Child);

impl std::ops::Deref for DaemonChild {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for DaemonChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for DaemonChild {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

impl TestEnv {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let runtime_dir = tmp.path().join("rt");
        Self { tmp, runtime_dir }
    }

    fn sock(&self) -> PathBuf {
        self.runtime_dir.join("daemon.sock")
    }

    fn daemon_log(&self) -> PathBuf {
        self.tmp.path().join("daemon.log")
    }

    fn spawn_daemon(&self) -> DaemonChild {
        self.spawn_daemon_with_agent_cmd("/bin/sh") // no real claude in tests
    }

    fn spawn_daemon_with_agent_cmd(&self, agent_cmd: &str) -> DaemonChild {
        self.spawn_daemon_with(agent_cmd, &[])
    }

    fn spawn_daemon_with(&self, agent_cmd: &str, envs: &[(&str, &str)]) -> DaemonChild {
        let mut cmd = nebula_cmd();
        cmd.args(["daemon", "--foreground"])
            .env("NEBULA_RUNTIME_DIR", &self.runtime_dir)
            .env("NEBULA_DATA_DIR", self.tmp.path().join("data"))
            .env("SHELL", "/bin/sh")
            .env("NEBULA_AGENT_CMD", agent_cmd)
            .env("NEBULA_WORKTREE_SYNC_MS", "100") // fast external-worktree pickup
            .stdout(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(self.daemon_log())
                    .unwrap(),
            )
            .stderr(std::process::Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        DaemonChild(cmd.spawn().unwrap())
    }

    /// Daemon with no `NEBULA_AGENT_CMD` override, so agent spawns take the
    /// real login-shell path, and `$SHELL` set to `shell`. Lets a test decide
    /// what the daemon can find on PATH.
    fn spawn_daemon_with_shell(&self, shell: &Path) -> DaemonChild {
        let mut cmd = nebula_cmd();
        cmd.args(["daemon", "--foreground"])
            .env("NEBULA_RUNTIME_DIR", &self.runtime_dir)
            .env("NEBULA_DATA_DIR", self.tmp.path().join("data"))
            .env("SHELL", shell)
            .env("CLAUDE_CONFIG_DIR", self.tmp.path().join("claude"))
            .env("CODEX_HOME", self.tmp.path().join("codex"))
            .env_remove("NEBULA_AGENT_CMD")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        DaemonChild(cmd.spawn().unwrap())
    }

    /// A `$SHELL` that answers `-l -i -c` but sees no agent CLI on PATH.
    fn blind_shell(&self) -> PathBuf {
        let path = self.tmp.path().join("blind-shell.sh");
        std::fs::write(
            &path,
            "#!/bin/sh\nPATH=/usr/bin:/bin\nexport PATH\nexec /bin/sh -c \"$4\"\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Write the daemon's `config.json` (read from `NEBULA_DATA_DIR`)
    /// before boot.
    fn write_config(&self, json: &str) {
        let data = self.tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("config.json"), json).unwrap();
    }

    /// A committed git repo to act as the project.
    fn make_repo(&self) -> PathBuf {
        let repo = self.tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?} failed");
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@nebula.dev"]);
        git(&["config", "user.name", "nebula-test"]);
        std::fs::write(repo.join("README.md"), "# test\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);
        repo
    }
}

fn commit_file(repo: &Path, path: &str, contents: &str) {
    std::fs::write(repo.join(path), contents).unwrap();
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    assert!(git(&["add", path]), "git add {path} failed");
    assert!(
        git(&["commit", "-m", "add test fixture"]),
        "git commit failed"
    );
}

async fn connect(sock: &Path) -> UnixStream {
    poll_until(Duration::from_secs(5), async || {
        UnixStream::connect(sock).await.ok()
    })
    .await
    .expect("daemon socket never appeared")
}

/// Polls `probe` every 50ms until it yields a value; `None` once `timeout` passes.
#[expect(
    clippy::disallowed_methods,
    reason = "the one async poll loop: every async wait in this file goes through it"
)]
async fn poll_until<T>(timeout: Duration, mut probe: impl AsyncFnMut() -> Option<T>) -> Option<T> {
    tokio::time::timeout(timeout, async {
        loop {
            if let Some(value) = probe().await {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .ok()
}

async fn handshake(stream: &mut UnixStream) {
    write_frame(
        stream,
        &ClientRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .await
    .unwrap();
    match read_frame::<ServerEvent, _>(stream).await.unwrap() {
        Some(ServerEvent::HelloOk { .. }) => {}
        other => panic!("bad handshake reply: {other:?}"),
    }
}

/// Collect events until `pred` says done (returns all seen events).
async fn read_events_until(
    stream: &mut UnixStream,
    timeout: Duration,
    mut pred: impl FnMut(&[ServerEvent]) -> bool,
) -> Vec<ServerEvent> {
    let mut seen = Vec::new();
    let ok = tokio::time::timeout(timeout, async {
        loop {
            match read_frame::<ServerEvent, _>(stream).await.unwrap() {
                Some(ev) => {
                    seen.push(ev);
                    if pred(&seen) {
                        return;
                    }
                }
                None => panic!("daemon closed connection early"),
            }
        }
    })
    .await;
    assert!(ok.is_ok(), "timed out waiting for events; saw: {seen:#?}");
    seen
}

fn find_ack(events: &[ServerEvent], want_req: u64) -> Option<&ServerEvent> {
    events.iter().find(|e| {
        matches!(e, ServerEvent::Ack { req_id, .. } if *req_id == want_req)
            || matches!(e, ServerEvent::Error { req_id: Some(r), .. } if *r == want_req)
    })
}

fn collected_output(events: &[ServerEvent]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in events {
        match e {
            ServerEvent::Scrollback { data, .. } | ServerEvent::Output { data, .. } => {
                out.extend_from_slice(data)
            }
            _ => {}
        }
    }
    out
}

#[tokio::test]
async fn full_crud_attach_and_restart_persistence() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    match &events[0] {
        ServerEvent::Snapshot { projects, .. } => assert!(projects.is_empty()),
        other => panic!("expected snapshot first, got {other:?}"),
    }

    // ---- AddProject: creates project + main worktree row ----
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 1).is_some()
            && evs.iter().any(|e| {
                matches!(
                    e,
                    ServerEvent::EntityUpserted {
                        entity: Entity::Worktree(_)
                    }
                )
            })
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Project(project_id)),
        ..
    } = find_ack(&events, 1).unwrap()
    else {
        panic!("AddProject failed: {events:#?}");
    };
    let project_id = project_id.clone();
    let main_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.is_main => Some(w.clone()),
            _ => None,
        })
        .expect("main worktree upsert");
    assert_eq!(main_worktree.branch, "main");

    // ---- CreateTerminal + attach + echo through the PTY ----
    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            expected_branch: None,
            req_id: 2,
            worktree: main_worktree.id.clone(),
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let term_id = term_id.clone();

    let sref = SessionRef::Terminal(term_id);
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    let marker = "nebula_e2e_marker_4519";
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: format!("echo {marker}; pwd\n").into_bytes(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        let text = String::from_utf8_lossy(&collected_output(evs)).into_owned();
        text.matches(marker).count() >= 2
    })
    .await;
    // The shell runs in the worktree directory.
    let text = String::from_utf8_lossy(&collected_output(&events)).into_owned();
    assert!(
        text.contains("repo"),
        "terminal cwd should be the worktree: {text}"
    );

    // ---- CreateAgent (NEBULA_AGENT_CMD=/bin/sh stands in for claude) ----
    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id: 3,
            worktree: main_worktree.id.clone(),
            name: "agent-1".into(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 3).is_some()
    })
    .await;
    assert!(
        matches!(
            find_ack(&events, 3),
            Some(ServerEvent::Ack {
                created: Some(EntityId::Agent(_)),
                ..
            })
        ),
        "CreateAgent failed: {events:#?}"
    );

    // ---- CreateWorktree: real `git worktree add` on disk ----
    write_frame(
        &mut c,
        &ClientRequest::CreateWorktree {
            req_id: 4,
            project: project_id.clone(),
            branch: "feature-x".into(),
            base: Some("main".into()),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        find_ack(evs, 4).is_some()
            && evs.iter().any(|e| {
                matches!(e, ServerEvent::EntityUpserted { entity: Entity::Worktree(w) } if w.branch == "feature-x")
            })
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Worktree(feature_wt_id)),
        ..
    } = find_ack(&events, 4).unwrap()
    else {
        panic!("CreateWorktree failed: {events:#?}");
    };
    let feature_wt_id = feature_wt_id.clone();
    let feature_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.id == feature_wt_id => Some(w.clone()),
            _ => None,
        })
        .expect("worktree upsert carries its data");
    assert_eq!(feature_worktree.created_from.as_deref(), Some("main"));
    let feature_wt_path = feature_worktree.path;
    assert!(feature_wt_path.exists(), "worktree dir created on disk");

    // ---- DeleteWorktree removes it from disk ----
    write_frame(
        &mut c,
        &ClientRequest::DeleteWorktree {
            req_id: 5,
            id: feature_wt_id.clone(),
            force: true,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        find_ack(evs, 5).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&events, 5), Some(ServerEvent::Ack { .. })),
        "DeleteWorktree failed: {events:#?}"
    );
    assert!(!feature_wt_path.exists(), "worktree dir removed from disk");

    // ---- restart: tree persists, boot sweep marks nothing (agents fresh) ----
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);

    let mut daemon2 = env.spawn_daemon();
    let mut c2 = connect(&env.sock()).await;
    handshake(&mut c2).await;
    write_frame(&mut c2, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c2, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let ServerEvent::Snapshot {
        projects,
        worktrees,
        agents,
        terminals,
        ..
    } = &events[0]
    else {
        panic!("expected snapshot");
    };
    assert_eq!(projects.len(), 1, "project persisted");
    assert_eq!(worktrees.len(), 1, "only main worktree remains");
    assert_eq!(agents.len(), 1, "agent persisted");
    assert_eq!(agents[0].name, "agent-1");
    assert_eq!(terminals.len(), 1, "terminal persisted");
    assert!(!agents[0].alive, "no PTY after restart until reattach");

    // Reattach the persisted terminal: lazy respawn, cwd still the worktree.
    let sref2 = SessionRef::Terminal(terminals[0].id.clone());
    write_frame(
        &mut c2,
        &ClientRequest::Attach {
            session: sref2.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    let marker2 = "nebula_e2e_after_restart_8846";
    write_frame(
        &mut c2,
        &ClientRequest::Input {
            session: sref2,
            data: format!("echo {marker2}\n").into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c2, Duration::from_secs(5), |evs| {
        String::from_utf8_lossy(&collected_output(evs))
            .matches(marker2)
            .count()
            >= 2
    })
    .await;

    write_frame(&mut c2, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon2);
}

/// The daemon must answer a child's kitty-keyboard support query (nothing
/// else ever would — the child talks to a virtual terminal), track pushed
/// flags, and tell attached clients so they switch key encodings. This is
/// what makes Cmd/Option combos reach Claude Code.
#[tokio::test]
async fn kitty_keyboard_negotiation_passthrough() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 1).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Project(_)),
        ..
    } = find_ack(&events, 1).unwrap()
    else {
        panic!("AddProject failed: {events:#?}");
    };
    // AddProject's worktree upsert goes to subscribers only; fetch it via the DB
    // snapshot path instead: create the terminal against the main worktree id
    // that Subscribe would report. Simplest: subscribe now.
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let worktree_id = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::Snapshot { worktrees, .. } => worktrees.first().map(|w| w.id.clone()),
            _ => None,
        })
        .expect("main worktree in snapshot");

    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            expected_branch: None,
            req_id: 2,
            worktree: worktree_id,
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let sref = SessionRef::Terminal(term_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 100,
            rows: 30,
        },
    )
    .await
    .unwrap();
    // Attach reports the child's current (legacy) flags right away.
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::KittyFlags { flags: 0, .. }))
    })
    .await;

    // The child queries support and reads the daemon's reply off its own
    // stdin — the same detection recipe Claude Code uses. `tr` makes the
    // reply greppable in plain text. `set +m`: with job control on, bash 3.2
    // under load can print `child setpgid ... Operation not permitted`
    // between `REPLY:` and the reply.
    let probe = "set +m; stty -icanon -echo min 0 time 20; printf '\\033[?u'; sleep 1; \
                 printf 'REPLY:'; dd bs=64 count=1 2>/dev/null | tr '\\033' 'E'; echo; stty sane\n";
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: probe.into(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains("REPLY:E[?0u")
    })
    .await;

    // Pushing flags reaches the attached client…
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: b"printf '\\033[>1u'\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::KittyFlags { flags: 1, .. }))
    })
    .await;

    // …survives a re-attach (fresh client learns the current mode)…
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 100,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::KittyFlags { .. }))
    })
    .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::KittyFlags { flags: 1, .. })),
        "re-attach must report the pushed flags: {events:#?}"
    );

    // …and popping restores legacy.
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: b"printf '\\033[<u'\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::KittyFlags { flags: 0, .. }))
    })
    .await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// True end-to-end status detection: the agent PTY (a /bin/sh stand-in for
/// claude) uses its *injected* NEBULA_* env to curl the daemon's hook
/// endpoint, exactly like the installed claude hooks would — and the
/// subscribed client sees StatusChanged.
#[tokio::test]
async fn hook_post_from_agent_pty_drives_status() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;

    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted {
                    entity: Entity::Worktree(_)
                }
            )
        })
    })
    .await;
    let worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } => Some(w.clone()),
            _ => None,
        })
        .unwrap();

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "hooked".into(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    // Hook install happened at spawn: managed hooks exist in the worktree.
    let settings_path = repo.join(".claude/settings.local.json");
    assert!(settings_path.exists(), "hooks installed into worktree");
    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(settings["hooks"]["Stop"][0]["_nebulaManaged"]
        .as_bool()
        .unwrap());

    // Drive the shell inside the agent PTY to POST hooks with its own env.
    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let curl = |event: &str, body: &str| {
        format!(
            "curl -sS -m 3 -X POST -H \"Authorization: Bearer $NEBULA_API_TOKEN\" \
             -H 'Content-Type: application/json' -d '{body}' \
             \"$NEBULA_API_URL/api/hooks/claude?agentId=$NEBULA_AGENT_ID&hookEvent={event}\"\n"
        )
    };

    // UserPromptSubmit → running
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("UserPromptSubmit", r#"{"session_id":"sess-1"}"#).into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: nebula_core::AgentStatus::Running, .. }
                if *agent == agent_id)
        })
    })
    .await;

    // Notification(permission_prompt) → needs_feedback
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl(
                "Notification",
                r#"{"session_id":"sess-1","notification_type":"permission_prompt"}"#,
            )
            .into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: nebula_core::AgentStatus::NeedsFeedback, .. }
                if *agent == agent_id)
        })
    })
    .await;

    // A foreign session's Stop is ignored…
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("Stop", r#"{"session_id":"someone-elses-claude"}"#).into_bytes(),
        },
    )
    .await
    .unwrap();
    // …while the owning session's Stop finishes the agent.
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("Stop", r#"{"session_id":"sess-1"}"#).into_bytes(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: nebula_core::AgentStatus::Finished, .. }
                if *agent == agent_id)
        })
    })
    .await;
    // The foreign Stop must not have produced its own StatusChanged→Finished
    // before the NeedsFeedback→Finished one (i.e. exactly one Finished).
    let finished_count = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                ServerEvent::StatusChanged {
                    status: nebula_core::AgentStatus::Finished,
                    ..
                }
            )
        })
        .count();
    assert_eq!(finished_count, 1, "foreign-session Stop must be ignored");

    // Session id was captured for --resume.
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    let mut daemon2 = env.spawn_daemon();
    let mut c2 = connect(&env.sock()).await;
    handshake(&mut c2).await;
    write_frame(&mut c2, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c2, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let ServerEvent::Snapshot { agents, .. } = &events[0] else {
        panic!()
    };
    assert_eq!(
        agents[0].session_id.as_deref(),
        Some("sess-1"),
        "session id persisted"
    );
    write_frame(&mut c2, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon2);
}

/// cwd-based re-homing end to end: an agent created in the main checkout
/// posts a hook whose payload reports a cwd inside another worktree of the
/// same project (claude entered a worktree it created mid-conversation) —
/// the daemon re-homes the agent row there and broadcasts the upsert.
/// The cancel path. Claude Code fires NO hook when the user interrupts a
/// turn — `Stop` is documented not to run on a user interrupt, and the
/// `idle_prompt` notification that normally rescues a hookless turn end is
/// suppressed precisely because the user just pressed a key. What it does
/// still do is clear its OSC 9;4 progress bar, so nebula reads busy/idle
/// straight off the PTY. This drives the whole path — raw bytes out of the
/// child, through the reader's scanner, into the status machine — with no HTTP
/// hook involved at all.
#[tokio::test]
async fn pty_progress_sequence_drives_status_without_any_hook() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let agent_id = create_agent_get_id(&mut c, &worktree.id, "cancelled", 2).await;

    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();

    // Have the shell in the agent PTY emit exactly what Claude Code emits.
    // The command text is echoed back by the tty, which is the point: only
    // the real escape bytes may move the status, never a mention of them.
    // `\ddd` octal, not `\e` — POSIX printf, so this works under dash too.
    let emit = |state: &str| format!("printf '\\033]9;4;{state};\\007'\n").into_bytes();

    // Turn starts: progress goes indeterminate → running.
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: emit("3"),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: nebula_core::AgentStatus::Running, .. }
                if *agent == agent_id)
        })
    })
    .await;

    // User hits escape: the progress bar clears, and nothing else happens.
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: emit("0"),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: nebula_core::AgentStatus::Finished, .. }
                if *agent == agent_id)
        })
    })
    .await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A shell terminal tab running an agent CLI by hand: the same OSC 9;4
/// progress bytes flip the TerminalTab's `busy` bit through terminal
/// upserts, so the TUI can light the tab like an agent's status dot.
#[tokio::test]
async fn pty_progress_marks_a_shell_terminal_busy() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            expected_branch: None,
            req_id: 2,
            worktree: worktree.id.clone(),
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let term_id = term_id.clone();

    let sref = SessionRef::Terminal(term_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();

    let emit = |state: &str| format!("printf '\\033]9;4;{state};\\007'\n").into_bytes();
    let busy_upsert = |evs: &[ServerEvent], want: bool| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: nebula_core::Entity::Terminal(t) }
                if t.id == term_id && t.busy == want)
        })
    };

    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: emit("3"),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        busy_upsert(evs, true)
    })
    .await;

    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: emit("0"),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        busy_upsert(evs, false)
    })
    .await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// `nebula agent wait <name>` — the delegating session's blocking verb: it must
/// error out (nonzero) while the worker is still running past --timeout,
/// and unblock with the settled row as JSON the moment the worker leaves
/// running. Driven end-to-end through the real CLI binary against an
/// isolated daemon, status moved by the same OSC 9;4 progress bytes Claude
/// emits.
#[tokio::test]
async fn agent_wait_cli_blocks_until_worker_settles() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let agent_id = create_agent_get_id(&mut c, &worktree.id, "worker", 2).await;

    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let emit = |state: &str| format!("printf '\\033]9;4;{state};\\007'\n").into_bytes();

    // Worker starts its turn: progress indeterminate → running.
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: emit("3"),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: nebula_core::AgentStatus::Running, .. }
                if *agent == agent_id)
        })
    })
    .await;

    let wait_cmd = |timeout: &str| {
        let mut cmd = nebula_cmd();
        cmd.args([
            "agent",
            "wait",
            "worker",
            "--project",
            "repo",
            "--timeout",
            timeout,
        ])
        .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
        cmd
    };

    // Still running past the deadline: nonzero exit, a clear message.
    let timed_out = wait_cmd("1").output().unwrap();
    assert!(
        !timed_out.status.success(),
        "wait must fail while the worker is running: {timed_out:?}"
    );
    let stderr = String::from_utf8_lossy(&timed_out.stderr);
    assert!(
        stderr.contains("timed out") && stderr.contains("worker"),
        "timeout message should name the still-running worker: {stderr}"
    );

    // Now block for real, and settle the worker while the CLI is waiting.
    let (gate, real) = install_socket_gate(&env);
    let mut waiting = wait_cmd("30").spawn().unwrap();
    client_subscribed(gate, real).await;
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: emit("0"),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: nebula_core::AgentStatus::Finished, .. }
                if *agent == agent_id)
        })
    })
    .await;

    let out = tokio::task::spawn_blocking(move || {
        let status = waiting.wait().unwrap();
        let mut stdout = Vec::new();
        use std::io::Read;
        waiting
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut stdout)
            .unwrap();
        (status, stdout)
    })
    .await
    .unwrap();
    assert!(
        out.0.success(),
        "wait should exit 0 once the worker settles"
    );
    let rows: serde_json::Value = serde_json::from_slice(&out.1).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "worker");
    assert_eq!(rows[0]["status"], "finished");
    assert_eq!(rows[0]["project"], "repo");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// `nebula agent wait --any` hands back the first worker to settle while the
/// others keep running; a plain multi-name wait still holds out for all.
#[tokio::test]
async fn agent_wait_any_returns_first_settled_worker() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let w1 = create_agent_get_id(&mut c, &worktree.id, "w1", 2).await;
    let w2 = create_agent_get_id(&mut c, &worktree.id, "w2", 3).await;
    for id in [&w1, &w2] {
        attach_agent(&mut c, id).await;
        emit_progress(&mut c, id, "3", nebula_core::AgentStatus::Running).await;
    }

    let (gate, real) = install_socket_gate(&env);
    let waiting = agent_cli(
        &env,
        &[
            "wait",
            "w1",
            "w2",
            "--any",
            "--timeout",
            "30",
            "--project",
            "repo",
        ],
        None,
    )
    .spawn()
    .unwrap();
    client_subscribed(gate, real).await;
    emit_progress(&mut c, &w1, "0", nebula_core::AgentStatus::Finished).await;

    let out = tokio::task::spawn_blocking(move || waiting.wait_with_output().unwrap())
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "--any should exit 0 on the first settle: {out:?}"
    );
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(
        rows.len(),
        1,
        "only the settled worker is printed: {rows:?}"
    );
    assert_eq!(rows[0]["name"], "w1");
    assert_eq!(rows[0]["status"], "finished");

    let all = agent_cli(
        &env,
        &["wait", "w1", "w2", "--timeout", "1", "--project", "repo"],
        None,
    )
    .output()
    .unwrap();
    assert!(
        !all.status.success(),
        "a wait without --any needs every worker settled: {all:?}"
    );
    let stderr = String::from_utf8_lossy(&all.stderr);
    assert!(
        stderr.contains("timed out") && stderr.contains("w2"),
        "timeout should name the worker still running: {stderr}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A session blocked in `nebula agent wait` comes back within seconds, with
/// exit code 3, when `nebula agent send` queues a message for it — instead
/// of sitting on its lead's message until the timeout.
#[tokio::test]
async fn agent_wait_returns_early_when_the_caller_gets_a_message() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let lead = create_agent_get_id(&mut c, &worktree.id, "lead", 2).await;
    let worker = create_agent_get_id(&mut c, &worktree.id, "worker", 3).await;
    attach_agent(&mut c, &lead).await;
    attach_agent(&mut c, &worker).await;
    emit_progress(&mut c, &worker, "3", nebula_core::AgentStatus::Running).await;

    let (gate, real) = install_socket_gate(&env);
    let waiting = agent_cli(
        &env,
        &["wait", "worker", "--timeout", "30", "--project", "repo"],
        Some(&lead),
    )
    .spawn()
    .unwrap();
    client_subscribed(gate, real).await;
    let mut send = agent_cli(
        &env,
        &["send", "lead", "status?", "--project", "repo"],
        None,
    );
    let out = tokio::time::timeout(Duration::from_secs(5), async {
        let send = tokio::task::spawn_blocking(move || send.output().unwrap())
            .await
            .unwrap();
        assert!(send.status.success(), "send failed: {send:?}");
        tokio::task::spawn_blocking(move || waiting.wait_with_output().unwrap())
            .await
            .unwrap()
    })
    .await
    .expect("the wait should notice the message within seconds");
    assert_eq!(
        out.status.code(),
        Some(3),
        "a queued message ends the wait with 3: {out:?}"
    );
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows, serde_json::json!([]), "the worker is still running");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

fn spawn_wake_child(
    env: &TestEnv,
    lead: &nebula_core::AgentId,
    name: &str,
) -> nebula_core::AgentId {
    let output = agent_cli(
        env,
        &[
            "new",
            "--worktree",
            "main",
            "--name",
            name,
            "--project",
            "repo",
        ],
        Some(lead),
    )
    .output()
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    let created: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    serde_json::from_value(created["id"].clone()).unwrap()
}

/// A session stuck mid-turn is reported by `agent list`, `agent show` and
/// `status`, and left running; one waiting for input is not reported.
#[tokio::test]
async fn a_stuck_turn_is_listed_as_silent_and_left_alone() {
    let env = TestEnv::new();
    let fixture = env.tmp.path().join("stuck");
    std::fs::write(
        &fixture,
        "wait\nhook UserPromptSubmit\nsay building\npause 600\n",
    )
    .unwrap();
    let replay = format!(
        "{}/tests/replay/agent {}",
        env!("CARGO_MANIFEST_DIR"),
        fixture.display()
    );
    let _daemon = env.spawn_daemon_with(
        &replay,
        &[
            ("NEBULA_HEARTBEAT_MS", "200"),
            ("NEBULA_SILENT_AFTER_MS", "600"),
        ],
    );
    let repo = env.make_repo();
    let mut conn = connect(&env.sock()).await;
    handshake(&mut conn).await;
    let wt = add_project_get_main_worktree(&mut conn, &repo).await;
    let stuck = create_agent_get_id(&mut conn, &wt.id, "stuck", 2).await;
    let idle = create_agent_get_id(&mut conn, &wt.id, "idle", 3).await;
    attach_agent(&mut conn, &stuck).await;
    attach_agent(&mut conn, &idle).await;
    write_frame(
        &mut conn,
        &ClientRequest::Input {
            session: SessionRef::Agent(stuck.clone()),
            data: b"go\r".to_vec(),
        },
    )
    .await
    .unwrap();
    let cli = |args: &[&str]| -> serde_json::Value {
        let out = nebula_cmd()
            .args(args)
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let rows = poll_until(Duration::from_secs(10), async || {
        let rows = cli(&["agent", "list", "--all"]);
        let silent = rows
            .as_array()?
            .iter()
            .any(|r| r.get("silent_minutes").is_some());
        silent.then_some(rows)
    })
    .await
    .expect("the stuck turn was never listed as silent");
    let row = |id: &nebula_core::AgentId| {
        let id = id.as_str();
        rows.as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap()
    };
    assert_eq!(row(&stuck)["silent_minutes"], 0, "{rows}");
    assert_eq!(row(&stuck)["status"], "running", "{rows}");
    assert_eq!(row(&stuck)["alive"], true, "{rows}");
    assert!(row(&idle).get("silent_minutes").is_none(), "{rows}");
    let shown = cli(&["agent", "show", stuck.as_str(), "--project", "repo"]);
    assert_eq!(shown["silent_minutes"], 0, "{shown}");
    let status = cli(&["status", "--json"]);
    assert_eq!(status["silent_agents"][0]["session"], "stuck", "{status}");
}

#[tokio::test]
async fn status_reports_the_daemons_build_and_capabilities() {
    let env = TestEnv::new();
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let out = nebula_cmd()
        .args(["status", "--json"])
        .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
        .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let capabilities = status["capabilities"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        capabilities.contains(&serde_json::json!("held_wakes")),
        "{status}"
    );
    assert!(
        status["daemon_build"]
            .as_str()
            .is_some_and(|b| !b.is_empty()),
        "{status}"
    );
    assert_eq!(status["held_wakes"], serde_json::json!([]), "{status}");
}

/// A worker mid-turn when its daemon dies is swept to disconnected by the
/// next daemon, which tells the worker's lead.
#[tokio::test]
async fn a_worker_mid_turn_when_its_daemon_died_wakes_its_lead_after_a_restart() {
    use nebula_core::AgentStatus::Running;
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let lead = create_agent_get_id(&mut c, &worktree.id, "lead", 2).await;
    let worker = spawn_wake_child(&env, &lead, "worker");
    attach_agent(&mut c, &worker).await;
    emit_progress(&mut c, &worker, "3", Running).await;
    drop(c);
    daemon.kill().unwrap();
    daemon.wait().unwrap();

    let received = env.tmp.path().join("received");
    let reader = env.tmp.path().join("reader.sh");
    std::fs::write(
        &reader,
        format!(
            "printf '❯ '\nwhile IFS= read -r l; do printf '%s\\n' \"$l\" >> '{}'; printf '❯ '; done\n",
            received.display()
        ),
    )
    .unwrap();
    let _restarted = env.spawn_daemon_with_agent_cmd(&format!("/bin/sh {}", reader.display()));
    let text = poll_until(Duration::from_secs(20), async || {
        std::fs::read_to_string(&received).ok()
    })
    .await
    .expect("the lead heard nothing after the restart");
    assert_eq!(
        text,
        format!("[nebula] worker \"worker\" disconnected — nebula agent read {worker}\n")
    );
}

async fn record_lead_lines(c: &mut UnixStream, lead: &nebula_core::AgentId, path: &Path) {
    attach_agent(c, lead).await;
    write_frame(
        c,
        &ClientRequest::Input {
            session: SessionRef::Agent(lead.clone()),
            data: format!(
                "while IFS= read -r line; do printf '%s\\n' \"$line\"; done > '{}'\n",
                path.display()
            )
            .into_bytes(),
        },
    )
    .await
    .unwrap();
    poll_until(Duration::from_secs(5), async || path.exists().then_some(()))
        .await
        .expect("lead did not start its line reader");
}

#[tokio::test]
async fn settled_child_submits_a_line_and_interrupts_the_leads_wait() {
    use nebula_core::AgentStatus::{Finished, Running};
    let env = TestEnv::new();
    let repo = env.make_repo();
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let lead = create_agent_get_id(&mut c, &worktree.id, "lead", 2).await;
    let lines = env.tmp.path().join("consumed");
    record_lead_lines(&mut c, &lead, &lines).await;
    let pending = spawn_wake_child(&env, &lead, "pending");
    let child = spawn_wake_child(&env, &lead, "child");
    for id in [&pending, &child] {
        attach_agent(&mut c, id).await;
        emit_progress(&mut c, id, "3", Running).await;
    }

    let (gate, real) = install_socket_gate(&env);
    let waiting = agent_cli(
        &env,
        &["wait", "pending", "--timeout", "6", "--project", "repo"],
        Some(&lead),
    )
    .spawn()
    .unwrap();
    client_subscribed(gate, real).await;
    emit_progress(&mut c, &child, "0", Finished).await;
    let out = tokio::task::spawn_blocking(move || waiting.wait_with_output().unwrap())
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(
        consumed_lines(&lines, 1).await,
        format!("[nebula] worker \"child\" finished — nebula agent read {child}\n")
    );
}

async fn consumed_lines(path: &Path, count: usize) -> String {
    poll_until(Duration::from_secs(8), async || {
        let text = std::fs::read_to_string(path).ok()?;
        (text.matches('\n').count() >= count).then_some(text)
    })
    .await
    .expect("lead did not consume the expected wake")
}

/// A start-up menu fires no hook: the screen is the only sign of it.
#[tokio::test]
async fn a_worker_held_by_a_startup_menu_wakes_its_lead_and_recovers_when_it_is_answered() {
    use nebula_core::AgentStatus::{Fresh, NeedsFeedback};
    let env = TestEnv::new();
    let repo = env.make_repo();
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let lead = create_agent_get_id(&mut c, &worktree.id, "lead", 2).await;
    let lines = env.tmp.path().join("consumed");
    record_lead_lines(&mut c, &lead, &lines).await;
    let child = spawn_wake_child(&env, &lead, "child");
    attach_agent(&mut c, &child).await;
    let menu = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../nebula-daemon/src/registry/fixtures/codex-0.177.1-update.bin"
    );
    let draw = format!(
        "stty -echo; printf '\\033[2J\\033[H'; cat '{menu}'; read answer; printf '\\033[2J\\033[H\\033[?25h'\n"
    );
    for (input, want) in [(draw.as_str(), NeedsFeedback), ("\n", Fresh)] {
        write_frame(
            &mut c,
            &ClientRequest::Input {
                session: SessionRef::Agent(child.clone()),
                data: input.as_bytes().to_vec(),
            },
        )
        .await
        .unwrap();
        let turned = |evs: &[ServerEvent]| {
            evs.iter().any(|e| {
                matches!(e, ServerEvent::StatusChanged { agent, status, .. }
                    if agent == &child && *status == want)
            })
        };
        let events = read_events_until(&mut c, Duration::from_secs(12), turned).await;
        assert!(turned(&events), "never {want:?}: {events:#?}");
        if want == NeedsFeedback {
            assert_eq!(
                consumed_lines(&lines, 1).await,
                format!("[nebula] worker \"child\" needs_feedback — nebula agent read {child}\n")
            );
        }
    }
}

#[tokio::test]
async fn sibling_edges_share_a_wake_and_a_later_turn_gets_another() {
    use nebula_core::AgentStatus::{Finished, Running, Terminated};
    let env = TestEnv::new();
    let repo = env.make_repo();
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let lead = create_agent_get_id(&mut c, &worktree.id, "lead", 2).await;
    let lines = env.tmp.path().join("consumed");
    record_lead_lines(&mut c, &lead, &lines).await;
    let a = spawn_wake_child(&env, &lead, "one");
    let b = spawn_wake_child(&env, &lead, "two");
    for id in [&a, &b] {
        attach_agent(&mut c, id).await;
        emit_progress(&mut c, id, "3", Running).await;
    }
    emit_progress(&mut c, &a, "0", Finished).await;
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: SessionRef::Agent(b.clone()),
            data: b"exit 1\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e|
        matches!(e, ServerEvent::StatusChanged { agent, status: Terminated, .. } if agent == &b)
    )
    })
    .await;
    let batch = format!("[nebula] 2 workers settled: \"one\" finished, \"two\" terminated — nebula agent read {a}\n");
    assert_eq!(consumed_lines(&lines, 1).await, batch);
    emit_progress(&mut c, &a, "3", Running).await;
    emit_progress(&mut c, &a, "0", Finished).await;
    assert_eq!(
        consumed_lines(&lines, 2).await,
        format!("{batch}[nebula] worker \"one\" finished — nebula agent read {a}\n")
    );
}

#[tokio::test]
async fn wakes_wait_for_feedback_and_skip_archived_sessions() {
    use nebula_core::AgentStatus::{Finished, NeedsFeedback, Running};
    let env = TestEnv::new();
    let repo = env.make_repo();
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let lead = create_agent_get_id(&mut c, &worktree.id, "lead", 2).await;
    let other = create_agent_get_id(&mut c, &worktree.id, "other", 3).await;
    let lines = env.tmp.path().join("consumed");
    let other_lines = env.tmp.path().join("other-lines");
    let env_file = env.tmp.path().join("agent.env");
    attach_agent(&mut c, &lead).await;
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: SessionRef::Agent(lead.clone()),
            data: format!(
                "stty -icanon -echo; env > '{}'; exec cat > '{}'\n",
                env_file.display(),
                lines.display()
            )
            .into_bytes(),
        },
    )
    .await
    .unwrap();
    let vars = read_env_file(&env_file).await;
    let port = vars["NEBULA_API_URL"]
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let hook = async |id: &nebula_core::AgentId, event: &str| {
        let path = format!("/api/hooks/claude?agentId={id}&hookEvent={event}");
        assert_eq!(
            hook_post(port, &path, &vars["NEBULA_API_TOKEN"]).await.0,
            200
        );
    };
    record_lead_lines(&mut c, &other, &other_lines).await;
    let child = spawn_wake_child(&env, &lead, "question");
    let discarded = spawn_wake_child(&env, &lead, "discarded");
    let timer = spawn_wake_child(&env, &other, "timer");
    for id in [&child, &discarded, &timer] {
        attach_agent(&mut c, id).await;
        emit_progress(&mut c, id, "3", Running).await;
    }
    hook(&lead, "PermissionRequest").await;
    hook(&child, "PermissionRequest").await;
    read_events_until(&mut c, Duration::from_secs(5), |evs| evs.iter().any(|e|
        matches!(e, ServerEvent::StatusChanged { agent, status: NeedsFeedback, .. } if agent == &child)
    )).await;
    emit_progress(&mut c, &discarded, "0", Finished).await;
    let archive = |name| {
        let out = agent_cli(&env, &["archive", name, "--project", "repo"], None)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    archive("discarded");
    emit_progress(&mut c, &timer, "0", Finished).await;
    let timer_line = consumed_lines(&other_lines, 1).await;
    assert!(
        std::fs::read(&lines).unwrap().is_empty(),
        "wake typed into a permission dialog"
    );
    emit_progress(&mut c, &timer, "3", Running).await;
    emit_progress(&mut c, &timer, "0", Finished).await;
    archive("other");
    hook(&lead, "UserPromptSubmit").await;
    assert_eq!(
        consumed_lines(&lines, 1).await,
        format!("[nebula] worker \"question\" needs_feedback — nebula agent read {child}\n")
    );
    hook(&child, "UserPromptSubmit").await;
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e|
        matches!(e, ServerEvent::StatusChanged { agent, status: Running, .. } if agent == &child)
    )
    })
    .await;
    emit_progress(&mut c, &child, "0", Finished).await;
    consumed_lines(&lines, 2).await;
    assert_eq!(std::fs::read_to_string(other_lines).unwrap(), timer_line);
}

fn write_checkpoint(repo: &Path, queue: &str, session: &str) {
    let dir = repo.join(".scratch").join("effort");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("orchestration.md"),
        format!("Queue: {queue}\nSession: {session}\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn a_worker_sharing_a_lead_name_wakes_its_own_parent() {
    use nebula_core::AgentStatus::{Finished, Running};
    let env = TestEnv::new();
    let repo = env.make_repo();
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let first = create_agent_get_id(&mut c, &worktree.id, "first", 2).await;
    let second = create_agent_get_id(&mut c, &worktree.id, "second", 2).await;
    let lines = env.tmp.path().join("consumed");
    record_lead_lines(&mut c, &second, &lines).await;
    spawn_wake_child(&env, &first, "fixer");
    let worker = spawn_wake_child(&env, &second, "fixer");
    write_checkpoint(&repo, "open", "fixer");
    attach_agent(&mut c, &worker).await;
    emit_progress(&mut c, &worker, "3", Running).await;
    emit_progress(&mut c, &worker, "0", Finished).await;
    assert!(consumed_lines(&lines, 1).await.contains(worker.as_str()));
}

#[tokio::test]
async fn a_lead_with_an_open_queue_finishing_wakes_no_parent() {
    use nebula_core::AgentStatus::{Finished, Running};
    let env = TestEnv::new();
    let repo = env.make_repo();
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let parent = create_agent_get_id(&mut c, &worktree.id, "parent", 2).await;
    let lines = env.tmp.path().join("consumed");
    record_lead_lines(&mut c, &parent, &lines).await;
    let lead = spawn_wake_child(&env, &parent, "sublead");
    let plain = spawn_wake_child(&env, &parent, "plain");
    write_checkpoint(&repo, "open", "sublead");
    for id in [&lead, &plain] {
        attach_agent(&mut c, id).await;
        emit_progress(&mut c, id, "3", Running).await;
    }
    emit_progress(&mut c, &lead, "0", Finished).await;
    emit_progress(&mut c, &plain, "0", Finished).await;
    assert_eq!(
        consumed_lines(&lines, 1).await,
        format!("[nebula] worker \"plain\" finished — nebula agent read {plain}\n")
    );
}

#[tokio::test]
async fn a_lead_with_an_open_queue_wakes_its_parent_on_needs_feedback_and_termination() {
    use nebula_core::AgentStatus::{NeedsFeedback, Running, Terminated};
    let env = TestEnv::new();
    let repo = env.make_repo();
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let parent = create_agent_get_id(&mut c, &worktree.id, "parent", 2).await;
    let lines = env.tmp.path().join("consumed");
    record_lead_lines(&mut c, &parent, &lines).await;
    let lead = spawn_wake_child(&env, &parent, "sublead");
    write_checkpoint(&repo, "open", "sublead");
    attach_agent(&mut c, &lead).await;
    let env_file = env.tmp.path().join("agent.env");
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: SessionRef::Agent(lead.clone()),
            data: format!("env > '{}'\n", env_file.display()).into_bytes(),
        },
    )
    .await
    .unwrap();
    let vars = read_env_file(&env_file).await;
    let port = vars["NEBULA_API_URL"]
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    emit_progress(&mut c, &lead, "3", Running).await;
    let path = format!("/api/hooks/claude?agentId={lead}&hookEvent=PermissionRequest");
    assert_eq!(
        hook_post(port, &path, &vars["NEBULA_API_TOKEN"]).await.0,
        200
    );
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e|
        matches!(e, ServerEvent::StatusChanged { agent, status: NeedsFeedback, .. } if agent == &lead)
    )
    })
    .await;
    let asked = format!("[nebula] worker \"sublead\" needs_feedback — nebula agent read {lead}\n");
    assert_eq!(consumed_lines(&lines, 1).await, asked);
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: SessionRef::Agent(lead.clone()),
            data: b"exit 1\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e|
        matches!(e, ServerEvent::StatusChanged { agent, status: Terminated, .. } if agent == &lead)
    )
    })
    .await;
    assert_eq!(
        consumed_lines(&lines, 2).await,
        format!("{asked}[nebula] worker \"sublead\" terminated — nebula agent read {lead}\n")
    );
}

#[tokio::test]
async fn a_lead_reopening_its_queue_preserves_the_wake_held_for_feedback() {
    use nebula_core::AgentStatus::{Finished, NeedsFeedback, Running};
    let env = TestEnv::new();
    let repo = env.make_repo();
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let parent = create_agent_get_id(&mut c, &worktree.id, "parent", 2).await;
    let lines = env.tmp.path().join("consumed");
    record_lead_lines(&mut c, &parent, &lines).await;
    let lead = spawn_wake_child(&env, &parent, "sublead");
    attach_agent(&mut c, &lead).await;
    emit_progress(&mut c, &lead, "3", Running).await;
    let env_file = env.tmp.path().join("agent.env");
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: SessionRef::Agent(lead.clone()),
            data: format!("env > '{}'\n", env_file.display()).into_bytes(),
        },
    )
    .await
    .unwrap();
    let vars = read_env_file(&env_file).await;
    let port = vars["NEBULA_API_URL"]
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let hook_parent = async |event: &str| {
        let path = format!("/api/hooks/claude?agentId={parent}&hookEvent={event}");
        assert_eq!(
            hook_post(port, &path, &vars["NEBULA_API_TOKEN"]).await.0,
            200
        );
    };
    hook_parent("PermissionRequest").await;
    read_events_until(&mut c, Duration::from_secs(5), |evs| evs.iter().any(|e|
        matches!(e, ServerEvent::StatusChanged { agent, status: NeedsFeedback, .. } if agent == &parent)
    )).await;
    write_checkpoint(&repo, "blocked", "sublead");
    emit_progress(&mut c, &lead, "0", Finished).await;
    let eligible = poll_until(Duration::from_secs(10), async || {
        std::fs::read_to_string(env.daemon_log())
            .ok()?
            .lines()
            .any(|l| l.contains("parent wake eligible") && l.contains(parent.as_str()))
            .then_some(())
    })
    .await;
    assert!(
        eligible.is_some(),
        "the parent's wake was never found eligible"
    );
    assert!(std::fs::read(&lines).unwrap().is_empty());
    write_checkpoint(&repo, "open", "sublead");
    hook_parent("UserPromptSubmit").await;
    assert!(consumed_lines(&lines, 1).await.contains(lead.as_str()));
}

#[tokio::test]
async fn a_lead_whose_queue_is_blocked_or_done_wakes_its_parent_on_finished() {
    use nebula_core::AgentStatus::{Finished, Running};
    let env = TestEnv::new();
    let repo = env.make_repo();
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let parent = create_agent_get_id(&mut c, &worktree.id, "parent", 2).await;
    let lines = env.tmp.path().join("consumed");
    record_lead_lines(&mut c, &parent, &lines).await;
    let lead = spawn_wake_child(&env, &parent, "sublead");
    attach_agent(&mut c, &lead).await;
    let finished = format!("[nebula] worker \"sublead\" finished — nebula agent read {lead}\n");
    let mut expected = String::new();
    for (queue, count) in [("blocked", 1), ("done", 2)] {
        write_checkpoint(&repo, queue, "sublead");
        emit_progress(&mut c, &lead, "3", Running).await;
        emit_progress(&mut c, &lead, "0", Finished).await;
        expected.push_str(&finished);
        assert_eq!(
            consumed_lines(&lines, count).await,
            expected,
            "Queue: {queue}"
        );
    }
}

/// A message that lands while `agent wait` is still connecting counts: the
/// wait's daemon connection is held at a gate (before handshake and
/// snapshot), the message is sent, and the released wait must exit 3.
#[tokio::test]
async fn agent_wait_counts_a_message_sent_while_it_starts() {
    let env = TestEnv::new();
    let LeadAndWorker {
        mut daemon,
        mut c,
        lead,
        ..
    } = lead_waiting_on_running_worker(&env).await;
    let (gate, real) = install_socket_gate(&env);

    let waiting = agent_cli(
        &env,
        &["wait", "worker", "--timeout", "10", "--project", "repo"],
        Some(&lead),
    )
    .spawn()
    .unwrap();
    let held = hold_next(&gate).await;
    pass_through(gate, real.clone());
    let mut send = agent_cli(
        &env,
        &["send", "lead", "status?", "--project", "repo"],
        None,
    );
    let send = tokio::task::spawn_blocking(move || send.output().unwrap())
        .await
        .unwrap();
    assert!(send.status.success(), "send failed: {send:?}");
    forward(held, real);

    let out = tokio::task::spawn_blocking(move || waiting.wait_with_output().unwrap())
        .await
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(3),
        "a message sent during startup ends the wait with 3: {out:?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// Only a submitted Enter ends a wait: a pasted CRLF that is still draft
/// text must not, while the kitty-encoded Enter the TUI sends must.
#[tokio::test]
async fn agent_wait_ends_on_a_submitted_enter_not_on_a_pasted_newline() {
    let pasted = b"\x1b[200~first\r\nsecond\x1b[201~".to_vec();
    let kitty_enter = b"\x1b[13u".to_vec();
    let mut wrong = Vec::new();
    for (input, want) in [(pasted, 0), (kitty_enter, 3)] {
        let env = TestEnv::new();
        let LeadAndWorker {
            mut daemon,
            mut c,
            lead,
            worker,
            project,
        } = lead_waiting_on_running_worker(&env).await;
        let (gate, real) = install_socket_gate(&env);

        let waiting = agent_cli(
            &env,
            &["wait", "worker", "--timeout", "10", "--project", "repo"],
            Some(&lead),
        )
        .spawn()
        .unwrap();
        let held = hold_next(&gate).await;
        write_frame(
            &mut c,
            &ClientRequest::InputAcknowledged {
                req_id: 9,
                id: lead.clone(),
                project,
                data: input.clone(),
            },
        )
        .await
        .unwrap();
        let acked = read_events_until(&mut c, Duration::from_secs(5), |evs| {
            find_ack(evs, 9).is_some()
        })
        .await;
        assert!(
            matches!(find_ack(&acked, 9), Some(ServerEvent::Ack { .. })),
            "{acked:?}"
        );
        forward(held, real);
        if want == 0 {
            emit_progress(&mut c, &worker, "0", nebula_core::AgentStatus::Finished).await;
        }

        let out = tokio::task::spawn_blocking(move || waiting.wait_with_output().unwrap())
            .await
            .unwrap();
        if out.status.code() != Some(want) {
            wrong.push(format!(
                "input {:?} should end the wait with {want}: {out:?}",
                String::from_utf8_lossy(&input)
            ));
        }

        write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
        wait_for_exit(&mut daemon);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A lead on the laptop steering a worker on findl: the send goes through
/// the viewer daemon's relay, and the wait running on the host must still
/// end with 3 while the worker it waits on keeps running.
#[tokio::test]
async fn agent_wait_on_a_host_returns_early_for_a_relayed_send() {
    let host_env = TestEnv::new();
    let repo = host_env.make_repo();
    let mut host_daemon = host_env.spawn_daemon();
    let mut h = connect(&host_env.sock()).await;
    handshake(&mut h).await;
    let worktree = add_project_get_main_worktree(&mut h, &repo).await;
    let lead = create_agent_get_id(&mut h, &worktree.id, "lead", 2).await;
    let worker = create_agent_get_id(&mut h, &worktree.id, "worker", 3).await;
    attach_agent(&mut h, &lead).await;
    attach_agent(&mut h, &worker).await;
    emit_progress(&mut h, &worker, "3", nebula_core::AgentStatus::Running).await;

    let proxy = format!(
        "NEBULA_RUNTIME_DIR='{}' NEBULA_DATA_DIR='{}' '{}' proxy",
        host_env.runtime_dir.display(),
        host_env.tmp.path().join("data").display(),
        env!("CARGO_BIN_EXE_nebula")
    );
    let env = TestEnv::new();
    let mut daemon = env.spawn_daemon_with("/bin/sh", &[("NEBULA_RELAY_CMD", proxy.as_str())]);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: Some("testhost".into()),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(15), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == lead && a.alive)
        })
    })
    .await;

    let (gate, real) = install_socket_gate(&host_env);
    let waiting = agent_cli(
        &host_env,
        &["wait", "worker", "--timeout", "30", "--project", "repo"],
        Some(&lead),
    )
    .spawn()
    .unwrap();
    client_subscribed(gate, real).await;
    let send = agent_cli(
        &env,
        &["send", "lead", "status?", "--project", "repo@testhost"],
        None,
    )
    .output()
    .unwrap();
    assert!(send.status.success(), "relayed send failed: {send:?}");

    let out = tokio::task::spawn_blocking(move || waiting.wait_with_output().unwrap())
        .await
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(3),
        "a relayed message ends the host-side wait with 3: {out:?}"
    );
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows, serde_json::json!([]), "the worker is still running");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    write_frame(&mut h, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut host_daemon);
}

struct RemoteChild {
    _daemons: [DaemonChild; 2],
    h: UnixStream,
    c: UnixStream,
    env: TestEnv,
    _host_env: TestEnv,
    lead: nebula_core::AgentId,
    child: nebula_core::AgentId,
    lines: PathBuf,
    relay_down: PathBuf,
    relay_pid: PathBuf,
}

impl RemoteChild {
    /// Ends the relay's transport and fails each new one, which adds a line
    /// to `relay_down`, until that file is removed.
    fn drop_relay(&self) {
        std::fs::write(&self.relay_down, "").unwrap();
        let pid = std::fs::read_to_string(&self.relay_pid).unwrap();
        let killed = std::process::Command::new("kill")
            .arg(pid.trim())
            .status()
            .unwrap();
        assert!(killed.success());
    }
}

async fn local_lead_with_a_child_on_a_host() -> RemoteChild {
    let host_env = TestEnv::new();
    let host_repo = host_env.make_repo();
    let host_daemon = host_env.spawn_daemon();
    let mut h = connect(&host_env.sock()).await;
    handshake(&mut h).await;
    add_project_get_main_worktree(&mut h, &host_repo).await;

    let env = TestEnv::new();
    let relay_down = env.tmp.path().join("relay-down");
    let relay_pid = env.tmp.path().join("relay-pid");
    let proxy = format!(
        "[ -e '{0}' ] && {{ echo >> '{0}'; exit 1; }}; echo $$ > '{1}'; exec env NEBULA_RUNTIME_DIR='{2}' NEBULA_DATA_DIR='{3}' '{4}' proxy",
        relay_down.display(),
        relay_pid.display(),
        host_env.runtime_dir.display(),
        host_env.tmp.path().join("data").display(),
        env!("CARGO_BIN_EXE_nebula")
    );
    let daemon = env.spawn_daemon_with("/bin/sh", &[("NEBULA_RELAY_CMD", proxy.as_str())]);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &env.make_repo()).await;
    let lead = create_agent_get_id(&mut c, &worktree.id, "lead", 2).await;
    let lines = env.tmp.path().join("consumed");
    record_lead_lines(&mut c, &lead, &lines).await;
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 3,
            path: host_repo,
            name: None,
            create_missing: false,
            host: Some("testhost".into()),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(15), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Worktree(w) }
                if w.is_main && w.id != worktree.id)
        })
    })
    .await;
    let spawned = agent_cli(
        &env,
        &[
            "new",
            "--worktree",
            "main",
            "--name",
            "child",
            "--project",
            "repo@testhost",
        ],
        Some(&lead),
    )
    .output()
    .unwrap();
    assert!(spawned.status.success(), "{spawned:?}");
    let created: serde_json::Value = serde_json::from_slice(&spawned.stdout).unwrap();
    let child: nebula_core::AgentId = serde_json::from_value(created["id"].clone()).unwrap();
    attach_agent(&mut h, &child).await;
    RemoteChild {
        _daemons: [daemon, host_daemon],
        h,
        c,
        env,
        _host_env: host_env,
        lead,
        child,
        lines,
        relay_down,
        relay_pid,
    }
}

/// A lead on the laptop that spawned a worker on a host hears about it
/// settling there through the viewer daemon's relay, with a read command
/// that reaches the host.
#[tokio::test]
async fn a_child_settling_on_a_host_wakes_its_local_parent() {
    use nebula_core::AgentStatus::{Finished, Running};
    let mut s = local_lead_with_a_child_on_a_host().await;
    emit_progress(&mut s.h, &s.child, "3", Running).await;
    emit_progress(&mut s.h, &s.child, "0", Finished).await;
    assert_eq!(
        consumed_lines(&s.lines, 1).await,
        format!(
            "[nebula] worker \"child\" finished — nebula agent read {} --project repo@testhost\n",
            s.child
        )
    );
    let read = agent_cli(
        &s.env,
        &["read", s.child.as_str(), "--project", "repo@testhost"],
        Some(&s.lead),
    )
    .output()
    .unwrap();
    assert!(read.status.success(), "{read:?}");
    let listed = nebula_cmd()
        .args(["worktree", "list", "--all"])
        .env("NEBULA_RUNTIME_DIR", &s.env.runtime_dir)
        .env("NEBULA_DATA_DIR", s.env.tmp.path().join("data"))
        .output()
        .unwrap();
    assert!(listed.status.success(), "{listed:?}");
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&listed.stdout).unwrap();
    let hosts: Vec<&serde_json::Value> = rows.iter().map(|r| &r["host"]).collect();
    assert!(
        hosts.contains(&&serde_json::json!("testhost"))
            && hosts.contains(&&serde_json::Value::Null),
        "worktree list does not say which host owns each checkout: {rows:?}"
    );
}

/// A settle the viewer missed while its relay was down arrives only inside
/// the reconnect snapshot: it is state, not a new edge, so the lead gets
/// no line for it, and the next live settle still wakes it once.
#[tokio::test]
async fn a_relay_reconnect_does_not_replay_a_settled_child_as_a_wake() {
    use nebula_core::AgentStatus::{Finished, Running};
    let mut s = local_lead_with_a_child_on_a_host().await;
    s.drop_relay();
    emit_progress(&mut s.h, &s.child, "3", Running).await;
    emit_progress(&mut s.h, &s.child, "0", Finished).await;
    std::fs::remove_file(&s.relay_down).unwrap();
    let child = s.child.clone();
    read_events_until(&mut s.c, Duration::from_secs(20), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == child && a.status == Finished)
        })
    })
    .await;
    let replayed = poll_until(Duration::from_secs(3), async || {
        let text = std::fs::read_to_string(&s.lines).unwrap();
        (!text.is_empty()).then_some(text)
    })
    .await;
    assert_eq!(replayed, None, "a snapshot settle must not wake the lead");

    emit_progress(&mut s.h, &child, "3", Running).await;
    emit_progress(&mut s.h, &child, "0", Finished).await;
    assert_eq!(
        consumed_lines(&s.lines, 1).await,
        format!(
            "[nebula] worker \"child\" finished — nebula agent read {child} --project repo@testhost\n"
        )
    );
}

#[tokio::test]
async fn a_relay_outage_logs_one_warning_and_a_request_ends_it_at_once() {
    let s = local_lead_with_a_child_on_a_host().await;
    let logged = |what: &str| -> Vec<String> {
        let log = std::fs::read_to_string(s.env.daemon_log()).unwrap();
        log.lines()
            .filter(|line| line.contains("relay link") && line.contains(what))
            .map(String::from)
            .collect()
    };
    s.drop_relay();
    // Tries follow the drop by 2 and 6 seconds; the third is 8 more away.
    poll_until(Duration::from_secs(15), async || {
        let tries = std::fs::read_to_string(&s.relay_down).unwrap();
        (tries.lines().count() >= 2).then_some(())
    })
    .await
    .expect("the relay never retried");
    std::fs::remove_file(&s.relay_down).unwrap();
    let read = agent_cli(
        &s.env,
        &["read", s.child.as_str(), "--project", "repo@testhost"],
        None,
    )
    .output()
    .unwrap();
    assert!(!read.status.success(), "the host is still away: {read:?}");
    let back = poll_until(Duration::from_secs(4), async || {
        Some(logged("link up again")).filter(|lines| !lines.is_empty())
    })
    .await
    .expect("the request did not bring the relay back");
    assert_eq!(back.len(), 1, "{back:?}");
    assert!(back[0].contains("down_for"), "{back:?}");
    assert_eq!(logged("WARN").len(), 1, "{:?}", logged("WARN"));
}

struct LeadAndWorker {
    daemon: DaemonChild,
    c: UnixStream,
    lead: nebula_core::AgentId,
    worker: nebula_core::AgentId,
    project: nebula_core::ProjectId,
}

/// A test daemon with agents `lead` and `worker` on project `repo`, both
/// attached on the returned connection, the worker mid-turn (running).
async fn lead_waiting_on_running_worker(env: &TestEnv) -> LeadAndWorker {
    let repo = env.make_repo();
    let daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let lead = create_agent_get_id(&mut c, &worktree.id, "lead", 2).await;
    let worker = create_agent_get_id(&mut c, &worktree.id, "worker", 3).await;
    attach_agent(&mut c, &lead).await;
    attach_agent(&mut c, &worker).await;
    emit_progress(&mut c, &worker, "3", nebula_core::AgentStatus::Running).await;
    LeadAndWorker {
        daemon,
        c,
        lead,
        worker,
        project: worktree.project_id,
    }
}

/// Moves the daemon's socket aside (it keeps listening on the moved path)
/// and binds a gate in its place, so a test controls when a client's
/// connection reaches the daemon. Returns the gate and the daemon's path.
fn install_socket_gate(env: &TestEnv) -> (tokio::net::UnixListener, PathBuf) {
    let real = env.runtime_dir.join("daemon.real.sock");
    std::fs::rename(env.sock(), &real).unwrap();
    (tokio::net::UnixListener::bind(env.sock()).unwrap(), real)
}

/// The next client to connect through the gate, held back from the daemon.
async fn hold_next(gate: &tokio::net::UnixListener) -> UnixStream {
    let (held, _) = tokio::time::timeout(Duration::from_secs(10), gate.accept())
        .await
        .expect("no client connected through the gate")
        .unwrap();
    held
}

/// Every later client goes straight through to the daemon.
fn pass_through(gate: tokio::net::UnixListener, real: PathBuf) {
    tokio::spawn(async move {
        while let Ok((client, _)) = gate.accept().await {
            forward(client, real.clone());
        }
    });
}

fn forward(mut client: UnixStream, real: PathBuf) {
    tokio::spawn(async move {
        let mut daemon = UnixStream::connect(&real).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut client, &mut daemon).await;
    });
}

/// Forwards the next client through the gate and returns once the daemon's
/// Snapshot has reached it, so the client is subscribed. Every later client
/// goes straight through. The gate runs on its own thread: a test that then
/// blocks on a CLI call would otherwise starve it on the test's runtime.
async fn client_subscribed(gate: tokio::net::UnixListener, real: PathBuf) {
    let gate = gate.into_std().unwrap();
    let (subscribed_tx, subscribed) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                gate.set_nonblocking(true).unwrap();
                let gate = tokio::net::UnixListener::from_std(gate).unwrap();
                let client = hold_next(&gate).await;
                pass_through(gate, real.clone());
                proxy_until_snapshot(client, &real, subscribed_tx).await;
                std::future::pending::<()>().await;
            });
    });
    tokio::time::timeout(Duration::from_secs(10), subscribed)
        .await
        .expect("the client never received its Snapshot")
        .unwrap();
}

async fn proxy_until_snapshot(
    client: UnixStream,
    real: &Path,
    subscribed_tx: tokio::sync::oneshot::Sender<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let daemon = UnixStream::connect(real).await.unwrap();
    let (mut client_rx, mut client_tx) = client.into_split();
    let (mut daemon_rx, mut daemon_tx) = daemon.into_split();
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut client_rx, &mut daemon_tx).await;
    });
    tokio::spawn(async move {
        let mut subscribed_tx = Some(subscribed_tx);
        let mut len = [0u8; 4];
        while daemon_rx.read_exact(&mut len).await.is_ok() {
            let mut frame = len.to_vec();
            frame.resize(4 + u32::from_le_bytes(len) as usize, 0);
            if daemon_rx.read_exact(&mut frame[4..]).await.is_err()
                || client_tx.write_all(&frame).await.is_err()
            {
                break;
            }
            if let Ok(Some(ServerEvent::Snapshot { .. })) = read_frame(&mut &frame[..]).await {
                if let Some(tx) = subscribed_tx.take() {
                    let _ = tx.send(());
                }
            }
        }
    });
}

async fn attach_agent(c: &mut UnixStream, agent: &nebula_core::AgentId) {
    write_frame(
        c,
        &ClientRequest::Attach {
            session: SessionRef::Agent(agent.clone()),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
}

/// Move an attached agent's status with the OSC 9;4 progress bytes Claude
/// emits ("3" starts a turn, "0" ends it).
async fn emit_progress(
    c: &mut UnixStream,
    agent: &nebula_core::AgentId,
    state: &str,
    want: nebula_core::AgentStatus,
) {
    write_frame(
        c,
        &ClientRequest::Input {
            session: SessionRef::Agent(agent.clone()),
            data: format!("printf '\\033]9;4;{state};\\007'\n").into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent: a, status, .. }
                if a == agent && *status == want)
        })
    })
    .await;
}

/// `nebula agent <args>` against the test daemon, run as the session
/// `caller` when given (as from inside it), else as no session.
fn agent_cli(
    env: &TestEnv,
    args: &[&str],
    caller: Option<&nebula_core::AgentId>,
) -> std::process::Command {
    let mut cmd = nebula_cmd();
    cmd.arg("agent")
        .args(args)
        .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(id) = caller {
        cmd.env("NEBULA_AGENT_ID", id.as_str());
    }
    cmd
}

#[tokio::test]
async fn hook_cwd_rehomes_agent_to_other_worktree() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;

    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted {
                    entity: Entity::Worktree(_)
                }
            )
        })
    })
    .await;
    let main_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } => Some(w.clone()),
            _ => None,
        })
        .unwrap();

    // A second worktree — the one the agent will "enter".
    write_frame(
        &mut c,
        &ClientRequest::CreateWorktree {
            req_id: 2,
            project: main_worktree.project_id.clone(),
            branch: "feat".into(),
            base: None,
        },
    )
    .await
    .unwrap();
    // The upsert broadcast and the Ack ride different channels — wait for
    // the upsert itself.
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Worktree(w) }
                if w.branch == "feat")
        })
    })
    .await;
    let feat_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.branch == "feat" => Some(w.clone()),
            _ => None,
        })
        .expect("feat worktree upsert");

    // Agent lives in the main checkout.
    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id: 3,
            worktree: main_worktree.id.clone(),
            name: "mover".into(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 3).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 3).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    // POST a hook from inside the agent PTY whose payload reports the feat
    // worktree as cwd — exactly what claude sends after entering it.
    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let body = format!(
        r#"{{"session_id":"sess-1","cwd":"{}"}}"#,
        feat_worktree.path.display()
    );
    let curl = format!(
        "curl -sS -m 3 -X POST -H \"Authorization: Bearer $NEBULA_API_TOKEN\" \
         -H 'Content-Type: application/json' -d '{body}' \
         \"$NEBULA_API_URL/api/hooks/claude?agentId=$NEBULA_AGENT_ID&hookEvent=UserPromptSubmit\"\n"
    );
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl.into_bytes(),
        },
    )
    .await
    .unwrap();

    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.worktree_id == feat_worktree.id)
        })
    })
    .await;
    assert!(
        events.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.worktree_id == feat_worktree.id)
        }),
        "agent re-homed to the worktree its hook cwd reported: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// The inverse of the cwd-rehome test: a *user* move of a live agent must
/// relocate the process too. The PTY is killed and respawned in the target
/// checkout — left running in the old one, its hooks would keep reporting
/// the old cwd and the daemon would snap the row right back.
#[tokio::test]
async fn move_agent_respawns_live_session_in_target_worktree() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;

    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted {
                    entity: Entity::Worktree(_)
                }
            )
        })
    })
    .await;
    let main_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } => Some(w.clone()),
            _ => None,
        })
        .unwrap();

    write_frame(
        &mut c,
        &ClientRequest::CreateWorktree {
            req_id: 2,
            project: main_worktree.project_id.clone(),
            branch: "feat".into(),
            base: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Worktree(w) }
                if w.branch == "feat")
        })
    })
    .await;
    let feat_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.branch == "feat" => Some(w.clone()),
            _ => None,
        })
        .expect("feat worktree upsert");

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id: 3,
            worktree: main_worktree.id.clone(),
            name: "mover".into(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 3).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 3).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();
    let sref = SessionRef::Agent(agent_id.clone());

    // Sanity: the stand-in sh really runs in the main checkout ("…/repo",
    // never "repo-worktrees"). Suffix match sidesteps macOS /private
    // symlink canonicalization in pwd's output.
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: b"pwd\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains("/repo\r")
    })
    .await;

    // The move: row re-homes AND the PTY comes back alive in the target.
    write_frame(
        &mut c,
        &ClientRequest::MoveAgent {
            req_id: 4,
            id: agent_id.clone(),
            worktree: feat_worktree.id.clone(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.worktree_id == feat_worktree.id && a.alive)
        })
    })
    .await;
    assert!(
        events.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.worktree_id == feat_worktree.id && a.alive)
        }),
        "moved agent re-homed and respawned alive: {events:#?}"
    );

    // The respawned process must actually sit in the feat checkout — that
    // is what keeps its hook cwds from re-homing the row back.
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: b"pwd\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains("repo-worktrees/feat")
    })
    .await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// Codex mirror of the claude hook test: a codex-kind agent gets its hooks
/// installed into codex's home (not the worktree — one trust approval has
/// to cover every worktree), and posts to `/api/hooks/codex` drive the same
/// status machine (PermissionRequest is codex's native waiting signal).
#[tokio::test]
async fn codex_hooks_install_and_drive_status() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let codex_home = env.tmp.path().join("codex-home");
    // A worktree copy from an older nebula, alongside a foreign managed
    // group: the spawn must prune ours and leave theirs alone.
    let stale = repo.join(".codex");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(
        stale.join("hooks.json"),
        r#"{"hooks":{"Stop":[
            {"_nebulaManaged":true,"hooks":[{"type":"command",
              "command":"curl $NEBULA_API_URL/api/hooks/codex?agentId=$NEBULA_AGENT_ID"}]},
            {"_mcManaged":true,"hooks":[{"type":"command","command":"curl $MC_API_URL/x"}]}]}}"#,
    )
    .unwrap();
    let mut daemon =
        env.spawn_daemon_with("/bin/sh", &[("CODEX_HOME", codex_home.to_str().unwrap())]);

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;

    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted {
                    entity: Entity::Worktree(_)
                }
            )
        })
    })
    .await;
    let worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } => Some(w.clone()),
            _ => None,
        })
        .unwrap();

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "codexed".into(),
            kind: AgentKind::Codex,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    // Codex hooks were installed into codex's home — and only codex-shaped
    // ones (no claude-specific Notification/AskUserQuestion groups).
    let hooks_path = codex_home.join("hooks.json");
    assert!(hooks_path.exists(), "codex hooks installed into codex home");
    let hooks: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert!(hooks["hooks"]["Stop"][0]["_nebulaManaged"]
        .as_bool()
        .unwrap());
    assert!(hooks["hooks"]["Stop"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .contains("/api/hooks/codex?"));
    assert!(hooks["hooks"].get("Notification").is_none());
    assert!(hooks["hooks"].get("PreToolUse").is_none());

    // The stale worktree copy lost our group and kept the foreign one.
    let stale_hooks: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(stale.join("hooks.json")).unwrap()).unwrap();
    let stop = stale_hooks["hooks"]["Stop"].as_array().unwrap();
    assert_eq!(stop.len(), 1, "only the foreign group survives: {stop:#?}");
    assert!(stop[0]["_mcManaged"].as_bool().unwrap());

    // Drive the shell inside the agent PTY to POST codex hooks with its env.
    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let curl = |event: &str, body: &str| {
        format!(
            "curl -sS -m 3 -X POST -H \"Authorization: Bearer $NEBULA_API_TOKEN\" \
             -H 'Content-Type: application/json' -d '{body}' \
             \"$NEBULA_API_URL/api/hooks/codex?agentId=$NEBULA_AGENT_ID&hookEvent={event}\"\n"
        )
    };

    // UserPromptSubmit → running
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("UserPromptSubmit", r#"{"session_id":"codex-sess-1"}"#).into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: nebula_core::AgentStatus::Running, .. }
                if *agent == agent_id)
        })
    })
    .await;

    // PermissionRequest (codex's native waiting signal) → needs_feedback
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("PermissionRequest", r#"{"session_id":"codex-sess-1"}"#).into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: nebula_core::AgentStatus::NeedsFeedback, .. }
                if *agent == agent_id)
        })
    })
    .await;

    // Stop → finished
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("Stop", r#"{"session_id":"codex-sess-1"}"#).into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: nebula_core::AgentStatus::Finished, .. }
                if *agent == agent_id)
        })
    })
    .await;

    // Kind and session id survive a daemon restart (feeds `codex resume`).
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    let mut daemon2 = env.spawn_daemon();
    let mut c2 = connect(&env.sock()).await;
    handshake(&mut c2).await;
    write_frame(&mut c2, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c2, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let ServerEvent::Snapshot { agents, .. } = &events[0] else {
        panic!()
    };
    assert_eq!(agents[0].kind, AgentKind::Codex, "kind persisted");
    assert_eq!(
        agents[0].session_id.as_deref(),
        Some("codex-sess-1"),
        "codex session id persisted"
    );
    write_frame(&mut c2, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon2);
}

#[tokio::test]
async fn a_deleted_project_checkout_is_synced_once_and_again_when_it_returns() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 1).is_some()
    })
    .await;

    let away = env.tmp.path().join("repo-away");
    std::fs::rename(&repo, &away).unwrap();
    let failures = || {
        std::fs::read_to_string(env.daemon_log())
            .unwrap_or_default()
            .matches("worktree sync failed")
            .count()
    };
    let failed = poll_until(Duration::from_secs(10), async || {
        (failures() > 0).then_some(())
    })
    .await;
    assert!(failed.is_some(), "the missing checkout was never reported");
    // Ten sync periods: a retry every tick would log about ten more.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(failures(), 1, "a missing checkout is retried every tick");

    assert!(std::process::Command::new("git")
        .arg("-C")
        .arg(&away)
        .args(["checkout", "-q", "-b", "came-back"])
        .status()
        .unwrap()
        .success());
    std::fs::rename(&away, &repo).unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted { entity: Entity::Worktree(w) }
                    if w.is_main && w.branch == "came-back"
            )
        })
    })
    .await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

#[tokio::test]
async fn external_worktrees_are_adopted_and_dropped() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 1).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&events, 1), Some(ServerEvent::Ack { .. })),
        "AddProject failed: {events:#?}"
    );

    // A worktree created behind nebula's back — exactly what an agent (or a
    // human in another shell) does.
    let wt_path = env.tmp.path().join("repo-worktrees").join("agent-branch");
    let git_worktree = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .arg("worktree")
            .args(args)
            .arg(&wt_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    assert!(
        git_worktree(&["add", "-b", "agent-branch"]),
        "external git worktree add failed"
    );

    // The auto-sync adopts it without any client request.
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| matches!(
            e,
            ServerEvent::EntityUpserted { entity: Entity::Worktree(w) } if w.branch == "agent-branch"
        ))
    })
    .await;
    let adopted = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.branch == "agent-branch" => Some(w.clone()),
            _ => None,
        })
        .unwrap();
    assert!(!adopted.is_main, "adopted checkout is not the main row");
    assert!(
        adopted.path.exists(),
        "adopted row points at the real checkout"
    );

    // Removing it externally drops the row too (nothing lives there).
    assert!(
        git_worktree(&["remove", "--force"]),
        "external git worktree remove failed"
    );
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityRemoved { id: EntityId::Worktree(id) } if *id == adopted.id
            )
        })
    })
    .await;

    // Switching branches on the root checkout renames the main row in place
    // (the probe watches .git/HEAD, not just the worktrees registry).
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["checkout", "-b", "renamed-root"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success(),
        "git checkout -b renamed-root failed"
    );
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted { entity: Entity::Worktree(w) }
                    if w.is_main && w.branch == "renamed-root"
            )
        })
    })
    .await;
    assert!(
        events.iter().any(|e| matches!(
            e,
            ServerEvent::EntityUpserted { entity: Entity::Worktree(w) }
                if w.is_main && w.branch == "renamed-root"
        )),
        "main row should refresh to the new branch: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// `nebula upgrade` daemon handoff: with a live session the old daemon is
/// left running (restart is the user's call); once idle, the upgrade shuts
/// it down so the next launch spawns the new binary.
#[tokio::test]
async fn upgrade_shuts_down_idle_daemon_but_spares_live_sessions() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 1).is_some()
            && evs.iter().any(|e| {
                matches!(
                    e,
                    ServerEvent::EntityUpserted {
                        entity: Entity::Worktree(_)
                    }
                )
            })
    })
    .await;
    let main_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.is_main => Some(w.clone()),
            _ => None,
        })
        .expect("main worktree upsert");

    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            expected_branch: None,
            req_id: 2,
            worktree: main_worktree.id.clone(),
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let term_id = term_id.clone();

    // Stub installer: the upgrade command runs it, then handles the daemon.
    let script = env.tmp.path().join("stub-install.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    let run_upgrade = || {
        nebula_cmd()
            .args(["upgrade", "--force"])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
            .env("NEBULA_INSTALL_URL", format!("file://{}", script.display()))
            .output()
            .unwrap()
    };

    // A live terminal PTY keeps the daemon alive through the upgrade.
    let out = run_upgrade();
    assert!(
        out.status.success(),
        "upgrade failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("1 live session"),
        "expected live-session note, got: {stdout}"
    );
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "daemon must keep running while sessions are live"
    );

    // Exit the shell; the daemon marks the terminal dead and is now idle.
    let sref = SessionRef::Terminal(term_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref,
            data: b"exit\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted { entity: Entity::Terminal(t) }
                    if t.id == term_id && !t.alive
            )
        })
    })
    .await;

    let out = run_upgrade();
    assert!(
        out.status.success(),
        "idle upgrade failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("no live sessions"),
        "expected idle-shutdown note, got: {stdout}"
    );
    wait_for_exit(&mut daemon);
}

/// AddProject with `create_missing` makes the directory and `git init`s it;
/// with `git_init_on_create: false` in config.json the directory is still
/// created but adding fails (not a git repository).
#[tokio::test]
async fn add_project_creates_missing_dir_and_inits() {
    let env = TestEnv::new();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;

    let new_dir = env.tmp.path().join("brand-new-project");
    assert!(!new_dir.exists());
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: new_dir.clone(),
            name: None,
            create_missing: true,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 1).is_some()
    })
    .await;
    assert!(
        matches!(
            find_ack(&events, 1),
            Some(ServerEvent::Ack {
                created: Some(EntityId::Project(_)),
                ..
            })
        ),
        "AddProject with create_missing failed: {events:#?}"
    );
    assert!(new_dir.join(".git").is_dir(), "git init ran in the new dir");

    // Opt out of git init via config: the dir is created, the add errors.
    std::fs::write(
        env.tmp.path().join("data").join("config.json"),
        r#"{"git_init_on_create": false}"#,
    )
    .unwrap();
    let bare_dir = env.tmp.path().join("bare-new-project");
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 2,
            path: bare_dir.clone(),
            name: None,
            create_missing: true,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&events, 2), Some(ServerEvent::Error { .. })),
        "expected not-a-git-repo error: {events:#?}"
    );
    assert!(bare_dir.is_dir(), "dir created even without git init");
    assert!(!bare_dir.join(".git").exists(), "git init skipped");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A bare repo standing in for the repository a git hook or `git rebase -x`
/// exports through GIT_DIR.
fn decoy_git_dir(tmp: &Path) -> PathBuf {
    let decoy = tmp.join("decoy.git");
    std::fs::create_dir_all(tmp).unwrap();
    let ok = std::process::Command::new("git")
        .args(["init", "--bare", "-q"])
        .arg(&decoy)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git init --bare decoy failed");
    decoy
}

/// Every path under `dir` with its contents: a stray git command adds
/// objects, refs, worktrees or config lines, and any of those changes this.
fn tree_fingerprint(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push((path.clone(), std::fs::read(&path).unwrap()));
            }
        }
    }
    out.sort();
    out
}

/// Reruns one test of this binary as a child with `envs` set; true when it
/// passed, and its stdout.
fn rerun_this_binary(test: &str, envs: &[(&str, &std::ffi::OsStr)]) -> (bool, String) {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact"])
        .envs(envs.iter().copied())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.success() && stdout.contains("1 passed"), stdout)
}

/// The incident this guards: run under `git rebase -x` in a linked worktree,
/// the test git helpers inherited GIT_DIR and committed, branched and pushed
/// in the real repository. Reruns a test that inits, commits, branches and
/// adds worktrees, with GIT_* pointing at a decoy, and checks the decoy.
#[test]
fn git_helpers_ignore_an_inherited_git_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let decoy = decoy_git_dir(tmp.path());
    let before = tree_fingerprint(&decoy);
    let (passed, stdout) = rerun_this_binary(
        "external_worktrees_are_adopted_and_dropped",
        &[
            ("GIT_DIR", decoy.as_os_str()),
            ("GIT_WORK_TREE", tmp.path().as_os_str()),
            ("GIT_INDEX_FILE", decoy.join("index").as_os_str()),
        ],
    );
    assert!(
        tree_fingerprint(&decoy) == before,
        "the test reached the inherited GIT_DIR:\n{stdout}"
    );
    assert!(passed, "rerun failed:\n{stdout}");
}

/// A global config, one injected through GIT_CONFIG_COUNT, or a template
/// config that `git init` and `git clone` copy into each new repo, whose
/// remote.origin.pushurl names another repo must not receive a test's push.
#[test]
fn git_helpers_ignore_the_callers_git_config() {
    let tmp = tempfile::tempdir().unwrap();
    let global_decoy = decoy_git_dir(&tmp.path().join("global"));
    let injected_decoy = decoy_git_dir(&tmp.path().join("injected"));
    let template_decoy = decoy_git_dir(&tmp.path().join("template"));
    let template = tmp.path().join("template-dir");
    std::fs::create_dir_all(&template).unwrap();
    std::fs::write(
        template.join("config"),
        format!(
            "[remote \"origin\"]\n\tpushurl = {}\n",
            template_decoy.display()
        ),
    )
    .unwrap();
    let global = tmp.path().join("gitconfig");
    std::fs::write(
        &global,
        format!(
            "[remote \"origin\"]\n\tpushurl = {}\n",
            global_decoy.display()
        ),
    )
    .unwrap();
    let before = (
        tree_fingerprint(&global_decoy),
        tree_fingerprint(&injected_decoy),
        tree_fingerprint(&template_decoy),
    );
    let (passed, stdout) = rerun_this_binary(
        "checkout_ff_moves_every_sibling_worktree_of_one_repo",
        &[
            ("GIT_CONFIG_GLOBAL", global.as_os_str()),
            ("GIT_CONFIG_COUNT", "1".as_ref()),
            ("GIT_CONFIG_KEY_0", "remote.origin.pushurl".as_ref()),
            ("GIT_CONFIG_VALUE_0", injected_decoy.as_os_str()),
            ("GIT_TEMPLATE_DIR", template.as_os_str()),
        ],
    );
    assert!(
        tree_fingerprint(&global_decoy) == before.0,
        "a push followed the global config:\n{stdout}"
    );
    assert!(
        tree_fingerprint(&injected_decoy) == before.1,
        "a push followed the injected config:\n{stdout}"
    );
    assert!(
        tree_fingerprint(&template_decoy) == before.2,
        "a push followed the template config:\n{stdout}"
    );
    assert!(passed, "rerun failed:\n{stdout}");
}

/// A daemon started from a git hook inherits its GIT_DIR; its own git calls
/// and its PTYs drop it, and keep the user's GIT_CONFIG_* settings.
#[tokio::test]
async fn daemon_drops_an_inherited_git_dir_and_keeps_git_config() {
    let env = TestEnv::new();
    let decoy = decoy_git_dir(env.tmp.path());
    let before = tree_fingerprint(&decoy);
    let decoy_env = decoy.to_string_lossy().into_owned();
    let mut daemon = env.spawn_daemon_with(
        "/bin/sh",
        &[
            ("GIT_DIR", &decoy_env),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "init.defaultBranch"),
            ("GIT_CONFIG_VALUE_0", "from-env-config"),
        ],
    );

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let new_dir = env.tmp.path().join("brand-new-project");
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: new_dir.clone(),
            name: None,
            create_missing: true,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        matches!(find_ack(evs, 1), Some(ServerEvent::Error { .. }))
            || evs.iter().any(|e| {
                matches!(
                    e,
                    ServerEvent::EntityUpserted {
                        entity: Entity::Worktree(w)
                    } if w.is_main
                )
            })
    })
    .await;
    assert!(
        !matches!(find_ack(&events, 1), Some(ServerEvent::Error { .. })),
        "AddProject failed: {events:#?}"
    );
    let main_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.is_main => Some(w.clone()),
            _ => None,
        })
        .expect("main worktree upsert");
    assert_eq!(
        main_worktree.branch, "from-env-config",
        "the daemon's git init read GIT_CONFIG_*"
    );

    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            expected_branch: None,
            req_id: 2,
            worktree: main_worktree.id.clone(),
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let Some(ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    }) = find_ack(&events, 2)
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let sref = SessionRef::Terminal(term_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref,
            data: b"echo \"pty:$GIT_CONFIG_VALUE_0:${GIT_DIR-none}:\"\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains("pty:from-env-config:none:")
    })
    .await;
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);

    assert!(
        tree_fingerprint(&decoy) == before,
        "the daemon's git reached the inherited GIT_DIR"
    );
}

/// Subscribe + AddProject boilerplate; returns the main worktree row.
async fn add_project_get_main_worktree(c: &mut UnixStream, repo: &Path) -> nebula_core::Worktree {
    write_frame(c, &ClientRequest::Subscribe).await.unwrap();
    read_events_until(c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    write_frame(
        c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.to_path_buf(),
            name: None,
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(c, Duration::from_secs(5), |evs| {
        find_ack(evs, 1).is_some()
            && evs.iter().any(|e| {
                matches!(
                    e,
                    ServerEvent::EntityUpserted {
                        entity: Entity::Worktree(w)
                    } if w.is_main
                )
            })
    })
    .await;
    events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.is_main => Some(w.clone()),
            _ => None,
        })
        .expect("main worktree upsert")
}

/// PrewarmAgent boots the CLI while the user is "typing the name"; the
/// following CreateAgent must adopt that already-running PTY (its slow boot
/// output is already in scrollback) and replay the hooks it fired before the
/// row existed (SessionStart → stored resume session id).
#[tokio::test]
async fn prewarmed_session_is_adopted_by_create_agent() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    // Stand-in agent CLI with a deliberately slow boot: posts SessionStart
    // (like claude does), sleeps, prints a marker, then becomes a shell. If
    // adoption works, the marker is in scrollback the moment we attach; a
    // cold spawn at CreateAgent time couldn't print it for another 3s.
    let script = env.tmp.path().join("slow-agent.sh");
    std::fs::write(
        &script,
        concat!(
            "#!/bin/sh\n",
            "echo $$ >> \"$(dirname \"$0\")/warm-pids\"\n",
            "curl -sS -m 3 -X POST -H \"Authorization: Bearer $NEBULA_API_TOKEN\" \\\n",
            "  -H 'Content-Type: application/json' -d '{\"session_id\":\"warm-sid-99\"}' \\\n",
            "  \"$NEBULA_API_URL/api/hooks/claude?agentId=$NEBULA_AGENT_ID&hookEvent=SessionStart\" \\\n",
            "  >/dev/null 2>&1\n",
            "sleep 3\n",
            "echo PREWARM_READY\n",
            "echo $$ >> \"$(dirname \"$0\")/warm-ready\"\n",
            "exec /bin/sh\n",
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    let prewarm = ClientRequest::PrewarmAgent {
        worktree: worktree.id.clone(),
        kind: AgentKind::Claude,
        model: None,
        effort: None,
    };
    // Kind picked — warm the CLI. No reply expected.
    write_frame(&mut c, &prewarm).await.unwrap();
    warm_boots_finished(&env, 1).await;
    let branch = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["branch", "warm-blocked"])
        .status()
        .unwrap();
    assert!(branch.success());
    write_frame(
        &mut c,
        &ClientRequest::ResolveBranchCheckout {
            req_id: 901,
            project: worktree.project_id.clone(),
            branch: "warm-blocked".into(),
        },
    )
    .await
    .unwrap();
    let switched = read_events_until(&mut c, Duration::from_secs(10), |e| {
        find_ack(e, 901).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&switched, 901), Some(ServerEvent::Ack { .. })),
        "{switched:?}"
    );
    assert!(!repo.with_file_name("repo-worktrees").exists());
    let head = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["branch", "--show-current"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "warm-blocked");
    let pids = std::fs::read_to_string(env.tmp.path().join("warm-pids")).unwrap();
    let stopped = pids.lines().next().unwrap();
    let alive = std::process::Command::new("kill")
        .args(["-0", stopped])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(!alive.success(), "the switch stopped the warm PTY");

    write_frame(&mut c, &prewarm).await.unwrap();
    warm_boots_finished(&env, 2).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "warm-agent".into(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    // Attach: the boot marker must already be there (window far shorter
    // than the script's 3s boot, so a cold spawn cannot pass).
    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 100,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(2), |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains("PREWARM_READY")
    })
    .await;
    drop(events);

    // The adopted PTY is interactive.
    let marker = "adopted_marker_7731";
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: format!("echo {marker}\n").into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        String::from_utf8_lossy(&collected_output(evs))
            .matches(marker)
            .count()
            >= 2
    })
    .await;

    // The SessionStart the warm CLI posted before the row existed was
    // buffered and replayed: the agent row carries the resume session id.
    let mut c2 = connect(&env.sock()).await;
    handshake(&mut c2).await;
    write_frame(&mut c2, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c2, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let ServerEvent::Snapshot { agents, .. } = &events[0] else {
        panic!("expected snapshot");
    };
    let agent = agents.iter().find(|a| a.id == agent_id).expect("agent row");
    assert_eq!(agent.name, "warm-agent");
    assert!(agent.alive, "adopted session is live");
    assert_eq!(
        agent.session_id.as_deref(),
        Some("warm-sid-99"),
        "buffered SessionStart replayed at adoption"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A prewarmed CLI that dies immediately (the "claude/codex not installed"
/// shape) must not poison creation: CreateAgent quietly falls back to a
/// fresh spawn and still succeeds.
#[tokio::test]
async fn dead_prewarm_falls_back_to_cold_spawn() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let script = env.tmp.path().join("dying-agent.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\necho $$ > \"$(dirname \"$0\")/dying-pid\"\nexit 127\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::PrewarmAgent {
            worktree: worktree.id.clone(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
        },
    )
    .await
    .unwrap();
    let pidfile = env.tmp.path().join("dying-pid");
    let warm = read_pidfile(&pidfile).await;
    let unregistered = poll_until(Duration::from_secs(5), async || {
        std::fs::read_to_string(env.daemon_log())
            .ok()?
            .contains("session exited")
            .then_some(())
    })
    .await;
    assert!(
        unregistered.is_some(),
        "the daemon never dropped the warm spawn"
    );

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "fallback-agent".into(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    assert!(
        matches!(
            find_ack(&events, 2),
            Some(ServerEvent::Ack {
                created: Some(EntityId::Agent(_)),
                ..
            })
        ),
        "CreateAgent must survive a dead prewarm: {events:#?}"
    );
    let cold = poll_until(Duration::from_secs(5), async || {
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .ok()?
            .trim()
            .parse()
            .ok()?;
        (pid != warm).then_some(pid)
    })
    .await;
    assert!(
        cold.is_some(),
        "CreateAgent adopted the dead warm spawn instead of spawning cold"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// `kill -0` liveness probe (also true for an unreaped zombie).
/// An agent CLI that isn't installed must be refused up front. Before this
/// check the create "succeeded": the login shell printed `command not found`
/// into a PTY that died at once, leaving a dead session row indistinguishable
/// from a fresh one.
#[tokio::test]
async fn create_agent_refuses_when_the_cli_is_not_installed() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let shell = env.blind_shell();
    let mut daemon = env.spawn_daemon_with_shell(&shell);

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    for (req_id, kind, want) in [
        (10u64, AgentKind::Claude, "claude"),
        (11, AgentKind::Codex, "codex"),
        // Cursor's binary is `cursor-agent`; the message must name that, not
        // the kind, or the user goes looking for the wrong thing to install.
        (12, AgentKind::Cursor, "cursor-agent"),
        (13, AgentKind::Pi, "pi"),
    ] {
        write_frame(
            &mut c,
            &ClientRequest::CreateAgent {
                expected_branch: None,
                req_id,
                worktree: worktree.id.clone(),
                name: format!("agent-{req_id}"),
                kind,
                model: None,
                effort: None,
                auto_title: false,
                prompt: None,
                writer: WriterClaim::Off,
                spawned_by: None,
                code_mode_off: false,
                card: None,
                role: None,
                dispatch: None,
                spawned_by_host: None,
                client_request_id: None,
            },
        )
        .await
        .unwrap();
        let events = read_events_until(&mut c, Duration::from_secs(20), |evs| {
            evs.iter().any(|e| {
                matches!(e, ServerEvent::Error { req_id: Some(r), .. } if *r == req_id)
                    || matches!(e, ServerEvent::Ack { req_id: r, .. } if *r == req_id)
            })
        })
        .await;
        let message = events
            .iter()
            .find_map(|e| match e {
                ServerEvent::Error {
                    req_id: Some(r),
                    message,
                } if *r == req_id => Some(message.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{kind:?} create must be refused, got: {events:#?}"));
        assert!(
            message.starts_with(&format!("{want} was not found on your PATH")),
            "{kind:?}: {message}"
        );
    }

    // And no half-created rows left behind in the Sessions column.
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let agents = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::Snapshot { agents, .. } => Some(agents.clone()),
            _ => None,
        })
        .expect("snapshot");
    assert!(agents.is_empty(), "refused creates left rows: {agents:#?}");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// The mirror of the refusal: when the CLI *is* on the login shell's PATH the
/// check must stay out of the way — guards against the probe being so strict
/// (or so slow) that it blocks legitimate creates.
#[tokio::test]
async fn create_agent_succeeds_when_the_cli_is_on_the_login_shell_path() {
    let env = TestEnv::new();
    let repo = env.make_repo();

    // A stub `claude` that just sits there, reachable only via this shell.
    let bin = env.tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("claude");
    std::fs::write(&stub, "#!/bin/sh\nsleep 60\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let shell = env.tmp.path().join("seeing-shell.sh");
    std::fs::write(
        &shell,
        format!(
            "#!/bin/sh\nPATH={}:/usr/bin:/bin\nexport PATH\nexec /bin/sh -c \"$4\"\n",
            bin.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut daemon = env.spawn_daemon_with_shell(&shell);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id: 7,
            worktree: worktree.id.clone(),
            name: "real-agent".into(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(20), |evs| {
        find_ack(evs, 7).is_some()
            || evs.iter().any(|e| {
                matches!(
                    e,
                    ServerEvent::Error {
                        req_id: Some(7),
                        ..
                    }
                )
            })
    })
    .await;
    assert!(
        matches!(
            find_ack(&events, 7),
            Some(ServerEvent::Ack {
                created: Some(EntityId::Agent(_)),
                ..
            })
        ),
        "an installed CLI must still create: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

fn pid_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

async fn wait_pid_dead(pid: i32, timeout: Duration, what: &str) {
    let dead = poll_until(timeout, async || (!pid_alive(pid)).then_some(())).await;
    assert!(
        dead.is_some(),
        "{what} (pid {pid}) still running after {timeout:?}"
    );
}

/// Events up to the idle reap of an unwatched agent created now. Its stamp
/// postdates every sweep that already ran, so its reap comes from a later
/// sweep, and the broadcast keeps order: whatever those sweeps reaped arrives
/// before it.
async fn read_events_until_a_later_sweep(
    c: &mut UnixStream,
    worktree: &nebula_core::WorktreeId,
    req_id: u64,
) -> Vec<ServerEvent> {
    write_frame(
        c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id,
            worktree: worktree.clone(),
            name: format!("sentinel-{req_id}"),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    read_events_until(c, Duration::from_secs(10), |evs| {
        let Some(ServerEvent::Ack {
            created: Some(EntityId::Agent(sentinel)),
            ..
        }) = find_ack(evs, req_id)
        else {
            return false;
        };
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if &a.id == sentinel && !a.alive)
        })
    })
    .await
}

async fn create_agent_get_id(
    c: &mut UnixStream,
    worktree: &nebula_core::WorktreeId,
    name: &str,
    req_id: u64,
) -> nebula_core::AgentId {
    create_heartbeat_agent(c, worktree, name, req_id, AgentKind::Claude, None).await
}

async fn create_heartbeat_agent(
    c: &mut UnixStream,
    worktree: &nebula_core::WorktreeId,
    name: &str,
    req_id: u64,
    kind: AgentKind,
    spawned_by: Option<nebula_core::AgentId>,
) -> nebula_core::AgentId {
    write_frame(
        c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id,
            worktree: worktree.clone(),
            name: name.into(),
            kind,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(c, Duration::from_secs(5), |evs| {
        find_ack(evs, req_id).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(id)),
        ..
    } = find_ack(&events, req_id).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    id.clone()
}

/// Poll a pidfile the fake agent writes on boot.
async fn read_pidfile(path: &Path) -> i32 {
    poll_until(Duration::from_secs(5), async || {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    })
    .await
    .unwrap_or_else(|| panic!("pidfile {path:?} never appeared"))
}

/// The slow fake agent appends a line to `warm-ready` once its boot is done.
async fn warm_boots_finished(env: &TestEnv, boots: usize) {
    let ready = env.tmp.path().join("warm-ready");
    let finished = poll_until(Duration::from_secs(10), async || {
        let lines = std::fs::read_to_string(&ready)
            .unwrap_or_default()
            .lines()
            .count();
        (lines >= boots).then_some(())
    })
    .await;
    assert!(finished.is_some(), "warm boot {boots} never finished");
}

/// Archiving or deleting an agent must kill its CLI process — sessions must
/// not keep burning memory/CPU once the user has put them away.
#[tokio::test]
async fn archive_and_delete_kill_the_agent_process() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let pid_dir = env.tmp.path().join("pids");
    std::fs::create_dir_all(&pid_dir).unwrap();
    // Stand-in CLI: record the pid, then exec into a long sleep (same pid).
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > '{}'/$NEBULA_AGENT_ID.pid\nexec sleep 600\n",
            pid_dir.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    let a1 = create_agent_get_id(&mut c, &worktree.id, "to-archive", 2).await;
    let a2 = create_agent_get_id(&mut c, &worktree.id, "to-delete", 3).await;
    let pid1 = read_pidfile(&pid_dir.join(format!("{}.pid", a1.0))).await;
    let pid2 = read_pidfile(&pid_dir.join(format!("{}.pid", a2.0))).await;
    assert!(pid_alive(pid1) && pid_alive(pid2), "fake CLIs should be up");

    // ---- archive kills the CLI and broadcasts archived + not-alive ----
    write_frame(
        &mut c,
        &ClientRequest::ArchiveAgent {
            req_id: 4,
            id: a1.clone(),
        },
    )
    .await
    .unwrap();
    // The Ack and the EntityUpserted broadcast race on the client stream —
    // wait for both.
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 4).is_some()
            && evs.iter().any(|e| {
                matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                    if a.id == a1 && a.archived)
            })
    })
    .await;
    let archived = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Agent(a),
            } if a.id == a1 && a.archived => Some(a.clone()),
            _ => None,
        })
        .expect("archive upsert");
    assert!(
        !archived.alive,
        "archived agent should not be alive: {archived:?}"
    );
    wait_pid_dead(pid1, Duration::from_secs(5), "archived agent CLI").await;
    assert!(pid_alive(pid2), "the other agent must be untouched");

    // ---- delete kills the CLI too ----
    write_frame(
        &mut c,
        &ClientRequest::DeleteAgent {
            req_id: 5,
            id: a2.clone(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 5).is_some()
            && evs
                .iter()
                .any(|e| matches!(e, ServerEvent::EntityRemoved { id: EntityId::Agent(id) } if *id == a2))
    })
    .await;
    wait_pid_dead(pid2, Duration::from_secs(5), "deleted agent CLI").await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A wedged CLI that ignores SIGHUP still gets cleared on archive: the kill
/// watchdog SIGKILLs its whole process group (grandchildren included) after
/// the grace period.
#[tokio::test]
async fn archive_sigkills_an_agent_that_ignores_sighup() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let dir = env.tmp.path().to_path_buf();
    // HUP-immune stand-in with a background child; `trap '' HUP` is inherited
    // by `sleep`, so neither dies from the polite signal alone.
    let script = dir.join("stubborn-agent.sh");
    std::fs::write(
        &script,
        format!(
            concat!(
                "#!/bin/sh\n",
                "trap '' HUP\n",
                "echo $$ > '{d}/agent.pid'\n",
                "sleep 600 &\n",
                "echo $! > '{d}/child.pid'\n",
                "wait\n",
            ),
            d = dir.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "stubborn".into(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();
    let shell_pid = read_pidfile(&dir.join("agent.pid")).await;
    let child_pid = read_pidfile(&dir.join("child.pid")).await;

    write_frame(
        &mut c,
        &ClientRequest::ArchiveAgent {
            req_id: 3,
            id: agent_id,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 3).is_some()
    })
    .await;
    // SIGHUP alone can't clear these; the ~3s watchdog escalation must.
    wait_pid_dead(shell_pid, Duration::from_secs(10), "HUP-immune agent CLI").await;
    wait_pid_dead(child_pid, Duration::from_secs(10), "agent CLI's grandchild").await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// PrewarmWorktreeSessions is a retired request: the daemon still accepts
/// it from older clients but boots nothing, so a dead session stays dead.
#[tokio::test]
async fn prewarm_worktree_sessions_boots_nothing() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            expected_branch: None,
            req_id: 2,
            worktree: worktree.id.clone(),
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let term_id = term_id.clone();

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    let mut daemon2 = env.spawn_daemon();
    let mut c2 = connect(&env.sock()).await;
    handshake(&mut c2).await;
    write_frame(
        &mut c2,
        &ClientRequest::PrewarmWorktreeSessions {
            worktree: worktree.id.clone(),
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut c2,
        &ClientRequest::RenameTerminal {
            req_id: 3,
            id: term_id.clone(),
            name: "still-dead".into(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c2, Duration::from_secs(5), |evs| {
        find_ack(evs, 3).is_some()
    })
    .await;

    let mut c3 = connect(&env.sock()).await;
    handshake(&mut c3).await;
    write_frame(&mut c3, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c3, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let Some(ServerEvent::Snapshot { terminals, .. }) = events
        .iter()
        .find(|e| matches!(e, ServerEvent::Snapshot { .. }))
    else {
        panic!("expected snapshot");
    };
    let term = terminals
        .iter()
        .find(|t| t.id == term_id)
        .expect("terminal row");
    assert!(
        !term.alive,
        "the retired prewarm booted a session: {term:#?}"
    );

    write_frame(&mut c3, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon2);
}

/// The idle reaper kills sessions in worktrees no client is looking at once
/// they age past `session_idle_timeout` — but spares terminals with a
/// command still running, and never touches an attached session no matter
/// how long it idles. A reaped agent revives on the next attach.
#[tokio::test]
async fn idle_sessions_reap_unwatched_but_spare_busy_and_attached() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    env.write_config(r#"{"session_idle_timeout": "2s"}"#);
    let mut daemon = env.spawn_daemon_with("/bin/sh", &[("NEBULA_IDLE_REAP_MS", "200")]);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "idler".into(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            expected_branch: None,
            req_id: 3,
            worktree: worktree.id.clone(),
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 3).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 3).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let term_id = term_id.clone();

    // A pinned agent: idle and unwatched like the idler, but marked "never
    // kill" (schedules and loops are invisible to the status
    // machine, so pinning is the user's protection).
    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id: 4,
            worktree: worktree.id.clone(),
            name: "keeper".into(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 4).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(pinned_id)),
        ..
    } = find_ack(&events, 4).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let pinned_id = pinned_id.clone();
    write_frame(
        &mut c,
        &ClientRequest::SetAgentPinned {
            req_id: 5,
            id: pinned_id.clone(),
            pinned: true,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 5).is_some()
    })
    .await;

    // Give the terminal a running command, then stop looking at anything.
    let term_sref = SessionRef::Terminal(term_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: term_sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: term_sref.clone(),
            data: b"sleep 30\n".to_vec(),
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Detach {
            session: term_sref.clone(),
        },
    )
    .await
    .unwrap();

    // Unwatched: the idle agent is reaped after ~2s…
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && !a.alive)
        })
    })
    .await;
    // …while the terminal's sleep and the keeper's pin keep them alive.
    let term_reaped = |evs: &[ServerEvent]| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Terminal(t) }
                if t.id == term_id && !t.alive)
        })
    };
    let pinned_reaped = |evs: &[ServerEvent]| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == pinned_id && !a.alive)
        })
    };
    assert!(!term_reaped(&events), "busy terminal spared: {events:#?}");
    assert!(!pinned_reaped(&events), "pinned agent spared: {events:#?}");

    // Attaching revives the agent; an attached session then idles forever.
    let agent_sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: agent_sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.alive)
        })
    })
    .await;
    let mut events = read_events_until_a_later_sweep(&mut c, &worktree.id, 6).await;
    events.extend(read_events_until_a_later_sweep(&mut c, &worktree.id, 7).await);
    assert!(
        !events.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && !a.alive)
        }),
        "attached agent never reaped: {events:#?}"
    );
    assert!(
        !term_reaped(&events),
        "busy terminal still spared: {events:#?}"
    );
    assert!(
        !pinned_reaped(&events),
        "pinned agent still spared: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// "In view" is the attached session, not its whole worktree: workers pile
/// up on the primary, so a sibling the user isn't attached to is reaped once
/// it idles past the timeout while the attached one stays up.
#[tokio::test]
async fn idle_reaper_kills_unattached_sibling_on_viewed_worktree() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    env.write_config(r#"{"session_idle_timeout": "2s"}"#);
    let mut daemon = env.spawn_daemon_with("/bin/sh", &[("NEBULA_IDLE_REAP_MS", "200")]);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    let mut ids = Vec::new();
    for (req_id, name) in [(2, "watched"), (3, "sibling")] {
        write_frame(
            &mut c,
            &ClientRequest::CreateAgent {
                expected_branch: None,
                req_id,
                worktree: worktree.id.clone(),
                name: name.into(),
                kind: AgentKind::Claude,
                model: None,
                effort: None,
                auto_title: false,
                prompt: None,
                writer: WriterClaim::Off,
                spawned_by: None,
                code_mode_off: false,
                card: None,
                role: None,
                dispatch: None,
                spawned_by_host: None,
                client_request_id: None,
            },
        )
        .await
        .unwrap();
        let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
            find_ack(evs, req_id).is_some()
        })
        .await;
        let ServerEvent::Ack {
            created: Some(EntityId::Agent(id)),
            ..
        } = find_ack(&events, req_id).unwrap()
        else {
            panic!("CreateAgent failed: {events:#?}");
        };
        ids.push(id.clone());
    }
    let (watched_id, sibling_id) = (ids[0].clone(), ids[1].clone());

    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: SessionRef::Agent(watched_id.clone()),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();

    let reaped = |evs: &[ServerEvent], id: &nebula_core::AgentId| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if &a.id == id && !a.alive)
        })
    };
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        reaped(evs, &sibling_id)
    })
    .await;
    assert!(
        !reaped(&events, &watched_id),
        "attached agent never reaped: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A finished agent waiting on a background command keeps its PTY: agent
/// CLIs run each command as a `<shell> -c` child (Claude's Bash and Monitor
/// tools, Codex's exec), and reaping would kill the command with it. A
/// finished agent whose only children are permanent helpers (MCP servers,
/// caffeinate) is still reaped.
#[tokio::test]
async fn idle_reaper_spares_finished_agent_with_background_command() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    env.write_config(r#"{"session_idle_timeout": "2s"}"#);
    let mut daemon = env.spawn_daemon_with("/bin/sh", &[("NEBULA_IDLE_REAP_MS", "200")]);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let waiting_id = create_agent_get_id(&mut c, &worktree.id, "waiting", 2).await;
    let helpers_id = create_agent_get_id(&mut c, &worktree.id, "helpers", 3).await;

    for (id, child) in [
        (&waiting_id, "sh -c 'sleep 30; true' &\n"),
        (&helpers_id, "sleep 30 &\n"),
    ] {
        attach_agent(&mut c, id).await;
        emit_progress(&mut c, id, "3", nebula_core::AgentStatus::Running).await;
        emit_progress(&mut c, id, "0", nebula_core::AgentStatus::Finished).await;
        write_frame(
            &mut c,
            &ClientRequest::Input {
                session: SessionRef::Agent(id.clone()),
                data: child.as_bytes().to_vec(),
            },
        )
        .await
        .unwrap();
        write_frame(
            &mut c,
            &ClientRequest::Detach {
                session: SessionRef::Agent(id.clone()),
            },
        )
        .await
        .unwrap();
    }

    let reaped = |evs: &[ServerEvent], id: &nebula_core::AgentId| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if &a.id == id && !a.alive)
        })
    };
    let mut events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        reaped(evs, &helpers_id)
    })
    .await;
    assert!(
        reaped(&events, &helpers_id),
        "agent with only a helper child reaped: {events:#?}"
    );
    events.extend(read_events_until_a_later_sweep(&mut c, &worktree.id, 4).await);
    assert!(
        !reaped(&events, &waiting_id),
        "agent with a background command spared: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

#[tokio::test]
async fn claude_agent_stays_running_while_its_background_command_runs() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon_with("/bin/sh", &[("NEBULA_STATUS_TICK_MS", "200")]);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let id = create_agent_get_id(&mut c, &worktree.id, "waiting", 2).await;
    attach_agent(&mut c, &id).await;
    emit_progress(&mut c, &id, "3", nebula_core::AgentStatus::Running).await;
    for line in ["sh -c 'sleep 4; true' &\n", "printf '\\033]9;4;0;\\007'\n"] {
        write_frame(
            &mut c,
            &ClientRequest::Input {
                session: SessionRef::Agent(id.clone()),
                data: line.as_bytes().to_vec(),
            },
        )
        .await
        .unwrap();
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "the asserted value is a lower bound: no Finished before the command's 4s plus the 15s grace"
    )]
    let turn_ended = std::time::Instant::now();

    let finished = |evs: &[ServerEvent]| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status, .. }
                if agent == &id && *status == nebula_core::AgentStatus::Finished)
        })
    };
    let events = read_events_until(&mut c, Duration::from_secs(40), finished).await;
    assert!(
        turn_ended.elapsed() >= Duration::from_secs(4) + nebula_daemon::status::COMMAND_GRACE,
        "finished only after the command exited plus the grace, got {:?}: {events:#?}",
        turn_ended.elapsed()
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A reaped agent keeps its last screen: ReadSession serves the saved text,
/// marked stale, instead of "not running".
#[tokio::test]
async fn read_session_serves_the_last_screen_of_a_reaped_agent() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    env.write_config(r#"{"session_idle_timeout": "2s"}"#);
    let mut daemon = env.spawn_daemon_with("/bin/sh", &[("NEBULA_IDLE_REAP_MS", "200")]);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let agent_id = create_agent_get_id(&mut c, &worktree.id, "worker", 2).await;
    let sref = SessionRef::Agent(agent_id.clone());

    let marker = "nebula_reaped_screen_marker";
    {
        let mut viewer = connect(&env.sock()).await;
        handshake(&mut viewer).await;
        write_frame(
            &mut viewer,
            &ClientRequest::Attach {
                session: sref.clone(),
                from_seq: None,
                cols: 80,
                rows: 24,
            },
        )
        .await
        .unwrap();
        write_frame(
            &mut viewer,
            &ClientRequest::Input {
                session: sref.clone(),
                data: format!("echo {marker}\n").into_bytes(),
            },
        )
        .await
        .unwrap();
        read_events_until(&mut viewer, Duration::from_secs(5), |evs| {
            String::from_utf8_lossy(&collected_output(evs))
                .matches(marker)
                .count()
                >= 2
        })
        .await;
    }

    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && !a.alive)
        })
    })
    .await;

    write_frame(
        &mut c,
        &ClientRequest::ReadSession {
            req_id: 9,
            session: sref.clone(),
            lines: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 9).is_some()
            || evs
                .iter()
                .any(|e| matches!(e, ServerEvent::SessionText { req_id: 9, .. }))
    })
    .await;
    let text = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionText {
                req_id: 9, text, ..
            } => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("reaped agent has no saved screen: {events:#?}"));
    assert!(text.contains(marker), "saved screen has the echo: {text:?}");
    assert!(
        text.lines()
            .next()
            .is_some_and(|l| l.contains("not running")),
        "saved screen is marked stale: {text:?}"
    );
    let cli = nebula_cmd()
        .args(["agent", "read", "--project", "repo", "--", "worker"])
        .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
        .output()
        .unwrap();
    assert!(
        cli.status.success(),
        "`nebula agent read` on a reaped agent: {cli:?}"
    );
    assert!(
        String::from_utf8_lossy(&cli.stdout).contains(marker),
        "`nebula agent read` prints the saved screen: {cli:?}"
    );

    write_frame(
        &mut c,
        &ClientRequest::DeleteAgent {
            req_id: 10,
            id: agent_id.clone(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 10).is_some()
    })
    .await;
    write_frame(
        &mut c,
        &ClientRequest::ReadSession {
            req_id: 11,
            session: sref.clone(),
            lines: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 11).is_some()
            || evs
                .iter()
                .any(|e| matches!(e, ServerEvent::SessionText { req_id: 11, .. }))
    })
    .await;
    assert!(
        matches!(find_ack(&events, 11), Some(ServerEvent::Error { .. })),
        "a deleted agent's saved screen is gone: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// ReadSession renders a live session's ring to plain text daemon-side
/// (`nebula agent read`): the marker echoed into the PTY comes back in
/// SessionText, `lines` tails it, and a session with no live PTY errors.
#[tokio::test]
async fn read_session_returns_screen_text() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 1).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&events, 1), Some(ServerEvent::Ack { .. })),
        "AddProject failed: {events:#?}"
    );

    // The main worktree upsert goes to subscribers only; fetch it from the
    // snapshot instead (same as the kitty test).
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let worktree_id = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::Snapshot { worktrees, .. } => {
                worktrees.iter().find(|w| w.is_main).map(|w| w.id.clone())
            }
            _ => None,
        })
        .expect("snapshot has the main worktree");

    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            expected_branch: None,
            req_id: 2,
            worktree: worktree_id,
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let sref = SessionRef::Terminal(term_id.clone());

    // Attach spawns the PTY; echo a marker through it.
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    let marker = "nebula_read_session_marker";
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: format!("echo {marker}\n").into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        String::from_utf8_lossy(&collected_output(evs))
            .matches(marker)
            .count()
            >= 2
    })
    .await;

    // The rendered text carries the marker; a 1-line tail is 1 line.
    write_frame(
        &mut c,
        &ClientRequest::ReadSession {
            req_id: 3,
            session: sref.clone(),
            lines: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::SessionText { req_id: 3, .. }))
    })
    .await;
    let text = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionText {
                req_id: 3, text, ..
            } => Some(text.clone()),
            _ => None,
        })
        .unwrap();
    assert!(text.contains(marker), "screen text has the echo: {text:?}");

    write_frame(
        &mut c,
        &ClientRequest::ReadSession {
            req_id: 4,
            session: sref.clone(),
            lines: Some(1),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::SessionText { req_id: 4, .. }))
    })
    .await;
    let tail = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionText {
                req_id: 4, text, ..
            } => Some(text.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        tail.lines().count(),
        1,
        "lines:1 tails to one line: {tail:?}"
    );

    // A session with no live PTY answers with an Error, not a spawn.
    write_frame(
        &mut c,
        &ClientRequest::ReadSession {
            req_id: 5,
            session: SessionRef::Agent(nebula_core::AgentId("no-such-agent".into())),
            lines: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 5).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&events, 5), Some(ServerEvent::Error { .. })),
        "dead session should error: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

#[expect(
    clippy::disallowed_methods,
    reason = "the blocking wait on the daemon's exit; tests call it instead of sleeping"
)]
fn wait_for_exit(daemon: &mut std::process::Child) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match daemon.try_wait().unwrap() {
            Some(status) => {
                assert!(status.success(), "daemon exited with {status:?}");
                return;
            }
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50))
            }
            None => {
                let _ = daemon.kill();
                panic!("daemon did not exit after Shutdown");
            }
        }
    }
}

/// Poll the env dump the fake agent CLI writes on boot, returning the
/// NEBULA_* variables the real CLI's hooks (and `nebula rename`) would see.
async fn read_env_file(path: &Path) -> std::collections::HashMap<String, String> {
    poll_until(Duration::from_secs(5), async || {
        let map: std::collections::HashMap<String, String> = std::fs::read_to_string(path)
            .ok()?
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        (map.contains_key("NEBULA_API_URL") && map.contains_key("NEBULA_API_TOKEN")).then_some(map)
    })
    .await
    .unwrap_or_else(|| panic!("agent env dump {path:?} never appeared"))
}

/// Raw HTTP POST to the daemon's hook receiver, standing in for the curl
/// one-liner the installed hook runs; returns (status, body) — the body is
/// what the hook would pipe into the CLI's stdout.
async fn hook_post(port: u16, path_query: &str, token: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let payload = r#"{"session_id":"s1"}"#;
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let req = format!(
        "POST {path_query} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).to_string();
    let status: u16 = text.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

/// The whole auto-title loop over real processes: a default-named agent's
/// UserPromptSubmit hook response carries the titling instruction, the
/// `nebula rename` CLI (what the model runs) applies it exactly once and
/// broadcasts the new name, and afterwards the instruction stops and a
/// retitle attempt is declined without failing.
#[tokio::test]
async fn auto_title_instruction_and_rename_flow() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let env_dir = env.tmp.path().join("agent-env");
    std::fs::create_dir_all(&env_dir).unwrap();
    // Stand-in CLI: capture the NEBULA_* env its hooks would use, then park.
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nenv | grep '^NEBULA_' > '{}'/$NEBULA_AGENT_ID.env\nexec sleep 600\n",
            env_dir.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    // Created with the accepted default name → auto-title pending.
    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: None,
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "agent-1".into(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: true,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    let agent_env = read_env_file(&env_dir.join(format!("{}.env", agent_id.0))).await;
    let port: u16 = agent_env["NEBULA_API_URL"]
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let token = agent_env["NEBULA_API_TOKEN"].clone();
    let submit_path = format!(
        "/api/hooks/claude?agentId={}&hookEvent=UserPromptSubmit",
        agent_id.0
    );

    // First prompt on the untitled session: instruction rides the response.
    let (status, body) = hook_post(port, &submit_path, &token).await;
    assert_eq!(status, 200);
    assert_eq!(body, nebula_daemon::hooks::auto_title_injection());

    // The model obeys — `nebula rename` runs with the session's env.
    let out = nebula_cmd()
        .args(["rename", "Fix", "Login", "Redirect"])
        .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
        .env("NEBULA_AGENT_ID", &agent_id.0)
        .output()
        .unwrap();
    assert!(out.status.success(), "rename failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Fix Login Redirect"), "stdout: {stdout}");
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.name == "Fix Login Redirect")
        })
    })
    .await;

    // Titled now: the next prompt injects nothing.
    let (status, body) = hook_post(port, &submit_path, &token).await;
    assert_eq!((status, body.as_str()), (200, ""));

    // A repeat attempt is declined as a settled answer (exit 0), not a fault.
    let out = nebula_cmd()
        .args(["rename", "Another", "Title"])
        .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
        .env("NEBULA_AGENT_ID", &agent_id.0)
        .output()
        .unwrap();
    assert!(out.status.success(), "declined rename must exit 0: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("already has a title"), "stdout: {stdout}");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// `nebula worktree delete` — the CLI must go through the daemon's delete
/// flow so the git checkout and nebula's worktree row disappear together
/// (raw `git worktree remove` leaves a ghost row in the Worktrees panel).
#[tokio::test]
async fn worktree_delete_cli_removes_checkout_and_row() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let _main = add_project_get_main_worktree(&mut c, &repo).await;

    let run_cli = |args: &[&str]| {
        nebula_cmd()
            .args(args)
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .output()
            .unwrap()
    };

    let out = run_cli(&["worktree", "new", "scratch", "--project", "repo"]);
    assert!(out.status.success(), "worktree new failed: {out:?}");
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Worktree(w) }
                if w.branch == "scratch")
        })
    })
    .await;
    let path = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.branch == "scratch" => Some(w.path.clone()),
            _ => None,
        })
        .unwrap();
    assert!(path.exists(), "checkout should exist at {path:?}");

    let out = run_cli(&["worktree", "delete", "scratch", "--project", "repo"]);
    assert!(out.status.success(), "worktree delete failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"deleted\":true"), "stdout: {stdout}");
    read_events_until(&mut c, Duration::from_secs(10), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityRemoved {
                    id: EntityId::Worktree(_)
                }
            )
        })
    })
    .await;
    assert!(!path.exists(), "checkout should be gone from {path:?}");

    // The primary checkout is refused with a clear message.
    let out = run_cli(&["worktree", "delete", "main", "--project", "repo"]);
    assert!(!out.status.success(), "deleting main must fail: {out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("primary checkout"),
        "stderr should explain the refusal: {stderr}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A fresh checkout with the same package-manager lockfile should reuse the
/// primary checkout's top-level dependencies without running an install.
#[tokio::test]
async fn worktree_new_seeds_node_modules_when_lockfile_matches() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    commit_file(&repo, "pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
    std::fs::create_dir(repo.join("node_modules")).unwrap();
    std::fs::write(repo.join("node_modules/seeded-package"), "from primary\n").unwrap();

    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let _main = add_project_get_main_worktree(&mut c, &repo).await;

    let out = nebula_cmd()
        .args(["worktree", "new", "seeded", "--project", "repo"])
        .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "worktree new failed: {out:?}");

    let seeded = repo
        .parent()
        .unwrap()
        .join("repo-worktrees/seeded/node_modules/seeded-package");
    poll_until(Duration::from_secs(5), async || {
        seeded.exists().then_some(())
    })
    .await;
    assert_eq!(std::fs::read_to_string(&seeded).unwrap(), "from primary\n");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// Dependency state from a different lockfile must never leak into the new
/// checkout, and users can disable dependency seeding globally without
/// changing normal worktree creation behavior.
#[tokio::test]
async fn worktree_new_skips_node_modules_when_ineligible() {
    let cases = [
        (
            "mismatch",
            None,
            "lockfileVersion: '8.0'\n",
            Some("lockfileVersion: '9.0'\n"),
            "different lockfiles must leave node_modules absent",
        ),
        (
            "disabled",
            Some(r#"{"seed_node_modules": false}"#),
            "lockfileVersion: '9.0'\n",
            None,
            "disabled seeding must leave node_modules absent",
        ),
    ];

    for (branch, config, committed_lock, dirty_lock, msg) in cases {
        let env = TestEnv::new();
        if let Some(cfg) = config {
            env.write_config(cfg);
        }
        let repo = env.make_repo();
        commit_file(&repo, "pnpm-lock.yaml", committed_lock);
        if let Some(dirty) = dirty_lock {
            std::fs::write(repo.join("pnpm-lock.yaml"), dirty).unwrap();
        }
        std::fs::create_dir(repo.join("node_modules")).unwrap();
        std::fs::write(repo.join("node_modules/primary-only"), "must not copy\n").unwrap();

        let mut daemon = env.spawn_daemon();
        let mut c = connect(&env.sock()).await;
        handshake(&mut c).await;
        let _main = add_project_get_main_worktree(&mut c, &repo).await;

        let out = nebula_cmd()
            .args(["worktree", "new", branch, "--project", "repo"])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "worktree new failed: {out:?}");

        let node_modules = repo
            .parent()
            .unwrap()
            .join(format!("repo-worktrees/{branch}/node_modules"));
        write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
        wait_for_exit(&mut daemon);
        assert!(!node_modules.exists(), "{msg}");
    }
}

/// `nebula add <dir>` and the bare `nebula <dir>` shorthand: the one-shot CLI
/// The relay: a second daemon plays the remote host (reached through
/// `nebula proxy` instead of ssh). Adding `host:/path` here mirrors the
/// host's project, a terminal created and attached through this daemon
/// runs *there*, and it outlives this daemon — the promise the whole
/// design exists for.
#[tokio::test]
async fn relay_mirrors_a_host_and_its_sessions_outlive_the_viewer() {
    let host_env = TestEnv::new();
    let repo = host_env.make_repo();
    let mut host_daemon = host_env.spawn_daemon();
    let proxy = format!(
        "NEBULA_RUNTIME_DIR='{}' NEBULA_DATA_DIR='{}' '{}' proxy",
        host_env.runtime_dir.display(),
        host_env.tmp.path().join("data").display(),
        env!("CARGO_BIN_EXE_nebula")
    );

    let env = TestEnv::new();
    let relay_env = [("NEBULA_RELAY_CMD", proxy.as_str())];
    let mut daemon = env.spawn_daemon_with("/bin/sh", &relay_env);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;

    // Anchor the host's repo here. The host daemon adopts it on the
    // relay's request and its rows arrive as upserts, stamped with the host.
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: Some("testhost".into()),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(15), |evs| {
        find_ack(evs, 1).is_some()
            && evs.iter().any(|e| {
                matches!(e, ServerEvent::EntityUpserted { entity: Entity::Worktree(w) } if w.is_main)
            })
    })
    .await;
    assert!(
        matches!(find_ack(&events, 1), Some(ServerEvent::Ack { .. })),
        "{events:#?}"
    );
    let project = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Project(p),
            } => Some(p.clone()),
            _ => None,
        })
        .expect("mirrored project upsert");
    assert_eq!(project.host.as_deref(), Some("testhost"));
    // The host reports its own spelling of the root (macOS: /private/var
    // for /var); the same directory either way.
    assert_eq!(project.repo_path.file_name(), repo.file_name());
    let main_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.is_main => Some(w.clone()),
            _ => None,
        })
        .unwrap();

    // Collect's ownership check must reach the source daemon and correlate
    // its response, rather than consult the viewer's cached mirror.
    write_frame(
        &mut c,
        &ClientRequest::InspectCollect {
            req_id: 80,
            worktree: main_worktree.id.clone(),
            branch: "main".into(),
        },
    )
    .await
    .unwrap();
    let inspected = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 80).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&inspected, 80), Some(ServerEvent::Ack { .. })),
        "{inspected:?}"
    );

    // A terminal on the mirrored worktree: created by the host daemon,
    // attached through ours, echoing through two daemons and a pipe.
    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            expected_branch: None,
            req_id: 2,
            worktree: main_worktree.id.clone(),
            name: Some("relayed".into()),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateTerminal over the relay failed: {events:#?}");
    };
    let term_id = term_id.clone();
    write_frame(
        &mut c,
        &ClientRequest::InspectCollect {
            req_id: 81,
            worktree: main_worktree.id.clone(),
            branch: "main".into(),
        },
    )
    .await
    .unwrap();
    let inspected = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 81).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&inspected, 81), Some(ServerEvent::Error { message, .. }) if message.contains("source has busy")),
        "{inspected:?}"
    );
    let sref = SessionRef::Terminal(term_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    let marker = "relay_marker_7731";
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: format!("echo {marker}\n").into_bytes(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        let text = String::from_utf8_lossy(&collected_output(evs)).into_owned();
        text.matches(marker).count() >= 2
    })
    .await;
    assert!(!events.is_empty());

    // The viewer goes away (laptop closed). The session is the host's and
    // stays alive.
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    let mut h = connect(&host_env.sock()).await;
    handshake(&mut h).await;
    write_frame(&mut h, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut h, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let alive = events.iter().any(|e| {
        matches!(e, ServerEvent::Snapshot { terminals, .. }
            if terminals.iter().any(|t| t.id == term_id && t.alive))
    });
    assert!(
        alive,
        "the host keeps the session after the viewer's daemon exits: {events:#?}"
    );

    // Back (laptop open): a fresh daemon mirrors the same rows and an
    // attach replays the ring — the marker is still on screen.
    let mut daemon = env.spawn_daemon_with("/bin/sh", &relay_env);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    read_events_until(&mut c, Duration::from_secs(15), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Terminal(t) } if t.id == term_id)
                || matches!(e, ServerEvent::Snapshot { terminals, .. } if terminals.iter().any(|t| t.id == term_id))
        })
    })
    .await;
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains(marker)
    })
    .await;
    assert!(!events.is_empty());

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    write_frame(&mut h, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut host_daemon);
}

/// Relays follow the anchors: a second `host:/path` added while the link
/// is up gets mirrored without a restart, and removing a mirrored project
/// row detaches the anchor here — the host keeps its project.
#[tokio::test]
async fn relay_follows_anchor_adds_and_removes() {
    let host_env = TestEnv::new();
    let repo_a = host_env.make_repo();
    let repo_b = host_env.tmp.path().join("repo-b");
    std::fs::create_dir_all(&repo_b).unwrap();
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec![
            "-c",
            "user.email=e@x",
            "-c",
            "user.name=n",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    ] {
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(&repo_b)
            .args(&args)
            .status()
            .unwrap()
            .success());
    }
    let mut host_daemon = host_env.spawn_daemon();
    let proxy = format!(
        "NEBULA_RUNTIME_DIR='{}' NEBULA_DATA_DIR='{}' '{}' proxy",
        host_env.runtime_dir.display(),
        host_env.tmp.path().join("data").display(),
        env!("CARGO_BIN_EXE_nebula")
    );
    let env = TestEnv::new();
    let relay_env = [("NEBULA_RELAY_CMD", proxy.as_str())];
    let mut daemon = env.spawn_daemon_with("/bin/sh", &relay_env);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;

    let add = |req_id: u64, path: &PathBuf| ClientRequest::AddProject {
        req_id,
        path: path.clone(),
        name: None,
        create_missing: false,
        host: Some("testhost".into()),
    };
    let mirrored_named = |evs: &[ServerEvent], name: &str| {
        evs.iter().find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Project(p),
            } if p.name == name && p.host.is_some() => Some(p.clone()),
            _ => None,
        })
    };
    write_frame(&mut c, &add(1, &repo_a)).await.unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(15), |evs| {
        mirrored_named(evs, "repo").is_some()
    })
    .await;
    assert!(mirrored_named(&events, "repo").is_some());

    // Second anchor on the same host, link already up.
    write_frame(&mut c, &add(2, &repo_b)).await.unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(15), |evs| {
        mirrored_named(evs, "repo-b").is_some()
    })
    .await;
    let b = mirrored_named(&events, "repo-b").unwrap();

    // Removing the mirrored row detaches the anchor: its rows leave, the
    // host still has the project.
    write_frame(
        &mut c,
        &ClientRequest::RemoveProject {
            req_id: 3,
            id: b.id.clone(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        find_ack(evs, 3).is_some()
            && evs.iter().any(|e| matches!(e, ServerEvent::EntityRemoved { id: EntityId::Project(p) } if *p == b.id))
    })
    .await;
    assert!(
        matches!(find_ack(&events, 3), Some(ServerEvent::Ack { .. })),
        "{events:#?}"
    );
    let mut h = connect(&host_env.sock()).await;
    handshake(&mut h).await;
    write_frame(&mut h, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut h, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { projects, .. }
            if projects.iter().any(|p| p.id == b.id))),
        "the host keeps its project: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    write_frame(&mut h, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut host_daemon);
}

/// A remote project whose host ssh can't reach: the anchor row is stored
/// (the relay keeps retrying in the background), nothing is created on
/// this machine, and the panels show no phantom rows for it.
#[tokio::test]
async fn remote_add_project_unreachable_host_is_an_anchor_only() {
    let env = TestEnv::new();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;

    let remote_path = env.tmp.path().join("never-created-here");
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: remote_path.clone(),
            name: None,
            create_missing: true,
            host: Some("nobody@nebula-e2e.invalid".into()),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(30), |evs| {
        find_ack(evs, 1).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&events, 1), Some(ServerEvent::Ack { .. })),
        "{events:#?}"
    );
    assert!(
        !remote_path.exists(),
        "create_missing never applies to a remote path"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            ServerEvent::EntityUpserted {
                entity: Entity::Project(_)
            }
        )),
        "no local project row is announced for a remote anchor"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// resolves the path against its own cwd (the daemon's differs), registers
/// the repo over IPC, and surfaces daemon rejections as nonzero exits.
#[tokio::test]
async fn cli_add_project() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;

    let run_cli = |args: &[&str], cwd: &Path| {
        nebula_cmd()
            .args(args)
            .current_dir(cwd)
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
            .output()
            .unwrap()
    };

    // `nebula add .` from inside the repo: cwd-relative resolution, project
    // named after the directory.
    let out = run_cli(&["add", "."], &repo);
    assert!(out.status.success(), "add . failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("added project"), "stdout: {stdout}");
    let canon = repo.canonicalize().unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Project(p) }
                if p.repo_path == canon && p.name == "repo")
        })
    })
    .await;

    // The same repo again: the daemon's dedupe comes back as a failure.
    let out = run_cli(&["add", repo.to_str().unwrap()], env.tmp.path());
    assert!(!out.status.success(), "duplicate add must fail: {out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("already added"), "stderr: {stderr}");

    // Dedupe is per-workspace: the same repo is welcome in a second
    // workspace (workspaces are free-form groupings the user curates).
    write_frame(
        &mut c,
        &ClientRequest::AddWorkspace {
            req_id: 91,
            name: "second".into(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Ack { req_id: 91, .. }))
    })
    .await;
    let ws_id = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::Ack {
                req_id: 91,
                created: Some(EntityId::Workspace(id)),
            } => Some(id.clone()),
            _ => None,
        })
        .expect("AddWorkspace ack carries the new workspace id");
    write_frame(
        &mut c,
        &ClientRequest::OpenWorkspace {
            req_id: 92,
            id: ws_id,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Ack { req_id: 92, .. }))
    })
    .await;
    let out = run_cli(&["add", repo.to_str().unwrap()], env.tmp.path());
    assert!(
        out.status.success(),
        "same repo in another workspace must succeed: {out:?}"
    );
    // …but only once per workspace.
    let out = run_cli(&["add", repo.to_str().unwrap()], env.tmp.path());
    assert!(
        !out.status.success(),
        "duplicate within the second workspace must fail: {out:?}"
    );

    // Bare `nebula <dir>` shorthand on a second repo.
    let repo2 = env.tmp.path().join("repo2");
    std::fs::create_dir_all(&repo2).unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec!["commit", "--allow-empty", "-m", "init"],
    ] {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo2)
            .args(&args)
            .env("GIT_AUTHOR_NAME", "nebula-test")
            .env("GIT_AUTHOR_EMAIL", "test@nebula.dev")
            .env("GIT_COMMITTER_NAME", "nebula-test")
            .env("GIT_COMMITTER_EMAIL", "test@nebula.dev")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    }
    let out = run_cli(&[repo2.to_str().unwrap()], env.tmp.path());
    assert!(out.status.success(), "bare add failed: {out:?}");
    let canon2 = repo2.canonicalize().unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Project(p) }
                if p.repo_path == canon2 && p.name == "repo2")
        })
    })
    .await;

    // A directory that isn't a git repo is rejected by the daemon.
    let plain = env.tmp.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let out = run_cli(&["add", plain.to_str().unwrap()], env.tmp.path());
    assert!(!out.status.success(), "non-repo add must fail: {out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not a git repository"), "stderr: {stderr}");

    // A path that doesn't exist fails client-side, before any IPC.
    let out = run_cli(&["add", "does-not-exist"], env.tmp.path());
    assert!(!out.status.success(), "missing dir must fail: {out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("does not exist"), "stderr: {stderr}");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// The real source daemon must correlate a handoff with its new hook turn,
/// reject stale revisions, and preserve the PTY on feedback and timeout.
#[tokio::test]
async fn collect_guarded_handoff_uses_new_source_turn_and_preserves_sessions() {
    use nebula_core::AgentStatus;
    use std::os::unix::fs::PermissionsExt;
    for mode in ["complete", "feedback", "no-hook"] {
        let env = TestEnv::new();
        let repo = env.make_repo();
        let script = env.tmp.path().join("collect-agent.sh");
        std::fs::write(&script, r##"#!/bin/sh
post() {
  curl -sf -o /dev/null -X POST -H "Authorization: Bearer $NEBULA_API_TOKEN" -H 'Content-Type: application/json' \
    -d '{"session_id":"collect-fixture"}' "$NEBULA_API_URL/api/hooks/claude?agentId=$NEBULA_AGENT_ID&hookEvent=$1"
}
post Stop
while IFS= read -r line; do
  case "$line" in
    *no-hook*) continue ;;
    *feedback*) post UserPromptSubmit; post PermissionRequest ;;
    *) printf '\033]9;4;1;0\007'; sleep 0.1; post UserPromptSubmit; post Stop ;;
  esac
done
"##).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
        let mut c = connect(&env.sock()).await;
        handshake(&mut c).await;
        let wt = add_project_get_main_worktree(&mut c, &repo).await;
        let id = create_agent_get_id(&mut c, &wt.id, "collect-owner", 2).await;
        let owner = poll_until(Duration::from_secs(5), async || {
            write_frame(&mut c, &ClientRequest::Subscribe)
                .await
                .unwrap();
            let events = read_events_until(&mut c, Duration::from_secs(2), |evs| {
                evs.iter()
                    .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
            })
            .await;
            events.into_iter().find_map(|e| match e {
                ServerEvent::Snapshot { agents, .. } => agents
                    .into_iter()
                    .find(|a| a.id == id && a.status == AgentStatus::Finished),
                _ => None,
            })
        })
        .await
        .expect("fake source owner never settled");
        // A stale mirrored revision must refuse without sending any prompt.
        write_frame(
            &mut c,
            &ClientRequest::CollectHandoff {
                req_id: 10,
                id: id.clone(),
                worktree: wt.id.clone(),
                branch: "main".into(),
                expected_status_changed_at: owner.status_changed_at - 1,
                prompt: "complete".into(),
                timeout_ms: 500,
            },
        )
        .await
        .unwrap();
        let stale = read_events_until(&mut c, Duration::from_secs(2), |evs| {
            evs.iter().any(|e| {
                matches!(
                    e,
                    ServerEvent::Error {
                        req_id: Some(10),
                        ..
                    } | ServerEvent::Ack { req_id: 10, .. }
                )
            })
        })
        .await;
        assert!(
            stale.iter().any(|e| matches!(
                e,
                ServerEvent::Error {
                    req_id: Some(10),
                    ..
                }
            )),
            "{stale:?}"
        );
        write_frame(
            &mut c,
            &ClientRequest::CollectHandoff {
                req_id: 11,
                id: id.clone(),
                worktree: wt.id.clone(),
                branch: "main".into(),
                expected_status_changed_at: owner.status_changed_at,
                prompt: mode.into(),
                timeout_ms: 1000,
            },
        )
        .await
        .unwrap();
        let result = read_events_until(&mut c, Duration::from_secs(3), |evs| {
            evs.iter().any(|e| {
                matches!(
                    e,
                    ServerEvent::Error {
                        req_id: Some(11),
                        ..
                    } | ServerEvent::Ack { req_id: 11, .. }
                )
            })
        })
        .await;
        assert_eq!(
            matches!(find_ack(&result, 11), Some(ServerEvent::Ack { .. })),
            mode == "complete",
            "{mode}: {result:?}"
        );
        write_frame(&mut c, &ClientRequest::Subscribe)
            .await
            .unwrap();
        let after = read_events_until(&mut c, Duration::from_secs(2), |evs| {
            evs.iter()
                .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
        })
        .await;
        assert!(
            after.iter().any(
                |e| matches!(e, ServerEvent::Snapshot { agents, worktrees, .. } if
            agents.iter().any(|a| a.id == id && a.alive && !a.archived && a.worktree_id == wt.id)
            && worktrees.iter().any(|w| w.id == wt.id))
            ),
            "{after:?}"
        );
        // This is only the isolated fixture daemon, never the user's daemon.
        write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
        wait_for_exit(&mut child);
    }
}

/// Real CLI -> daemon -> Git -> PTY regression. Every path and process is disposable.
#[tokio::test]
async fn branch_sessions_keep_independent_execution_directories() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let git = |args: &[&str]| git(&repo, args);
    git(&["branch", "other"]);
    git(&["checkout", "-b", "feature"]);
    commit_file(&repo, "README.md", "feature content\n");
    std::fs::write(repo.join("dirty.txt"), "keep me").unwrap();
    let head = git(&["rev-parse", "HEAD"]);
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 800,
            path: repo.clone(),
            name: Some("isolation".into()),
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let evs = read_events_until(&mut c, Duration::from_secs(10), |e| {
        find_ack(e, 800).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&evs, 800), Some(ServerEvent::Ack { .. })),
        "{evs:?}"
    );
    let Some(ServerEvent::Ack {
        created: Some(EntityId::Project(project)),
        ..
    }) = find_ack(&evs, 800)
    else {
        panic!("{evs:?}")
    };
    let project = project.clone();
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |e| {
        e.iter().any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let new_agent = |branch: &str, name: &str| {
        let out = nebula_cmd()
            .args([
                "agent",
                "new",
                "--project",
                "isolation",
                "--worktree",
                branch,
                "--name",
                name,
            ])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "agent on {branch}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        SessionRef::Agent(nebula_core::AgentId(json["id"].as_str().unwrap().into()))
    };
    // Independent directories require explicit worktree intent.
    let explicit = nebula_cmd()
        .args(["switch", "main", "--worktree", "--project", "isolation"])
        .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
        .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        explicit.status.success(),
        "{}",
        String::from_utf8_lossy(&explicit.stderr)
    );
    let feature = new_agent("primary", "feature-worker");
    let main = new_agent("main", "main-worker");
    assert_eq!(git(&["rev-parse", "HEAD"]), head);
    assert_eq!(git(&["branch", "--show-current"]), "feature");
    assert_eq!(
        std::fs::read_to_string(repo.join("README.md")).unwrap(),
        "feature content\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("dirty.txt")).unwrap(),
        "keep me"
    );
    for (session, expected, file) in [
        (&feature, "feature content", "feature-write"),
        (&main, "# test", "main-write"),
    ] {
        write_frame(
            &mut c,
            &ClientRequest::Attach {
                session: session.clone(),
                from_seq: None,
                cols: 100,
                rows: 24,
            },
        )
        .await
        .unwrap();
        write_frame(&mut c, &ClientRequest::Input {
            session: session.clone(),
            data: format!("cat README.md; echo own > {file}; git add {file}; git commit -m {file}; printf 'done-%s\\n' {file}\n").into_bytes(),
        }).await.unwrap();
        let marker = format!("done-{file}");
        let evs = read_events_until(&mut c, Duration::from_secs(10), |e| {
            String::from_utf8_lossy(&collected_output(e)).contains(&marker)
        })
        .await;
        assert!(
            String::from_utf8_lossy(&collected_output(&evs)).contains(expected),
            "{evs:?}"
        );
        write_frame(
            &mut c,
            &ClientRequest::Detach {
                session: session.clone(),
            },
        )
        .await
        .unwrap();
    }
    assert_eq!(git(&["show", "feature:feature-write"]), "own");
    assert_eq!(git(&["show", "main:main-write"]), "own");
    assert!(!repo.join("main-write").exists());
    let count = git(&["worktree", "list", "--porcelain"])
        .matches("worktree ")
        .count();
    new_agent("main", "another-main-worker");
    assert_eq!(
        git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        count
    );

    // Status never permits moving files under a live process, including a finished agent.
    for (i, event, status) in [
        (0, "UserPromptSubmit", nebula_core::AgentStatus::Running),
        (
            1,
            "PermissionRequest",
            nebula_core::AgentStatus::NeedsFeedback,
        ),
        (2, "Stop", nebula_core::AgentStatus::Finished),
    ] {
        let curl = format!("curl -sS -m 3 -X POST -H \"Authorization: Bearer $NEBULA_API_TOKEN\" -H 'Content-Type: application/json' -d '{{}}' \"$NEBULA_API_URL/api/hooks/claude?agentId=$NEBULA_AGENT_ID&hookEvent={event}\"\n");
        write_frame(
            &mut c,
            &ClientRequest::Input {
                session: feature.clone(),
                data: curl.into_bytes(),
            },
        )
        .await
        .unwrap();
        let SessionRef::Agent(feature_id) = &feature else {
            panic!()
        };
        let events = read_events_until(&mut c, Duration::from_secs(10), |e| e.iter().any(|e| matches!(e, ServerEvent::StatusChanged { agent, status: s, .. } if agent == feature_id && *s == status))).await;
        assert!(events.iter().any(|e| matches!(e, ServerEvent::StatusChanged { agent, status: s, .. } if agent == feature_id && *s == status)));
        new_agent("main", &format!("main-at-status-{i}"));
        write_frame(
            &mut c,
            &ClientRequest::ResolveBranchCheckout {
                req_id: 810 + i,
                project: project.clone(),
                branch: "other".into(),
            },
        )
        .await
        .unwrap();
        let evs = read_events_until(&mut c, Duration::from_secs(10), |e| {
            find_ack(e, 810 + i).is_some()
        })
        .await;
        let refusal = format!(
            "primary has sessions on \"feature\"; switching to \"other\" stops feature-worker (agent, {})",
            status.as_str().replace('_', " ")
        );
        assert!(
            matches!(find_ack(&evs, 810 + i), Some(ServerEvent::Error { message, .. }) if *message == refusal),
            "must protect {status:?}: {evs:?}"
        );
        assert_eq!(git(&["branch", "--show-current"]), "feature");
    }
    // Simulate a legacy/external Git switch only in this disposable fixture.
    // A restart error must leave the existing PTY intact, while stopped resume refuses.
    git(&["checkout", "other"]);
    let SessionRef::Agent(feature_id) = &feature else {
        panic!()
    };
    write_frame(
        &mut c,
        &ClientRequest::RestartAgent {
            req_id: 820,
            id: feature_id.clone(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(10), |e| {
        find_ack(e, 820).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&events, 820), Some(ServerEvent::Error { message, .. }) if message.contains("expects branch \"feature\"")),
        "{events:?}"
    );
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: feature.clone(),
            from_seq: None,
            cols: 100,
            rows: 24,
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: feature.clone(),
            data: b"printf 'still-%s\n' alive\n".to_vec(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(10), |e| {
        String::from_utf8_lossy(&collected_output(e)).contains("still-alive")
    })
    .await;
    assert!(String::from_utf8_lossy(&collected_output(&events)).contains("still-alive"));
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
}

/// Branch intent must never turn a parked branch or unsafe primary into a cd to a WT.
#[tokio::test]
async fn branch_primary_cli_switch_and_agent_destinations() {
    let env = TestEnv::new();
    let repo = env.make_repo().canonicalize().unwrap();
    let git = |args: &[&str]| git(&repo, args);
    git(&["checkout", "-b", "feature"]);
    commit_file(&repo, "README.md", "feature files\n");
    git(&["checkout", "main"]);
    git(&["branch", "agent-branch", "feature"]);
    git(&["branch", "busy-target"]);
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 900,
            path: repo.clone(),
            name: Some("primary-policy".into()),
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let evs = read_events_until(&mut c, Duration::from_secs(10), |e| {
        find_ack(e, 900).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&evs, 900), Some(ServerEvent::Ack { .. })),
        "{evs:?}"
    );
    let cli = |args: &[&str]| {
        nebula_cmd()
            .args(args)
            .args(["--project", "primary-policy"])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
            .current_dir(&repo)
            .output()
            .unwrap()
    };
    let success = |out: std::process::Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let refusal = |out: std::process::Output| {
        assert!(
            !out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(out.stdout.is_empty(), "refusal must not emit a destination");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("cd '"));
    };
    // Conflicting tracked edits: no directory, row, HEAD change or cd.
    std::fs::write(repo.join("README.md"), "dirty primary\n").unwrap();
    let dirty = cli(&["switch", "feature"]);
    assert!(
        String::from_utf8_lossy(&dirty.stderr).contains(
            "primary has 1 uncommitted file on \"main\"; commit them before switching to \"feature\""
        ),
        "{}",
        String::from_utf8_lossy(&dirty.stderr)
    );
    refusal(dirty);
    refusal(cli(&[
        "agent",
        "new",
        "--worktree",
        "agent-branch",
        "--name",
        "dirty",
    ]));
    assert_eq!(git(&["branch", "--show-current"]), "main");
    assert_eq!(
        std::fs::read_to_string(repo.join("README.md")).unwrap(),
        "dirty primary\n"
    );
    assert_eq!(
        git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
    assert!(!repo.with_file_name("repo-worktrees").exists());
    git(&["restore", "README.md"]);
    let switched = success(cli(&["switch", "feature"]));
    assert_eq!(switched["path"], repo.to_str().unwrap());
    assert_eq!(switched["checked_out_in_primary"], true);
    assert_eq!(git(&["branch", "--show-current"]), "feature");
    assert_eq!(
        std::fs::read_to_string(repo.join("README.md")).unwrap(),
        "feature files\n"
    );
    success(cli(&["switch", "main"]));
    let linked = success(cli(&["switch", "feature", "--worktree"]));
    let linked_path = linked["path"].as_str().unwrap();
    assert_ne!(linked_path, repo.to_str().unwrap());
    refusal(cli(&["switch", "feature"]));
    assert_eq!(git(&["branch", "--show-current"]), "main");
    assert_eq!(
        success(cli(&["switch", "feature", "--worktree"]))["path"],
        linked_path
    );
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let evs = read_events_until(&mut c, Duration::from_secs(5), |e| {
        e.iter().any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let linked_id = evs
        .iter()
        .find_map(|e| match e {
            ServerEvent::Snapshot { worktrees, .. } => worktrees
                .iter()
                .find(|w| !w.is_main && w.branch == "feature")
                .map(|w| w.id.clone()),
            _ => None,
        })
        .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            req_id: 903,
            worktree: linked_id,
            expected_branch: None,
            name: None,
        },
    )
    .await
    .unwrap();
    let created = read_events_until(&mut c, Duration::from_secs(5), |e| {
        find_ack(e, 903).is_some()
    })
    .await;
    let Some(ServerEvent::Ack {
        created: Some(EntityId::Terminal(linked_tab)),
        ..
    }) = find_ack(&created, 903)
    else {
        panic!("{created:?}")
    };
    let linked_tab = linked_tab.clone();
    for target in ["busy-target", "main"] {
        let out = nebula_cmd()
            .args([
                "worktree",
                "checkout",
                target,
                "--project",
                "primary-policy",
            ])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
            .env("NEBULA_AGENT_ID", format!("term:{linked_tab}"))
            .current_dir(linked_path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "a caller in a linked checkout: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(git(&["branch", "--show-current"]), target);
    }
    write_frame(
        &mut c,
        &ClientRequest::CloseTerminal {
            req_id: 904,
            id: linked_tab,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |e| {
        find_ack(e, 904).is_some()
    })
    .await;
    // Missing --worktree selector means branch intent, not permission to create a WT.
    let agent = success(cli(&[
        "agent",
        "new",
        "--worktree",
        "agent-branch",
        "--name",
        "primary-agent",
    ]));
    assert_eq!(git(&["branch", "--show-current"]), "agent-branch");
    assert_eq!(
        git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        2
    );
    let session = SessionRef::Agent(nebula_core::AgentId(agent["id"].as_str().unwrap().into()));
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: session.clone(),
            from_seq: None,
            cols: 100,
            rows: 24,
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: session.clone(),
            data: b"pwd > actual-cwd; cat README.md > actual-files; printf 'cwd-%s\\n' ready\n"
                .to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |e| {
        String::from_utf8_lossy(&collected_output(e)).contains("cwd-ready")
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(repo.join("actual-cwd"))
            .unwrap()
            .trim(),
        repo.to_str().unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("actual-files")).unwrap(),
        "feature files\n"
    );
    let SessionRef::Agent(agent_id) = &session else {
        unreachable!()
    };
    let refusal_text = "primary has sessions on \"agent-branch\"; switching to \"busy-target\" stops primary-agent (agent, fresh)";
    for (args, hint) in [
        (
            &["switch", "busy-target"][..],
            "rerun with --stop-busy to stop them and switch",
        ),
        (
            &["worktree", "checkout", "busy-target"][..],
            "rerun with --stop-busy to stop them and switch",
        ),
        (
            &[
                "agent",
                "new",
                "--worktree",
                "busy-target",
                "--name",
                "blocked",
            ][..],
            "run `nebula switch 'busy-target' --project 'primary-policy' --stop-busy` first, then retry",
        ),
    ] {
        let busy = cli(args);
        assert_eq!(
            String::from_utf8_lossy(&busy.stderr).trim(),
            format!("Error: {refusal_text}; {hint}")
        );
        refusal(busy);
    }
    assert_eq!(git(&["branch", "--show-current"]), "agent-branch");
    success(cli(&["switch", "busy-target", "--stop-busy"]));
    assert_eq!(git(&["branch", "--show-current"]), "busy-target");
    assert_eq!(
        git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        2
    );
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let evs = read_events_until(&mut c, Duration::from_secs(5), |e| {
        e.iter().any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    assert!(evs
        .iter()
        .any(|e| matches!(e, ServerEvent::Snapshot { worktrees, .. } if worktrees.len() == 2)));
    let stopped = evs
        .iter()
        .find_map(|e| match e {
            ServerEvent::Snapshot { agents, .. } => agents
                .iter()
                .find(|a| SessionRef::Agent(a.id.clone()) == session),
            _ => None,
        })
        .expect("the stopped agent keeps its row");
    assert!(
        !stopped.alive,
        "the confirmed switch stopped the busy agent"
    );
    assert_eq!(stopped.branch.as_deref(), Some("agent-branch"));
    success(cli(&["switch", "agent-branch"]));
    let upserted = |evs: &[ServerEvent]| {
        evs.iter().rev().find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Agent(a),
            } if a.id == *agent_id => Some((a.status, a.alive)),
            _ => None,
        })
    };
    write_frame(
        &mut c,
        &ClientRequest::RestartAgent {
            req_id: 905,
            id: agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let restarted = read_events_until(&mut c, Duration::from_secs(5), |e| {
        upserted(e).is_some_and(|(_, alive)| alive)
    })
    .await;
    assert_eq!(
        upserted(&restarted),
        Some((nebula_core::AgentStatus::Fresh, true)),
        "restart"
    );
    success(cli(&["switch", "busy-target", "--stop-busy"]));
    success(cli(&["switch", "agent-branch"]));
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: session.clone(),
            from_seq: None,
            cols: 100,
            rows: 24,
        },
    )
    .await
    .unwrap();
    let resumed = read_events_until(&mut c, Duration::from_secs(5), |e| {
        upserted(e).is_some_and(|(_, alive)| alive)
    })
    .await;
    assert_eq!(
        upserted(&resumed),
        Some((nebula_core::AgentStatus::Fresh, true)),
        "resume on attach"
    );
    // A real terminal must remain in primary: failed branch switches queue no cd.
    let primary = evs
        .iter()
        .find_map(|e| match e {
            ServerEvent::Snapshot { worktrees, .. } => worktrees.iter().find(|w| w.is_main),
            _ => None,
        })
        .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            req_id: 902,
            worktree: primary.id.clone(),
            expected_branch: Some("agent-branch".into()),
            name: None,
        },
    )
    .await
    .unwrap();
    let created = read_events_until(&mut c, Duration::from_secs(5), |e| {
        find_ack(e, 902).is_some()
    })
    .await;
    let Some(ServerEvent::Ack {
        created: Some(EntityId::Terminal(terminal)),
        ..
    }) = find_ack(&created, 902)
    else {
        panic!("{created:?}")
    };
    let shell = SessionRef::Terminal(terminal.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: shell.clone(),
            from_seq: None,
            cols: 100,
            rows: 24,
        },
    )
    .await
    .unwrap();
    let failed = nebula_cmd()
        .args(["switch", "feature", "--project", "primary-policy"])
        .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
        .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
        .env("NEBULA_AGENT_ID", format!("term:{terminal}"))
        .current_dir(&repo)
        .output()
        .unwrap();
    refusal(failed);
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: shell,
            data: format!(
                "pwd > '{}'; printf 'shell-%s\\n' checked\n",
                repo.join("shell-cwd").display()
            )
            .into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(10), |e| {
        String::from_utf8_lossy(&collected_output(e)).contains("shell-checked")
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(repo.join("shell-cwd"))
            .unwrap()
            .trim(),
        repo.to_str().unwrap()
    );
    for target in ["busy-target", "agent-branch"] {
        let moved = nebula_cmd()
            .args([
                "worktree",
                "checkout",
                target,
                "--project",
                "primary-policy",
                "--stop-busy",
            ])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
            .env("NEBULA_AGENT_ID", format!("term:{terminal}"))
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            moved.status.success(),
            "{}",
            String::from_utf8_lossy(&moved.stderr)
        );
        assert_eq!(git(&["branch", "--show-current"]), target);
        write_frame(&mut c, &ClientRequest::Subscribe)
            .await
            .unwrap();
        let evs = read_events_until(&mut c, Duration::from_secs(5), |e| {
            e.iter().any(|e| matches!(e, ServerEvent::Snapshot { .. }))
        })
        .await;
        let caller = evs
            .iter()
            .find_map(|e| match e {
                ServerEvent::Snapshot { terminals, .. } => {
                    terminals.iter().find(|t| &t.id == terminal)
                }
                _ => None,
            })
            .unwrap();
        assert!(
            caller.alive,
            "worktree checkout stopped the shell that ran it"
        );
    }
    // Retained session history must not make a vanished checkout a cd target.
    let parked_agent = success(cli(&[
        "agent",
        "new",
        "--worktree",
        "feature",
        "--name",
        "parked",
    ]));
    let parked_session = SessionRef::Agent(nebula_core::AgentId(
        parked_agent["id"].as_str().unwrap().into(),
    ));
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: parked_session,
            data: b"exit\n".to_vec(),
        },
    )
    .await
    .unwrap();
    std::fs::rename(linked_path, repo.with_file_name("preserved-checkout")).unwrap();
    refusal(cli(&["switch", "feature", "--worktree"]));
    refusal(cli(&["switch", "feature"]));
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
}

#[tokio::test]
async fn a_parked_agent_resumes_its_conversation_once_primary_is_back_on_its_branch() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let repo = env.make_repo().canonicalize().unwrap();
    let git = |args: &[&str]| git(&repo, args);
    git(&["branch", "other"]);
    let bin = env.tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let spawns = env.tmp.path().join("claude-spawns");
    let stub = bin.join("claude");
    std::fs::write(
        &stub,
        format!(
            concat!(
                "#!/bin/sh\n",
                "echo \"$*\" >> '{}'\n",
                "curl -sS -m 3 -X POST -H \"Authorization: Bearer $NEBULA_API_TOKEN\" \\\n",
                "  -H 'Content-Type: application/json' -d '{{\"session_id\":\"sid-parked\"}}' \\\n",
                "  \"$NEBULA_API_URL/api/hooks/claude?agentId=$NEBULA_AGENT_ID&hookEvent=SessionStart\" \\\n",
                "  >/dev/null 2>&1\n",
                "exec sleep 60\n",
            ),
            spawns.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let shell = env.tmp.path().join("seeing-shell.sh");
    std::fs::write(
        &shell,
        format!(
            "#!/bin/sh\nPATH={}:/usr/bin:/bin\nexport PATH\nexec /bin/sh -c \"$4\"\n",
            bin.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _daemon = env.spawn_daemon_with_shell(&shell);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let primary = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            expected_branch: Some("main".into()),
            req_id: 2,
            worktree: primary.id.clone(),
            name: "parked".into(),
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            auto_title: false,
            prompt: None,
            writer: WriterClaim::Off,
            spawned_by: None,
            code_mode_off: false,
            card: None,
            role: None,
            dispatch: None,
            spawned_by_host: None,
            client_request_id: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        find_ack(evs, 2).is_some()
    })
    .await;
    let Some(ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    }) = find_ack(&events, 2)
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();
    let agent_row = |evs: &[ServerEvent]| {
        evs.iter().rev().find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Agent(a),
            } if a.id == agent_id => Some(a.clone()),
            _ => None,
        })
    };
    let stored = poll_until(Duration::from_secs(5), async || {
        let mut snap = connect(&env.sock()).await;
        handshake(&mut snap).await;
        write_frame(&mut snap, &ClientRequest::Subscribe)
            .await
            .unwrap();
        let evs = read_events_until(&mut snap, Duration::from_secs(5), |evs| {
            evs.iter()
                .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
        })
        .await;
        evs.iter().find_map(|e| match e {
            ServerEvent::Snapshot { agents, .. } => agents
                .iter()
                .find(|a| a.id == agent_id)
                .and_then(|a| a.session_id.clone()),
            _ => None,
        })
    })
    .await;
    assert_eq!(stored.as_deref(), Some("sid-parked"));

    let mut req_id = 10;
    let mut checkout = async |c: &mut UnixStream, branch: &str, stop_busy: bool| {
        req_id += 1;
        write_frame(
            c,
            &ClientRequest::CheckoutPrimary {
                req_id,
                project: primary.project_id.clone(),
                branch: branch.into(),
                mover: None,
                stop_busy,
            },
        )
        .await
        .unwrap();
        let evs = read_events_until(c, Duration::from_secs(10), |e| {
            find_ack(e, req_id).is_some()
        })
        .await;
        assert!(
            matches!(find_ack(&evs, req_id), Some(ServerEvent::Ack { .. })),
            "switch to {branch}: {evs:?}"
        );
        evs
    };
    let parked = checkout(&mut c, "other", true).await;
    let row = agent_row(&parked).expect("the parked agent row");
    assert!(!row.alive);
    assert_eq!(row.branch.as_deref(), Some("main"));

    let session = SessionRef::Agent(agent_id.clone());
    let attach = ClientRequest::Attach {
        session: session.clone(),
        from_seq: None,
        cols: 100,
        rows: 24,
    };
    write_frame(&mut c, &attach).await.unwrap();
    let refused = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| matches!(e, ServerEvent::Error { .. }))
    })
    .await;
    assert!(
        refused
            .iter()
            .any(|e| matches!(e, ServerEvent::Error { message, .. }
            if message.starts_with("attach: session expects branch \"main\""))),
        "{refused:?}"
    );

    checkout(&mut c, "main", false).await;
    assert_eq!(git(&["branch", "--show-current"]), "main");
    write_frame(&mut c, &attach).await.unwrap();
    let resumed = read_events_until(&mut c, Duration::from_secs(10), |evs| {
        agent_row(evs).is_some_and(|a| a.alive)
    })
    .await;
    assert_eq!(agent_row(&resumed).unwrap().worktree_id, primary.id);
    poll_until(Duration::from_secs(5), async || {
        (std::fs::read_to_string(&spawns).unwrap().lines().count() == 2).then_some(())
    })
    .await;
    let spawned = std::fs::read_to_string(&spawns).unwrap();
    assert_eq!(
        spawned.lines().collect::<Vec<_>>(),
        [
            "--dangerously-skip-permissions",
            "--resume sid-parked --dangerously-skip-permissions"
        ]
    );
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
}

/// The SSH boundary runs locally; Git and the owning daemon remain real.
/// A projected host-only repo path catches accidental Git on the CLI machine.
#[tokio::test]
async fn branch_primary_remote_switch_uses_owner_and_rejects_stale_paths() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let repo = env.make_repo();
    assert!(std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["branch", "feature"])
        .status()
        .unwrap()
        .success());
    let mut daemon = env.spawn_daemon();
    let mut control = connect(&env.sock()).await;
    handshake(&mut control).await;
    add_project_get_main_worktree(&mut control, &repo).await;
    let bin = env.tmp.path().join("transport-bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(
        bin.join("ssh"),
        "#!/bin/sh\nfor arg do script=$arg; done\nexec /bin/sh -c \"$script\"\n",
    )
    .unwrap();
    std::fs::set_permissions(bin.join("ssh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    for stale in [false, true] {
        let proxy_dir = env
            .tmp
            .path()
            .join(if stale { "stale-proxy" } else { "host-proxy" });
        std::fs::create_dir(&proxy_dir).unwrap();
        let listener = tokio::net::UnixListener::bind(proxy_dir.join("daemon.sock")).unwrap();
        let mut upstream = connect(&env.sock()).await;
        let missing = env.tmp.path().join("missing-checkout");
        let host_repo = env.tmp.path().join("host-only-repository");
        let proxy = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            while let Some(request) = read_frame::<ClientRequest, _>(&mut client).await.unwrap() {
                assert!(
                    !matches!(request, ClientRequest::Input { .. }),
                    "remote destination must not cd the local terminal"
                );
                write_frame(&mut upstream, &request).await.unwrap();
                let events = read_events_until(&mut upstream, Duration::from_secs(10), |events| {
                    match &request {
                        ClientRequest::Hello { .. } => events
                            .iter()
                            .any(|e| matches!(e, ServerEvent::HelloOk { .. })),
                        ClientRequest::Subscribe => events
                            .iter()
                            .any(|e| matches!(e, ServerEvent::Snapshot { .. })),
                        ClientRequest::CheckoutPrimary { req_id, .. } => {
                            find_ack(events, *req_id).is_some()
                        }
                        other => panic!("unexpected request {other:?}"),
                    }
                })
                .await;
                for mut event in events {
                    if let ServerEvent::Snapshot {
                        projects,
                        worktrees,
                        ..
                    } = &mut event
                    {
                        for p in projects {
                            p.host = Some("fixture-host".into());
                            p.repo_path = host_repo.clone();
                        }
                        if stale {
                            for w in worktrees {
                                w.path = missing.clone();
                            }
                        }
                    }
                    write_frame(&mut client, &event).await.unwrap();
                }
            }
        });
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_nebula"));
        command.args(["switch", "feature", "--project", "repo@fixture-host"]);
        if stale {
            command.arg("--worktree");
        }
        let output = command
            .env("NEBULA_RUNTIME_DIR", &proxy_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
            .env("NEBULA_AGENT_ID", "term:local-shell")
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .current_dir(&repo)
            .output()
            .await
            .unwrap();
        proxy.await.unwrap();
        if stale {
            assert!(
                !output.status.success(),
                "stale remote row accepted: {output:?}"
            );
            assert!(output.stdout.is_empty());
        } else {
            assert!(output.status.success(), "{output:?}");
            let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(result["checked_out_in_primary"], true);
            assert_eq!(result["cd"], false);
            let head = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["branch", "--show-current"])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "feature");
            assert!(!repo.with_file_name("repo-worktrees").exists());
        }
    }
    write_frame(&mut control, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon.0);
}

/// A protocol proxy orders real daemon operations around the CLI's snapshots.
/// No Git/session implementation is substituted: both switches and the spawn
/// request reach the real disposable daemon.
#[tokio::test]
async fn branch_session_cli_rejects_a_checkout_switched_after_resolution() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    for args in [&["branch", "other"][..], &["checkout", "-b", "feature"][..]] {
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap()
            .status
            .success());
    }
    let _daemon = env.spawn_daemon();
    let mut control = connect(&env.sock()).await;
    handshake(&mut control).await;
    let primary = add_project_get_main_worktree(&mut control, &repo).await;
    let project = primary.project_id.clone();
    let proxy_dir = env.tmp.path().join("px");
    std::fs::create_dir(&proxy_dir).unwrap();
    let listener = tokio::net::UnixListener::bind(proxy_dir.join("daemon.sock")).unwrap();
    let mut upstream = connect(&env.sock()).await;
    let proxy =
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut resolved = false;
            loop {
                let request: ClientRequest = read_frame(&mut client).await.unwrap().unwrap();
                let switch = match &request {
                    ClientRequest::ResolveBranchCheckout { .. } => Some("main"),
                    ClientRequest::Subscribe if resolved => Some("other"),
                    _ => None,
                };
                if let Some(branch) = switch {
                    write_frame(
                        &mut control,
                        &ClientRequest::CheckoutPrimary {
                            req_id: 990,
                            project: project.clone(),
                            branch: branch.into(),
                            mover: None,
                            stop_busy: false,
                        },
                    )
                    .await
                    .unwrap();
                    let events = read_events_until(&mut control, Duration::from_secs(10), |e| {
                        find_ack(e, 990).is_some()
                    })
                    .await;
                    assert!(
                        matches!(find_ack(&events, 990), Some(ServerEvent::Ack { .. })),
                        "{events:?}"
                    );
                }
                write_frame(&mut upstream, &request).await.unwrap();
                let events = read_events_until(&mut upstream, Duration::from_secs(10), |events| {
                    match &request {
                        ClientRequest::Hello { .. } => events
                            .iter()
                            .any(|e| matches!(e, ServerEvent::HelloOk { .. })),
                        ClientRequest::Subscribe => events
                            .iter()
                            .any(|e| matches!(e, ServerEvent::Snapshot { .. })),
                        ClientRequest::ResolveBranchCheckout { req_id, .. }
                        | ClientRequest::CreateAgent { req_id, .. } => {
                            find_ack(events, *req_id).is_some()
                        }
                        other => panic!("unexpected CLI request: {other:?}"),
                    }
                })
                .await;
                for event in events {
                    write_frame(&mut client, &event).await.unwrap();
                }
                if matches!(request, ClientRequest::ResolveBranchCheckout { .. }) {
                    resolved = true;
                }
                if matches!(request, ClientRequest::CreateAgent { .. }) {
                    break;
                }
            }
            control
        });
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nebula"))
        .args([
            "agent",
            "new",
            "--project",
            "repo",
            "--worktree",
            "main",
            "--name",
            "race",
        ])
        .env("NEBULA_RUNTIME_DIR", &proxy_dir)
        .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
        .env_remove("NEBULA_AGENT_ID")
        .current_dir(&repo)
        .output()
        .await
        .unwrap();
    let mut control = proxy.await.unwrap();
    write_frame(&mut control, &ClientRequest::Shutdown)
        .await
        .unwrap();
    assert!(
        !output.status.success(),
        "a branch request must not become a physical selector: {output:?}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("expects branch \"main\""),
        "{output:?}"
    );
}

/// Fixtures only: no real agent, trust choice, user process or checkout.
#[tokio::test]
async fn mobile_keys_and_id_deletion_use_the_exact_pty() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let repo = env.make_repo();
    let capture = env.tmp.path().join("keys");
    let ready = env.tmp.path().join("ready");
    let script = env.tmp.path().join("recorder");
    std::fs::write(&script, format!("#!/usr/bin/python3\nimport os, tty\ntty.setraw(0)\nopen({:?}, 'w').close()\nwhile True:\n with open({:?}, 'ab', buffering=0) as f: f.write(os.read(0, 1024))\n", ready, capture)).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let main = add_project_get_main_worktree(&mut c, &repo).await;
    let id = create_agent_get_id(&mut c, &main.id, "fixture", 90).await;
    let cli = |args: &[&str]| {
        nebula_cmd()
            .args(args)
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .output()
            .unwrap()
    };
    poll_until(Duration::from_secs(10), async || {
        ready.exists().then_some(())
    })
    .await;
    assert!(ready.exists());
    let result = cli(&[
        "agent",
        "key",
        "--project",
        "repo",
        "--",
        id.as_str(),
        "Space",
    ]);
    assert!(!result.status.success());
    for key in ["Up", "Down", "Left", "Right", "Enter", "Escape", "Tab"] {
        let result = cli(&["agent", "key", "--project", "repo", "--", id.as_str(), key]);
        assert!(result.status.success(), "key {key}: {result:?}");
    }
    let expected = b"\x1b[A\x1b[B\x1b[D\x1b[C\r\x1b\t";
    poll_until(Duration::from_secs(2), async || {
        (std::fs::read(&capture).unwrap_or_default().len() >= expected.len()).then_some(())
    })
    .await;
    assert_eq!(std::fs::read(&capture).unwrap(), expected);
    // A caller cannot use a valid ID to delete a session in another project.
    write_frame(
        &mut c,
        &ClientRequest::DeleteAgentScoped {
            req_id: 91,
            id: id.clone(),
            project: nebula_core::ProjectId("other-project".into()),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |events| {
        events.iter().any(|e| {
            matches!(
                e,
                ServerEvent::Error {
                    req_id: Some(91),
                    ..
                }
            )
        })
    })
    .await;
    write_frame(
        &mut c,
        &ClientRequest::RenameAgent {
            req_id: 92,
            id: id.clone(),
            name: "renamed fixture".into(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, Duration::from_secs(5), |events| {
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::Ack { req_id: 92, .. }))
    })
    .await;
    let result = cli(&["agent", "delete-id", "--project", "repo", "--", id.as_str()]);
    assert!(result.status.success(), "{result:?}");
    let result = cli(&[
        "agent",
        "key",
        "--project",
        "repo",
        "--",
        id.as_str(),
        "Enter",
    ]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("no longer available"));
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

#[tokio::test]
async fn a_daemon_starting_on_a_log_from_before_the_limit_keeps_it_aside() {
    let env = TestEnv::new();
    let logs = env.tmp.path().join("data/state");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("daemon.log"), "the first old line\n").unwrap();
    let old = std::fs::OpenOptions::new()
        .write(true)
        .open(logs.join("daemon.log"))
        .unwrap();
    old.set_len(210 * 1024 * 1024).unwrap();
    let mut daemon = DaemonChild(
        nebula_cmd()
            .arg("daemon")
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
            .env("SHELL", "/bin/sh")
            .env("NEBULA_AGENT_CMD", "/bin/sh")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);

    let current = std::fs::read(logs.join("daemon.log")).unwrap();
    assert!(
        !current.is_empty() && current.len() < 1024 * 1024,
        "the daemon logged {} bytes",
        current.len()
    );
    let kept = std::fs::read(logs.join("daemon.log.old")).unwrap();
    assert_eq!(kept.len(), 210 * 1024 * 1024);
    assert!(kept.starts_with(b"the first old line\n"));
}

#[tokio::test]
async fn agent_key_takes_an_id_or_an_unambiguous_name() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let repo = env.make_repo();
    let captures = env.tmp.path().join("captures");
    std::fs::create_dir(&captures).unwrap();
    let script = env.tmp.path().join("recorder");
    std::fs::write(&script, format!("#!/usr/bin/python3\nimport os, tty\ntty.setraw(0)\npath = os.path.join({captures:?}, os.environ['NEBULA_AGENT_ID'])\nwith open(path, 'ab', buffering=0) as f:\n while True: f.write(os.read(0, 1024))\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let main = add_project_get_main_worktree(&mut c, &repo).await;
    let solo = create_agent_get_id(&mut c, &main.id, "solo", 90).await;
    let twin_a = create_agent_get_id(&mut c, &main.id, "twin", 91).await;
    let twin_b = create_agent_get_id(&mut c, &main.id, "twin", 92).await;
    let ready = [&solo, &twin_a, &twin_b].map(|id| captures.join(id.as_str()));
    poll_until(Duration::from_secs(10), async || {
        ready.iter().all(|path| path.exists()).then_some(())
    })
    .await;
    let cli = |args: &[&str]| {
        nebula_cmd()
            .args(args)
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .output()
            .unwrap()
    };
    let key =
        |target: &str, key: &str| cli(&["agent", "key", "--project", "repo", "--", target, key]);
    let typed = |id: &nebula_core::AgentId| std::fs::read(captures.join(id.as_str())).unwrap();

    let by_name = key("solo", "Tab");
    assert!(by_name.status.success(), "{by_name:?}");
    let ambiguous = key("twin", "Tab");
    assert!(!ambiguous.status.success(), "{ambiguous:?}");
    let said = String::from_utf8_lossy(&ambiguous.stderr).into_owned();
    assert!(
        said.contains(twin_a.as_str()) && said.contains(twin_b.as_str()),
        "{said}"
    );
    let by_id = key(twin_b.as_str(), "Enter");
    assert!(by_id.status.success(), "{by_id:?}");
    assert!(!key("nobody", "Tab").status.success());
    poll_until(Duration::from_secs(5), async || {
        (!typed(&solo).is_empty() && !typed(&twin_b).is_empty()).then_some(())
    })
    .await;
    assert_eq!(typed(&solo), b"\t");
    assert_eq!(typed(&twin_a), b"");
    assert_eq!(typed(&twin_b), b"\r");

    let by_name = cli(&["agent", "delete-id", "--project", "repo", "--", "solo"]);
    assert!(
        !by_name.status.success(),
        "delete-id takes an id only: {by_name:?}"
    );
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

#[tokio::test]
async fn mobile_safe_removal_preserves_dirty_unmerged_occupied_and_protected_checkouts() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let main = add_project_get_main_worktree(&mut c, &repo).await;
    let cli = |args: &[&str]| {
        nebula_cmd()
            .args(args)
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .output()
            .unwrap()
    };
    let result = cli(&["worktree", "new", "fixture", "--project", "repo"]);
    assert!(result.status.success(), "{result:?}");
    let result = cli(&["worktree", "list", "--project", "repo"]);
    let trees: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    let tree = trees
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["branch"] == "fixture")
        .unwrap();
    let id = tree["id"].as_str().unwrap();
    let path = tree["path"].as_str().unwrap();
    let remove = || {
        cli(&[
            "worktree",
            "delete-safe",
            "--project",
            "repo",
            "--",
            id,
            "fixture",
            path,
        ])
    };
    let result = cli(&[
        "worktree",
        "delete-safe",
        "--project",
        "repo",
        "--",
        main.id.as_str(),
        "main",
        main.path.to_str().unwrap(),
    ]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("protected"));
    let result = cli(&[
        "worktree",
        "delete-safe",
        "--project",
        "repo",
        "--",
        id,
        "stale-branch",
        path,
    ]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("changed"));
    std::fs::write(Path::new(path).join("untracked"), "keep me").unwrap();
    let result = remove();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Dirty checkout"));
    commit_file(Path::new(path), "untracked", "keep this commit");
    let result = remove();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Unmerged commits"));
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["merge", "--ff-only", "fixture"])
        .status()
        .unwrap();
    assert!(status.success());
    let agent = create_agent_get_id(
        &mut c,
        &nebula_core::WorktreeId(id.into()),
        "fixture agent",
        93,
    )
    .await;
    let result = remove();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Sessions still exist"));
    assert!(Path::new(path).join("untracked").exists());
    let result = cli(&[
        "agent",
        "delete-id",
        "--project",
        "repo",
        "--",
        agent.as_str(),
    ]);
    assert!(result.status.success(), "{result:?}");
    let result = cli(&[
        "worktree",
        "delete-safe",
        "--check",
        "--project",
        "repo",
        "--",
        id,
        "fixture",
        path,
    ]);
    assert!(result.status.success(), "{result:?}");
    assert!(Path::new(path).exists(), "check is side-effect-free");
    assert!(std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["worktree", "lock", path])
        .status()
        .unwrap()
        .success());
    let result = remove();
    assert!(
        !result.status.success(),
        "safe removal must not silently unlock and retry: {result:?}"
    );
    assert!(Path::new(path).exists());
    let listing = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&listing.stdout).contains("locked"));
    assert!(std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["worktree", "unlock", path])
        .status()
        .unwrap()
        .success());
    let result = remove();
    assert!(result.status.success(), "{result:?}");
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("branch: deleted — ancestor of main"),
        "{result:?}"
    );
    assert!(!Path::new(path).exists());
    assert!(repo.exists());
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["show-ref", "--verify", "--quiet", "refs/heads/fixture"])
        .status()
        .unwrap();
    assert!(
        !status.success(),
        "a branch its base contains goes with the checkout"
    );
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// Use literal peer versions so a simultaneous client/server constant change cannot mask a mismatch.
#[tokio::test]
async fn protocol35_handshake_accepts_repeated_probes_and_rejects_protocol34() {
    let env = TestEnv::new();
    let _daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    for _ in 0..2 {
        write_frame(
            &mut c,
            &ClientRequest::Hello {
                protocol_version: 35,
            },
        )
        .await
        .unwrap();
        let reply =
            tokio::time::timeout(Duration::from_secs(3), read_frame::<ServerEvent, _>(&mut c))
                .await
                .unwrap()
                .unwrap();
        assert!(
            matches!(
                reply,
                Some(ServerEvent::HelloOk {
                    protocol_version: 35,
                    ..
                })
            ),
            "{reply:?}"
        );
    }
    let mut old = connect(&env.sock()).await;
    write_frame(
        &mut old,
        &ClientRequest::Hello {
            protocol_version: 34,
        },
    )
    .await
    .unwrap();
    let reply = tokio::time::timeout(
        Duration::from_secs(3),
        read_frame::<ServerEvent, _>(&mut old),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(
            reply,
            Some(ServerEvent::Incompatible {
                daemon_protocol_version: 35
            })
        ),
        "{reply:?}"
    );
}

/// A fake agent CLI that records every byte its PTY hands it and echoes it
/// onto a `›` composer line that Enter clears, so a send can see its message
/// taken; a paste over 1,000 bytes shows as a placeholder, as Codex and Claude
/// draw it. `raw` picks the tty mode a running CLI uses; without it the tty
/// stays in line mode, as it is while a CLI is still booting.
fn input_recorder(env: &TestEnv, raw: bool) -> (PathBuf, PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let capture = env.tmp.path().join("input");
    let ready = env.tmp.path().join("ready");
    let script = env.tmp.path().join("recorder");
    let mode = if raw { "tty.setraw(0)\n" } else { "" };
    std::fs::write(
        &script,
        format!(
            r"#!/usr/bin/python3
import os, tty
{mode}open({ready:?}, 'w').close()
os.write(1, '\u203a '.encode())
paste = None
while True:
    data = os.read(0, 65536)
    with open({capture:?}, 'ab', buffering=0) as f:
        f.write(data)
    out = b''
    while data:
        if paste is None:
            start = data.find(b'\x1b[200~')
            head = data if start < 0 else data[:start]
            out += head.replace(b'\r', '\r\n\u203a '.encode())
            data = b'' if start < 0 else data[start + 6:]
            paste = None if start < 0 else b''
            continue
        end = data.find(b'\x1b[201~')
        paste += data if end < 0 else data[:end]
        data = b'' if end < 0 else data[end + 6:]
        if end >= 0:
            out += paste if len(paste) <= 1000 else b'[Pasted Content %d chars]' % len(paste)
            paste = None
    os.write(1, out)
"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, ready, capture)
}

/// A composer that keeps every Enter as text, so each send stays in its input.
fn stuck_composer(env: &TestEnv) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let ready = env.tmp.path().join("ready");
    let script = env.tmp.path().join("stuck");
    std::fs::write(
        &script,
        format!(
            "#!/usr/bin/python3\nimport os, tty\ntty.setraw(0)\nopen({ready:?}, 'w').close()\nline = b''\nwhile True:\n os.write(1, b'\\r\\x1b[K\\xe2\\x80\\xba ' + line)\n for b in os.read(0, 65536):\n  if b >= 32: line += bytes([b])\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, ready)
}

/// Each way a send can end has its own exit code and stderr word, so a caller
/// such as the web can tell a message left in the input from a busy input.
#[tokio::test]
async fn agent_send_reports_unconfirmed_busy_and_nothing_pending_apart() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let (script, ready) = stuck_composer(&env);
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let main = add_project_get_main_worktree(&mut c, &repo).await;
    create_agent_get_id(&mut c, &main.id, "fixture", 90).await;
    poll_until(Duration::from_secs(10), async || {
        ready.exists().then_some(())
    })
    .await;
    let send = |args: &[&str]| {
        let out = nebula_cmd()
            .args(["agent", "send", "--project", "repo"])
            .args(args)
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    for (args, code, word) in [
        (&["fixture", "first"][..], 3, "unconfirmed:"),
        (&["fixture", "other"][..], 4, "input busy:"),
        (
            &["--resubmit", "fixture", "other"][..],
            5,
            "nothing pending:",
        ),
        (&["--resubmit", "fixture", "first"][..], 3, "unconfirmed:"),
    ] {
        let (status, stderr) = send(args);
        assert_eq!(status, Some(code), "{args:?}: {stderr}");
        assert!(stderr.starts_with(word), "{args:?}: {stderr}");
    }
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

/// 4,200 bytes on one line, every word distinct so a cut shows where it fell.
fn long_single_line_message() -> String {
    (0..700)
        .map(|i| format!("w{i:04}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A tty hands a raw-mode reader a long line in pieces (1,022 bytes each on
/// macOS), and Claude Code keeps only the last piece of an unbracketed burst.
/// A bracketed paste is what lets the receiver put the pieces back together.
#[tokio::test]
async fn agent_send_delivers_a_long_line_as_one_bracketed_paste() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let (script, ready, capture) = input_recorder(&env, true);
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let main = add_project_get_main_worktree(&mut c, &repo).await;
    create_agent_get_id(&mut c, &main.id, "fixture", 90).await;
    poll_until(Duration::from_secs(10), async || {
        ready.exists().then_some(())
    })
    .await;
    assert!(ready.exists());

    let long = long_single_line_message();
    assert_eq!(long.len(), 4199);
    let mut expected = Vec::new();
    for (text, on_the_wire) in [
        ("short line", "short line\r".to_string()),
        ("two\nlines", "\x1b[200~two\nlines\x1b[201~\r".to_string()),
        (long.as_str(), format!("\x1b[200~{long}\x1b[201~\r")),
    ] {
        let result = nebula_cmd()
            .args([
                "agent",
                "send",
                "--paste",
                "--project",
                "repo",
                "--",
                "fixture",
                text,
            ])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        expected.extend_from_slice(on_the_wire.as_bytes());
        poll_until(Duration::from_secs(2), async || {
            (std::fs::read(&capture).unwrap_or_default().len() >= expected.len()).then_some(())
        })
        .await;
        assert_eq!(
            String::from_utf8_lossy(&std::fs::read(&capture).unwrap_or_default()),
            String::from_utf8_lossy(&expected)
        );
    }
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

/// A Claude worker reads a pasted message as quoted content, not as an
/// instruction, so a send that would go as a paste is refused unless asked for.
#[tokio::test]
async fn agent_send_refuses_paste_sized_text_and_sends_a_file_as_a_one_line_pointer() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let (script, ready, capture) = input_recorder(&env, true);
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let main = add_project_get_main_worktree(&mut c, &repo).await;
    create_agent_get_id(&mut c, &main.id, "fixture", 90).await;
    poll_until(Duration::from_secs(10), async || {
        ready.exists().then_some(())
    })
    .await;
    assert!(ready.exists());
    let send = |args: &[&str]| {
        nebula_cmd()
            .args(["agent", "send", "--project", "repo"])
            .args(args)
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .output()
            .unwrap()
    };

    let long = long_single_line_message();
    for text in [long.as_str(), "two\nlines"] {
        let result = send(&["--", "fixture", text]);
        assert_eq!(result.status.code(), Some(2), "{result:?}");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains(".scratch/") && stderr.contains("Read <path> and act on it."),
            "{result:?}"
        );
        assert_eq!(String::from_utf8_lossy(&result.stdout), "");
    }

    let scratch = repo.join(".scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let message = scratch.join("msg-fixture-1.md");
    std::fs::write(&message, &long).unwrap();
    for refused in [scratch.join("missing.md"), scratch.clone()] {
        let result = send(&["fixture", "--file", refused.to_str().unwrap()]);
        assert_eq!(result.status.code(), Some(2), "{result:?}");
    }
    assert_eq!(std::fs::read(&capture).unwrap_or_default(), b"");

    let result = send(&["fixture", "--file", message.to_str().unwrap()]);
    assert!(result.status.success(), "{result:?}");
    let expected = format!(
        "Read {} and act on it.\r",
        std::fs::canonicalize(&message).unwrap().display()
    );
    poll_until(Duration::from_secs(2), async || {
        (std::fs::read(&capture).unwrap_or_default().len() >= expected.len()).then_some(())
    })
    .await;
    assert_eq!(
        String::from_utf8_lossy(&std::fs::read(&capture).unwrap_or_default()),
        expected
    );
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

#[tokio::test]
async fn agent_new_writer_exits_2_naming_the_live_holder_unless_forced() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let script = env.tmp.path().join("idle-agent");
    write_executable(&script, "#!/bin/sh\nexec sleep 60\n");
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    add_project_get_main_worktree(&mut c, &repo).await;
    let cli = |args: &[&str]| {
        nebula_cmd()
            .args(args)
            .args(["--project", "repo"])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .output()
            .unwrap()
    };
    let spawn = |name: &str, flags: &[&str]| {
        let mut args = vec!["agent", "new", "--worktree", "main", "--name", name];
        args.extend_from_slice(flags);
        cli(&args)
    };

    let no_holder_warning = "warning: --force-writer: no live writer on main; it is only for a second writer the user approved";
    let lone = spawn("lone", &["--writer", "--force-writer"]);
    assert!(lone.status.success(), "{lone:?}");
    assert!(
        String::from_utf8_lossy(&lone.stderr).contains(no_holder_warning),
        "{lone:?}"
    );
    let show = cli(&["agent", "show", "lone"]);
    let shown: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(shown["writer"], true, "{show:?}");
    let archived = cli(&["agent", "archive", "lone"]);
    assert!(archived.status.success(), "{archived:?}");

    let holder = spawn("holder", &["--writer"]);
    assert!(holder.status.success(), "{holder:?}");
    let show = cli(&["agent", "show", "holder"]);
    let shown: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(shown["writer"], true, "{show:?}");

    for wait in ["0", "1"] {
        let second = spawn("second", &["--writer", "--writer-wait", wait]);
        assert_eq!(
            second.status.code(),
            Some(2),
            "--writer-wait {wait}: {second:?}"
        );
        assert_eq!(String::from_utf8_lossy(&second.stdout), "");
        assert!(
            String::from_utf8_lossy(&second.stderr).contains(
                "\"holder\" is the writer on main; wait for it, archive it, or pass --force-writer after the user approves two writers"
            ),
            "--writer-wait {wait}: {second:?}"
        );
    }

    for (name, flags, writer) in [
        ("forced", &["--writer", "--force-writer"][..], true),
        ("forced-alone", &["--force-writer"], true),
        ("reviewer", &[], false),
    ] {
        let out = spawn(name, flags);
        assert!(out.status.success(), "{name}: {out:?}");
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("no live writer"),
            "{name}: {out:?}"
        );
        let show = cli(&["agent", "show", name]);
        let shown: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
        assert_eq!(shown["writer"], writer, "{name}: {show:?}");
    }
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

#[tokio::test]
async fn switch_and_worktree_checkout_exit_non_zero_naming_the_primary_writer() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let git = |args: &[&str]| git(&repo, args);
    git(&["branch", "feat"]);
    git(&["commit", "--allow-empty", "-m", "second base"]);
    let second_base = git(&["rev-parse", "main"]);
    let script = env.tmp.path().join("idle-agent");
    write_executable(&script, "#!/bin/sh\nexec sleep 60\n");
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    add_project_get_main_worktree(&mut c, &repo).await;
    let cli = |args: &[&str]| {
        nebula_cmd()
            .args(args)
            .args(["--project", "repo"])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .output()
            .unwrap()
    };
    let holder = cli(&[
        "agent",
        "new",
        "--worktree",
        "main",
        "--name",
        "holder",
        "--writer",
    ]);
    assert!(holder.status.success(), "{holder:?}");

    std::fs::write(repo.join("README.md"), "writer edits").unwrap();
    for args in [
        &["switch", "feat"][..],
        &["switch", "feat", "--stop-busy"],
        &["worktree", "checkout", "feat"],
    ] {
        let out = cli(args);
        assert!(!out.status.success(), "{args:?}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("\"holder\" is the writer on main"),
            "{args:?}: {out:?}"
        );
        assert_eq!(git(&["branch", "--show-current"]), "main", "{args:?}");
    }

    let refused = cli(&["switch", "topic", "--from", "feat"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("holder"),
        "{refused:?}"
    );
    assert!(git(&["branch", "--list", "topic"]).is_empty());

    let archived = cli(&["agent", "archive", "holder"]);
    assert!(archived.status.success(), "{archived:?}");
    let dirty = cli(&["switch", "topic", "--from", "feat"]);
    assert!(!dirty.status.success(), "{dirty:?}");
    assert!(
        String::from_utf8_lossy(&dirty.stderr).contains("uncommitted"),
        "{dirty:?}"
    );
    assert!(git(&["branch", "--list", "topic"]).is_empty());
    git(&["restore", "README.md"]);
    let switched = cli(&["switch", "feat", "--stop-busy"]);
    assert!(switched.status.success(), "{switched:?}");
    assert_eq!(git(&["branch", "--show-current"]), "feat");
    let retry = cli(&["switch", "topic", "--from", "main"]);
    assert!(retry.status.success(), "{retry:?}");
    assert_eq!(git(&["branch", "--show-current"]), "topic");
    assert_eq!(git(&["rev-parse", "HEAD"]), second_base);
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

/// A second `agent new --writer` waits for the holder's PTY to end, then
/// spawns as the writer; the id it prints names the session wherever a
/// session name does.
#[tokio::test]
async fn agent_new_writer_waits_for_the_holder_then_spawns_and_its_id_resolves() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let script = env.tmp.path().join("short-agent");
    write_executable(&script, "#!/bin/sh\nexec sleep 3\n");
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    add_project_get_main_worktree(&mut c, &repo).await;
    let cli = |args: &[&str]| {
        let mut cmd = nebula_cmd();
        cmd.args(args)
            .args(["--project", "repo"])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir);
        cmd.output().unwrap()
    };
    let spawn = |name: &str| {
        cli(&[
            "agent",
            "new",
            "--worktree",
            "main",
            "--name",
            name,
            "--writer",
        ])
    };

    let holder = spawn("holder");
    assert!(holder.status.success(), "{holder:?}");
    let second = spawn("second");
    assert!(second.status.success(), "{second:?}");
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert_eq!(
        stderr.lines().filter(|l| l.contains("\"holder\"")).count(),
        1,
        "{second:?}"
    );
    let created: serde_json::Value = serde_json::from_slice(&second.stdout).unwrap();
    let id = created["id"].as_str().unwrap();
    assert!(!id.is_empty(), "{second:?}");

    let show = cli(&["agent", "show", id]);
    assert!(show.status.success(), "{show:?}");
    let shown: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(shown["name"], "second", "{show:?}");
    assert_eq!(shown["writer"], true, "{show:?}");
    for verb in ["read", "archive"] {
        let out = cli(&["agent", verb, id]);
        assert!(out.status.success(), "{verb}: {out:?}");
    }
    let show = cli(&["agent", "show", "second"]);
    let shown: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(shown["archived"], true, "{show:?}");
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

/// `agent new --no-code-mode` launches claude with Code Mode forced off on
/// its first spawn and again on `agent restart` after a daemon restart; a
/// plain spawn leaves the variable to the user's own settings, even when the
/// daemon itself was started with it set.
#[tokio::test]
async fn agent_new_no_code_mode_forces_code_mode_off_on_every_spawn() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let env_dir = env.tmp.path().join("agent-env");
    let script = env.tmp.path().join("env-agent");
    write_executable(
        &script,
        &format!(
            "#!/bin/sh\nenv | grep -e '^NEBULA_' -e '^CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=' > '{}'/$NEBULA_AGENT_ID.env\nexec sleep 600\n",
            env_dir.display()
        ),
    );
    std::fs::create_dir_all(&env_dir).unwrap();
    let mut daemon = env.spawn_daemon_with(
        script.to_str().unwrap(),
        &[("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE", "0")],
    );
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    add_project_get_main_worktree(&mut c, &repo).await;
    let cli = |args: &[&str]| {
        let mut cmd = nebula_cmd();
        cmd.args(args)
            .args(["--project", "repo"])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        out
    };
    let show = |name: &str| {
        serde_json::from_slice::<serde_json::Value>(&cli(&["agent", "show", name]).stdout).unwrap()
    };
    let env_file =
        |shown: &serde_json::Value| env_dir.join(format!("{}.env", shown["id"].as_str().unwrap()));

    cli(&[
        "agent",
        "new",
        "--worktree",
        "main",
        "--name",
        "browser",
        "--no-code-mode",
    ]);
    cli(&["agent", "new", "--worktree", "main", "--name", "plain"]);
    let browser = show("browser");
    let plain = show("plain");
    assert_eq!(browser["code_mode_off"], true, "{browser}");
    assert_eq!(plain["code_mode_off"], false, "{plain}");
    let browser_env = read_env_file(&env_file(&browser)).await;
    assert_eq!(
        browser_env
            .get("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE")
            .map(String::as_str),
        Some("0")
    );
    let plain_env = read_env_file(&env_file(&plain)).await;
    assert_eq!(plain_env.get("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE"), None);

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
    std::fs::remove_file(env_file(&browser)).unwrap();
    let mut daemon = env.spawn_daemon_with(
        script.to_str().unwrap(),
        &[("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE", "1")],
    );
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    assert_eq!(show("browser")["code_mode_off"], true);
    cli(&["agent", "restart", "browser"]);
    let restarted_env = read_env_file(&env_file(&browser)).await;
    assert_eq!(
        restarted_env
            .get("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE")
            .map(String::as_str),
        Some("0")
    );
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

#[tokio::test]
async fn agent_new_records_the_session_that_spawned_it() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let script = env.tmp.path().join("idle-agent");
    write_executable(&script, "#!/bin/sh\nexec sleep 60\n");
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    add_project_get_main_worktree(&mut c, &repo).await;
    let cli = |args: &[&str], agent_id: Option<&str>| {
        let mut cmd = nebula_cmd();
        cmd.args(args)
            .args(["--project", "repo"])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir);
        if let Some(id) = agent_id {
            cmd.env("NEBULA_AGENT_ID", id);
        }
        cmd.output().unwrap()
    };
    let spawn = |name: &str, agent_id: Option<&str>| {
        let out = cli(
            &["agent", "new", "--worktree", "main", "--name", name],
            agent_id,
        );
        assert!(out.status.success(), "{name}: {out:?}");
        let show = cli(&["agent", "show", name], None);
        serde_json::from_slice::<serde_json::Value>(&show.stdout).unwrap()
    };

    let lead = spawn("lead", None);
    assert_eq!(lead["spawned_by"], serde_json::Value::Null, "{lead}");
    let lead_id = lead["id"].as_str().unwrap();
    let worker = spawn("worker", Some(lead_id));
    assert_eq!(worker["spawned_by"], lead_id, "{worker}");
    let from_shell = spawn("from-shell", Some("term:tab"));
    assert_eq!(
        from_shell["spawned_by"],
        serde_json::Value::Null,
        "{from_shell}"
    );

    let list = cli(&["agent", "list"], None);
    let listed: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    let spawner_of = |name: &str| {
        listed
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == name)
            .unwrap()["spawned_by"]
            .clone()
    };
    assert_eq!(spawner_of("worker"), lead_id, "{listed}");
    assert_eq!(spawner_of("lead"), serde_json::Value::Null, "{listed}");
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

#[tokio::test]
async fn agent_new_writer_on_a_host_applies_the_rule_there() {
    let host_env = TestEnv::new();
    let repo = host_env.make_repo();
    let idle = host_env.tmp.path().join("idle-agent");
    write_executable(&idle, "#!/bin/sh\nexec sleep 60\n");
    let mut host_daemon = host_env.spawn_daemon_with_agent_cmd(idle.to_str().unwrap());
    let host_vars = format!(
        "NEBULA_RUNTIME_DIR='{}' NEBULA_DATA_DIR='{}'",
        host_env.runtime_dir.display(),
        host_env.tmp.path().join("data").display(),
    );
    let proxy = format!("{host_vars} '{}' proxy", env!("CARGO_BIN_EXE_nebula"));

    let env = TestEnv::new();
    let mut daemon = env.spawn_daemon_with("/bin/sh", &[("NEBULA_RELAY_CMD", proxy.as_str())]);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
            host: Some("testhost".into()),
        },
    )
    .await
    .unwrap();
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    read_events_until(&mut c, Duration::from_secs(15), |evs| {
        find_ack(evs, 1).is_some()
            && evs.iter().any(|e| {
                matches!(e, ServerEvent::EntityUpserted { entity: Entity::Worktree(w) } if w.is_main)
            })
    })
    .await;

    let checker_bin = |name: &str, body: &str| {
        let bin = env.tmp.path().join(name);
        write_executable(&bin.join("nebula-sync-skills"), body);
        bin
    };
    let in_sync = checker_bin("in-sync", "#!/bin/sh\necho 'differ: 0'\n");
    let cli_with = |args: &[&str], checker: &Path, data: &str| {
        nebula_cmd()
            .args(args)
            .args(["--project", "repo@testhost"])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join(data))
            .env(
                "PATH",
                format!("{}:{}", checker.display(), std::env::var("PATH").unwrap()),
            )
            .output()
            .unwrap()
    };
    let cli = |args: &[&str]| cli_with(args, &in_sync, "data");
    let spawn = |name: &str| {
        cli(&[
            "agent",
            "new",
            "--worktree",
            "main",
            "--name",
            name,
            "--writer",
        ])
    };
    let writer_of = |name: &str| {
        let show = cli(&["agent", "show", name]);
        serde_json::from_slice::<serde_json::Value>(&show.stdout).unwrap()["writer"].clone()
    };

    let holder = spawn("holder");
    assert!(holder.status.success(), "{holder:?}");
    assert_eq!(String::from_utf8_lossy(&holder.stderr), "");
    assert_eq!(writer_of("holder"), true);
    let second = cli(&[
        "agent",
        "new",
        "--worktree",
        "main",
        "--name",
        "second",
        "--writer",
        "--writer-wait",
        "1",
    ]);
    assert_eq!(second.status.code(), Some(2), "{second:?}");
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("\"holder\" is the writer on main;"),
        "{second:?}"
    );

    let spawn_checked = |name: &str, checker: &Path, data: &str| {
        let out = cli_with(
            &["agent", "new", "--worktree", "main", "--name", name],
            checker,
            data,
        );
        assert!(out.status.success(), "{out:?}");
        let show = cli(&["agent", "show", name]);
        assert!(show.status.success(), "{name} was not created: {show:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    let drift = checker_bin("drift", "#!/bin/sh\necho 'differ: 2'\n");
    assert_eq!(
        spawn_checked("drifted", &drift, "data-drift"),
        "warning: skills on testhost differ from this machine (2 files); run scripts/sync-skills.sh testhost\n"
    );
    let broken = checker_bin("broken", "#!/bin/sh\necho 'ssh: no route' >&2\nexit 255\n");
    assert_eq!(
        spawn_checked("unchecked", &broken, "data-broken"),
        "warning: could not check skills on testhost (check failed — ssh: no route); going ahead\n"
    );
    assert_eq!(spawn_checked("unchecked-again", &broken, "data-broken"), "");
    let hung = checker_bin("hung", "#!/bin/sh\nsleep 120\n");
    let (done_tx, done) = std::sync::mpsc::channel();
    let stderr = std::thread::scope(|scope| {
        scope.spawn(|| done_tx.send(spawn_checked("past-a-hang", &hung, "data-hung")));
        done.recv_timeout(Duration::from_secs(15))
            .expect("a hung check held the spawn for 15s")
    });
    assert!(
        stderr.starts_with("warning: could not check skills on testhost (")
            && stderr.ends_with("); going ahead\n"),
        "{stderr}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
    let mut h = connect(&host_env.sock()).await;
    handshake(&mut h).await;
    write_frame(&mut h, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut host_daemon.0);
}

#[tokio::test]
async fn keyed_agent_new_reports_how_to_upgrade_a_daemon_that_closes_on_lookup() {
    let env = TestEnv::new();
    let mut daemon = env.spawn_daemon();
    let mut control = connect(&env.sock()).await;
    handshake(&mut control).await;
    add_project_get_main_worktree(&mut control, &env.make_repo()).await;
    let (gate, real) = install_socket_gate(&env);
    let mut upstream = connect(&real).await;
    let old_daemon = tokio::spawn(async move {
        let mut client = hold_next(&gate).await;
        loop {
            let req = read_frame::<ClientRequest, _>(&mut client)
                .await
                .unwrap()
                .unwrap();
            match req {
                ClientRequest::FindClientRequest { .. } => break,
                ClientRequest::Hello { .. } | ClientRequest::Subscribe => {
                    write_frame(&mut upstream, &req).await.unwrap();
                    let event = read_frame::<ServerEvent, _>(&mut upstream)
                        .await
                        .unwrap()
                        .unwrap();
                    write_frame(&mut client, &event).await.unwrap();
                }
                other => panic!("unexpected request {other:?}"),
            }
        }
    });
    let runtime_dir = env.runtime_dir.clone();
    let out = tokio::task::spawn_blocking(move || {
        nebula_cmd()
            .args(["agent", "new", "--project", "repo", "--client-request-id=k"])
            .env("NEBULA_RUNTIME_DIR", runtime_dir)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    old_daemon.await.unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        stderr.contains("--client-request-id") && stderr.contains("restart"),
        "{stderr}"
    );
    write_frame(&mut control, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon.0);
}

/// A daemon from before the writer claim speaks protocol 29: it answers
/// any other Hello with `Incompatible` and closes, as server.rs does.
#[tokio::test]
async fn agent_new_writer_against_a_protocol29_daemon_stops_at_the_handshake() {
    let env = TestEnv::new();
    std::fs::create_dir_all(&env.runtime_dir).unwrap();
    let listener = tokio::net::UnixListener::bind(env.sock()).unwrap();
    let old_daemon = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let Some(ClientRequest::Hello { protocol_version }) =
            read_frame::<ClientRequest, _>(&mut stream).await.unwrap()
        else {
            panic!("the client must open with Hello");
        };
        let reply = if protocol_version == 29 {
            ServerEvent::HelloOk {
                protocol_version: 29,
                daemon_pid: std::process::id(),
            }
        } else {
            ServerEvent::Incompatible {
                daemon_protocol_version: 29,
            }
        };
        write_frame(&mut stream, &reply).await.unwrap();
    });
    let runtime_dir = env.runtime_dir.clone();
    let out = tokio::task::spawn_blocking(move || {
        nebula_cmd()
            .args(["agent", "new", "--worktree", "main", "--writer"])
            .env("NEBULA_RUNTIME_DIR", runtime_dir)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    old_daemon.await.unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(&format!(
            "daemon speaks protocol v29, this client v{PROTOCOL_VERSION} — run `nebula refresh` (keeps agent sessions)"
        )),
        "{out:?}"
    );
}

/// A tty still in line mode silently drops whatever does not fit its input
/// queue, so the write "succeeds" for text the CLI will never read.
#[tokio::test]
async fn agent_send_refuses_a_long_message_the_tty_would_drop() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let (script, ready, capture) = input_recorder(&env, false);
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let main = add_project_get_main_worktree(&mut c, &repo).await;
    create_agent_get_id(&mut c, &main.id, "fixture", 90).await;
    poll_until(Duration::from_secs(10), async || {
        ready.exists().then_some(())
    })
    .await;
    assert!(ready.exists());

    let result = nebula_cmd()
        .args([
            "agent",
            "send",
            "--paste",
            "--project",
            "repo",
            "--",
            "fixture",
            &long_single_line_message(),
        ])
        .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
        .output()
        .unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("line mode"),
        "{result:?}"
    );
    assert_eq!(String::from_utf8_lossy(&result.stdout), "");
    assert_eq!(std::fs::read(&capture).unwrap_or_default(), b"");
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

async fn create_terminal_get_id(
    c: &mut UnixStream,
    worktree: &nebula_core::WorktreeId,
    req_id: u64,
) -> nebula_core::TerminalId {
    write_frame(
        c,
        &ClientRequest::CreateTerminal {
            expected_branch: None,
            req_id,
            worktree: worktree.clone(),
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(c, Duration::from_secs(5), |evs| {
        find_ack(evs, req_id).is_some()
    })
    .await;
    let Some(ServerEvent::Ack {
        created: Some(EntityId::Terminal(id)),
        ..
    }) = find_ack(&events, req_id)
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    id.clone()
}

async fn exit_terminal(c: &mut UnixStream, id: &nebula_core::TerminalId) {
    write_frame(
        c,
        &ClientRequest::Input {
            session: SessionRef::Terminal(id.clone()),
            data: b"exit\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(c, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(e,
        ServerEvent::EntityUpserted { entity: Entity::Terminal(t) } if t.id == *id && !t.alive)
        })
    })
    .await;
}

async fn archive_agent(c: &mut UnixStream, id: &nebula_core::AgentId, req_id: u64) {
    write_frame(
        c,
        &ClientRequest::ArchiveAgent {
            req_id,
            id: id.clone(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(c, Duration::from_secs(5), |evs| {
        find_ack(evs, req_id).is_some()
    })
    .await;
    assert!(
        matches!(find_ack(&events, req_id), Some(ServerEvent::Ack { .. })),
        "ArchiveAgent failed: {events:#?}"
    );
}

fn new_worktree(cli: &dyn Fn(&[&str]) -> std::process::Output, branch: &str) -> (String, String) {
    let result = cli(&["worktree", "new", branch, "--project", "repo"]);
    assert!(result.status.success(), "{result:?}");
    let result = cli(&["worktree", "list", "--project", "repo"]);
    let trees: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    let tree = trees
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["branch"] == branch)
        .unwrap();
    (
        tree["id"].as_str().unwrap().to_string(),
        tree["path"].as_str().unwrap().to_string(),
    )
}

fn worktree_ids(cli: &dyn Fn(&[&str]) -> std::process::Output) -> Vec<String> {
    let result = cli(&["worktree", "list", "--project", "repo"]);
    let trees: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    trees
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn safe_removal_takes_archived_sessions_only_with_the_flag_and_never_live_ones() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    add_project_get_main_worktree(&mut c, &repo).await;
    let cli = |args: &[&str]| {
        nebula_cmd()
            .args(args)
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .output()
            .unwrap()
    };
    let (id, path) = new_worktree(&cli, "fixture");
    let wid = nebula_core::WorktreeId(id.clone());
    let agent = create_agent_get_id(&mut c, &wid, "archived agent", 2).await;
    archive_agent(&mut c, &agent, 3).await;
    let _ = std::fs::remove_dir_all(Path::new(&path).join(".claude"));
    let term = create_terminal_get_id(&mut c, &wid, 4).await;
    let remove = |flags: &[&str]| {
        let mut args = vec!["worktree", "delete-safe", "--project", "repo"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--", id.as_str(), "fixture", path.as_str()]);
        cli(&args)
    };

    let result = remove(&["--with-archived"]);
    assert!(
        !result.status.success(),
        "a live terminal always refuses: {result:?}"
    );
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("1 live"),
        "{result:?}"
    );

    exit_terminal(&mut c, &term).await;
    let result = remove(&[]);
    assert!(!result.status.success(), "{result:?}");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("1 archived session(s) and 1 finished terminal(s)")
            && stderr.contains("--with-archived"),
        "{stderr}"
    );

    let result = remove(&["--check", "--with-archived"]);
    assert!(result.status.success(), "{result:?}");
    let stdout = String::from_utf8_lossy(&result.stdout);
    for criterion in [
        "files: ok",
        "base: ok — main (from created_from `main`)",
        "merged: ok — ancestor",
        "sessions: ok",
    ] {
        assert!(
            stdout.contains(criterion),
            "missing {criterion:?} in {stdout}"
        );
    }
    assert!(Path::new(&path).exists(), "check is side-effect-free");

    let result = remove(&["--with-archived"]);
    assert!(result.status.success(), "{result:?}");
    assert!(!Path::new(&path).exists());
    read_events_until(&mut c, Duration::from_secs(5), |evs| {
        evs.iter().any(
            |e| matches!(e, ServerEvent::EntityRemoved { id: EntityId::Agent(a) } if *a == agent),
        ) && evs.iter().any(
            |e| matches!(e, ServerEvent::EntityRemoved { id: EntityId::Terminal(t) } if *t == term),
        )
    })
    .await;
    assert!(!worktree_ids(&cli).contains(&id));
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

#[tokio::test]
async fn prune_drops_ghost_rows_but_never_one_with_a_live_session() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    add_project_get_main_worktree(&mut c, &repo).await;
    let cli = |args: &[&str]| {
        nebula_cmd()
            .args(args)
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .output()
            .unwrap()
    };
    let (ghost, ghost_path) = new_worktree(&cli, "ghost");
    let (busy, busy_path) = new_worktree(&cli, "busy");
    let (plain, plain_path) = new_worktree(&cli, "plain");
    let agent = create_agent_get_id(
        &mut c,
        &nebula_core::WorktreeId(ghost.clone()),
        "archived agent",
        2,
    )
    .await;
    archive_agent(&mut c, &agent, 3).await;
    create_terminal_get_id(&mut c, &nebula_core::WorktreeId(busy.clone()), 4).await;
    for path in [&ghost_path, &busy_path, &plain_path] {
        std::fs::remove_dir_all(path).unwrap();
    }
    assert!(std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["worktree", "prune"])
        .status()
        .unwrap()
        .success());
    let synced = poll_until(Duration::from_secs(5), async || {
        (!worktree_ids(&cli).contains(&plain)).then_some(())
    })
    .await;
    assert!(
        synced.is_some(),
        "the sync drops a pruned row no session points at"
    );
    assert!(
        worktree_ids(&cli).contains(&ghost),
        "the sync keeps a ghost row that sessions point at"
    );

    let result = cli(&["worktree", "prune", "--check", "--project", "repo"]);
    assert!(
        !result.status.success(),
        "a kept ghost row is a refusal: {result:?}"
    );
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        stdout.contains("ghost ghost") && stdout.contains("--with-archived"),
        "{stdout}"
    );
    assert!(
        stdout.contains("ghost busy") && stdout.contains("1 live"),
        "{stdout}"
    );

    let result = cli(&[
        "worktree",
        "prune",
        "--check",
        "--with-archived",
        "--project",
        "repo",
    ]);
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        stdout.contains("ghost ghost") && stdout.contains("go with it"),
        "{stdout}"
    );
    assert!(
        worktree_ids(&cli).contains(&ghost),
        "check is side-effect-free"
    );

    let result = cli(&["worktree", "prune", "--with-archived", "--project", "repo"]);
    assert!(
        !result.status.success(),
        "the live row is still refused: {result:?}"
    );
    let ids = worktree_ids(&cli);
    assert!(
        !ids.contains(&ghost),
        "the archived-only ghost row is dropped"
    );
    assert!(
        ids.contains(&busy),
        "a row with a live session is never dropped"
    );
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn version_build_id() -> String {
    let out = nebula_cmd().arg("--version").output().unwrap();
    let line = String::from_utf8(out.stdout).unwrap();
    let id = line.trim().rsplit_once('(').unwrap().1;
    id.strip_suffix(')').unwrap().to_string()
}

#[tokio::test]
async fn version_and_daemon_report_the_git_build() {
    let head = std::process::Command::new("git")
        .args([
            "-C",
            env!("CARGO_MANIFEST_DIR"),
            "rev-parse",
            "--short=7",
            "HEAD",
        ])
        .output()
        .unwrap();
    let sha = String::from_utf8(head.stdout).unwrap().trim().to_string();
    let version = nebula_cmd().arg("--version").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    let prefix = format!("nebula {} ({sha}", env!("CARGO_PKG_VERSION"));
    let suffix = version
        .trim()
        .strip_prefix(&prefix)
        .unwrap_or_else(|| panic!("`{version}` should start with `{prefix}`"));
    assert!(suffix == ")" || suffix == "-dirty)", "{version}");

    let env = TestEnv::new();
    let daemon_build = || {
        nebula_cmd()
            .arg("_daemon-build")
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
            .output()
            .unwrap()
    };
    assert!(!daemon_build().status.success(), "no daemon, no build");
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let out = daemon_build();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        version_build_id()
    );
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

/// The SSH boundary runs locally against a fake host home; the skills check
/// is the real sync-skills script, on two disposable homes.
#[tokio::test]
async fn remote_status_reports_binary_and_skills_drift() {
    let env = TestEnv::new();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let laptop = env.tmp.path().join("laptop");
    let host = env.tmp.path().join("host");
    let put = |home: &Path, rel: &str, body: &str| {
        let path = home.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    };
    put(&laptop, ".claude/skills/same/SKILL.md", "same");
    put(&host, ".claude/skills/same/SKILL.md", "same");
    put(&laptop, ".claude/skills/edited/SKILL.md", "new text");
    put(&host, ".claude/skills/edited/SKILL.md", "old text");
    put(&host, ".claude/skills/removed/SKILL.md", "gone locally");
    put(&laptop, ".claude/skills/tool/node_modules/x.js", "excluded");
    put(&laptop, ".claude/CLAUDE.md", "rules");
    put(&host, ".claude/CLAUDE.md", "rules");
    // The sync rewrites a laptop-home link onto the host's home: not drift.
    std::os::unix::fs::symlink(
        "/Users/me/.agents/skills/linked",
        laptop.join(".claude/skills/linked"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        host.join(".agents/skills/linked"),
        host.join(".claude/skills/linked"),
    )
    .unwrap();
    // Same content, different mtime: not drift.
    let old = std::fs::File::options()
        .write(true)
        .open(host.join(".claude/skills/same/SKILL.md"))
        .unwrap();
    old.set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();

    let bin = env.tmp.path().join("laptop-bin");
    write_executable(
        &bin.join("ssh"),
        &format!(
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in -o) shift 2;; --) shift; break;; -*) shift;; *) break;; esac; done\n\
             shift\ncd '{h}' && HOME='{h}' exec /bin/sh -c \"$*\"\n",
            h = host.display()
        ),
    );
    std::os::unix::fs::symlink(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/sync-skills.sh"),
        bin.join("nebula-sync-skills"),
    )
    .unwrap();
    let host_nebula = |id: &str| {
        write_executable(
            &host.join(".local/bin/nebula"),
            &format!(
                "#!/bin/sh\ncase \"$1\" in --version) echo 'nebula 0.6.0 ({id})';; _daemon-build) echo {id};; esac\n"
            ),
        )
    };
    let status = || {
        let out = nebula_cmd()
            .args(["remote", "fixture-host", "status"])
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
            .env("HOME", &laptop)
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let local = version_build_id();

    host_nebula("0000000");
    let out = status();
    assert!(
        out.contains("fixture-host: daemon: running (build 0000000)\n"),
        "{out}"
    );
    assert!(
        out.contains(&format!("binary: 0000000 vs local {local} (differs)\n")),
        "{out}"
    );
    assert!(out.contains("skills: 2 files differ\n"), "{out}");

    host_nebula(&local);
    std::fs::remove_dir_all(host.join(".claude/skills/removed")).unwrap();
    put(&host, ".claude/skills/edited/SKILL.md", "new text");
    let out = status();
    let verdict = if local.ends_with("-dirty") {
        "unknown"
    } else {
        "same"
    };
    assert!(
        out.contains(&format!("binary: {local} vs local {local} ({verdict})\n")),
        "{out}"
    );
    assert!(out.contains("skills: in sync\n"), "{out}");
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon.0);
}

/// Mobile lists receive persistent lifecycle activity, never the time of a list request.
#[tokio::test]
async fn agent_list_exposes_persistent_status_activity() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let agent_id = create_agent_get_id(&mut c, &worktree.id, "activity", 2).await;
    let session = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: session.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let mut observations = Vec::new();
    for (progress, expected) in [
        ("3", nebula_core::AgentStatus::Running),
        ("0", nebula_core::AgentStatus::Finished),
    ] {
        write_frame(
            &mut c,
            &ClientRequest::Input {
                session: session.clone(),
                data: format!("printf '\\033]9;4;{progress};\\007'\n").into_bytes(),
            },
        )
        .await
        .unwrap();
        let events = read_events_until(&mut c, Duration::from_secs(10), |events| {
            events.iter().any(|event| {
                matches!(event, ServerEvent::StatusChanged { agent, status, .. }
                if *agent == agent_id && *status == expected)
            })
        })
        .await;
        let stamp = events
            .iter()
            .find_map(|event| match event {
                ServerEvent::StatusChanged {
                    agent,
                    status,
                    changed_at,
                } if *agent == agent_id && *status == expected => Some(*changed_at),
                _ => None,
            })
            .unwrap();
        for _ in 0..2 {
            let output = nebula_cmd()
                .args(["agent", "list", "--project", "repo"])
                .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
                .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
                .output()
                .unwrap();
            let rows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            observations.push((stamp, rows[0]["status_changed_at"].as_i64()));
        }
    }
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    assert!(
        observations
            .iter()
            .all(|(stamp, listed)| *stamp > 0 && *listed == Some(*stamp)),
        "each poll must expose the exact persisted status event timestamp: {observations:?}"
    );
    assert!(
        observations[2].0 > observations[0].0,
        "completion must advance activity"
    );
}

#[tokio::test]
async fn heartbeat_status_observes_registered_checkouts_without_triggering_a_pass() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let linked = env.tmp.path().join("elsewhere");
    assert!(std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["worktree", "add", "-b", "topic"])
        .arg(&linked)
        .status()
        .unwrap()
        .success());
    let seed = |root: &Path, effort: &str, header: &str| {
        let dir = root.join(".scratch").join(effort);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("orchestration.md"), header).unwrap();
    };
    seed(&repo, "live", "Queue: open\nSession: lead");
    seed(&linked, "invalid", "Queue: open\nHost: local");
    seed(&linked, "closed", "Queue: done");
    seed(env.tmp.path(), "outside", "Queue: done");
    let fixture = env.tmp.path().join("working");
    std::fs::write(&fixture, "say • Working (12s)\nsay ›\nwait\n").unwrap();
    let replay = format!(
        "{}/tests/replay/agent {}",
        env!("CARGO_MANIFEST_DIR"),
        fixture.display()
    );
    let mut daemon = env.spawn_daemon_with(&replay, &[("NEBULA_HEARTBEAT_MS", "1000")]);
    let mut conn = connect(&env.sock()).await;
    handshake(&mut conn).await;
    let wt = add_project_get_main_worktree(&mut conn, &repo).await;
    let lead = create_agent_get_id(&mut conn, &wt.id, "lead", 2).await;
    attach_agent(&mut conn, &lead).await;
    let status = |args: &[&str]| {
        let out = nebula_cmd()
            .arg("status")
            .args(args)
            .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
            .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let json = || serde_json::from_str::<serde_json::Value>(&status(&["--json"])).unwrap();
    let report = poll_until(Duration::from_secs(8), async || {
        let data = json();
        data["checkpoints"]
            .as_array()?
            .iter()
            .any(|c| c["state"] == "busy")
            .then_some(data)
    })
    .await
    .expect("periodic pass never observed working lead");
    let rows = report["checkpoints"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows.iter().all(|c| c["project"] == "repo"));
    let row = |name| rows.iter().find(|c| c["effort"] == name).unwrap();
    assert_eq!(row("live")["session_id"], lead.as_str());
    assert!(row("invalid")["state"]["malformed"]["reason"]
        .as_str()
        .unwrap()
        .contains("Host:"));
    assert_eq!(row("closed")["state"], "done");
    assert_eq!(report["last_trigger"], "interval");
    assert_eq!(report["acting"], true, "{report}");

    write_frame(&mut conn, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon);
    let _quiet = env.spawn_daemon_with(&replay, &[("NEBULA_HEARTBEAT_MS", "3600000")]);
    connect(&env.sock()).await;
    let report = poll_until(Duration::from_secs(8), async || {
        let data = json();
        (data["pass_count"] == 1).then_some(data)
    })
    .await
    .expect("boot pass never completed");
    assert_eq!(report["last_trigger"], "boot");
    for _ in 0..3 {
        assert_eq!(json()["pass_count"], 1, "a read ran a pass");
    }
    let last_pass = report["last_pass_ms"].as_u64().unwrap() / 1000;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    assert!(!unsafe { libc::localtime_r(&(last_pass as libc::time_t), &mut tm) }.is_null());
    let clock = format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
    let text = status(&[]);
    for field in [
        "repo/live",
        "Host:",
        "invalid/orchestration.md",
        &format!("last pass {clock} ("),
    ] {
        assert!(text.contains(field), "{field}: {text}");
    }
}

#[tokio::test]
async fn wake_daemon_shutdown_waits_for_hup_immune_children() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let script = env.tmp.path().join("stubborn.sh");
    write_executable(
        &script,
        "#!/bin/sh\ntrap '' HUP\necho $$ > \"$NEBULA_AGENT_ID.pid\"\nexec sleep 30\n",
    );
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
    let mut conn = connect(&env.sock()).await;
    handshake(&mut conn).await;
    let worktree = add_project_get_main_worktree(&mut conn, &repo).await;
    let live = create_agent_get_id(&mut conn, &worktree.id, "live", 2).await;
    let stopping = create_agent_get_id(&mut conn, &worktree.id, "stopping", 3).await;
    let live_pid = read_pidfile(&repo.join(format!("{live}.pid"))).await;
    let stopping_pid = read_pidfile(&repo.join(format!("{stopping}.pid"))).await;
    archive_agent(&mut conn, &stopping, 4).await;

    write_frame(&mut conn, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon);
    let survivors: Vec<_> = [live_pid, stopping_pid]
        .into_iter()
        .filter(|&pid| pid_alive(pid))
        .collect();
    for pid in &survivors {
        std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap();
    }
    assert!(
        survivors.is_empty(),
        "PTY children survived daemon shutdown: {survivors:?}"
    );
}

#[tokio::test]
async fn wake_shutdown_signals_a_stalled_writer_and_a_spawning_agent() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let script = env.tmp.path().join("stall.sh");
    write_executable(
        &script,
        r#"#!/bin/sh
if [ -f "$NEBULA_AGENT_ID.pid" ]; then
    trap '' HUP
    echo $$ > restarted.pid
else
    stty raw -echo
    echo $$ > "$NEBULA_AGENT_ID.pid"
    read -r line
    echo $$ > writing.pid
fi
exec sleep 30
"#,
    );
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());
    let mut control = connect(&env.sock()).await;
    handshake(&mut control).await;
    let wt = add_project_get_main_worktree(&mut control, &repo).await;
    let writer = create_agent_get_id(&mut control, &wt.id, "writer", 2).await;
    let lead = create_agent_get_id(&mut control, &wt.id, "lead", 3).await;
    let writer_pid = read_pidfile(&repo.join(format!("{writer}.pid"))).await;
    read_pidfile(&repo.join(format!("{lead}.pid"))).await;
    let mut input = connect(&env.sock()).await;
    handshake(&mut input).await;
    let mut restart = connect(&env.sock()).await;
    handshake(&mut restart).await;
    let mut paste = vec![b'x'; 64 * 1024];
    paste[0] = b'\n';
    write_frame(
        &mut input,
        &ClientRequest::Input {
            session: SessionRef::Agent(writer),
            data: paste,
        },
    )
    .await
    .unwrap();
    assert_eq!(read_pidfile(&repo.join("writing.pid")).await, writer_pid);
    write_frame(
        &mut restart,
        &ClientRequest::RestartAgent {
            req_id: 4,
            id: lead,
        },
    )
    .await
    .unwrap();
    let new_pid = read_pidfile(&repo.join("restarted.pid")).await;

    write_frame(&mut control, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon);
    assert!(!pid_alive(writer_pid), "stalled writer survived shutdown");
    assert!(!pid_alive(new_pid), "newly spawned child survived shutdown");
}

#[tokio::test]
async fn wake_pass_rejects_a_status_reply_after_its_deadline() {
    let wake = WakeDaemon::start().await;
    let pid = wake.daemon.id().to_string();
    assert!(std::process::Command::new("kill")
        .args(["-STOP", &pid])
        .status()
        .unwrap()
        .success());
    let mut resume = std::process::Command::new("/bin/sh")
        .args(["-c", r#"sleep 1 && kill -CONT "$1""#, "resume", &pid])
        .spawn()
        .unwrap();
    let reply = wake.wake_pass(1, Duration::from_millis(100)).await;
    assert!(resume.wait().unwrap().success());
    assert!(
        reply.is_none(),
        "accepted a stalled status reply: {reply:?}"
    );
}

#[tokio::test]
async fn wake_runs_heartbeat_when_the_network_returns() {
    check_wake_heartbeat(true).await;
}

#[tokio::test]
async fn wake_runs_heartbeat_after_the_network_budget_expires() {
    check_wake_heartbeat(false).await;
}

const WAKE_PROBE_BUDGET: Duration = Duration::from_secs(5);

struct WakeDaemon {
    env: TestEnv,
    socket: Option<tokio::net::TcpSocket>,
    gap: PathBuf,
    daemon: DaemonChild,
}

impl WakeDaemon {
    async fn start() -> Self {
        let env = TestEnv::new();
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap().to_string();
        let gap = env.tmp.path().join("sleep-ms");
        std::fs::write(&gap, "0").unwrap();
        let daemon = env.spawn_daemon_with(
            "/bin/sh",
            &[
                ("NEBULA_TEST_WAKE_GAP_FILE", gap.to_str().unwrap()),
                ("NEBULA_WAKE_PROBE_ADDR", &addr),
                ("NEBULA_HEARTBEAT_MS", "3600000"),
            ],
        );
        let mut conn = connect(&env.sock()).await;
        handshake(&mut conn).await;
        let wake = Self {
            env,
            socket: Some(socket),
            gap,
            daemon,
        };
        poll_until(Duration::from_secs(5), async || {
            (wake.json().await["last_trigger"] == "boot").then_some(())
        })
        .await
        .expect("boot heartbeat");
        wake
    }

    async fn status(&self, args: &[&str]) -> String {
        let out = tokio::process::Command::from(nebula_cmd())
            .arg("status")
            .args(args)
            .env("NEBULA_RUNTIME_DIR", &self.env.runtime_dir)
            .env("NEBULA_DATA_DIR", self.env.tmp.path().join("data"))
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn network_returns(&mut self, backlog: u32) -> tokio::net::TcpListener {
        self.socket.take().unwrap().listen(backlog).unwrap()
    }

    async fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.status(&["--json"]).await).unwrap()
    }

    fn sleep_for(&self, total_ms: u64) {
        std::fs::write(&self.gap, total_ms.to_string()).unwrap();
    }

    async fn assert_no_pass_for(&self, window: Duration) {
        let early = poll_until(window, async || {
            let data = self.json().await;
            (data["pass_count"] != 1 || !data["last_wake_ms"].is_null()).then_some(data)
        })
        .await;
        assert!(
            early.is_none(),
            "status changed before the wake pass: {early:?}"
        );
    }

    async fn wake_pass(&self, pass_count: u64, within: Duration) -> Option<serde_json::Value> {
        poll_until(within, async || {
            let data = self.json().await;
            (data["pass_count"] == pass_count).then_some(data)
        })
        .await
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn assert_slept(report: &serde_json::Value, ms: u64) {
    let slept = report["sleep_duration_ms"].as_u64().unwrap();
    assert!(slept.abs_diff(ms) < 100, "slept {slept} ms, injected {ms}");
}

async fn check_wake_heartbeat(network_returns: bool) {
    let mut wake = WakeDaemon::start().await;
    let before_wake = unix_ms();
    wake.sleep_for(300_000);
    wake.assert_no_pass_for(Duration::from_millis(250)).await;
    let report = if network_returns {
        let listener = wake.network_returns(1);
        tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("daemon did not connect")
            .unwrap();
        wake.wake_pass(2, WAKE_PROBE_BUDGET / 2)
            .await
            .expect("wake heartbeat right after the probe connected")
    } else {
        wake.wake_pass(2, 2 * WAKE_PROBE_BUDGET)
            .await
            .expect("wake heartbeat after the probe budget")
    };
    let after_wake = unix_ms();
    assert_eq!(report["last_trigger"], "wake");
    let state = if network_returns {
        "reachable"
    } else {
        "unreachable"
    };
    assert_eq!(report["network_state"], state);
    let waited = report["network_wait_ms"].as_u64().unwrap();
    let budget = WAKE_PROBE_BUDGET.as_millis() as u64;
    assert_eq!(
        waited >= budget,
        !network_returns,
        "waited {waited} ms against a {budget} ms budget"
    );
    let woke = report["last_wake_ms"].as_u64().expect("last wake");
    assert!(
        (before_wake..=after_wake).contains(&woke),
        "last wake {woke} outside {before_wake}..={after_wake}"
    );
    assert_slept(&report, 300_000);
    let text = wake.status(&[]).await;
    assert!(
        text.contains(&format!("network {state}")) && text.contains("slept"),
        "{text}"
    );
}

#[tokio::test]
async fn wake_reports_a_sleep_that_began_during_the_probe() {
    let mut wake = WakeDaemon::start().await;
    wake.sleep_for(300_000);
    wake.assert_no_pass_for(Duration::from_millis(1500)).await;
    wake.sleep_for(900_000);
    let listener = wake.network_returns(4);
    tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("daemon did not connect")
        .unwrap();
    let first = wake
        .wake_pass(2, WAKE_PROBE_BUDGET)
        .await
        .expect("first wake heartbeat");
    assert_slept(&first, 300_000);
    let second = wake
        .wake_pass(3, WAKE_PROBE_BUDGET)
        .await
        .expect("wake heartbeat for the sleep during the probe");
    assert_eq!(second["last_trigger"], "wake");
    assert_slept(&second, 600_000);
    assert!(second["last_wake_ms"].as_u64() > first["last_wake_ms"].as_u64());
}

fn heartbeat_report(env: &TestEnv) -> serde_json::Value {
    let out = nebula_cmd()
        .args(["status", "--json"])
        .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
        .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn open_queue(repo: &Path, effort: &str, session: &str) {
    let dir = repo.join(".scratch").join(effort);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("orchestration.md"),
        format!("Queue: open\nSession: {session}\n"),
    )
    .unwrap();
}

async fn heartbeat_passes(env: &TestEnv, n: u64) {
    let start = heartbeat_report(env)["pass_count"].as_u64().unwrap();
    poll_until(Duration::from_secs(10), async || {
        (heartbeat_report(env)["pass_count"].as_u64()? >= start + n).then_some(())
    })
    .await
    .expect("heartbeat passes stalled");
}

fn lines_with(log: &Path, needle: &str) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(needle))
        .count()
}

#[tokio::test]
async fn heartbeat_continues_an_idle_lead_once_and_restarts_a_dead_one() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    open_queue(&repo, "quiet", "idle-lead");
    open_queue(&repo, "quiet-also", "idle-lead");
    open_queue(&repo, "crashed", "dead-lead");
    let fixture = env.tmp.path().join("lead");
    std::fs::write(&fixture, "hook Stop\nsay ❯\nwait\n").unwrap();
    let first_run = env.tmp.path().join("first-run-done");
    let agent = env.tmp.path().join("agent.sh");
    std::fs::write(
        &agent,
        format!(
            "#!/bin/sh\n[ -e {mark} ] || {{ printf '\\033]9;4;3;\\007'; sleep 1; touch {mark}; exit 1; }}\nexec {dir}/tests/replay/agent {fixture}\n",
            mark = first_run.display(),
            dir = env!("CARGO_MANIFEST_DIR"),
            fixture = fixture.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let inputs = env.tmp.path().join("inputs");
    let _daemon = env.spawn_daemon_with(
        agent.to_str().unwrap(),
        &[
            ("NEBULA_HEARTBEAT_MS", "300"),
            ("NEBULA_HEARTBEAT_IDLE_SECONDS", "1"),
            ("NEBULA_HEARTBEAT_RESTART_WAIT", "10"),
            ("NEBULA_HEARTBEAT_REVIVE_GRACE_SECONDS", "0"),
            ("REPLAY_INPUT_LOG", inputs.to_str().unwrap()),
        ],
    );
    let mut conn = connect(&env.sock()).await;
    handshake(&mut conn).await;
    let wt = add_project_get_main_worktree(&mut conn, &repo).await;
    create_agent_get_id(&mut conn, &wt.id, "dead-lead", 2).await;
    poll_until(Duration::from_secs(5), async || {
        first_run.exists().then_some(())
    })
    .await
    .expect("dead lead never ran");
    create_agent_get_id(&mut conn, &wt.id, "idle-lead", 3).await;
    let prompt = |effort: &str| {
        let path = repo
            .join(".scratch")
            .join(effort)
            .join("orchestration.md")
            .canonicalize()
            .unwrap();
        format!("[heartbeat] Your turn ended while the queue is still open. Read {} and continue from its latest entry. End only on Queue: done or Queue: blocked with the reason written down.", path.display())
    };
    poll_until(Duration::from_secs(20), async || {
        (lines_with(&inputs, &prompt("quiet")) > 0 && lines_with(&inputs, &prompt("crashed")) > 0)
            .then_some(())
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "both leads were not prompted: {:?}",
            std::fs::read_to_string(&inputs)
        )
    });
    heartbeat_passes(&env, 5).await;
    let log = std::fs::read_to_string(&inputs).unwrap();
    assert_eq!(log.lines().count(), 2, "{log}");
    assert_eq!(
        log.lines().filter(|l| *l == prompt("quiet")).count(),
        1,
        "{log}"
    );
    assert_eq!(
        log.lines().filter(|l| *l == prompt("crashed")).count(),
        1,
        "{log}"
    );
    let report = heartbeat_report(&env);
    let action = |effort: &str| {
        let row = report["checkpoints"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["effort"] == effort)
            .unwrap()
            .clone();
        (
            row["last_action"]["kind"].clone(),
            row["last_action"]["outcome"].clone(),
        )
    };
    assert_eq!(
        action("quiet"),
        ("continue".into(), "sent".into()),
        "{report}"
    );
    assert_eq!(
        action("crashed"),
        ("restart".into(), "sent".into()),
        "{report}"
    );
}

#[tokio::test]
async fn heartbeat_reports_a_swallowed_enter_without_submitting_again() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    open_queue(&repo, "recovery", "codex-lead");
    let script = env.tmp.path().join("composer.py");
    std::fs::write(
        &script,
        r#"import os, pathlib, select, sys, time, tty
log = pathlib.Path(os.environ["REPLAY_INPUT_LOG"])
if not log.exists():
    os.write(1, b"\x1b]9;4;3;\x07")
    time.sleep(1)
    log.touch()
    sys.exit(0)
tty.setraw(0)
os.write(1, b"Loading workspace...")
if select.select([0], [], [], 1.5)[0]:
    log.write_text("input arrived during startup")
os.write(1, "\r\n› ".encode())
line = bytearray()
while True:
    byte = os.read(0, 1)
    if byte == b"\r":
        with log.open("a") as out:
            out.write(line.decode() + "\n")
        os.write(1, b" [draft]\r\n? for shortcuts")
    else:
        line.extend(byte)
        os.write(1, byte)
"#,
    )
    .unwrap();
    let log = env.tmp.path().join("submitted");
    let replay = format!("python3 {}", script.display());
    let _daemon = env.spawn_daemon_with(
        &replay,
        &[
            ("NEBULA_HEARTBEAT_MS", "200"),
            ("NEBULA_HEARTBEAT_REVIVE_GRACE_SECONDS", "0"),
            ("REPLAY_INPUT_LOG", log.to_str().unwrap()),
        ],
    );
    let mut conn = connect(&env.sock()).await;
    handshake(&mut conn).await;
    let wt = add_project_get_main_worktree(&mut conn, &repo).await;
    create_heartbeat_agent(&mut conn, &wt.id, "codex-lead", 2, AgentKind::Codex, None).await;
    let report = poll_until(Duration::from_secs(22), async || {
        let report = heartbeat_report(&env);
        (report["checkpoints"][0]["last_action"]["kind"] == "restart").then_some(report)
    })
    .await
    .expect("restart did not complete");
    assert_eq!(
        report["checkpoints"][0]["last_action"]["outcome"],
        serde_json::json!({"partial": {"reason": "unconfirmed"}}),
        "{report}"
    );
    let action_at = report["checkpoints"][0]["last_action"]["at_ms"]
        .as_u64()
        .unwrap();
    assert!(report["duration_ms"].as_u64().unwrap() >= 5_000, "{report}");
    assert!(
        report["last_pass_ms"].as_u64().unwrap() >= action_at + 5_000,
        "{report}"
    );
    let submitted = std::fs::read_to_string(log).unwrap();
    assert!(
        submitted.starts_with("[heartbeat]") && submitted.ends_with('\n'),
        "{submitted:?}"
    );
    assert_eq!(submitted.matches("[heartbeat]").count(), 1);
}

#[tokio::test]
async fn heartbeat_nudges_an_api_error_lead_only_once_the_provider_answers() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    open_queue(&repo, "flaky", "lead");
    let fixture = env.tmp.path().join("lead");
    std::fs::write(
        &fixture,
        "say API Error: Connection error.\nwait\nsay • Working (1s)\nwait\n",
    )
    .unwrap();
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let inputs = env.tmp.path().join("inputs");
    let replay = format!(
        "{}/tests/replay/agent {}",
        env!("CARGO_MANIFEST_DIR"),
        fixture.display()
    );
    let _daemon = env.spawn_daemon_with(
        &replay,
        &[
            ("NEBULA_HEARTBEAT_MS", "300"),
            ("NEBULA_HEARTBEAT_API_BACKOFF_SECONDS", "0,0,0,0"),
            ("NEBULA_HEARTBEAT_PROBE_ADDR", &addr.to_string()),
            ("REPLAY_INPUT_LOG", inputs.to_str().unwrap()),
        ],
    );
    let mut conn = connect(&env.sock()).await;
    handshake(&mut conn).await;
    let wt = add_project_get_main_worktree(&mut conn, &repo).await;
    let lead = create_agent_get_id(&mut conn, &wt.id, "lead", 2).await;
    let refused = poll_until(Duration::from_secs(10), async || {
        let report = heartbeat_report(&env);
        let row = report["checkpoints"][0].clone();
        (row["state"] == "api_error"
            && row["last_action"]["kind"] == "api_nudge"
            && row["last_action"]["outcome"]["failed"]["reason"].is_string())
        .then_some(row)
    })
    .await;
    assert!(
        refused.is_some(),
        "probe gate never refused: {}",
        heartbeat_report(&env)
    );
    assert_eq!(lines_with(&inputs, "[heartbeat]"), 0);
    let _provider = std::net::TcpListener::bind(addr).unwrap();
    let nudge = "[heartbeat] The last turn ended on a connection/API error. Continue from where you stopped.";
    poll_until(Duration::from_secs(10), async || {
        (lines_with(&inputs, nudge) > 0).then_some(())
    })
    .await
    .expect("no nudge after the provider came up");
    heartbeat_passes(&env, 5).await;
    assert_eq!(lines_with(&inputs, "[heartbeat]"), 1);
    let report = heartbeat_report(&env);
    assert_eq!(report["checkpoints"][0]["state"], "busy", "{report}");
    std::fs::write(&fixture, "say API Error: unavailable\nwait\n").unwrap();
    let worker = create_heartbeat_agent(
        &mut conn,
        &wt.id,
        "worker",
        3,
        AgentKind::Claude,
        Some(lead),
    )
    .await;
    heartbeat_passes(&env, 8).await;
    assert_eq!(lines_with(&inputs, nudge), 5);
    let report = heartbeat_report(&env);
    let action = &report["worker_actions"][0];
    assert_eq!(action["session_id"], worker.as_str(), "{report}");
    assert_eq!(action["last_action"]["kind"], "api_nudge");
    assert_eq!(action["last_action"]["outcome"], "sent");
    assert_eq!(action["last_action"]["attempts"], 4);
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {dir:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn bare_origin(root: &Path, name: &str, seed: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    let bare = root.join(format!("{name}.git"));
    git_in(
        root,
        &["init", "--bare", "-b", "main", bare.to_str().unwrap()],
    );
    let pusher = root.join(format!("{name}-pusher"));
    let pusher_clone = clone_of(&bare, &pusher);
    for (path, contents) in seed {
        let file = pusher_clone.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, contents).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    git_in(&pusher_clone, &["add", "."]);
    git_in(&pusher_clone, &["commit", "-m", "seed"]);
    git_in(&pusher_clone, &["push", "-u", "origin", "main"]);
    (bare, pusher_clone)
}

fn clone_of(bare: &Path, dest: &Path) -> PathBuf {
    git_in(
        bare.parent().unwrap(),
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
    );
    git_in(dest, &["config", "user.email", "test@nebula.dev"]);
    git_in(dest, &["config", "user.name", "nebula-test"]);
    dest.to_path_buf()
}

fn push_commit(pusher: &Path, file: &str) -> String {
    commit_file(pusher, file, file);
    git_in(pusher, &["push", "-q", "origin", "main"]);
    git_in(pusher, &["rev-parse", "HEAD"])
}

async fn add_project(c: &mut UnixStream, repo: &Path, req_id: u64) -> nebula_core::Worktree {
    write_frame(
        c,
        &ClientRequest::AddProject {
            req_id,
            path: repo.to_path_buf(),
            name: None,
            create_missing: false,
            host: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(c, Duration::from_secs(5), |evs| {
        find_ack(evs, req_id).is_some()
            && evs.iter().any(|e| {
                matches!(e, ServerEvent::EntityUpserted { entity: Entity::Worktree(w) }
                    if w.is_main && w.path == repo)
            })
    })
    .await;
    events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.is_main && w.path == repo => Some(w.clone()),
            _ => None,
        })
        .expect("main worktree upsert")
}

fn checkout_ff(env: &TestEnv, args: &[&str]) -> std::process::Output {
    nebula_cmd()
        .args(["checkout", "ff", "--json"])
        .args(args)
        .env("NEBULA_RUNTIME_DIR", &env.runtime_dir)
        .env("NEBULA_DATA_DIR", env.tmp.path().join("data"))
        .output()
        .unwrap()
}

fn ff_rows(out: &std::process::Output) -> Vec<serde_json::Value> {
    assert!(
        out.status.success(),
        "checkout ff failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        report["host"].as_str().is_some_and(|h| !h.is_empty()),
        "{report}"
    );
    report["results"].as_array().unwrap().clone()
}

fn ff_row<'a>(rows: &'a [serde_json::Value], project: &str) -> &'a serde_json::Value {
    rows.iter()
        .find(|r| r["project"] == project)
        .unwrap_or_else(|| panic!("no row for {project}: {rows:?}"))
}

/// `nebula checkout ff` moves an idle, clean checkout to what origin gained,
/// leaves dirty, busy and diverged checkouts exactly as they were, and says
/// why for each.
#[tokio::test]
async fn checkout_ff_moves_safe_checkouts_and_refuses_the_rest() {
    let env = TestEnv::new();
    let root = env.tmp.path().canonicalize().unwrap();
    let (bare, pusher) = bare_origin(&root, "origin", &[("README.md", "seed\n")]);
    let [fresh, dirty, busy, diverged, tab] =
        ["fresh", "dirty", "busy", "diverged", "tab"].map(|name| clone_of(&bare, &root.join(name)));
    let seeded = git_in(&fresh, &["rev-parse", "HEAD"]);

    let fixture = root.join("waiting");
    std::fs::write(&fixture, "wait\n").unwrap();
    let replay = format!(
        "{}/tests/replay/agent {}",
        env!("CARGO_MANIFEST_DIR"),
        fixture.display()
    );
    let mut daemon = env.spawn_daemon_with(&replay, &[]);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let mut busy_wt = None;
    let mut tab_wt = None;
    for (i, repo) in [&fresh, &dirty, &busy, &diverged, &tab]
        .into_iter()
        .enumerate()
    {
        let wt = add_project(&mut c, repo, 10 + i as u64).await;
        if repo == &busy {
            busy_wt = Some(wt);
        } else if repo == &tab {
            tab_wt = Some(wt);
        }
    }
    create_agent_get_id(&mut c, &busy_wt.unwrap().id, "holder", 20).await;
    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            expected_branch: None,
            req_id: 21,
            worktree: tab_wt.unwrap().id,
            name: Some("shell".into()),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, Duration::from_secs(5), |evs| {
        find_ack(evs, 21).is_some()
    })
    .await;
    assert!(
        matches!(
            find_ack(&events, 21),
            Some(ServerEvent::Ack {
                created: Some(EntityId::Terminal(_)),
                ..
            })
        ),
        "CreateTerminal failed: {events:#?}"
    );

    std::fs::write(dirty.join("README.md"), "local edit\n").unwrap();
    commit_file(&diverged, "local.txt", "local");
    let diverged_head = git_in(&diverged, &["rev-parse", "HEAD"]);
    let upstream = push_commit(&pusher, "upstream.txt");

    let rows = ff_rows(&checkout_ff(&env, &[]));
    let row = ff_row(&rows, "fresh");
    assert_eq!(row["outcome"], "fast_forwarded", "{row}");
    assert_eq!(row["branch"], "main", "{row}");
    assert_eq!(row["from"], seeded.as_str(), "{row}");
    assert_eq!(row["to"], upstream.as_str(), "{row}");
    assert_eq!(git_in(&fresh, &["rev-parse", "HEAD"]), upstream);

    for (project, reason, head) in [
        ("dirty", "dirty", &seeded),
        ("busy", "busy:holder", &seeded),
        ("diverged", "diverged", &diverged_head),
        ("tab", "busy:shell", &seeded),
    ] {
        let row = ff_row(&rows, project);
        assert_eq!(row["outcome"], "refused", "{row}");
        assert_eq!(row["reason"], reason, "{row}");
        let path = root.join(project);
        assert_eq!(
            &git_in(&path, &["rev-parse", "HEAD"]),
            head,
            "{project} moved"
        );
    }
    assert_eq!(
        std::fs::read_to_string(dirty.join("README.md")).unwrap(),
        "local edit\n"
    );

    let rows = ff_rows(&checkout_ff(&env, &["--repo", "fresh"]));
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["outcome"], "up_to_date", "{rows:?}");
    assert_eq!(rows[0]["to"], upstream.as_str(), "{rows:?}");

    let by_url = format!("file://{}", bare.display());
    let rows = ff_rows(&checkout_ff(&env, &["--repo", &by_url]));
    assert_eq!(rows.len(), 5, "every clone of that origin: {rows:?}");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    let out = checkout_ff(&env, &[]);
    assert!(!out.status.success(), "no daemon must fail: {out:?}");
}

/// Linked worktrees share one repository's refs, so fetching them side by
/// side must not make all but one fail on a ref lock.
#[tokio::test]
async fn checkout_ff_moves_every_sibling_worktree_of_one_repo() {
    let env = TestEnv::new();
    let root = env.tmp.path().canonicalize().unwrap();
    let (bare, pusher) = bare_origin(&root, "origin", &[("README.md", "seed\n")]);
    let main = clone_of(&bare, &root.join("main"));
    let linked: Vec<PathBuf> = (1..=4)
        .map(|i| {
            let path = root.join(format!("linked{i}"));
            let branch = format!("w{i}");
            git_in(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--track",
                    "-b",
                    &branch,
                    path.to_str().unwrap(),
                    "origin/main",
                ],
            );
            path
        })
        .collect();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    add_project(&mut c, &main, 10).await;

    for round in 0..3 {
        let upstream = push_commit(&pusher, &format!("round{round}.txt"));
        let rows = ff_rows(&checkout_ff(&env, &[]));
        assert_eq!(rows.len(), 5, "{rows:?}");
        for row in &rows {
            assert_eq!(row["outcome"], "fast_forwarded", "round {round}: {row}");
            assert_eq!(row["to"], upstream.as_str(), "round {round}: {row}");
        }
        for path in std::iter::once(&main).chain(&linked) {
            assert_eq!(git_in(path, &["rev-parse", "HEAD"]), upstream, "{path:?}");
        }
    }

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// `--skills` adds the configured perseu-stack checkout and, once it moved,
/// runs the repo's own link step.
#[tokio::test]
async fn checkout_ff_skills_fast_forwards_the_skills_repo_and_relinks() {
    let env = TestEnv::new();
    let root = env.tmp.path().canonicalize().unwrap();
    let marker = root.join("linked");
    let link = format!("#!/bin/sh\ngit rev-parse HEAD > {}\n", marker.display());
    let (bare, pusher) = bare_origin(&root, "skills", &[("bin/link-skills", &link)]);
    let skills = clone_of(&bare, &root.join("stack"));
    env.write_config(&format!(r#"{{"skills_repo":"{}"}}"#, skills.display()));
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let upstream = push_commit(&pusher, "new-skill.md");

    let rows = ff_rows(&checkout_ff(&env, &["--skills"]));
    let row = ff_row(&rows, "perseu-stack");
    assert_eq!(row["outcome"], "fast_forwarded", "{row}");
    assert_eq!(row["to"], upstream.as_str(), "{row}");
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap().trim(),
        upstream,
        "link step ran on the new HEAD"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}
