//! Completion is a claim about one goal and one observation sent to the model.
//! A write invalidates its input frame before dispatch, including interrupted writes.
use crate::frame_wait::wait_cancelled;
use crate::steer::{ActiveSteerGuard, wait_urgent_steer};
use crate::task_context::TaskContext;
use omni_cua_model::ModelMessage;
use omni_cua_protocol::{AtomOp, AtomReceipt};
use std::sync::Arc;

pub(crate) type Verdict = Result<(), &'static str>;

pub(crate) struct Proposal {
    pub(crate) revision: u64,
    pub(crate) image: Option<u64>,
    observed: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum Evidence {
    Receipt,
    Settled,
    Image,
}

struct Write {
    required: Evidence,
    display: Option<String>,
    acknowledged_at: Option<(u64, Arc<[u8]>)>,
    before: Option<Arc<[u8]>>,
}

#[derive(Default)]
pub(crate) struct Completion {
    revision: u64,
    pub(crate) latest: Option<(u64, Arc<[u8]>)>,
    write: Option<Write>,
    unconfirmed: std::collections::VecDeque<Vec<AtomOp>>,
    clipboard: Option<ClipboardTarget>,
    pub(crate) failed_open: bool,
}

enum ClipboardTarget {
    Required { expected: String, written: bool },
    Revoked,
}

impl Completion {
    pub(crate) fn replace_goal(&mut self, goal: &str) {
        self.write = None;
        self.unconfirmed.clear();
        self.failed_open = false;
        self.clipboard = None;
        self.amend(goal);
    }

    pub(crate) fn amend(&mut self, instruction: &str) {
        self.revision = self.revision.saturating_add(1);
        // A previous goal cannot authorize a private read after an ambiguous amendment.
        self.clipboard = literal_clipboard_target(instruction)
            .or_else(|| self.clipboard.as_ref().map(|_| ClipboardTarget::Revoked));
    }

    pub(crate) fn begin_batch(&mut self, atoms: &[AtomOp], display: &Option<String>) -> bool {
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
                acknowledged_at: None,
                before: self.latest.as_ref().map(|(_, img)| img.clone()),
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

    pub(crate) fn acknowledge(&mut self, atoms: &[AtomOp], fence: Option<(u64, Arc<[u8]>)>) {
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
    fn post_image(&self) -> Option<(u64, &Arc<[u8]>)> {
        let write = self.write.as_ref()?;
        let (seq, img) = self.latest.as_ref()?;
        let (base, at_ack) = write.acknowledged_at.as_ref()?;
        (seq > base && img != at_ack && img != write.before.as_ref()?).then_some((*seq, img))
    }

    pub(crate) fn snapshot(&self, messages: &[ModelMessage], observed: u64) -> Proposal {
        let image = self.post_image().and_then(|(seq, bytes)| {
            messages
                .iter()
                .filter_map(|m| m.image.as_ref())
                .any(|im| Arc::ptr_eq(bytes, &im.bytes))
                .then_some(seq)
        });
        Proposal {
            revision: self.revision,
            image,
            observed,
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
        let Some(write) = &self.write else {
            return Ok(());
        };
        // Pure receipt decisions may finish in the write turn. After a settle,
        // even a metadata-only device must still be on the observation sent.
        if write.required != Evidence::Receipt || proposal.image.is_some() {
            if write.display != *display || Some(proposal.observed) != current {
                return Err("stale post-action image at completion");
            }
            let visual = write.required == Evidence::Image
                || write.before.is_some()
                || self.latest.is_some();
            if visual
                && (proposal.image != current
                    || !write
                        .acknowledged_at
                        .as_ref()
                        .is_some_and(|(base, _)| proposal.observed > *base))
            {
                return Err("missing changed post-action image for the active display");
            }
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
) -> Option<(u64, Arc<[u8]>)> {
    // Non-visual operations may still report intermediate frames for observation.
    // Only the later boundary is eligible to establish an effect.
    if ctx.completion.write.as_ref()?.required == Evidence::Image {
        ctx.last_frame_seq = seq;
    }
    if let Some((known, bytes)) = &ctx.completion.latest
        && seq == *known
    {
        return Some((seq, bytes.clone()));
    }
    let (urgent, hub) = steer.split_mut();
    tokio::select! {
        biased;
        _ = wait_cancelled(ctx.cancel_rx,ctx.sdk_cancel_rx) => None,
        _ = tokio::time::sleep_until(ctx.deadline) => None,
        _ = wait_urgent_steer(urgent,hub) => None,
        image = ctx.device.latest_frame_image(seq) => image.filter(|im| !im.bytes.is_empty()).map(|im| (seq, im.bytes)),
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
