//! The failure alert of `nebula rag setup`'s sync unit, run the way systemd
//! runs it: the commands and environment come from the generated units, with
//! a fake `nh` and `journalctl` in a directory of setup's PATH. Nothing the units leave out is added.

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
        let nh_bin = root.path().join("nh-bin");
        fs::create_dir(&nh_bin).unwrap();
        let dir = root.path().display();
        script(
            &nh_bin.join("nh"),
            &format!("[ ! -e {dir}/nh-down ] || exit 1\nprintf '%s\\n---\\n' \"$*\" >> {dir}/sent"),
        );
        script(
            &nh_bin.join("journalctl"),
            &format!("[ ! -e {dir}/no-journal ] || exit 1\ncase \"$*\" in *_SYSTEMD_INVOCATION_ID=run-1*) cat {dir}/journal ;; esac"),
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
            .env("PATH", "/usr/bin:/bin");
        c
    }

    fn nebula(&self, args: &[&str]) -> Output {
        let path = format!("{}:/usr/bin:/bin", self.path("nh-bin").display());
        self.command(env!("CARGO_BIN_EXE_nebula"))
            .env("PATH", path)
            .env("NEBULA_RAG_LOCAL", "1")
            .env("NEBULA_DATA_DIR", self.path("data"))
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

    /// The sync ended with `result`, having printed `log`. systemd leaves
    /// the status unset (here: empty) when the process never started.
    fn sync_ended(&self, result: &str, status: &str, log: &str) -> Output {
        fs::write(self.path("journal"), log).unwrap();
        let alert = self.setting("nebula-rag-sync.service", "OnFailure");
        let mut monitor = vec![
            ("MONITOR_SERVICE_RESULT", result),
            ("MONITOR_INVOCATION_ID", "run-1"),
        ];
        if !status.is_empty() {
            monitor.push(("MONITOR_EXIT_STATUS", status));
        }
        self.start(&alert, "ExecStart", &monitor)
    }

    fn state(&self) -> PathBuf {
        self.path("data/rag-sync-reported")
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

#[test]
fn credentials_reach_neither_the_notification_nor_the_state() {
    let host = Host::new();
    let error = "web: sync failed: git fetch: fatal: unable to access \
        'https://user:SECRET1@example.invalid/web.git?token=SECRET2&ref=SECRET3': error: 403";
    host.sync_failed(&failures(&[
        error,
        "api: sync failed: curl: https://SECRET4@example.invalid/x Bearer SECRET5abcdefghijk",
        "app: sync failed: denied {\"Authorization\":\"Basic SECRET6==\"}",
        "cli: sync failed: denied, authorization: token SECRET7",
        "sso: sync failed: http://example.invalid/login?email=me@example.invalid&access_token=SECRET8",
    ]));
    let sent = host.sent().concat();
    let state = fs::read_to_string(host.state()).unwrap();
    for text in [&sent, &state] {
        assert!(!text.contains("SECRET"), "{text}");
    }
    for readable in [
        "web: sync failed: git fetch: fatal: unable to access",
        "example.invalid/web.git",
        "error: 403",
        "cli: sync failed: denied",
    ] {
        assert!(sent.contains(readable), "{readable}: {sent}");
    }
    host.sync_failed(&failures(&[&error.replace("SECRET1", "ROTATED")]));
    assert_eq!(
        host.sent().len(),
        1,
        "a rotated credential is no new problem"
    );
}

#[test]
fn setup_refuses_a_path_systemd_would_read_differently() {
    let host = Host::new();
    let exe = host.path("bin/nebula");
    for dir in [
        "/tmp/a b",
        "/tmp/a%u",
        "/tmp/${HOME}",
        "/tmp/a\"b",
        "/tmp/a\\b",
        "data",
    ] {
        for (data, exe) in [
            (dir.to_string(), exe.display().to_string()),
            ("/tmp/data".to_string(), format!("{dir}/nebula")),
        ] {
            let out = host
                .command(env!("CARGO_BIN_EXE_nebula"))
                .env("NEBULA_RAG_LOCAL", "1")
                .env("NEBULA_DATA_DIR", &data)
                .args(["rag", "setup", "--dry-run", "--exe", &exe])
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "accepted {data} and {exe}");
            assert!(err.contains(dir), "{err}");
        }
    }
}

#[test]
fn a_failure_with_no_diagnostics_still_alerts_once() {
    let host = Host::new();
    let no_app_lines = "Error: 1 app(s) failed to sync\n";
    for (result, status, log, journal) in [
        ("exit-code", "1", no_app_lines, true),
        ("exit-code", "1", MISSING_REF, false),
        ("resources", "", "", true),
    ] {
        let before = host.sent().len();
        if !journal {
            fs::write(host.path("no-journal"), "").unwrap();
        }
        for _ in 0..2 {
            let out = host.sync_ended(result, status, log);
            assert!(out.status.success(), "{out:?}");
        }
        assert_eq!(host.sent().len(), before + 1, "{result} {log}");
        let _ = fs::remove_file(host.path("no-journal"));
    }
}

#[test]
fn a_corrupt_state_file_is_rewritten() {
    let host = Host::new();
    fs::create_dir_all(host.path("data")).unwrap();
    fs::write(host.state(), b"\xff\n").unwrap();
    host.sync_failed(MISSING_REF);
    host.sync_failed(MISSING_REF);
    assert_eq!(host.sent().len(), 1);
}

#[test]
fn a_run_error_alerts_whenever_it_changes() {
    let host = Host::new();
    host.sync_failed(MISSING_REF);
    for error in ["disk I/O error", "disk full", "disk I/O error"] {
        let before = host.sent().len();
        host.sync_failed(&format!("Error: {error}\n"));
        host.sync_failed(&format!("Error: {error}\n"));
        assert_eq!(host.sent().len(), before + 1, "{error}");
    }
    host.sync_failed(MISSING_REF);
    assert_eq!(host.sent().len(), 4, "web was already reported");
}

#[test]
fn a_long_alert_is_cut_and_says_how_many_problems_it_leaves_out() {
    let host = Host::new();
    let lines: Vec<String> = (0..450)
        .map(|i| format!("app{i}: sync failed: {}", "x".repeat(310)))
        .collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    host.sync_failed(&failures(&lines));
    host.sync_failed(&failures(&lines));
    let sent = host.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].len() < 2100, "{} bytes", sent[0].len());
    let shown = sent[0].matches(": sync failed: ").count();
    assert!(shown > 0);
    assert!(sent[0].contains(&(450 - shown).to_string()), "{}", sent[0]);
}
