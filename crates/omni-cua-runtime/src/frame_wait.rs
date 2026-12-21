//! Stateless L1 frame-change & post-action settle/coalesce wait primitives and cancellation
//! helpers extracted from `task_context` to keep `SessionBrain` runtime modules compact.

use crate::device_node::FrameReceiver;
use omni_cua_protocol::FramePacket;
use std::time::Duration;
use tokio::sync::watch;

const SMALL_CONTROL_MAX_THRESHOLD: f32 = 0.005;
const SMALL_CONTROL_MIN_RATIO: f32 = 0.0007;
const SMALL_CONTROL_MIN_DENSITY: f32 = 0.12;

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
    if frame.is_keyframe || frame.changed_ratio > diff_threshold {
        return true;
    }
    if diff_threshold <= SMALL_CONTROL_MAX_THRESHOLD
        && frame.changed_ratio >= SMALL_CONTROL_MIN_RATIO
        && !frame.dirty_rects.is_empty()
    {
        let dirty_area: f32 = frame.dirty_rects.iter().map(|r| r.width * r.height).sum();
        if dirty_area > 0.0 && (frame.changed_ratio / dirty_area) >= SMALL_CONTROL_MIN_DENSITY {
            return true;
        }
    }
    false
}

pub(crate) async fn wait_for_l1_changed_frame(
    frame_rx: &mut FrameReceiver,
    last_seq: &mut u64,
    diff_threshold: f32,
    cancel_rx: &mut watch::Receiver<bool>,
    sdk_cancel_rx: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> FrameWaitOutcome {
    loop {
        if let Some(frame) = frame_rx.borrow_and_update().clone()
            && frame.frame_seq > *last_seq
        {
            *last_seq = frame.frame_seq;
            if frame_has_visual_change(&frame, diff_threshold) {
                return FrameWaitOutcome::Ready(frame);
            }
        }
        tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx, sdk_cancel_rx) => return FrameWaitOutcome::Cancelled,
            _ = tokio::time::sleep_until(deadline) => return FrameWaitOutcome::TimedOut,
            res = frame_rx.changed() => {
                if res.is_err() {
                    return FrameWaitOutcome::Disconnected;
                }
            }
        }
    }
}

pub(crate) async fn wait_for_post_action_frame(
    frame_rx: &mut FrameReceiver,
    last_seq: &mut u64,
    diff_threshold: f32,
    windows: SettleWindows,
    cancel_rx: &mut watch::Receiver<bool>,
    sdk_cancel_rx: &mut watch::Receiver<bool>,
    task_deadline: tokio::time::Instant,
) -> FrameWaitOutcome {
    let settle_deadline = (tokio::time::Instant::now() + windows.settle).min(task_deadline);
    let mut latest_changed: Option<FramePacket> = None;
    let mut active_deadline = settle_deadline;

    loop {
        if let Some(frame) = frame_rx.borrow_and_update().clone()
            && frame.frame_seq > *last_seq
        {
            *last_seq = frame.frame_seq;
            if frame_has_visual_change(&frame, diff_threshold) {
                latest_changed = Some(frame);
                if windows.coalesce.is_zero() {
                    if let Some(ready) = latest_changed.take() {
                        return FrameWaitOutcome::Ready(ready);
                    }
                } else {
                    active_deadline =
                        (tokio::time::Instant::now() + windows.coalesce).min(settle_deadline);
                }
            }
        }
        tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx, sdk_cancel_rx) => return FrameWaitOutcome::Cancelled,
            _ = tokio::time::sleep_until(active_deadline) => {
                return match latest_changed {
                    Some(frame) => FrameWaitOutcome::Ready(frame),
                    None => FrameWaitOutcome::TimedOut,
                };
            }
            res = frame_rx.changed() => {
                if res.is_err() {
                    return FrameWaitOutcome::Disconnected;
                }
            }
        }
    }
}
