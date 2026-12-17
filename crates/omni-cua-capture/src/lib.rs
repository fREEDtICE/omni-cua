//! Resident video capture & L1 perceptual tile-diff gate for `omni-cua`.
//!
//! Zero dependencies on `omni-cua-action` or `omni-cua-model`.

pub mod latest_frame;
pub mod tile_diff;

pub use latest_frame::LatestFrameSlot;
pub use tile_diff::{
    TILE_COLS, TILE_ROWS, TileDiffConfig, TileDiffError, TileDiffGate, TileDiffOutput,
};
