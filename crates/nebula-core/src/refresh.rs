//! `nebula refresh`: what the handoff process and the daemon it starts tell
//! each other. The handoff writes a [`Plan`] before it stops the old daemon;
//! the new daemon takes it at boot, resumes those sessions and leaves a
//! [`Report`]. Both are files in the runtime dir, so no daemon protocol is
//! involved and the handoff's death between the two loses no session.

use crate::{paths, AgentId};
use anyhow::{Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A plan older than this is dropped: whoever starts a daemon hours after a
/// failed refresh did not ask for its sessions.
const PLAN_TTL: Duration = Duration::from_secs(300);

/// The sessions the next daemon resumes at boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// Build id of the binary the plan is for; another build leaves it alone.
    pub build: String,
    pub sessions: Vec<AgentId>,
}

/// What came of a [`Plan`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub resumed: Vec<AgentId>,
    /// Sessions that did not come back, each with the reason.
    pub failed: Vec<(AgentId, String)>,
}

pub fn plan_path() -> PathBuf {
    paths::runtime_dir().join("refresh-plan.json")
}

pub fn report_path() -> PathBuf {
    paths::runtime_dir().join("refresh-report.json")
}

/// How the handoff ended, for the `nebula refresh` that waits on it.
pub fn outcome_path() -> PathBuf {
    paths::runtime_dir().join("refresh-outcome.json")
}

fn lock_path() -> PathBuf {
    paths::runtime_dir().join("refresh.lock")
}

/// The handoff's claim, held until it ends; the kernel frees it if it dies.
/// None while another refresh runs.
pub fn try_lock() -> Result<Option<File>> {
    let path = lock_path();
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e).with_context(|| format!("lock {}", path.display())),
    }
}

/// True while a handoff runs: it starts the daemon itself, so a client that
/// finds none waits for it instead of starting one from its own binary.
pub fn in_progress() -> bool {
    File::open(lock_path())
        .is_ok_and(|file| matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

/// Whole or not at all: the other side may read at any time.
pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let new = path.with_extension("json.new");
    fs::write(&new, serde_json::to_vec(value)?)
        .and_then(|()| fs::rename(&new, path))
        .with_context(|| format!("write {}", path.display()))
}

/// Read a file the other side left and remove it; None when there is none.
pub fn take_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = fs::read(path).ok()?;
    let _ = fs::remove_file(path);
    serde_json::from_slice(&text).ok()
}

/// The plan left for `build`. One for another build stays, one past its
/// time is removed.
pub fn take_plan(path: &Path, build: &str) -> Option<Plan> {
    let written = fs::metadata(path).and_then(|m| m.modified()).ok()?;
    let age = SystemTime::now()
        .duration_since(written)
        .unwrap_or_default();
    if age > PLAN_TTL {
        let _ = fs::remove_file(path);
        return None;
    }
    let plan: Plan = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    if plan.build != build {
        return None;
    }
    let _ = fs::remove_file(path);
    Some(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_in(dir: &Path) -> PathBuf {
        let path = dir.join("plan.json");
        let plan = Plan {
            build: "new".into(),
            sessions: vec![AgentId("a".into())],
        };
        write_json(&path, &plan).unwrap();
        path
    }

    #[test]
    fn a_plan_is_taken_once_and_only_by_the_build_it_is_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = plan_in(dir.path());
        assert_eq!(take_plan(&path, "old"), None);
        let taken = take_plan(&path, "new").expect("the right build takes it");
        assert_eq!(taken.sessions, [AgentId("a".into())]);
        assert_eq!(take_plan(&path, "new"), None);
    }

    #[test]
    fn a_plan_left_by_a_refresh_that_failed_long_ago_resumes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = plan_in(dir.path());
        let long_ago = SystemTime::now() - PLAN_TTL - Duration::from_secs(1);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        assert_eq!(take_plan(&path, "new"), None);
        assert!(!path.exists());
    }
}
