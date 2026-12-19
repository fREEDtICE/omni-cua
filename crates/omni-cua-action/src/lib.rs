//! Independent `platform-action` layer for `omni-cua`.
//!
//! Zero dependencies on `omni-cua-capture` or `omni-cua-model`.
//! Provides `CoordMapper`, `AtomComposer`, `ActiveState` zero-stuck-keys protection,
//! the read-only `SystemScanner` contract, and native OS backends (starting with macOS).

pub mod active_state;
pub mod composer;
pub mod coord_mapper;
pub mod macos;
pub mod scanner;

pub use active_state::{ActionDriver, ActionExecError, ActiveState, BatchRunner};
pub use composer::AtomComposer;
pub use coord_mapper::{
    CoordMapError, CoordMapper, VirtualDesktopBounds, display_for_logical_rect,
};
#[cfg(target_os = "macos")]
pub use macos::{MacosActionDriver, MacosSystemScanner};
pub use scanner::SystemScanner;
