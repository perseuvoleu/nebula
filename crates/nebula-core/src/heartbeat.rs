//! Cached local orchestration status. All timestamps are Unix milliseconds.

use crate::{AgentId, ProjectId};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The most recent completed pass. Before boot discovery, pass_count is zero.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HeartbeatReport {
    pub pass_count: u64,
    pub last_pass_ms: Option<u64>,
    pub duration_ms: u64,
    pub last_trigger: Option<TriggerReason>,
    pub checkpoints: Vec<Checkpoint>,
    /// Discovery failures include the path that could not be inspected.
    pub errors: Vec<String>,
    pub last_wake_ms: Option<u64>,
    pub sleep_duration_ms: Option<u64>,
    pub network_state: Option<String>,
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
    pub path: PathBuf,
    pub modified_ms: u64,
    pub effort: String,
    pub project: String,
    pub project_id: ProjectId,
    pub queue: Option<Queue>,
    pub session: Option<String>,
    pub session_id: Option<AgentId>,
    pub state: CheckpointState,
    pub reason: Option<String>,
    pub warnings: Vec<String>,
    pub idle_since_ms: Option<u64>,
    pub children_running: usize,
    pub last_action: Option<HeartbeatAction>,
}

/// The last attempted action and its observed result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HeartbeatAction {
    pub at_ms: u64,
    pub action: String,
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
