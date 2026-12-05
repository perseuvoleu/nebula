use crate::ipc::{handshake, try_connect, IncompatibleProtocol};
use anyhow::{bail, Context, Result};
use nebula_core::codec::{read_frame, write_frame};
use nebula_core::heartbeat::{CheckpointState, HeartbeatReport, Queue};
use nebula_core::{ClientRequest, ServerEvent, PROTOCOL_VERSION};
use std::time::{SystemTime, UNIX_EPOCH};

const NO_HEARTBEAT: &str = "this daemon has no heartbeat; upgrade and restart it";

/// Print the latest completed observation on this host.
pub fn run_heartbeat_status(json: bool) -> Result<()> {
    let report = super::runtime()?.block_on(read_report())?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        print_report(&report);
    }
    Ok(())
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

fn print_report(report: &HeartbeatReport) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let label = |t: Option<u64>| {
        t.map(|ms| format!("{} ({}s ago)", ms, now.saturating_sub(ms) / 1000))
            .unwrap_or_else(|| "none".into())
    };
    let mut blocked = 0;
    let mut done = 0;
    for row in &report.checkpoints {
        match row.queue {
            Some(Queue::Open) => {
                let idle = row
                    .idle_since_ms
                    .map(|ms| format!("{}s", now.saturating_sub(ms) / 1000))
                    .unwrap_or_else(|| "-".into());
                let action = row
                    .last_action
                    .as_ref()
                    .map(|a| format!("{} {} ({})", a.action, a.outcome, label(Some(a.at_ms))))
                    .unwrap_or_else(|| "-".into());
                println!(
                    "{}/{}  {}  {}  idle for {}  last action {}",
                    row.project,
                    row.effort,
                    row.session.as_deref().unwrap_or("-"),
                    row.state,
                    idle,
                    action
                );
            }
            Some(Queue::Blocked) => blocked += 1,
            Some(Queue::Done) => done += 1,
            None => {}
        }
        for warning in &row.warnings {
            println!("warning  {}  {warning}", row.path.display());
        }
    }
    println!("blocked {blocked}  done {done}");
    for (state, name) in [
        (CheckpointState::Malformed, "malformed"),
        (CheckpointState::Stale, "stale"),
        (CheckpointState::Abandoned, "abandoned"),
    ] {
        for row in report.checkpoints.iter().filter(|r| r.state == state) {
            println!(
                "{name}  {}  {}",
                row.path.display(),
                row.reason.as_deref().unwrap_or("")
            );
        }
    }
    for error in &report.errors {
        println!("scan error  {error}");
    }
    println!(
        "last pass {}  last wake {}",
        label(report.last_pass_ms),
        label(report.last_wake_ms)
    );
}
