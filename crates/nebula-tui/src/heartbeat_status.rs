use crate::ipc::{handshake, try_connect, IncompatibleProtocol};
use anyhow::{bail, Context, Result};
use nebula_core::codec::{read_frame, write_frame};
use nebula_core::heartbeat::{
    ActionOutcome, CheckpointState, DaemonInfo, HeartbeatReport, NetworkState, Queue, SilentAgent,
};
use nebula_core::{AgentId, ClientRequest, ServerEvent, PROTOCOL_VERSION};
use std::collections::HashMap;
use std::fmt::Write;
use std::time::{SystemTime, UNIX_EPOCH};

const NO_HEARTBEAT: &str = "this daemon has no heartbeat; upgrade and restart it";

/// Print the latest completed observation on this host.
pub fn run_heartbeat_status(json: bool) -> Result<()> {
    let runtime = super::runtime()?;
    let report = runtime.block_on(read_report())?;
    let (info, silent) = runtime.block_on(async { tokio::join!(read_info(), read_silent()) });
    if json {
        #[derive(serde::Serialize)]
        struct Status<'a> {
            #[serde(flatten)]
            report: &'a HeartbeatReport,
            #[serde(flatten)]
            info: Option<&'a DaemonInfo>,
            #[serde(skip_serializing_if = "Option::is_none")]
            silent_agents: Option<&'a [SilentAgent]>,
        }
        let status = Status {
            report: &report,
            info: info.as_ref(),
            silent_agents: silent.as_deref(),
        };
        println!("{}", serde_json::to_string(&status)?);
    } else {
        let now = now_ms();
        print!(
            "{}",
            silent_text(silent.as_deref().unwrap_or_default(), now)
        );
        print!("{}", report_text(&report, info.as_ref(), now));
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn silent_text(silent: &[SilentAgent], now: u64) -> String {
    silent.iter().fold(String::new(), |mut out, agent| {
        let _ = writeln!(
            out,
            "silent  {} ({})  no activity for {} min",
            agent.session,
            agent.session_id,
            agent.minutes(now)
        );
        out
    })
}

/// The daemon's build, capabilities and held wakes; None on any failure,
/// a daemon that predates `GetDaemonInfo` included.
async fn read_info() -> Option<DaemonInfo> {
    match ask(ClientRequest::GetDaemonInfo { req_id: 1 }).await? {
        ServerEvent::DaemonInfo { req_id: 1, info } => Some(info),
        _ => None,
    }
}

/// None on any failure, a daemon that predates `GetSilentAgents` included.
async fn read_silent() -> Option<Vec<SilentAgent>> {
    match ask(ClientRequest::GetSilentAgents { req_id: 1 }).await? {
        ServerEvent::SilentAgents { req_id: 1, agents } => Some(agents),
        _ => None,
    }
}

/// Minutes without activity of each silent session on this machine.
pub(crate) async fn silent_minutes() -> HashMap<AgentId, u64> {
    let now = now_ms();
    let silent = read_silent().await.unwrap_or_default();
    silent
        .into_iter()
        .map(|agent| (agent.session_id.clone(), agent.minutes(now)))
        .collect()
}

/// One request on its own connection, which an older daemon closes on a
/// request it does not know.
async fn ask(request: ClientRequest) -> Option<ServerEvent> {
    let stream = try_connect(&nebula_core::paths::socket_path()).await.ok()?;
    let mut conn = handshake(stream).await.ok()?;
    write_frame(&mut conn.stream, &request).await.ok()?;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        read_frame::<ServerEvent, _>(&mut conn.stream),
    )
    .await
    .ok()?
    .ok()?
}

/// The footer's read: any failure, an older daemon included, is no report.
pub(crate) async fn footer_report() -> Option<HeartbeatReport> {
    tokio::time::timeout(std::time::Duration::from_secs(5), read_report())
        .await
        .ok()?
        .ok()
}

/// The footer's counts, taken once per report so a repaint does no scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FooterHeartbeat {
    pub live_open: usize,
    pub need_you: usize,
    pub malformed: usize,
    pub last_pass_ms: Option<u64>,
}

impl FooterHeartbeat {
    pub fn from_report(report: &HeartbeatReport) -> Option<Self> {
        let open: Vec<_> = report
            .checkpoints
            .iter()
            .filter(|c| c.queue == Some(Queue::Open) && c.state.is_live())
            .collect();
        if open.is_empty() {
            return None;
        }
        Some(Self {
            live_open: open.len(),
            need_you: open
                .iter()
                .filter(|c| c.state == CheckpointState::NeedsFeedback)
                .count(),
            malformed: report
                .checkpoints
                .iter()
                .filter(|c| matches!(c.state, CheckpointState::Malformed { .. }))
                .count(),
            last_pass_ms: report.last_pass_ms,
        })
    }
}

async fn read_report() -> Result<HeartbeatReport> {
    let stream = try_connect(&nebula_core::paths::socket_path())
        .await
        .context("connect to local daemon for heartbeat status")?;
    let mut conn = match handshake(stream).await {
        Err(e)
            if e.downcast_ref::<IncompatibleProtocol>()
                .is_some_and(|p| p.0 < PROTOCOL_VERSION) =>
        {
            bail!(NO_HEARTBEAT)
        }
        result => result?,
    };
    write_frame(
        &mut conn.stream,
        &ClientRequest::GetHeartbeatStatus { req_id: 1 },
    )
    .await?;
    match read_frame::<ServerEvent, _>(&mut conn.stream).await? {
        Some(ServerEvent::HeartbeatStatus { req_id: 1, report }) => Ok(report),
        None => bail!(NO_HEARTBEAT),
        Some(ServerEvent::Error { message, .. }) => bail!("{message}"),
        other => bail!("unexpected heartbeat reply: {other:?}"),
    }
}

fn span(ms: u64) -> String {
    let nearest = |unit: u64| (ms + unit / 2) / unit;
    match (nearest(1000), nearest(60_000)) {
        (s, _) if s < 60 => format!("{s}s"),
        (_, m) if m < 60 => format!("{m}m"),
        _ => format!("{}h", nearest(3_600_000)),
    }
}

fn clock(ms: u64) -> String {
    let secs = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return ms.to_string();
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn report_text(report: &HeartbeatReport, info: Option<&DaemonInfo>, now: u64) -> String {
    let at = |ms: u64| format!("{} ({} ago)", clock(ms), span(now.saturating_sub(ms)));
    let label = |t: Option<u64>| t.map(at).unwrap_or_else(|| "none".into());
    let mut out = String::new();
    let action_text = |a: &nebula_core::heartbeat::HeartbeatAction| {
        let kind = serde_json::to_value(a.kind).unwrap_or_default();
        let outcome = match &a.outcome {
            ActionOutcome::Sent => "sent".into(),
            ActionOutcome::Partial { reason } => format!("partial: {reason}"),
            ActionOutcome::Failed { reason } => format!("failed: {reason}"),
            ActionOutcome::Skipped { reason } => format!("skipped: {reason}"),
        };
        format!(
            "{} {outcome} x{} ({})",
            kind.as_str().unwrap_or("-"),
            a.attempts,
            at(a.at_ms)
        )
    };
    let mut blocked = 0;
    let mut done = 0;
    let mut warnings = String::new();
    for row in &report.checkpoints {
        match row.state {
            CheckpointState::Blocked => blocked += 1,
            CheckpointState::Done => done += 1,
            _ if row.queue == Some(Queue::Open) => {
                let idle = row
                    .idle_since_ms
                    .map(|ms| span(now.saturating_sub(ms)))
                    .unwrap_or_else(|| "-".into());
                let action = row
                    .last_action
                    .as_ref()
                    .map(&action_text)
                    .unwrap_or_else(|| "-".into());
                let _ = writeln!(
                    out,
                    "{}/{}  {}  {}  idle for {}  last action {}",
                    row.project,
                    row.effort,
                    row.session.as_deref().unwrap_or("-"),
                    row.state,
                    idle,
                    action
                );
            }
            _ => {}
        }
        for warning in &row.warnings {
            let _ = writeln!(warnings, "warning  {}  {warning}", row.path);
        }
    }
    out.push_str(&warnings);
    for worker in &report.worker_actions {
        let _ = writeln!(
            out,
            "worker {} ({})  last action {}",
            worker.session,
            worker.session_id,
            action_text(&worker.last_action)
        );
    }
    let _ = writeln!(out, "blocked {blocked}  done {done}");
    for name in ["malformed", "stale", "abandoned"] {
        for row in report
            .checkpoints
            .iter()
            .filter(|r| r.state.to_string() == name)
        {
            let reason = match &row.state {
                CheckpointState::Malformed { reason } => reason.as_str(),
                _ => "",
            };
            let _ = writeln!(
                out,
                "{name}  {}  mtime {}  {reason}",
                row.path,
                at(row.modified_ms)
            );
        }
    }
    for held in info.map(|i| i.held_wakes.as_slice()).unwrap_or_default() {
        let _ = writeln!(
            out,
            "held wake  lead {}  \"{}\" {} ({})",
            held.lead_id,
            held.child,
            held.status.as_str(),
            at(u64::try_from(held.changed_at_ms).unwrap_or(0)),
        );
    }
    for error in &report.errors {
        let _ = writeln!(out, "scan error  {error}");
    }
    match info {
        Some(info) => {
            let _ = writeln!(
                out,
                "daemon {}  capabilities {}",
                info.daemon_build,
                info.capabilities.join(" ")
            );
        }
        None => {
            let _ = writeln!(out, "daemon info unavailable");
        }
    }
    let _ = writeln!(
        out,
        "last pass {}  last wake {}",
        label(report.last_pass_ms),
        label(report.last_wake_ms)
    );
    if let Some(sleep) = report.sleep_duration_ms {
        let state = match report.network_state {
            NetworkState::Unknown => "unknown",
            NetworkState::Reachable => "reachable",
            NetworkState::Unreachable => "unreachable",
        };
        let _ = write!(out, "slept {}  network {state}", span(sleep));
        if let Some(wait) = report.network_wait_ms {
            let _ = write!(out, "  network wait {}", span(wait));
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nebula_core::heartbeat::Checkpoint;

    #[test]
    fn status_text_shows_clock_times_ages_and_problem_mtimes() {
        let now = 1_764_931_200_000;
        let modified_ms = now - 5 * 60_000;
        let last_pass_ms = now - 12_000;
        let report = HeartbeatReport {
            pass_count: 3,
            last_pass_ms: Some(last_pass_ms),
            checkpoints: vec![Checkpoint {
                path: "/r/.scratch/e/orchestration.md".into(),
                modified_ms,
                queue: Some(Queue::Open),
                state: CheckpointState::Malformed {
                    reason: "line 2 is Host:".into(),
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        let text = report_text(&report, None, now);
        let malformed = text
            .lines()
            .find(|l| l.starts_with("malformed"))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(malformed.contains("mtime"), "{malformed}");
        assert!(malformed.contains("(5m ago)"), "{malformed}");
        assert!(malformed.contains("line 2 is Host:"), "{malformed}");
        assert!(text.contains("(12s ago)"), "{text}");
        for raw in [modified_ms, last_pass_ms] {
            assert!(!text.contains(&raw.to_string()), "{text}");
        }
    }

    #[test]
    fn status_text_says_how_long_an_agent_has_been_silent() {
        let agent = SilentAgent {
            session_id: AgentId("01A".into()),
            session: "worker one".into(),
            since_ms: 60_000,
        };
        assert_eq!(
            silent_text(&[agent], 24 * 60_000 + 59_000),
            "silent  worker one (01A)  no activity for 23 min\n"
        );
        assert_eq!(silent_text(&[], 0), "");
    }

    #[test]
    fn status_text_names_each_held_wake_and_the_daemons_capabilities() {
        let now = 1_764_931_200_000;
        let report = HeartbeatReport::default();
        let info = DaemonInfo {
            daemon_build: "abc1234".into(),
            capabilities: vec!["parent_wake".into(), "held_wakes".into()],
            held_wakes: vec![nebula_core::heartbeat::HeldWake {
                lead_id: nebula_core::AgentId("01LEAD".into()),
                child_id: nebula_core::AgentId("01CHILD".into()),
                child: "worker one".into(),
                status: nebula_core::AgentStatus::Finished,
                project: None,
                changed_at_ms: now as i64 - 120_000,
            }],
        };
        let text = report_text(&report, Some(&info), now);
        let line = text
            .lines()
            .find(|l| l.contains("01LEAD"))
            .unwrap_or_else(|| panic!("{text}"));
        for part in ["\"worker one\"", "finished", "(2m ago)"] {
            assert!(line.contains(part), "{part}: {line}");
        }
        assert!(
            text.contains("daemon abc1234  capabilities parent_wake held_wakes"),
            "{text}"
        );
        assert!(report_text(&report, None, now).contains("daemon info unavailable"));
    }

    #[test]
    fn status_text_shows_sleep_and_network_wait_as_durations() {
        let now = 1_764_931_200_000;
        let report = HeartbeatReport {
            last_wake_ms: Some(now - 60_000),
            sleep_duration_ms: Some(8 * 3_600_000),
            network_state: NetworkState::Unreachable,
            network_wait_ms: Some(125_000),
            ..Default::default()
        };
        let text = report_text(&report, None, now);
        let line = text
            .lines()
            .find(|l| l.contains("slept"))
            .unwrap_or_else(|| panic!("{text}"));
        for part in ["8h", "network unreachable", "2m"] {
            assert!(line.contains(part), "{part}: {line}");
        }
        for raw in ["28800000", "125000"] {
            assert!(!text.contains(raw), "{text}");
        }
    }

    #[test]
    fn status_text_lists_open_rows_before_any_warning() {
        let now = 1_764_931_200_000;
        let row = |path: &str, effort: &str, state, queue, warning: Option<&str>| Checkpoint {
            path: path.into(),
            project: "repo".into(),
            effort: effort.into(),
            queue: Some(queue),
            state,
            warnings: warning.into_iter().map(String::from).collect(),
            ..Default::default()
        };
        let report = HeartbeatReport {
            checkpoints: vec![
                row(
                    "/r/a/orchestration.md",
                    "a",
                    CheckpointState::Idle,
                    Queue::Open,
                    None,
                ),
                row(
                    "/r/b/orchestration.md",
                    "b",
                    CheckpointState::Done,
                    Queue::Done,
                    Some("use done"),
                ),
                row(
                    "/r/c/orchestration.md",
                    "c",
                    CheckpointState::Idle,
                    Queue::Open,
                    None,
                ),
                row(
                    "/r/d/orchestration.md",
                    "d",
                    CheckpointState::Blocked,
                    Queue::Blocked,
                    Some("trailing text"),
                ),
                row(
                    "/r/e/orchestration.md",
                    "e",
                    CheckpointState::Idle,
                    Queue::Open,
                    None,
                ),
            ],
            ..Default::default()
        };
        let text = report_text(&report, None, now);
        let lines: Vec<&str> = text.lines().collect();
        let open: Vec<usize> = ["repo/a ", "repo/c ", "repo/e "]
            .iter()
            .map(|p| {
                lines
                    .iter()
                    .position(|l| l.starts_with(p))
                    .unwrap_or_else(|| panic!("{p}: {text}"))
            })
            .collect();
        let warnings: Vec<usize> = (0..lines.len())
            .filter(|&i| lines[i].starts_with("warning"))
            .collect();
        assert_eq!(warnings.len(), 2, "{text}");
        assert!(open.iter().max() < warnings.iter().min(), "{text}");
    }

    #[test]
    fn durations_round_to_the_nearest_unit() {
        for (ms, shown) in [
            (599_999, "10m"),
            (59_600, "1m"),
            (59_400, "59s"),
            (60_000, "1m"),
            (89_000, "1m"),
            (90_000, "2m"),
            (3_600_000, "1h"),
            (3_599_000, "1h"),
            (5_400_000, "2h"),
        ] {
            assert_eq!(span(ms), shown, "{ms} ms");
        }
    }
}
