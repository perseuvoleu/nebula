//! `.env` files: the git-ignored configuration a checkout needs to run and
//! that no clone, worktree or remote checkout gets on its own. Nebula
//! carries them along: from a primary checkout into each new worktree,
//! and from the laptop's checkout to a remote twin (`nebula add host:…`,
//! `nebula remote <host> sync`).

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Is this repo-relative path an env file worth carrying: `.env` or
/// `.env.<anything>` anywhere in the tree, outside dependency dirs.
pub fn is_env_path(rel: &Path) -> bool {
    let Some(name) = rel.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name != ".env" && !name.starts_with(".env.") {
        return false;
    }
    !in_dependency_dir(rel)
}

fn in_dependency_dir(rel: &Path) -> bool {
    rel.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some("node_modules" | ".git" | "vendor" | "target" | "dist" | "build")
        )
    })
}

/// Lists a checkout's ignored files. With `--directory` appended, git names a
/// wholly ignored directory instead of walking it.
pub const LIST_IGNORED: [&str; 5] = [
    "ls-files",
    "-z",
    "--others",
    "--ignored",
    "--exclude-standard",
];

/// The directories a `LIST_IGNORED --directory` listing left unwalked that
/// may hold env files. `node_modules` and `target` never do, and walking
/// them is nearly the whole cost of a full listing.
pub fn unwalked_dirs(listing: &[u8]) -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    for entry in listing.split(|b| *b == 0) {
        let entry = String::from_utf8_lossy(entry);
        if entry.ends_with('/')
            && !in_dependency_dir(Path::new(&*entry))
            && !dirs.iter().any(|d| entry.starts_with(d.as_str()))
        {
            dirs.push(entry.into_owned());
        }
    }
    dirs
}

/// Pick the env files out of `LIST_IGNORED` listings (NUL-separated,
/// repo-relative).
pub fn env_paths_from_listing(listing: &[u8]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = listing
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(String::from_utf8_lossy(s).into_owned()))
        .filter(|p| is_env_path(p))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The git-ignored env files of a local checkout, repo-relative.
pub fn list_local(repo: &Path) -> Result<Vec<PathBuf>> {
    let git = |args: &[&str]| -> Result<Vec<u8>> {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .arg("--literal-pathspecs")
            .args(LIST_IGNORED)
            .args(args)
            .output()
            .context("run git")?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(out.stdout)
    };
    let mut listing = git(&["--directory"])?;
    let dirs = unwalked_dirs(&listing);
    if !dirs.is_empty() {
        let mut args = vec!["--"];
        args.extend(dirs.iter().map(String::as_str));
        listing.extend(git(&args)?);
    }
    Ok(env_paths_from_listing(&listing))
}

/// What a push to a host did: files sent, and files left alone because the
/// host already had them (only when not overwriting).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pushed {
    pub sent: Vec<PathBuf>,
    pub kept: Vec<PathBuf>,
}

/// Copy `files` (repo-relative, from `local_repo`) into `remote_repo` on
/// `host`, one tar stream over one ssh hop. Without `overwrite`, files the
/// host already has are kept — its `.env` may hold that machine's own
/// values — and reported instead.
pub fn push(
    local_repo: &Path,
    host: &str,
    remote_repo: &Path,
    files: &[PathBuf],
    overwrite: bool,
) -> Result<Pushed> {
    if files.is_empty() {
        return Ok(Pushed::default());
    }
    let remote = remote_repo.to_string_lossy();
    let mut ssh_base: Vec<String> = super::remote::ssh_batch_opts()
        .iter()
        .map(|s| s.to_string())
        .collect();
    ssh_base.push("--".into());
    ssh_base.push(host.to_string());

    let (send, kept): (Vec<PathBuf>, Vec<PathBuf>) = if overwrite {
        (files.to_vec(), Vec::new())
    } else {
        // Ask the host which ones it already has.
        let probe = format!(
            "cd {} && for f in {}; do [ -e \"$f\" ] && printf '%s\\n' \"$f\"; done; true",
            super::remote::ssh_quote(&remote),
            super::remote::join_quoted(files.iter().map(|f| f.to_str().unwrap_or(""))),
        );
        let out = Command::new("ssh")
            .args(&ssh_base)
            .arg(&probe)
            .output()
            .context("run ssh")?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let existing: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(PathBuf::from)
            .collect();
        files.iter().cloned().partition(|f| !existing.contains(f))
    };
    if send.is_empty() {
        return Ok(Pushed { sent: send, kept });
    }
    let mut tar = Command::new("tar")
        .arg("-C")
        .arg(local_repo)
        .arg("-cf")
        .arg("-")
        .args(&send)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("run tar")?;
    let stream = tar.stdout.take().expect("piped");
    let extract = format!(
        "mkdir -p {r} && tar -C {r} -xf -",
        r = super::remote::ssh_quote(&remote)
    );
    let ssh = Command::new("ssh")
        .args(&ssh_base)
        .arg(&extract)
        .stdin(stream)
        .output()
        .context("run ssh")?;
    let tar = tar.wait_with_output().context("tar")?;
    if !tar.status.success() {
        bail!("tar: {}", String::from_utf8_lossy(&tar.stderr).trim());
    }
    if !ssh.status.success() {
        bail!("{}", String::from_utf8_lossy(&ssh.stderr).trim());
    }
    Ok(Pushed { sent: send, kept })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_local_finds_env_files_inside_ignored_dirs_but_not_dependency_dirs() {
        let root = std::env::temp_dir().join(format!("nebula-envfiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let repo = root.as_path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(
            repo.join(".gitignore"),
            ".env*\nsecrets/\nnode_modules/\ntarget/\n[odd]/\n",
        )
        .unwrap();
        for file in [
            ".env",
            "apps/web/.env.local",
            "untracked/deep/.env",
            "secrets/prod/.env",
            "secrets/node_modules/x/.env",
            "[odd]/.env",
            "node_modules/x/.env",
            "target/debug/.env",
        ] {
            let path = repo.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "A=1").unwrap();
        }
        let got = list_local(repo).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        let got: Vec<&str> = got.iter().map(|p| p.to_str().unwrap()).collect();
        assert_eq!(
            got,
            vec![
                ".env",
                "[odd]/.env",
                "apps/web/.env.local",
                "secrets/prod/.env",
                "untracked/deep/.env"
            ]
        );
    }

    #[test]
    fn env_files_are_picked_out_of_the_ignored_listing() {
        let listing = b".env\0.env.local\0.envrc\0apps/web/.env.production\0node_modules/x/.env\0build/.env\0.env.example\0";
        let paths = env_paths_from_listing(listing);
        let got: Vec<&str> = paths.iter().map(|p| p.to_str().unwrap()).collect();
        // `.envrc` is direnv, not an env file; dependency dirs are skipped;
        // an ignored `.env.example` is still an env file (versioned ones
        // never show up here anyway).
        assert_eq!(
            got,
            vec![
                ".env",
                ".env.example",
                ".env.local",
                "apps/web/.env.production"
            ]
        );
    }
}
