use std::path::{Path, PathBuf};

/// Runtime dir holding the socket + pidfile. Mode 0700 — this is the auth
/// boundary, same model as tmux. `NEBULA_RUNTIME_DIR` overrides (tests,
/// parallel instances).
pub fn runtime_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("NEBULA_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join("nebula");
        }
    }
    let uid = effective_uid();
    PathBuf::from(format!("/tmp/nebula-{uid}"))
}

/// Short, nebula-owned directory for SSH ControlMaster sockets (stays well
/// under the 104-byte Unix domain socket path limit on macOS).
pub fn ssh_control_dir() -> PathBuf {
    let uid = effective_uid();
    PathBuf::from(format!("/tmp/nebula-ssh-{uid}"))
}

// Avoid a libc dependency in this dep-light crate for one call.
pub(crate) fn effective_uid() -> u32 {
    extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

/// The binary to run for another nebula process: the one installed where this
/// one was launched from. Linux names a replaced binary `<path> (deleted)`;
/// the build that replaced it sits at the path itself.
pub fn installed_exe() -> std::io::Result<PathBuf> {
    std::env::current_exe().map(replaced_exe)
}

fn replaced_exe(exe: PathBuf) -> PathBuf {
    match exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        Some(path) if !exe.exists() => PathBuf::from(path),
        _ => exe,
    }
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("daemon.sock")
}

pub fn pidfile_path() -> PathBuf {
    runtime_dir().join("daemon.pid")
}

/// One byte per submitted Enter reaching this agent's PTY (`nebula agent send`, the
/// TUI, the web app), appended by the daemon that owns the session — so a
/// relayed send lands on the session's host. A session blocked in `nebula
/// agent wait` watches its own file so a message queued behind the wait
/// ends it early.
pub fn inbox_path(agent_id: &str) -> PathBuf {
    runtime_dir().join("inbox").join(agent_id)
}

/// Fingerprint of the binary the running daemon was launched from, written
/// by the daemon at startup. Installers compare it against the binary they
/// just installed to tell an up-to-date daemon from a stale one.
pub fn buildstamp_path() -> PathBuf {
    runtime_dir().join("daemon.build")
}

/// The git build id (`nebula --version`) of the running daemon, written
/// next to its buildstamp at startup.
pub fn daemon_build_id_path() -> PathBuf {
    runtime_dir().join("daemon.build-id")
}

pub fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("NEBULA_DATA_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    directories::ProjectDirs::from("dev", "nebula", "nebula")
        .map(|d| d.data_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".nebula"))
}

pub fn db_path() -> PathBuf {
    data_dir().join("nebula.db")
}

/// User settings file (JSON). Lives beside the DB so `NEBULA_DATA_DIR`
/// isolates it for tests and parallel instances too.
pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

pub fn log_dir() -> PathBuf {
    // Tests and parallel instances override the data dir; keep their logs
    // beside their data instead of the real user's state dir.
    if std::env::var("NEBULA_DATA_DIR")
        .map(|d| !d.is_empty())
        .unwrap_or(false)
    {
        return data_dir().join("state");
    }
    directories::ProjectDirs::from("dev", "nebula", "nebula")
        .map(|d| {
            d.state_dir()
                .map(|s| s.to_path_buf())
                .unwrap_or_else(|| d.data_dir().join("state"))
        })
        .unwrap_or_else(|| data_dir().join("state"))
}

pub fn daemon_log_path() -> PathBuf {
    log_dir().join("daemon.log")
}

pub fn tui_log_path() -> PathBuf {
    log_dir().join("tui.log")
}

/// Last screen of a session whose PTY stopped, as plain text, so
/// `nebula agent read` still answers after a reap or exit.
pub fn saved_screen_path(sref: &crate::SessionRef) -> PathBuf {
    let name = match sref {
        crate::SessionRef::Agent(id) => format!("agent-{}.txt", id.as_str()),
        crate::SessionRef::Terminal(id) => format!("terminal-{}.txt", id.as_str()),
    };
    log_dir().join("screens").join(name)
}

/// Directory a nebula-made worktree for `branch` lives in:
/// `<repo>/../<repo-name>-worktrees/<branch>` (slashes in branch → dashes).
/// Shared by the daemon (which creates checkouts here) and the TUI (which
/// tells a checkout made FOR a branch apart from one the branch was merely
/// switched to inside).
pub fn worktree_dir(repo: &Path, branch: &str) -> PathBuf {
    let repo_name = repo
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into());
    let safe_branch = branch.replace('/', "-");
    repo.parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
        .join(format!("{repo_name}-worktrees"))
        .join(safe_branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_binary_names_the_one_installed_over_it() {
        let dir = tempfile::tempdir().unwrap();
        let exe = |name: &str| dir.path().join(name);
        assert_eq!(replaced_exe(exe("nebula (deleted)")), exe("nebula"));
        assert_eq!(replaced_exe(exe("nebula")), exe("nebula"));
        std::fs::write(exe("kept (deleted)"), "").unwrap();
        assert_eq!(replaced_exe(exe("kept (deleted)")), exe("kept (deleted)"));
    }
}
