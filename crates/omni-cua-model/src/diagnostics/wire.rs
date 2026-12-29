//! Captures only HTTP entity bytes. Managed workers hand the bounded buffers
//! to a nonblocking sink on Drop, including when the turn is aborted.
use super::*;
use std::sync::Arc;

tokio::task_local! { static CAPTURE: Capture; }

#[derive(Clone)]
pub struct Capture {
    private: bool,
    send: Arc<dyn Fn(WireEvent) + Send + Sync>,
}

impl Capture {
    pub(crate) fn usage(
        input: Option<u64>,
        output: Option<u64>,
        cached: Option<u64>,
        reasoning: Option<u64>,
    ) {
        let _ = CAPTURE.try_with(|c| {
            (c.send)(WireEvent::Usage {
                input,
                output,
                cached,
                reasoning,
            })
        });
    }
    pub async fn scope<T>(
        private: bool,
        send: impl Fn(WireEvent) + Send + Sync + 'static,
        work: impl Future<Output = T>,
    ) -> T {
        CAPTURE
            .scope(
                Self {
                    private,
                    send: Arc::new(send),
                },
                work,
            )
            .await
    }
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture")
            .field("private", &self.private)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub enum WireEvent {
    Start(usize),
    FirstByte,
    Usage {
        input: Option<u64>,
        output: Option<u64>,
        cached: Option<u64>,
        reasoning: Option<u64>,
    },
    End(Wire),
}

/// Opaque payload: buffers must pass through the same withholding
/// checks as legacy traces. Performance-only mode never retains bodies.
#[derive(Default)]
pub struct Wire {
    request: Option<Vec<u8>>,
    key: Option<String>,
    data: Vec<u8>,
    stream: bool,
    chunks: Vec<(u128, usize)>,
    last_chunk_unix_us: Option<u128>,
    overflow: bool,
    pub status: Option<u16>,
    pub outcome: &'static str,
    pub elapsed_us: u128,
    pub received: usize,
}

impl std::fmt::Debug for Wire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wire")
            .field("status", &self.status)
            .field("received", &self.received)
            .finish_non_exhaustive()
    }
}
impl Wire {
    pub fn size(&self) -> usize {
        self.request.as_ref().map_or(0, Vec::capacity)
            + self.data.capacity()
            + self.chunks.capacity() * std::mem::size_of::<(u128, usize)>()
    }

    pub fn save(self, task: &TaskTrace, turn: u32, keys: &[String]) -> io::Result<()> {
        let dir = task.turn(turn);
        directory(&dir)?;
        let secrets = self.secrets(keys);
        let request = match &self.request {
            Some(bytes) => save(&dir, "request.json", bytes, &secrets)?,
            None => "too_large",
        };
        self.finish(&dir, request, &secrets)
    }

    fn secrets<'a>(&'a self, keys: &'a [String]) -> Vec<&'a str> {
        keys.iter()
            .chain(self.key.iter())
            .map(String::as_str)
            .collect()
    }
    fn finish(&self, dir: &Path, request: &str, keys: &[&str]) -> io::Result<()> {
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
            save(dir, name, &self.data, keys)?
        };
        let meta = json!({"status":self.status,"outcome":self.outcome,"request":request,"response":response,
            "elapsed_us":self.elapsed_us,"last_chunk_unix_us":self.last_chunk_unix_us,"chunks":self.chunks});
        file(&dir.join("meta.json"))?.write_all(meta.to_string().as_bytes())
    }
}

fn save(dir: &Path, name: &str, bytes: &[u8], keys: &[&str]) -> io::Result<&'static str> {
    if bytes.len() > LIMIT {
        return Ok("too_large");
    }
    let Ok(body) = std::str::from_utf8(bytes) else {
        return Ok("invalid_utf8");
    };
    if crate::redact_secrets(body, keys) != body || has_encoded_secret(body, keys) {
        return Ok("withheld");
    }
    file(&dir.join(name))?.write_all(bytes)?;
    Ok("saved")
}

enum Sink {
    Legacy(PathBuf, &'static str),
    Managed(Capture),
}

pub(crate) struct Exchange {
    sink: Sink,
    start: Instant,
    wire: Wire,
    pub status: Option<u16>,
    pub outcome: &'static str,
}

impl Exchange {
    pub fn begin(body: &[u8], key: Option<&str>, stream: bool, assistant: bool) -> Option<Self> {
        let mut wire = Wire {
            stream,
            ..Wire::default()
        };
        let sink = if assistant {
            let capture = CAPTURE.try_with(Clone::clone).ok()?;
            if capture.private && body.len() <= LIMIT {
                wire.request = Some(body.to_vec());
            }
            (capture.send)(WireEvent::Start(body.len()));
            Sink::Managed(capture)
        } else {
            let dir = TURN.try_with(Clone::clone).ok().flatten()?;
            directory(&dir)
                .map_err(|_| eprintln!("omni-cua: cannot create model trace"))
                .ok()?;
            let state = save(
                &dir,
                "request.json",
                body,
                &key.into_iter().collect::<Vec<_>>(),
            )
            .unwrap_or("write_failed");
            Sink::Legacy(dir, state)
        };
        wire.key = key.map(str::to_owned);
        Some(Self {
            sink,
            start: Instant::now(),
            wire,
            status: None,
            outcome: "aborted",
        })
    }

    pub fn chunk(&mut self, bytes: &[u8]) {
        let wire = &mut self.wire;
        let first = wire.received == 0 && !bytes.is_empty();
        wire.received = wire.received.saturating_add(bytes.len());
        if let Sink::Managed(capture) = &self.sink {
            if first {
                (capture.send)(WireEvent::FirstByte);
            }
            if !capture.private {
                return;
            }
        }
        wire.last_chunk_unix_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_micros());
        if wire.chunks.len() >= CHUNK_LIMIT || bytes.len() > LIMIT.saturating_sub(wire.data.len()) {
            wire.overflow = true;
        } else if !wire.overflow {
            wire.chunks
                .push((self.start.elapsed().as_micros(), bytes.len()));
            wire.data.extend_from_slice(bytes);
        }
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        let mut wire = std::mem::take(&mut self.wire);
        wire.status = self.status;
        wire.outcome = self.outcome;
        wire.elapsed_us = self.start.elapsed().as_micros();
        match &self.sink {
            Sink::Legacy(dir, state) => {
                if wire.finish(dir, state, &wire.secrets(&[])).is_err() {
                    eprintln!("omni-cua: diagnostic metadata write failed");
                }
            }
            Sink::Managed(capture) => (capture.send)(WireEvent::End(wire)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    async fn capture(private: bool, chunks: usize) -> Wire {
        let (tx, rx) = mpsc::channel();
        Capture::scope(private, move |e| tx.send(e).unwrap(), async {
            let mut t = Exchange::begin(b"{}", Some("another-secret"), true, true).unwrap();
            t.status = Some(200);
            for _ in 0..chunks {
                t.chunk(b"fragment");
            }
        })
        .await;
        assert!(matches!(rx.recv().unwrap(), WireEvent::Start(2)));
        assert!(matches!(rx.recv().unwrap(), WireEvent::FirstByte));
        let WireEvent::End(w) = rx.recv().unwrap() else {
            panic!("missing end")
        };
        assert!(rx.try_recv().is_err());
        w
    }
    #[tokio::test]
    async fn performance_only_drops_payload_and_private_capture_caps_chunks() {
        assert!(Exchange::begin(b"{}", None, true, true).is_none());
        let w = capture(false, 3).await;
        assert_eq!(w.received, 24);
        assert!(w.request.is_none() && w.data.is_empty() && w.chunks.is_empty());
        let w = capture(true, CHUNK_LIMIT + 1).await;
        assert!(w.overflow);
        assert_eq!(w.chunks.len(), CHUNK_LIMIT);
        assert!(!format!("{w:?}").contains("secret"));
    }
    #[test]
    fn withheld_bodies_never_open_a_path() {
        let path = Path::new("");
        let split=b"data: {\"choices\":[{\"delta\":{\"content\":\"other\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"\\u002drole\"}}]}\n\n";
        let keys = ["this-role", "other-role"];
        for bytes in [
            split.as_slice(),
            br#"{"q":"other\u002drole"}"#,
            b"Bearer fake-value",
        ] {
            assert_eq!(save(path, "", bytes, &keys).unwrap(), "withheld");
        }
        assert_eq!(
            save(path, "", &vec![0; LIMIT + 1], &[]).unwrap(),
            "too_large"
        );
    }
}
