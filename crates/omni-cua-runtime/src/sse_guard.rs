use crate::task_context::TaskContext;
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_model::{ModelEvent, ModelTransport, redact_secrets};
use omni_cua_protocol::{AtomErrorCode, SseEvent};

impl TaskContext<'_> {
    pub(crate) async fn emit(&mut self, event: SseEvent) -> bool {
        if self.terminated {
            return false;
        }
        if let Some(reason) = omni_fail_point_return!(
            "runtime::session::sse_emit_error",
            "simulated SSE emit channel failure"
        ) {
            self.fail_and_emit(AtomErrorCode::InternalError, reason)
                .await;
            return false;
        }
        // Never gate input release on a slow SSE consumer. Reserve space
        // before recording delivery; terminal events are sent after cleanup.
        let Some(Ok(permit)) = self
            .while_connected(self.sse_tx.reserve(), "event delivery")
            .await
        else {
            return false;
        };
        let event = redact_event(event, &self.exact_secrets);
        if let Some(trace) = &self.diagnostics {
            trace.record(self.turn_count, &event, &self.exact_secrets);
        }
        permit.send(event);
        true
    }
}

/// Enforces the SSE explicit-terminus invariant (`docs/01-architecture-design.md` §8.2):
/// every task stream MUST emit at least one and at most one terminal event
/// (`task_completed` | `task_failed` | `task_cancelled` | `task_stagnated`), NEVER silent EOF.
#[derive(Debug, Default)]
pub struct SseStreamTerminus {
    events: Vec<SseEvent>,
    terminated: bool,
}

impl SseStreamTerminus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends an event; ignores any further events once a terminal event has already been emitted.
    pub fn push(&mut self, event: SseEvent) -> bool {
        if self.terminated {
            return false;
        }
        if event.is_terminal() {
            self.terminated = true;
        }
        self.events.push(event);
        true
    }

    pub fn is_terminated(&self) -> bool {
        self.terminated
    }

    /// Finalizes the event stream, synthesizing `TaskFailed` if the producer stopped without
    /// emitting an explicit terminal event.
    pub fn finish(mut self, total_steps: u32, total_elapsed_ms: u64) -> Vec<SseEvent> {
        if !self.terminated {
            self.events.push(SseEvent::TaskFailed {
                reason: "task stream ended without explicit terminal event".to_string(),
                error_code: Some(AtomErrorCode::InternalError),
                total_steps,
                total_elapsed_ms,
            });
            self.terminated = true;
        }
        self.events
    }
}

/// Runs a single model turn into an `SseStreamTerminus`, proving via failpoints that mid-stream
/// aborts ALWAYS emit an explicit `TaskFailed` terminal event rather than silent EOF, and that
/// BOTH token-prefix secrets AND the configured `api_key_env` value are redacted from `reason`.
pub async fn run_task_stream_with_terminus<M: ModelTransport>(transport: &M) -> Vec<SseEvent> {
    let mut terminus = SseStreamTerminus::new();
    let mut step = 0u32;
    let configured_secret = transport
        .config()
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .and_then(|name| std::env::var(name).ok())
        .filter(|val| !val.trim().is_empty());
    let exact_secrets: Vec<String> = configured_secret.into_iter().collect();

    let mut emit = |event| terminus.push(redact_event(event, &exact_secrets));
    if let Some(reason) = omni_fail_point_return!(
        "runtime::session::model_stream_mid_abort",
        "simulated mid-stream model disconnect"
    ) {
        emit(SseEvent::TaskFailed {
            reason: reason.to_string(),
            error_code: Some(AtomErrorCode::InternalError),
            total_steps: step,
            total_elapsed_ms: 0,
        });
        return terminus.finish(step, 0);
    }

    match transport.next_turn().await {
        Ok(model_events) => {
            for ev in model_events {
                match ev {
                    ModelEvent::AssistantDelta(_)
                    | ModelEvent::ToolCalls { .. }
                    | ModelEvent::CommandLine(_) => {
                        emit(SseEvent::TaskFailed {
                            reason: "tools require a bound device session".into(),
                            error_code: Some(AtomErrorCode::InternalError),
                            total_steps: step,
                            total_elapsed_ms: 0,
                        });
                    }
                    ModelEvent::ActionBatch { atoms, raw_macro } => {
                        step = step.saturating_add(1);
                        emit(SseEvent::ActionPlanned {
                            step,
                            atoms,
                            raw_macro,
                        });
                    }
                    ModelEvent::Usage {
                        prompt_tokens,
                        prompt_cache_hit_tokens,
                        completion_tokens,
                        reasoning_tokens: _,
                        ttft_ms,
                    } => {
                        emit(SseEvent::UsageUpdate {
                            prompt_tokens,
                            prompt_cache_hit_tokens,
                            completion_tokens,
                            ttft_ms,
                        });
                    }
                    ModelEvent::Stagnated { reason } => {
                        emit(SseEvent::TaskStagnated {
                            reason,
                            total_steps: step,
                            total_elapsed_ms: 0,
                        });
                    }
                    ModelEvent::Done { summary } => {
                        emit(SseEvent::TaskCompleted {
                            reason: "model reported completion".to_string(),
                            summary,
                            total_steps: step,
                            total_elapsed_ms: 0,
                        });
                    }
                }
            }
        }
        Err(err) => {
            emit(SseEvent::TaskFailed {
                reason: err.to_string(),
                error_code: Some(AtomErrorCode::InternalError),
                total_steps: step,
                total_elapsed_ms: 0,
            });
        }
    }

    terminus.finish(step, 0)
}

/// Sanitize only the outgoing event. Device execution must see the original atoms.
pub(crate) fn redact_event(mut event: SseEvent, secrets: &[String]) -> SseEvent {
    use omni_cua_protocol::{AtomOp, OpenTarget};
    let refs: Vec<_> = secrets.iter().map(String::as_str).collect();
    let clean = |s: &mut String| *s = redact_secrets(s, &refs);
    let optional = |s: &mut Option<String>| {
        if let Some(text) = s {
            clean(text);
        }
    };
    match &mut event {
        SseEvent::SessionReady {
            device_profile: profile,
            session_id,
            ..
        } => {
            clean(session_id);
            optional(&mut profile.display.id);
            if let Some(fg) = &mut profile.foreground {
                clean(&mut fg.app_id);
                clean(&mut fg.title);
            }
            for app in profile
                .installed_apps
                .iter_mut()
                .chain(profile.default_browser.iter_mut())
            {
                clean(&mut app.id);
                clean(&mut app.name);
                optional(&mut app.category);
            }
        }
        SseEvent::ActionPlanned {
            atoms, raw_macro, ..
        } => {
            optional(raw_macro);
            for atom in atoms {
                match atom {
                    AtomOp::TextInput { text } | AtomOp::ClipboardSet { text } => clean(text),
                    AtomOp::ScanApps { query } => optional(query),
                    AtomOp::OsOpen {
                        target: OpenTarget::AppId(s) | OpenTarget::Url(s),
                    } => clean(s),
                    _ => {}
                }
            }
        }
        SseEvent::ActionExecuted {
            receipts,
            foreground_app,
            ..
        } => {
            optional(foreground_app);
            for receipt in receipts {
                clean(&mut receipt.op);
                optional(&mut receipt.error_message);
                optional(&mut receipt.clipboard_text);
            }
        }
        SseEvent::TaskCompleted {
            summary, reason, ..
        } => {
            clean(reason);
            optional(summary);
        }
        SseEvent::TaskFailed { reason, .. }
        | SseEvent::TaskCancelled { reason, .. }
        | SseEvent::TaskStagnated { reason, .. } => clean(reason),
        SseEvent::FrameDelta { .. } | SseEvent::UsageUpdate { .. } => {}
    }
    event
}
