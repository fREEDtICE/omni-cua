//! `SessionBrain` orchestration trunk for `omni-cua`.
//!
//! Enforces:
//! - Narrow `DeviceNode` boundary (`LocalDeviceNode` / `RemoteDeviceNode` parity)
//! - L2 Prefix KV Cache `AppendOnlySession` immutability (`SealedPrefix`)
//! - `StagnationGuard` (never misreports `TaskCompleted`)
//! - `SseStreamTerminus` (every stream closes with an explicit terminal event)
//! - Single-trunk `SessionBrain` execute-while-streaming + HTTP/SSE API (`docs/01` §8)
//! - Secret redaction (`redact_secrets`)

mod archive;
pub mod commands;
mod completion;
pub mod config;
pub mod device_node;
mod display_switch;
mod frame_wait;
pub mod http_server;
pub mod mcp_server;
mod model_protocol;
pub mod perf_trace;
mod planner;
mod playbook;
pub mod prefix_cache;
pub mod remote_node;
pub mod runtime;
pub mod session_brain;
pub mod session_memory;
pub mod sse_guard;
pub mod stagnation;
pub mod steer;
mod task_context;
mod tool_dispatch;
mod tool_schema;
mod turn_runner;
mod verification;

pub use config::parse_model_config_toml;
pub use device_node::{
    DeviceNode, DeviceNodeError, FrameReceiver, LocalDeviceNode, LocalDisplayController,
};
pub use frame_wait::wait_disconnected;
pub use http_server::{
    DeviceFactory, DeviceFactoryError, NativeDesktopDeviceFactory, build_router,
    validate_atoms_batch,
};
pub use mcp_server::{serve_mcp_io, serve_mcp_stdio};
pub use omni_cua_model::redact_secrets;
pub use perf_trace::{PERF_TRACE_ENV, PerfTracer};
pub use prefix_cache::{AppendOnlySession, PrefixError, SealedPrefix, SessionEntry};
pub use remote_node::{
    NodeAtomsRequest, NodeAtomsResponse, NodeCreateSessionRequest, NodeCreateSessionResponse,
    NodeDisplaySelectRequest, NodeDisplaysResponse, NodeErrorBody, NodeErrorKind,
    NodeFrameEnvelope, NodeLocateDisplayRequest, NodeLocateDisplayResponse, RemoteDeviceNode,
    validate_remote_node_url,
};
pub use session_brain::{SessionBrain, TaskRequest};
pub use session_memory::{ContextMode, SessionPhase, SessionStatus};
pub use sse_guard::{SseStreamTerminus, run_task_stream_with_terminus};
pub use stagnation::StagnationGuard;
pub use steer::{SteerError, SteerMode, SteerRequest, SteerResponse};
