//! Pure K2 domain contracts for `omni-cua`.
//!
//! Zero OS, network, database, async-runtime, or FFI dependencies.

pub mod atom;
pub mod coord;
pub mod device;
pub mod frame;
pub mod model;
pub mod sse;

pub use atom::{AtomErrorCode, AtomOp, AtomReceipt, KeyCode, OpenTarget, PointerButton};
pub use coord::{CoordError, NormalizedCoord, RectNorm};
pub use device::{
    AppInfo, DeviceEndpoint, DeviceProfile, DisplayInfo, ForegroundInfo, InvalidRotationError,
    Rotation, ScanRequest, ScanResult, TargetOs,
};
pub use frame::{FramePacket, StreamConfig};
pub use model::{CoordSpace, ModelConfig, ModelProvider};
pub use sse::{DeployMode, SseEvent, TerminalOutcome};

/// Canonical protocol contract version locked by golden tests.
pub const PROTOCOL_VERSION: &str = "1.1";
