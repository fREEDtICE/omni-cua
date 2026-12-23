//! Resident video capture & L1 perceptual tile-diff gate for `omni-cua`.
//!
//! Zero dependencies on `omni-cua-action` or `omni-cua-model`.

mod fine_diff;
pub mod latest_frame;
pub mod macos;
pub mod pipeline;
pub mod tile_diff;

pub use latest_frame::{LatestFrameImageReader, LatestFrameSlot};
#[cfg(target_os = "macos")]
pub use macos::MacosScreenCapture;
pub use pipeline::{
    BgraFrameProcessor, CaptureError, CapturedFrame, EncodedFrameImage, FrameEncoding,
    FramePerfMetrics, IMAGE_FORMAT_ENV, SIGNATURE_HEIGHT, SIGNATURE_WIDTH,
    compute_scaled_dimensions, downsample_bgra_to_luma, encode_bgra_to_jpeg, encode_bgra_to_png,
};
pub use tile_diff::{
    TILE_COLS, TILE_ROWS, TileDiffConfig, TileDiffError, TileDiffGate, TileDiffOutput,
};
