use omni_cua_protocol::RectNorm;
use std::collections::VecDeque;
use thiserror::Error;

/// Default L1 perceptual tile grid (`16 × 10 = 160` tiles, `docs/01-architecture-design.md` §3.1).
pub const TILE_COLS: usize = 16;
pub const TILE_ROWS: usize = 10;
pub(crate) const SMALL_CONTROL_MAX_THRESHOLD: f32 = 0.005;

/// Shared by the device and Runtime so an undeliverable local change cannot
/// replace the last visible reference. One luma cell per 4×4 tile suffices.
pub fn has_visual_change(changed_ratio: f32, dirty_rects: &[RectNorm], threshold: f32) -> bool {
    if changed_ratio > 0.0 && changed_ratio > threshold {
        return true;
    }
    let area: f32 = dirty_rects.iter().map(|r| r.width * r.height).sum();
    threshold <= SMALL_CONTROL_MAX_THRESHOLD
        && area > 0.0
        && changed_ratio > 0.0
        && changed_ratio / area >= 1.0 / 16.0
}

/// Errors emitted when an invalid grayscale signature buffer is fed to [`TileDiffGate`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TileDiffError {
    #[error("signature dimensions must be non-zero")]
    ZeroDimensions,
    #[error("signature byte length {actual} does not match width*height ({expected})")]
    BufferLengthMismatch { expected: usize, actual: usize },
}

/// Configuration for the L1 tile-based perceptual diff & `ui_settled` detector.
#[derive(Debug, Clone, PartialEq)]
pub struct TileDiffConfig {
    /// Minimum per-pixel grayscale delta (`0..=255`) counted as changed.
    pub pixel_delta_threshold: u8,
    /// Minimum fraction of changed pixels within a tile to mark the tile dirty.
    pub tile_dirty_fraction: f32,
    /// Global changed-pixel ratio below which the frame is suppressed as static (`docs/01`: `0.0025`).
    pub static_ratio_threshold: f32,
    /// Global changed-pixel ratio above which the frame is flagged `is_keyframe = true` (`docs/01`: `0.35`).
    pub keyframe_ratio_threshold: f32,
    /// Consecutive static frames required after motion to emit `ui_settled = true` (`docs/01`: `2`).
    pub settle_quiet_frames: u32,
}

impl Default for TileDiffConfig {
    fn default() -> Self {
        Self {
            pixel_delta_threshold: 8,
            tile_dirty_fraction: 0.05,
            static_ratio_threshold: 0.0025,
            keyframe_ratio_threshold: 0.35,
            settle_quiet_frames: 2,
        }
    }
}

/// Result of running L1 perceptual tile diff on a single incoming frame signature.
#[derive(Debug, Clone, PartialEq)]
pub struct TileDiffOutput {
    pub should_emit: bool,
    pub is_keyframe: bool,
    pub changed_ratio: f32,
    pub dirty_rects: Vec<RectNorm>,
    pub ui_settled: bool,
}

/// Stateful L1 perceptual tile-diff gate with connected-component `dirty_rects` extraction
/// and `ui_settled` quiet-frame tracking.
///
/// Maintains `reference_luma` (the last **emitted** frame, preventing gradual fade-in changes
/// from being silently swallowed across suppressed frames) separately from `prev_frame_luma`
/// (frame-to-frame quiescence for `ui_settled`).
#[derive(Debug, Clone)]
pub struct TileDiffGate {
    pub(crate) config: TileDiffConfig,
    prev_width: usize,
    prev_height: usize,
    reference_luma: Vec<u8>,
    prev_frame_luma: Vec<u8>,
    /// Even one newly moving cell can restart a bounded RGB check after a quiet interval.
    pub(crate) moved_since_previous: bool,
    saw_motion: bool,
    quiet_streak: u32,
}

impl TileDiffGate {
    /// Both coarse and RGB candidates must be deliverable under the active task's policy.
    pub(crate) fn commit(&mut self, diff: &mut TileDiffOutput, moving: bool) -> bool {
        let threshold = self.config.static_ratio_threshold;
        diff.is_keyframe = diff.changed_ratio > self.config.keyframe_ratio_threshold;
        if !diff.is_keyframe && !has_visual_change(diff.changed_ratio, &diff.dirty_rects, threshold)
        {
            return false;
        }
        diff.should_emit = true;
        self.record_publication(moving);
        true
    }

    pub(crate) fn record_publication(&mut self, moving: bool) {
        self.reference_luma.copy_from_slice(&self.prev_frame_luma);
        self.saw_motion = moving;
        self.quiet_streak = 0;
    }

    pub fn new(config: TileDiffConfig) -> Self {
        Self {
            config,
            prev_width: 0,
            prev_height: 0,
            reference_luma: Vec::new(),
            prev_frame_luma: Vec::new(),
            moved_since_previous: false,
            saw_motion: false,
            quiet_streak: 0,
        }
    }

    /// Evaluates a grayscale signature (`width × height` bytes, e.g. `64×40`).
    pub fn evaluate(
        &mut self,
        width: usize,
        height: usize,
        luma: &[u8],
    ) -> Result<TileDiffOutput, TileDiffError> {
        if width == 0 || height == 0 {
            return Err(TileDiffError::ZeroDimensions);
        }
        let expected = width
            .checked_mul(height)
            .ok_or(TileDiffError::ZeroDimensions)?;
        if luma.len() != expected {
            return Err(TileDiffError::BufferLengthMismatch {
                expected,
                actual: luma.len(),
            });
        }

        // First frame or display geometry/rotation change -> full keyframe.
        if self.reference_luma.is_empty() || self.prev_width != width || self.prev_height != height
        {
            let geometry_changed = !self.reference_luma.is_empty();
            self.prev_width = width;
            self.prev_height = height;
            self.reference_luma = luma.to_vec();
            self.prev_frame_luma = luma.to_vec();
            self.moved_since_previous = false;
            self.saw_motion = geometry_changed;
            self.quiet_streak = 0;
            let full = RectNorm::new(0.0, 0.0, 1.0, 1.0).ok();
            return Ok(TileDiffOutput {
                should_emit: true,
                is_keyframe: true,
                changed_ratio: 1.0,
                dirty_rects: full.into_iter().collect(),
                ui_settled: false,
            });
        }

        let cols = TILE_COLS.min(width);
        let rows = TILE_ROWS.min(height);
        let mut tile_changed = vec![0usize; cols * rows];
        let mut tile_total = vec![0usize; cols * rows];
        let mut total_changed_vs_ref = 0usize;
        let mut total_changed_vs_prev = 0usize;

        for y in 0..height {
            let tr = (y * rows) / height;
            let row_offset = y * width;
            for x in 0..width {
                let tc = (x * cols) / width;
                let idx = row_offset + x;
                let tile_idx = tr * cols + tc;
                tile_total[tile_idx] += 1;
                if luma[idx].abs_diff(self.reference_luma[idx]) >= self.config.pixel_delta_threshold
                {
                    tile_changed[tile_idx] += 1;
                    total_changed_vs_ref += 1;
                }
                if luma[idx].abs_diff(self.prev_frame_luma[idx])
                    >= self.config.pixel_delta_threshold
                {
                    total_changed_vs_prev += 1;
                }
            }
        }

        self.prev_frame_luma.copy_from_slice(luma);
        self.moved_since_previous = total_changed_vs_prev != 0;

        let changed_ratio = (total_changed_vs_ref as f32 / expected as f32).clamp(0.0, 1.0);
        let frame_motion_ratio = (total_changed_vs_prev as f32 / expected as f32).clamp(0.0, 1.0);
        let max_tile_fraction = tile_changed
            .iter()
            .zip(tile_total.iter())
            .filter_map(|(&c, &t)| (t > 0).then_some(c as f32 / t as f32))
            .fold(0.0f32, f32::max);
        let strong_local_tile = self.config.static_ratio_threshold <= SMALL_CONTROL_MAX_THRESHOLD
            && max_tile_fraction >= 0.125
            && total_changed_vs_ref >= 2;

        let mut diff = TileDiffOutput {
            should_emit: false,
            is_keyframe: false,
            changed_ratio,
            dirty_rects: Vec::new(),
            ui_settled: false,
        };
        if total_changed_vs_ref > 0
            && (changed_ratio >= self.config.static_ratio_threshold || strong_local_tile)
        {
            diff.dirty_rects = self.dirty_rects(&tile_changed, &tile_total, cols, rows);
            if self.commit(&mut diff, true) {
                return Ok(diff);
            }
            diff.dirty_rects.clear();
        }
        // Keep accumulating against the last published frame until the next commit.
        if self.saw_motion
            && (!self.moved_since_previous
                || frame_motion_ratio < self.config.static_ratio_threshold)
        {
            self.quiet_streak = self.quiet_streak.saturating_add(1);
            if self.quiet_streak >= self.config.settle_quiet_frames.max(1) {
                diff.ui_settled = true;
                self.saw_motion = false;
                self.quiet_streak = 0;
            }
        } else if self.saw_motion {
            self.quiet_streak = 0;
        }
        Ok(diff)
    }

    fn dirty_rects(
        &self,
        tile_changed: &[usize],
        tile_total: &[usize],
        cols: usize,
        rows: usize,
    ) -> Vec<RectNorm> {
        let mut dirty_grid = vec![false; cols * rows];
        let mut any_dirty = false;
        for i in 0..(cols * rows) {
            if tile_total[i] > 0 {
                let frac = tile_changed[i] as f32 / tile_total[i] as f32;
                if frac >= self.config.tile_dirty_fraction {
                    dirty_grid[i] = true;
                    any_dirty = true;
                }
            }
        }

        // Dispersed changes below per-tile threshold still exceeded global emit threshold:
        // mark every tile containing changed pixels so `should_emit == true` ALWAYS has
        // non-empty covering `dirty_rects`.
        if !any_dirty {
            for i in 0..(cols * rows) {
                if tile_changed[i] > 0 {
                    dirty_grid[i] = true;
                }
            }
        }

        let mut dirty_rects = extract_connected_rects(&dirty_grid, cols, rows);
        if dirty_rects.is_empty()
            && let Ok(full) = RectNorm::new(0.0, 0.0, 1.0, 1.0)
        {
            dirty_rects.push(full);
        }

        dirty_rects
    }
}

pub(crate) fn extract_connected_rects(
    dirty_grid: &[bool],
    cols: usize,
    rows: usize,
) -> Vec<RectNorm> {
    let mut visited = vec![false; cols * rows];
    let mut rects = Vec::new();
    let mut queue = VecDeque::new();

    for r in 0..rows {
        for c in 0..cols {
            let start = r * cols + c;
            if !dirty_grid[start] || visited[start] {
                continue;
            }
            visited[start] = true;
            queue.push_back((r, c));

            let mut min_r = r;
            let mut max_r = r;
            let mut min_c = c;
            let mut max_c = c;

            while let Some((cr, cc)) = queue.pop_front() {
                min_r = min_r.min(cr);
                max_r = max_r.max(cr);
                min_c = min_c.min(cc);
                max_c = max_c.max(cc);

                let neighbors = [
                    cr.checked_sub(1).map(|nr| (nr, cc)),
                    (cr + 1 < rows).then_some((cr + 1, cc)),
                    cc.checked_sub(1).map(|nc| (cr, nc)),
                    (cc + 1 < cols).then_some((cr, cc + 1)),
                ];
                for (nr, nc) in neighbors.into_iter().flatten() {
                    let nidx = nr * cols + nc;
                    if dirty_grid[nidx] && !visited[nidx] {
                        visited[nidx] = true;
                        queue.push_back((nr, nc));
                    }
                }
            }

            let x = min_c as f32 / cols as f32;
            let y = min_r as f32 / rows as f32;
            let w = (max_c - min_c + 1) as f32 / cols as f32;
            let h = (max_r - min_r + 1) as f32 / rows as f32;
            if let Ok(rect) = RectNorm::new(x, y, w, h) {
                rects.push(rect);
            }
        }
    }

    rects
}
