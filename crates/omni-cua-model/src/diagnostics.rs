//! Opt-in local diagnostics. This never sees a URL, headers or an HTTP error string.
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

tokio::task_local! { static TURN: Option<PathBuf>; }

fn directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)
    }
}

fn file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.create_new(true).write(true).open(path)
}

/// One folder per task, never named by untrusted session or model input.
#[derive(Debug)]
pub struct TaskTrace {
    root: PathBuf,
    events: File,
    start: Instant,
}

impl TaskTrace {
    pub fn from_env() -> Option<Self> {
        static TASK: AtomicU64 = AtomicU64::new(1);
        let path = std::env::var_os("OMNI_CUA_TRACE_DIR").filter(|s| !s.is_empty())?;
        let base = PathBuf::from(path);
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos();
        let id = TASK.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("task-{epoch:020}-{}-{id:09}", std::process::id()));
        let create = || {
            fs::create_dir_all(base)?;
            directory(&root)?;
            let events = file(&root.join("events.jsonl"))?;
            Ok::<_, io::Error>(Self {
                root,
                events,
                start: Instant::now(),
            })
        };
        create()
            .map_err(|_| eprintln!("omni-cua: cannot create private diagnostic trace"))
            .ok()
    }

    pub fn record(&self, turn: u32, event: &impl serde::Serialize, secrets: &[String]) {
        let entry =
            json!({"elapsed_us":self.start.elapsed().as_micros(),"turn":turn,"event":event});
        if self.append(&entry, secrets).is_err() {
            eprintln!("omni-cua: diagnostic event write failed");
        }
    }
    /// Append a producer-timestamped event from the managed trace writer.
    pub fn append(&self, entry: &Value, secrets: &[String]) -> io::Result<()> {
        let raw = entry.to_string();
        let keys = secrets.iter().map(String::as_str).collect::<Vec<_>>();
        let mut out = &self.events;
        let mut line =
            crate::redact_secrets(&raw, &keys).replace("Bearer [REDACTED]", "[REDACTED]");
        if !line.starts_with('{') || serde_json::from_str::<Value>(&line).is_err() {
            line = json!({"turn":entry["turn"],"event":"withheld"}).to_string();
        }
        writeln!(out, "{line}")
    }

    /// Publish only after all enqueued turns, including aborted streams, have drained.
    pub fn close(self, dropped: u64, errors: u64) -> io::Result<()> {
        let tmp = self.root.join("closed.tmp");
        let mut f = file(&tmp)?;
        writeln!(f, "{}", json!({"dropped":dropped,"errors":errors}))?;
        drop(f);
        fs::rename(tmp, self.root.join("closed.json"))
    }

    pub fn turn(&self, n: u32) -> PathBuf {
        self.root.join(format!("turn-{n:03}"))
    }

    pub async fn scope<T>(dir: Option<PathBuf>, work: impl Future<Output = T>) -> T {
        TURN.scope(dir, work).await
    }
}

const LIMIT: usize = 32 * 1024 * 1024;
const CHUNK_LIMIT: usize = 65536;

mod wire;
pub(super) use wire::Exchange;
pub use wire::{Capture, Wire, WireEvent};

// Scan decoded fields too: JSON escapes and multiple SSE deltas can hide a credential.
fn has_encoded_secret(text: &str, secrets: &[&str]) -> bool {
    fn check(v: &Value, secrets: &[&str]) -> bool {
        match v {
            Value::String(s) => crate::redact_secrets(s, secrets) != *s,
            Value::Array(a) => a.iter().any(|i| check(i, secrets)),
            Value::Object(m) => m
                .iter()
                .any(|(k, v)| crate::redact_secrets(k, secrets) != *k || check(v, secrets)),
            _ => false,
        }
    }
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        return check(&v, secrets);
    }
    let mut streams = std::collections::BTreeMap::<String, String>::new();
    for line in text.lines().filter_map(|s| s.trim().strip_prefix("data:")) {
        // An incomplete delta may contain the other half of a key from an
        // earlier record. Never archive SSE that cannot be scanned in full.
        if line.trim() == "[DONE]" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return true;
        };
        {
            if check(&v, secrets) {
                return true;
            }
            if let Some(choices) = v["choices"].as_array() {
                for c in choices {
                    for key in ["content", "reasoning_content"] {
                        if let Some(part) = c["delta"][key].as_str() {
                            streams
                                .entry(format!("{}-{key}", c["index"].as_u64().unwrap_or(0)))
                                .or_default()
                                .push_str(part);
                        }
                    }
                    for t in c["delta"]["tool_calls"].as_array().into_iter().flatten() {
                        if let Some(part) = t["function"]["arguments"].as_str() {
                            streams
                                .entry(format!("{}-tool-{}", c["index"], t["index"]))
                                .or_default()
                                .push_str(part);
                        }
                    }
                }
            }
        }
    }
    streams
        .values()
        .any(|s| crate::redact_secrets(s, secrets) != *s)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secrets_across_deltas_and_unicode_escapes_are_withheld() {
        let raw = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"synthetic\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"token\"}}]}\n"
        );
        assert!(has_encoded_secret(raw, &["synthetictoken"]));
        assert!(has_encoded_secret(
            &raw[..raw.len() - 2],
            &["synthetictoken"]
        ));
        assert!(!has_encoded_secret("prefix", &["synthetictoken"]));
        assert!(has_encoded_secret(
            r#"{"sample":"synthetic\u0074oken"}"#,
            &["synthetictoken"]
        ));
    }
}
