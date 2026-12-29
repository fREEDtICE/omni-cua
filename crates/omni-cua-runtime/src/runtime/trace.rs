//! W1. A single bounded writer per enabled run. The device and model tasks
//! never wait for disk, the consumer, or a diagnostic queue slot.
use super::{Driver, Models, control::Control};
use crate::{
    perf_trace::{PERF_TRACE_ENV, PerfTracer},
    planner::Agent,
};
use omni_cua_model::diagnostics::{TaskTrace, Wire, WireEvent};
use omni_cua_protocol::SseEvent;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
        mpsc::{SyncSender, sync_channel},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const BACKLOG: usize = 128 * 1024 * 1024;
struct Item {
    turn: u32,
    us: u64,
    event: Value,
    wire: Option<Wire>,
    bytes: usize,
}
#[derive(Default)]
struct Health {
    dropped: AtomicU64,
    bytes: AtomicUsize,
}
#[derive(Clone)]
pub(super) struct Sink {
    pub private: bool,
    tx: SyncSender<Item>,
    health: Arc<Health>,
    start: Instant,
    pub turn: u32,
}

impl Sink {
    fn enqueue(&self, event: Value, wire: Option<Wire>) {
        let us = self.start.elapsed().as_micros() as u64;
        let bytes = wire.as_ref().map_or(0, Wire::size);
        let prev = self.health.bytes.fetch_add(bytes, Relaxed);
        if prev.saturating_add(bytes) > BACKLOG
            || self
                .tx
                .try_send(Item {
                    turn: self.turn,
                    us,
                    event,
                    wire,
                    bytes,
                })
                .is_err()
        {
            self.health.bytes.fetch_sub(bytes, Relaxed);
            self.health.dropped.fetch_add(1, Relaxed);
        }
    }
    pub fn wire(&self, event: WireEvent) {
        match event {
            WireEvent::Usage {
                input,
                output,
                cached,
                reasoning,
            } => self.enqueue(
                json!({"event":"provider_usage","prompt_tokens":input,"completion_tokens":output,
                "prompt_cache_hit_tokens":cached,"reasoning_tokens":reasoning}),
                None,
            ),
            WireEvent::Start(n) => {
                self.enqueue(json!({"event":"request_start","request_bytes":n}), None)
            }
            WireEvent::FirstByte => self.enqueue(json!({"event":"first_byte"}), None),
            WireEvent::End(wire) => self.enqueue(
                json!({"event":"request_end","status":wire.status,"outcome":wire.outcome,
                "duration_us":wire.elapsed_us,"response_bytes":wire.received}),
                self.private.then_some(wire),
            ),
        }
    }
}

// Only fixed tags and counters are allowed on the ordinary performance path.
// Never send serialized SSE, model fields, device data or rejection strings.
fn metrics(entry: &Value) -> Value {
    let mut summary =
        json!({"seq":entry["seq"],"turn":entry["turn"],"elapsed_us":entry["elapsed_us"]});
    let e = &entry["event"];
    for key in [
        "event",
        "role",
        "trigger",
        "step",
        "status",
        "outcome",
        "duration_us",
        "response_bytes",
        "request_bytes",
        "prompt_tokens",
        "prompt_cache_hit_tokens",
        "completion_tokens",
        "ttft_ms",
        "reasoning_tokens",
        "executed",
        "call_id",
        "batch_id",
        "attempt",
    ] {
        if let Some(value) = e.get(key) {
            summary[key] = value.clone()
        }
    }
    summary
}

fn writer(
    rx: std::sync::mpsc::Receiver<Item>,
    health: Arc<Health>,
    run_id: String,
    keys: Vec<String>,
    private: bool,
) {
    let trace = private.then(TaskTrace::from_env).flatten();
    let perf = PerfTracer::from_env();
    let mut errors = u64::from(private && trace.is_none());
    for (seq, item) in rx.into_iter().enumerate() {
        let entry = json!({"turn":item.turn,"seq":seq+1,"elapsed_us":item.us,"event":item.event});
        if perf.is_enabled() {
            perf.record(&run_id, "managed", metrics(&entry));
        }
        if let Some(t) = &trace {
            if t.append(&entry, &keys).is_err() {
                errors += 1
            }
            if let Some(w) = item.wire
                && w.save(t, item.turn, &keys).is_err()
            {
                errors += 1
            }
        }
        health.bytes.fetch_sub(item.bytes, Relaxed);
    }
    let dropped = health.dropped.load(Relaxed);
    if dropped > 0 || errors > 0 {
        eprintln!("omni-cua: managed trace incomplete ({dropped} dropped, {errors} errors)");
    }
    if perf.is_enabled() {
        perf.record(
            &run_id,
            "trace_closed",
            json!({"dropped":dropped,"errors":errors}),
        );
    }
    if let Some(t) = trace
        && t.close(dropped, errors).is_err()
    {
        eprintln!("omni-cua: cannot finalize managed trace");
    }
}

#[derive(Default)]
pub(super) struct Trace {
    pub sink: Option<Sink>,
    pub trigger: Option<&'static str>,
}
impl Trace {
    pub fn open(control: &Control, models: &Models) -> Self {
        let enabled = |key: &str| std::env::var_os(key).is_some_and(|v| !v.is_empty());
        let private = enabled("OMNI_CUA_TRACE_DIR");
        if !private && !enabled(PERF_TRACE_ENV) {
            return Self::default();
        }
        let start = Instant::now();
        let run_id = control.lock().state.run_id.clone();
        let keys = models.secrets();
        let (tx, rx) = sync_channel(2048);
        let health = Arc::new(Health::default());
        let sink = Sink {
            private,
            tx,
            health: health.clone(),
            start,
            turn: 0,
        };
        sink.enqueue(json!({"event":"run_start","run_id":run_id,"unix_us":SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|t|t.as_micros())}),None);
        if std::thread::Builder::new()
            .name("managed-trace".into())
            .spawn(move || writer(rx, health, run_id, keys, private))
            .is_err()
        {
            eprintln!("omni-cua: diagnostic writer unavailable");
            return Self::default();
        }
        Self {
            sink: Some(sink),
            trigger: None,
        }
    }
    pub fn mark(&self, event: Value) {
        if let Some(sink) = &self.sink {
            sink.enqueue(event, None)
        }
    }
    pub fn sse(&self, event: &SseEvent) {
        if self.sink.is_none() {
            return;
        }
        let mut data = json!(event);
        // A receipt or terminal is correlated by step and turn. The private
        // request already holds the input. No need to duplicate the payload.
        if let Some(obj) = data.as_object_mut() {
            obj.retain(|k, _| {
                matches!(
                    k.as_str(),
                    "event"
                        | "step"
                        | "total_steps"
                        | "total_elapsed_ms"
                        | "elapsed_ms"
                        | "prompt_tokens"
                        | "prompt_cache_hit_tokens"
                        | "completion_tokens"
                        | "ttft_ms"
                        | "frame_seq"
                )
            });
        }
        self.mark(data);
    }
    pub fn turn(&self) -> u32 {
        self.sink.as_ref().map_or(0, |s| s.turn)
    }
}
impl Driver<'_> {
    pub(super) fn start_trace(&mut self, agent: Option<Agent>, first: bool) -> Option<Sink> {
        let sink = self.trace.sink.as_mut()?;
        let previous = sink.turn;
        sink.turn += 1;
        let role = match agent {
            Some(Agent::Vision) => "vision",
            Some(Agent::Ax) => "ax",
            Some(Agent::Hybrid) => "hybrid",
            None => "planner",
        };
        let trigger = if agent.is_some() {
            if first { "dispatch" } else { "batch_feedback" }
        } else if first {
            "initial_plan"
        } else {
            self.trace.trigger.take().unwrap_or("recheck")
        };
        let event = {
            let run = self.control.lock();
            let t = &run.state.task;
            json!({"event":"turn_start","role":role,"config":self.session.models.alias(agent),
                "task_id":t.task_id,"goal_id":t.goal_id,"goal_revision":t.revision,
                "assignment_id":self.generation,"generation":self.generation,"trigger":trigger,
                "parent_turn":(previous>0).then_some(previous),"request_id":sink.turn,"attempt":1,
                "frame_id":self.evidence.frame_id,"device_type":self.live_profile["os"]})
        };
        sink.enqueue(event, None);
        Some(sink.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn queue_saturation_and_writer_failure_are_counted_without_waiting() {
        let (tx, rx) = sync_channel(1);
        let sink = Sink {
            tx,
            turn: 1,
            start: Instant::now(),
            private: true,
            health: Arc::default(),
        };
        sink.wire(WireEvent::Start(1));
        sink.wire(WireEvent::FirstByte);
        assert_eq!(sink.health.dropped.load(Relaxed), 1);
        assert_eq!(rx.try_recv().unwrap().event["event"], "request_start");
        drop(rx);
        sink.wire(WireEvent::FirstByte);
        assert_eq!(sink.health.dropped.load(Relaxed), 2);
        assert_eq!(sink.health.bytes.load(Relaxed), 0);
    }
}
