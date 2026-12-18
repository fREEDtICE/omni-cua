use crate::tile_diff::{TileDiffConfig, TileDiffGate};
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_protocol::{FramePacket, StreamConfig};
use std::sync::Arc;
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

/// Zero-copy encoded frame image payload paired with a K2 [`FramePacket`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrameImage {
    pub mime_type: &'static str,
    pub bytes: Arc<[u8]>,
}

/// Pure K3 wrapper pairing K2 [`FramePacket`] metadata with an optional encoded frame image
/// (keeping K2 protocol serialization & SSE `FrameDelta` lightweight).
#[derive(Debug, Clone, PartialEq)]
pub struct CapturedFrame {
    pub packet: FramePacket,
    pub image: Option<EncodedFrameImage>,
}

impl CapturedFrame {
    pub fn metadata_only(packet: FramePacket) -> Self {
        Self {
            packet,
            image: None,
        }
    }

    pub fn with_image(packet: FramePacket, image: EncodedFrameImage) -> Self {
        Self {
            packet,
            image: Some(image),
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
            let b = u32::from(bgra[off]);
            let g = u32::from(bgra[off + 1]);
            let r = u32::from(bgra[off + 2]);
            let y = ((77 * r + 150 * g + 29 * b) >> 8) as u8;
            luma.push(y);
        }
    }
    Ok(luma)
}

/// Resizes a 32-bit BGRA frame to fit within `max_long_edge` and encodes it as fast lossless PNG.
pub fn encode_bgra_to_png(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    bytes_per_row: usize,
    max_long_edge: u32,
) -> Result<(u32, u32, EncodedFrameImage), CaptureError> {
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

/// Stateful BGRA-to-`CapturedFrame` pipeline enforcing L1 stationary suppression (zero PNG
/// encoding cost on static frames), dynamic geometry reset, and deterministic capture failpoints.
#[derive(Debug)]
pub struct BgraFrameProcessor {
    stream_config: StreamConfig,
    gate: TileDiffGate,
    last_src_dims: Option<(u32, u32)>,
    next_seq: u64,
}

impl BgraFrameProcessor {
    pub fn new(stream_config: StreamConfig) -> Self {
        let diff_cfg = TileDiffConfig {
            static_ratio_threshold: stream_config.diff_threshold,
            keyframe_ratio_threshold: stream_config.keyframe_ratio_threshold,
            ..TileDiffConfig::default()
        };
        Self {
            stream_config,
            gate: TileDiffGate::new(diff_cfg),
            last_src_dims: None,
            next_seq: 0,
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
        if injected_geom_change || dims_changed {
            self.reset_gate();
        }
        let diff = self
            .gate
            .evaluate(SIGNATURE_WIDTH, SIGNATURE_HEIGHT, &luma)
            .map_err(|err| CaptureError::InvalidFrame(err.to_string()))?;
        self.last_src_dims = Some((width, height));

        if !diff.should_emit && !injected_geom_change && !dims_changed {
            return Ok(None);
        }

        let (enc_w, enc_h, image) = encode_bgra_to_png(
            bgra,
            width,
            height,
            bytes_per_row,
            self.stream_config.max_long_edge,
        )?;
        self.next_seq = self.next_seq.saturating_add(1);
        let packet = FramePacket {
            frame_seq: self.next_seq,
            ts_ms,
            width: enc_w,
            height: enc_h,
            is_keyframe: diff.is_keyframe || injected_geom_change || dims_changed,
            changed_ratio: diff.changed_ratio,
            dirty_rects: diff.dirty_rects,
        };
        Ok(Some(CapturedFrame::with_image(packet, image)))
    }

    fn reset_gate(&mut self) {
        let diff_cfg = TileDiffConfig {
            static_ratio_threshold: self.stream_config.diff_threshold,
            keyframe_ratio_threshold: self.stream_config.keyframe_ratio_threshold,
            ..TileDiffConfig::default()
        };
        self.gate = TileDiffGate::new(diff_cfg);
    }
}
