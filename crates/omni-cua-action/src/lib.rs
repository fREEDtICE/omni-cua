//! Independent `platform-action` layer for `omni-cua`.
//!
//! Zero dependencies on `omni-cua-capture` or `omni-cua-model`.
//! Provides `CoordMapper`, `AtomComposer`, `ActiveState` zero-stuck-keys protection,
//! and the read-only `SystemScanner` contract.

pub mod active_state;
pub mod composer;
pub mod coord_mapper;
pub mod scanner;

pub use active_state::{ActionDriver, ActionExecError, ActiveState, BatchRunner};
pub use composer::AtomComposer;
pub use coord_mapper::{CoordMapError, CoordMapper, VirtualDesktopBounds};
pub use scanner::SystemScanner;
