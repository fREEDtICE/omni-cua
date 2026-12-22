//! Completion is a claim about one goal and one observation sent to the model.
//! A write invalidates its input frame before dispatch, including interrupted writes.
use crate::frame_wait::wait_cancelled;
use crate::steer::{ActiveSteerGuard, wait_urgent_steer};
use crate::task_context::TaskContext;
use omni_cua_model::{ModelImage, ModelMessage};
use omni_cua_protocol::{AtomOp, AtomReceipt, FramePacket};
use std::sync::Arc;

pub(crate) type Verdict = Result<(), &'static str>;

pub(crate) struct Proposal {
    pub(crate) revision: u64,
    pub(crate) image: Option<u64>,
    observed: Option<u64>,
    image_expected: bool,
    changed: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Evidence {
    Receipt,
    Settled,
    Image,
}

#[derive(Clone)]
struct Observation {
    seq: u64,
    display: Option<String>,
    size: (u32, u32),
    image: Option<ModelImage>,
}

struct Write {
    required: Evidence,
    display: Option<String>,
    start_seq: u64,
    acknowledged_at: Option<(u64, ModelImage)>,
    before: Option<Observation>,
}

#[derive(Default)]
pub(crate) struct Completion {
    revision: u64,
    presented: Option<Observation>,
    write: Option<Write>,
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
        if self.write.is_some() && self.post_image() != Some(seq) {
            return None;
        }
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

    // A frame captured during inference can still be the current context.
    // Only expose the exact pre-dispatch image retained at acknowledgement.
    // Its sequence cannot pass post_image's strictly-after-ack condition.
    pub(crate) fn unseen_baseline(&self, frame: &FramePacket) -> Option<ModelImage> {
        let write = self.write.as_ref()?;
        let (seq, image) = write.acknowledged_at.as_ref()?;
        (write.required == Evidence::Receipt
            && *seq == frame.frame_seq
            && *seq == write.start_seq
            && *seq > self.presented.as_ref()?.seq)
            .then(|| image.clone())
    }

    pub(crate) fn replace_goal(&mut self, goal: &str) {
        self.write = None;
        self.unconfirmed.clear();
        self.failed_open = false;
        self.clipboard = None;
        self.evidence = crate::verification::Evidence::default();
        self.amend(goal);
    }

    pub(crate) fn amend(&mut self, instruction: &str) {
        self.evidence.amend(instruction);
        self.revision = self.revision.saturating_add(1);
        // A previous goal cannot authorize a private read after an ambiguous amendment.
        self.clipboard = literal_clipboard_target(instruction)
            .or_else(|| self.clipboard.as_ref().map(|_| ClipboardTarget::Revoked));
    }

    pub(crate) fn begin_batch(
        &mut self,
        atoms: &[AtomOp],
        display: &Option<String>,
        start_seq: u64,
    ) -> bool {
        if let Some(ClipboardTarget::Required { written, .. }) = &mut self.clipboard
            && atoms
                .iter()
                .any(|op| matches!(op, AtomOp::ClipboardSet { .. }))
        {
            *written = false;
        }
        // Clipboard reads/writes and waiting cannot replace a previous UI write.
        let changed = atoms.iter().any(|op| {
            !crate::task_context::is_read_only_atom(op)
                && !matches!(op, AtomOp::Sleep { .. } | AtomOp::ClipboardSet { .. })
        });
        if changed {
            let needs_image = self
                .write
                .as_ref()
                .is_some_and(|w| w.required == Evidence::Image)
                || atoms.iter().any(|op| {
                    matches!(
                        op,
                        AtomOp::PointerDown { .. }
                            | AtomOp::PointerUp { .. }
                            | AtomOp::Wheel { .. }
                    ) || (self.failed_open && matches!(op, AtomOp::KeyDown { .. }))
                });
            self.write = Some(Write {
                required: if needs_image {
                    Evidence::Image
                } else {
                    Evidence::Receipt
                },
                display: display.clone(),
                start_seq,
                acknowledged_at: None,
                before: self.presented.clone(),
            });
        }
        changed
    }

    pub(crate) fn interrupted(&mut self, atoms: &[AtomOp]) {
        if atoms
            .iter()
            .any(|op| !crate::task_context::is_read_only_atom(op))
        {
            self.unconfirmed.push_back(atoms.to_vec());
        }
    }

    pub(crate) fn acknowledge(&mut self, atoms: &[AtomOp], fence: Option<(u64, ModelImage)>) {
        self.evidence.confirmed(atoms);
        if self
            .unconfirmed
            .front()
            .is_some_and(|pending| pending == atoms || cursor_replaced(pending, atoms))
        {
            self.unconfirmed.pop_front();
        }
        if let (Some(write), Some(frame)) = (&mut self.write, fence) {
            write.acknowledged_at = Some(frame);
            // A fallback gesture still needs a subsequent frame and decision.
            if self.failed_open && paired_input(atoms) {
                self.failed_open = false;
            }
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

    // Perform the byte comparison outside both synchronization guards.
    fn post_image(&self) -> Option<u64> {
        let write = self.write.as_ref()?;
        let frame = self.presented.as_ref()?;
        let img = &frame.image.as_ref()?.bytes;
        let (base, at_ack) = write.acknowledged_at.as_ref()?;
        (frame.seq > *base
            && img != &at_ack.bytes
            && img != &write.before.as_ref()?.image.as_ref()?.bytes)
            .then_some(frame.seq)
    }

    pub(crate) fn snapshot(&self, messages: &[ModelMessage]) -> Proposal {
        let last_image = messages.iter().rev().find_map(|m| m.image.as_ref());
        let frame_image = self.presented.as_ref().and_then(|f| f.image.as_ref());
        let image = self.presented.as_ref().and_then(|frame| {
            Arc::ptr_eq(&frame_image?.bytes, &last_image?.bytes).then_some(frame.seq)
        });
        Proposal {
            revision: self.revision,
            image,
            observed: self.presented.as_ref().map(|f| f.seq),
            image_expected: frame_image.is_some() || last_image.is_some(),
            changed: self.post_image().is_some(),
        }
    }

    pub(crate) fn needs_observation(&mut self, settle: bool) -> bool {
        if settle
            && let Some(write) = &mut self.write
            && write.required == Evidence::Receipt
        {
            write.required = Evidence::Settled;
        }
        settle
            || self.failed_open
            || (self
                .write
                .as_ref()
                .is_some_and(|w| w.required == Evidence::Image)
                && self.post_image().is_none())
    }

    pub(crate) fn reserve_final_decision(&mut self) -> bool {
        if self.failed_open {
            return false;
        }
        if let Some(write) = &mut self.write {
            write.required = Evidence::Image;
            return self.post_image().is_some();
        }
        matches!(
            self.clipboard,
            Some(ClipboardTarget::Required { written: true, .. })
        )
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
        if self.write.is_none()
            && matches!(
                self.clipboard,
                Some(ClipboardTarget::Required { written: true, .. })
            )
        {
            return Ok(());
        }
        if self.frame_size(display).is_none() || proposal.observed != current {
            return Err("stale post-action observation at completion");
        }
        if proposal.image_expected && proposal.image != current {
            return Err("post-action image was not sent to the model");
        }
        let Some(write) = &self.write else {
            return Ok(());
        };
        if write.required == Evidence::Receipt {
            return Ok(());
        }
        let frame = self
            .presented
            .as_ref()
            .ok_or("missing post-action observation")?;
        let visual = write.required == Evidence::Image
            || frame.image.is_some()
            || write
                .before
                .as_ref()
                .is_some_and(|before| before.image.is_some());
        if write.display != *display
            || Some(frame.seq) != proposal.observed
            || frame.seq <= write.start_seq
            || (visual && !proposal.changed)
        {
            return Err("missing changed post-action image for the active display");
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
    atoms.len() == receipts.len()
        && atoms.iter().zip(receipts).enumerate().all(|(i, (op, r))| {
            r.index == i && r.op == op.op_name() && r.ok && r.error_code.is_none()
        })
}

/// Match the exact image at acknowledgement, including a frame seen during inference.
/// Both node implementations cache images by sequence. A miss leaves no usable proof.
pub(crate) async fn acknowledged_frame(
    ctx: &mut TaskContext<'_>,
    steer: &mut ActiveSteerGuard,
    seq: u64,
) -> Option<(u64, ModelImage)> {
    // Non-visual operations may still report intermediate frames for observation.
    // Only the later boundary is eligible to establish an effect.
    if ctx.completion.write.as_ref()?.required == Evidence::Image {
        ctx.last_frame_seq = seq;
    }
    if let Some(Observation {
        seq: known,
        image: Some(image),
        ..
    }) = &ctx.completion.write.as_ref()?.before
        && seq == *known
    {
        return Some((seq, image.clone()));
    }
    let (urgent, hub) = steer.split_mut();
    tokio::select! {
        biased;
        _ = wait_cancelled(ctx.cancel_rx,ctx.sdk_cancel_rx) => None,
        _ = tokio::time::sleep_until(ctx.deadline) => None,
        _ = wait_urgent_steer(urgent,hub) => None,
        image = ctx.device.latest_frame_image(seq) => image.filter(|im| !im.bytes.is_empty()).map(|im| (seq, ModelImage { mime_type: im.mime_type.to_string(), bytes: im.bytes })),
    }
}

/// Runs at most one private, read-only probe on an explicit literal write goal. The
/// value is compared in memory and never appended to history, traces or public SSE.
pub(crate) async fn readback(ctx: &mut TaskContext<'_>, steer: &mut ActiveSteerGuard) -> Verdict {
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
    let read = tokio::select! {
        biased;
        _ = wait_cancelled(ctx.cancel_rx,ctx.sdk_cancel_rx) => return Err("verification cancelled"),
        _ = tokio::time::sleep_until(ctx.deadline) => return Err("verification timed out"),
        _ = wait_urgent_steer(urgent,hub) => return Err("goal changed during verification"),
        result = ctx.device.execute_atoms(vec![AtomOp::ClipboardGet]) => result,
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
