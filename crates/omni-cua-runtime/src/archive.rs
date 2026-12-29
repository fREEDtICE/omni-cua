//! Session-owned Playbook storage. All I/O, including cleanup, is serialized
//! off the async executor. A read is a FIFO barrier for earlier writes.
pub(crate) mod disk;
mod store;

use omni_cua_model::{ModelImage, ModelMessage};
use omni_cua_protocol::FramePacket;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

const MIB: u64 = 1024 * 1024;

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Policy {
    enabled: bool,
    idle_ttl_minutes: u64,
    gc_interval_minutes: u64,
    max_session_size_mb: u64,
    max_total_size_mb: u64,
    cleanup_on_startup: bool,
    cleanup_on_close: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_ttl_minutes: 30,
            gc_interval_minutes: 5,
            max_session_size_mb: 256,
            max_total_size_mb: 1024,
            cleanup_on_startup: true,
            cleanup_on_close: true,
        }
    }
}

impl Policy {
    fn load() -> Option<Self> {
        #[derive(Deserialize)]
        struct Config {
            memory: Policy,
        }
        let policy = match std::env::var_os("OMNI_CUA_MEMORY_CONFIG") {
            None => Self::default(),
            Some(path) => {
                toml::from_str::<Config>(&std::fs::read_to_string(path).ok()?)
                    .ok()?
                    .memory
            }
        };
        (policy.enabled
            && policy.idle_ttl_minutes > 0
            && policy.gc_interval_minutes > 0
            && policy.max_session_size_mb > 0
            && policy.max_total_size_mb > 0)
            .then_some(policy)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Read {
    History,
    Earlier(u64),
    Recall(u64),
}

impl Read {
    pub(crate) fn parse(line: &str) -> Option<Self> {
        if line == "#history" {
            return Some(Self::History);
        }
        let (verb, arg) = line.split_once(' ')?;
        if !arg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let id = arg.parse().ok().filter(|id| *id > 0)?;
        match verb {
            "#recall" => Some(Self::Recall(id)),
            "#history" => Some(Self::Earlier(id)),
            _ => None,
        }
    }

    fn unavailable(self) -> ModelMessage {
        let content = match self {
            Self::History | Self::Earlier(_) => "HISTORY_UNAVAILABLE".to_string(),
            Self::Recall(id) => {
                format!("FRAME_UNAVAILABLE id={id} (unknown, evicted or not archived)")
            }
        };
        ModelMessage {
            role: "user".into(),
            content,
            image: None,
        }
    }
}

enum Job {
    Begin,
    Idle,
    Reset,
    Close,
    Record(Value, Option<ModelImage>, OwnedSemaphorePermit),
    Read(Read, oneshot::Sender<ModelMessage>),
    Barrier(oneshot::Sender<()>),
}

#[derive(Debug)]
struct Worker {
    tx: mpsc::Sender<(u64, Job)>,
    budget: Arc<Semaphore>,
}

static WORKER: OnceLock<Option<Worker>> = OnceLock::new();

pub(crate) fn startup() {
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("omni-memory".into())
            .spawn(move || {
                let Some(policy) = Policy::load() else {
                    eprintln!("omni-cua: memory is disabled or configuration is invalid");
                    return;
                };
                let base = std::env::var_os("OMNI_CUA_MEMORY_DIR")
                    .map(PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir);
                match store::Store::open(&base, policy) {
                    Ok(mut store) => store.run(rx),
                    Err(_) => eprintln!("omni-cua: private memory storage unavailable"),
                }
            })
            .ok()?;
        Some(Worker {
            tx,
            budget: Arc::new(Semaphore::new(64 * MIB as usize)),
        })
    });
}

pub(crate) async fn flush() {
    let (tx, rx) = oneshot::channel();
    if let Some(Some(worker)) = WORKER.get() {
        let _ = worker.tx.send((0, Job::Barrier(tx)));
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), rx).await;
    }
}

// Also held by SessionMemory during a task checkout. Close and Begin are
// ordered even when DELETE races with a just-spawned task or a reset.
#[derive(Debug, Default)]
struct Scope {
    id: u64,
    closed: bool,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Control(Arc<Mutex<Scope>>);

impl Control {
    pub(crate) fn close(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !state.closed {
            send(state.id, Job::Close);
            state.closed = true;
        }
    }
}

#[derive(Default, Debug)]
pub(crate) struct Archive {
    pub(crate) control: Control,
    id: u64,
    next_image: u64,
}

fn send(id: u64, job: Job) {
    if id != 0
        && let Some(Some(worker)) = WORKER.get()
    {
        let _ = worker.tx.send((id, job));
    }
}

impl Archive {
    pub(crate) fn begin(&mut self) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        startup();
        let mut state = self.control.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return;
        }
        if self.id == 0 {
            self.id = NEXT.fetch_add(1, Ordering::Relaxed);
            state.id = self.id;
        }
        send(self.id, Job::Begin);
    }

    pub(crate) fn idle(&self) {
        send(self.id, Job::Idle);
    }

    pub(crate) fn reset(&mut self) {
        if self.id != 0 {
            send(self.id, Job::Reset);
            self.id = 0;
            self.begin();
        }
    }

    fn record(&self, mut item: Value, image: Option<ModelImage>) {
        let Some(Some(worker)) = WORKER.get() else {
            return;
        };
        if self.id == 0 {
            return;
        }
        item["unix_ms"] = json!(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        );
        // A slow disk must not stall command execution or retain unbounded image data.
        let bytes = image
            .as_ref()
            .map_or(0, |i| i.bytes.len())
            .saturating_add(1024);
        let Ok(permit) = worker
            .budget
            .clone()
            .try_acquire_many_owned(u32::try_from(bytes).unwrap_or(u32::MAX))
        else {
            eprintln!("omni-cua: archive queue full, observation not archived");
            return;
        };
        send(self.id, Job::Record(item, image, permit));
    }

    pub(crate) fn frame(
        &mut self,
        packet: &FramePacket,
        display: &Option<String>,
        image: Option<ModelImage>,
        step: u32,
    ) {
        if self.id == 0 {
            return;
        }
        // A replacement stream may restart frame_seq. Never alias an old lookup ID.
        let Some(next) = self.next_image.checked_add(1) else {
            return;
        };
        self.next_image = next.max(packet.frame_seq);
        // Display names can contain private strings. Retain only a stable tag.
        use sha2::{Digest, Sha256};
        let display = display
            .as_deref()
            .map(|s| hex::encode(&Sha256::digest(s.as_bytes())[..8]));
        self.record(
            json!({"id":self.next_image,"event":"frame","display":display,
            "frame_seq":packet.frame_seq,"ts_ms":packet.ts_ms,"after_step":step}),
            image,
        );
    }

    pub(crate) fn command(&self, line: &str, result: &Value) {
        if self.id == 0 {
            return;
        }
        let (op, args) = line.split_once(' ').unwrap_or((line, ""));
        // Only validated numeric gesture parameters and non-printing keys.
        let command = match op {
            "#click" | "#doubleclick" | "#move" | "#scroll" | "#drag" => line,
            "#press" if args.len() > 1 => line,
            "#done" | "#blocked" => return,
            _ => op,
        };
        let command = if command.len() > 128 { op } else { command };
        let mut item =
            json!({"event":"command","command":command,"ok":result["ok"],"step":result["step"]});
        if let Some(apps) = result["data"]["profile"]["installed_apps"].as_array() {
            item["matches"] = json!(apps.len());
        }
        if result["dry_run"] == true {
            item["dry_run"] = json!(true);
        }
        self.record(item, None);
    }

    pub(crate) fn note(&self, event: &'static str, step: u32) {
        self.record(json!({"event":event,"step":step}), None);
    }

    pub(crate) fn read(&self, op: Read) -> impl Future<Output = ModelMessage> + use<> {
        let (tx, rx) = oneshot::channel();
        send(self.id, Job::Read(op, tx));
        async move { rx.await.unwrap_or_else(|_| op.unavailable()) }
    }
}

impl Drop for Archive {
    fn drop(&mut self) {
        self.control.close();
    }
}

// Keep the actual live image last. Completion, pixel comparison, and pointer
// normalization must never use a recalled sample as a new device observation.
pub(crate) fn reply(
    mut message: ModelMessage,
    proposal: &crate::completion::Proposal,
    completion: &crate::completion::Completion,
    cap: Option<usize>,
) -> Vec<ModelMessage> {
    if message.image.is_none() {
        return vec![message];
    }
    if cap != Some(1)
        && let Some(seq) = proposal.image
        && let Some(image) = completion.verification_image(seq)
    {
        // Compaction can remove the original dimensions when retaining just this pair.
        let (width, height) = proposal.screenshot_size;
        let frame = json!({"frame_seq":seq,"width":width,"height":height});
        return vec![
            message,
            ModelMessage {
                role: "user".into(),
                content: format!("frame_delta: {frame}\nCurrent screen (unchanged by recall)."),
                image: Some(image),
            },
        ];
    }
    message.content = "FRAME_UNAVAILABLE (need both current and historical image)".into();
    message.image = None;
    vec![message]
}
