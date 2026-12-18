use serde_json::{Map, Value};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Environment variable enabling optional local JSONL performance trace emission.
/// When unset or empty, [`PerfTracer::from_env`] produces a zero-overhead disabled tracer.
pub const PERF_TRACE_ENV: &str = "OMNI_CUA_TRACE_FILE";

/// Lightweight optional JSONL performance tracer for profiling capture, model, and runtime spans
/// without altering the K2 `SseEvent` contract.
///
/// Security invariant: callers MUST emit only numeric latencies, byte counts, dimensions, token
/// counts, step counters, and categorical outcome tags — never API keys, auth headers, or raw
/// user/model text payloads.
#[derive(Clone, Default)]
pub struct PerfTracer {
    writer: Option<Arc<Mutex<BufWriter<File>>>>,
}

impl std::fmt::Debug for PerfTracer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PerfTracer")
            .field("enabled", &self.writer.is_some())
            .finish()
    }
}

impl PerfTracer {
    /// Returns a zero-overhead disabled tracer (no file handles, no serialization).
    pub fn disabled() -> Self {
        Self { writer: None }
    }

    /// Reads [`PERF_TRACE_ENV`]; returns a disabled tracer if unset, empty, or unwritable.
    pub fn from_env() -> Self {
        let Some(raw) = std::env::var(PERF_TRACE_ENV).ok() else {
            return Self::disabled();
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::disabled();
        }
        Self::to_path(Path::new(trimmed)).unwrap_or_else(|_| Self::disabled())
    }

    /// Opens or creates a JSONL trace file at `path` in append mode.
    pub fn to_path(path: &Path) -> Result<Self, std::io::Error> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            writer: Some(Arc::new(Mutex::new(BufWriter::new(file)))),
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.writer.is_some()
    }

    /// Appends one structured JSONL span record synchronously when enabled (no-op when disabled).
    pub fn record(&self, session_id: &str, span: &str, fields: Value) {
        let Some(writer) = &self.writer else {
            return;
        };
        let ts_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok())
            .unwrap_or(0);
        let mut obj = Map::new();
        obj.insert("ts_unix_ms".to_string(), Value::from(ts_unix_ms));
        obj.insert("session_id".to_string(), Value::from(session_id));
        obj.insert("span".to_string(), Value::from(span));
        if let Value::Object(extra) = fields {
            for (k, v) in extra {
                obj.insert(k, v);
            }
        }
        let Ok(line) = serde_json::to_string(&Value::Object(obj)) else {
            return;
        };
        let mut guard = match writer.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let _ = writeln!(guard, "{line}");
        let _ = guard.flush();
    }
}
