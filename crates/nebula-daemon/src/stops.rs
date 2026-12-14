//! Programs a session registered to end when it is archived (\`nebula
//! stops\`), and the archive sweep that runs them and then ends whatever
//! still holds the session's own checkout.

use anyhow::{bail, Context, Result};
use nix::sys::signal::{kill, killpg, Signal};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const SCAN_TIMEOUT: Duration = Duration::from_secs(5);
const TERM_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    Stop,
    Keep,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopEntry {
    pub id: u32,
    pub label: String,
    pub command: String,
    pub cwd: String,
    pub kind: EntryKind,
    #[serde(default)]
    pub check_cmd: Option<String>,
    pub created_at_ms: u64,
}

/// A separate counter keeps a dropped entry's id from being handed out again.
#[derive(Debug, Default, Serialize, Deserialize)]
struct StopsFile {
    next_id: u32,
    entries: Vec<StopEntry>,
}

/// \`<data_dir>/stops/<session>.json\`, one file per session, mode 0600.
pub struct StopStore {
    dir: PathBuf,
}

impl StopStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("stops"),
        }
    }

    fn path(&self, session: &str) -> Result<PathBuf> {
        let safe = !session.is_empty()
            && session
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !safe {
            bail!("{session:?} is not a session id");
        }
        Ok(self.dir.join(format!("{session}.json")))
    }

    fn load(&self, session: &str) -> Result<StopsFile> {
        let path = self.path(session)?;
        match std::fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(StopsFile::default()),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    fn save(&self, session: &str, file: &StopsFile) -> Result<()> {
        let path = self.path(session)?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .with_context(|| format!("create {}", self.dir.display()))?;
        let tmp = path.with_extension("json.tmp");
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("write {}", tmp.display()))?;
        out.write_all(&serde_json::to_vec_pretty(file)?)?;
        out.sync_all()?;
        std::fs::rename(&tmp, &path).with_context(|| format!("write {}", path.display()))?;
        Ok(())
    }

    fn add(&self, session: &str, mut entry: StopEntry) -> Result<StopEntry> {
        let mut file = self.load(session)?;
        file.next_id = file.next_id.max(1);
        entry.id = file.next_id;
        file.next_id += 1;
        file.entries.push(entry.clone());
        self.save(session, &file)?;
        Ok(entry)
    }

    pub fn add_stop(
        &self,
        session: &str,
        label: &str,
        command: &str,
        cwd: &str,
    ) -> Result<StopEntry> {
        self.add(
            session,
            new_entry(EntryKind::Stop, label, command, cwd, None),
        )
    }

    pub fn add_keep(
        &self,
        session: &str,
        label: &str,
        command: &str,
        cwd: &str,
        check_cmd: Option<String>,
    ) -> Result<StopEntry> {
        self.add(
            session,
            new_entry(EntryKind::Keep, label, command, cwd, check_cmd),
        )
    }

    /// False when the session has no entry \`id\`.
    pub fn drop_entry(&self, session: &str, id: u32) -> Result<bool> {
        let mut file = self.load(session)?;
        let before = file.entries.len();
        file.entries.retain(|e| e.id != id);
        if file.entries.len() == before {
            return Ok(false);
        }
        self.save(session, &file)?;
        Ok(true)
    }

    pub fn list_entries(&self, session: &str) -> Result<Vec<StopEntry>> {
        Ok(self.load(session)?.entries)
    }

    /// Runs the session's stops newest first, and its keeps too unless the
    /// session finished its work; only entries that failed stay in the file.
    pub fn run_entries(&self, session: &str, finished: bool) -> Result<Vec<EntryOutcome>> {
        let mut file = self.load(session)?;
        let (mut due, mut remaining): (Vec<_>, Vec<_>) = std::mem::take(&mut file.entries)
            .into_iter()
            .partition(|e| e.kind == EntryKind::Stop || !finished);
        due.sort_by(|a, b| b.id.cmp(&a.id));
        let mut outcomes = Vec::new();
        for entry in due {
            let result = run_command(&entry.command, Path::new(&entry.cwd), STOP_TIMEOUT);
            if result.is_err() {
                remaining.push(entry.clone());
            }
            outcomes.push(EntryOutcome { entry, result });
        }
        if outcomes.is_empty() {
            return Ok(outcomes);
        }
        remaining.sort_by_key(|e| e.id);
        file.entries = remaining;
        if file.entries.is_empty() {
            let _ = std::fs::remove_file(self.path(session)?);
        } else {
            self.save(session, &file)?;
        }
        Ok(outcomes)
    }
}

fn new_entry(
    kind: EntryKind,
    label: &str,
    command: &str,
    cwd: &str,
    check_cmd: Option<String>,
) -> StopEntry {
    StopEntry {
        id: 0,
        label: label.to_string(),
        command: command.to_string(),
        cwd: cwd.to_string(),
        kind,
        check_cmd,
        created_at_ms: epoch_ms() as u64,
    }
}

fn epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// One shell command line from argv: a single argument is taken as a
/// command line already, several are quoted where the shell would split them.
pub fn command_line(args: &[String]) -> String {
    if let [one] = args {
        return one.clone();
    }
    args.iter()
        .map(|a| {
            let plain = !a.is_empty()
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c));
            if plain {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug)]
pub struct EntryOutcome {
    pub entry: StopEntry,
    pub result: std::result::Result<(), String>,
}

/// \`sh -c\` in its own process group, so a timeout ends everything it started.
fn run_command(command: &str, cwd: &Path, timeout: Duration) -> std::result::Result<(), String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("could not start: {e}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("exited with {status}")),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = killpg(Pid::from_raw(child.id() as i32), Signal::SIGKILL);
                let _ = child.wait();
                return Err(format!("did not finish in {}s", timeout.as_secs()));
            }
            Err(e) => return Err(format!("could not wait: {e}")),
        }
    }
}

/// A process found holding the checkout, with the start time \`ps\` gave
/// for it; a PID whose start time no longer matches was recycled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: i32,
    pub started: String,
}

/// Runs \`program\` with a deadline, returning its stdout whatever its exit code.
fn output_within(program: &mut Command, timeout: Duration) -> Result<String> {
    let mut child = program
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = child.stdout.take().context("no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let deadline = Instant::now() + timeout;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(reader.join().unwrap_or_default())
}

/// PID → (elapsed seconds, lstart) for each PID that still exists.
fn process_starts(pids: &[i32]) -> Result<Vec<(i32, u64, String)>> {
    if pids.is_empty() {
        return Ok(Vec::new());
    }
    let list = pids
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let out = output_within(
        Command::new("ps").args(["-o", "pid=,etime=,lstart=", "-p", &list]),
        SCAN_TIMEOUT,
    )?;
    Ok(out
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            let elapsed = parse_etime(words.next()?)?;
            let started = words.collect::<Vec<_>>().join(" ");
            (!started.is_empty()).then_some((pid, elapsed, started))
        })
        .collect())
}

/// \`ps\`'s \`[[dd-]hh:]mm:ss\`.
fn parse_etime(s: &str) -> Option<u64> {
    let (days, rest) = match s.split_once('-') {
        Some((d, rest)) => (d.parse::<u64>().ok()?, rest),
        None => (0, s),
    };
    let parts = rest
        .split(':')
        .map(|p| p.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    let secs = match parts.as_slice() {
        [m, s] => m * 60 + s,
        [h, m, s] => h * 3600 + m * 60 + s,
        _ => return None,
    };
    Some(days * 86_400 + secs)
}

fn start_of(pid: i32) -> Option<String> {
    process_starts(&[pid])
        .ok()?
        .into_iter()
        .next()
        .map(|(_, _, s)| s)
}

/// Signals the holder only while its PID still names the process the scan saw.
pub fn signal_if_same(holder: &Holder, signal: Signal) -> bool {
    start_of(holder.pid).as_deref() == Some(holder.started.as_str())
        && kill(Pid::from_raw(holder.pid), signal).is_ok()
}

fn parent_of(pid: i32) -> Option<i32> {
    let out = output_within(
        Command::new("ps").args(["-o", "ppid=", "-p", &pid.to_string()]),
        SCAN_TIMEOUT,
    )
    .ok()?;
    out.trim().parse().ok()
}

fn self_and_ancestors() -> HashSet<i32> {
    let mut spared = HashSet::new();
    let mut pid = std::process::id() as i32;
    while pid > 1 && spared.insert(pid) {
        match parent_of(pid) {
            Some(parent) => pid = parent,
            None => break,
        }
    }
    spared
}

/// PIDs \`lsof -F pn\` lists with a file or working directory under \`root\`.
fn pids_under(lsof: &str, root: &Path) -> HashSet<i32> {
    let mut pids = HashSet::new();
    let mut pid: Option<i32> = None;
    for line in lsof.lines() {
        match line.split_at_checked(1) {
            Some(("p", rest)) => pid = rest.parse().ok(),
            Some(("n", name)) if Path::new(name).starts_with(root) => pids.extend(pid),
            _ => {}
        }
    }
    pids
}

/// Processes holding a file or their working directory under \`root\` that
/// started after \`since_ms\`, apart from this process and its ancestors.
/// One \`lsof\` over the user's own processes, filtered here: \`lsof +D\`
/// walks the whole tree and outlasts the scan's deadline on a checkout
/// with a build directory.
pub fn holders_under(root: &Path, since_ms: i64) -> Result<Vec<Holder>> {
    let root = root
        .canonicalize()
        .with_context(|| format!("resolve {}", root.display()))?;
    let uid = nix::unistd::getuid().to_string();
    let lsof = output_within(
        Command::new("lsof").args(["-w", "-n", "-P", "-u", &uid, "-F", "pn"]),
        SCAN_TIMEOUT,
    )
    .context("lsof")?;
    let spared = self_and_ancestors();
    let mut pids: Vec<i32> = pids_under(&lsof, &root)
        .into_iter()
        .filter(|p| !spared.contains(p))
        .collect();
    pids.sort_unstable();
    let now = epoch_ms();
    // ps rounds elapsed time down to the second, so a start within the
    // session's first second could be one from just before it.
    Ok(process_starts(&pids)?
        .into_iter()
        .filter(|(_, elapsed, _)| now - (*elapsed as i64) * 1000 - 1000 >= since_ms)
        .map(|(pid, _, started)| Holder { pid, started })
        .collect())
}

/// SIGTERM, then SIGKILL after a grace period, each only to a PID that
/// still has the start time the scan read. Returns the PIDs signalled.
pub fn end_holders(holders: &[Holder]) -> Vec<i32> {
    let termed: Vec<&Holder> = holders
        .iter()
        .filter(|h| signal_if_same(h, Signal::SIGTERM))
        .collect();
    if termed.is_empty() {
        return Vec::new();
    }
    let deadline = Instant::now() + TERM_GRACE;
    while Instant::now() < deadline
        && termed
            .iter()
            .any(|h| start_of(h.pid).as_deref() == Some(h.started.as_str()))
    {
        std::thread::sleep(Duration::from_millis(100));
    }
    for holder in &termed {
        signal_if_same(holder, Signal::SIGKILL);
    }
    termed.iter().map(|h| h.pid).collect()
}

pub struct Sweep<'a> {
    pub session: &'a str,
    pub finished: bool,
    /// The session's own checkout and when the session was created; None
    /// leaves processes alone (primary checkout, a checkout other sessions
    /// still use, or an unknown start).
    pub checkout: Option<(&'a Path, i64)>,
}

#[derive(Debug, Default)]
pub struct SweepSummary {
    pub ran: Vec<EntryOutcome>,
    pub ended: Vec<i32>,
    pub errors: Vec<String>,
}

impl fmt::Display for SweepSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let failed: Vec<&str> = self
            .ran
            .iter()
            .filter(|o| o.result.is_err())
            .map(|o| o.entry.label.as_str())
            .collect();
        write!(f, "{} stops ran", self.ran.len())?;
        if !failed.is_empty() {
            write!(f, ", failed: {}", failed.join(", "))?;
        }
        write!(f, "; {} holders ended", self.ended.len())?;
        if !self.errors.is_empty() {
            write!(f, "; {}", self.errors.join("; "))?;
        }
        Ok(())
    }
}

pub fn sweep(store: &StopStore, s: &Sweep) -> SweepSummary {
    let mut summary = SweepSummary::default();
    match store.run_entries(s.session, s.finished) {
        Ok(ran) => summary.ran = ran,
        Err(e) => summary.errors.push(format!("stops: {e:#}")),
    }
    if let Some((root, since_ms)) = s.checkout {
        match holders_under(root, since_ms) {
            Ok(holders) => summary.ended = end_holders(&holders),
            Err(e) => summary.errors.push(format!("holder scan: {e:#}")),
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;

    const SID: &str = "01SESSION";

    fn store() -> (tempfile::TempDir, StopStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = StopStore::new(dir.path());
        (dir, store)
    }

    #[test]
    fn store_adds_lists_and_drops_entries_with_ids_never_reused() {
        let (dir, store) = store();
        let stop = store.add_stop(SID, "vite", "pkill vite", "/w").unwrap();
        let keep = store
            .add_keep(
                SID,
                "backup",
                "launchctl remove b",
                "/w",
                Some("launchctl list b".into()),
            )
            .unwrap();
        assert_eq!((stop.id, stop.kind), (1, EntryKind::Stop));
        assert_eq!((keep.id, keep.kind), (2, EntryKind::Keep));
        assert_eq!(
            store.list_entries(SID).unwrap(),
            vec![stop.clone(), keep.clone()]
        );

        assert!(store.drop_entry(SID, 2).unwrap());
        assert!(!store.drop_entry(SID, 2).unwrap());
        assert_eq!(store.list_entries(SID).unwrap(), vec![stop]);
        assert_eq!(store.add_stop(SID, "db", "true", "/w").unwrap().id, 3);

        let mode = std::fs::metadata(dir.path().join("stops").join(format!("{SID}.json")))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(store.list_entries("../etc").is_err());
    }

    #[test]
    fn stops_run_newest_first_in_their_folder_and_only_failures_stay() {
        let (dir, store) = store();
        let cwd = dir.path().to_str().unwrap();
        store.add_stop(SID, "a", "echo a >> log", cwd).unwrap();
        let failing = store.add_stop(SID, "broken", "exit 3", cwd).unwrap();
        store.add_stop(SID, "b", "echo b >> log", cwd).unwrap();

        let ran = store.run_entries(SID, false).unwrap();

        let order: Vec<&str> = ran.iter().map(|o| o.entry.label.as_str()).collect();
        assert_eq!(order, ["b", "broken", "a"]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("log")).unwrap(),
            "b\na\n"
        );
        assert_eq!(store.list_entries(SID).unwrap(), vec![failing]);
    }

    #[test]
    fn keeps_outlive_a_finished_session_and_are_removed_otherwise() {
        let (dir, store) = store();
        let cwd = dir.path().to_str().unwrap();
        let keep = store
            .add_keep(SID, "job", "touch removed", cwd, None)
            .unwrap();

        assert!(store.run_entries(SID, true).unwrap().is_empty());
        assert_eq!(store.list_entries(SID).unwrap(), vec![keep]);
        assert!(!dir.path().join("removed").exists());

        assert_eq!(store.run_entries(SID, false).unwrap().len(), 1);
        assert!(dir.path().join("removed").exists());
        assert!(store.list_entries(SID).unwrap().is_empty());
    }

    #[test]
    fn a_stop_past_its_deadline_is_ended_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let result = run_command("sleep 30", dir.path(), Duration::from_millis(300));
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_pid_whose_start_time_changed_is_never_signalled() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id() as i32;
        let started = start_of(pid).unwrap();

        let recycled = Holder {
            pid,
            started: "Thu Jan  1 00:00:00 1970".into(),
        };
        assert!(!signal_if_same(&recycled, Signal::SIGTERM));
        assert!(child.try_wait().unwrap().is_none());

        assert!(signal_if_same(&Holder { pid, started }, Signal::SIGTERM));
        assert_eq!(child.wait().unwrap().signal(), Some(Signal::SIGTERM as i32));
    }

    #[test]
    fn etime_parses_every_ps_shape() {
        assert_eq!(parse_etime("00:07"), Some(7));
        assert_eq!(parse_etime("01:02:03"), Some(3723));
        assert_eq!(parse_etime("2-00:00:01"), Some(172_801));
        assert_eq!(parse_etime("x"), None);
    }

    fn hold(dir: &Path) -> std::process::Child {
        let held = dir.join("held.txt");
        std::fs::write(&held, "x").unwrap();
        Command::new("sleep")
            .arg("30")
            .stdin(std::fs::File::open(held).unwrap())
            .spawn()
            .unwrap()
    }

    #[test]
    fn archive_sweep_runs_stops_then_ends_programs_holding_the_checkout() {
        let (data, store) = store();
        let checkout = tempfile::tempdir().unwrap();
        let cwd = checkout.path().to_str().unwrap();
        store.add_stop(SID, "marker", "touch stopped", cwd).unwrap();
        let mut holder = hold(checkout.path());

        let summary = sweep(
            &store,
            &Sweep {
                session: SID,
                finished: false,
                checkout: Some((checkout.path(), epoch_ms() - 60_000)),
            },
        );

        assert!(summary.errors.is_empty(), "{summary}");
        assert!(checkout.path().join("stopped").exists());
        assert_eq!(summary.ended, vec![holder.id() as i32]);
        assert!(holder.wait().unwrap().signal().is_some());
        assert!(store.list_entries(SID).unwrap().is_empty());
        drop(data);
    }

    #[test]
    fn archive_sweep_spares_programs_older_than_the_session() {
        let (_data, store) = store();
        let checkout = tempfile::tempdir().unwrap();
        let mut holder = hold(checkout.path());

        let summary = sweep(
            &store,
            &Sweep {
                session: SID,
                finished: false,
                checkout: Some((checkout.path(), epoch_ms() + 60_000)),
            },
        );

        assert!(summary.ended.is_empty(), "{summary}");
        assert!(holder.try_wait().unwrap().is_none());
        holder.kill().unwrap();
        holder.wait().unwrap();
    }
}
