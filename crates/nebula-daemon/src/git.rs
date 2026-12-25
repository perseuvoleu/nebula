//! Git worktree operations — shelled out to the `git` CLI on purpose:
//! libgit2's worktree support lags git's, these are rare user-initiated ops,
//! and git's stderr is the best error message we could show.

use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const PACKAGE_MANAGER_LOCKFILES: [&str; 4] = [
    "pnpm-lock.yaml",
    "package-lock.json",
    "yarn.lock",
    "bun.lockb",
];

/// Shown when the `git` binary itself is missing. Every other git failure
/// carries git's own stderr; this one git never gets to print, so spelling out
/// the fix is on us — otherwise the user sees "No such file or directory" and
/// blames the directory they just picked. Kept to one line: the TUI shows it
/// in the footer flash, which truncates.
pub const GIT_MISSING: &str =
    "git was not found on your PATH — nebula needs it. Install git (https://git-scm.com/downloads), then restart nebula.";

/// True when `err` came from `git` being absent, so callers can pass the
/// message through instead of layering their own (wrong) explanation on top.
pub fn is_missing(err: &anyhow::Error) -> bool {
    err.chain().any(|c| c.to_string() == GIT_MISSING)
}

/// `git` never even started. NotFound means the binary isn't installed — the
/// one git failure with no stderr to quote, so the explanation has to be ours.
fn spawn_err(e: std::io::Error) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        anyhow!(GIT_MISSING)
    } else {
        anyhow::Error::new(e).context("run git")
    }
}

/// `git -C repo args…` where the repo lives: locally, or over `ssh host`
/// for a remote project (`nebula_core::remote` knows which paths are
/// which). A remote hop that fails to connect surfaces ssh's own stderr,
/// which names the host — the right explanation there.
async fn git(repo: &Path, args: &[&str]) -> Result<String> {
    git_with_input(repo, args, "").await
}

async fn git_with_input(repo: &Path, args: &[&str], input: &str) -> Result<String> {
    let (program, argv) = nebula_core::remote::git_command(repo, args);
    let mut child = Command::new(&program)
        .args(&argv)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if program == "ssh" {
                anyhow::Error::new(e).context("run ssh")
            } else {
                spawn_err(e)
            }
        })?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin.write_all(input.as_bytes()).await?;
    drop(stdin);
    let output = child.wait_with_output().await?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// A plain command on the host owning `repo` (remote projects only).
async fn ssh_run(repo: &Path, words: &[&str]) -> Result<()> {
    let host = nebula_core::remote::host_for(repo)
        .ok_or_else(|| anyhow!("{} is not a remote checkout", repo.display()))?;
    let mut argv: Vec<String> = nebula_core::remote::ssh_batch_opts()
        .iter()
        .map(|s| s.to_string())
        .collect();
    argv.extend([
        "--".to_string(),
        host,
        nebula_core::remote::join_quoted(words.iter().copied()),
    ]);
    let output = Command::new("ssh").args(&argv).output().await?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// `$HOME` on `host`, for expanding a `~/…` spelling in `nebula add
/// host:~/repo` — only the remote shell knows it.
pub async fn remote_home(host: &str) -> Result<PathBuf> {
    let mut argv: Vec<String> = nebula_core::remote::ssh_batch_opts()
        .iter()
        .map(|s| s.to_string())
        .collect();
    argv.extend([
        "--".to_string(),
        host.to_string(),
        "printf %s \"$HOME\"".into(),
    ]);
    let output = Command::new("ssh").args(&argv).output().await?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    let home = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if home.is_empty() {
        bail!("could not resolve $HOME on {host}");
    }
    Ok(PathBuf::from(home))
}

/// `git init` an existing directory.
pub async fn init(path: &Path) -> Result<()> {
    git(path, &["init"]).await?;
    Ok(())
}

/// Verify `path` is inside a git repo and return its toplevel.
pub async fn repo_toplevel(path: &Path) -> Result<PathBuf> {
    let out = git(path, &["rev-parse", "--show-toplevel"]).await?;
    Ok(PathBuf::from(out.trim()))
}

pub async fn current_branch(repo: &Path) -> Result<String> {
    let out = git(repo, &["branch", "--show-current"]).await?;
    let branch = out.trim();
    if branch.is_empty() {
        // Detached HEAD — fall back to the short hash.
        let hash = git(repo, &["rev-parse", "--short", "HEAD"]).await?;
        return Ok(format!("detached@{}", hash.trim()));
    }
    Ok(branch.to_string())
}

/// Whether `branch` already exists as a local branch head.
pub async fn branch_exists(repo: &Path, branch: &str) -> bool {
    let head = format!("refs/heads/{branch}");
    git(repo, &["show-ref", "--verify", "--quiet", &head])
        .await
        .is_ok()
}

/// Bring `branch` here from `origin` as a tracking branch — the
/// checkout-on-another-host case, where the branch was pushed from the
/// laptop but this clone has never fetched it. Fails when origin has no
/// such branch (nothing was pushed yet).
pub async fn fetch_branch(repo: &Path, branch: &str) -> Result<()> {
    git(repo, &["fetch", "--quiet", "origin", branch]).await?;
    let upstream = format!("origin/{branch}");
    git(repo, &["branch", "--track", branch, &upstream]).await?;
    Ok(())
}

/// The base a branch's oldest reflog entry names. Git writes
/// `branch: Created from <base>` at creation; an explicit base records the
/// branch name, while creation from an implicit HEAD records the literal
/// `HEAD` — useless for lineage, so it maps to None, like an expired
/// reflog does.
pub async fn branch_creation_base(repo: &Path, branch: &str) -> Option<String> {
    let out = git(repo, &["reflog", "show", "--format=%gs", branch])
        .await
        .ok()?;
    let base = out
        .lines()
        .last()?
        .strip_prefix("branch: Created from ")?
        .trim();
    (!base.is_empty() && base != "HEAD").then(|| base.to_owned())
}

/// The commit a branch was created at, only when its oldest reflog entry is
/// the implicit-HEAD form (`branch: Created from HEAD`) that names no base.
/// The worktree sync uses it to tie an in-place `checkout -b` back to the
/// branch the checkout sat on: the creation sha matching that branch's tip
/// proves the lineage the reflog didn't record.
pub async fn branch_creation_sha_from_head(repo: &Path, branch: &str) -> Option<String> {
    let out = git(repo, &["reflog", "show", "--format=%H %gs", branch])
        .await
        .ok()?;
    let (sha, subject) = out.lines().last()?.split_once(' ')?;
    (subject.trim() == "branch: Created from HEAD").then(|| sha.to_owned())
}

/// Tip commit of a local branch.
pub async fn branch_tip(repo: &Path, branch: &str) -> Option<String> {
    let head = format!("refs/heads/{branch}");
    git(repo, &["rev-parse", &head])
        .await
        .ok()
        .map(|s| s.trim().to_owned())
}

/// `git checkout <branch>` inside a checkout. `-` (git's "previous
/// branch") works too — the deleting-a-branch-row flow uses it when no
/// recorded base survives.
pub async fn checkout(worktree: &Path, branch: &str) -> Result<()> {
    git(worktree, &["checkout", branch]).await?;
    Ok(())
}

/// Untracked files are left out: a checkout carries them along unless the
/// target tracks the path.
pub async fn uncommitted_count(worktree: &Path) -> Result<usize> {
    Ok(
        git(worktree, &["status", "--porcelain", "--untracked-files=no"])
            .await?
            .lines()
            .count(),
    )
}

/// The untracked path in `worktree` that blocks `git checkout <branch>`,
/// including a file where the target has a directory or the reverse. None
/// when the checkout would proceed; other git failures are errors.
pub async fn untracked_blocking_checkout(worktree: &Path, branch: &str) -> Result<Option<String>> {
    let err = match git(worktree, &["read-tree", "-m", "-u", "-n", "HEAD", branch]).await {
        Ok(_) => return Ok(None),
        Err(err) => err,
    };
    let message = err.to_string();
    match message.split('\'').nth(1) {
        Some(path) if message.to_lowercase().contains("untracked") => Ok(Some(path.to_owned())),
        _ => Err(err),
    }
}

/// `git checkout -f <branch>`: the user force-confirmed the revert, so
/// uncommitted changes that would block the plain checkout are discarded.
pub async fn checkout_forced(worktree: &Path, branch: &str) -> Result<()> {
    git(worktree, &["checkout", "-f", branch]).await?;
    Ok(())
}

/// Delete a local branch: `-d` first, and when git refuses because the tip
/// isn't fully merged, retry with `-D`. The force isn't silent — this only
/// runs for deletes the user confirmed behind a dialog that warns commits
/// may be lost.
pub async fn delete_branch(repo: &Path, branch: &str) -> Result<()> {
    match git(repo, &["branch", "-d", branch]).await {
        Err(e) if e.to_string().contains("not fully merged") => {
            git(repo, &["branch", "-D", branch]).await?;
            Ok(())
        }
        Err(e) => Err(e),
        Ok(_) => Ok(()),
    }
}

#[derive(Debug, Clone)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub branch: String,
    /// Git lists a detached all-zero HEAD for a checkout whose admin dir lost
    /// its HEAD file, as it does mid-`git worktree prune`; `branch` means
    /// nothing then. An unborn branch also has a zero HEAD but keeps its
    /// `branch` line, so it is not settling.
    pub settling: bool,
    pub locked: bool,
}

/// Parse `git worktree list --porcelain`. The first entry is the main
/// checkout.
pub async fn list_worktrees(repo: &Path) -> Result<Vec<WorktreeEntry>> {
    let out = git(repo, &["worktree", "list", "--porcelain"]).await?;
    let mut entries = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut branch: Option<String> = None;
    let mut head: Option<String> = None;
    let mut locked = false;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            if let Some(done_path) = path.take() {
                entries.push(WorktreeEntry {
                    path: done_path,
                    settling: branch.is_none() && is_null_oid(head.as_deref()),
                    branch: branch
                        .take()
                        .unwrap_or_else(|| detached_label(head.as_deref())),
                    locked,
                });
            }
            head = None;
            locked = false;
            path = Some(PathBuf::from(p));
        } else if let Some(sha) = line.strip_prefix("HEAD ") {
            head = Some(sha.to_string());
        } else if let Some(b) = line.strip_prefix("branch ") {
            branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        } else if line == "locked" || line.starts_with("locked ") {
            locked = true;
        }
    }
    if let Some(done_path) = path {
        entries.push(WorktreeEntry {
            path: done_path,
            settling: branch.is_none() && is_null_oid(head.as_deref()),
            branch: branch.unwrap_or_else(|| detached_label(head.as_deref())),
            locked,
        });
    }
    Ok(entries)
}

fn is_null_oid(head: Option<&str>) -> bool {
    head.is_some_and(|sha| sha.bytes().all(|b| b == b'0'))
}

/// Display name for a checkout with no branch (detached HEAD).
fn detached_label(head: Option<&str>) -> String {
    match head {
        Some(sha) => format!("detached @ {}", &sha[..sha.len().min(7)]),
        None => "(detached)".into(),
    }
}

/// Directory a new worktree for `branch` should live in — the shared
/// naming rule lives in `nebula_core::paths` so the TUI can apply it too.
pub fn worktree_dir(repo: &Path, branch: &str) -> PathBuf {
    nebula_core::paths::worktree_dir(repo, branch)
}

/// `git worktree add <path> -b <branch> [base]`. Falls back to checking out an
/// existing branch when `-b` fails because it already exists.
pub async fn add_worktree(repo: &Path, branch: &str, base: Option<&str>) -> Result<PathBuf> {
    add_worktree_inner(repo, branch, base, false).await
}

/// Add a linked checkout of an existing branch, without ever minting a branch.
pub async fn add_existing_worktree(repo: &Path, branch: &str) -> Result<PathBuf> {
    add_worktree_inner(repo, branch, None, true).await
}

async fn add_worktree_inner(
    repo: &Path,
    branch: &str,
    base: Option<&str>,
    existing: bool,
) -> Result<PathBuf> {
    let path = worktree_dir(repo, branch);
    let remote = nebula_core::remote::is_remote(repo);
    if !remote && path.exists() {
        bail!("worktree path already exists: {}", path.display());
    }
    if let Some(parent) = path.parent() {
        if remote {
            // The parent dir is on the far side; `git worktree add` creates
            // the leaf but not missing ancestors, so make them there.
            let parent = parent.to_string_lossy().into_owned();
            ssh_run(repo, &["mkdir", "-p", &parent]).await?;
        } else {
            std::fs::create_dir_all(parent)?;
        }
    }
    let path_str = path.to_string_lossy().into_owned();
    if existing {
        git(repo, &["worktree", "add", "--", &path_str, branch]).await?;
        return Ok(path);
    }
    let mut args = vec!["worktree", "add", &path_str, "-b", branch];
    if let Some(base) = base {
        args.push(base);
    }
    match git(repo, &args).await {
        Ok(_) => Ok(path),
        Err(e) if e.to_string().contains("already exists") => {
            // Branch exists: check it out instead of creating.
            git(repo, &["worktree", "add", &path_str, branch]).await?;
            Ok(path)
        }
        Err(e) => Err(e),
    }
}

/// The git-ignored env files of `repo` (local or remote), repo-relative.
pub async fn env_files(repo: &Path) -> Result<Vec<PathBuf>> {
    use nebula_core::envfiles::{env_paths_from_listing, unwalked_dirs, LIST_IGNORED};
    let list = |args: Vec<String>| async move {
        let mut argv = vec!["--literal-pathspecs"];
        argv.extend(LIST_IGNORED);
        argv.extend(args.iter().map(String::as_str));
        git(repo, &argv).await
    };
    let mut listing = list(vec!["--directory".into()]).await?;
    let dirs = unwalked_dirs(listing.as_bytes());
    if !dirs.is_empty() {
        let args = std::iter::once("--".into()).chain(dirs).collect();
        listing.push_str(&list(args).await?);
    }
    Ok(env_paths_from_listing(listing.as_bytes()))
}

/// Copy the primary checkout's env files into a fresh worktree, same
/// relative paths — a worktree is a bare clone of the tree, and `.env`
/// is exactly what git leaves out. Works where the checkout lives: a
/// remote primary seeds its remote worktree over one ssh hop. Returns
/// what was copied.
pub async fn seed_env_files(primary: &Path, worktree: &Path) -> Result<Vec<PathBuf>> {
    let files = env_files(primary).await?;
    if files.is_empty() {
        return Ok(files);
    }
    if nebula_core::remote::is_remote(primary) {
        let src = primary.to_string_lossy();
        let dst = worktree.to_string_lossy();
        let script = format!(
            "cd {} && tar -cf - {} | tar -C {} -xf -",
            nebula_core::remote::ssh_quote(&src),
            nebula_core::remote::join_quoted(files.iter().map(|f| f.to_str().unwrap_or(""))),
            nebula_core::remote::ssh_quote(&dst),
        );
        ssh_run(primary, &["sh", "-c", &script]).await?;
    } else {
        for rel in &files {
            let to = worktree.join(rel);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(primary.join(rel), &to)?;
        }
    }
    Ok(files)
}

/// Best-effort clone of a primary checkout's top-level `node_modules` into a
/// new worktree when their first package-manager lockfile matches exactly.
/// The blocking filesystem work runs detached so worktree creation can reply
/// immediately; failures are logged and any partial destination is removed.
pub fn seed_node_modules_in_background(primary: &Path, worktree: &Path) {
    let primary = primary.to_path_buf();
    let worktree = worktree.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut lockfile = None;
        for name in PACKAGE_MANAGER_LOCKFILES {
            let path = primary.join(name);
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    lockfile = Some(name);
                    break;
                }
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        path = %path.display(),
                        "node_modules seed skipped: lockfile lookup failed"
                    );
                    return;
                }
            }
        }
        let Some(lockfile) = lockfile else {
            return;
        };
        let primary_lockfile = primary.join(lockfile);
        let worktree_lockfile = worktree.join(lockfile);
        let primary_bytes = match std::fs::read(&primary_lockfile) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    path = %primary_lockfile.display(),
                    "node_modules seed skipped: lockfile read failed"
                );
                return;
            }
        };
        let worktree_bytes = match std::fs::read(&worktree_lockfile) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    path = %worktree_lockfile.display(),
                    "node_modules seed skipped: lockfile read failed"
                );
                return;
            }
        };
        if primary_bytes != worktree_bytes {
            return;
        }

        let source = primary.join("node_modules");
        let destination = worktree.join("node_modules");
        match std::fs::metadata(&source) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    path = %source.display(),
                    "node_modules seed skipped: source lookup failed"
                );
                return;
            }
        }
        match destination.try_exists() {
            Ok(false) => {}
            Ok(true) => return,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    path = %destination.display(),
                    "node_modules seed skipped: destination lookup failed"
                );
                return;
            }
        }

        let output = std::process::Command::new("cp")
            .arg("-Rc")
            .arg(&source)
            .arg(&destination)
            .output();
        match output {
            Ok(output) if output.status.success() => tracing::info!(
                source = %source.display(),
                destination = %destination.display(),
                "seeded worktree node_modules"
            ),
            Ok(output) => {
                let cleanup_error = cleanup_partial_node_modules(&destination);
                tracing::warn!(
                    status = %output.status,
                    stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                    source = %source.display(),
                    destination = %destination.display(),
                    cleanup_error,
                    "node_modules seed skipped: copy-on-write clone failed"
                );
            }
            Err(error) => {
                let cleanup_error = cleanup_partial_node_modules(&destination);
                tracing::warn!(
                    error = %error,
                    source = %source.display(),
                    destination = %destination.display(),
                    cleanup_error,
                    "node_modules seed skipped: could not run cp"
                );
            }
        }
    });
}

fn cleanup_partial_node_modules(path: &Path) -> Option<String> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some(error.to_string()),
    }
}

/// One safe-removal criterion's outcome: what passed, or why it refuses.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Pass(String),
    Refuse(String),
}

/// How many paths or commits a refusal names before it summarizes the rest.
const LISTED: usize = 10;

fn listed(items: &[String]) -> String {
    let mut out = items
        .iter()
        .take(LISTED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > LISTED {
        out.push_str(&format!(" … and {} more", items.len() - LISTED));
    }
    out
}

/// Ignored paths wt-bootstrap.sh and nebula's own seeding recreate on
/// demand: installed dependencies and build output.
const REPRODUCIBLE_DIRS: &[&str] = &[
    "node_modules",
    "dist",
    "build",
    "out",
    "generated",
    ".svelte-kit",
    ".next",
    ".turbo",
    "target",
    "__pycache__",
];
const REPRODUCIBLE_SUFFIXES: &[&str] = &[".d.ts", ".tsbuildinfo", ".pyc"];

/// Agent and test-run leftovers a checkout drops without asking: e2e and
/// verify runs, and Claude's local permission grants.
fn disposable(rel: &Path) -> bool {
    rel.starts_with(".e2e")
        || rel.starts_with(".verify")
        || rel.ends_with(".claude/settings.local.json")
}

const SCRATCH: &str = ".scratch";

/// Where the walk for ignored user data stops counting.
const WALKED: usize = 200;

/// Collect ignored `rel` (under `root`) that is user data. Symlinks only
/// point elsewhere, and an env file identical to the primary's is a copy.
fn ignored_user_data(primary: &Path, root: &Path, rel: &Path, found: &mut Vec<String>) {
    if found.len() >= WALKED {
        return;
    }
    let full = root.join(rel);
    let Ok(meta) = std::fs::symlink_metadata(&full) else {
        return;
    };
    let name = rel
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if meta.file_type().is_symlink() || disposable(rel) || rel.starts_with(SCRATCH) {
        return;
    }
    if meta.is_dir() {
        if REPRODUCIBLE_DIRS.contains(&name.as_str()) {
            return;
        }
        match std::fs::read_dir(&full) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    ignored_user_data(primary, root, &rel.join(entry.file_name()), found);
                }
            }
            Err(_) => found.push(rel.display().to_string()),
        }
        return;
    }
    if REPRODUCIBLE_SUFFIXES.iter().any(|s| name.ends_with(s)) {
        return;
    }
    let env_copy = (name == ".env" || name.starts_with(".env."))
        && matches!((std::fs::read(primary.join(rel)), std::fs::read(&full)), (Ok(a), Ok(b)) if a == b);
    if !env_copy {
        found.push(rel.display().to_string());
    }
}

/// Untracked and modified files refuse, except disposable leftovers and
/// `.scratch/`, which `keep_scratch` copies into the primary before removal;
/// ignored ones only when they are user data (a remote checkout can't be
/// inspected, so all of them, `.scratch/` included).
pub async fn removal_files(primary: &Path, path: &Path) -> Result<Verdict> {
    let remote = nebula_core::remote::is_remote(path);
    let mut scratch = false;
    let status = git(
        path,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
    )
    .await?;
    let mut fields = status.split('\0').filter(|f| !f.is_empty());
    let mut dirty = Vec::new();
    while let Some(entry) = fields.next() {
        if entry.starts_with('R') || entry.starts_with('C') {
            fields.next();
        }
        let rel = entry.get(3..).unwrap_or(entry);
        let untracked = entry.starts_with("??");
        if untracked && !remote && Path::new(rel).starts_with(SCRATCH) {
            scratch = true;
            continue;
        }
        if untracked && disposable(Path::new(rel)) {
            continue;
        }
        dirty.push(rel.to_string());
    }
    let ignored = git(
        path,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )
    .await?;
    let ignored: Vec<&str> = ignored
        .split('\0')
        .map(|p| p.trim_end_matches('/'))
        .filter(|p| !p.is_empty())
        .collect();
    let mut user_data = Vec::new();
    for rel in &ignored {
        if remote {
            user_data.push(rel.to_string());
        } else {
            scratch |= Path::new(rel).starts_with(SCRATCH);
            ignored_user_data(primary, path, Path::new(rel), &mut user_data);
        }
    }
    if !dirty.is_empty() || !user_data.is_empty() {
        let mut parts = Vec::new();
        if !dirty.is_empty() {
            parts.push(format!("untracked/modified: {}", listed(&dirty)));
        }
        if !user_data.is_empty() {
            let more = if user_data.len() >= WALKED {
                " (stopped counting)"
            } else {
                ""
            };
            parts.push(format!("ignored user data: {}{more}", listed(&user_data)));
        }
        return Ok(Verdict::Refuse(format!(
            "Dirty checkout ({}); preserve or remove those files manually first",
            parts.join("; ")
        )));
    }
    let mut detail = if ignored.is_empty() {
        "clean".to_owned()
    } else {
        format!(
            "clean; ignored paths are links, copies, setup output or agent leftovers: {}",
            listed(&ignored.iter().map(|p| p.to_string()).collect::<Vec<_>>())
        )
    };
    if scratch {
        detail.push_str(&format!(
            "; .scratch/ is copied into {} before removal",
            primary.join(SCRATCH).display()
        ));
    }
    Ok(Verdict::Pass(detail))
}

/// Copy the checkout's `.scratch/` into the primary's (symlinks skipped, a
/// newer primary file kept), then delete the untracked leftovers
/// `removal_files` let pass, so `git worktree remove` finds the checkout
/// clean. Returns how many files were copied.
pub async fn keep_scratch(primary: &Path, path: &Path) -> Result<usize> {
    if nebula_core::remote::is_remote(path) {
        return Ok(0);
    }
    let copied = copy_newer(&path.join(SCRATCH), &primary.join(SCRATCH))
        .with_context(|| format!("copying .scratch/ into {}", primary.display()))?;
    let status = git(
        path,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
    )
    .await?;
    for rel in status.split('\0').filter_map(|e| e.strip_prefix("?? ")) {
        let rel = Path::new(rel);
        if rel.starts_with(SCRATCH) || disposable(rel) {
            std::fs::remove_file(path.join(rel))
                .with_context(|| format!("removing {}", rel.display()))?;
        }
    }
    Ok(copied)
}

fn copy_newer(from: &Path, to: &Path) -> std::io::Result<usize> {
    let Ok(entries) = std::fs::read_dir(from) else {
        return Ok(0);
    };
    let mut copied = 0;
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if kind.is_dir() {
            copied += copy_newer(&src, &dst)?;
        } else if kind.is_file() {
            let modified = entry.metadata()?.modified()?;
            if std::fs::metadata(&dst)
                .and_then(|m| m.modified())
                .is_ok_and(|t| t >= modified)
            {
                continue;
            }
            std::fs::create_dir_all(to)?;
            std::fs::copy(&src, &dst)?;
            std::fs::File::options()
                .write(true)
                .open(&dst)?
                .set_modified(modified)?;
            copied += 1;
        }
    }
    Ok(copied)
}

/// The ref a branch is checked against, and where that choice came from.
#[derive(Debug, Clone)]
pub struct Baseline {
    pub refname: String,
    pub source: String,
}

impl Baseline {
    pub fn short(&self) -> &str {
        short_ref(&self.refname)
    }
}

fn short_ref(refname: &str) -> &str {
    refname
        .strip_prefix("refs/heads/")
        .or_else(|| refname.strip_prefix("refs/remotes/"))
        .unwrap_or(refname)
}

async fn ref_exists(repo: &Path, refname: &str) -> bool {
    git(repo, &["show-ref", "--verify", "--quiet", refname])
        .await
        .is_ok()
}

async fn is_ancestor(repo: &Path, older: &str, newer: &str) -> bool {
    git(repo, &["merge-base", "--is-ancestor", older, newer])
        .await
        .is_ok()
}

/// A branch name as its freshest ref: a local branch yields to its upstream
/// unless the local one is ahead; a remote-tracking name stands as is.
async fn branch_ref(repo: &Path, name: &str) -> Option<String> {
    let local = format!("refs/heads/{name}");
    if ref_exists(repo, &local).await {
        let upstream = git(
            repo,
            &[
                "rev-parse",
                "--symbolic-full-name",
                &format!("{name}@{{upstream}}"),
            ],
        )
        .await
        .ok();
        return Some(
            match upstream
                .map(|u| u.trim().to_string())
                .filter(|u| u.starts_with("refs/remotes/"))
            {
                Some(upstream)
                    if !is_ancestor(repo, &upstream, &local).await
                        || is_ancestor(repo, &local, &upstream).await =>
                {
                    upstream
                }
                _ => local,
            },
        );
    }
    let remote = format!("refs/remotes/{name}");
    ref_exists(repo, &remote).await.then_some(remote)
}

/// The merge baseline: the base the checkout was created from, else the
/// project's `nebula.base` git config, else a remote's default branch
/// (`upstream` before `origin`), else local main/master. Never fetches.
pub async fn merge_baseline(repo: &Path, created_from: Option<&str>) -> Option<Baseline> {
    if let Some(from) = created_from {
        if let Some(refname) = branch_ref(repo, from).await {
            return Some(Baseline {
                refname,
                source: format!("created_from `{from}`"),
            });
        }
    }
    if let Ok(configured) = git(repo, &["config", "--get", "nebula.base"]).await {
        let configured = configured.trim();
        if let Some(refname) = branch_ref(repo, configured).await {
            return Some(Baseline {
                refname,
                source: format!("git config nebula.base `{configured}`"),
            });
        }
    }
    let heads = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(symref)",
            "refs/remotes/*/HEAD",
        ],
    )
    .await
    .unwrap_or_default();
    let mut defaults: Vec<(&str, &str)> = heads
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(_, target)| !target.is_empty())
        .collect();
    defaults.sort_by_key(|(head, _)| match *head {
        "refs/remotes/upstream/HEAD" => 0,
        "refs/remotes/origin/HEAD" => 1,
        _ => 2,
    });
    for (head, target) in defaults {
        if ref_exists(repo, target).await {
            return Some(Baseline {
                refname: target.to_string(),
                source: format!("remote default {}", short_ref(head)),
            });
        }
    }
    for name in ["main", "master"] {
        let local = format!("refs/heads/{name}");
        if ref_exists(repo, &local).await {
            return Some(Baseline {
                refname: local,
                source: format!("local {name}"),
            });
        }
    }
    None
}

/// What removing a checkout does to its branch: delete it at the tip
/// that was checked while the ref keeping it is still where it was
/// checked, or keep it and say why.
enum BranchFate {
    Delete {
        tip: String,
        keeper: String,
        keeper_at: String,
        why: String,
    },
    Keep(String),
}

/// The ref that keeps a deleted branch's commits: a local branch, or a
/// remote's default branch inside that remote. Any other remote-tracking
/// ref can vanish on a prune.
async fn keeping_ref(repo: &Path, base: &Baseline) -> Option<String> {
    let resolved = git(repo, &["rev-parse", "--symbolic-full-name", &base.refname])
        .await
        .ok()?
        .trim()
        .to_string();
    if resolved.starts_with("refs/heads/") {
        return Some(resolved);
    }
    let defaults = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(symref)",
            "refs/remotes/*/HEAD",
        ],
    )
    .await
    .unwrap_or_default();
    defaults
        .lines()
        .filter_map(|l| l.split_once(' '))
        .any(|(head, target)| {
            target == resolved
                && head
                    .strip_suffix("HEAD")
                    .is_some_and(|remote| target.starts_with(remote))
        })
        .then_some(resolved)
}

/// A removed checkout's branch goes only when its tip is an ancestor of a
/// ref that is not the branch itself (`keeping_ref`), so no commit becomes
/// unreachable; a squash or patch-id merge keeps it. Main/master, a
/// symbolic ref, the base itself and a branch still checked out somewhere
/// other than `leaving` stay too, and so does any of them, or the keeper,
/// named by an alias: a spelling that resolves but that git does not list,
/// as a case-folding filesystem allows.
async fn branch_fate(
    repo: &Path,
    branch: &str,
    created_from: Option<&str>,
    leaving: &Path,
) -> BranchFate {
    if matches!(branch, "main" | "master") {
        return BranchFate::Keep(format!("{branch} is protected"));
    }
    let listed = match git(
        repo,
        &["for-each-ref", "--format=%(refname)", "refs/heads/"],
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return BranchFate::Keep(format!("could not list branches: {e}")),
    };
    let is_alias = |name: String| {
        let listed = &listed;
        async move {
            let local = format!("refs/heads/{name}");
            !listed.lines().any(|r| r == local)
                && git(repo, &["rev-parse", "--verify", "-q", &local])
                    .await
                    .is_ok()
        }
    };
    if is_alias(branch.to_string()).await {
        return BranchFate::Keep(format!("{branch} is an alias of another branch"));
    }
    let local = format!("refs/heads/{branch}");
    if git(repo, &["symbolic-ref", "-q", &local]).await.is_ok() {
        return BranchFate::Keep(format!("{branch} is a symbolic ref"));
    }
    let configured = git(repo, &["config", "--get", "nebula.base"]).await.ok();
    if [created_from, configured.as_deref().map(str::trim)]
        .into_iter()
        .flatten()
        .any(|name| name == branch)
    {
        return BranchFate::Keep(format!("{branch} is the base"));
    }
    let Some(base) = merge_baseline(repo, created_from).await else {
        return BranchFate::Keep("no merge baseline".into());
    };
    let Some(target) = keeping_ref(repo, &base).await else {
        return BranchFate::Keep(format!(
            "{} is not a local branch or a remote default branch",
            base.short()
        ));
    };
    if let Some(name) = target.strip_prefix("refs/heads/") {
        if is_alias(name.to_string()).await {
            return BranchFate::Keep(format!(
                "the base {} is an alias of another branch",
                base.short()
            ));
        }
    }
    let is_branch = target.strip_prefix("refs/heads/") == Some(branch)
        || target
            .strip_prefix("refs/remotes/")
            .and_then(|r| r.split_once('/'))
            .is_some_and(|(_, name)| name == branch);
    if is_branch {
        return BranchFate::Keep(format!("the base {} is {branch} itself", base.short()));
    }
    let entries = match list_worktrees(repo).await {
        Ok(entries) => entries,
        Err(e) => return BranchFate::Keep(format!("could not list checkouts: {e}")),
    };
    for other in entries.iter().filter(|w| w.path != leaving) {
        if other.branch == branch {
            return BranchFate::Keep(format!("still checked out at {}", other.path.display()));
        }
        if is_alias(other.branch.clone()).await {
            return BranchFate::Keep(format!(
                "{}, an alias of another branch, is checked out at {}",
                other.branch,
                other.path.display()
            ));
        }
    }
    let read = |name: String| async move {
        git(repo, &["rev-parse", "--verify", &name])
            .await
            .map(|oid| oid.trim().to_string())
    };
    let tip = match read(format!("{local}^{{commit}}")).await {
        Ok(tip) => tip,
        Err(e) => return BranchFate::Keep(format!("could not read its tip: {e}")),
    };
    let keeper_at = match read(target.clone()).await {
        Ok(oid) => oid,
        Err(e) => return BranchFate::Keep(format!("could not read {target}: {e}")),
    };
    let short = short_ref(&target).to_string();
    if is_ancestor(repo, &tip, &keeper_at).await {
        BranchFate::Delete {
            tip,
            keeper: target,
            keeper_at,
            why: format!("ancestor of {short}"),
        }
    } else {
        BranchFate::Keep(format!(
            "not an ancestor of {short}; a squash or patch-id merge leaves commits only {branch} reaches"
        ))
    }
}

impl BranchFate {
    /// The report's `branch:` text; with `delete`, a branch to delete goes,
    /// and only while its tip and the ref keeping it are the ones that were
    /// checked. Its `branch.<name>.*` config goes with it.
    async fn settle(self, repo: &Path, branch: &str, delete: bool) -> String {
        match (self, delete) {
            (BranchFate::Keep(why), _) => format!("kept — {why}"),
            (BranchFate::Delete { why, .. }, false) => format!("would be deleted — {why}"),
            (
                BranchFate::Delete {
                    tip,
                    keeper,
                    keeper_at,
                    why,
                },
                true,
            ) => {
                let script =
                    format!("verify {keeper} {keeper_at}\ndelete refs/heads/{branch} {tip}\n");
                match git_with_input(repo, &["update-ref", "--no-deref", "--stdin"], &script).await
                {
                    Ok(_) => {
                        let section = format!("branch.{branch}");
                        let _ = git(repo, &["config", "--remove-section", &section]).await;
                        format!("deleted — {why}")
                    }
                    Err(e) => format!("kept — deleting it failed: {e}"),
                }
            }
        }
    }
}

/// What removing the checkout at `leaving` does to `branch`, applied when
/// `delete` and described either way.
pub async fn settle_branch(
    repo: &Path,
    branch: &str,
    created_from: Option<&str>,
    leaving: &Path,
    delete: bool,
) -> String {
    branch_fate(repo, branch, created_from, leaving)
        .await
        .settle(repo, branch, delete)
        .await
}

/// Whether merging HEAD into `base` leaves `base`'s tree unchanged — a squash
/// merge. `merge-tree --write-tree` needs git 2.38; older git falls back to
/// the trivial three-way form, whose output is empty exactly then.
async fn merge_keeps_tree(path: &Path, base: &str) -> bool {
    let Ok(base_tree) = git(path, &["rev-parse", &format!("{base}^{{tree}}")]).await else {
        return false;
    };
    let (program, argv) =
        nebula_core::remote::git_command(path, &["merge-tree", "--write-tree", base, "HEAD"]);
    let Ok(out) = Command::new(&program).args(&argv).output().await else {
        return false;
    };
    match out.status.code() {
        Some(0) => String::from_utf8_lossy(&out.stdout).lines().next() == Some(base_tree.trim()),
        Some(1) => false,
        _ => {
            let Ok(merge_base) = git(path, &["merge-base", base, "HEAD"]).await else {
                return false;
            };
            git(path, &["merge-tree", merge_base.trim(), base, "HEAD"])
                .await
                .is_ok_and(|o| o.trim().is_empty())
        }
    }
}

/// HEAD is merged into `base` when it is an ancestor, when every commit of
/// `base..HEAD` is already applied by patch-id (rebase merge), or when
/// merging it changes nothing (squash merge).
pub async fn merged_into(path: &Path, base: &str) -> Result<Verdict> {
    let short = short_ref(base);
    if is_ancestor(path, "HEAD", base).await {
        return Ok(Verdict::Pass(format!(
            "ancestor: HEAD is contained in {short}"
        )));
    }
    let cherry = git(path, &["cherry", "-v", base, "HEAD"]).await?;
    let missing: Vec<String> = cherry
        .lines()
        .filter_map(|l| l.strip_prefix("+ "))
        .map(|l| match l.split_once(' ') {
            Some((sha, subject)) => format!("{} {subject}", &sha[..sha.len().min(9)]),
            None => l.to_string(),
        })
        .collect();
    if missing.is_empty() {
        return Ok(Verdict::Pass(format!(
            "patch-id: every commit of {short}..HEAD is already applied to {short}"
        )));
    }
    if merge_keeps_tree(path, base).await {
        return Ok(Verdict::Pass(format!(
            "tree: merging HEAD into {short} leaves its tree unchanged"
        )));
    }
    Ok(Verdict::Refuse(format!(
        "Unmerged commits: {} of {short}..HEAD not found in {short}: {}",
        missing.len(),
        listed(&missing)
    )))
}

/// Remove a registered linked checkout. Never the primary, never with
/// `--force`, and a locked checkout stays.
pub async fn safe_remove_worktree(repo: &Path, path: &Path, delete: bool) -> Result<()> {
    let entries = list_worktrees(repo).await?;
    if !entries.iter().any(|w| w.path == path) || entries.first().is_some_and(|w| w.path == path) {
        bail!("Primary or unregistered checkout is protected");
    }
    if entries.iter().any(|w| w.path == path && w.locked) {
        bail!("Checkout is locked; `git worktree unlock` it first");
    }
    if delete {
        // Do not use legacy remove_worktree: it silently unlocks/retries and prunes unrelated metadata.
        git(repo, &["worktree", "remove", "--", &path.to_string_lossy()]).await?;
    }
    Ok(())
}

pub async fn remove_worktree(repo: &Path, worktree_path: &Path, force: bool) -> Result<()> {
    // Checkout already gone (manual rm -rf): `git worktree remove` would fail,
    // but the user's intent is already satisfied — just drop git's stale
    // bookkeeping so the entry leaves `git worktree list`. (A remote
    // checkout can't be stat'ed from here; git's own "does not exist"
    // below covers it.)
    if !nebula_core::remote::is_remote(repo) && !worktree_path.exists() {
        let _ = git(repo, &["worktree", "prune"]).await;
        return Ok(());
    }
    let path_str = worktree_path.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path_str);
    match git(repo, &args).await {
        Ok(_) => Ok(()),
        // Directory exists but git no longer tracks it as a worktree (already
        // pruned, or its .git link was destroyed). Nothing for git to remove;
        // prune any leftover metadata and let the caller drop its row. The
        // directory itself is left alone — deleting an untracked dir is not
        // ours to do.
        Err(e)
            if e.to_string().contains("is not a working tree")
                || e.to_string().contains("does not exist") =>
        {
            let _ = git(repo, &["worktree", "prune"]).await;
            Ok(())
        }
        // Locked by a session that ran `git worktree lock` (Claude Code locks
        // its worktree and a killed session never unlocks). The caller has
        // already killed this worktree's sessions, so the lock is stale —
        // unlock and retry rather than surfacing git's refusal.
        Err(e) if e.to_string().contains("locked working tree") => {
            git(repo, &["worktree", "unlock", &path_str]).await?;
            git(repo, &args).await?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn init_repo(dir: &Path) {
        git(dir, &["init", "-b", "main"]).await.unwrap();
        git(dir, &["config", "user.email", "t@t"]).await.unwrap();
        git(dir, &["config", "user.name", "t"]).await.unwrap();
        git(dir, &["commit", "--allow-empty", "-m", "init"])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn settle_branch_keeps_a_branch_with_no_merge_baseline() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        init_repo(repo).await;
        git(repo, &["branch", "-m", "main", "trunk"]).await.unwrap();
        git(repo, &["branch", "feat"]).await.unwrap();

        let outcome = settle_branch(repo, "feat", None, &repo.join("gone"), true).await;

        assert_eq!(outcome, "kept — no merge baseline");
        assert!(ref_exists(repo, "refs/heads/feat").await);
    }

    #[tokio::test]
    async fn settle_branch_keeps_master() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        init_repo(repo).await;
        git(repo, &["branch", "master"]).await.unwrap();

        let outcome = settle_branch(repo, "master", Some("main"), &repo.join("gone"), true).await;

        assert_eq!(outcome, "kept — master is protected");
        assert!(ref_exists(repo, "refs/heads/master").await);
    }

    #[tokio::test]
    async fn list_worktrees_strips_one_refs_heads_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let nested = tmp.path().join("nested");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "refs/heads/target",
                nested.to_str().unwrap(),
            ],
        )
        .await
        .unwrap();

        let entries = list_worktrees(&repo).await.unwrap();

        let branch = entries.iter().find(|e| e.path.ends_with("nested"));
        assert_eq!(branch.map(|e| e.branch.as_str()), Some("refs/heads/target"));
    }

    #[tokio::test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "needs a filesystem that folds case"
    )]
    async fn settle_branch_keeps_main_named_in_another_case() {
        let tmp = tempfile::tempdir().unwrap();
        assert_folds_unicode_case(tmp.path());
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        git(&repo, &["checkout", "-q", "-b", "develop"])
            .await
            .unwrap();
        git(&repo, &["commit", "--allow-empty", "-m", "ahead"])
            .await
            .unwrap();

        let outcome = settle_branch(&repo, "Main", Some("develop"), &repo.join("gone"), true).await;

        assert_eq!(outcome, "kept — Main is an alias of another branch");
        assert!(ref_exists(&repo, "refs/heads/main").await);
    }

    #[tokio::test]
    async fn settle_branch_keeps_a_branch_whose_tip_moved_after_the_check() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        init_repo(repo).await;
        git(repo, &["branch", "feat"]).await.unwrap();
        let fate = branch_fate(repo, "feat", Some("main"), &repo.join("gone")).await;
        let moved = git(
            repo,
            &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "moved"],
        )
        .await
        .unwrap();
        git(repo, &["update-ref", "refs/heads/feat", moved.trim()])
            .await
            .unwrap();

        let outcome = fate.settle(repo, "feat", true).await;

        assert!(
            outcome.starts_with("kept — deleting it failed"),
            "{outcome}"
        );
        let tip = git(repo, &["rev-parse", "refs/heads/feat"]).await.unwrap();
        assert_eq!(tip.trim(), moved.trim(), "the moved tip survives");
    }

    #[tokio::test]
    async fn settle_branch_keeps_a_branch_whose_base_moved_after_the_check() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        init_repo(repo).await;
        git(repo, &["commit", "--allow-empty", "-m", "feat work"])
            .await
            .unwrap();
        git(repo, &["branch", "feat"]).await.unwrap();
        let fate = branch_fate(repo, "feat", Some("main"), &repo.join("gone")).await;
        git(repo, &["update-ref", "refs/heads/main", "HEAD~1"])
            .await
            .unwrap();

        let outcome = fate.settle(repo, "feat", true).await;

        assert!(
            outcome.starts_with("kept — deleting it failed"),
            "{outcome}"
        );
        assert!(ref_exists(repo, "refs/heads/feat").await);
    }

    fn assert_folds_unicode_case(dir: &Path) {
        std::fs::write(dir.join("fold-ä"), "").unwrap();
        assert!(
            dir.join("FOLD-Ä").exists(),
            "this filesystem does not fold Unicode case, so names in another case cannot alias"
        );
    }

    async fn unicode_case_repo(tmp: &Path) -> PathBuf {
        assert_folds_unicode_case(tmp);
        let repo = tmp.join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        git(&repo, &["commit", "--allow-empty", "-m", "only on fix-ä"])
            .await
            .unwrap();
        git(&repo, &["branch", "fix-ä"]).await.unwrap();
        git(&repo, &["reset", "-q", "--hard", "HEAD~1"])
            .await
            .unwrap();
        repo
    }

    #[tokio::test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "needs a filesystem that folds case"
    )]
    async fn settle_branch_keeps_a_branch_its_base_names_in_another_unicode_case() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = unicode_case_repo(tmp.path()).await;
        git(&repo, &["branch", "-m", "main", "trunk"])
            .await
            .unwrap();
        git(&repo, &["config", "nebula.base", "FIX-Ä"])
            .await
            .unwrap();

        let outcome = settle_branch(&repo, "fix-ä", None, &repo.join("gone"), true).await;

        assert_eq!(
            outcome,
            "kept — the base FIX-Ä is an alias of another branch"
        );
        assert!(ref_exists(&repo, "refs/heads/fix-ä").await);
    }

    #[tokio::test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "needs a filesystem that folds case"
    )]
    async fn settle_branch_keeps_a_branch_checked_out_under_another_unicode_case() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = unicode_case_repo(tmp.path()).await;
        git(&repo, &["merge", "-q", "--ff-only", "fix-ä"])
            .await
            .unwrap();
        let other = tmp.path().join("other");
        git(
            &repo,
            &["worktree", "add", "-q", other.to_str().unwrap(), "FIX-Ä"],
        )
        .await
        .unwrap();

        let outcome = settle_branch(&repo, "fix-ä", Some("main"), &repo.join("gone"), true).await;

        assert!(
            outcome.starts_with("kept — FIX-Ä, an alias of another branch, is checked out at"),
            "{outcome}"
        );
        assert!(ref_exists(&repo, "refs/heads/fix-ä").await);
    }

    #[test]
    fn missing_git_binary_explains_the_install() {
        let err = spawn_err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No such file or directory (os error 2)",
        ));
        assert!(is_missing(&err), "{err:#}");
        assert!(err.to_string().contains("Install git"));
        // Still recognized once a caller layers its own context on top.
        assert!(is_missing(&err.context("open /some/dir")));
    }

    #[test]
    fn other_spawn_failures_are_not_reported_as_missing_git() {
        let err = spawn_err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Permission denied (os error 13)",
        ));
        assert!(!is_missing(&err), "{err:#}");
    }

    #[tokio::test]
    async fn git_errors_are_not_reported_as_missing_git() {
        let tmp = tempfile::tempdir().unwrap();
        // A real git that says "not a repository" must keep saying so.
        let err = repo_toplevel(tmp.path()).await.unwrap_err();
        assert!(!is_missing(&err), "{err:#}");
    }

    async fn commit(dir: &Path, file: &str, contents: &str, msg: &str) {
        std::fs::write(dir.join(file), contents).unwrap();
        git(dir, &["add", file]).await.unwrap();
        git(dir, &["commit", "-m", msg]).await.unwrap();
    }

    fn refusal(verdict: Verdict) -> String {
        match verdict {
            Verdict::Refuse(reason) => reason,
            Verdict::Pass(detail) => panic!("expected a refusal, got pass: {detail}"),
        }
    }

    fn pass(verdict: Verdict) -> String {
        match verdict {
            Verdict::Pass(detail) => detail,
            Verdict::Refuse(reason) => panic!("expected a pass, got refusal: {reason}"),
        }
    }

    #[tokio::test]
    async fn removal_files_pass_setup_output_but_refuse_user_data() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        commit(
            &repo,
            ".gitignore",
            "node_modules\ndist\n.env\n.scratch\n",
            "ignore",
        )
        .await;
        std::fs::write(repo.join(".env"), "A=1\n").unwrap();
        std::fs::create_dir(repo.join(".scratch")).unwrap();
        std::fs::write(repo.join(".scratch/plan.md"), "plan").unwrap();
        let wt = add_worktree(&repo, "feature", None).await.unwrap();
        std::fs::create_dir_all(wt.join("node_modules/pkg")).unwrap();
        std::fs::write(wt.join("node_modules/pkg/index.js"), "x").unwrap();
        std::fs::create_dir(wt.join("dist")).unwrap();
        std::fs::write(wt.join("dist/out.js"), "x").unwrap();
        std::fs::write(wt.join(".env"), "A=1\n").unwrap();
        std::fs::create_dir(wt.join(".scratch")).unwrap();
        std::os::unix::fs::symlink(repo.join(".scratch/plan.md"), wt.join(".scratch/plan.md"))
            .unwrap();

        let detail = pass(removal_files(&repo, &wt).await.unwrap());
        assert!(
            detail.contains("node_modules") && detail.contains("dist"),
            "{detail}"
        );

        std::fs::write(wt.join(".scratch/notes.md"), "mine").unwrap();
        std::fs::write(wt.join(".env"), "A=2\n").unwrap();
        let reason = refusal(removal_files(&repo, &wt).await.unwrap());
        assert!(reason.starts_with("Dirty checkout"), "{reason}");
        assert!(reason.contains(".env"), "{reason}");
        assert!(
            !reason.contains(".scratch") && !reason.contains("node_modules"),
            "{reason}"
        );

        std::fs::remove_file(wt.join(".scratch/notes.md")).unwrap();
        std::fs::write(wt.join(".env"), "A=1\n").unwrap();
        std::fs::write(wt.join("new.txt"), "untracked").unwrap();
        std::fs::write(wt.join(".gitignore"), "changed").unwrap();
        let reason = refusal(removal_files(&repo, &wt).await.unwrap());
        assert!(
            reason.contains("new.txt") && reason.contains(".gitignore"),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn removal_files_pass_python_cache_and_claude_local_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        commit(
            &repo,
            ".gitignore",
            "__pycache__/\n.claude/settings.local.json\n",
            "ignore",
        )
        .await;
        let wt = add_worktree(&repo, "feature", None).await.unwrap();
        std::fs::create_dir_all(wt.join("tools/__pycache__")).unwrap();
        std::fs::write(wt.join("tools/__pycache__/mod.cpython-312.pyc"), "x").unwrap();
        std::fs::create_dir(wt.join(".claude")).unwrap();
        let settings = wt.join(".claude/settings.local.json");
        std::fs::write(
            &settings,
            r#"{"hooks":{"Stop":[{"_nebulaManaged":true,"hooks":[{"type":"command","command":"true"}]}]}}"#,
        )
        .unwrap();

        pass(removal_files(&repo, &wt).await.unwrap());

        std::fs::write(
            &settings,
            r#"{"hooks":{"Stop":[{"_nebulaManaged":true,"hooks":[]},{"hooks":[{"type":"command","command":"mine"}]}]}}"#,
        )
        .unwrap();
        pass(removal_files(&repo, &wt).await.unwrap());

        std::fs::remove_file(&settings).unwrap();
        std::fs::write(wt.join("tools/notes.py"), "print(1)").unwrap();
        let reason = refusal(removal_files(&repo, &wt).await.unwrap());
        assert!(reason.contains("tools/notes.py"), "{reason}");
    }

    #[tokio::test]
    async fn merge_baseline_follows_created_from_then_config_then_remote_head_then_main() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        git(&repo, &["remote", "add", "upstream", "/nonexistent"])
            .await
            .unwrap();
        git(
            &repo,
            &["update-ref", "refs/remotes/upstream/develop", "HEAD"],
        )
        .await
        .unwrap();
        git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"])
            .await
            .unwrap();
        git(&repo, &["branch", "develop", "HEAD"]).await.unwrap();
        git(&repo, &["config", "branch.develop.remote", "upstream"])
            .await
            .unwrap();
        git(
            &repo,
            &["config", "branch.develop.merge", "refs/heads/develop"],
        )
        .await
        .unwrap();
        commit(&repo, "f", "1", "upstream moved").await;
        git(
            &repo,
            &["update-ref", "refs/remotes/upstream/develop", "HEAD"],
        )
        .await
        .unwrap();

        let base = merge_baseline(&repo, Some("upstream/develop"))
            .await
            .unwrap();
        assert_eq!(base.refname, "refs/remotes/upstream/develop");
        assert!(base.source.contains("created_from"), "{}", base.source);
        let base = merge_baseline(&repo, Some("develop")).await.unwrap();
        assert_eq!(
            base.refname, "refs/remotes/upstream/develop",
            "a stale local branch yields to its upstream"
        );

        git(&repo, &["config", "nebula.base", "develop"])
            .await
            .unwrap();
        let base = merge_baseline(&repo, None).await.unwrap();
        assert_eq!(base.refname, "refs/remotes/upstream/develop");
        assert!(base.source.contains("nebula.base"), "{}", base.source);
        git(&repo, &["config", "--unset", "nebula.base"])
            .await
            .unwrap();

        git(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        )
        .await
        .unwrap();
        let base = merge_baseline(&repo, Some("deleted-branch")).await.unwrap();
        assert_eq!(base.refname, "refs/remotes/origin/main");
        assert!(base.source.contains("remote default"), "{}", base.source);
        git(
            &repo,
            &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"],
        )
        .await
        .unwrap();

        let base = merge_baseline(&repo, None).await.unwrap();
        assert_eq!(base.refname, "refs/heads/main");
    }

    #[tokio::test]
    async fn merged_into_accepts_ancestor_rebase_and_squash_and_lists_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let wt = add_worktree(&repo, "feature", None).await.unwrap();
        commit(&wt, "a", "a", "feature a").await;
        commit(&wt, "b", "b", "feature b").await;

        let reason = refusal(merged_into(&wt, "refs/heads/main").await.unwrap());
        assert!(reason.starts_with("Unmerged commits"), "{reason}");
        assert!(
            reason.contains("feature a") && reason.contains("feature b"),
            "{reason}"
        );

        commit(&repo, "other", "o", "main moved").await;
        git(&repo, &["cherry-pick", "feature~1", "feature"])
            .await
            .unwrap();
        let detail = pass(merged_into(&wt, "refs/heads/main").await.unwrap());
        assert!(detail.contains("patch-id"), "{detail}");

        git(&repo, &["reset", "--hard", "HEAD~2"]).await.unwrap();
        git(&repo, &["merge", "--squash", "feature"]).await.unwrap();
        git(&repo, &["commit", "-m", "squashed feature"])
            .await
            .unwrap();
        let detail = pass(merged_into(&wt, "refs/heads/main").await.unwrap());
        assert!(detail.contains("tree"), "{detail}");

        commit(&wt, "c", "c", "feature c").await;
        let reason = refusal(merged_into(&wt, "refs/heads/main").await.unwrap());
        assert!(reason.contains("feature c"), "{reason}");

        git(&repo, &["reset", "--hard", "feature"]).await.unwrap();
        let detail = pass(merged_into(&wt, "refs/heads/main").await.unwrap());
        assert!(detail.contains("ancestor"), "{detail}");
    }

    #[tokio::test]
    async fn remove_worktree_survives_manual_rm_rf() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let wt = add_worktree(&repo, "feature", None).await.unwrap();

        // Simulate the user deleting the checkout by hand.
        std::fs::remove_dir_all(&wt).unwrap();

        remove_worktree(&repo, &wt, false).await.unwrap();
        // The stale registration should be pruned from git's list too.
        let entries = list_worktrees(&repo).await.unwrap();
        assert!(entries.iter().all(|e| e.path != wt));
    }

    #[tokio::test]
    async fn remove_worktree_ok_when_already_pruned() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let wt = add_worktree(&repo, "feature", None).await.unwrap();
        std::fs::remove_dir_all(&wt).unwrap();
        git(&repo, &["worktree", "prune"]).await.unwrap();

        // Path gone AND git no longer knows it — still not an error.
        remove_worktree(&repo, &wt, false).await.unwrap();
    }

    #[tokio::test]
    async fn remove_worktree_unlocks_session_locked_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let wt = add_worktree(&repo, "feature", None).await.unwrap();
        let wt_str = wt.to_string_lossy().into_owned();
        git(
            &repo,
            &[
                "worktree",
                "lock",
                "--reason",
                "claude session menu-enable-level",
                &wt_str,
            ],
        )
        .await
        .unwrap();

        remove_worktree(&repo, &wt, false).await.unwrap();
        let entries = list_worktrees(&repo).await.unwrap();
        assert!(entries.iter().all(|e| e.path != wt));
    }

    #[tokio::test]
    async fn remove_worktree_still_fails_on_dirty_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let wt = add_worktree(&repo, "feature", None).await.unwrap();
        std::fs::write(wt.join("untracked.txt"), "dirty").unwrap();

        assert!(remove_worktree(&repo, &wt, false).await.is_err());
        remove_worktree(&repo, &wt, true).await.unwrap();
    }
}
