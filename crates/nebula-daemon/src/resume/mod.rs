pub mod launch;
pub mod procs;
pub mod store;
pub mod trust;

use crate::pty::protocols::resume::{ReportBody, VerifiedReport};
use nebula_core::TerminalId;
use procs::{in_tree, ProcessProbe, SystemProbe};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use store::{StoredRecord, TerminalFile};
use trust::{ResumeCommand, TrustTable};

/// The spec suggests 1-2 s; the sweep rides the 2 s tick.
const OWNER_EXIT_GRACE_MS: i64 = 3_000;
const MAX_OWNERS: usize = 16;

/// Live: this boot's PTY, owners are real pids. Pending: loaded at boot, pids
/// are stale numbers. A Pending entry is never probed.
#[derive(Debug)]
pub enum Entry {
    Live(TerminalFile),
    Pending(TerminalFile),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Upsert(StoredRecord),
    RemoveOwner(u32),
    Ignore,
}

/// `prior` is the record this pid already holds. Its time floor applies only
/// to the same process: an owner restarted under a reused pid is judged anew.
pub fn decide(
    r: VerifiedReport,
    prior: Option<&StoredRecord>,
    leader: u32,
    uid: u32,
    fallback_cwd: &Path,
    table: &TrustTable,
    probe: &dyn ProcessProbe,
) -> Decision {
    let Some(pid) = r.pid else {
        return Decision::Ignore;
    };
    let Some((info, depth)) = in_tree(probe, leader, pid, uid) else {
        return Decision::RemoveOwner(pid);
    };
    if prior.is_some_and(|p| p.owner_start == info.start && r.time < p.accepted_time) {
        return Decision::Ignore;
    }
    let Ok(ReportBody::Argv { argv, cwd }) = r.body else {
        return Decision::RemoveOwner(pid);
    };
    let cwd_from_report = cwd.is_some();
    let cwd = cwd
        .or_else(|| probe.cwd(pid))
        .unwrap_or_else(|| fallback_cwd.to_path_buf());
    let cwd = crate::registry::canonical_or_raw(&cwd);
    if probe.info(pid).map(|i| i.start) != Some(info.start) {
        return Decision::RemoveOwner(pid);
    }
    if table.check(&argv, &cwd).is_err() {
        return Decision::RemoveOwner(pid);
    }
    Decision::Upsert(StoredRecord {
        owner_pid: pid,
        owner_start: info.start,
        depth,
        uid: info.uid,
        reported_argv: argv,
        cwd,
        cwd_from_report,
        accepted_time: r.time,
        owner_exited_at: None,
    })
}

impl TerminalFile {
    fn upsert(&mut self, record: StoredRecord) {
        self.records.retain(|r| r.owner_pid != record.owner_pid);
        self.records.push(record);
        if self.records.len() > MAX_OWNERS {
            let oldest = (0..self.records.len())
                .min_by_key(|&i| self.records[i].accepted_time)
                .unwrap_or(0);
            self.records.remove(oldest);
        }
    }

    fn remove_owner(&mut self, pid: u32) -> bool {
        let before = self.records.len();
        self.records.retain(|r| r.owner_pid != pid);
        self.records.len() != before
    }
}

/// Every write and unlink of a terminal's file happens under `entries`, so a
/// save and a forget for one terminal never interleave. Process probes and
/// the trust file read run outside it.
pub struct ResumeBook {
    data_dir: PathBuf,
    dir: PathBuf,
    uid: u32,
    entries: Mutex<HashMap<TerminalId, Entry>>,
    probe: Arc<dyn ProcessProbe>,
}

impl ResumeBook {
    /// Records live in `data_dir`/resume, beside the `resume.json` trust rules.
    pub fn new(data_dir: &Path) -> Self {
        Self::with_probe(data_dir, Arc::new(SystemProbe))
    }

    pub fn with_probe(data_dir: &Path, probe: Arc<dyn ProcessProbe>) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
            dir: data_dir.join("resume"),
            // SAFETY: geteuid has no preconditions and cannot fail.
            uid: unsafe { nix::libc::geteuid() },
            entries: Mutex::default(),
            probe,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `current` is asked under the lock that serializes this terminal's
    /// writes: once it answers false (the tab was closed and forgotten), the
    /// report is dropped instead of writing the file back.
    pub fn accept(
        &self,
        id: &TerminalId,
        r: VerifiedReport,
        leader: u32,
        fallback_cwd: &Path,
        current: impl Fn() -> bool,
    ) {
        let prior = r.pid.and_then(|pid| self.live_record(id, pid));
        let table = TrustTable::load(&self.data_dir);
        let decision = decide(
            r,
            prior.as_ref(),
            leader,
            self.uid,
            fallback_cwd,
            &table,
            &*self.probe,
        );
        if decision == Decision::Ignore {
            return;
        }
        let mut entries = self.entries.lock().unwrap();
        if !current() {
            return;
        }
        let entry = entries
            .entry(id.clone())
            .or_insert_with(|| Entry::Live(TerminalFile::default()));
        let was_pending = matches!(entry, Entry::Pending(_));
        if was_pending {
            *entry = Entry::Live(TerminalFile::default());
        }
        let Entry::Live(file) = entry else {
            unreachable!("a Pending entry was just replaced");
        };
        match decision {
            Decision::Upsert(record) => file.upsert(record),
            Decision::RemoveOwner(pid) if file.remove_owner(pid) || was_pending => {}
            _ => return,
        }
        self.persist(id, file);
    }

    /// Spends a Pending entry: its file is unlinked and the entry turned Live
    /// before anything is checked, so a record launches at most once, even
    /// when the spawn after it fails. A reported cwd that is gone gives no
    /// launch; a probed one falls back to `fallback_cwd`.
    pub fn take_launch(
        &self,
        id: &TerminalId,
        fallback_cwd: &Path,
    ) -> Option<(ResumeCommand, PathBuf)> {
        let file = {
            let mut entries = self.entries.lock().unwrap();
            let entry = entries.get_mut(id)?;
            if !matches!(entry, Entry::Pending(_)) {
                return None;
            }
            let Entry::Pending(file) =
                std::mem::replace(entry, Entry::Live(TerminalFile::default()))
            else {
                return None;
            };
            if let Err(e) = store::remove(&self.dir, id) {
                tracing::warn!(terminal = %id, error = %e, "not resuming: the record could not be spent");
                return None;
            }
            file
        };
        let record = file.records.into_iter().min_by_key(|r| r.depth)?;
        if record.uid != self.uid {
            return None;
        }
        let cwd = if record.cwd.is_dir() {
            crate::registry::canonical_or_raw(&record.cwd)
        } else if record.cwd_from_report {
            return None;
        } else {
            crate::registry::canonical_or_raw(fallback_cwd)
        };
        let command = TrustTable::load(&self.data_dir)
            .check(&record.reported_argv, &cwd)
            .ok()?;
        Some((command, cwd))
    }

    fn live_record(&self, id: &TerminalId, pid: u32) -> Option<StoredRecord> {
        match self.entries.lock().unwrap().get(id)? {
            Entry::Live(f) => f.records.iter().find(|r| r.owner_pid == pid).cloned(),
            Entry::Pending(_) => None,
        }
    }

    fn persist(&self, id: &TerminalId, file: &TerminalFile) {
        let written = if file.records.is_empty() {
            store::remove(&self.dir, id)
        } else {
            store::save(&self.dir, id, file)
        };
        if let Err(e) = written {
            tracing::warn!(terminal = %id, error = %e, "could not persist resume records");
        }
    }

    pub fn forget(&self, id: &TerminalId) {
        let mut entries = self.entries.lock().unwrap();
        entries.remove(id);
        if let Err(e) = store::remove(&self.dir, id) {
            tracing::warn!(terminal = %id, error = %e, "could not remove resume records");
        }
    }

    /// Boot: every file becomes Pending; a file whose terminal row is gone
    /// is deleted.
    pub fn load(&self, has_terminal: impl Fn(&TerminalId) -> bool) {
        let mut entries = self.entries.lock().unwrap();
        for (id, file) in store::load_all(&self.dir) {
            if has_terminal(&id) {
                entries.insert(id, Entry::Pending(file));
            } else if let Err(e) = store::remove(&self.dir, &id) {
                tracing::warn!(terminal = %id, error = %e, "could not drop orphan resume records");
            }
        }
    }

    pub fn sweep(&self) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        self.sweep_at(now_ms);
    }

    /// An owner that is gone, or whose pid now names another process, is
    /// marked exited; a record marked longer than the grace is dropped.
    pub(crate) fn sweep_at(&self, now_ms: i64) {
        let owners: Vec<(TerminalId, u32, (i64, i64))> = {
            let entries = self.entries.lock().unwrap();
            entries
                .iter()
                .filter_map(|(id, e)| match e {
                    Entry::Live(f) => Some((id, f)),
                    Entry::Pending(_) => None,
                })
                .flat_map(|(id, f)| {
                    f.records
                        .iter()
                        .filter(|r| r.owner_exited_at.is_none())
                        .map(|r| (id.clone(), r.owner_pid, r.owner_start))
                })
                .collect()
        };
        let gone: Vec<_> = owners
            .into_iter()
            .filter(|(_, pid, start)| self.probe.info(*pid).map(|i| i.start) != Some(*start))
            .collect();
        let mut entries = self.entries.lock().unwrap();
        for (id, entry) in entries.iter_mut() {
            let Entry::Live(file) = entry else {
                continue;
            };
            for r in &mut file.records {
                if r.owner_exited_at.is_none()
                    && gone.contains(&(id.clone(), r.owner_pid, r.owner_start))
                {
                    r.owner_exited_at = Some(now_ms);
                }
            }
            let before = file.records.len();
            file.records.retain(|r| {
                r.owner_exited_at
                    .is_none_or(|t| now_ms - t <= OWNER_EXIT_GRACE_MS)
            });
            if file.records.len() != before {
                self.persist(id, file);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::protocols::resume::RejectReason;
    use procs::ProcInfo;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    const LEADER: u32 = 100;
    const UUID: &str = "0b3f2c1d-8e9a-4b5c-9d6e-7f8a9b0c1d2e";
    const TOOL: &str = "/opt/nebula-test/tool";

    fn uid() -> u32 {
        unsafe { nix::libc::geteuid() }
    }

    #[derive(Default)]
    struct FakeProbe {
        procs: Mutex<HashMap<u32, ProcInfo>>,
        next_starts: Mutex<HashMap<u32, Vec<(i64, i64)>>>,
        cwds: Mutex<HashMap<u32, PathBuf>>,
        pause_in_cwd: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    }

    impl FakeProbe {
        fn chain(&self, depth: u32, start: (i64, i64)) -> u32 {
            let mut procs = self.procs.lock().unwrap();
            procs.insert(
                LEADER,
                ProcInfo {
                    ppid: 1,
                    uid: uid(),
                    start: (1, 0),
                },
            );
            let mut parent = LEADER;
            for pid in LEADER + 1..=LEADER + depth {
                procs.insert(
                    pid,
                    ProcInfo {
                        ppid: parent,
                        uid: uid(),
                        start,
                    },
                );
                parent = pid;
            }
            parent
        }

        fn set(&self, pid: u32, f: impl FnOnce(&mut ProcInfo)) {
            f(self.procs.lock().unwrap().get_mut(&pid).unwrap());
        }

        fn kill(&self, pid: u32) {
            self.procs.lock().unwrap().remove(&pid);
        }
    }

    impl ProcessProbe for FakeProbe {
        fn info(&self, pid: u32) -> Option<ProcInfo> {
            let mut info = *self.procs.lock().unwrap().get(&pid)?;
            if let Some(starts) = self.next_starts.lock().unwrap().get_mut(&pid) {
                if !starts.is_empty() {
                    info.start = starts.remove(0);
                }
            }
            Some(info)
        }

        fn cwd(&self, pid: u32) -> Option<PathBuf> {
            if let Some((reached, resume)) = self.pause_in_cwd.lock().unwrap().take() {
                reached.send(()).unwrap();
                resume.recv().unwrap();
            }
            self.cwds.lock().unwrap().get(&pid).cloned()
        }
    }

    fn pi_argv() -> Vec<String> {
        vec!["pi".into(), "--session".into(), UUID.into()]
    }

    fn report(pid: u32, time: u64, body: Result<ReportBody, RejectReason>) -> VerifiedReport {
        VerifiedReport {
            pid: Some(pid),
            time,
            body,
        }
    }

    fn pi(pid: u32, time: u64) -> VerifiedReport {
        report(
            pid,
            time,
            Ok(ReportBody::Argv {
                argv: pi_argv(),
                cwd: None,
            }),
        )
    }

    fn judge(probe: &FakeProbe, r: VerifiedReport, prior: Option<&StoredRecord>) -> Decision {
        let cwd = tempfile::tempdir().unwrap();
        decide(
            r,
            prior,
            LEADER,
            uid(),
            cwd.path(),
            &TrustTable::default(),
            probe,
        )
    }

    fn upserted(d: Decision) -> StoredRecord {
        match d {
            Decision::Upsert(r) => r,
            other => panic!("expected Upsert, got {other:?}"),
        }
    }

    #[test]
    fn a_trusted_report_in_the_tree_is_upserted_at_its_depth() {
        let probe = FakeProbe::default();
        let shell = probe.chain(0, (5, 0));
        let at_leader = upserted(judge(&probe, pi(shell, 10), None));
        assert_eq!((at_leader.owner_pid, at_leader.depth), (LEADER, 0));

        let deep = probe.chain(3, (5, 0));
        let cwd = tempfile::tempdir().unwrap();
        probe.cwds.lock().unwrap().insert(deep, cwd.path().into());
        let record = upserted(judge(&probe, pi(deep, 10), None));
        assert_eq!(
            record,
            StoredRecord {
                owner_pid: deep,
                owner_start: (5, 0),
                depth: 3,
                uid: uid(),
                reported_argv: pi_argv(),
                cwd: std::fs::canonicalize(cwd.path()).unwrap(),
                cwd_from_report: false,
                accepted_time: 10,
                owner_exited_at: None,
            }
        );
    }

    #[test]
    fn a_reported_cwd_is_stored_canonical() {
        let probe = FakeProbe::default();
        let pid = probe.chain(1, (5, 0));
        let cwd = tempfile::tempdir().unwrap();
        let link = cwd.path().join("link");
        std::os::unix::fs::symlink(cwd.path(), &link).unwrap();
        let r = report(
            pid,
            10,
            Ok(ReportBody::Argv {
                argv: pi_argv(),
                cwd: Some(link),
            }),
        );
        let record = upserted(judge(&probe, r, None));
        assert_eq!(record.cwd, std::fs::canonicalize(cwd.path()).unwrap());
        assert!(record.cwd_from_report);
    }

    #[test]
    fn reports_the_book_must_not_keep_remove_their_owner() {
        let probe = FakeProbe::default();
        let pid = probe.chain(2, (5, 0));
        let untrusted = report(
            pid,
            10,
            Ok(ReportBody::Argv {
                argv: vec!["pi".into(), "--session".into(), "notauuid".into()],
                cwd: None,
            }),
        );
        for (case, r) in [
            ("rejected", report(pid, 10, Err(RejectReason::BadValue))),
            ("clear", report(pid, 10, Ok(ReportBody::Clear))),
            ("untrusted", untrusted),
        ] {
            assert_eq!(judge(&probe, r, None), Decision::RemoveOwner(pid), "{case}");
        }

        let outsider = 900;
        probe.procs.lock().unwrap().insert(
            outsider,
            ProcInfo {
                ppid: 1,
                uid: uid(),
                start: (5, 0),
            },
        );
        assert_eq!(
            judge(&probe, pi(outsider, 10), None),
            Decision::RemoveOwner(outsider),
            "out of tree"
        );

        probe
            .next_starts
            .lock()
            .unwrap()
            .insert(pid, vec![(5, 0), (9, 0)]);
        assert_eq!(
            judge(&probe, pi(pid, 10), None),
            Decision::RemoveOwner(pid),
            "start time changed while it was judged"
        );

        probe.set(LEADER + 1, |i| i.uid = uid() + 1);
        assert_eq!(
            judge(&probe, pi(pid, 10), None),
            Decision::RemoveOwner(pid),
            "uid differs on a hop"
        );
    }

    #[test]
    fn a_report_without_a_pid_is_ignored() {
        let probe = FakeProbe::default();
        probe.chain(1, (5, 0));
        let mut r = pi(0, 10);
        r.pid = None;
        assert_eq!(judge(&probe, r, None), Decision::Ignore);
    }

    #[test]
    fn an_owner_restarted_under_its_pid_is_judged_on_start_time_before_the_time_floor() {
        let probe = FakeProbe::default();
        let pid = probe.chain(1, (5, 0));
        let prior = upserted(judge(&probe, pi(pid, 50), None));
        assert_eq!(judge(&probe, pi(pid, 40), Some(&prior)), Decision::Ignore);
        probe.set(pid, |i| i.start = (6, 0));
        let fresh = upserted(judge(&probe, pi(pid, 40), Some(&prior)));
        assert_eq!((fresh.owner_start, fresh.accepted_time), ((6, 0), 40));
    }

    struct Book {
        _tmp: tempfile::TempDir,
        book: ResumeBook,
        probe: Arc<FakeProbe>,
        id: TerminalId,
    }

    impl Book {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let probe = Arc::new(FakeProbe::default());
            Self {
                book: ResumeBook::with_probe(tmp.path(), probe.clone()),
                _tmp: tmp,
                probe,
                id: TerminalId("t1".into()),
            }
        }

        fn accept(&self, r: VerifiedReport) {
            self.book
                .accept(&self.id, r, LEADER, self._tmp.path(), || true);
        }

        fn on_disk(&self) -> Option<TerminalFile> {
            store::load_all(self.book.dir())
                .into_iter()
                .find(|(id, _)| id == &self.id)
                .map(|(_, f)| f)
        }

        fn times(&self) -> Vec<(u32, u64)> {
            self.on_disk().map_or_else(Vec::new, |f| {
                f.records
                    .iter()
                    .map(|r| (r.owner_pid, r.accepted_time))
                    .collect()
            })
        }
    }

    #[test]
    fn an_earlier_report_than_the_last_accepted_keeps_the_record() {
        let b = Book::new();
        let pid = b.probe.chain(1, (5, 0));
        b.accept(pi(pid, 50));
        b.accept(report(pid, 40, Ok(ReportBody::Clear)));
        assert_eq!(b.times(), [(pid, 50)]);
        b.accept(report(pid, 60, Ok(ReportBody::Clear)));
        assert_eq!(
            b.on_disk(),
            None,
            "a later clear removes the last owner's file"
        );
    }

    #[test]
    fn a_save_racing_a_forget_leaves_no_file() {
        let b = Book::new();
        let pid = b.probe.chain(1, (5, 0));
        let (reached_tx, reached) = mpsc::channel();
        let (resume, resume_rx) = mpsc::channel();
        *b.probe.pause_in_cwd.lock().unwrap() = Some((reached_tx, resume_rx));
        let alive = AtomicBool::new(true);
        std::thread::scope(|s| {
            s.spawn(|| {
                b.book
                    .accept(&b.id, pi(pid, 50), LEADER, b._tmp.path(), || {
                        alive.load(Ordering::SeqCst)
                    })
            });
            reached.recv().unwrap();
            alive.store(false, Ordering::SeqCst);
            b.book.forget(&b.id);
            resume.send(()).unwrap();
        });
        assert_eq!(b.on_disk(), None);
    }

    #[test]
    fn an_exited_owner_is_dropped_only_after_the_grace() {
        let b = Book::new();
        let gone = b.probe.chain(1, (5, 0));
        let stays = b.probe.chain(2, (5, 0));
        b.accept(pi(gone, 50));
        b.accept(pi(stays, 50));
        b.probe.kill(gone);
        b.book.sweep_at(1_000);
        b.book.sweep_at(1_000 + OWNER_EXIT_GRACE_MS);
        assert_eq!(
            b.times(),
            [(gone, 50), (stays, 50)],
            "still inside the grace"
        );
        b.book.sweep_at(1_001 + OWNER_EXIT_GRACE_MS);
        assert_eq!(b.times(), [(stays, 50)]);
    }

    #[test]
    fn an_owner_whose_pid_was_reused_counts_as_exited() {
        let b = Book::new();
        let pid = b.probe.chain(1, (5, 0));
        b.accept(pi(pid, 50));
        assert_eq!(b.times(), [(pid, 50)]);
        b.probe.set(pid, |i| i.start = (8, 0));
        b.book.sweep_at(0);
        b.book.sweep_at(OWNER_EXIT_GRACE_MS + 1);
        assert_eq!(b.on_disk(), None);
    }

    #[test]
    fn boot_load_keeps_files_of_existing_tabs_and_drops_orphans() {
        let b = Book::new();
        let pid = b.probe.chain(1, (5, 0));
        b.accept(pi(pid, 50));
        let orphan = TerminalId("gone".into());
        store::save(b.book.dir(), &orphan, &b.on_disk().unwrap()).unwrap();

        let rebooted = ResumeBook::with_probe(b._tmp.path(), b.probe.clone());
        rebooted.load(|id| id == &b.id);
        let left: Vec<_> = store::load_all(b.book.dir())
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(left, std::slice::from_ref(&b.id));
        b.probe.kill(pid);
        rebooted.sweep_at(0);
        rebooted.sweep_at(OWNER_EXIT_GRACE_MS + 1);
        assert_eq!(b.times(), [(pid, 50)], "a Pending entry is never probed");
    }
    fn pending(b: &Book, records: Vec<StoredRecord>) -> ResumeBook {
        store::save(b.book.dir(), &b.id, &TerminalFile { records }).unwrap();
        let rebooted = ResumeBook::with_probe(b._tmp.path(), b.probe.clone());
        rebooted.load(|_| true);
        rebooted
    }

    fn stored(depth: u8, argv: Vec<String>, cwd: &Path, cwd_from_report: bool) -> StoredRecord {
        StoredRecord {
            owner_pid: LEADER + u32::from(depth),
            owner_start: (5, 0),
            depth,
            uid: uid(),
            reported_argv: argv,
            cwd: cwd.to_path_buf(),
            cwd_from_report,
            accepted_time: 10,
            owner_exited_at: None,
        }
    }

    fn pi_session(uuid: &str) -> Vec<String> {
        vec!["pi".into(), "--session".into(), uuid.into()]
    }

    #[test]
    fn a_pending_record_launches_once_from_its_shallowest_owner() {
        let b = Book::new();
        let cwd = std::fs::canonicalize(b._tmp.path()).unwrap();
        let other = "1b3f2c1d-8e9a-4b5c-9d6e-7f8a9b0c1d2e";
        let book = pending(
            &b,
            vec![
                stored(2, pi_session(other), &cwd, true),
                stored(1, pi_argv(), &cwd, true),
            ],
        );
        let (command, at) = book.take_launch(&b.id, Path::new("/")).expect("a launch");
        assert_eq!((command.argv, at), (pi_argv(), cwd));
        assert_eq!(b.on_disk(), None, "the file is spent before the spawn");
        assert_eq!(
            book.take_launch(&b.id, Path::new("/")),
            None,
            "launched once"
        );
        let restarted = ResumeBook::with_probe(b._tmp.path(), b.probe.clone());
        restarted.load(|_| true);
        assert_eq!(
            restarted.take_launch(&b.id, Path::new("/")),
            None,
            "after a restart"
        );
    }

    #[test]
    fn a_missing_probed_cwd_falls_back_to_the_worktree_path() {
        let b = Book::new();
        let gone = b._tmp.path().join("gone");
        let book = pending(&b, vec![stored(1, pi_argv(), &gone, false)]);
        let worktree = std::fs::canonicalize(b._tmp.path()).unwrap();
        let (_, at) = book.take_launch(&b.id, &worktree).expect("a launch");
        assert_eq!(at, worktree);
    }

    #[test]
    fn an_unlaunchable_pending_record_gives_a_bare_shell_and_is_still_spent() {
        for (case, record) in [
            (
                "reported cwd gone",
                stored(1, pi_argv(), Path::new("/nonexistent/nebula-gone"), true),
            ),
            (
                "trust rule removed since save",
                stored(1, vec![TOOL.into()], Path::new("/"), true),
            ),
            (
                "uid mismatch",
                StoredRecord {
                    uid: uid() + 1,
                    ..stored(1, pi_argv(), Path::new("/"), true)
                },
            ),
        ] {
            let b = Book::new();
            let rules = b._tmp.path().join("resume.json");
            std::fs::write(&rules, format!(r#"{{"rules":[{{"program":"{TOOL}"}}]}}"#)).unwrap();
            let book = pending(&b, vec![record]);
            std::fs::remove_file(&rules).unwrap();
            assert_eq!(book.take_launch(&b.id, b._tmp.path()), None, "{case}");
            assert_eq!(b.on_disk(), None, "{case}: the file is spent");
        }
    }

    #[test]
    fn a_user_rule_still_in_place_launches() {
        let b = Book::new();
        std::fs::write(
            b._tmp.path().join("resume.json"),
            format!(r#"{{"rules":[{{"program":"{TOOL}"}}]}}"#),
        )
        .unwrap();
        let cwd = std::fs::canonicalize(b._tmp.path()).unwrap();
        let book = pending(&b, vec![stored(1, vec![TOOL.into()], &cwd, true)]);
        let (command, _) = book.take_launch(&b.id, &cwd).expect("a launch");
        assert_eq!(command.argv, [TOOL]);
    }

    #[test]
    fn a_report_replacing_a_pending_entry_unlinks_the_preboot_file() {
        let b = Book::new();
        let pid = b.probe.chain(1, (5, 0));
        let book = pending(&b, vec![stored(1, pi_argv(), b._tmp.path(), true)]);
        book.accept(
            &b.id,
            report(pid, 50, Ok(ReportBody::Clear)),
            LEADER,
            b._tmp.path(),
            || true,
        );
        assert_eq!(b.on_disk(), None);
    }

    #[test]
    fn a_symlinked_cwd_is_judged_where_it_points() {
        let b = Book::new();
        let base = std::fs::canonicalize(b._tmp.path()).unwrap();
        let allowed = base.join("allowed");
        let outside = base.join("outside");
        std::fs::create_dir(&allowed).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let link = allowed.join("proj");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        std::fs::write(
            b._tmp.path().join("resume.json"),
            format!(
                r#"{{"rules":[{{"program":"{TOOL}","dirs":["{}"]}}]}}"#,
                allowed.display()
            ),
        )
        .unwrap();
        let book = pending(&b, vec![stored(1, vec![TOOL.into()], &link, true)]);
        assert_eq!(book.take_launch(&b.id, &base), None);
    }

    #[test]
    fn a_live_record_survives_a_reattach_and_is_swept_once_its_owner_exits() {
        let b = Book::new();
        let pid = b.probe.chain(1, (5, 0));
        b.accept(pi(pid, 50));
        assert_eq!(b.book.take_launch(&b.id, b._tmp.path()), None);
        assert_eq!(b.times(), [(pid, 50)], "a re-attach leaves the live record");
        b.probe.kill(pid);
        b.book.sweep_at(0);
        b.book.sweep_at(OWNER_EXIT_GRACE_MS + 1);
        assert_eq!(b.on_disk(), None, "swept after the grace");
        let restarted = ResumeBook::with_probe(b._tmp.path(), b.probe.clone());
        restarted.load(|_| true);
        assert_eq!(restarted.take_launch(&b.id, b._tmp.path()), None);
    }
}
