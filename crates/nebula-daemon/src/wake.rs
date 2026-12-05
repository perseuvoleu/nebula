use crate::registry::Daemon;
use nebula_core::heartbeat::{HeartbeatReport, TriggerReason};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::time::{sleep, timeout};

const SLEEP_THRESHOLD: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
struct Sample {
    continuous: Duration,
    uptime: Duration,
}

impl Sample {
    fn slept_since(self, before: Self) -> Option<Duration> {
        let elapsed = self.continuous.checked_sub(before.continuous)?;
        let awake = self.uptime.checked_sub(before.uptime)?;
        let slept = elapsed.checked_sub(awake)?;
        (slept > SLEEP_THRESHOLD).then_some(slept)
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
pub(crate) struct Wake {
    at: SystemTime,
    slept: Duration,
    network: Option<(bool, Duration)>,
}

impl Wake {
    pub(crate) fn fill_report(self, report: &mut HeartbeatReport) {
        report.last_wake_ms = self
            .at
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_millis() as u64);
        report.sleep_duration_ms = Some(self.slept.as_millis() as u64);
        report.network_state = self
            .network
            .map(|(up, _)| if up { "reachable" } else { "unreachable" }.into());
        report.network_wait_ms = self.network.map(|(_, wait)| wait.as_millis() as u64);
    }
}

async fn probe(addr: &str) -> bool {
    matches!(
        timeout(Duration::from_secs(3), tokio::net::TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

async fn wait_for_network(addr: &str) {
    let mut backoff = Duration::from_secs(1);
    loop {
        if probe(addr).await {
            return;
        }
        sleep(backoff).await;
        backoff = (2 * backoff).min(Duration::from_secs(10));
    }
}

pub(crate) fn start(daemon: Arc<Daemon>) {
    let gap_file = std::env::var_os("NEBULA_TEST_WAKE_GAP_FILE");
    let (period, probe_budget) = if gap_file.is_some() {
        (Duration::from_millis(50), Duration::from_secs(3))
    } else {
        (Duration::from_secs(15), Duration::from_secs(120))
    };
    let addr =
        std::env::var("NEBULA_WAKE_PROBE_ADDR").unwrap_or_else(|_| "api.openai.com:443".into());
    let read = move || {
        let mut value = sample()?;
        if let Some(path) = &gap_file {
            let gap = std::fs::read_to_string(path)
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            value.continuous = value.continuous.checked_add(Duration::from_millis(gap))?;
        }
        Some(value)
    };
    let mut before = read();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = daemon.shutdown.cancelled() => return,
                _ = sleep(period) => {}
            }
            let now = read();
            let previous = std::mem::replace(&mut before, now);
            let Some(slept) = now.and_then(|n| n.slept_since(previous?)) else {
                continue;
            };
            let mut wake = Wake {
                at: SystemTime::now(),
                slept,
                network: None,
            };
            *daemon.heartbeat.wake.write().unwrap() = Some(wake);
            let start = Instant::now();
            let reachable = tokio::select! {
                _ = daemon.shutdown.cancelled() => return,
                probe = timeout(probe_budget, wait_for_network(&addr)) => probe.is_ok(),
            };
            wake.network = Some((reachable, start.elapsed()));
            *daemon.heartbeat.wake.write().unwrap() = Some(wake);
            daemon.heartbeat.trigger(TriggerReason::Wake);
            before = read();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_sleep_gap_yields_one_wake() {
        let sample = |continuous, uptime| Sample {
            continuous: Duration::from_secs(continuous),
            uptime: Duration::from_secs(uptime),
        };
        let samples = [
            sample(100, 10),
            sample(175, 25),
            sample(490, 40),
            sample(505, 55),
            sample(400, 70),
        ];
        let wakes: Vec<_> = samples
            .windows(2)
            .filter_map(|pair| pair[1].slept_since(pair[0]))
            .collect();
        assert_eq!(wakes, [Duration::from_secs(300)]);
    }
}
