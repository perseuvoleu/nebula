//! `nebula checkout ff`: fast-forward this host's idle, clean checkouts to
//! their upstream, and say why for each one left alone.

use crate::ipc;
use anyhow::{bail, Result};
use futures::stream::{self, StreamExt};
use nebula_core::{Agent, AgentStatus, Project, TerminalTab, Worktree};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OnceCell;

const PARALLEL: usize = 4;
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// Without BatchMode a host key or passphrase prompt would hang the fetch.
const FETCH_SSH: &str = "ssh -o BatchMode=yes -o ConnectTimeout=15";
const SKILLS_PROJECT: &str = "perseu-stack";
const SKILLS_INSTALL_STEPS: [&str; 3] =
    ["bin/link-skills", "bin/install-core", "bin/install-hooks"];

#[derive(Serialize)]
struct Report {
    host: String,
    results: Vec<Row>,
}

#[derive(Serialize)]
struct Row {
    project: String,
    path: String,
    branch: String,
    #[serde(flatten)]
    outcome: Outcome,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    installed: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    install_failed: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Outcome {
    FastForwarded {
        from: String,
        to: String,
    },
    UpToDate {
        from: String,
        to: String,
    },
    Refused {
        #[serde(skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        #[serde(serialize_with = "serialize_display")]
        reason: Refusal,
    },
}

enum Refusal {
    Missing,
    Busy(String),
    Dirty,
    Detached,
    NoUpstream,
    FetchFailed(String),
    Diverged,
    MergeFailed(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Missing => f.write_str("missing"),
            Refusal::Busy(session) => write!(f, "busy:{session}"),
            Refusal::Dirty => f.write_str("dirty"),
            Refusal::Detached => f.write_str("detached"),
            Refusal::NoUpstream => f.write_str("no_upstream"),
            Refusal::FetchFailed(why) => write!(f, "fetch_failed: {why}"),
            Refusal::Diverged => f.write_str("diverged"),
            Refusal::MergeFailed(why) => write!(f, "merge_failed: {why}"),
        }
    }
}

fn serialize_display<S: serde::Serializer>(value: &Refusal, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(value)
}

struct Target {
    project: String,
    path: PathBuf,
    branch: String,
    busy: Option<String>,
    skills: bool,
}

pub async fn run(repo: Option<String>, skills: bool, json: bool) -> Result<()> {
    let Ok(stream) = ipc::try_connect(&nebula_core::paths::socket_path()).await else {
        bail!("no nebula daemon is running");
    };
    let mut conn = ipc::handshake(stream).await?;
    let (projects, worktrees, agents, terminals) =
        ipc::subscribe_snapshot_with_terminals(&mut conn).await?;
    let mut targets = Vec::new();
    for project in projects.iter().filter(|p| p.host.is_none()) {
        if let Some(filter) = &repo {
            if !project_matches(project, filter).await {
                continue;
            }
        }
        targets.extend(
            worktrees
                .iter()
                .filter(|w| w.project_id == project.id)
                .map(|w| Target {
                    project: project.name.clone(),
                    path: w.path.clone(),
                    branch: w.branch.clone(),
                    busy: busy_session(w, &agents, &terminals),
                    skills: false,
                }),
        );
    }
    if skills {
        let path = skills_repo();
        match targets.iter_mut().find(|t| t.path == path) {
            Some(target) => target.skills = true,
            None => targets.push(Target {
                project: SKILLS_PROJECT.into(),
                busy: worktrees
                    .iter()
                    .find(|w| w.path == path)
                    .and_then(|w| busy_session(w, &agents, &terminals)),
                path,
                branch: String::new(),
                skills: true,
            }),
        }
    }
    let fetches = Fetches::default();
    let results = stream::iter(targets)
        .map(|target| settle(target, &fetches))
        .buffered(PARALLEL)
        .collect()
        .await;
    let report = Report {
        host: nebula_core::host::hostname(),
        results,
    };
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        for row in &report.results {
            let detail = match &row.outcome {
                Outcome::FastForwarded { from, to } => format!("fast-forwarded {from:.8}..{to:.8}"),
                Outcome::UpToDate { to, .. } => format!("up to date at {to:.8}"),
                Outcome::Refused { reason, .. } => format!("refused: {reason}"),
            };
            println!("{} {} [{}] {detail}", row.project, row.path, row.branch);
        }
    }
    Ok(())
}

fn busy_session(
    worktree: &Worktree,
    agents: &[Agent],
    terminals: &[TerminalTab],
) -> Option<String> {
    let working = |status: Option<AgentStatus>| {
        matches!(
            status,
            Some(AgentStatus::Running | AgentStatus::NeedsFeedback)
        )
    };
    let agent = agents
        .iter()
        .filter(|a| a.worktree_id == worktree.id && !a.archived)
        .find(|a| a.alive || working(Some(a.status)))
        .map(|a| &a.name);
    let tab = || {
        terminals
            .iter()
            .filter(|t| t.worktree_id == worktree.id)
            .find(|t| t.alive || working(t.status))
            .map(|t| &t.name)
    };
    agent.or_else(tab).cloned()
}

async fn project_matches(project: &Project, filter: &str) -> bool {
    if project.name == filter {
        return true;
    }
    git(&project.repo_path, &["remote", "get-url", "origin"])
        .await
        .is_ok_and(|origin| same_remote(&origin, filter))
}

/// Whether two remote URLs name the same repository: scp-style, ssh://,
/// https:// and file:// forms, a user, a port, a trailing slash or `.git`
/// make no difference.
pub fn same_remote(a: &str, b: &str) -> bool {
    remote_key(a) == remote_key(b)
}

fn remote_key(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest.to_string(),
        None => match url.split_once(':') {
            Some((host, path)) if !host.contains('/') => format!("{host}/{path}"),
            _ => url.to_string(),
        },
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest.as_str(), ""));
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    format!("{host}/{path}").to_lowercase()
}

fn skills_repo() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    if let Some(configured) = crate::config::Config::load().skills_repo {
        return match configured.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => PathBuf::from(configured),
        };
    }
    let projects = home.join("Projects").join(SKILLS_PROJECT);
    if projects.is_dir() {
        projects
    } else {
        home.join(SKILLS_PROJECT)
    }
}

async fn settle(target: Target, fetches: &Fetches) -> Row {
    let outcome = fast_forward(&target, fetches).await;
    let (installed, install_failed) = match &outcome {
        Outcome::FastForwarded { .. } if target.skills => install_skills(&target.path).await,
        _ => (Vec::new(), None),
    };
    let branch = git(
        &target.path,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
    )
    .await
    .unwrap_or(target.branch);
    Row {
        project: target.project,
        path: target.path.display().to_string(),
        branch,
        outcome,
        installed,
        install_failed,
    }
}

async fn fast_forward(target: &Target, fetches: &Fetches) -> Outcome {
    let path = target.path.as_path();
    if !path.is_dir() {
        return refused(None, Refusal::Missing);
    }
    let from = git(path, &["rev-parse", "HEAD"]).await.ok();
    if let Some(session) = &target.busy {
        return refused(from, Refusal::Busy(session.clone()));
    }
    match git(path, &["status", "--porcelain", "--untracked-files=no"]).await {
        Ok(changes) if changes.is_empty() => {}
        _ => return refused(from, Refusal::Dirty),
    }
    let Ok(head) = git(path, &["symbolic-ref", "--quiet", "HEAD"]).await else {
        return refused(from, Refusal::Detached);
    };
    if git(path, &["rev-parse", "--abbrev-ref", "@{u}"])
        .await
        .is_err()
    {
        return refused(from, Refusal::NoUpstream);
    }
    if let Err(why) = fetches.fetch(path, &head).await {
        return refused(from, Refusal::FetchFailed(why));
    }
    let (Some(from), Ok(upstream)) = (from, git(path, &["rev-parse", "@{u}"]).await) else {
        return refused(None, Refusal::NoUpstream);
    };
    if from == upstream || is_ancestor(path, &upstream, &from).await {
        return Outcome::UpToDate {
            to: from.clone(),
            from,
        };
    }
    if !is_ancestor(path, &from, &upstream).await {
        return refused(Some(from), Refusal::Diverged);
    }
    if let Err(why) = git(path, &["merge", "--ff-only", "--quiet", "@{u}"]).await {
        return refused(Some(from), Refusal::MergeFailed(why));
    }
    match git(path, &["rev-parse", "HEAD"]).await {
        Ok(to) => Outcome::FastForwarded { from, to },
        Err(why) => refused(Some(from), Refusal::MergeFailed(why)),
    }
}

fn refused(from: Option<String>, reason: Refusal) -> Outcome {
    Outcome::Refused { from, reason }
}

/// Linked worktrees share one repository's remote refs, so each remote of a
/// repository is fetched once: side-by-side fetches fail on the ref locks.
#[derive(Default)]
struct Fetches(Mutex<HashMap<(String, String), Arc<FetchOnce>>>);

type FetchOnce = OnceCell<Result<(), String>>;

impl Fetches {
    async fn fetch(&self, path: &Path, head: &str) -> Result<(), String> {
        let common = git(
            path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .await?;
        let remote = git(
            path,
            &["for-each-ref", "--format=%(upstream:remotename)", head],
        )
        .await?;
        let once = self
            .0
            .lock()
            .unwrap()
            .entry((common, remote.clone()))
            .or_default()
            .clone();
        once.get_or_init(|| fetch(path, &remote)).await.clone()
    }
}

async fn fetch(path: &Path, remote: &str) -> Result<(), String> {
    let mut cmd = git_command(path, &["fetch", "--quiet", remote]);
    cmd.env("GIT_SSH_COMMAND", FETCH_SSH);
    match tokio::time::timeout(FETCH_TIMEOUT, output(cmd)).await {
        Ok(done) => done.map(drop),
        Err(_) => Err(format!("timed out after {}s", FETCH_TIMEOUT.as_secs())),
    }
}

async fn is_ancestor(path: &Path, ancestor: &str, of: &str) -> bool {
    git(path, &["merge-base", "--is-ancestor", ancestor, of])
        .await
        .is_ok()
}

async fn install_skills(path: &Path) -> (Vec<&'static str>, Option<String>) {
    let mut installed = Vec::new();
    for step in SKILLS_INSTALL_STEPS {
        if !path.join(step).is_file() {
            continue;
        }
        let mut cmd = tokio::process::Command::new(path.join(step));
        cmd.current_dir(path);
        if let Err(why) = output(cmd).await {
            return (installed, Some(format!("{step}: {why}")));
        }
        installed.push(step);
    }
    (installed, None)
}

async fn git(path: &Path, args: &[&str]) -> Result<String, String> {
    output(git_command(path, args)).await
}

fn git_command(path: &Path, args: &[&str]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C").arg(path).args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

async fn output(mut cmd: tokio::process::Command) -> Result<String, String> {
    let out = cmd
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("failed")
        .trim()
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::same_remote;

    #[test]
    fn ssh_https_and_scp_forms_of_one_repo_match() {
        let forms = [
            "git@github.com:Perseu/nebula.git",
            "https://github.com/perseu/nebula",
            "ssh://git@github.com:22/perseu/nebula.git",
            "https://token@github.com/perseu/nebula.git/",
        ];
        for a in forms {
            for b in forms {
                assert!(same_remote(a, b), "{a} vs {b}");
            }
        }
        assert!(same_remote("/srv/git/app.git", "file:///srv/git/app"));
    }

    #[test]
    fn other_repos_and_owners_do_not_match() {
        assert!(!same_remote(
            "git@github.com:perseu/nebula.git",
            "git@github.com:perseu/vela.git"
        ));
        assert!(!same_remote(
            "git@github.com:perseu/nebula.git",
            "git@gitlab.com:perseu/nebula.git"
        ));
        assert!(!same_remote(
            "https://github.com/perseu/nebula",
            "https://github.com/other/nebula"
        ));
    }
}
