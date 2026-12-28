//! Account quotas of the claude and codex CLIs, shown before a spawn. The
//! reading is `web/usage.py`, the gateway's own reader, run as a script: one
//! implementation owns the credentials, the parsing and the backoff.

use anyhow::{bail, Context, Result};
use nebula_core::{paths, AgentKind};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const READER: &str = include_str!("../../../web/usage.py");

/// A spawn waits this long. A slower read goes on without it and fills the
/// cache for the next one.
const SPAWN_WAIT: Duration = Duration::from_secs(3);
/// Past the reader's own provider deadlines (10 s claude, 12 s codex).
const READ_WAIT: Duration = Duration::from_secs(15);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Window {
    remaining_percent: f64,
    reset_at: f64,
}

/// One provider's entry: the week at the top level, as `/api/usage` has it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Quota {
    remaining_percent: Option<f64>,
    reset_at: Option<f64>,
    updated_at: Option<f64>,
    five_hour: Option<Window>,
    status: String,
    reason: Option<String>,
}

pub async fn run(json: bool) -> Result<()> {
    let text = read(reader(&["claude", "codex"]), READ_WAIT).await?;
    if json {
        println!("{}", text.trim());
        return Ok(());
    }
    for (name, quota) in parse(&text)? {
        println!("{}", line(&name, &quota, now()));
    }
    Ok(())
}

/// The quota line for a spawn of `kind`, or why there is none. Never an
/// error: a spawn does not depend on it.
pub(crate) async fn before_spawn(kind: AgentKind, host: Option<&str>) -> Option<String> {
    if std::env::var("NEBULA_QUOTA_CHECK").is_ok_and(|v| v == "0") {
        return None;
    }
    let name = match kind {
        AgentKind::Claude | AgentKind::Codex => kind.as_str(),
        _ => return None,
    };
    if let Some(host) = host {
        return Some(format!(
            "quota {name}: not checked, the session runs on {host} (ssh {host} nebula usage)"
        ));
    }
    Some(spawn_line(name, reader(&[name]), SPAWN_WAIT).await)
}

async fn spawn_line(name: &str, reader: Command, wait: Duration) -> String {
    let quota = match read(reader, wait).await {
        Ok(text) => parse(&text).and_then(|mut all| all.remove(name).context("no reading")),
        Err(why) => Err(why),
    };
    match quota {
        Ok(quota) => line(name, &quota, now()),
        Err(why) => format!("quota {name}: unavailable ({why}); spawning anyway"),
    }
}

fn reader(providers: &[&str]) -> Command {
    let mut cmd = Command::new("python3");
    cmd.args(["-I", "-c", READER])
        .arg(paths::data_dir().join("usage-cache.json"))
        .args(providers);
    cmd
}

/// The reader's stdout. On a timeout the process is left to finish.
async fn read(mut reader: Command, wait: Duration) -> Result<String> {
    let child = reader
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("python3 did not start")?;
    let Ok(out) = tokio::time::timeout(wait, child.wait_with_output()).await else {
        bail!("not read within {}s", wait.as_secs());
    };
    let out = out.context("quota reader")?;
    if !out.status.success() {
        bail!("quota reader failed");
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse(text: &str) -> Result<BTreeMap<String, Quota>> {
    serde_json::from_str(text).context("unreadable quota")
}

fn now() -> f64 {
    crate::hosts::now_ms() as f64 / 1000.0
}

fn span(seconds: f64) -> String {
    let minutes = (seconds / 60.0).ceil().max(0.0) as u64;
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

fn line(name: &str, quota: &Quota, now: f64) -> String {
    let reason = quota.reason.as_deref().unwrap_or("no reading yet");
    let (Some(week), Some(reset)) = (quota.remaining_percent, quota.reset_at) else {
        return format!("quota {name}: unavailable ({reason})");
    };
    let left = |label: &str, percent: f64, reset: f64| {
        if reset <= now {
            // The old percentage says nothing about the window that followed.
            return format!("{label} unknown (reset since the last reading)");
        }
        format!(
            "{label} {}% left (resets in {})",
            percent.floor(),
            span(reset - now)
        )
    };
    let five_hour = match &quota.five_hour {
        Some(w) => left("5h", w.remaining_percent, w.reset_at),
        None => "5h not reported".into(),
    };
    let mut out = format!("quota {name}: {five_hour} · {}", left("week", week, reset));
    if quota.status != "ok" {
        let age = quota.updated_at.map_or("?".into(), |at| span(now - at));
        out.push_str(&format!(" · stale, read {age} ago ({reason})"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(entry: serde_json::Value) -> String {
        let all = parse(&serde_json::json!({ "claude": entry }).to_string()).unwrap();
        line("claude", &all["claude"], 10_000.0)
    }

    #[test]
    fn the_line_leads_with_the_five_hour_window() {
        let entry = |five_hour: serde_json::Value| {
            serde_json::json!({"remainingPercent": 90.0, "resetAt": 10_000 + 2 * 86_400 + 3_600,
                "updatedAt": 9_990.5, "fiveHour": five_hour, "status": "ok", "reason": null})
        };
        assert_eq!(
            shown(entry(
                serde_json::json!({"remainingPercent": 19.5, "resetAt": 17_800})
            )),
            "quota claude: 5h 19% left (resets in 2h 10m) · week 90% left (resets in 2d 1h)"
        );
        assert_eq!(
            shown(entry(serde_json::Value::Null)),
            "quota claude: 5h not reported · week 90% left (resets in 2d 1h)"
        );
    }

    #[test]
    fn old_and_missing_readings_never_look_current() {
        assert_eq!(
            shown(
                serde_json::json!({"remainingPercent": 90, "resetAt": 9_000, "updatedAt": 8_800,
                "fiveHour": null, "status": "stale", "reason": "rate_limited"})
            ),
            "quota claude: 5h not reported · week unknown (reset since the last reading) \
             · stale, read 20m ago (rate_limited)"
        );
        assert_eq!(
            shown(
                serde_json::json!({"remainingPercent": null, "resetAt": null, "updatedAt": null,
                "status": "unavailable", "reason": "credentials_expired"})
            ),
            "quota claude: unavailable (credentials_expired)"
        );
    }

    #[tokio::test]
    async fn a_missing_failing_garbled_or_slow_reader_leaves_a_line_and_no_error() {
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            cmd
        };
        for (reader, why) in [
            (
                Command::new("/nonexistent/python3"),
                "python3 did not start",
            ),
            (sh("exit 1"), "quota reader failed"),
            (sh("echo oops"), "unreadable quota"),
            (sh("echo '{}'"), "no reading"),
            (sh("exec sleep 5"), "not read within 0s"),
        ] {
            let line = spawn_line("codex", reader, Duration::from_millis(300)).await;
            assert_eq!(
                line,
                format!("quota codex: unavailable ({why}); spawning anyway")
            );
        }
    }
}
