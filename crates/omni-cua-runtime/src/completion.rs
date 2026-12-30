//! Completion is a claim about one goal and one observation sent to the model.
//! The model judges the outcome. Runtime checks goal, display and image identity.
use crate::device_node::FrameReceiver;
use crate::frame_wait::{wait_cancelled, wait_disconnected};
use crate::steer::{ActiveSteerGuard, wait_urgent_steer};
use crate::task_context::TaskContext;
use omni_cua_model::{ModelImage, ModelTurnRequest};
use omni_cua_protocol::{AtomOp, AtomReceipt, FramePacket};
use std::sync::Arc;

pub(crate) type Verdict = Result<(), &'static str>;
pub(crate) const STALE_OBSERVATION: &str = "stale post-action observation at completion";

pub(crate) struct Proposal {
    pub(crate) revision: u64,
    pub(crate) image: Option<u64>,
    /// Pinned to the outgoing turn, even if a new frame arrives during streaming.
    pub(crate) screenshot_size: (u32, u32),
    observed: Option<u64>,
    image_expected: bool,
}

#[derive(Clone)]
struct Observation {
    seq: u64,
    display: Option<String>,
    size: (u32, u32),
    image: Option<ModelImage>,
}

#[derive(Default)]
pub(crate) struct Completion {
    revision: u64,
    refreshed_claim: bool,
    presented: Option<Observation>,
    // An old input screenshot cannot be passed off as an observed output.
    // A fresh sample is eligible regardless of the diff ratio or image bytes.
    visual_fence: Option<u64>,
    pub(crate) observation_status: Option<&'static str>,
    unconfirmed: std::collections::VecDeque<Vec<AtomOp>>,
    clipboard: Option<ClipboardTarget>,
    pub(crate) failed_open: bool,
    pub(crate) evidence: crate::verification::Evidence,
}

enum ClipboardTarget {
    Required { expected: String, written: bool },
    Revoked,
}

impl Completion {
    pub(crate) fn observe(
        &mut self,
        frame: &FramePacket,
        display: &Option<String>,
        image: Option<ModelImage>,
    ) {
        self.presented = Some(Observation {
            seq: frame.frame_seq,
            display: display.clone(),
            size: (frame.width, frame.height),
            image,
        });
    }

    pub(crate) fn verification_image(&self, seq: u64) -> Option<ModelImage> {
        self.presented
            .as_ref()
            .filter(|o| o.seq == seq)?
            .image
            .clone()
    }

    pub(crate) fn needs_visual_check(&self) -> bool {
        self.clipboard.is_none()
    }

    pub(crate) fn frame_size(&self, display: &Option<String>) -> Option<(u32, u32)> {
        self.presented
            .as_ref()
            .filter(|f| f.display == *display)
            .map(|f| f.size)
    }

    pub(crate) fn presented_seq(&self) -> Option<u64> {
        self.presented.as_ref().map(|o| o.seq)
    }

    // Pixel coordinates are relative to the encoded image, never a guessed
    // size. Validate its header without decompressing the frame.
    pub(crate) fn request_size(
        &self,
        display: &Option<String>,
        pixel_coordinates: bool,
    ) -> Option<(u32, u32)> {
        let (width, height) = self.frame_size(display)?;
        if width == 0 || height == 0 {
            return None;
        }
        if let Some(image) = self.presented.as_ref()?.image.as_ref() {
            match imagesize::blob_size(&image.bytes) {
                Ok(size) if (size.width, size.height) != (width as usize, height as usize) => {
                    return None;
                }
                Err(_) if pixel_coordinates => return None,
                _ => {}
            }
        }
        Some((width, height))
    }

    pub(crate) fn replace_goal(&mut self, goal: &str) {
        self.observation_status = None;
        self.visual_fence = None;
        self.unconfirmed.clear();
        self.failed_open = false;
        self.clipboard = None;
        self.evidence = crate::verification::Evidence::default();
        self.amend(goal);
    }

    pub(crate) fn amend(&mut self, instruction: &str) {
        self.evidence.amend(instruction);
        self.refreshed_claim = false;
        self.revision = self.revision.saturating_add(1);
        // A previous goal cannot authorize a private read after an ambiguous amendment.
        self.clipboard = literal_clipboard_target(instruction)
            .or_else(|| self.clipboard.as_ref().map(|_| ClipboardTarget::Revoked));
    }

    pub(crate) fn begin_batch(&mut self, atoms: &[AtomOp]) {
        if let Some(ClipboardTarget::Required { written, .. }) = &mut self.clipboard
            && atoms
                .iter()
                .any(|op| matches!(op, AtomOp::ClipboardSet { .. }))
        {
            *written = false;
        }
    }

    /// Track the input boundary, never pixel inequality. Once an action
    /// requires an image, a following write cannot reuse an earlier sample.
    pub(crate) fn record_visual_input(&mut self, atoms: &[AtomOp], seq: u64, managed: bool) {
        let visual = managed || self.failed_open || self.visual_fence.is_some();
        let needs_sample = atoms.iter().any(|op| match op {
            AtomOp::PointerDown { .. } | AtomOp::PointerUp { .. } | AtomOp::Wheel { .. } => true,
            AtomOp::OsOpen { .. }
            | AtomOp::TextInput { .. }
            | AtomOp::KeyDown { .. }
            | AtomOp::KeyUp { .. } => visual,
            _ => false,
        });
        if needs_sample {
            self.visual_fence = Some(seq);
        }
    }

    pub(crate) fn interrupted(&mut self, atoms: &[AtomOp]) {
        if atoms
            .iter()
            .any(|op| !crate::task_context::is_read_only_atom(op))
        {
            self.unconfirmed.push_back(atoms.to_vec());
        }
    }

    pub(crate) fn acknowledge(&mut self, atoms: &[AtomOp]) {
        self.evidence.confirmed(atoms);
        if self
            .unconfirmed
            .front()
            .is_some_and(|pending| pending == atoms || cursor_replaced(pending, atoms))
        {
            self.unconfirmed.pop_front();
        }
        if self.failed_open && paired_input(atoms) {
            self.failed_open = false;
        }
        for op in atoms {
            match op {
                AtomOp::OsOpen { .. } => self.failed_open = false,
                AtomOp::ClipboardSet { text } => {
                    if let Some(ClipboardTarget::Required { expected, written }) =
                        &mut self.clipboard
                    {
                        *written = expected == text;
                    }
                }
                _ => {}
            }
        }
    }

    // Only a stale claim caught before independent review can be reconsidered.
    pub(crate) fn reserve_refresh(&mut self, display: &Option<String>) -> bool {
        if self.refreshed_claim || self.frame_size(display).is_none() {
            return false;
        }
        self.refreshed_claim = true;
        true
    }

    pub(crate) fn snapshot(&self, request: &ModelTurnRequest) -> Proposal {
        let last_image = request.messages.iter().rev().find_map(|m| m.image.as_ref());
        let frame_image = self.presented.as_ref().and_then(|f| f.image.as_ref());
        let image = self.presented.as_ref().and_then(|frame| {
            Arc::ptr_eq(&frame_image?.bytes, &last_image?.bytes).then_some(frame.seq)
        });
        Proposal {
            revision: self.revision,
            image,
            screenshot_size: (request.resized_width, request.resized_height),
            observed: self.presented.as_ref().map(|f| f.seq),
            image_expected: frame_image.is_some() || last_image.is_some(),
        }
    }

    /// Called only at the mailbox transition with the current frame version pinned.
    pub(crate) fn validate(
        &self,
        proposal: &Proposal,
        display: &Option<String>,
        current: Option<u64>,
    ) -> Verdict {
        if self.revision != proposal.revision {
            return Err("completion belongs to an earlier goal");
        }
        if !self.unconfirmed.is_empty() {
            return Err("interrupted write is unconfirmed");
        }
        if self.failed_open {
            return Err("APP_NOT_FOUND: no successful alternative action");
        }
        if matches!(
            self.clipboard,
            Some(ClipboardTarget::Required { written: true, .. })
        ) {
            return Ok(());
        }
        if self.frame_size(display).is_none() || proposal.observed != current {
            return Err(STALE_OBSERVATION);
        }
        if proposal.image_expected && proposal.image != current {
            return Err("stale or missing post-action image was not sent to the model");
        }
        if self
            .visual_fence
            .is_some_and(|ack| proposal.image.is_none_or(|seq| seq <= ack))
        {
            return Err("missing post-action sample for the active display");
        }
        Ok(())
    }
}
// A stopped modifier hold is released by emergency_stop. A subsequent cursor
// move supersedes transient position only, never a press, click or text input.
fn cursor_replaced(pending: &[AtomOp], received: &[AtomOp]) -> bool {
    use omni_cua_protocol::KeyCode;
    let [AtomOp::PointerMove { pointer_id, .. }] = received else {
        return false;
    };
    let Some((
        AtomOp::PointerMove {
            pointer_id: old, ..
        },
        modifiers,
    )) = pending.split_last()
    else {
        return false;
    };
    !modifiers.is_empty()
        && old == pointer_id
        && modifiers.iter().all(|op| {
            matches!(
                op,
                AtomOp::KeyDown {
                    key: KeyCode::Primary
                        | KeyCode::Meta
                        | KeyCode::Ctrl
                        | KeyCode::Alt
                        | KeyCode::Shift
                }
            )
        })
}

fn paired_input(atoms: &[AtomOp]) -> bool {
    let mut buttons = std::collections::BTreeSet::new();
    let mut keys = std::collections::BTreeSet::new();
    for op in atoms {
        match op {
            AtomOp::PointerDown { button, pointer_id } => {
                buttons.insert((button, pointer_id));
            }
            AtomOp::PointerUp { button, pointer_id } if buttons.contains(&(button, pointer_id)) => {
                return true;
            }
            AtomOp::KeyDown { key } => {
                keys.insert(key);
            }
            AtomOp::KeyUp { key } if keys.contains(key) => return true,
            _ => {}
        }
    }
    false
}

// Only an unambiguous whole instruction authorizes a private readback. Reject compound
// instructions; never extract a target from a model summary or from text on screen.
fn literal_clipboard_target(goal: &str) -> Option<ClipboardTarget> {
    let goal = goal.trim();
    let value = goal
        .strip_prefix("将剪贴板设置为“")
        .and_then(|s| s.strip_suffix('”'))
        .or_else(|| {
            goal.strip_prefix("Set clipboard to \"")
                .and_then(|s| s.strip_suffix('"'))
        })?;
    if value.contains(['“', '”', '"', '\n', '\r']) {
        return None;
    }
    Some(ClipboardTarget::Required {
        expected: value.to_owned(),
        written: false,
    })
}

pub(crate) fn valid_receipts(atoms: &[AtomOp], receipts: &[AtomReceipt]) -> bool {
    valid_receipt_names(atoms.iter().map(AtomOp::op_name), receipts)
}

pub(crate) fn valid_receipt_names(
    ops: impl ExactSizeIterator<Item = &'static str>,
    receipts: &[AtomReceipt],
) -> bool {
    ops.len() == receipts.len()
        && ops
            .zip(receipts)
            .enumerate()
            .all(|(i, (op, r))| r.index == i && r.op == op && r.ok && r.error_code.is_none())
}

/// Runs at most one private, read-only probe on an explicit literal write goal. The
/// value is compared in memory and never appended to history, traces or public SSE.
pub(crate) async fn readback(
    ctx: &mut TaskContext<'_>,
    steer: &mut ActiveSteerGuard,
    frame_rx: &FrameReceiver,
) -> Verdict {
    if ctx.req.dry_run {
        return Ok(());
    }
    let expected = match &ctx.completion.clipboard {
        None => return Ok(()),
        Some(ClipboardTarget::Revoked) => {
            return Err("clipboard authorization changed during verification");
        }
        Some(ClipboardTarget::Required { written: false, .. }) => {
            return Err("required clipboard write was not confirmed");
        }
        Some(ClipboardTarget::Required { expected, .. }) => expected,
    };
    let (urgent, hub) = steer.split_mut();
    let cancellation = (ctx.cancel_rx.clone(), ctx.sdk_cancel_rx.clone());
    let read = tokio::select! {
        biased;
        _ = wait_cancelled(ctx.cancel_rx,ctx.sdk_cancel_rx) => return Err("verification cancelled"),
        _ = wait_disconnected(frame_rx) => return Err("device video frame stream closed"),
        _ = tokio::time::sleep_until(ctx.deadline) => return Err("verification timed out"),
        _ = wait_urgent_steer(urgent,hub) => return Err("goal changed during verification"),
        result = ctx.dispatch.execute(ctx.device, vec![AtomOp::ClipboardGet], cancellation, || true) => result,
    };
    let receipts = read.map_err(|_| "clipboard readback unavailable")?;
    if valid_receipts(&[AtomOp::ClipboardGet], &receipts)
        && receipts.first().and_then(|r| r.clipboard_text.as_ref()) == Some(expected)
    {
        Ok(())
    } else {
        Err("clipboard readback did not confirm the requested value")
    }
}
