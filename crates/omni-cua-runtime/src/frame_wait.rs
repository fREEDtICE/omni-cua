//! Stateless L1 frame-change & post-action settle/coalesce wait primitives and cancellation
//! helpers extracted from `task_context` to keep `SessionBrain` runtime modules compact.

use crate::device_node::FrameReceiver;
use omni_cua_protocol::FramePacket;
use std::time::Duration;
use tokio::sync::watch;

pub(crate) enum FrameWaitOutcome {
    Ready(FramePacket),
    Cancelled,
    TimedOut,
    Disconnected,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SettleWindows {
    pub(crate) settle: Duration,
    pub(crate) coalesce: Duration,
}

pub(crate) async fn wait_single_cancel(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

pub(crate) async fn wait_cancelled(
    cancel_rx: &mut watch::Receiver<bool>,
    sdk_cancel_rx: &mut watch::Receiver<bool>,
) {
    tokio::select! {
        biased;
        _ = wait_single_cancel(cancel_rx) => {}
        _ = wait_single_cancel(sdk_cancel_rx) => {}
    }
}

/// Observe producer loss without advancing the frame cursor used for settling.
/// A quiet but connected capture stream may legitimately never publish again.
pub async fn wait_disconnected(frames: &FrameReceiver) {
    let mut observer = frames.clone();
    while observer.has_changed().is_ok() && observer.changed().await.is_ok() {}
}

#[cfg(test)]
#[tokio::test]
async fn video_loss_is_ready_even_with_an_unseen_frame_and_preserves_the_cursor() {
    let (tx, frames) = watch::channel(None);
    tx.send_replace(None);
    tokio::select! {
        biased;
        _ = wait_disconnected(&frames) => panic!("connected stream marked disconnected"),
        _ = std::future::ready(()) => {}
    }
    assert!(frames.has_changed().unwrap());
    drop(tx);
    tokio::select! {
        biased;
        _ = wait_disconnected(&frames) => {}
        _ = std::future::ready(()) => panic!("an input could win over a closed stream"),
    }
}

/// Advances `last_seq` to the latest frame already sitting in `frame_rx` so stale frames
/// published during model inference are never mistaken for post-action visual changes.
pub(crate) fn snapshot_latest_frame_seq(frame_rx: &mut FrameReceiver, last_seq: &mut u64) {
    if let Some(frame) = frame_rx.borrow_and_update().as_ref()
        && frame.frame_seq > *last_seq
    {
        *last_seq = frame.frame_seq;
    }
}

pub(crate) fn frame_has_visual_change(frame: &FramePacket, diff_threshold: f32) -> bool {
    frame.is_keyframe
        || omni_cua_capture::tile_diff::has_visual_change(
            frame.changed_ratio,
            &frame.dirty_rects,
            diff_threshold,
        )
}

pub(crate) async fn wait_for_l1_changed_frame(
    device: &dyn crate::DeviceNode,
    frame_rx: &mut FrameReceiver,
    last_seq: &mut u64,
    diff_threshold: f32,
    cancel_rx: &mut watch::Receiver<bool>,
    sdk_cancel_rx: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> FrameWaitOutcome {
    loop {
        let latest = frame_rx.borrow_and_update().clone();
        if let Some(frame) = latest
            && frame.frame_seq > *last_seq
        {
            // A new task has no previous observation. A real image already in the
            // resident slot can predate its subscription and its change threshold.
            let first = *last_seq == 0;
            *last_seq = frame.frame_seq;
            if frame_has_visual_change(&frame, diff_threshold) {
                return FrameWaitOutcome::Ready(frame);
            }
            if first {
                let image = tokio::select! {
                    biased;
                    _ = wait_cancelled(cancel_rx, sdk_cancel_rx) => return FrameWaitOutcome::Cancelled,
                    _ = wait_disconnected(frame_rx) => return FrameWaitOutcome::Disconnected,
                    _ = tokio::time::sleep_until(deadline) => return FrameWaitOutcome::TimedOut,
                    image = device.latest_frame_image(frame.frame_seq) => image,
                };
                if image.is_some_and(|img| !img.bytes.is_empty()) {
                    return FrameWaitOutcome::Ready(frame);
                }
            }
        }
        tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx, sdk_cancel_rx) => return FrameWaitOutcome::Cancelled,
            _ = tokio::time::sleep_until(deadline) => return match frame_rx.has_changed() {
                Err(_) => FrameWaitOutcome::Disconnected,
                Ok(_) => FrameWaitOutcome::TimedOut,
            },
            res = frame_rx.changed() => {
                if res.is_err() {
                    return FrameWaitOutcome::Disconnected;
                }
            }
        }
    }
}

/// Coalesce the published stream, retaining the latest sample even if it
/// falls below the motion threshold. Quiet samples do not prolong the wait.
pub(crate) async fn wait_for_post_action_frame(
    frame_rx: &mut FrameReceiver,
    last_seq: &mut u64,
    diff_threshold: f32,
    windows: SettleWindows,
    cancel_rx: &mut watch::Receiver<bool>,
    sdk_cancel_rx: &mut watch::Receiver<bool>,
    task_deadline: tokio::time::Instant,
) -> FrameWaitOutcome {
    let limit = (tokio::time::Instant::now() + windows.settle).min(task_deadline);
    let mut quiet = None;
    loop {
        if let Some(frame) = frame_rx.borrow_and_update().as_ref()
            && frame.frame_seq > *last_seq
        {
            *last_seq = frame.frame_seq;
            if quiet.is_none() || frame_has_visual_change(frame, diff_threshold) {
                quiet = Some(tokio::time::Instant::now() + windows.coalesce);
            }
        }
        let until = quiet.unwrap_or(limit).min(limit);
        tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx, sdk_cancel_rx) => return FrameWaitOutcome::Cancelled,
            _ = tokio::time::sleep_until(until) => {
                // A new publication may have raced the timer.
                match frame_rx.has_changed() {
                    Err(_) => return FrameWaitOutcome::Disconnected,
                    _ if until == limit => return FrameWaitOutcome::TimedOut,
                    Ok(true) => continue,
                    Ok(false) => {}
                }
                if let Some(frame) = frame_rx.borrow().clone() {
                    return FrameWaitOutcome::Ready(frame);
                }
                return FrameWaitOutcome::Disconnected;
            }
            res = frame_rx.changed() => {
                if res.is_err() { return FrameWaitOutcome::Disconnected; }
            }
        }
    }
}

#[cfg(test)]
mod fine_change {
    use super::*;
    use omni_cua_capture::{BgraFrameProcessor, CapturedFrame};
    use omni_cua_protocol::{RectNorm, StreamConfig};

    const WIDTH: u32 = 1280;
    const HEIGHT: u32 = 800;
    const STRIDE: usize = WIDTH as usize * 4 + 8;

    // One 20×20 coarse cell contains the entire edit, as with a percentage digit.
    fn screen(w: usize, h: usize) -> Vec<u8> {
        let mut pixels = vec![255; STRIDE * HEIGHT as usize];
        for y in 22..22 + h {
            for x in 22..22 + w {
                let offset = y * STRIDE + x * 4;
                pixels[offset..offset + 3].copy_from_slice(&[0, 0, 200]);
            }
        }
        pixels
    }

    fn capture(p: &mut BgraFrameProcessor, pixels: &[u8], ts: u64) -> Option<CapturedFrame> {
        p.process_bgra(pixels, WIDTH, HEIGHT, STRIDE, ts).unwrap()
    }

    #[tokio::test]
    async fn stable_digit_and_reversion_reach_post_action_wait_once_each() {
        let mut p = BgraFrameProcessor::new(StreamConfig::default());
        let (plain, digit) = (screen(0, 0), screen(12, 12));
        assert!(capture(&mut p, &plain, 0).unwrap().packet.is_keyframe);
        let mut seq = 1;
        for (ts, pixels) in [(1, &digit), (5, &plain)] {
            assert!(capture(&mut p, pixels, ts).is_none());
            let f = capture(&mut p, pixels, ts + 1).unwrap();
            assert!(!f.packet.is_keyframe);
            assert_eq!((f.packet.width, f.packet.height), (WIDTH, HEIGHT));
            assert_eq!(f.packet.frame_seq, seq + 1);
            assert_eq!(f.packet.ts_ms, ts + 1);
            assert_eq!(f.image.unwrap().mime_type, "image/png");
            assert_eq!(f.packet.changed_ratio, 36.0 / (640.0 * 400.0));
            assert!(!f.packet.dirty_rects.is_empty());
            let (_tx, mut rx) = watch::channel(Some(f.packet));
            let (_cancel, mut cancel) = watch::channel(false);
            let outcome = wait_for_post_action_frame(
                &mut rx,
                &mut seq,
                StreamConfig::default().diff_threshold,
                SettleWindows {
                    settle: Duration::from_secs(1),
                    coalesce: Duration::ZERO,
                },
                &mut cancel.clone(),
                &mut cancel,
                tokio::time::Instant::now() + Duration::from_secs(1),
            )
            .await;
            assert!(matches!(outcome, FrameWaitOutcome::Ready(frame) if frame.ts_ms == ts + 1));
            assert!(capture(&mut p, pixels, ts + 2).is_none());
            assert!(capture(&mut p, pixels, ts + 3).is_none());
        }
    }

    #[test]
    fn circle_closure_spanning_four_tiles_survives_runtime_filter() {
        let mut packet = FramePacket {
            frame_seq: 27,
            ts_ms: 100,
            width: WIDTH,
            height: HEIGHT,
            is_keyframe: false,
            changed_ratio: 4.0 / 2560.0,
            dirty_rects: vec![RectNorm::new(0.25, 0.3, 0.125, 0.2).unwrap()],
        };
        let threshold = StreamConfig::default().diff_threshold;
        assert!(frame_has_visual_change(&packet, threshold));
        assert!(!frame_has_visual_change(&packet, 0.05));
        packet.dirty_rects = vec![RectNorm::new(0.0, 0.0, 1.0, 1.0).unwrap()];
        assert!(!frame_has_visual_change(&packet, threshold));
        packet.dirty_rects.clear();
        assert!(!frame_has_visual_change(&packet, threshold));
    }

    #[test]
    fn flash_caret_alpha_padding_and_high_threshold_stay_quiet() {
        let (plain, digit, caret) = (screen(0, 0), screen(12, 12), screen(2, 16));
        let mut padding = plain.clone();
        for row in padding.chunks_exact_mut(STRIDE) {
            row[STRIDE - 8..].fill(0);
            for pixel in row.chunks_exact_mut(4) {
                pixel[3] = 0;
            }
        }
        let mut p = BgraFrameProcessor::new(StreamConfig::default());
        assert!(capture(&mut p, &plain, 0).is_some());
        for pixels in [
            &digit, &plain, &plain, &caret, &caret, &caret, &padding, &padding,
        ] {
            assert!(capture(&mut p, pixels, 1).is_none());
        }
        let mut strict = BgraFrameProcessor::new(StreamConfig {
            diff_threshold: 0.05,
            ..Default::default()
        });
        assert!(capture(&mut strict, &plain, 0).is_some());
        for ts in 1..6 {
            assert!(capture(&mut strict, &digit, ts).is_none());
        }
    }

    #[test]
    fn new_edit_in_same_cell_after_caret_can_wake_a_fresh_window() {
        let mut p = BgraFrameProcessor::new(StreamConfig::default());
        let (plain, caret, digit) = (screen(0, 0), screen(2, 16), screen(12, 12));
        assert!(capture(&mut p, &plain, 0).is_some());
        for ts in 1..10 {
            assert!(capture(&mut p, &caret, ts).is_none());
        }
        assert!(capture(&mut p, &digit, 10).is_none());
        assert!(capture(&mut p, &digit, 11).is_some());
    }

    #[test]
    fn settling_checks_color_even_when_luma_is_identical() {
        let mut p = BgraFrameProcessor::new(StreamConfig::default());
        let red = screen(40, 40);
        let mut green = red.clone();
        for pixel in green.chunks_exact_mut(4) {
            if pixel[..3] == [0, 0, 200] {
                pixel[..3].copy_from_slice(&[0, 103, 0]); // both map to luma 60
            }
        }
        assert!(capture(&mut p, &screen(0, 0), 0).is_some());
        let before = capture(&mut p, &red, 1).unwrap();
        assert!(capture(&mut p, &green, 2).is_none());
        assert!(capture(&mut p, &green, 3).is_none());
        let after = capture(&mut p, &green, 4).unwrap();
        assert_ne!(before.image, after.image);
        assert!(frame_has_visual_change(
            &after.packet,
            StreamConfig::default().diff_threshold
        ));
        assert!(capture(&mut p, &green, 5).is_none());
    }

    #[test]
    fn exact_custom_threshold_cannot_consume_an_unseen_reference() {
        let threshold = 40.0 / 2560.0;
        let mut p = BgraFrameProcessor::new(StreamConfig {
            diff_threshold: threshold,
            ..Default::default()
        });
        let plain = screen(0, 0);
        let mut row = plain.clone();
        for y in 0..20 {
            row[y * STRIDE..y * STRIDE + 800 * 4].fill(0);
        }
        assert!(capture(&mut p, &plain, 0).is_some());
        assert!(capture(&mut p, &row, 1).is_none());
        for y in 0..20 {
            row[y * STRIDE + 800 * 4..y * STRIDE + 820 * 4].fill(0);
        }
        assert!(frame_has_visual_change(
            &capture(&mut p, &row, 2).unwrap().packet,
            threshold
        ));

        let mut raw = BgraFrameProcessor::new(StreamConfig {
            diff_threshold: 0.0,
            ..Default::default()
        });
        assert!(capture(&mut raw, &plain, 0).is_some());
        assert!(capture(&mut raw, &plain, 1).is_some());
    }

    #[test]
    fn sparse_coarse_tiles_accumulate_until_their_extent_is_dense_enough() {
        let mut p = BgraFrameProcessor::new(StreamConfig::default());
        let mut pixels = screen(0, 0);
        assert!(capture(&mut p, &pixels, 0).is_some());
        let darken = |buf: &mut [u8], cx: usize, cy: usize| {
            for y in cy * 20..cy * 20 + 20 {
                buf[y * STRIDE + cx * 80..y * STRIDE + (cx + 1) * 80].fill(0);
            }
        };
        for (x, y) in [(0, 0), (1, 0), (4, 0), (8, 0), (8, 4)] {
            darken(&mut pixels, x, y);
        }
        assert!(capture(&mut p, &pixels, 1).is_none());
        darken(&mut pixels, 2, 0);
        let accepted = capture(&mut p, &pixels, 2).unwrap();
        assert!(frame_has_visual_change(
            &accepted.packet,
            StreamConfig::default().diff_threshold
        ));
    }

    #[test]
    fn rejected_sparse_stroke_keeps_the_last_visible_reference() {
        // The sloping stroke spans ten fine blocks. Its sparse initial segment
        // must keep accumulating against white until the endpoint is visible.
        const H: u32 = 831;
        let white = vec![255; STRIDE * H as usize];
        let mut stroke = white.clone();
        for x in 14..78 {
            let y = 12 + x / 10;
            for row in [y, y + 1] {
                let off = row * STRIDE + x * 4;
                stroke[off..off + 3].fill(0);
            }
        }
        let mut p = BgraFrameProcessor::new(StreamConfig::default());
        let mut feed = |pixels: &[u8], ts| p.process_bgra(pixels, WIDTH, H, STRIDE, ts).unwrap();
        assert!(feed(&white, 0).unwrap().packet.is_keyframe);
        for ts in 1..=3 {
            assert!(feed(&stroke, ts).is_none());
        }
        for y in 16..18 {
            for x in 60..78 {
                let off = y * STRIDE + x * 4;
                stroke[off..off + 3].fill(0);
            }
        }
        let endpoint = feed(&stroke, 4).unwrap();
        assert_eq!(endpoint.packet.frame_seq, 2);
        assert!(frame_has_visual_change(
            &endpoint.packet,
            StreamConfig::default().diff_threshold
        ));
        assert!(feed(&stroke, 5).is_none());
    }

    #[test]
    fn display_switch_clears_unconfirmed_edit() {
        let mut p = BgraFrameProcessor::new(StreamConfig::default());
        let (plain, digit) = (screen(0, 0), screen(12, 12));
        assert!(capture(&mut p, &plain, 0).is_some());
        assert!(capture(&mut p, &digit, 1).is_none());
        p.reset_for_display_switch();
        assert!(capture(&mut p, &plain, 2).unwrap().packet.is_keyframe);
        assert!(capture(&mut p, &digit, 3).is_none());
        assert!(capture(&mut p, &digit, 4).is_some());
    }
}
