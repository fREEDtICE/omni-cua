//! `SessionBrain` orchestration trunk for `omni-cua`.
//!
//! Enforces:
//! - Narrow `DeviceNode` boundary (`LocalDeviceNode` / `RemoteDeviceNode` parity)
//! - L2 Prefix KV Cache `AppendOnlySession` immutability (`SealedPrefix`)
//! - `StagnationGuard` (never misreports `TaskCompleted`)
//! - `SseStreamTerminus` (every stream closes with an explicit terminal event)
//! - Secret redaction (`redact_secrets`)

pub mod device_node;
pub mod prefix_cache;
pub mod redact;
pub mod sse_guard;
pub mod stagnation;

pub use device_node::{DeviceNode, DeviceNodeError, FrameReceiver, LocalDeviceNode};
pub use prefix_cache::{AppendOnlySession, PrefixError, SealedPrefix, SessionEntry};
pub use redact::redact_secrets;
pub use sse_guard::{SseStreamTerminus, run_task_stream_with_terminus};
pub use stagnation::StagnationGuard;
