//! `nebula agent history` through the built CLI and a real daemon: the
//! session rows come from the daemon, the transcripts from fixture homes,
//! and the sessions are archived first, so no PTY is involved.

nebula_core::isolate_test_git_env!();

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

const CLAUDE_ID: &str = "11111111-1111-4111-8111-111111111111";
const CODEX_ID: &str = "01a00000-0000-7000-8000-000000000001";

/// Stands in for the agent CLI: reports the native session id named in
/// $HISTORY_NEXT through the hook API, as the real CLIs' hooks do.
const AGENT: &str = r#"#!/bin/sh
read kind sid < "$HISTORY_NEXT"
for event in UserPromptSubmit Stop; do
  curl -sf -o /dev/null -X POST -H "Authorization: Bearer $NEBULA_API_TOKEN" \
    -H 'Content-Type: application/json' -d "{\"session_id\":\"$sid\"}" \
    "$NEBULA_API_URL/api/hooks/$kind?agentId=$NEBULA_AGENT_ID&hookEvent=$event"
done
exec sleep 600
"#;

struct Env {
    tmp: tempfile::TempDir,
    daemon: Child,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the one poll loop: every wait in this file goes through it"
)]
fn poll_until<T>(timeout: Duration, mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(value) = probe() {
            return Some(value);
        }
        if std::time::Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../nebula-tui/tests/fixtures/history")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(e.file_name());
        if e.path().is_dir() {
            copy_dir(&e.path(), &target);
        } else {
            std::fs::copy(e.path(), target).unwrap();
        }
    }
}

impl Env {
    fn start() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent.sh");
        std::fs::write(&agent, AGENT).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let daemon = Command::new(env!("CARGO_BIN_EXE_nebula"))
            .args(["daemon", "--foreground"])
            .env("NEBULA_RUNTIME_DIR", tmp.path().join("rt"))
            .env("NEBULA_DATA_DIR", tmp.path().join("data"))
            .env("SHELL", "/bin/sh")
            .env("NEBULA_AGENT_CMD", &agent)
            .env("HISTORY_NEXT", tmp.path().join("next"))
            .env_remove("NEBULA_AGENT_ID")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let sock = tmp.path().join("rt/daemon.sock");
        poll_until(Duration::from_secs(5), || {
            std::os::unix::net::UnixStream::connect(&sock).ok()
        })
        .expect("daemon socket never appeared");
        Self { tmp, daemon }
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_nebula"))
            .args(args)
            .env("NEBULA_RUNTIME_DIR", self.tmp.path().join("rt"))
            .env("NEBULA_DATA_DIR", self.tmp.path().join("data"))
            .env("CLAUDE_CONFIG_DIR", self.tmp.path().join("claude"))
            .env("CODEX_HOME", self.tmp.path().join("codex"))
            .env_remove("NEBULA_AGENT_ID")
            .current_dir(self.tmp.path())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.cli(args);
        assert!(
            out.status.success(),
            "nebula {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.ok(args);
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "nebula {args:?} printed no JSON ({e}): {:?}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    }

    fn make_repo(&self) -> PathBuf {
        let repo = self.tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &[
                "-c",
                "user.email=t@n.dev",
                "-c",
                "user.name=t",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
        ] {
            assert!(Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap()
                .status
                .success());
        }
        self.ok(&["add", repo.to_str().unwrap()]);
        repo.canonicalize().unwrap()
    }

    /// An archived session of `kind` whose daemon row carries `sid`.
    fn archived_session(&self, name: &str, kind: &str, sid: &str) {
        std::fs::write(self.tmp.path().join("next"), format!("{kind} {sid}\n")).unwrap();
        self.json(&[
            "agent",
            "new",
            "--project",
            "repo",
            "--worktree",
            "main",
            "--kind",
            kind,
            "--name",
            name,
        ]);
        poll_until(Duration::from_secs(10), || {
            let row = self.json(&["agent", "show", "--project", "repo", name]);
            (row["session_id"] == sid).then_some(())
        })
        .unwrap_or_else(|| panic!("{name} never reported its session id"));
        self.ok(&["agent", "archive", "--project", "repo", name]);
    }

    fn history(&self, name: &str, extra: &[&str]) -> Value {
        let mut args = vec!["agent", "history", "--project", "repo", name];
        args.extend_from_slice(extra);
        self.json(&args)
    }
}

fn texts(page: &Value) -> Vec<String> {
    page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| match m["role"].as_str().unwrap() {
            "tool" => format!(
                "tool {} {}",
                m["name"].as_str().unwrap(),
                m["status"].as_str().unwrap()
            ),
            role => format!("{role}: {}", m["text"].as_str().unwrap()),
        })
        .collect()
}

#[test]
fn history_reads_archived_claude_and_codex_sessions_from_their_transcripts() {
    let env = Env::start();
    let repo = env.make_repo();
    let slug: String = repo
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let project_dir = env.tmp.path().join("claude/projects").join(slug);
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::copy(
        fixtures().join(format!("claude/{CLAUDE_ID}.jsonl")),
        project_dir.join(format!("{CLAUDE_ID}.jsonl")),
    )
    .unwrap();
    copy_dir(&fixtures().join("codex"), &env.tmp.path().join("codex"));

    env.archived_session("cl", "claude", CLAUDE_ID);
    env.archived_session("cx", "codex", CODEX_ID);
    env.archived_session("gone", "claude", "33333333-3333-4333-8333-333333333333");
    let row = env.json(&["agent", "show", "--project", "repo", "cl"]);
    assert_eq!(
        (row["archived"].as_bool(), row["alive"].as_bool()),
        (Some(true), Some(false))
    );

    let first = env.history("cl", &["--limit", "3"]);
    assert_eq!(
        texts(&first),
        [
            "user: Fix the login bug",
            "assistant: Looking at the login flow.",
            "tool Bash failed"
        ]
    );
    assert_eq!(first["has_more"], true);
    let cursor = first["cursor"].as_str().unwrap().to_string();
    let rest = env.history("cl", &["--after", &cursor, "--limit", "100"]);
    assert_eq!(rest["messages"][0]["text"], "One test fails; fixing it.");
    assert_eq!(rest["in_progress"], true);
    assert_eq!(texts(&rest).last().unwrap(), "tool Bash running");

    let codex = env.history("cx", &[]);
    assert_eq!(
        texts(&codex)[..2],
        ["user: Run the tests", "assistant: Running them."]
    );
    assert_eq!(codex["in_progress"], true);

    let missing = env.cli(&["agent", "history", "--project", "repo", "gone"]);
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("33333333-3333-4333-8333-333333333333")
    );
}
