//! Persistent session memory, two-watermark deterministic epoch compaction (L1 image offload
//! and L2 structured ledger folding), and lightweight read-only status snapshots for control-plane
//! routers (`Wave 7A`).

use crate::prefix_cache::{AppendOnlySession, PrefixError, SessionEntry, default_system_prompt};
use omni_cua_model::{
    CompactionMode, ContextConfig, DEFAULT_COMPACTION_TARGET_RATIO, ModelImage, ModelMessage,
};
use omni_cua_protocol::{CoordSpace, DeployMode, DeviceProfile, StreamConfig};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use thiserror::Error;

const ESTIMATED_TOKENS_PER_IMAGE: u64 = 1024;
const MAX_RECENT_LEDGER_ITEMS: usize = 6;
const MAX_LEDGER_ITEM_CHARS: usize = 160;
const KEEP_RECENT_TAIL_ENTRIES: usize = 2;

fn default_max_steps() -> u32 {
    32
}

fn default_timeout_ms() -> u64 {
    120_000
}

fn default_max_stagnant_steps() -> u32 {
    3
}

/// Task execution request submitted to `SessionBrain` / `POST /v1/sessions/{id}/tasks`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRequest {
    pub goal: String,
    #[serde(default = "default_max_steps")]
    pub max_steps: u32,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub dry_run: bool,
    /// Consecutive quiet observations before an advisory, never a task budget.
    #[serde(default = "default_max_stagnant_steps")]
    pub max_stagnant_steps: u32,
    #[serde(default)]
    pub stream_config: StreamConfig,
    #[serde(default)]
    pub context_mode: ContextMode,
}

/// Controls whether a `run_task` call inherits persisted session history (`continue`, default)
/// or clears prior conversation entries while preserving the immutable `SealedPrefix` (`fresh`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextMode {
    #[default]
    Continue,
    Fresh,
}

/// Lifecycle phase of a `SessionBrain` reported in [`SessionStatus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    Idle,
    Running,
    Closed,
}

/// Compact, zero-image read-only status snapshot designed for external control-plane routers
/// (`<300` tokens) and operational observability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub session_id: String,
    pub deploy_mode: DeployMode,
    pub phase: SessionPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_goal: Option<String>,
    pub completed_tasks: u32,
    pub compaction_count: u32,
    pub history_entries: usize,
    pub images_in_memory: usize,
    pub estimated_prompt_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reported_prompt_tokens: Option<u64>,
    pub pending_queue_len: usize,
    pub recent_ledger: Vec<String>,
}

/// Structured telemetry describing a single epoch compaction pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompactionReport {
    pub(crate) level: &'static str,
    pub(crate) before_tokens: u64,
    pub(crate) after_tokens: u64,
    pub(crate) dropped_images: usize,
    pub(crate) folded_entries: usize,
    pub(crate) compaction_count: u32,
}

/// Hard-guard error emitted when even the irreducible anchor (`SealedPrefix + active goal + 1 frame`)
/// cannot fit within the configured `context_window`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum CompactionError {
    #[error(
        "context_window ({context_window} tokens) is too small to fit static prefix and latest frame (requires ~{required_tokens} tokens)"
    )]
    ContextWindowTooSmall {
        required_tokens: u64,
        context_window: u32,
    },
}

#[derive(Debug, Clone, Copy)]
struct UsageAnchor {
    prompt_tokens: u64,
    at_max_seq: u64,
    at_image_count: usize,
}

/// Exact memory watermark captured right when a `ModelTurnRequest` is built (before streaming
/// `ActionBatch` execution can append new receipts or scan results).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SentTurnSnapshot {
    pub(crate) max_seq: u64,
    pub(crate) image_count: usize,
}

/// Owned conversation state checked out exclusively by the active task and returned on drop.
#[derive(Debug, Default)]
pub(crate) struct WorkingMemory {
    pub(crate) archive: crate::archive::Archive,
    pub(crate) recall_pair: bool,
    session: Option<AppendOnlySession>,
    pub(crate) turn_images: HashMap<u64, ModelImage>,
    pub(crate) tool_feedback: Option<Vec<String>>,
    usage_anchor: Option<UsageAnchor>,
    pub(crate) compaction_count: u32,
    pub(crate) completed_tasks: u32,
    recent_ledger: VecDeque<String>,
}

impl WorkingMemory {
    /// Initializes `SealedPrefix` on first task, or reuses it across tasks (`Continue` keeps
    /// history; `Fresh` clears entries & images while keeping the immutable `SealedPrefix`).
    pub(crate) fn ensure_session(
        &mut self,
        coord_space: CoordSpace,
        format: omni_cua_model::ActionFormat,
        initial_profile: &DeviceProfile,
    ) -> Result<&mut AppendOnlySession, PrefixError> {
        if self.session.is_none() {
            use omni_cua_model::ActionFormat;
            let native = format == ActionFormat::Native;
            let prompt = match format {
                ActionFormat::Native => crate::tool_schema::SYSTEM.to_string(),
                ActionFormat::Playbook => crate::playbook::SYSTEM.to_string(),
                ActionFormat::Json => default_system_prompt(coord_space),
            };
            self.session = Some(AppendOnlySession::build(&prompt, initial_profile, native)?);
        }
        match self.session.as_mut() {
            Some(session) => Ok(session),
            None => Err(PrefixError::EmptySystemPrompt),
        }
    }

    /// Wipes prior conversation entries, images, usage anchor, and ledger while keeping
    /// the immutable `SealedPrefix` intact (`SteerMode::PreemptReset`).
    pub(crate) fn reset_for_preempt(&mut self) {
        if let Some(session) = self.session.as_mut() {
            session.clear_entries();
        }
        self.archive.reset();
        self.recall_pair = false;
        self.turn_images.clear();
        self.usage_anchor = None;
        self.recent_ledger.clear();
    }

    pub(crate) fn append_turn(
        &mut self,
        role: impl Into<String>,
        content: impl Into<String>,
    ) -> u64 {
        match self.session.as_mut() {
            Some(session) => session.append_turn(role, content),
            None => 0,
        }
    }

    pub(crate) fn feedback(&mut self, message: String) {
        if let Some(items) = &mut self.tool_feedback {
            items.push(message);
        } else {
            self.append_turn("user", message);
        }
    }

    pub(crate) fn prefix_json(&self) -> Option<String> {
        self.session
            .as_ref()
            .map(|s| String::from_utf8_lossy(s.prefix().canonical_bytes()).into_owned())
    }

    pub(crate) fn record_task_outcome(&mut self, outcome: &str, detail: &str) {
        if self.session.is_none() {
            return;
        }
        if outcome == "completed" {
            self.completed_tasks = self.completed_tasks.saturating_add(1);
        }
        // The already redacted conclusion belongs to the model history. Only the
        // public ledger should use the lossy preview below.
        let entry = format!("task_outcome({outcome}): {detail}");
        self.append_turn("user", entry.clone());
        self.push_ledger_note(entry);
    }

    pub(crate) fn push_ledger_note(&mut self, note: impl AsRef<str>) {
        let compact = status_text(note.as_ref());
        if compact.is_empty() {
            return;
        }
        if self.recent_ledger.len() >= MAX_RECENT_LEDGER_ITEMS {
            self.recent_ledger.pop_front();
        }
        self.recent_ledger.push_back(compact);
    }

    pub(crate) fn snapshot_sent_turn(&self) -> SentTurnSnapshot {
        let max_seq = self
            .session
            .as_ref()
            .and_then(|s| s.entries().iter().map(|e| e.seq).max())
            .unwrap_or(0);
        SentTurnSnapshot {
            max_seq,
            image_count: self.turn_images.len(),
        }
    }

    pub(crate) fn note_upstream_usage(&mut self, prompt_tokens: u64, sent: SentTurnSnapshot) {
        self.usage_anchor = Some(UsageAnchor {
            prompt_tokens,
            at_max_seq: sent.max_seq,
            at_image_count: sent.image_count,
        });
    }

    pub(crate) fn estimate_prompt_tokens(&self) -> u64 {
        let Some(session) = self.session.as_ref() else {
            return 0;
        };
        if let Some(anchor) = self.usage_anchor {
            let delta_text: u64 = session
                .entries()
                .iter()
                .filter(|e| e.seq > anchor.at_max_seq)
                .map(|e| estimate_text_tokens(&e.content))
                .sum();
            let delta_images = self.turn_images.len().saturating_sub(anchor.at_image_count) as u64;
            return anchor
                .prompt_tokens
                .saturating_add(delta_text)
                .saturating_add(delta_images.saturating_mul(ESTIMATED_TOKENS_PER_IMAGE));
        }
        self.estimate_structural_tokens()
    }

    fn estimate_structural_tokens(&self) -> u64 {
        let Some(session) = self.session.as_ref() else {
            return 0;
        };
        let prefix_tokens = bytes_to_tokens(session.prefix().canonical_bytes().len());
        let text_tokens: u64 = session
            .entries()
            .iter()
            .map(|e| estimate_text_tokens(&e.content))
            .sum();
        let img_tokens = (self.turn_images.len() as u64).saturating_mul(ESTIMATED_TOKENS_PER_IMAGE);
        prefix_tokens
            .saturating_add(text_tokens)
            .saturating_add(img_tokens)
    }

    /// Runs two-watermark epoch compaction (when configured & triggered) and returns the
    /// ready-to-send message sequence plus an optional [`CompactionReport`].
    pub(crate) fn prepare_turn_messages(
        &mut self,
        cfg: ContextConfig,
        pin_after: Option<u64>,
    ) -> Result<(Vec<ModelMessage>, Option<CompactionReport>), CompactionError> {
        let min_images = if std::mem::take(&mut self.recall_pair) {
            2
        } else {
            1
        };
        let keep = cfg.effective_keep_images().max(min_images);
        let before_tokens = self.estimate_prompt_tokens();
        let mut dropped_images = 0usize;
        let mut folded_entries = 0usize;
        let mut level: Option<&'static str> = None;

        // 1. Hard image cap (batch offload down to `effective_keep_images()` preserves KV cache
        //    across intermediate turns when `keep < max`).
        if let Some(max_images) = cfg.max_context_images
            && self.turn_images.len() > max_images
        {
            let compact_text = cfg.compaction_mode == CompactionMode::Deterministic;
            let dropped = self.offload_oldest_images(keep, compact_text);
            if dropped > 0 {
                dropped_images = dropped_images.saturating_add(dropped);
                self.usage_anchor = None;
                level = Some("l1_image_offload");
            }
        }

        // 2. Two-watermark deterministic epoch compaction against `context_window`.
        if cfg.compaction_mode == CompactionMode::Deterministic
            && let Some(window) = cfg.context_window
        {
            let window_u64 = u64::from(window);
            let high_watermark = ((f64::from(window) * f64::from(cfg.effective_trigger_ratio()))
                .floor() as u64)
                .max(1);
            let target_tokens = ((f64::from(window) * f64::from(DEFAULT_COMPACTION_TARGET_RATIO))
                .floor() as u64)
                .max(1);

            if self.estimate_prompt_tokens() >= high_watermark {
                // Level 1: batch offload older frame images down to `keep_recent_images`.
                let dropped = self.offload_oldest_images(keep, true);
                if dropped > 0 {
                    dropped_images = dropped_images.saturating_add(dropped);
                    self.usage_anchor = None;
                    level = Some("l1_image_offload");
                }

                // Level 2: deterministic structured ledger folding if still at/above watermark.
                let after_l1 = self.estimate_prompt_tokens();
                if after_l1 >= high_watermark || after_l1 > window_u64 {
                    let folded = self.fold_history_into_ledger(target_tokens, pin_after);
                    if folded > 0 {
                        folded_entries = folded_entries.saturating_add(folded);
                        self.usage_anchor = None;
                        level = Some("l2_deterministic_ledger");
                    }
                }

                // Emergency visual trim: keep only the latest screenshot if still over window.
                if self.estimate_prompt_tokens() > window_u64 && self.turn_images.len() > 1 {
                    let extra_dropped = self.offload_oldest_images(min_images, true);
                    if extra_dropped > 0 {
                        dropped_images = dropped_images.saturating_add(extra_dropped);
                        self.usage_anchor = None;
                        if level.is_none() {
                            level = Some("l1_image_offload");
                        }
                    }
                }

                let final_est = self.estimate_prompt_tokens();
                if final_est > window_u64 {
                    return Err(CompactionError::ContextWindowTooSmall {
                        required_tokens: final_est,
                        context_window: window,
                    });
                }
            }
        }

        let report = level.map(|lvl| {
            self.compaction_count = self.compaction_count.saturating_add(1);
            let after_tokens = self.estimate_prompt_tokens();
            self.push_ledger_note(format!(
                "compacted({lvl}): {before_tokens}->{after_tokens} tok (-{dropped_images} img, -{folded_entries} entries)"
            ));
            CompactionReport {
                level: lvl,
                before_tokens,
                after_tokens,
                dropped_images,
                folded_entries,
                compaction_count: self.compaction_count,
            }
        });

        let messages = self
            .session
            .as_ref()
            .map(|s| {
                s.entries()
                    .iter()
                    .map(|e| ModelMessage {
                        role: e.role.clone(),
                        content: e.content.clone(),
                        image: self.turn_images.get(&e.seq).cloned(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok((messages, report))
    }

    fn offload_oldest_images(&mut self, keep_recent: usize, compact_frame_text: bool) -> usize {
        let Some(session) = self.session.as_mut() else {
            return 0;
        };
        let image_seqs: Vec<u64> = session
            .entries()
            .iter()
            .filter_map(|e| self.turn_images.contains_key(&e.seq).then_some(e.seq))
            .collect();
        if image_seqs.len() <= keep_recent {
            return 0;
        }
        let drop_count = image_seqs.len() - keep_recent;
        let dropped_seqs: HashSet<u64> = image_seqs.into_iter().take(drop_count).collect();
        let before = self.turn_images.len();
        self.turn_images
            .retain(|seq, _| !dropped_seqs.contains(seq));
        let actually_dropped = before.saturating_sub(self.turn_images.len());

        if compact_frame_text && actually_dropped > 0 {
            let updated: Vec<SessionEntry> = session
                .entries()
                .iter()
                .cloned()
                .map(|mut e| {
                    if dropped_seqs.contains(&e.seq) && e.content.starts_with("frame_delta:") {
                        e.content = format!("frame_delta(compacted): seq={}", e.seq);
                    }
                    e
                })
                .collect();
            session.replace_entries(updated);
        }
        actually_dropped
    }

    fn fold_history_into_ledger(&mut self, target_tokens: u64, pin_after: Option<u64>) -> usize {
        let Some(session) = self.session.as_mut() else {
            return 0;
        };
        let entries = session.entries();
        if entries.len() <= KEEP_RECENT_TAIL_ENTRIES + 1 {
            return 0;
        }

        // Pin: active goal (latest `goal:` entry), any active `user_steer:` / `user_subgoal:`
        // entries appended after it, all entries holding images, and the most recent tail entries.
        let active_goal_idx = entries.iter().rposition(|e| e.content.starts_with("goal:"));
        let tail_start = entries.len().saturating_sub(KEEP_RECENT_TAIL_ENTRIES);
        let mut pinned_indices: HashSet<usize> = (tail_start..entries.len()).collect();
        // An observation without image bytes is still newer than earlier screenshots.
        // Keep its version through scans and other read-only turns.
        if let Some(idx) = entries.iter().rposition(|e| {
            e.content.starts_with("frame_delta:") || e.content.starts_with("pre_action_frame:")
        }) {
            pinned_indices.insert(idx);
        }
        if let Some(idx) = active_goal_idx {
            pinned_indices.insert(idx);
            for (i, e) in entries.iter().enumerate().skip(idx + 1) {
                if e.content.starts_with("user_steer:") || e.content.starts_with("user_subgoal:") {
                    pinned_indices.insert(i);
                }
            }
        }
        for (idx, e) in entries.iter().enumerate() {
            if self.turn_images.contains_key(&e.seq) || pin_after.is_some_and(|seq| e.seq > seq) {
                pinned_indices.insert(idx);
            }
        }

        let mut compactable = Vec::new();
        let mut kept = Vec::new();
        for (idx, e) in entries.iter().enumerate() {
            if pinned_indices.contains(&idx) {
                kept.push(e.clone());
            } else {
                compactable.push(e.clone());
            }
        }
        if compactable.is_empty() {
            return 0;
        }

        let max_ledger_chars = usize::try_from(target_tokens.saturating_mul(2))
            .unwrap_or(2048)
            .clamp(256, 4096);
        let ledger_text = build_deterministic_ledger(&compactable, max_ledger_chars);
        let ledger_seq = session.allocate_seq();
        let mut replaced = Vec::with_capacity(kept.len() + 1);
        replaced.push(SessionEntry {
            seq: ledger_seq,
            role: "user".to_string(),
            content: ledger_text,
        });
        replaced.extend(kept);

        let kept_seqs: HashSet<u64> = replaced.iter().map(|e| e.seq).collect();
        self.turn_images.retain(|seq, _| kept_seqs.contains(seq));
        let folded_count = compactable.len();
        session.replace_entries(replaced);
        folded_count
    }

    fn snapshot_counts(&self) -> (usize, usize, u64, Option<u64>, u32, u32, Vec<String>) {
        let entries = self.session.as_ref().map_or(0, |s| s.entries().len());
        let imgs = self.turn_images.len();
        let est = self.estimate_prompt_tokens();
        let reported = self.usage_anchor.map(|a| a.prompt_tokens);
        (
            entries,
            imgs,
            est,
            reported,
            self.compaction_count,
            self.completed_tasks,
            self.recent_ledger.iter().cloned().collect(),
        )
    }
}

/// Session-scoped durable memory + live read-only status cache held inside `SessionBrain`.
///
/// Locked only in short synchronous critical sections — NEVER held across `.await`.
#[derive(Debug)]
pub(crate) struct SessionMemory {
    archive: crate::archive::Control,
    working: Option<WorkingMemory>,
    status: SessionStatus,
}

impl SessionMemory {
    pub(crate) fn new(session_id: String, deploy_mode: DeployMode) -> Self {
        let working = WorkingMemory::default();
        Self {
            archive: working.archive.control.clone(),
            working: Some(working),
            status: SessionStatus {
                session_id,
                deploy_mode,
                phase: SessionPhase::Idle,
                active_goal: None,
                completed_tasks: 0,
                compaction_count: 0,
                history_entries: 0,
                images_in_memory: 0,
                estimated_prompt_tokens: 0,
                last_reported_prompt_tokens: None,
                pending_queue_len: 0,
                recent_ledger: Vec::new(),
            },
        }
    }

    pub(crate) fn status(&self) -> SessionStatus {
        self.status.clone()
    }

    pub(crate) fn mark_closed(&mut self) {
        self.archive.close();
        self.working.take();
        self.status.phase = SessionPhase::Closed;
        self.status.active_goal = None;
        self.status.pending_queue_len = 0;
    }

    fn sync_from_working(&mut self, working: &WorkingMemory) {
        let (entries, imgs, est, reported, compactions, completed, ledger) =
            working.snapshot_counts();
        self.status.history_entries = entries;
        self.status.images_in_memory = imgs;
        self.status.estimated_prompt_tokens = est;
        self.status.last_reported_prompt_tokens = reported;
        self.status.compaction_count = compactions;
        self.status.completed_tasks = completed;
        self.status.recent_ledger = ledger;
    }
}

/// Cancellation-safe RAII checkout guard ensuring [`WorkingMemory`] is always returned to
/// `SessionBrain` and `phase` reverts from `Running` to `Idle` even if the task future drops.
pub(crate) struct WorkingMemoryGuard {
    slot: Arc<Mutex<SessionMemory>>,
    working: Option<WorkingMemory>,
}

impl WorkingMemoryGuard {
    pub(crate) fn checkout(slot: Arc<Mutex<SessionMemory>>, goal: &str) -> Self {
        let working = if let Ok(mut guard) = slot.lock() {
            if guard.status.phase != SessionPhase::Closed {
                guard.status.phase = SessionPhase::Running;
                let trimmed = status_text(goal);
                guard.status.active_goal = (!trimmed.is_empty()).then_some(trimmed);
                guard.status.pending_queue_len = 0;
            }
            guard.working.take().unwrap_or_default()
        } else {
            WorkingMemory::default()
        };
        Self {
            slot,
            working: Some(working),
        }
    }

    pub(crate) fn working_mut(&mut self) -> &mut WorkingMemory {
        self.working.get_or_insert_with(WorkingMemory::default)
    }

    pub(crate) fn set_active_goal(&self, redacted_goal: &str) {
        if let Ok(mut guard) = self.slot.lock()
            && guard.status.phase != SessionPhase::Closed
        {
            let trimmed = status_text(redacted_goal);
            guard.status.active_goal = (!trimmed.is_empty()).then_some(trimmed);
        }
    }

    pub(crate) fn sync_status(&self) {
        if let Some(working) = self.working.as_ref()
            && let Ok(mut guard) = self.slot.lock()
        {
            guard.sync_from_working(working);
        }
    }
}

impl Drop for WorkingMemoryGuard {
    fn drop(&mut self) {
        let Some(working) = self.working.take() else {
            return;
        };
        if let Ok(mut guard) = self.slot.lock() {
            if guard.status.phase == SessionPhase::Closed {
                return;
            }
            working.archive.idle();
            guard.sync_from_working(&working);
            if guard.status.phase == SessionPhase::Running {
                guard.status.phase = SessionPhase::Idle;
            }
            guard.status.active_goal = None;
            guard.status.pending_queue_len = 0;
            guard.working = Some(working);
        }
    }
}

fn estimate_text_tokens(text: &str) -> u64 {
    bytes_to_tokens(text.len())
}

fn bytes_to_tokens(len: usize) -> u64 {
    (len as u64).div_ceil(3)
}

// Inspect a fixed-size decoded prefix across Base64 line wraps, including short images
// that fit in an ordinary word. Never decode or store an entire image for a preview.
fn encoded_image_header(text: &str) -> bool {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let mut data = text.bytes().filter(|b| !b.is_ascii_whitespace());
    let mut quartet = [0; 4];
    for byte in &mut quartet {
        *byte = match data.next() {
            Some(b'-') => b'+',
            Some(b'_') => b'/',
            Some(b) => b,
            None => return false,
        };
    }
    let mut raw = [0; 3];
    matches!(STANDARD.decode_slice(quartet, &mut raw), Ok(3))
        && matches!(
            &raw,
            b"\x89PN"
                | b"\xff\xd8\xff"
                | b"GIF"
                | b"RIF"
                | b"II*"
                | b"MM\0"
                | b"<sv"
                | b"<?x"
                | b"qoi"
                | [b'B', b'M', _]
                | [0, 0, 0..=2]
                | [b'P', b'1'..=b'7', b' ' | b'\t' | b'\r' | b'\n' | b'#']
        )
}

/// Mask before truncation. Only the public preview is lossy.
fn status_text(text: &str) -> String {
    let mut preview = String::new();
    let mut continuation = false;
    let encoded = |c: char| c.is_ascii_alphanumeric() || "+/=_-".contains(c);
    let mut rest = text.trim();
    while !rest.is_empty() {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let word = &rest[..end];
        let lower = word.to_ascii_lowercase();
        let hidden = (continuation && word.starts_with(encoded))
            || lower.contains("data:image/")
            || lower.contains("image_base64")
            || word.split(|c| !encoded(c)).any(|run| run.len() >= 24)
            || word
                .char_indices()
                .any(|(i, c)| encoded(c) && encoded_image_header(&rest[i..]));
        if hidden {
            if !continuation {
                preview.push_str("[image]");
            }
            continuation = !word.ends_with('=');
        } else {
            preview.push_str(word);
            continuation = false;
        }
        let tail = &rest[end..];
        rest = tail.trim_start();
        preview.push_str(&tail[..tail.len() - rest.len()]);
        if preview.len() > MAX_LEDGER_ITEM_CHARS * 4 {
            break;
        }
    }
    truncate_chars(&preview, MAX_LEDGER_ITEM_CHARS)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

fn build_deterministic_ledger(entries: &[SessionEntry], max_chars: usize) -> String {
    let mut milestones: Vec<String> = Vec::new();
    let mut latest_foreground: Option<String> = None;
    let mut latest_display: Option<String> = None;
    let mut latest_scan_apps: Option<String> = None;

    for e in entries {
        let c = e.content.as_str();
        if c.starts_with("compacted_session_ledger(") {
            let carried = c.split_once("): ").map_or(c, |(_, body)| body);
            milestones.push(truncate_chars(carried, 240));
        } else if c.starts_with("task_outcome(")
            || c.starts_with("goal:")
            || c.starts_with("user_steer:")
            || c.starts_with("user_subgoal:")
        {
            milestones.push(truncate_chars(c, 180));
        } else if c.starts_with("action_receipts ")
            || c.starts_with("action_error ")
            || c.starts_with("dry_run_receipts:")
        {
            let head = c.split(':').next().unwrap_or(c);
            let ok_tag = if c.contains("\"ok\":false") || c.starts_with("action_error ") {
                "err"
            } else {
                "ok"
            };
            milestones.push(format!("{head}={ok_tag}"));
        } else if c.starts_with("foreground_update:") {
            latest_foreground = Some(truncate_chars(c, 120));
        } else if c.starts_with("display_switched:") {
            latest_display = Some(truncate_chars(c, 160));
        } else if c.starts_with("scan_apps_result(") {
            latest_scan_apps = Some(truncate_chars(c, 220));
        }
    }

    let mut sections: Vec<String> = Vec::new();
    if !milestones.is_empty() {
        sections.push(milestones.join(" | "));
    }
    if let Some(d) = latest_display {
        sections.push(d);
    }
    if let Some(fg) = latest_foreground {
        sections.push(fg);
    }
    if let Some(apps) = latest_scan_apps {
        sections.push(apps);
    }
    let body = if sections.is_empty() {
        format!("{} earlier turns compacted", entries.len())
    } else {
        sections.join("; ")
    };
    let prefix = format!("compacted_session_ledger({} entries): ", entries.len());
    let budget = max_chars.saturating_sub(prefix.len()).max(64);
    format!("{prefix}{}", truncate_chars(&body, budget))
}
