use crate::registry::Daemon;
use nebula_core::heartbeat::{HeartbeatReport, NetworkState};
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::time::{sleep, timeout};

const SLEEP_THRESHOLD: Duration = Duration::from_secs(60);
const PENDING_SLEEP_TOLERANCE: Duration = Duration::from_secs(5);
const PROBE_ADDRS: [&str; 2] = ["api.anthropic.com:443", "api.openai.com:443"];
const MAX_GAP_FILE_BYTES: u64 = 32;

struct Timing {
    period: Duration,
    confirm: Duration,
    budget: Duration,
    attempt: Duration,
    backoff: Duration,
    backoff_cap: Duration,
}

const PRODUCTION: Timing = Timing {
    period: Duration::from_secs(15),
    confirm: Duration::from_secs(90),
    budget: Duration::from_secs(120),
    attempt: Duration::from_secs(3),
    backoff: Duration::from_secs(1),
    backoff_cap: Duration::from_secs(10),
};

const INJECTED_GAP: Timing = Timing {
    period: Duration::from_millis(50),
    confirm: Duration::from_millis(200),
    budget: Duration::from_secs(5),
    attempt: Duration::from_millis(500),
    backoff: Duration::from_millis(50),
    backoff_cap: Duration::from_millis(200),
};

#[derive(Clone, Copy)]
struct Sample {
    continuous: Duration,
    uptime: Duration,
}

impl Sample {
    fn slept_since(self, before: Self) -> Option<Duration> {
        let elapsed = self.continuous.checked_sub(before.continuous)?;
        let awake = self.uptime.checked_sub(before.uptime)?;
        elapsed.checked_sub(awake)
    }
}

#[cfg(target_os = "macos")]
fn sample() -> Option<Sample> {
    use nix::{libc, time::ClockId};
    let read = |id| ClockId::from_raw(id).now().ok().map(Duration::from);
    Some(Sample {
        continuous: read(libc::CLOCK_MONOTONIC_RAW)?,
        uptime: read(libc::CLOCK_UPTIME_RAW)?,
    })
}

#[cfg(not(target_os = "macos"))]
fn sample() -> Option<Sample> {
    static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    Some(Sample {
        continuous: SystemTime::now().duration_since(UNIX_EPOCH).ok()?,
        uptime: ORIGIN.get_or_init(Instant::now).elapsed(),
    })
}

#[derive(Clone, Copy)]
struct Candidate {
    slept: Duration,
    since: Duration,
}

/// Sleep gaps open a candidate wake. A maintenance wake (DarkWake) stays
/// awake well under `confirm`, so its sleep is summed into the next gap's.
struct Detector {
    confirm: Duration,
    last: Option<Sample>,
    candidate: Option<Candidate>,
}

impl Detector {
    fn new(confirm: Duration) -> Self {
        Self {
            confirm,
            last: None,
            candidate: None,
        }
    }

    fn pending(&self) -> bool {
        self.candidate.is_some()
    }

    fn observe(&mut self, now: Sample, user_idle: Option<Duration>) -> Option<Duration> {
        let last = self.last.replace(now)?;
        let threshold = if self.pending() {
            PENDING_SLEEP_TOLERANCE
        } else {
            SLEEP_THRESHOLD
        };
        if let Some(gap) = now.slept_since(last).filter(|gap| *gap > threshold) {
            let slept = self.candidate.map_or(Duration::ZERO, |c| c.slept) + gap;
            self.candidate = Some(Candidate {
                slept,
                since: last.uptime,
            });
            return None;
        }
        let candidate = self.candidate?;
        let awake = now.uptime.saturating_sub(candidate.since);
        let confirmed = awake >= self.confirm || user_idle.is_some_and(|idle| idle <= awake);
        confirmed.then(|| {
            self.candidate = None;
            candidate.slept
        })
    }
}

fn hid_idle_time(ioreg: &str) -> Option<Duration> {
    let (_, rest) = ioreg.split_once("\"HIDIdleTime\" = ")?;
    let nanos = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    nanos.parse().ok().map(Duration::from_nanos)
}

#[cfg(target_os = "macos")]
async fn user_idle() -> Option<Duration> {
    let mut ioreg = tokio::process::Command::new("/usr/sbin/ioreg");
    ioreg
        .args(["-c", "IOHIDSystem"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = timeout(Duration::from_secs(2), ioreg.output())
        .await
        .ok()?
        .ok()?;
    hid_idle_time(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(not(target_os = "macos"))]
async fn user_idle() -> Option<Duration> {
    None
}

pub(crate) struct Wake {
    pub(crate) at: SystemTime,
    pub(crate) slept: Duration,
    pub(crate) network: NetworkState,
    pub(crate) wait: Duration,
}

impl Wake {
    pub(crate) fn fill_report(self, report: &mut HeartbeatReport) {
        report.last_wake_ms = self
            .at
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_millis() as u64);
        report.sleep_duration_ms = Some(self.slept.as_millis() as u64);
        report.network_state = self.network;
        report.network_wait_ms = Some(self.wait.as_millis() as u64);
    }
}

pub(crate) async fn probe(addrs: &[String], attempt: Duration) -> bool {
    let mut connects = tokio::task::JoinSet::new();
    for addr in addrs.iter().cloned() {
        connects.spawn(async move {
            matches!(
                timeout(attempt, tokio::net::TcpStream::connect(addr)).await,
                Ok(Ok(_))
            )
        });
    }
    while let Some(connected) = connects.join_next().await {
        if connected.unwrap_or(false) {
            return true;
        }
    }
    false
}

async fn wait_for_network(addrs: &[String], timing: &Timing) {
    let mut backoff = timing.backoff;
    while !probe(addrs, timing.attempt).await {
        sleep(backoff).await;
        backoff = (2 * backoff).min(timing.backoff_cap);
    }
}

fn injected_gap_file(var: Option<OsString>) -> Option<PathBuf> {
    let path = PathBuf::from(var?);
    if std::fs::metadata(&path).is_ok_and(|m| m.is_file()) {
        return Some(path);
    }
    tracing::warn!(path = %path.display(), "NEBULA_TEST_WAKE_GAP_FILE is not a regular file; ignored");
    None
}

fn read_gap(path: &Path) -> Duration {
    let read = || -> Option<u64> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut text = String::new();
        file.take(MAX_GAP_FILE_BYTES)
            .read_to_string(&mut text)
            .ok()?;
        text.trim().parse().ok()
    };
    Duration::from_millis(read().unwrap_or(0))
}

pub(crate) fn start(daemon: Arc<Daemon>) {
    let gap_file = injected_gap_file(std::env::var_os("NEBULA_TEST_WAKE_GAP_FILE"));
    let timing = if gap_file.is_some() {
        &INJECTED_GAP
    } else {
        &PRODUCTION
    };
    let addrs = match std::env::var("NEBULA_WAKE_PROBE_ADDR") {
        Ok(addr) => vec![addr],
        Err(_) => PROBE_ADDRS.map(String::from).to_vec(),
    };
    let read = move || {
        let mut value = sample()?;
        if let Some(path) = &gap_file {
            value.continuous = value.continuous.checked_add(read_gap(path))?;
        }
        Some(value)
    };
    tokio::spawn(async move {
        let mut detector = Detector::new(timing.confirm);
        loop {
            if let Some(now) = read() {
                let idle = if detector.pending() {
                    user_idle().await
                } else {
                    None
                };
                if let Some(slept) = detector.observe(now, idle) {
                    let at = SystemTime::now();
                    let start = Instant::now();
                    let network = tokio::select! {
                        _ = daemon.shutdown.cancelled() => return,
                        probe = timeout(timing.budget, wait_for_network(&addrs, timing)) => match probe {
                            Ok(()) => NetworkState::Reachable,
                            Err(_) => NetworkState::Unreachable,
                        },
                    };
                    daemon.heartbeat.wake(Wake {
                        at,
                        slept,
                        network,
                        wait: start.elapsed(),
                    });
                }
            }
            tokio::select! {
                _ = daemon.shutdown.cancelled() => return,
                _ = sleep(timing.period) => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    enum Step {
        Awake(u64),
        Asleep(u64),
    }

    fn wakes(steps: &[Step], user_idle: Option<Duration>) -> Vec<Duration> {
        let period = PRODUCTION.period.as_secs();
        let mut detector = Detector::new(PRODUCTION.confirm);
        let (mut continuous, mut uptime) = (1_000, 100);
        let mut found = Vec::new();
        let mut feed = |continuous, uptime| {
            let now = Sample {
                continuous: Duration::from_secs(continuous),
                uptime: Duration::from_secs(uptime),
            };
            found.extend(detector.observe(now, user_idle));
        };
        feed(continuous, uptime);
        for step in steps {
            match *step {
                Step::Asleep(secs) => continuous += secs,
                Step::Awake(secs) => {
                    for _ in 0..secs / period {
                        continuous += period;
                        uptime += period;
                        feed(continuous, uptime);
                    }
                }
            }
        }
        found
    }

    #[test]
    fn one_sleep_gap_yields_one_wake() {
        use Step::*;
        let night = [Awake(30), Asleep(300), Awake(120)];
        assert_eq!(wakes(&night, None), [Duration::from_secs(300)]);
        assert_eq!(
            wakes(&[Asleep(60), Awake(120)], None),
            [],
            "60 s is not sleep"
        );
        let mut detector = Detector::new(PRODUCTION.confirm);
        for (continuous, uptime) in [(500, 10), (400, 25), (415, 40)] {
            let now = Sample {
                continuous: Duration::from_secs(continuous),
                uptime: Duration::from_secs(uptime),
            };
            assert_eq!(detector.observe(now, None), None, "backward reading");
        }
    }

    #[test]
    fn dark_wakes_sum_into_one_wake() {
        use Step::*;
        let mut night = vec![Awake(60)];
        for _ in 0..3 {
            night.extend([Asleep(600), Awake(45)]);
        }
        night.extend([Asleep(600), Awake(120)]);
        assert_eq!(wakes(&night, None), [Duration::from_secs(2_400)]);
        night.truncate(night.len() - 1);
        night.push(Awake(45));
        assert_eq!(wakes(&night, None), [], "no awake window reached 90 s");
    }

    #[test]
    fn short_sleeps_restart_the_pending_wake_and_add_to_its_sleep() {
        use Step::*;
        let mut night = vec![Asleep(600), Awake(45)];
        for _ in 0..3 {
            night.extend([Asleep(30), Awake(45)]);
        }
        assert_eq!(wakes(&night, None), []);
        night.push(Awake(45));
        assert_eq!(wakes(&night, None), [Duration::from_secs(690)]);
    }

    #[test]
    fn key_at_wake_confirms_on_the_second_sample_without_more_input() {
        let mut detector = Detector::new(PRODUCTION.confirm);
        let sample = |continuous, uptime| Sample {
            continuous: Duration::from_secs(continuous),
            uptime: Duration::from_secs(uptime),
        };
        assert_eq!(detector.observe(sample(1000, 100), None), None);
        assert_eq!(detector.observe(sample(1610, 110), None), None);
        assert_eq!(
            detector.observe(sample(1625, 125), Some(Duration::from_secs(25))),
            Some(Duration::from_secs(600))
        );
    }

    #[test]
    fn user_activity_confirms_a_wake_early() {
        use Step::*;
        let night = [Asleep(600), Awake(30)];
        let active = Some(Duration::from_secs(2));
        assert_eq!(wakes(&night, active), [Duration::from_secs(600)]);
        let away = Some(Duration::from_secs(4_000));
        assert_eq!(wakes(&night, away), []);
        let ioreg = "    | | |   \"HIDIdleTime\" = 2243052122458\n";
        assert_eq!(
            hid_idle_time(ioreg),
            Some(Duration::from_nanos(2_243_052_122_458))
        );
    }

    #[test]
    fn gap_file_hook_needs_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sleep-ms");
        std::fs::write(&file, "0").unwrap();
        assert_eq!(injected_gap_file(None), None);
        assert_eq!(injected_gap_file(Some("".into())), None);
        assert_eq!(
            injected_gap_file(Some(dir.path().join("missing").into())),
            None
        );
        assert_eq!(injected_gap_file(Some(dir.path().into())), None);
        assert_eq!(injected_gap_file(Some(file.clone().into())), Some(file));
    }

    #[test]
    fn gap_file_read_is_bounded_and_never_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(read_gap(&fifo)));
        let gap = rx.recv_timeout(Duration::from_secs(2));
        assert_eq!(
            gap,
            Ok(Duration::ZERO),
            "a FIFO without a writer blocked the read"
        );
        let file = dir.path().join("sleep-ms");
        std::fs::write(&file, "300000\n").unwrap();
        assert_eq!(read_gap(&file), Duration::from_secs(300));
        std::fs::write(&file, format!("1{}", "0".repeat(64))).unwrap();
        assert_eq!(read_gap(&file), Duration::ZERO, "oversized content");
    }
}
