//! `nebula remote <host> …`: the host-side view of remote projects.
//!
//! Sessions on a remote host are owned by the host's own daemon and
//! mirrored here by the relay (see the daemon's `relay.rs`), so the local
//! snapshot already says what runs on findl. What it can't say — nebula's
//! version there, whether the host daemon is up — this module asks over
//! ssh. Every ssh hop is BatchMode: a host that needs a password fails fast
//! instead of hanging a CLI.

use crate::ipc::{handshake, subscribe_snapshot, try_connect};
use anyhow::{bail, Context, Result};
use nebula_core::{paths, Agent, Project, Worktree};
use std::process::Command;

pub enum RemoteOp {
    Status,
    Sessions,
    /// Every ~2s until Ctrl-C.
    Watch,
    /// Skills, `git pull` on every remote checkout, and the local
    /// project's `.env` files to the host (`force_env` overwrites).
    Sync {
        force_env: bool,
    },
    Upgrade,
    /// `nebula refresh` on the host: its daemon moves to the installed build
    /// and resumes its agent sessions.
    Refresh(crate::refresh::Opts),
    /// `nebula kill` on the host: restarts its daemon, ending every
    /// session there.
    Restart,
}

pub async fn run(host: String, op: RemoteOp) -> Result<()> {
    match op {
        RemoteOp::Status => status(&host).await,
        RemoteOp::Sessions => {
            let snap = snapshot().await?;
            print_sessions(&host, &snap, true).await?;
            print_host_sessions(&host, &snap);
            Ok(())
        }
        RemoteOp::Watch => watch(&host).await,
        RemoteOp::Sync { force_env } => sync(&host, force_env).await,
        RemoteOp::Upgrade => upgrade(&host),
        RemoteOp::Refresh(opts) => refresh(&host, opts),
        RemoteOp::Restart => restart(&host),
    }
}

pub(crate) type Snapshot = (Vec<Project>, Vec<Worktree>, Vec<Agent>);

pub(crate) async fn snapshot() -> Result<Snapshot> {
    let Ok(stream) = try_connect(&paths::socket_path()).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = handshake(stream).await?;
    subscribe_snapshot(&mut conn).await
}

/// Projects of the snapshot that live on `host`.
fn projects_on<'a>(snap: &'a Snapshot, host: &str) -> Vec<&'a Project> {
    snap.0
        .iter()
        .filter(|p| p.host.as_deref() == Some(host))
        .collect()
}

/// Local-daemon sessions whose checkout is on `host`, with their worktree.
fn sessions_on<'a>(snap: &'a Snapshot, host: &str) -> Vec<(&'a Agent, &'a Worktree, &'a Project)> {
    let projects = projects_on(snap, host);
    snap.2
        .iter()
        .filter_map(|a| {
            let w = snap.1.iter().find(|w| w.id == a.worktree_id)?;
            let p = projects.iter().find(|p| p.id == w.project_id)?;
            Some((a, w, *p))
        })
        .collect()
}

/// `ssh host <script>` with the remote `~/.local/bin` on PATH (where
/// install.sh puts nebula and where the CLIs usually live). Stdout on
/// success; the host's stderr as the error otherwise.
pub(crate) fn ssh(host: &str, script: &str, tty: bool) -> Result<String> {
    ssh_with_bin(std::path::Path::new("ssh"), host, script, tty)
}

fn ssh_with_bin(ssh_bin: &std::path::Path, host: &str, script: &str, tty: bool) -> Result<String> {
    let mut cmd = Command::new(ssh_bin);
    if tty {
        cmd.arg("-t");
    }
    cmd.args(nebula_core::remote::ssh_batch_opts());
    cmd.args(["--", host]);
    cmd.arg(with_remote_path(script));
    if tty {
        // The remote command draws on our terminal (nebula upgrade's
        // progress); nothing to capture.
        let status = cmd.status().context("run ssh")?;
        if !status.success() {
            bail!("ssh {host} exited with {status}");
        }
        return Ok(String::new());
    }
    let out = cmd.output().context("run ssh")?;
    if !out.status.success() {
        bail!(
            "ssh {host}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Puts the remote `~/.local/bin` and `~/.cargo/bin` on PATH.
pub(crate) const REMOTE_PATH: &str = "export PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:$PATH\";";

/// `script` with [`REMOTE_PATH`] before it.
pub(crate) fn with_remote_path(script: &str) -> String {
    format!("{REMOTE_PATH} {script}")
}

async fn status(host: &str) -> Result<()> {
    let snap = snapshot().await?;
    let projects = projects_on(&snap, host);
    if projects.is_empty() {
        println!("no remote projects on {host} (add one: nebula add {host}:/path)");
    }
    for p in &projects {
        let n = snap.1.iter().filter(|w| w.project_id == p.id).count();
        println!(
            "project {} @{host}  {}  ({n} checkout{})",
            p.name,
            p.repo_path.display(),
            if n == 1 { "" } else { "s" }
        );
    }
    // The host itself.
    match ssh(host, HOST_STATUS, false) {
        Ok(out) => {
            for l in out.lines() {
                println!("{host}: {l}");
            }
            let local = nebula_core::build_id::get();
            let theirs = out.lines().find_map(version_build_id).unwrap_or("unknown");
            println!(
                "binary: {theirs} vs local {local} ({})",
                build_drift(theirs, local).label()
            );
        }
        Err(e) => println!("{host}: unreachable — {e}"),
    }
    println!("skills: {}", skills_drift(host));
    print_sessions(host, &snap, false).await?;
    print_host_sessions(host, &snap);
    Ok(())
}

/// The host daemon's own sessions — every project there, not only the ones
/// mirrored here — so a host whose work lives in other projects does not
/// read as idle.
fn print_host_sessions(host: &str, snap: &Snapshot) {
    let mirrored: std::collections::HashSet<String> = sessions_on(snap, host)
        .iter()
        .map(|(a, ..)| a.id.to_string())
        .collect();
    let out = match ssh(host, "nebula agent list --all", false) {
        Ok(out) => out,
        Err(e) => return println!("host daemon on {host}: unreachable — {e}"),
    };
    match host_own_sessions(&out, &mirrored) {
        Ok(own) => {
            for line in own {
                println!("{line}");
            }
        }
        Err(e) => println!("host daemon on {host}: unreadable agent list — {e}"),
    }
}

/// Lines for the unarchived sessions in a host's `agent list --all` that
/// are not mirrored here, after a header counting them and the archived.
fn host_own_sessions(
    json: &str,
    mirrored: &std::collections::HashSet<String>,
) -> Result<Vec<String>> {
    let rows: Vec<serde_json::Value> = serde_json::from_str(json.trim())?;
    let field = |r: &serde_json::Value, k: &str| r[k].as_str().unwrap_or("").to_string();
    let own: Vec<&serde_json::Value> = rows
        .iter()
        .filter(|r| !mirrored.contains(r["id"].as_str().unwrap_or("")))
        .collect();
    let archived = own.iter().filter(|r| r["archived"] == true).count();
    let mut live: Vec<&serde_json::Value> = own
        .iter()
        .copied()
        .filter(|r| r["archived"] != true)
        .collect();
    live.sort_by_key(|r| (field(r, "project"), field(r, "worktree")));
    let mut lines = vec![format!(
        "host daemon's own sessions: {}{}",
        live.len(),
        if archived > 0 {
            format!("  (+{archived} archived)")
        } else {
            String::new()
        }
    )];
    for r in live {
        let at = r["host"]
            .as_str()
            .map(|h| format!("@{h}"))
            .unwrap_or_default();
        lines.push(format!(
            "  {:<12} {:<7} {:<28} {}{at}/{}{}{}",
            field(r, "status"),
            field(r, "kind"),
            truncate(&field(r, "name"), 28),
            field(r, "project"),
            field(r, "worktree"),
            if r["alive"] == false { "  (idle)" } else { "" },
            r["silent_minutes"]
                .as_u64()
                .map(|m| format!("  (silent {m} min)"))
                .unwrap_or_default()
        ));
    }
    Ok(lines)
}

/// The host's nebula build and its daemon's. Only a binary whose version
/// shows a build id has `_daemon-build`; an older one would take it for
/// `nebula <dir>` and add a project.
const HOST_STATUS: &str =
    "v=$(nebula --version 2>/dev/null) || v='nebula: not installed'; echo \"$v\"; \
    if nebula agent list --all >/dev/null 2>&1; then \
    case \"$v\" in *'('*) b=$(nebula _daemon-build 2>/dev/null);; esac; \
    echo \"daemon: running${b:+ (build $b)}\"; else echo 'daemon: not running'; fi";

/// The build id in a `nebula --version` line: `nebula 0.6.0 (abc1234)`.
fn version_build_id(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("nebula ")?;
    let (_, id) = rest.rsplit_once('(')?;
    id.strip_suffix(')')
}

#[derive(Debug, PartialEq)]
enum Drift {
    Same,
    Differs,
    /// A build without an id, or two dirty builds of one commit.
    Unknown,
}

impl Drift {
    fn label(&self) -> &'static str {
        match self {
            Drift::Same => "same",
            Drift::Differs => "differs",
            Drift::Unknown => "unknown",
        }
    }
}

fn build_drift(theirs: &str, ours: &str) -> Drift {
    if theirs == "unknown" || ours == "unknown" {
        return Drift::Unknown;
    }
    let sha = |id: &str| id.trim_end_matches("-dirty").to_string();
    if sha(theirs) != sha(ours) {
        Drift::Differs
    } else if theirs.ends_with("-dirty") || ours.ends_with("-dirty") {
        Drift::Unknown
    } else {
        Drift::Same
    }
}

fn skills_drift(host: &str) -> String {
    match check_skills(host) {
        SkillsCheck::InSync => "in sync".into(),
        SkillsCheck::Differ(1) => "1 file differs".into(),
        SkillsCheck::Differ(n) => format!("{n} files differ"),
        SkillsCheck::Stale => "stale (differs from this machine)".into(),
        SkillsCheck::Failed(why) => why,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SkillsCheck {
    InSync,
    Differ(usize),
    Stale,
    Failed(String),
}

fn parse_skills_check(stdout: &str) -> Option<SkillsCheck> {
    let val = stdout
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("differ: "))?
        .trim();
    if val == "stale" {
        return Some(SkillsCheck::Stale);
    }
    match val.parse::<usize>().ok()? {
        0 => Some(SkillsCheck::InSync),
        n => Some(SkillsCheck::Differ(n)),
    }
}

/// `nebula-sync-skills --check`: compares the local digest against the host's
/// stamp (falling back to content checksum when no stamp exists).
pub(crate) fn check_skills(host: &str) -> SkillsCheck {
    let Some(script) = which("nebula-sync-skills") else {
        return SkillsCheck::Failed(
            "unknown — `nebula-sync-skills` not on PATH (see the sync-skills skill)".into(),
        );
    };
    let check = output_within(
        Command::new(script).args(["--check", host]),
        SKILLS_CHECK_BOUND,
    );
    let out = match check {
        Ok(out) => out,
        Err(e) => return SkillsCheck::Failed(format!("check failed — {e}")),
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    match parse_skills_check(&stdout) {
        Some(result) if out.status.success() => result,
        _ => SkillsCheck::Failed(format!(
            "check failed — {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

const SKILLS_CHECK_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

/// The checker's ssh can hang on a dead link or a password prompt; it runs
/// in its own process group so a timeout kills ssh too. The group is
/// signalled only while `try_wait` still sees the leader unreaped, so its id
/// cannot belong to a recycled process.
fn output_within(
    cmd: &mut Command,
    bound: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    output_signalling(cmd, bound, |pgid| {
        match unsafe { kill(-(pgid as i32), SIGKILL) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    })
}

fn output_signalling(
    cmd: &mut Command,
    bound: std::time::Duration,
    kill_group: impl Fn(u32) -> std::io::Result<()>,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = std::sync::mpsc::channel();
        if let Some(mut pipe) = pipe {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                let _ = tx.send(buf);
            });
        }
        rx
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let deadline = std::time::Instant::now() + bound;
    let timed_out = || {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("no answer in {}s", bound.as_secs()),
        )
    };
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            return Err(match kill_group(child.id()) {
                Ok(()) => {
                    let _ = child.wait();
                    timed_out()
                }
                Err(e) => {
                    let _ = child.try_wait();
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("{}; could not stop it: {e}", timed_out()),
                    )
                }
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let rest = || deadline.saturating_duration_since(std::time::Instant::now());
    let stdout = stdout.recv_timeout(rest()).map_err(|_| timed_out())?;
    let stderr = stderr.recv_timeout(rest()).map_err(|_| timed_out())?;
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

const SKILLS_CHECK_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Cached per host for a day so a burst of `nebula agent new` pays the ssh
/// round trip once.
pub(crate) fn skills_warning(
    host: &str,
    cache_dir: &std::path::Path,
    check: impl FnOnce(&str) -> SkillsCheck,
) -> Option<String> {
    let differ_warning = |n: usize| {
        format!(
            "warning: skills on {host} differ from this machine ({n} file{}); run scripts/sync-skills.sh {host}",
            if n == 1 { "" } else { "s" }
        )
    };
    let stale_warning = || {
        format!(
            "warning: skills on {host} differ from this machine; run scripts/sync-skills.sh {host}"
        )
    };
    let cache = cache_dir.join(host);
    let fresh = std::fs::metadata(&cache)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < SKILLS_CHECK_TTL);
    let entry = fresh
        .then(|| std::fs::read_to_string(&cache).ok())
        .flatten();
    let cached = entry.as_deref().and_then(|e| match e {
        "ok" | "failed" => Some(None),
        "stale" => Some(Some(stale_warning())),
        e => e
            .strip_prefix("differ ")
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .map(|n| Some(differ_warning(n))),
    });
    if let Some(warning) = cached {
        return warning;
    }
    let (entry, warning) = match check(host) {
        SkillsCheck::InSync => ("ok".to_string(), None),
        SkillsCheck::Differ(n) => (format!("differ {n}"), Some(differ_warning(n))),
        SkillsCheck::Stale => ("stale".to_string(), Some(stale_warning())),
        SkillsCheck::Failed(why) => (
            "failed".to_string(),
            Some(format!(
                "warning: could not check skills on {host} ({why}); going ahead"
            )),
        ),
    };
    let tmp = cache_dir.join(format!(".{host}.{}", std::process::id()));
    let _ = std::fs::create_dir_all(cache_dir)
        .and_then(|_| std::fs::write(&tmp, entry))
        .and_then(|_| std::fs::rename(&tmp, &cache));
    warning
}

async fn print_sessions(host: &str, snap: &Snapshot, everything: bool) -> Result<()> {
    let all = sessions_on(snap, host);
    // `status` is the glance: live rows only, archived as a count.
    // `sessions` is the ledger and shows everything.
    let archived = all.iter().filter(|(a, ..)| a.archived).count();
    let ours: Vec<_> = all
        .iter()
        .filter(|(a, ..)| everything || !a.archived)
        .collect();
    println!(
        "sessions on {host}: {}{}",
        ours.len(),
        if !everything && archived > 0 {
            format!("  (+{archived} archived)")
        } else {
            String::new()
        }
    );
    for (a, w, p) in ours {
        println!(
            "  {:<12} {:<7} {:<28} {}/{}{}",
            a.status.as_str(),
            a.kind.as_str(),
            truncate(&a.name, 28),
            p.name,
            w.branch,
            if a.archived {
                "  (archived)"
            } else if !a.alive {
                "  (idle)"
            } else {
                ""
            }
        );
    }
    Ok(())
}

async fn watch(host: &str) -> Result<()> {
    loop {
        let snap = snapshot().await?;
        print!("\x1b[2J\x1b[H");
        println!(
            "nebula remote {host} watch — {}   (Ctrl-C to stop)",
            chrono_now()
        );
        print_sessions(host, &snap, false).await?;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

fn chrono_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!(
        "{:02}:{:02}:{:02} UTC",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60
    )
}

const GIT_SYNC_CONCURRENCY: usize = 8;

fn git_sync_line(ssh_bin: &std::path::Path, host: &str, path: &str) -> String {
    let script = format!(
        "git -C {p} fetch -q origin 2>&1 && git -C {p} pull -q --ff-only 2>&1 && git -C {p} log --oneline -1",
        p = nebula_core::remote::ssh_quote(path)
    );
    match ssh_with_bin(ssh_bin, host, &script, false) {
        Ok(out) => format!("git {path}: {}", out.trim()),
        Err(e) => format!("git {path}: {e}"),
    }
}

fn git_common_dirs(ssh_bin: &std::path::Path, host: &str, paths: &[String]) -> Vec<String> {
    let quoted: Vec<String> = paths
        .iter()
        .map(|p| nebula_core::remote::ssh_quote(p))
        .collect();
    let script = format!(
        "for p in {}; do git -C \"$p\" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || echo; done",
        quoted.join(" ")
    );
    let out = ssh_with_bin(ssh_bin, host, &script, false).unwrap_or_default();
    let dirs: Vec<&str> = out.lines().map(str::trim).collect();
    if dirs.len() != paths.len() {
        return vec![String::new(); paths.len()];
    }
    paths
        .iter()
        .zip(dirs)
        .map(|(path, dir)| {
            if dir.is_empty() {
                path.clone()
            } else {
                dir.to_string()
            }
        })
        .collect()
}

fn parse_sync_hosts(spec: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    for part in spec.split(',') {
        let host = part.trim();
        if !host.is_empty() && !hosts.iter().any(|h| h == host) {
            hosts.push(host.to_string());
        }
    }
    hosts
}

/// `checkouts` are (repo, path) pairs. Worktrees of one repo share its ref
/// locks, so each repo's checkouts sync one after another.
fn sync_checkouts_with(
    ssh_bin: &std::path::Path,
    host: &str,
    checkouts: &[(String, String)],
    concurrency: usize,
) -> Vec<String> {
    let mut repos: Vec<&str> = Vec::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, (repo, _)) in checkouts.iter().enumerate() {
        match repos.iter().position(|r| r == repo) {
            Some(g) => groups[g].push(i),
            None => {
                repos.push(repo);
                groups.push(vec![i]);
            }
        }
    }
    if groups.is_empty() {
        return Vec::new();
    }
    let workers = concurrency.max(1).min(groups.len());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut indexed: Vec<(usize, String)> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let next = &next;
                let groups = &groups;
                s.spawn(move || {
                    let mut out = Vec::new();
                    loop {
                        let g = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(group) = groups.get(g) else {
                            break;
                        };
                        for &i in group {
                            out.push((i, git_sync_line(ssh_bin, host, &checkouts[i].1)));
                        }
                    }
                    out
                })
            })
            .collect();
        let mut all = Vec::with_capacity(checkouts.len());
        for h in handles {
            all.extend(h.join().unwrap());
        }
        all
    });
    indexed.sort_by_key(|(i, _)| *i);
    indexed.into_iter().map(|(_, line)| line).collect()
}

fn sync_one_host(
    host: &str,
    snap: &Snapshot,
    force_env: bool,
    ssh_bin: &std::path::Path,
    skills_bin: Option<&std::path::Path>,
    stream_skills: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    match skills_bin {
        Some(script) if stream_skills => {
            println!("skills → {host}");
            match Command::new(script).arg(host).status() {
                Ok(status) if !status.success() => println!("  skills sync failed ({status})"),
                Err(e) => println!("  skills sync failed ({e})"),
                Ok(_) => {}
            }
        }
        Some(script) => {
            lines.push(format!("skills → {host}"));
            match Command::new(script).arg(host).output() {
                Ok(out) => {
                    for l in String::from_utf8_lossy(&out.stdout).lines() {
                        lines.push(format!("  {l}"));
                    }
                    if !out.status.success() {
                        let err = String::from_utf8_lossy(&out.stderr);
                        let err = err.trim();
                        if err.is_empty() {
                            lines.push(format!("  skills sync failed ({})", out.status));
                        } else {
                            lines.push(format!("  skills sync failed ({}): {err}", out.status));
                        }
                    }
                }
                Err(e) => lines.push(format!("  skills sync failed ({e})")),
            }
        }
        None => lines.push(
            "skills: `nebula-sync-skills` not on PATH — see the sync-skills skill; skipped".into(),
        ),
    }

    let paths: Vec<String> = {
        let projects = projects_on(snap, host);
        let mut paths: Vec<String> = Vec::new();
        for w in &snap.1 {
            let path = w.path.to_string_lossy().into_owned();
            if projects.iter().any(|p| p.id == w.project_id) && !paths.contains(&path) {
                paths.push(path);
            }
        }
        paths
    };
    if paths.is_empty() {
        lines.push(format!("git: no remote checkouts on {host}"));
    } else {
        let checkouts: Vec<(String, String)> = git_common_dirs(ssh_bin, host, &paths)
            .into_iter()
            .zip(paths)
            .collect();
        lines.extend(sync_checkouts_with(
            ssh_bin,
            host,
            &checkouts,
            GIT_SYNC_CONCURRENCY,
        ));
    }

    for remote in projects_on(snap, host) {
        let Some(local) = snap.0.iter().find(|p| {
            p.host.is_none() && p.name == remote.name && p.workspace_id == remote.workspace_id
        }) else {
            continue;
        };
        let files = match nebula_core::envfiles::list_local(&local.repo_path) {
            Ok(files) => files,
            Err(e) => {
                lines.push(format!("env {}: {e}", remote.name));
                continue;
            }
        };
        if files.is_empty() {
            lines.push(format!("env {}: no local .env files", remote.name));
            continue;
        }
        match nebula_core::envfiles::push(
            &local.repo_path,
            host,
            &remote.repo_path,
            &files,
            force_env,
        ) {
            Ok(p) => {
                let list = |v: &[std::path::PathBuf]| {
                    v.iter()
                        .map(|f| f.to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                if !p.sent.is_empty() {
                    lines.push(format!(
                        "env {} → {host}: sent {}",
                        remote.name,
                        list(&p.sent)
                    ));
                }
                if !p.kept.is_empty() {
                    lines.push(format!(
                        "env {}: kept on {host} (differs? --force-env overwrites): {}",
                        remote.name,
                        list(&p.kept)
                    ));
                }
            }
            Err(e) => lines.push(format!("env {} → {host}: {e}", remote.name)),
        }
    }
    lines
}

fn sync_hosts_with(
    hosts: &[String],
    snap: &Snapshot,
    force_env: bool,
    ssh_bin: &std::path::Path,
    skills_bin: Option<&std::path::Path>,
) -> Vec<(String, Vec<String>)> {
    if hosts.len() <= 1 {
        return hosts
            .iter()
            .map(|h| {
                (
                    h.clone(),
                    sync_one_host(h, snap, force_env, ssh_bin, skills_bin, false),
                )
            })
            .collect();
    }
    let mut results: Vec<(usize, String, Vec<String>)> = std::thread::scope(|s| {
        let handles: Vec<_> = hosts
            .iter()
            .enumerate()
            .map(|(i, host)| {
                s.spawn(move || {
                    let out = sync_one_host(host, snap, force_env, ssh_bin, skills_bin, false);
                    (i, host.clone(), out)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    results.sort_by_key(|(i, _, _)| *i);
    results
        .into_iter()
        .map(|(_, host, out)| (host, out))
        .collect()
}

/// Skills (the same mirror `nss` runs) and a fast-forward pull on every
/// remote checkout of the host's projects, so the server never trails the
/// laptop by a stale branch or a missing skill.
async fn sync(host: &str, force_env: bool) -> Result<()> {
    let hosts = parse_sync_hosts(host);
    if hosts.is_empty() {
        bail!("no host specified");
    }
    let snap = snapshot().await?;
    let skills_bin = which("nebula-sync-skills");
    let ssh_bin = std::path::Path::new("ssh");
    if hosts.len() == 1 {
        let lines = sync_one_host(
            &hosts[0],
            &snap,
            force_env,
            ssh_bin,
            skills_bin.as_deref(),
            true,
        );
        for line in lines {
            println!("{line}");
        }
    } else {
        for (h, lines) in sync_hosts_with(&hosts, &snap, force_env, ssh_bin, skills_bin.as_deref())
        {
            println!("=== {h} ===");
            for line in lines {
                println!("{line}");
            }
        }
    }
    Ok(())
}

fn upgrade(host: &str) -> Result<()> {
    // Interactive on purpose: nebula upgrade prints progress. The host's
    // daemon keeps running the old build (and its sessions) until
    // `nebula remote <host> refresh`.
    ssh(host, "nebula upgrade && nebula --version", true)?;
    Ok(())
}

/// The host's own `nebula refresh`, which outlives this ssh. The relay here
/// finds the new daemon and re-attaches by itself.
fn refresh(host: &str, opts: crate::refresh::Opts) -> Result<()> {
    let mut script = String::from("nebula refresh");
    if opts.dry_run {
        script.push_str(" --dry-run");
    }
    if opts.no_resume {
        script.push_str(" --no-resume");
    }
    ssh(host, &script, true)?;
    Ok(())
}

/// `nebula kill` on the host. Its daemon owns every session there, so
/// this ends them all — the one remote action with that blast radius.
fn restart(host: &str) -> Result<()> {
    ssh(host, "nebula kill; sleep 1; nebula agent list --all >/dev/null 2>&1 && echo 'daemon: running' || echo 'daemon: stopped (starts on the next relay connect)'", true)?;
    Ok(())
}

pub(crate) fn which(bin: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join(bin))
            .find(|f| f.is_file())
    })
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max - 1).collect::<String>() + "…"
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn host_sessions_list_every_project_and_skip_mirrored_rows() {
        let json = r#"[
            {"id":"m1","name":"Mirrored","kind":"claude","status":"running","project":"nebula","worktree":"main","archived":false,"alive":true},
            {"id":"v1","name":"CFR Verify A","kind":"claude","status":"running","project":"vela-hub-fork","worktree":"cfr-a","archived":false,"alive":true,"host":"laptop"},
            {"id":"v2","name":"Done","kind":"codex","status":"finished","project":"uppo","worktree":"main","archived":false,"alive":false},
            {"id":"old","name":"Old","kind":"claude","status":"finished","project":"uppo","worktree":"main","archived":true,"alive":false}
        ]"#;
        let mirrored = ["m1".to_string()].into_iter().collect();
        let lines = super::host_own_sessions(json, &mirrored).unwrap();
        assert_eq!(lines[0], "host daemon's own sessions: 2  (+1 archived)");
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[1].contains("uppo/main") && lines[1].ends_with("(idle)"),
            "{lines:?}"
        );
        assert!(
            lines[2].contains("running") && lines[2].contains("vela-hub-fork@laptop/cfr-a"),
            "{lines:?}"
        );
    }
    use super::*;

    const FINDL_DIFFERS_3: &str = "warning: skills on findl differ from this machine (3 files); run scripts/sync-skills.sh findl";

    #[test]
    fn spawn_on_a_host_whose_skills_differ_warns_with_the_sync_command() {
        let cache = tempfile::tempdir().unwrap();
        let warning = skills_warning("findl", cache.path(), |_| SkillsCheck::Differ(3));
        assert_eq!(warning.as_deref(), Some(FINDL_DIFFERS_3));
    }

    #[test]
    fn spawn_on_a_host_in_sync_prints_no_warning() {
        let cache = tempfile::tempdir().unwrap();
        assert_eq!(
            skills_warning("findl", cache.path(), |_| SkillsCheck::InSync),
            None
        );
    }

    #[test]
    fn a_second_spawn_within_a_day_reuses_the_first_check() {
        let cache = tempfile::tempdir().unwrap();
        skills_warning("findl", cache.path(), |_| SkillsCheck::Differ(3));
        let warning = skills_warning("findl", cache.path(), |_| panic!("checked twice"));
        assert_eq!(warning.as_deref(), Some(FINDL_DIFFERS_3));
    }

    #[test]
    fn a_check_older_than_a_day_runs_again() {
        let cache = tempfile::tempdir().unwrap();
        skills_warning("findl", cache.path(), |_| SkillsCheck::Differ(3));
        let day_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(25 * 3600);
        std::fs::File::options()
            .write(true)
            .open(cache.path().join("findl"))
            .unwrap()
            .set_modified(day_ago)
            .unwrap();
        assert_eq!(
            skills_warning("findl", cache.path(), |_| SkillsCheck::InSync),
            None
        );
    }

    #[test]
    fn a_corrupt_cache_entry_is_checked_again() {
        let cache = tempfile::tempdir().unwrap();
        for corrupt in ["", "differ", "differ x", "3", "okay"] {
            std::fs::write(cache.path().join("findl"), corrupt).unwrap();
            let warning = skills_warning("findl", cache.path(), |_| SkillsCheck::Differ(3));
            assert_eq!(warning.as_deref(), Some(FINDL_DIFFERS_3), "{corrupt:?}");
        }
    }

    #[test]
    fn a_timed_out_check_is_reaped_before_it_returns() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let script = format!(
            "echo $$ > {}; perl -MPOSIX -e 'fork and exit; POSIX::setsid(); sleep 5'; exec sleep 30",
            pid_file.display()
        );
        let out = output_within(
            Command::new("sh").args(["-c", &script]),
            std::time::Duration::from_millis(500),
        );
        assert_eq!(out.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let still_there = Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(!still_there, "checker {} left unreaped", pid.trim());
    }

    #[test]
    fn a_check_that_cannot_be_killed_still_times_out_within_the_bound() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let script = format!("echo $$ > {}; exec sleep 30", pid_file.display());
        let started = std::time::Instant::now();
        let out = output_signalling(
            Command::new("sh").args(["-c", &script]),
            std::time::Duration::from_millis(500),
            |_| Err(std::io::Error::from_raw_os_error(1)),
        );
        let elapsed = started.elapsed();
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        Command::new("kill")
            .args(["-KILL", pid.trim()])
            .status()
            .unwrap();
        assert_eq!(out.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "returned after {elapsed:?}"
        );
    }

    #[test]
    fn a_failed_check_warns_only_once() {
        let cache = tempfile::tempdir().unwrap();
        let first = skills_warning("findl", cache.path(), |_| {
            SkillsCheck::Failed("ssh: connect to host findl: timed out".into())
        });
        assert_eq!(
            first.as_deref(),
            Some("warning: could not check skills on findl (ssh: connect to host findl: timed out); going ahead")
        );
        assert_eq!(
            skills_warning("findl", cache.path(), |_| panic!("checked twice")),
            None
        );
    }

    #[test]
    fn sync_checkouts_runs_bounded_in_parallel_with_stable_order() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let ssh_bin = dir.path().join("fake-ssh");
        let script = format!(
            r#"#!/bin/sh
set -eu
state="{state}"
while [ $# -gt 0 ]; do
  case "$1" in
    -o) shift 2 ;;
    --) shift; break ;;
    -*) shift ;;
    *) break ;;
  esac
done
host="$1"
shift
cmd="$*"
repo=$(printf '%s' "$cmd" | sed -E "s/.*git -C '([^']+)'.*/\1/")
idx=${{repo##*-}}

lock() {{ while ! mkdir "$state/lock" 2>/dev/null; do sleep 0.005; done; }}
unlock() {{ rmdir "$state/lock"; }}

lock
cur=$(cat "$state/cur" 2>/dev/null || echo 0)
cur=$((cur + 1))
echo "$cur" >"$state/cur"
max=$(cat "$state/max" 2>/dev/null || echo 0)
[ "$cur" -gt "$max" ] && echo "$cur" >"$state/max"
unlock

case "$idx" in
  00|01|02|03) sleep 0.25 ;;
  04|05|06|07) sleep 0.12 ;;
  *) sleep 0.04 ;;
esac

lock
cur=$(cat "$state/cur")
echo $((cur - 1)) >"$state/cur"
unlock

echo "abc$idx synced $host:$repo"
"#,
            state = state.display()
        );
        std::fs::write(&ssh_bin, script).unwrap();
        std::fs::set_permissions(&ssh_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let paths: Vec<(String, String)> = (0..12)
            .map(|i| (format!("/srv/repo-{i:02}"), format!("/srv/repo-{i:02}")))
            .collect();
        let bound = 4;
        let lines = sync_checkouts_with(&ssh_bin, "box", &paths, bound);

        let max_active: usize = std::fs::read_to_string(state.join("max"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            max_active >= 2 && max_active <= bound,
            "expected bounded concurrency in 2..={bound}, measured {max_active}"
        );
        let expected: Vec<String> = (0..12)
            .map(|i| format!("git /srv/repo-{i:02}: abc{i:02} synced box:/srv/repo-{i:02}"))
            .collect();
        assert_eq!(lines, expected);
    }

    #[test]
    fn sync_hosts_runs_multiple_hosts_in_parallel_with_stable_order() {
        use nebula_core::{ProjectId, WorkspaceId, WorktreeId};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let ssh_bin = dir.path().join("fake-ssh");
        let script = format!(
            r#"#!/bin/sh
set -eu
state="{state}"
while [ $# -gt 0 ]; do
  case "$1" in
    -o) shift 2 ;;
    --) shift; break ;;
    -*) shift ;;
    *) break ;;
  esac
done
host="$1"
shift
lock() {{ while ! mkdir "$state/lock" 2>/dev/null; do sleep 0.005; done; }}
unlock() {{ rmdir "$state/lock"; }}
lock
cur=$(cat "$state/cur" 2>/dev/null || echo 0)
cur=$((cur + 1))
echo "$cur" >"$state/cur"
max=$(cat "$state/max" 2>/dev/null || echo 0)
[ "$cur" -gt "$max" ] && echo "$cur" >"$state/max"
unlock
case "$host" in
  host-a) sleep 0.25 ;;
  host-b) sleep 0.05 ;;
esac
lock
cur=$(cat "$state/cur")
echo $((cur - 1)) >"$state/cur"
unlock
echo "ok $host"
"#,
            state = state.display()
        );
        std::fs::write(&ssh_bin, script).unwrap();
        std::fs::set_permissions(&ssh_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let make_pair = |id: &str, host: &str| {
            let pid = ProjectId(format!("p-{id}"));
            let p = Project {
                id: pid.clone(),
                name: format!("app-{id}"),
                repo_path: std::path::PathBuf::from(format!("/srv/app-{id}")),
                workspace_id: WorkspaceId("default".into()),
                host: Some(host.into()),
                sort_order: 0,
                divider_after: false,
                divider_label: None,
                divider_before: false,
                divider_before_label: None,
            };
            let w = Worktree {
                id: WorktreeId(format!("w-{id}")),
                project_id: pid,
                branch: "main".into(),
                path: std::path::PathBuf::from(format!("/srv/app-{id}")),
                is_main: true,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            };
            (p, w)
        };
        let (pa, wa) = make_pair("a", "host-a");
        let (pb, wb) = make_pair("b", "host-b");
        let snap: Snapshot = (vec![pa, pb], vec![wa, wb], vec![]);

        let hosts = parse_sync_hosts("host-a, host-b, host-a");
        assert_eq!(hosts, vec!["host-a", "host-b"]);

        let results = sync_hosts_with(&hosts, &snap, false, &ssh_bin, None);
        let max_active: usize = std::fs::read_to_string(state.join("max"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(max_active, 2, "expected both hosts to run concurrently");
        assert_eq!(results[0].0, "host-a");
        assert_eq!(results[1].0, "host-b");
        assert!(results[0]
            .1
            .iter()
            .any(|l| l == "git /srv/app-a: ok host-a"));
        assert!(results[1]
            .1
            .iter()
            .any(|l| l == "git /srv/app-b: ok host-b"));
    }

    #[test]
    fn sync_serializes_worktrees_of_one_repo_and_runs_repos_in_parallel() {
        use nebula_core::{ProjectId, WorkspaceId, WorktreeId};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let ssh_bin = dir.path().join("fake-ssh");
        let script = format!(
            r#"#!/bin/sh
set -eu
state="{state}"
while [ $# -gt 0 ]; do
  case "$1" in
    -o) shift 2 ;;
    --) shift; break ;;
    -*) shift ;;
    *) break ;;
  esac
done
shift
case "$*" in
  *rev-parse*)
    printf '%s' "$*" | grep -o "'[^']*'" | tr -d "'" | while read -r p; do
      echo "/srv/$(basename "${{p%-wt*}}")/.git"
    done
    exit 0 ;;
esac
repo=$(printf '%s' "$*" | sed -E "s/.*git -C '([^']+)'.*/\1/")
echo "$repo" >>"$state/visits"
group=$(basename "${{repo%-wt*}}")
lock() {{ while ! mkdir "$state/lock" 2>/dev/null; do sleep 0.005; done; }}
unlock() {{ rmdir "$state/lock"; }}
mkdir "$state/busy-$group" 2>/dev/null || echo "$repo" >>"$state/overlaps"
lock
cur=$(cat "$state/cur" 2>/dev/null || echo 0)
cur=$((cur + 1))
echo "$cur" >"$state/cur"
max=$(cat "$state/max" 2>/dev/null || echo 0)
[ "$cur" -gt "$max" ] && echo "$cur" >"$state/max"
unlock
sleep 0.1
lock
cur=$(cat "$state/cur")
echo $((cur - 1)) >"$state/cur"
unlock
rmdir "$state/busy-$group" 2>/dev/null || true
echo "ok"
"#,
            state = state.display()
        );
        std::fs::write(&ssh_bin, script).unwrap();
        std::fs::set_permissions(&ssh_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let project = |id: &str, repo: &str, workspace: &str| Project {
            id: ProjectId(id.into()),
            name: id.into(),
            repo_path: std::path::PathBuf::from(repo),
            workspace_id: WorkspaceId(workspace.into()),
            host: Some("box".into()),
            sort_order: 0,
            divider_after: false,
            divider_label: None,
            divider_before: false,
            divider_before_label: None,
        };
        let worktree = |project: &str, path: &str| Worktree {
            id: WorktreeId(path.into()),
            project_id: ProjectId(project.into()),
            branch: "main".into(),
            path: std::path::PathBuf::from(path),
            is_main: !path.contains("-wt"),
            created_from: None,
            pinned: false,
            for_branch: false,
            sort_order: 0,
        };
        let projects = vec![
            project("a", "/srv/app-a", "one"),
            project("a-wt1-root", "/srv/app-a-wt1", "two"),
            project("b", "/srv/app-b", "one"),
        ];
        let paths = [
            ("a", "/srv/app-a"),
            ("a", "/srv/app-a-wt1"),
            ("b", "/srv/app-b"),
            ("a", "/srv/app-a-wt2"),
            ("b", "/srv/app-b-wt1"),
            ("a-wt1-root", "/srv/app-a"),
            ("a-wt1-root", "/srv/app-a-wt1"),
            ("a-wt1-root", "/srv/app-a-wt2"),
            ("a-wt1-root", "/srv/app-a-wt3"),
            ("b", "/srv/app-b-wt2"),
        ];
        let worktrees = paths.iter().map(|(p, path)| worktree(p, path)).collect();
        let snap: Snapshot = (projects, worktrees, vec![]);

        let lines = sync_one_host("box", &snap, false, &ssh_bin, None, false);

        let overlaps = std::fs::read_to_string(state.join("overlaps")).unwrap_or_default();
        assert!(
            overlaps.is_empty(),
            "worktrees of one repo synced at the same time: {overlaps}"
        );
        let max_active: usize = std::fs::read_to_string(state.join("max"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(max_active, 2, "the two repos should sync side by side");
        let mut unique: Vec<&str> = Vec::new();
        for (_, path) in paths {
            if !unique.contains(&path) {
                unique.push(path);
            }
        }
        let mut visits: Vec<String> = std::fs::read_to_string(state.join("visits"))
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        visits.sort();
        let mut once: Vec<String> = unique.iter().map(|p| p.to_string()).collect();
        once.sort();
        assert_eq!(visits, once, "each checkout should sync exactly once");
        let git: Vec<&String> = lines.iter().filter(|l| l.starts_with("git ")).collect();
        let expected: Vec<String> = unique
            .iter()
            .map(|path| format!("git {path}: ok"))
            .collect();
        assert_eq!(git, expected.iter().collect::<Vec<_>>());
    }

    #[test]
    fn skills_check_parses_stamp_match_and_stale_and_caches_stale_warning() {
        assert_eq!(
            parse_skills_check("differ: 0\nhooks: current\n"),
            Some(SkillsCheck::InSync)
        );
        assert_eq!(
            parse_skills_check("differ: stale\nhooks: current\n"),
            Some(SkillsCheck::Stale)
        );
        assert_eq!(
            parse_skills_check("differ: 3\nhooks: stale\n"),
            Some(SkillsCheck::Differ(3))
        );

        let cache = tempfile::tempdir().unwrap();
        let expected =
            "warning: skills on findl differ from this machine; run scripts/sync-skills.sh findl";
        assert_eq!(
            skills_warning("findl", cache.path(), |_| SkillsCheck::Stale).as_deref(),
            Some(expected)
        );
        assert_eq!(
            skills_warning("findl", cache.path(), |_| panic!("checked twice")).as_deref(),
            Some(expected)
        );
    }
}
