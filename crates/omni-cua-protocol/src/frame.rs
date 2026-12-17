use crate::coord::RectNorm;
use serde::{Deserialize, Serialize};

/// Configuration for subscribing to the resident device video frame stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamConfig {
    pub target_fps: u16,
    pub diff_threshold: f32,
    pub keyframe_ratio_threshold: f32,
    pub max_long_edge: u32,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            target_fps: 30,
            diff_threshold: 0.0025,
            keyframe_ratio_threshold: 0.35,
            max_long_edge: 1280,
        }
    }
}

/// Incremental frame metadata packet carrying both L1 diff and L3 ViT-patch reserved fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FramePacket {
    pub frame_seq: u64,
    pub ts_ms: u64,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub changed_ratio: f32,
    #[serde(default)]
    pub dirty_rects: Vec<RectNorm>,
}
