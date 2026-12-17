use crate::atom::{AtomErrorCode, AtomOp, AtomReceipt};
use crate::coord::RectNorm;
use crate::device::DeviceProfile;
use serde::{Deserialize, Serialize};

/// Deployment mode reported in `session_ready`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployMode {
    Local,
    Remote,
}

/// Explicit terminal outcome required to close every SSE task stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalOutcome {
    Completed,
    Failed,
    Cancelled,
    Stagnated,
}

/// Standard SSE event stream contract (`docs/01-architecture-design.md` §8.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum SseEvent {
    SessionReady {
        session_id: String,
        device_profile: DeviceProfile,
        deploy_mode: DeployMode,
    },
    FrameDelta {
        frame_seq: u64,
        ts_ms: u64,
        is_keyframe: bool,
        changed_ratio: f32,
        dirty_rects: Vec<RectNorm>,
    },
    ActionPlanned {
        step: u32,
        atoms: Vec<AtomOp>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw_macro: Option<String>,
    },
    ActionExecuted {
        step: u32,
        receipts: Vec<AtomReceipt>,
        elapsed_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        foreground_app: Option<String>,
    },
    UsageUpdate {
        prompt_tokens: u64,
        prompt_cache_hit_tokens: u64,
        completion_tokens: u64,
        ttft_ms: u64,
    },
    TaskCompleted {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        total_steps: u32,
        total_elapsed_ms: u64,
    },
    TaskFailed {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<AtomErrorCode>,
        total_steps: u32,
        total_elapsed_ms: u64,
    },
    TaskCancelled {
        reason: String,
        total_steps: u32,
        total_elapsed_ms: u64,
    },
    TaskStagnated {
        reason: String,
        total_steps: u32,
        total_elapsed_ms: u64,
    },
}

impl SseEvent {
    pub const fn terminal_outcome(&self) -> Option<TerminalOutcome> {
        match self {
            Self::TaskCompleted { .. } => Some(TerminalOutcome::Completed),
            Self::TaskFailed { .. } => Some(TerminalOutcome::Failed),
            Self::TaskCancelled { .. } => Some(TerminalOutcome::Cancelled),
            Self::TaskStagnated { .. } => Some(TerminalOutcome::Stagnated),
            Self::SessionReady { .. }
            | Self::FrameDelta { .. }
            | Self::ActionPlanned { .. }
            | Self::ActionExecuted { .. }
            | Self::UsageUpdate { .. } => None,
        }
    }

    pub const fn is_terminal(&self) -> bool {
        self.terminal_outcome().is_some()
    }
}
