#![allow(dead_code)]

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// Session identity a test run inherits when started from inside a live
/// nebula session; isolated test daemons, TUIs and CLI calls must not carry it.
pub const LIVE_SESSION_ENV: [&str; 5] = [
    "NEBULA_AGENT_ID",
    "NEBULA_API_URL",
    "NEBULA_API_TOKEN",
    "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE",
    "OSC7577_TOKEN",
];

/// The nebula binary with the caller's live-session identity removed, so a
/// call reaches the test daemon as a fresh caller; a test that means to act
/// as a session sets NEBULA_AGENT_ID itself.
pub fn nebula_cmd() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nebula"));
    for k in LIVE_SESSION_ENV {
        cmd.env_remove(k);
    }
    // A spawn must not read the real accounts of whoever runs the tests.
    cmd.env("NEBULA_QUOTA_CHECK", "0");
    cmd
}

/// Polls `probe` every 25ms until it yields a value; `None` once `timeout` passes.
#[expect(
    clippy::disallowed_methods,
    reason = "the one sync poll loop: every sync wait in integration tests goes through it"
)]
pub fn poll_until<T>(timeout: Duration, mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = probe() {
            return Some(value);
        }
        if Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

pub fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}
