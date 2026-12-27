//! The new daemon's half of `nebula refresh`: bring back the sessions that
//! were live in the daemon it replaces, before any client is served.

use crate::pty::PtySession;
use crate::registry::Daemon;
use nebula_core::refresh::{self, Report};
use nebula_core::{AgentId, SessionRef};
use std::sync::Arc;

/// Resume what a refresh left for this build, then hand the held wakes out.
/// Without a plan this is an ordinary boot, where sessions resume on attach.
pub(crate) async fn boot(daemon: &Arc<Daemon>) {
    let build = nebula_core::build_id::get();
    let Some(plan) = refresh::take_plan(&refresh::plan_path(), build) else {
        daemon.replay_held_wakes();
        return;
    };
    let report = resume(daemon, plan.sessions).await;
    tracing::info!(
        resumed = report.resumed.len(),
        failed = report.failed.len(),
        "refresh: sessions resumed"
    );
    if let Err(e) = refresh::write_json(&refresh::report_path(), &report) {
        tracing::warn!(error = %e, "refresh: could not leave the report");
    }
}

/// Start every session on its saved conversation. One a client attached in
/// the meantime is already back, so it is kept rather than restarted.
pub(crate) async fn resume(daemon: &Arc<Daemon>, sessions: Vec<AgentId>) -> Report {
    let d = daemon.clone();
    let resumed = tokio::task::spawn_blocking(move || {
        let mut report = Report::default();
        let mut ptys = Vec::new();
        for id in sessions {
            match d.ensure_session(&SessionRef::Agent(id.clone()), 80, 24) {
                Ok(pty) => {
                    ptys.push(pty);
                    report.resumed.push(id);
                }
                Err(e) => {
                    tracing::warn!(agent = %id, error = %format!("{e:#}"), "refresh: not resumed");
                    report.failed.push((id, format!("{e:#}")));
                }
            }
        }
        (report, ptys)
    })
    .await;
    let (report, ptys) = resumed.unwrap_or_else(|e| {
        tracing::error!(error = %e, "refresh: resuming panicked");
        Default::default()
    });
    let daemon = daemon.clone();
    tokio::spawn(async move {
        leads_at_their_prompt(&daemon, &ptys).await;
        daemon.replay_held_wakes();
    });
    report
}

/// A CLI still loading its conversation swallows a wake typed into it.
async fn leads_at_their_prompt(daemon: &Arc<Daemon>, ptys: &[Arc<PtySession>]) {
    let leads: Vec<_> = daemon.held_wakes().into_iter().map(|w| w.lead_id).collect();
    for pty in ptys {
        if matches!(&pty.sref, SessionRef::Agent(id) if leads.contains(id)) {
            daemon.wait_for_prompt(pty).await;
        }
    }
}
