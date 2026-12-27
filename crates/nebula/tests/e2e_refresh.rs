//! `nebula refresh` end to end: the real CLI, its detached handoff and two
//! real daemons, with a stub `claude` that records how it was started and
//! fires the hooks the real one does.

mod common;

use common::{git, nebula_cmd, poll_until};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

nebula_core::isolate_test_git_env!();

const WAIT: Duration = Duration::from_secs(60);

/// Runs each prompt as a shell command, between the hooks of one turn.
const CLAUDE: &str = r#"#!/bin/sh
echo "$NEBULA_AGENT_ID $*" >> "$STARTS"
conversation="conv-$$"
[ "$1" = --resume ] && conversation=$2
hook() {
  printf '{"session_id":"%s","hook_event_name":"%s"}' "$conversation" "$1" |
    curl -fsS -m 3 -X POST -H "Authorization: Bearer $NEBULA_API_TOKEN" \
      -H "Content-Type: application/json" --data-binary @- \
      "$NEBULA_API_URL/api/hooks/claude?agentId=$NEBULA_AGENT_ID&hookEvent=$1" >/dev/null
}
hook SessionStart
printf '❯ '
while IFS= read -r line; do
  hook UserPromptSubmit
  sh -c "$line"
  hook Stop
  printf '❯ '
done
"#;

/// Never tells nebula its conversation id.
const CODEX: &str = "#!/bin/sh\nexec cat\n";

struct Instance {
    tmp: tempfile::TempDir,
    repo: PathBuf,
}

impl Instance {
    fn start() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        // The login shell the daemon wraps an agent in: `-l -i -c <command>`.
        let shell = "#!/bin/sh\nexec /bin/sh -c \"$4\"\n";
        // `ssh … host '<command>'` lands on this same instance.
        let ssh = "#!/bin/sh\nfor command; do :; done\nexec /bin/sh -c \"$command\"\n";
        for (name, script) in [
            ("claude", CLAUDE),
            ("codex", CODEX),
            ("login", shell),
            ("ssh", ssh),
        ] {
            use std::os::unix::fs::PermissionsExt;
            let path = bin.join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-qb", "main"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "init",
                "--allow-empty",
            ],
        );
        let instance = Self { tmp, repo };
        let repo = instance.repo.to_str().unwrap().to_owned();
        instance.ok(&["add", &repo]);
        instance
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let dir = self.tmp.path();
        let exe = Path::new(env!("CARGO_BIN_EXE_nebula")).parent().unwrap();
        let path = std::env::var("PATH").unwrap();
        let mut cmd = nebula_cmd();
        cmd.args(args)
            .current_dir(&self.repo)
            .env("HOME", dir)
            .env("CLAUDE_CONFIG_DIR", dir.join("claude"))
            .env("CODEX_HOME", dir.join("codex"))
            .env("NEBULA_RUNTIME_DIR", dir.join("rt"))
            .env("NEBULA_DATA_DIR", dir.join("data"))
            .env("NEBULA_RAG_LOCAL", "0")
            .env("NEBULA_RAG_HOST", "test-rag.invalid")
            .env("SHELL", dir.join("bin/login"))
            .env("STARTS", dir.join("starts"))
            .env(
                "PATH",
                format!("{}:{}:{path}", dir.join("bin").display(), exe.display()),
            )
            .env_remove("NEBULA_AGENT_CMD")
            .stdin(Stdio::null());
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "nebula {args:?}: {text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }

    fn agent(&self, name: &str) -> Value {
        let list = self.ok(&["agent", "list", "--project", "repo"]);
        let rows: Vec<Value> = serde_json::from_str(&list).unwrap();
        rows.into_iter()
            .find(|a| a["name"] == name)
            .unwrap_or_else(|| panic!("no session {name}: {list}"))
    }

    fn spawn(&self, name: &str, kind: &str) -> String {
        self.ok(&[
            "agent",
            "new",
            "--name",
            name,
            "--kind",
            kind,
            "--project",
            "repo",
            "--worktree",
            "primary",
        ]);
        self.agent(name)["id"].as_str().unwrap().to_owned()
    }

    /// A claude session whose conversation id the daemon knows.
    fn talker(&self, name: &str) -> String {
        let id = self.spawn(name, "claude");
        self.send(name, "true");
        self.wait("the first turn", || {
            (self.agent(name)["status"] == "finished").then_some(())
        });
        id
    }

    fn send(&self, name: &str, line: &str) {
        self.ok(&["agent", "send", name, "--project", "repo", line]);
    }

    fn starts_of(&self, id: &str) -> Vec<String> {
        std::fs::read_to_string(self.tmp.path().join("starts"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.strip_prefix(id))
            .map(|args| args.trim().to_owned())
            .collect()
    }

    fn daemon_pid(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("rt/daemon.pid")).unwrap()
    }

    fn refresh_log(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("data/state/refresh.log")).unwrap_or_default()
    }

    fn wait<T>(&self, what: &str, probe: impl FnMut() -> Option<T>) -> T {
        poll_until(WAIT, probe).unwrap_or_else(|| {
            panic!(
                "timed out on {what}\nrefresh.log:\n{}\ndaemon.log:\n{}",
                self.refresh_log(),
                std::fs::read_to_string(self.tmp.path().join("data/state/daemon.log"))
                    .unwrap_or_default()
            )
        })
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = self.run(&["kill"]);
    }
}

#[test]
fn a_refresh_puts_a_new_daemon_in_place_and_resumes_the_conversations() {
    let nebula = Instance::start();
    let talker = nebula.talker("talker");
    nebula.spawn("mute", "codex");
    let old = nebula.daemon_pid();

    let plan = nebula.ok(&["refresh", "--dry-run"]);
    let line = |text: &str, name: &str| text.lines().find(|l| l.contains(name)).unwrap().to_owned();
    assert!(line(&plan, "talker").contains("resume"), "{plan}");
    assert!(line(&plan, "mute").contains("skip"), "{plan}");
    assert_eq!(nebula.daemon_pid(), old, "a dry run restarted the daemon");
    assert_eq!(nebula.starts_of(&talker).len(), 1);

    let done = nebula.ok(&["refresh"]);

    assert_ne!(nebula.daemon_pid(), old);
    assert!(
        line(&done[plan.len()..], "talker").contains("resumed"),
        "{done}"
    );
    assert_eq!(nebula.agent("talker")["alive"], true);
    assert_eq!(nebula.agent("mute")["alive"], false);
    let starts = nebula.wait("the resumed start", || {
        Some(nebula.starts_of(&talker)).filter(|s| s.len() > 1)
    });
    assert!(starts[1].starts_with("--resume conv-"), "{starts:?}");
    assert_eq!(starts.len(), 2, "started more than once: {starts:?}");
}

#[test]
fn a_session_that_refreshes_ends_its_turn_first_and_comes_back() {
    let nebula = Instance::start();
    let caller = nebula.talker("caller");
    let old = nebula.daemon_pid();

    let turn_ended = nebula.tmp.path().join("turn-ended");
    nebula.send(
        "caller",
        &format!(
            "nebula refresh && sleep 2 && touch {}",
            turn_ended.display()
        ),
    );

    nebula.wait("the handoff", || {
        nebula.refresh_log().contains("resumed").then_some(())
    });
    assert!(
        turn_ended.exists(),
        "the daemon stopped before the turn ended"
    );
    assert_ne!(nebula.daemon_pid(), old);
    let starts = nebula.wait("the resumed start", || {
        Some(nebula.starts_of(&caller)).filter(|s| s.len() > 1)
    });
    assert!(starts[1].starts_with("--resume conv-"), "{starts:?}");
    let row = nebula.agent("caller");
    assert_eq!(row["alive"], true);
    assert_eq!(row["status"], "finished", "the turn that refreshed was cut");
}

#[test]
fn a_refresh_without_resume_leaves_the_sessions_down() {
    let nebula = Instance::start();
    let talker = nebula.talker("talker");
    let old = nebula.daemon_pid();

    nebula.ok(&["refresh", "--no-resume"]);

    assert_ne!(nebula.daemon_pid(), old);
    assert_eq!(nebula.agent("talker")["alive"], false);
    assert_eq!(nebula.starts_of(&talker).len(), 1);
}

#[test]
fn a_client_waits_for_a_refresh_instead_of_starting_its_own_daemon() {
    let nebula = Instance::start();
    let lock = std::fs::File::create(nebula.tmp.path().join("rt/refresh.lock")).unwrap();
    lock.try_lock().unwrap();
    nebula.ok(&["kill"]);
    let old = nebula.daemon_pid();

    let mut client = nebula
        .cmd(&["workspace", "list"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let ended_early = poll_until(Duration::from_secs(1), || client.try_wait().unwrap());
    let while_refreshing = nebula.daemon_pid();
    drop(lock);

    assert!(client.wait().unwrap().success());
    assert_eq!(ended_early, None);
    assert_eq!(while_refreshing, old, "a client started a daemon");
    assert_ne!(nebula.daemon_pid(), old);
}

#[test]
fn a_refresh_whose_handoff_dies_says_so_instead_of_waiting() {
    let nebula = Instance::start();
    let old = nebula.daemon_pid();
    std::fs::create_dir(nebula.tmp.path().join("rt/refresh.lock")).unwrap();

    let mut refresh = nebula
        .cmd(&["refresh"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let ended = poll_until(Duration::from_secs(20), || refresh.try_wait().unwrap());
    let _ = refresh.kill();
    let _ = refresh.wait();

    assert!(!ended.expect("still waiting for a dead handoff").success());
    assert_eq!(nebula.daemon_pid(), old);
}

#[test]
fn a_second_handoff_leaves_the_running_ones_log_alone() {
    let nebula = Instance::start();
    let old = nebula.daemon_pid();
    let lock = std::fs::File::create(nebula.tmp.path().join("rt/refresh.lock")).unwrap();
    lock.try_lock().unwrap();
    let log = nebula.tmp.path().join("data/state/refresh.log");
    std::fs::write(&log, "the first one's lines\n").unwrap();

    let second = nebula.run(&["_refresh-handoff"]);

    let answer = String::from_utf8_lossy(&second.stdout).into_owned();
    assert!(answer.contains("another refresh is running"), "{second:?}");
    assert!(nebula.refresh_log().contains("the first one's lines"));
    assert_eq!(nebula.daemon_pid(), old);
}

#[test]
fn refreshes_that_overlap_all_end_and_the_session_comes_back() {
    let nebula = Instance::start();
    nebula.talker("talker");
    let old = nebula.daemon_pid();
    let mut refreshes: Vec<_> = (0..3)
        .map(|_| {
            nebula
                .cmd(&["refresh"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();

    let ended = poll_until(Duration::from_secs(40), || {
        refreshes
            .iter_mut()
            .all(|r| r.try_wait().unwrap().is_some())
            .then_some(())
    });
    let results: Vec<Output> = refreshes
        .into_iter()
        .map(|mut r| {
            let _ = r.kill();
            r.wait_with_output().unwrap()
        })
        .collect();

    assert!(ended.is_some(), "one never ended: {results:?}");
    assert!(results.iter().any(|r| r.status.success()), "{results:?}");
    assert_ne!(nebula.daemon_pid(), old);
    assert_eq!(nebula.agent("talker")["alive"], true);
}

#[test]
fn a_refresh_that_fails_leaves_no_plan_for_a_later_daemon() {
    let nebula = Instance::start();
    let talker = nebula.talker("talker");
    let data = nebula.tmp.path().join("data");
    let set_aside = nebula.tmp.path().join("aside");
    std::fs::create_dir(&set_aside).unwrap();
    // The old daemon keeps its open files; the new one finds no database it can open.
    let files = ["nebula.db", "nebula.db-wal", "nebula.db-shm"];
    for file in files {
        let _ = std::fs::rename(data.join(file), set_aside.join(file));
    }
    std::fs::create_dir(data.join("nebula.db")).unwrap();

    let failed = nebula.run(&["refresh"]);
    assert!(!failed.status.success(), "{failed:?}");

    std::fs::remove_dir(data.join("nebula.db")).unwrap();
    for file in files {
        let _ = std::fs::rename(set_aside.join(file), data.join(file));
    }
    nebula.ok(&["workspace", "list"]);
    assert_eq!(nebula.agent("talker")["alive"], false);
    assert_eq!(nebula.starts_of(&talker).len(), 1);
}

#[test]
fn a_remote_refresh_runs_on_the_host() {
    let nebula = Instance::start();
    nebula.talker("talker");
    let old = nebula.daemon_pid();

    let plan = nebula.ok(&["remote", "somehost", "refresh", "--dry-run"]);
    assert!(plan.contains("talker"), "{plan}");
    assert_eq!(nebula.daemon_pid(), old);

    nebula.ok(&["remote", "somehost", "refresh"]);
    assert_ne!(nebula.daemon_pid(), old);
    assert_eq!(nebula.agent("talker")["alive"], true);
}

#[test]
fn an_upgrade_with_refresh_moves_a_daemon_with_live_sessions() {
    let nebula = Instance::start();
    nebula.talker("talker");
    let old = nebula.daemon_pid();
    let installer = nebula.tmp.path().join("install.sh");
    std::fs::write(
        &installer,
        format!(
            "#!/bin/sh\necho '{}' > \"$NEBULA_UPGRADE_HANDOFF\"\n",
            env!("CARGO_BIN_EXE_nebula")
        ),
    )
    .unwrap();
    let upgrade = |args: &[&str]| {
        let out = nebula
            .cmd(args)
            .env(
                "NEBULA_INSTALL_URL",
                format!("file://{}", installer.display()),
            )
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };

    upgrade(&["upgrade", "--force"]);
    assert_eq!(
        nebula.daemon_pid(),
        old,
        "a plain upgrade ended live sessions"
    );

    upgrade(&["upgrade", "--force", "--refresh"]);
    assert_ne!(nebula.daemon_pid(), old);
    assert_eq!(nebula.agent("talker")["alive"], true);
}
