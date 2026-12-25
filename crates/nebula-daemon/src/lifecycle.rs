//! Daemon lifecycle: pidfile + flock liveness, socket path hygiene,
//! auto-spawn from the client side.

use anyhow::{Context, Result};
use nebula_core::paths;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Guard holding the exclusive pidfile flock for the daemon's lifetime.
/// Lock possession — not file existence — is the liveness test.
pub struct PidfileLock {
    /// Closing it releases the lock.
    _file: std::fs::File,
    stamping: Option<std::thread::JoinHandle<()>>,
}

impl Drop for PidfileLock {
    /// The next daemon starts once the lock is free, so our stamp lands first.
    fn drop(&mut self) {
        if let Some(stamping) = self.stamping.take() {
            let _ = stamping.join();
        }
    }
}

impl PidfileLock {
    /// Try to acquire the daemon lock. Returns None when another live daemon
    /// holds it.
    pub fn try_acquire() -> Result<Option<Self>> {
        ensure_runtime_dir()?;
        let path = paths::pidfile_path();
        // No truncate: the flock decides ownership, content is informational.
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("open pidfile {}", path.display()))?;
        let ret = libc_flock(file.as_raw_fd());
        if ret != 0 {
            return Ok(None);
        }
        // Informational only; liveness is the lock.
        let _ = fs::write(&path, format!("{}\n", std::process::id()));
        Ok(Some(Self {
            _file: file,
            stamping: None,
        }))
    }

    /// Record this process's binary fingerprint so installers can tell whether
    /// the running daemon is already on the build they just installed, and its
    /// git build id for `nebula _daemon-build`. Called by
    /// the daemon at startup; best-effort (staleness checks treat a missing
    /// stamp as "unknown build", which reads as stale). Hashing the binary takes
    /// longer than the rest of the start, so the fingerprint follows in the
    /// background; the previous daemon's goes first, so nobody reads it as ours.
    pub fn write_buildstamp(&mut self) {
        self.stamp_in_background(paths::buildstamp_path());
        let _ = fs::write(paths::daemon_build_id_path(), nebula_core::build_id::get());
    }

    fn stamp_in_background(&mut self, path: PathBuf) {
        let _ = fs::remove_file(&path);
        self.stamping = Some(std::thread::spawn(move || {
            if let Some(stamp) = exe_buildstamp() {
                write_stamp(&path, &stamp);
            }
        }));
    }

    pub fn is_daemon_alive() -> bool {
        match Self::try_acquire() {
            // We got the lock: nobody holds it. Release immediately by drop.
            Ok(Some(_guard)) => false,
            Ok(None) => true,
            Err(_) => false,
        }
    }
}

fn libc_flock(fd: i32) -> i32 {
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    unsafe { flock(fd, LOCK_EX | LOCK_NB) }
}

/// How long a daemon may take to hash its binary, a debug build's included.
const STAMP_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Whole or not at all: a client may read at any time.
fn write_stamp(path: &Path, stamp: &str) {
    let new = path.with_extension("build.new");
    if fs::write(&new, stamp).is_ok() {
        let _ = fs::rename(&new, path);
    }
}

/// The live daemon's git build id; None when no daemon runs or it started
/// from a binary older than build ids.
pub fn daemon_build_id() -> Option<String> {
    if !PidfileLock::is_daemon_alive() {
        return None;
    }
    let id = fs::read_to_string(paths::daemon_build_id_path()).ok()?;
    Some(id.trim().to_string()).filter(|id| !id.is_empty())
}

/// True when a live daemon is running different code than this binary — or
/// predates buildstamps entirely, so its build is unknown.
pub fn daemon_is_stale() -> bool {
    if !PidfileLock::is_daemon_alive() {
        return false;
    }
    match (
        exe_buildstamp(),
        recorded_buildstamp(&paths::buildstamp_path(), daemon_uptime()),
    ) {
        (Some(current), Some(recorded)) => recorded.trim() != current,
        _ => true,
    }
}

/// Time since the live daemon wrote its pidfile, which it does once, on
/// taking the lock.
fn daemon_uptime() -> std::time::Duration {
    fs::metadata(paths::pidfile_path())
        .and_then(|pidfile| pidfile.modified())
        .ok()
        .and_then(|started| started.elapsed().ok())
        .unwrap_or_default()
}

/// The fingerprint of a daemon that has run for `uptime`, waiting out one
/// that has just started. One from before stamps never writes it.
fn recorded_buildstamp(path: &Path, uptime: std::time::Duration) -> Option<String> {
    let deadline = std::time::Instant::now() + STAMP_WAIT.saturating_sub(uptime);
    loop {
        let stamp = fs::read_to_string(path).unwrap_or_default();
        if !stamp.is_empty() {
            return Some(stamp);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Content fingerprint of this process's executable.
fn exe_buildstamp() -> Option<String> {
    fingerprint_file(&std::env::current_exe().ok()?)
}

/// An identity check, not security. `sha2` because the dev profile optimizes
/// that crate: a debug daemon hashes its own ~300 MB binary at every start, and
/// a loop compiled here took 3 s of each e2e test.
fn fingerprint_file(path: &Path) -> Option<String> {
    Some(format!("{:x}", Sha256::digest(fs::read(path).ok()?)))
}

/// Create the runtime dir with 0700 perms — this is the auth boundary.
pub fn ensure_runtime_dir() -> Result<()> {
    let dir = paths::runtime_dir();
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("create runtime dir {}", dir.display()))?;
    } else {
        let meta = fs::metadata(&dir)?;
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o700 {
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// macOS's OPEN_MAX: setrlimit refuses a higher soft NOFILE there.
const FD_LIMIT_CAP: u64 = 10240;

/// Each session holds about three PTY fds, so launchd's default soft limit
/// of 256 runs out near 70 sessions and `accept` starts failing with EMFILE.
pub fn raise_fd_limit() {
    use nix::sys::resource::{getrlimit, setrlimit, Resource};
    let Ok((soft, hard)) = getrlimit(Resource::RLIMIT_NOFILE) else {
        return;
    };
    let target = hard.min(FD_LIMIT_CAP);
    if soft < target {
        if let Err(error) = setrlimit(Resource::RLIMIT_NOFILE, target, hard) {
            tracing::warn!(%error, soft, target, "could not raise the open-file limit");
        }
    }
}

/// Remove a socket file left behind by a dead daemon.
pub fn unlink_stale_socket(path: &Path) {
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unlocked() -> PidfileLock {
        PidfileLock {
            _file: tempfile::tempfile().unwrap(),
            stamping: None,
        }
    }

    #[test]
    fn raising_the_fd_limit_lifts_the_soft_limit_off_the_macos_default() {
        use nix::sys::resource::{getrlimit, setrlimit, Resource};
        let (_, hard) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
        setrlimit(Resource::RLIMIT_NOFILE, 256, hard).unwrap();
        raise_fd_limit();
        let (soft, _) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
        assert_eq!(soft, hard.min(FD_LIMIT_CAP));
    }

    #[test]
    fn fingerprint_is_stable_for_identical_content() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        // Same bytes at different paths/inodes — the cp+mv install dance.
        fs::write(&a, b"identical build bytes").unwrap();
        fs::write(&b, b"identical build bytes").unwrap();
        assert_eq!(fingerprint_file(&a), fingerprint_file(&b));
    }

    #[test]
    fn a_reader_right_after_the_start_never_takes_the_old_daemons_stamp_for_ours() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stamp");
        fs::write(&path, "the previous build").unwrap();
        let mut lock = unlocked();
        lock.stamp_in_background(path.clone());
        assert_eq!(
            recorded_buildstamp(&path, Default::default()),
            exe_buildstamp()
        );
    }

    #[test]
    fn a_stopping_daemon_never_overwrites_the_stamp_of_the_next_one() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stamp");
        let mut lock = unlocked();
        lock.stamp_in_background(path.clone());
        drop(lock);
        assert_eq!(fs::read_to_string(&path).ok(), exe_buildstamp());
    }

    #[test]
    fn a_reader_never_sees_a_half_written_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stamp");
        write_stamp(&path, "0123456789");
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..5000 {
                    write_stamp(&path, "0123456789");
                }
                done.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                assert_eq!(fs::read_to_string(&path).unwrap(), "0123456789");
            }
        });
    }

    #[test]
    fn a_daemon_that_never_stamps_is_not_waited_for_once_it_has_run_a_while() {
        let tmp = tempfile::tempdir().unwrap();
        let began = std::time::Instant::now();
        assert_eq!(
            recorded_buildstamp(&tmp.path().join("stamp"), STAMP_WAIT),
            None
        );
        assert!(began.elapsed() < STAMP_WAIT / 2);
    }

    #[test]
    fn different_content_gets_a_different_fingerprint() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("f");
        // Lengths off and on the 8-byte word boundary, and a trailing zero.
        let mut seen = std::collections::HashSet::new();
        for content in [&b""[..], b"x", b"x\0", b"12345678", b"123456789"] {
            fs::write(&file, content).unwrap();
            assert!(seen.insert(fingerprint_file(&file).unwrap()));
        }
    }
}
