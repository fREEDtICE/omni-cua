use crate::fine_diff::FineDiff;
use crate::tile_diff::{TileDiffConfig, TileDiffGate};
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_protocol::{FramePacket, StreamConfig};
use std::sync::Arc;
use std::time::Instant;
use thiserror::Error;

/// Canonical L1 grayscale signature grid dimensions (`docs/01-architecture-design.md` §3.1).
pub const SIGNATURE_WIDTH: usize = 64;
pub const SIGNATURE_HEIGHT: usize = 40;

/// Errors returned by resident video capture backends or pixel-processing stages.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CaptureError {
    #[error("screen capture permission denied: {0}")]
    PermissionDenied(String),
    #[error("capture device unavailable: {0}")]
    Unavailable(String),
    #[error("capture stream disconnected: {0}")]
    Disconnected(String),
    #[error("invalid capture frame geometry/buffer: {0}")]
    InvalidFrame(String),
    #[error("frame image encoding failed: {0}")]
    EncodeFailed(String),
}

/// Environment variable controlling live desktop capture image encoding (`png`, `jpeg`, or
/// `jpeg:<quality>` where quality is clamped to `30..=95`). Defaults to `png`.
pub const IMAGE_FORMAT_ENV: &str = "OMNI_CUA_IMAGE_FORMAT";

/// Image encoding format used by [`BgraFrameProcessor`] for dirty/key frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameEncoding {
    #[default]
    Png,
    Jpeg {
        quality: u8,
    },
}

impl FrameEncoding {
    /// Parses [`IMAGE_FORMAT_ENV`]: `"jpeg"` (quality 85), `"jpeg:<q>"`, or defaults to `Png`.
    pub fn from_env() -> Self {
        let Ok(raw) = std::env::var(IMAGE_FORMAT_ENV) else {
            return Self::Png;
        };
        Self::parse(&raw)
    }

    pub fn parse(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        if lower == "jpeg" || lower == "jpg" {
            return Self::Jpeg { quality: 85 };
        }
        if let Some(q_str) = lower
            .strip_prefix("jpeg:")
            .or_else(|| lower.strip_prefix("jpg:"))
            && let Ok(q) = q_str.trim().parse::<u8>()
        {
            return Self::Jpeg {
                quality: q.clamp(30, 95),
            };
        }
        Self::Png
    }
}

/// Zero-copy encoded frame image payload paired with a K2 [`FramePacket`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrameImage {
    pub mime_type: &'static str,
    pub bytes: Arc<[u8]>,
}

/// Per-frame capture pipeline micro-timings attached to K3 [`CapturedFrame`] for observability.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FramePerfMetrics {
    pub l1_diff_us: u64,
    pub encode_us: u64,
    pub dropped_static_frames: u64,
}

/// Pure K3 wrapper pairing K2 [`FramePacket`] metadata with an optional encoded frame image
/// (keeping K2 protocol serialization & SSE `FrameDelta` lightweight).
#[derive(Debug, Clone, PartialEq)]
pub struct CapturedFrame {
    pub packet: FramePacket,
    pub image: Option<EncodedFrameImage>,
    pub perf: Option<FramePerfMetrics>,
}

impl CapturedFrame {
    pub fn metadata_only(packet: FramePacket) -> Self {
        Self {
            packet,
            image: None,
            perf: None,
        }
    }

    pub fn with_image(packet: FramePacket, image: EncodedFrameImage) -> Self {
        Self {
            packet,
            image: Some(image),
            perf: None,
        }
    }

    pub fn with_image_and_perf(
        packet: FramePacket,
        image: EncodedFrameImage,
        perf: FramePerfMetrics,
    ) -> Self {
        Self {
            packet,
            image: Some(image),
            perf: Some(perf),
        }
    }
}

/// Computes aspect-preserving scaled dimensions clamped to `max_long_edge` (`docs/01` §3.1 & §7.1).
pub fn compute_scaled_dimensions(
    src_w: u32,
    src_h: u32,
    max_long_edge: u32,
) -> Result<(u32, u32), CaptureError> {
    if src_w == 0 || src_h == 0 {
        return Err(CaptureError::InvalidFrame(
            "source frame dimensions must be non-zero".to_string(),
        ));
    }
    let long_edge = src_w.max(src_h);
    if max_long_edge == 0 || long_edge <= max_long_edge {
        return Ok((src_w, src_h));
    }
    let scale = f64::from(max_long_edge) / f64::from(long_edge);
    let dst_w = ((f64::from(src_w) * scale).round() as u32)
        .max(1)
        .min(max_long_edge);
    let dst_h = ((f64::from(src_h) * scale).round() as u32)
        .max(1)
        .min(max_long_edge);
    Ok((dst_w, dst_h))
}

/// Resolves hardware capture dimensions from logical display points and optional native backing
/// pixel mode dimensions (handling Retina HiDPI and rotated displays) before clamping to
/// `max_long_edge`.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn resolve_capture_dimensions(
    logical_w: u32,
    logical_h: u32,
    mode_pixel_dims: Option<(u32, u32)>,
    mode_logical_dims: Option<(u32, u32)>,
    max_long_edge: u32,
) -> Result<(u32, u32), CaptureError> {
    if logical_w == 0 || logical_h == 0 {
        return Err(CaptureError::InvalidFrame(
            "logical display dimensions must be non-zero".to_string(),
        ));
    }
    let (src_w, src_h) = match mode_pixel_dims {
        Some((pw, ph)) if pw > 0 && ph > 0 => {
            let transposed = if logical_w == logical_h {
                false
            } else {
                let logical_landscape = logical_w > logical_h;
                let mode_logical_transposed = match mode_logical_dims {
                    Some((mw, mh)) if mw > 0 && mh > 0 && mw != mh => {
                        (mw > mh) != logical_landscape
                    }
                    _ => true,
                };
                let pixel_transposed = pw != ph && (pw > ph) != logical_landscape;
                mode_logical_transposed && pixel_transposed
            };
            if transposed { (ph, pw) } else { (pw, ph) }
        }
        _ => (logical_w, logical_h),
    };
    compute_scaled_dimensions(src_w, src_h, max_long_edge)
}

fn validate_bgra_buffer(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    bytes_per_row: usize,
) -> Result<(usize, usize), CaptureError> {
    let w = usize::try_from(src_w)
        .map_err(|_| CaptureError::InvalidFrame("frame width overflow".to_string()))?;
    let h = usize::try_from(src_h)
        .map_err(|_| CaptureError::InvalidFrame("frame height overflow".to_string()))?;
    if w == 0 || h == 0 {
        return Err(CaptureError::InvalidFrame(
            "frame dimensions must be non-zero".to_string(),
        ));
    }
    let min_row_bytes = w
        .checked_mul(4)
        .ok_or_else(|| CaptureError::InvalidFrame("row stride overflow".to_string()))?;
    if bytes_per_row < min_row_bytes {
        return Err(CaptureError::InvalidFrame(format!(
            "bytes_per_row ({bytes_per_row}) is smaller than width*4 ({min_row_bytes})"
        )));
    }
    let min_total = bytes_per_row
        .checked_mul(h)
        .ok_or_else(|| CaptureError::InvalidFrame("frame buffer size overflow".to_string()))?;
    if bgra.len() < min_total {
        return Err(CaptureError::InvalidFrame(format!(
            "BGRA buffer length ({}) is smaller than bytes_per_row*height ({min_total})",
            bgra.len()
        )));
    }
    Ok((w, h))
}

/// Downsamples a 32-bit BGRA frame (with arbitrary row stride) into a compact grayscale luma
/// signature (`dst_w × dst_h` bytes, e.g. `64×40`) for sub-millisecond L1 tile diffing.
pub fn downsample_bgra_to_luma(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    bytes_per_row: usize,
    dst_w: usize,
    dst_h: usize,
) -> Result<Vec<u8>, CaptureError> {
    let (w, h) = validate_bgra_buffer(bgra, src_w, src_h, bytes_per_row)?;
    if dst_w == 0 || dst_h == 0 {
        return Err(CaptureError::InvalidFrame(
            "luma signature dimensions must be non-zero".to_string(),
        ));
    }
    let total = dst_w
        .checked_mul(dst_h)
        .ok_or_else(|| CaptureError::InvalidFrame("luma buffer size overflow".to_string()))?;
    let mut luma = Vec::with_capacity(total);

    let sub_x = (w / dst_w).clamp(1, 4);
    let sub_y = (h / dst_h).clamp(1, 4);
    let samples = u32::try_from(sub_x * sub_y).unwrap_or(1);

    for dy in 0..dst_h {
        let y0 = (dy as u64) * (h as u64) / (dst_h as u64);
        let y1 = (((dy + 1) as u64) * (h as u64) / (dst_h as u64)).max(y0 + 1);
        let cell_h = y1 - y0;
        for dx in 0..dst_w {
            let x0 = (dx as u64) * (w as u64) / (dst_w as u64);
            let x1 = (((dx + 1) as u64) * (w as u64) / (dst_w as u64)).max(x0 + 1);
            let cell_w = x1 - x0;
            let mut sum: u32 = 0;
            for sy_i in 0..sub_y {
                let sy =
                    usize::try_from(y0 + ((sy_i as u64) * 2 + 1) * cell_h / ((sub_y as u64) * 2))
                        .unwrap_or(h - 1)
                        .min(h - 1);
                let row_base = sy * bytes_per_row;
                for sx_i in 0..sub_x {
                    let sx = usize::try_from(
                        x0 + ((sx_i as u64) * 2 + 1) * cell_w / ((sub_x as u64) * 2),
                    )
                    .unwrap_or(w - 1)
                    .min(w - 1);
                    let off = row_base + sx * 4;
                    let b = u32::from(bgra[off]);
                    let g = u32::from(bgra[off + 1]);
                    let r = u32::from(bgra[off + 2]);
                    sum += (77 * r + 150 * g + 29 * b) >> 8;
                }
            }
            luma.push((sum / samples) as u8);
        }
    }
    Ok(luma)
}

fn extract_scaled_rgb(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    bytes_per_row: usize,
    max_long_edge: u32,
) -> Result<(u32, u32, Vec<u8>), CaptureError> {
    let (w, h) = validate_bgra_buffer(bgra, src_w, src_h, bytes_per_row)?;
    let (dst_w_u32, dst_h_u32) = compute_scaled_dimensions(src_w, src_h, max_long_edge)?;
    let dst_w = usize::try_from(dst_w_u32)
        .map_err(|_| CaptureError::InvalidFrame("scaled width overflow".to_string()))?;
    let dst_h = usize::try_from(dst_h_u32)
        .map_err(|_| CaptureError::InvalidFrame("scaled height overflow".to_string()))?;

    let rgb_len = dst_w
        .checked_mul(dst_h)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| CaptureError::InvalidFrame("RGB buffer size overflow".to_string()))?;
    let mut rgb = Vec::with_capacity(rgb_len);

    if dst_w == w && dst_h == h {
        for sy in 0..h {
            let row_base = sy * bytes_per_row;
            for sx in 0..w {
                let off = row_base + sx * 4;
                rgb.push(bgra[off + 2]);
                rgb.push(bgra[off + 1]);
                rgb.push(bgra[off]);
            }
        }
    } else {
        for dy in 0..dst_h {
            let sy = usize::try_from(((dy as u64) * 2 + 1) * (h as u64) / ((dst_h as u64) * 2))
                .unwrap_or(h - 1)
                .min(h - 1);
            let row_base = sy * bytes_per_row;
            for dx in 0..dst_w {
                let sx = usize::try_from(((dx as u64) * 2 + 1) * (w as u64) / ((dst_w as u64) * 2))
                    .unwrap_or(w - 1)
                    .min(w - 1);
                let off = row_base + sx * 4;
                rgb.push(bgra[off + 2]);
                rgb.push(bgra[off + 1]);
                rgb.push(bgra[off]);
            }
        }
    }
    Ok((dst_w_u32, dst_h_u32, rgb))
}

/// Resizes a 32-bit BGRA frame to fit within `max_long_edge` and encodes it as fast lossless PNG.
pub fn encode_bgra_to_png(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    bytes_per_row: usize,
    max_long_edge: u32,
) -> Result<(u32, u32, EncodedFrameImage), CaptureError> {
    let (dst_w_u32, dst_h_u32, rgb) =
        extract_scaled_rgb(bgra, src_w, src_h, bytes_per_row, max_long_edge)?;

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, dst_w_u32, dst_h_u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|err| CaptureError::EncodeFailed(err.to_string()))?;
        writer
            .write_image_data(&rgb)
            .map_err(|err| CaptureError::EncodeFailed(err.to_string()))?;
    }

    Ok((
        dst_w_u32,
        dst_h_u32,
        EncodedFrameImage {
            mime_type: "image/png",
            bytes: Arc::from(out),
        },
    ))
}

/// Resizes a 32-bit BGRA frame to fit within `max_long_edge` and encodes it as compact JPEG
/// (4x-5x smaller upload payload than lossless PNG for VLM inference).
pub fn encode_bgra_to_jpeg(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    bytes_per_row: usize,
    max_long_edge: u32,
    quality: u8,
) -> Result<(u32, u32, EncodedFrameImage), CaptureError> {
    let (dst_w_u32, dst_h_u32, rgb) =
        extract_scaled_rgb(bgra, src_w, src_h, bytes_per_row, max_long_edge)?;
    let w_u16 = u16::try_from(dst_w_u32)
        .map_err(|_| CaptureError::InvalidFrame("JPEG width exceeds u16::MAX".to_string()))?;
    let h_u16 = u16::try_from(dst_h_u32)
        .map_err(|_| CaptureError::InvalidFrame("JPEG height exceeds u16::MAX".to_string()))?;

    let mut out = Vec::with_capacity(rgb.len() / 8);
    let encoder = jpeg_encoder::Encoder::new(&mut out, quality.clamp(30, 95));
    encoder
        .encode(&rgb, w_u16, h_u16, jpeg_encoder::ColorType::Rgb)
        .map_err(|err| CaptureError::EncodeFailed(err.to_string()))?;

    Ok((
        dst_w_u32,
        dst_h_u32,
        EncodedFrameImage {
            mime_type: "image/jpeg",
            bytes: Arc::from(out),
        },
    ))
}

/// Stateful BGRA-to-`CapturedFrame` pipeline enforcing L1 stationary suppression (zero PNG
/// encoding cost on static frames), dynamic geometry reset, and deterministic capture failpoints.
#[derive(Debug)]
pub struct BgraFrameProcessor {
    stream_config: StreamConfig,
    subscription: std::sync::Weak<crate::latest_frame::FrameStream>,
    encoding: FrameEncoding,
    gate: TileDiffGate,
    fine: FineDiff,
    last_src_dims: Option<(u32, u32)>,
    last_max_long_edge: Option<u32>,
    next_seq: u64,
    dropped_static_since_emit: u64,
}

impl BgraFrameProcessor {
    /// Bind a resident processor to the thresholds of the active device subscription.
    pub fn for_slot(
        slot: &crate::LatestFrameSlot,
        cfg: StreamConfig,
        encoding: FrameEncoding,
    ) -> Self {
        let mut processor = Self::with_encoding(cfg, encoding);
        processor.subscription = Arc::downgrade(&slot.stream);
        processor
    }

    pub fn new(stream_config: StreamConfig) -> Self {
        Self::with_encoding(stream_config, FrameEncoding::Png)
    }

    pub fn with_encoding(stream_config: StreamConfig, encoding: FrameEncoding) -> Self {
        let diff_cfg = TileDiffConfig {
            static_ratio_threshold: stream_config.diff_threshold,
            keyframe_ratio_threshold: stream_config.keyframe_ratio_threshold,
            ..TileDiffConfig::default()
        };
        Self {
            stream_config,
            subscription: std::sync::Weak::new(),
            encoding,
            gate: TileDiffGate::new(diff_cfg),
            fine: FineDiff::default(),
            last_src_dims: None,
            last_max_long_edge: None,
            next_seq: 0,
            dropped_static_since_emit: 0,
        }
    }

    /// Processes a single incoming BGRA frame.
    ///
    /// Returns `Ok(None)` when the L1 perceptual tile gate suppresses a stationary frame (paying
    /// zero PNG encoding overhead), or `Ok(Some(CapturedFrame))` with a scaled PNG image when
    /// changed or keyframe.
    pub fn process_bgra(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        bytes_per_row: usize,
        ts_ms: u64,
    ) -> Result<Option<CapturedFrame>, CaptureError> {
        if let Some(reason) = omni_fail_point_return!(
            "capture::stream::device_disconnect",
            "simulated capture stream disconnect"
        ) {
            return Err(CaptureError::Disconnected(reason));
        }

        let diff_start = Instant::now();
        let stream = self.subscription.upgrade();
        let active = stream.as_ref().and_then(|s| s.active_config());
        // A standalone zero-threshold capture can request every video sample.
        // Task observations only advance on changes, even at zero threshold.
        let raw = active.is_none() && self.stream_config.diff_threshold == 0.0;
        let config = active.as_ref().unwrap_or(&self.stream_config);
        let max_long_edge = config.max_long_edge;
        self.gate.config.static_ratio_threshold = config.diff_threshold;
        self.gate.config.keyframe_ratio_threshold = config.keyframe_ratio_threshold;
        let luma = downsample_bgra_to_luma(
            bgra,
            width,
            height,
            bytes_per_row,
            SIGNATURE_WIDTH,
            SIGNATURE_HEIGHT,
        )?;

        let injected_geom_change = omni_fail_point_return!(
            "capture::tile_diff::unexpected_geometry_change",
            "simulated geometry change"
        )
        .is_some();

        let dims_changed = self.last_src_dims.is_some_and(|d| d != (width, height));
        let max_edge_changed = self.last_max_long_edge.is_some_and(|e| e != max_long_edge);
        if injected_geom_change || dims_changed || max_edge_changed {
            self.reset_gate();
        }
        let mut diff = self
            .gate
            .evaluate(SIGNATURE_WIDTH, SIGNATURE_HEIGHT, &luma)
            .map_err(|err| CaptureError::InvalidFrame(err.to_string()))?;
        // Check adjacent samples, not the distance to an old emitted baseline.
        // Keep the real delta and keyframe bit even when observing on demand.
        if active.is_some()
            && stream.is_some_and(|s| s.observation_due(self.gate.moved_since_previous))
            && !diff.should_emit
        {
            self.gate.record_publication(false);
            diff.should_emit = true;
        }
        self.fine.refine(
            &mut diff,
            &mut self.gate,
            bgra,
            width as usize,
            height as usize,
            bytes_per_row,
        );
        let l1_diff_us = u64::try_from(diff_start.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.last_src_dims = Some((width, height));

        if !diff.should_emit && !raw {
            self.dropped_static_since_emit = self.dropped_static_since_emit.saturating_add(1);
            return Ok(None);
        }

        let encode_start = Instant::now();
        let (enc_w, enc_h, image) = match self.encoding {
            FrameEncoding::Png => {
                encode_bgra_to_png(bgra, width, height, bytes_per_row, max_long_edge)?
            }
            FrameEncoding::Jpeg { quality } => {
                encode_bgra_to_jpeg(bgra, width, height, bytes_per_row, max_long_edge, quality)?
            }
        };
        let encode_us = u64::try_from(encode_start.elapsed().as_micros()).unwrap_or(u64::MAX);
        let dropped_static_frames = std::mem::take(&mut self.dropped_static_since_emit);
        self.last_max_long_edge = Some(max_long_edge);
        self.next_seq = self.next_seq.saturating_add(1);
        let packet = FramePacket {
            frame_seq: self.next_seq,
            ts_ms,
            width: enc_w,
            height: enc_h,
            is_keyframe: diff.is_keyframe
                || injected_geom_change
                || dims_changed
                || max_edge_changed,
            changed_ratio: diff.changed_ratio,
            dirty_rects: diff.dirty_rects,
        };
        Ok(Some(CapturedFrame::with_image_and_perf(
            packet,
            image,
            FramePerfMetrics {
                l1_diff_us,
                encode_us,
                dropped_static_frames,
            },
        )))
    }

    /// Synchronizes hardware capture parameters (`max_long_edge`, `target_fps`) after a hardware
    /// stream reconfiguration so frames arriving before `FrameSubscription::subscribe` completes
    /// encode at the new geometry without mutating idle L1 fallback diff thresholds.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn update_capture_config(
        &mut self,
        max_long_edge: u32,
        target_fps: u16,
        reset_gate: bool,
    ) {
        self.stream_config.max_long_edge = max_long_edge;
        self.stream_config.target_fps = target_fps;
        if reset_gate {
            self.reset_for_display_switch();
        }
    }

    /// Resets the L1 reference frame and tracked dimensions when hot-switching to another display,
    /// guaranteeing the very first frame from the newly active display emits as a fresh keyframe.
    pub fn reset_for_display_switch(&mut self) {
        self.last_src_dims = None;
        self.last_max_long_edge = None;
        self.reset_gate();
    }

    fn reset_gate(&mut self) {
        self.gate = TileDiffGate::new(self.gate.config.clone());
        self.fine = FineDiff::default();
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_capture_dimensions;

    #[test]
    fn retina_2x_scales_from_physical_pixels() {
        let pixel = Some((2880, 1800));
        let logical = Some((1440, 900));
        assert_eq!(
            resolve_capture_dimensions(1440, 900, pixel, logical, 1920),
            Ok((1920, 1200))
        );
        assert_eq!(
            resolve_capture_dimensions(1440, 900, pixel, logical, 0),
            Ok((2880, 1800))
        );
        assert_eq!(
            resolve_capture_dimensions(1440, 900, pixel, logical, 1280),
            Ok((1280, 800))
        );
        assert_eq!(
            resolve_capture_dimensions(1440, 900, pixel, logical, 640),
            Ok((640, 400))
        );
    }

    #[test]
    fn small_logical_retina_uses_backing_pixels_instead_of_1x_cap() {
        assert_eq!(
            resolve_capture_dimensions(1024, 640, Some((2048, 1280)), Some((1024, 640)), 1280),
            Ok((1280, 800))
        );
    }

    #[test]
    fn rotated_retina_transposes_unrotated_mode_dimensions() {
        assert_eq!(
            resolve_capture_dimensions(900, 1440, Some((2880, 1800)), Some((1440, 900)), 1920),
            Ok((1200, 1920))
        );
        assert_eq!(
            resolve_capture_dimensions(900, 1440, Some((2880, 1800)), Some((1440, 900)), 0),
            Ok((1800, 2880))
        );
        assert_eq!(
            resolve_capture_dimensions(900, 1440, Some((1800, 2880)), Some((900, 1440)), 1920),
            Ok((1200, 1920))
        );
    }

    #[test]
    fn missing_or_zero_mode_pixels_fall_back_to_logical_dimensions() {
        assert_eq!(
            resolve_capture_dimensions(1440, 900, None, Some((1440, 900)), 1920),
            Ok((1440, 900))
        );
        assert_eq!(
            resolve_capture_dimensions(1440, 900, Some((0, 1800)), Some((1440, 900)), 1280),
            Ok((1280, 800))
        );
        assert_eq!(
            resolve_capture_dimensions(1440, 900, Some((2880, 0)), Some((1440, 900)), 0),
            Ok((1440, 900))
        );
        assert!(resolve_capture_dimensions(0, 900, Some((2880, 1800)), None, 1280).is_err());
        assert!(resolve_capture_dimensions(1440, 0, None, None, 1280).is_err());
    }

    #[test]
    fn update_capture_config_applies_upscaled_max_long_edge_before_subscription_binds() {
        let mut proc = super::BgraFrameProcessor::new(omni_cua_protocol::StreamConfig::default());
        let bgra = vec![128u8; 1920 * 1200 * 4];
        let initial = proc
            .process_bgra(&bgra, 1920, 1200, 1920 * 4, 1)
            .unwrap()
            .expect("initial keyframe");
        assert_eq!((initial.packet.width, initial.packet.height), (1280, 800));

        proc.update_capture_config(1920, 30, true);
        let upscaled = proc
            .process_bgra(&bgra, 1920, 1200, 1920 * 4, 2)
            .unwrap()
            .expect("fresh keyframe after config update");
        assert!(upscaled.packet.is_keyframe);
        assert_eq!(
            (upscaled.packet.width, upscaled.packet.height),
            (1920, 1200)
        );
    }

    #[test]
    fn update_capture_config_preserves_idle_l1_suppression_and_default_thresholds() {
        let (slot, _rx0) = crate::LatestFrameSlot::new();
        let mut proc = super::BgraFrameProcessor::for_slot(
            &slot,
            omni_cua_protocol::StreamConfig::default(),
            super::FrameEncoding::Png,
        );
        let mut pixels = vec![128u8; 1280 * 800 * 4];
        assert!(
            proc.process_bgra(&pixels, 1280, 800, 1280 * 4, 1)
                .unwrap()
                .is_some()
        );

        // Even after hardware reconfig for a task with diff_threshold=0.0 or 0.05, idle capture
        // after unsubscribe keeps startup diff_threshold=0.0025 and suppresses static frames.
        proc.update_capture_config(1280, 15, false);
        assert!(
            proc.process_bgra(&pixels, 1280, 800, 1280 * 4, 2)
                .unwrap()
                .is_none(),
            "idle static frame must remain suppressed after update_capture_config"
        );

        // Paint a region larger than default 0.0025 (but smaller than 0.05) and confirm idle
        // capture still detects it at the preserved default threshold.
        for y in 0..80 {
            for x in 0..160 {
                let off = (y * 1280 + x) * 4;
                pixels[off] = 0;
                pixels[off + 1] = 0;
                pixels[off + 2] = 0;
            }
        }
        assert!(
            proc.process_bgra(&pixels, 1280, 800, 1280 * 4, 3)
                .unwrap()
                .is_some(),
            "idle visual change above default 0.0025 must still emit"
        );
    }
}
