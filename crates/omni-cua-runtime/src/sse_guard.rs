use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_model::{ModelEvent, ModelTransport, redact_secrets};
use omni_cua_protocol::{AtomErrorCode, SseEvent};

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
    let exact_secrets: Vec<&str> = configured_secret.as_deref().into_iter().collect();

    if let Some(reason) = omni_fail_point_return!(
        "runtime::session::model_stream_mid_abort",
        "simulated mid-stream model disconnect"
    ) {
        terminus.push(SseEvent::TaskFailed {
            reason: redact_secrets(&reason, &exact_secrets),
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
                    ModelEvent::ActionBatch { atoms, raw_macro } => {
                        step = step.saturating_add(1);
                        terminus.push(SseEvent::ActionPlanned {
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
                        terminus.push(SseEvent::UsageUpdate {
                            prompt_tokens,
                            prompt_cache_hit_tokens,
                            completion_tokens,
                            ttft_ms,
                        });
                    }
                    ModelEvent::Done { summary } => {
                        terminus.push(SseEvent::TaskCompleted {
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
            terminus.push(SseEvent::TaskFailed {
                reason: redact_secrets(&err.to_string(), &exact_secrets),
                error_code: Some(AtomErrorCode::InternalError),
                total_steps: step,
                total_elapsed_ms: 0,
            });
        }
    }

    terminus.finish(step, 0)
}
