//! Cached local orchestration status. All timestamps are Unix milliseconds.

use crate::{AgentId, AgentStatus, ProjectId};
use serde::{Deserialize, Serialize};

/// The most recent completed pass. Before boot discovery, pass_count is zero.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HeartbeatReport {
    /// Completed passes since daemon startup.
    pub pass_count: u64,
    /// Completion time of the last pass, absent until the boot pass finishes.
    pub last_pass_ms: Option<u64>,
    /// Elapsed time spent on the latest pass, in milliseconds.
    pub duration_ms: u64,
    /// Reason that scheduled the latest completed pass.
    pub last_trigger: Option<TriggerReason>,
    /// One observation per canonical checkpoint path on this host.
    pub checkpoints: Vec<Checkpoint>,
    /// Discovery failures include the path that could not be inspected.
    pub errors: Vec<String>,
    /// Time of the latest detected system wake.
    pub last_wake_ms: Option<u64>,
    /// Duration of the latest detected sleep.
    pub sleep_duration_ms: Option<u64>,
    /// Latest wake probe outcome, unknown before a probe.
    pub network_state: NetworkState,
    /// Time spent waiting for network reachability after that wake.
    pub network_wait_ms: Option<u64>,
    /// Latest interventions for live workers outside the checkpoint list.
    pub worker_actions: Vec<WorkerAction>,
    /// The daemon acts on open queues; a ticket-09 daemon's frame decodes as false.
    pub acting: bool,
}

/// What a daemon is and holds, read with `GetDaemonInfo` beside the
/// heartbeat report so that report keeps the wire shape older clients
/// decode. An older daemon closes the connection on the request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonInfo {
    /// Build id of the daemon that answered.
    pub daemon_build: String,
    /// What this daemon does, from [`CAPABILITIES`], so a client checks a
    /// behaviour instead of inferring it from a version or the wire protocol.
    pub capabilities: Vec<String>,
    /// Child outcomes not yet delivered to their lead.
    pub held_wakes: Vec<HeldWake>,
}

/// Behaviours a daemon advertises in `GetDaemonInfo`:
/// - `parent_wake`: a settled local child types one line into its lead.
/// - `relayed_wake`: so does a child settling on a relayed host.
/// - `heartbeat_actions`: the heartbeat continues, restarts and nudges the
///   sessions of open checkpoints.
/// - `lead_hold`: the idle reaper keeps a lead with a running child or a
///   queued wake.
/// - `held_wakes`: a queued wake survives a daemon restart, and a relayed
///   one waits for its host to reconnect.
/// - `silent_agents`: `GetSilentAgents` names the working sessions whose
///   screen stopped changing. Nothing acts on it.
pub const CAPABILITIES: &[&str] = &[
    "parent_wake",
    "relayed_wake",
    "heartbeat_actions",
    "lead_hold",
    "held_wakes",
    "silent_agents",
];

/// A session in the middle of a turn whose screen has not changed for a
/// while, spinner frames and counters aside. A long quiet command looks the
/// same as a hang, so this is shown and never acted on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SilentAgent {
    pub session_id: AgentId,
    /// Registered session name.
    pub session: String,
    /// The pass that first saw the current screen, so the silence is at least
    /// this old.
    pub since_ms: u64,
}

impl SilentAgent {
    /// Whole minutes without activity at `now_ms`.
    pub fn minutes(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.since_ms) / 60_000
    }
}

/// A settled child its lead has not heard about yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldWake {
    pub lead_id: AgentId,
    pub child_id: AgentId,
    /// The child's session name.
    pub child: String,
    pub status: AgentStatus,
    /// The child's project when it differs from the lead's.
    pub project: Option<String>,
    /// When the child settled.
    pub changed_at_ms: i64,
}

/// A local worker's most recent heartbeat intervention.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerAction {
    /// Local agent identity.
    pub session_id: AgentId,
    /// Registered session name.
    pub session: String,
    /// Last attempted nudge.
    pub last_action: HeartbeatAction,
}

/// Reachability seen by the latest wake probe.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkState {
    #[default]
    Unknown,
    Reachable,
    Unreachable,
}

/// What scheduled the completed scan.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerReason {
    Boot,
    Interval,
    Trigger,
    Wake,
}

/// One physical file, with ownership resolved from the local registry.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Checkpoint {
    /// Canonical path used to deduplicate aliases, lossily decoded as UTF-8.
    pub path: String,
    /// File modification time used for staleness.
    pub modified_ms: u64,
    /// Directory name immediately under the registered checkout’s .scratch.
    pub effort: String,
    /// Display name from the owning registry row.
    pub project: String,
    /// Host-local registry identity of the owner.
    pub project_id: ProjectId,
    /// Parsed header disposition, absent for an invalid first line.
    /// Readers count open queues here; `state` owns blocked and done.
    pub queue: Option<Queue>,
    /// Session selector from line two of an open checkpoint.
    pub session: Option<String>,
    /// Resolved agent identity when ownership is unambiguous.
    pub session_id: Option<AgentId>,
    /// Observed queue or session condition for this pass.
    pub state: CheckpointState,
    /// Accepted header deviations that the author can correct.
    pub warnings: Vec<String>,
    /// First observation in the current continuous idle episode.
    pub idle_since_ms: Option<u64>,
    /// Live, unarchived, running local agents spawned by this session.
    pub children_running: usize,
    /// Most recent action for this file and resolved session.
    pub last_action: Option<HeartbeatAction>,
}

impl Default for Checkpoint {
    fn default() -> Self {
        Self {
            path: String::new(),
            modified_ms: 0,
            effort: String::new(),
            project: String::new(),
            project_id: ProjectId(String::new()),
            queue: None,
            session: None,
            session_id: None,
            state: CheckpointState::default(),
            warnings: Vec::new(),
            idle_since_ms: None,
            children_running: 0,
            last_action: None,
        }
    }
}

/// The last attempted action and its observed result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatAction {
    /// Time of the action attempt.
    pub at_ms: u64,
    /// Operation attempted on behalf of the queue.
    pub kind: ActionKind,
    /// Delivery result.
    pub outcome: ActionOutcome,
    /// Consecutive attempts of this kind in the current episode, counting this one.
    pub attempts: u32,
}

/// Operation the heartbeat performs on an open queue's session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Continue,
    Restart,
    ApiNudge,
    BudgetNote,
}

/// Delivery result of an action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcome {
    Sent,
    Partial { reason: String },
    Failed { reason: String },
    Skipped { reason: String },
}

/// Disposition declared by the checkpoint's author.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Queue {
    Open,
    Blocked,
    Done,
}

/// Observed condition of a discovered checkpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointState {
    #[default]
    Busy,
    Idle,
    Dead,
    ApiError,
    NeedsFeedback,
    Stale,
    Abandoned,
    Malformed {
        reason: String,
    },
    Blocked,
    Done,
    WaitingOnChildren,
}

impl CheckpointState {
    /// Whether a session still works the queue; stale, abandoned, malformed,
    /// blocked and done rows are left behind.
    pub fn is_live(&self) -> bool {
        matches!(
            self,
            Self::Busy
                | Self::Idle
                | Self::Dead
                | Self::ApiError
                | Self::NeedsFeedback
                | Self::WaitingOnChildren
        )
    }
}

impl std::fmt::Display for CheckpointState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Busy => "busy",
            Self::Idle => "idle",
            Self::Dead => "dead",
            Self::ApiError => "api_error",
            Self::NeedsFeedback => "needs_feedback",
            Self::Stale => "stale",
            Self::Abandoned => "abandoned",
            Self::Malformed { .. } => "malformed",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::WaitingOnChildren => "waiting_on_children",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_delivery_preserves_its_reason_on_the_wire() {
        let wire = serde_json::json!({"partial": {"reason": "submission unconfirmed"}});
        let outcome: ActionOutcome = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(outcome).unwrap(), wire);
    }
}
