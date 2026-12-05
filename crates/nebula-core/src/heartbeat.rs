//! Cached local orchestration status. All timestamps are Unix milliseconds.

use crate::{AgentId, ProjectId};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The most recent completed pass. Before boot discovery, pass_count is zero.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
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
    /// Latest wake probe outcome, absent before a probe.
    pub network_state: Option<String>,
    /// Time spent waiting for network reachability after that wake.
    pub network_wait_ms: Option<u64>,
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
pub struct Checkpoint {
    /// Canonical path used to deduplicate aliases.
    pub path: PathBuf,
    /// File modification time used for staleness.
    pub modified_ms: u64,
    /// Directory name immediately under the registered checkout’s .scratch.
    pub effort: String,
    /// Display name from the owning registry row.
    pub project: String,
    /// Host-local registry identity of the owner.
    pub project_id: ProjectId,
    /// Parsed header disposition, absent for an invalid first line.
    pub queue: Option<Queue>,
    /// Session selector from line two of an open checkpoint.
    pub session: Option<String>,
    /// Resolved agent identity when ownership is unambiguous.
    pub session_id: Option<AgentId>,
    /// Observed queue or session condition for this pass.
    pub state: CheckpointState,
    /// Diagnostic for a malformed checkpoint.
    pub reason: Option<String>,
    /// Accepted header deviations that the author can correct.
    pub warnings: Vec<String>,
    /// First observation in the current continuous idle episode.
    pub idle_since_ms: Option<u64>,
    /// Live, unarchived, running local agents spawned by this session.
    pub children_running: usize,
    /// Most recent action for this file and resolved session.
    pub last_action: Option<HeartbeatAction>,
}

/// The last attempted action and its observed result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HeartbeatAction {
    /// Time of the action attempt.
    pub at_ms: u64,
    /// Operation attempted on behalf of the queue.
    pub action: String,
    /// Delivery result, including a failure reason when applicable.
    pub outcome: String,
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointState {
    Busy,
    Idle,
    Dead,
    ApiError,
    NeedsFeedback,
    Stale,
    Abandoned,
    Malformed,
    Blocked,
    Done,
    WaitingOnChildren,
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
            Self::Malformed => "malformed",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::WaitingOnChildren => "waiting_on_children",
        })
    }
}
