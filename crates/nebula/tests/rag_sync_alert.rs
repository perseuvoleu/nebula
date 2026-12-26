//! The failure alert of `nebula rag setup`'s sync unit, run the way systemd
//! runs it: the commands and environment come from the generated units, with
//! a fake `nh` and `journalctl` beside the nebula binary they name.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::{fs, os::unix::fs::PermissionsExt};

nebula_core::isolate_test_git_env!();

const MISSING_REF: &str = "web: sync failed: git fetch: git fetch -q origin main: fatal: couldn't find remote ref main\nError: 1 app(s) failed to sync\n";

struct Host {
    root: tempfile::TempDir,
    units: HashMap<String, String>,
}

impl Host {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_nebula"), bin.join("nebula")).unwrap();
        let dir = root.path().display();
        script(
            &bin.join("nh"),
            &format!("[ ! -e {dir}/nh-down ] || exit 1\nprintf '%s\\n---\\n' \"$*\" >> {dir}/sent"),
        );
        script(
            &bin.join("journalctl"),
            &format!("case \"$*\" in *_SYSTEMD_INVOCATION_ID=run-1*) cat {dir}/journal ;; esac"),
        );
        let mut host = Self {
            root,
            units: HashMap::new(),
        };
        let exe = host.path("bin/nebula");
        let out = host.nebula(&["setup", "--dry-run", "--exe", exe.to_str().unwrap()]);
        assert!(out.status.success(), "{out:?}");
        for file in String::from_utf8(out.stdout).unwrap().split("--- ").skip(1) {
            let (path, body) = file.split_once('\n').unwrap();
            let name = Path::new(path).file_name().unwrap().to_str().unwrap();
            host.units.insert(name.into(), body.into());
        }
        host
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn command(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        c.env_clear()
            .env("HOME", self.root.path())
            .env("PATH", "/usr/bin:/bin")
            .env("NEBULA_RAG_LOCAL", "1")
            .env("NEBULA_DATA_DIR", self.path("data"));
        c
    }

    fn nebula(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_nebula"))
            .arg("rag")
            .args(args)
            .output()
            .unwrap()
    }

    fn setting(&self, unit: &str, key: &str) -> String {
        self.units[unit]
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("{unit} has no {key}="))
            .to_string()
    }

    fn start(&self, unit: &str, key: &str, monitor: &[(&str, &str)]) -> Output {
        let line = self.setting(unit, key);
        let mut words = line.trim_start_matches('-').split_whitespace();
        let mut c = self.command(words.next().unwrap());
        c.args(words).envs(monitor.iter().copied());
        for var in self.units[unit]
            .lines()
            .filter_map(|l| l.strip_prefix("Environment="))
        {
            let (k, v) = var.split_once('=').unwrap();
            c.env(k, v);
        }
        c.output().unwrap()
    }

    /// The sync ended with `result`, having printed `log`.
    fn sync_ended(&self, result: &str, status: &str, log: &str) -> Output {
        fs::write(self.path("journal"), log).unwrap();
        let alert = self.setting("nebula-rag-sync.service", "OnFailure");
        self.start(
            &alert,
            "ExecStart",
            &[
                ("MONITOR_SERVICE_RESULT", result),
                ("MONITOR_EXIT_STATUS", status),
                ("MONITOR_INVOCATION_ID", "run-1"),
            ],
        )
    }

    fn sync_failed(&self, log: &str) {
        let out = self.sync_ended("exit-code", "1", log);
        assert!(out.status.success(), "{out:?}");
    }

    fn sync_succeeded(&self) {
        let out = self.start("nebula-rag-sync.service", "ExecStartPost", &[]);
        assert!(out.status.success(), "{out:?}");
    }

    fn sent(&self) -> Vec<String> {
        fs::read_to_string(self.path("sent"))
            .unwrap_or_default()
            .split_terminator("---\n")
            .map(str::to_string)
            .collect()
    }
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn failures(lines: &[&str]) -> String {
    format!(
        "{}\nError: {} app(s) failed to sync\n",
        lines.join("\n"),
        lines.len()
    )
}

#[test]
fn a_failing_sync_alerts_once_until_it_succeeds_and_fails_again() {
    let host = Host::new();
    host.sync_failed(MISSING_REF);
    host.sync_failed(MISSING_REF);
    let sent = host.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].starts_with("notify "), "{sent:?}");
    assert!(
        sent[0].contains("couldn't find remote ref main"),
        "{sent:?}"
    );

    host.sync_succeeded();
    host.sync_failed(MISSING_REF);
    assert_eq!(host.sent().len(), 2);
}

#[test]
fn only_a_problem_not_yet_reported_alerts() {
    let host = Host::new();
    let web = "web: sync failed: git fetch: fatal: couldn't find remote ref main";
    let api = "api2: sync failed: git fetch: fatal: couldn't find remote ref main";
    let api3 = "api3: sync failed: git fetch: fatal: couldn't find remote ref main";
    host.sync_failed(&failures(&[web]));
    host.sync_failed(&failures(&[api, web]));
    let sent = host.sent();
    assert_eq!(sent.len(), 2);
    assert!(
        sent[1].contains("api2:") && !sent[1].contains("web:"),
        "{sent:?}"
    );

    host.sync_failed(&failures(&[web]));
    assert_eq!(host.sent().len(), 2, "one of two recovering is no news");
    host.sync_failed(&failures(&[api, web]));
    assert_eq!(host.sent().len(), 3, "api2 recovered and failed again");
    host.sync_failed(&failures(&[api, api3, web]));
    assert_eq!(host.sent().len(), 4, "api3 is not api2");
}

#[test]
fn times_durations_addresses_and_shas_do_not_make_an_error_new() {
    let host = Host::new();
    for (a, b) in [
        (
            "Failed to connect to github.com port 443 after 134 ms",
            "Failed to connect to github.com port 443 after 7 ms",
        ),
        (
            "timed out after 1m 30.5s at 2026-12-26T07:03:10Z",
            "timed out after 45s at 2026-12-27T19:41:02.123Z",
        ),
        (
            "git cat-file blob 6cb9dac8a3f0: bad object",
            "git cat-file blob f07e4e5be411: bad object",
        ),
        (
            "Connection closed by 140.82.121.4 port 22",
            "Connection closed by 140.82.121.33 port 22",
        ),
    ] {
        let before = host.sent().len();
        host.sync_failed(&failures(&[&format!("web: sync failed: {a}")]));
        host.sync_failed(&failures(&[&format!("web: sync failed: {b}")]));
        assert_eq!(host.sent().len(), before + 1, "{a}");
    }
    let before = host.sent().len();
    host.sync_failed(&failures(&[
        "web: sync failed: Workers AI HTTP 401: denied",
    ]));
    host.sync_failed(&failures(&[
        "web: sync failed: Workers AI HTTP 500: denied",
    ]));
    assert_eq!(
        host.sent().len(),
        before + 2,
        "a status code is part of the error"
    );
}

#[test]
fn an_alert_nh_did_not_send_is_sent_by_the_next_failure() {
    let host = Host::new();
    fs::write(host.path("nh-down"), "").unwrap();
    let out = host.sync_ended("exit-code", "1", MISSING_REF);
    assert!(!out.status.success(), "the alert unit must show as failed");
    fs::remove_file(host.path("nh-down")).unwrap();
    host.sync_failed(MISSING_REF);
    host.sync_failed(MISSING_REF);
    assert_eq!(host.sent().len(), 1);
}

#[test]
fn a_sync_that_never_finished_alerts_and_keeps_what_was_reported() {
    let host = Host::new();
    host.sync_failed(MISSING_REF);
    for (result, status, log) in [
        ("timeout", "TERM", "asify: up to date (7fdb958b0b)\n"),
        (
            "exit-code",
            "1",
            "Error: open rag.db\n\nCaused by:\n    disk I/O error\n",
        ),
    ] {
        let before = host.sent().len();
        assert!(host.sync_ended(result, status, log).status.success());
        assert!(host.sync_ended(result, status, log).status.success());
        assert_eq!(host.sent().len(), before + 1, "{result}");
    }
    assert!(host.sent()[2].contains("disk I/O error"));
    host.sync_failed(MISSING_REF);
    assert_eq!(host.sent().len(), 3, "web was already reported");
}

#[test]
fn the_alert_reads_what_a_real_sync_prints() {
    let host = Host::new();
    let repo = host.path("web");
    let git = |args: &[&str]| {
        let out = host
            .command("git")
            .arg("-C")
            .arg(host.root.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    git(&["init", "-q", "web"]);
    git(&[
        "-C",
        "web",
        "remote",
        "add",
        "origin",
        "/nonexistent/web.git",
    ]);
    let repo = repo.to_str().unwrap();
    let added = host.nebula(&["app", "add", "web", "--repo", repo, "--branch", "main"]);
    assert!(added.status.success(), "{added:?}");

    let sync = host.nebula(&["sync"]);
    assert_eq!(sync.status.code(), Some(1));
    let log = String::from_utf8([sync.stdout, sync.stderr].concat()).unwrap();
    host.sync_failed(&log);
    let sent = host.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("web: sync failed: git fetch"), "{sent:?}");
    assert!(
        sent[0].contains("Could not read from remote repository"),
        "git's whole message belongs to the failure: {sent:?}"
    );
}
