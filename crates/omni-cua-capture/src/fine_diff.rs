//! Bounded RGB confirmation for changes too small to wake the coarse luma gate.
use crate::tile_diff::{
    SMALL_CONTROL_MAX_THRESHOLD, TileDiffGate, TileDiffOutput, extract_connected_rects,
};

const WINDOW: u8 = 3;
const MAX_SAMPLES_PER_EDGE: usize = 1024;
const CHANNEL_DELTA: u8 = 32;
const MIN_SAMPLES: usize = 32;
const BLOCK: usize = 8;
const MIN_IN_BLOCK: u8 = 8;

fn strong_change(a: [u8; 4], b: [u8; 4]) -> bool {
    a[0].abs_diff(b[0]) >= CHANNEL_DELTA
        || a[1].abs_diff(b[1]) >= CHANNEL_DELTA
        || a[2].abs_diff(b[2]) >= CHANNEL_DELTA
}

#[derive(Debug, Default)]
pub(crate) struct FineDiff {
    reference: Vec<[u8; 4]>,
    pending: Vec<[u8; 4]>,
    remaining: u8,
    weak: bool,
}

impl FineDiff {
    /// Called after BGRA validation and geometry reset. Never retain the device buffer.
    pub(crate) fn refine(
        &mut self,
        diff: &mut TileDiffOutput,
        gate: &mut TileDiffGate,
        bgra: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) {
        if !diff.should_emit && gate.config.static_ratio_threshold > SMALL_CONTROL_MAX_THRESHOLD {
            self.pending.clear();
            self.remaining = 0;
            self.weak = false;
            return;
        }
        let weak = !diff.should_emit && diff.changed_ratio > 0.0;
        if diff.ui_settled || (weak && (!self.weak || gate.moved_since_previous)) {
            self.remaining = WINDOW;
        }
        self.weak = weak;
        if !diff.should_emit && self.remaining == 0 {
            return;
        }

        // Sample every other pixel at normal capture sizes. Bound memory on larger displays.
        let step = width.max(height).div_ceil(MAX_SAMPLES_PER_EDGE).max(2);
        let cols = width.div_ceil(step);
        let rows = height.div_ceil(step);
        let compare = !diff.should_emit && !self.pending.is_empty();
        let target = if diff.should_emit {
            &mut self.reference
        } else {
            &mut self.pending
        };
        target.resize(cols * rows, [0; 4]);
        let mut stable = compare;
        let mut scratch = [[0; 4]; MAX_SAMPLES_PER_EDGE];
        for (row, dst) in bgra
            .chunks_exact(stride)
            .step_by(step)
            .zip(target.chunks_exact_mut(cols))
        {
            let current = &mut scratch[..cols];
            for (out, p) in current
                .iter_mut()
                .zip(row[..width * 4].chunks_exact(4).step_by(step))
            {
                *out = [p[0], p[1], p[2], 0];
            }
            if stable && current != dst {
                stable = !current
                    .iter()
                    .zip(dst.iter())
                    .any(|(&a, &b)| strong_change(a, b));
            }
            dst.copy_from_slice(current);
        }
        if diff.should_emit {
            self.pending.clear();
            self.remaining = 0;
            return;
        }
        self.remaining -= 1;
        if stable && self.confirm(diff, cols, rows, step, width, height) && gate.commit(diff, false)
        {
            std::mem::swap(&mut self.reference, &mut self.pending);
            self.remaining = 0;
            self.weak = false;
        }
        if self.remaining == 0 {
            self.pending.clear();
        }
    }

    fn confirm(
        &self,
        diff: &mut TileDiffOutput,
        cols: usize,
        rows: usize,
        step: usize,
        width: usize,
        height: usize,
    ) -> bool {
        let blocks_per_row = cols.div_ceil(BLOCK);
        let block_rows = rows.div_ceil(BLOCK);
        let mut blocks = vec![0_u8; blocks_per_row * block_rows];
        let (mut left, mut top, mut right, mut bottom) = (cols, rows, 0, 0);
        let mut count = 0;
        let pairs = self
            .reference
            .chunks_exact(cols)
            .zip(self.pending.chunks_exact(cols));
        for (y, (before, after)) in pairs.enumerate() {
            if before == after {
                continue;
            }
            for (x, (&a, &b)) in before.iter().zip(after).enumerate() {
                if !strong_change(a, b) {
                    continue;
                }
                count += 1;
                let col = x * step * blocks_per_row / width;
                let row = y * step * block_rows / height;
                blocks[row * blocks_per_row + col] += 1;
                left = left.min(x);
                right = right.max(x);
                top = top.min(y);
                bottom = bottom.max(y);
            }
        }
        // Require a cluster with two-dimensional extent. Ignore isolated noise and thin carets.
        if count < MIN_SAMPLES
            || right - left < 2
            || bottom - top < 2
            || !blocks.iter().any(|&n| n >= MIN_IN_BLOCK)
        {
            return false;
        }
        let dirty = blocks.into_iter().map(|n| n != 0).collect::<Vec<_>>();
        diff.dirty_rects = extract_connected_rects(&dirty, blocks_per_row, block_rows);
        diff.changed_ratio = count as f32 / (cols * rows) as f32;
        true
    }
}
