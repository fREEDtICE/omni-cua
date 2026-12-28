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
        let raw = entry.to_string();
        let keys = secrets.iter().map(String::as_str).collect::<Vec<_>>();
        let mut out = &self.events;
        let mut line =
            crate::redact_secrets(&raw, &keys).replace("Bearer [REDACTED]", "[REDACTED]");
        if !line.starts_with('{') || serde_json::from_str::<Value>(&line).is_err() {
            line = json!({"turn":turn,"event":"withheld"}).to_string();
        }
        if writeln!(out, "{line}").is_err() {
            eprintln!("omni-cua: diagnostic event write failed");
        }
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

pub(super) struct Exchange<'a> {
    dir: PathBuf,
    key: Option<&'a str>,
    start: Instant,
    request: &'static str,
    pub status: Option<u16>,
    pub outcome: &'static str,
    stream: bool,
    data: Vec<u8>,
    chunks: Vec<(u128, usize)>,
    last_chunk_unix_us: Option<u128>,
    overflow: bool,
}

impl<'a> Exchange<'a> {
    pub fn begin(body: &[u8], key: Option<&'a str>, stream: bool) -> Option<Self> {
        let dir = TURN.try_with(Clone::clone).ok().flatten()?;
        directory(&dir)
            .map_err(|_| eprintln!("omni-cua: cannot create model trace"))
            .ok()?;
        let mut log = Self {
            dir,
            key,
            start: Instant::now(),
            request: "pending",
            status: None,
            outcome: "aborted",
            stream,
            data: Vec::new(),
            chunks: Vec::new(),
            last_chunk_unix_us: None,
            overflow: false,
        };
        log.request = log.save("request.json", body);
        Some(log)
    }
    pub fn chunk(&mut self, bytes: &[u8]) {
        self.last_chunk_unix_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_micros());
        if self.chunks.len() >= CHUNK_LIMIT || bytes.len() > LIMIT.saturating_sub(self.data.len()) {
            self.overflow = true;
        } else if !self.overflow {
            self.chunks
                .push((self.start.elapsed().as_micros(), bytes.len()));
            self.data.extend_from_slice(bytes);
        }
    }
    fn save(&self, name: &str, bytes: &[u8]) -> &'static str {
        if bytes.len() > LIMIT {
            return "too_large";
        }
        let Ok(body) = std::str::from_utf8(bytes) else {
            return "invalid_utf8";
        };
        let secrets = self.key.iter().copied().collect::<Vec<_>>();
        if crate::redact_secrets(body, &secrets) != body || has_encoded_secret(body, &secrets) {
            return "withheld";
        }
        if file(&self.dir.join(name))
            .and_then(|mut f| f.write_all(bytes))
            .is_err()
        {
            eprintln!("omni-cua: diagnostic body write failed");
            return "write_failed";
        }
        "saved"
    }
}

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
        if let Ok(v) = serde_json::from_str::<Value>(line) {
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

impl Drop for Exchange<'_> {
    fn drop(&mut self) {
        let name = if self.stream {
            "response.sse"
        } else {
            "response.json"
        };
        let response = if self.overflow {
            "too_large"
        } else if self.status.is_none() {
            "no_response"
        } else {
            self.save(name, &self.data)
        };
        let meta = json!({"status":self.status,"outcome":self.outcome,"request":self.request,"response":response,
            "elapsed_us":self.start.elapsed().as_micros(),"last_chunk_unix_us":self.last_chunk_unix_us,"chunks":self.chunks});
        if file(&self.dir.join("meta.json"))
            .and_then(|mut f| f.write_all(meta.to_string().as_bytes()))
            .is_err()
        {
            eprintln!("omni-cua: diagnostic metadata write failed");
        }
    }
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
            r#"{"sample":"synthetic\u0074oken"}"#,
            &["synthetictoken"]
        ));
    }
}
