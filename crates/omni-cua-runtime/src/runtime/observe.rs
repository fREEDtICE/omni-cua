use super::{
    DISCONNECTED, Driver, Failure,
    device::{EvidenceFact, Region, Tree},
    storage::now,
};
use crate::model_protocol::{Diagnostic, tagged_fields, typed};
use crate::{DeviceNode, FrameReceiver, planner::context::Answer};
use omni_cua_model::{ModelImage, ModelTransport};
use omni_cua_protocol::{FramePacket, ScanRequest};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};
use tokio::time::timeout;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Query {
    Screenshot {},
    ForegroundWindow {},
    Accessibility(#[serde(deserialize_with = "tagged_fields")] Accessibility),
    History(#[serde(deserialize_with = "tagged_fields")] History),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Accessibility {
    scope: Region,
    role: Option<String>,
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    task_id: String,
    offset: Option<usize>,
    length: Option<usize>,
}

pub(super) struct Frame {
    pub packet: FramePacket,
    pub image: ModelImage,
    pub fingerprint: [u8; 32],
    tiles: std::sync::Arc<[u64; 64]>,
}

pub(super) async fn screen(
    node: &dyn DeviceNode,
    frames: &FrameReceiver,
    after: Option<u64>,
) -> Result<Frame, &'static str> {
    let mut rx = frames.clone();
    loop {
        let frame = rx.borrow_and_update().clone();
        if let Some(f) = frame
            && f.width > 0
            && f.height > 0
            && after.is_none_or(|seq| f.frame_seq > seq)
            && let Some(image) = node.latest_frame_image(f.frame_seq).await
            && let Some((fingerprint, tiles)) = {
                let bytes = image.bytes.clone();
                let mime = image.mime_type;
                let size = (f.width, f.height);
                tokio::task::spawn_blocking(move || {
                    use sha2::{Digest, Sha256};
                    let pixels = crate::task_context::decode(mime, &bytes, size)?;
                    let mut digest = Sha256::new();
                    digest.update(size.0.to_le_bytes());
                    digest.update(size.1.to_le_bytes());
                    let rgba = pixels.into_rgba8();
                    digest.update(rgba.as_raw());
                    Some((digest.finalize().into(), tile_hashes(&rgba)))
                })
                .await
                .ok()
                .flatten()
            }
        {
            return Ok(Frame {
                packet: f,
                fingerprint,
                tiles,
                image: ModelImage {
                    mime_type: image.mime_type.into(),
                    bytes: image.bytes,
                },
            });
        }
        rx.changed().await.map_err(|_| DISCONNECTED)?;
    }
}

pub(super) async fn tree(
    node: &dyn DeviceNode,
    model: &str,
    scope: Region,
) -> Result<Tree, &'static str> {
    let device = node
        .semantics()
        .filter(|d| d.can_share_with_model(model))
        .ok_or("AX unavailable or unauthorized")?;
    let t = device.read(scope).await.map_err(|_| "AX query failed")?;
    if t.application.is_empty() || t.window.is_empty() {
        return Err("missing AX identity");
    }
    Ok(t)
}

#[derive(Default)]
pub(super) struct Evidence {
    pub delivered: BTreeSet<String>,
    pub facts: HashMap<String, EvidenceFact>,
    pub image: Option<Frame>,
    pub frame_id: String,
    pub window: Option<(String, String)>,
    pub after: Option<u64>,
    pub latest: Vec<Value>,
    pub summary: Option<Tree>,
    pub ax_version: Option<u64>,
    pub counter: u64,
}

impl Evidence {
    pub fn add(&mut self, source: &str) -> String {
        self.counter += 1;
        let key = format!("{source}_{}", self.counter);
        self.delivered.insert(key.clone());
        key
    }
    pub fn set_frame(&mut self, frame: Frame) {
        if self
            .image
            .as_ref()
            .is_none_or(|f| f.packet.frame_seq != frame.packet.frame_seq)
            || self.frame_id.is_empty()
        {
            self.delivered.remove(&self.frame_id);
            self.facts.remove(&self.frame_id);
            self.frame_id = self.add("frame");
            self.after = None;
        }
        self.image = Some(frame);
    }
    pub fn expire_window(&mut self, cached: Option<u64>) {
        self.ax_version = None;
        let last = self.image.take().map(|f| f.packet.frame_seq);
        self.invalidate(cached.max(last).max(self.after).unwrap_or_default());
    }
    pub fn invalidate(&mut self, baseline: u64) {
        self.after = Some(baseline);
        self.frame_id.clear();
        self.delivered.clear();
        self.facts.clear();
        self.latest.clear();
        self.summary = None;
    }
    pub fn frame_info(&self) -> Value {
        self.image.as_ref().map_or(json!({"stale":true}),|f|json!({"frame_seq":f.packet.frame_seq,"ts_ms":f.packet.ts_ms,"width":f.packet.width,"height":f.packet.height,
            "evidence_ref":self.frame_id,"stale":self.frame_id.is_empty()}))
    }
}

enum Reading {
    Frame(Frame),
    Tree(Tree),
    Window(Option<omni_cua_protocol::ForegroundInfo>),
    History(Value),
}

fn parse_query(value: Value, index: usize) -> Result<Query, Diagnostic> {
    let at = format!("arguments.queries[{index}]");
    let has_tag = value.get("type").is_some_and(Value::is_string);
    typed(value, &at, "only declared query fields").map_err(|mut error| {
        if error.field == at
            && (error.code == "invalid_enum" || !has_tag && error.code == "invalid_type")
        {
            error.field.push_str(".type");
        }
        // The protocol already describes all queries once in the prefix.
        // A batch can return 32 independent diagnostics in one context.
        error.expected = match error.field.rsplit('.').next() {
            Some("type") => "screenshot|foreground_window|accessibility|history",
            Some("scope") => "active_window|focused_element",
            Some("task_id") => "historical task ID string",
            Some("offset") => "nonnegative integer",
            Some("length") => "integer 1..4096",
            Some("role" | "name") => "string",
            _ => error.expected,
        };
        error
    })
}

async fn query(
    item: (usize, Value),
    node: &dyn DeviceNode,
    frames: &FrameReceiver,
    history: &[Answer],
    model: &str,
    after: Option<u64>,
) -> Result<Reading, Diagnostic> {
    let (index, value) = item;
    let q = parse_query(value, index)?;
    match q {
        Query::Screenshot {} => screen(node, frames, after)
            .await
            .map(Reading::Frame)
            .map_err(Into::into),
        Query::ForegroundWindow {} => node
            .scan(ScanRequest::default())
            .await
            .map(|s| Reading::Window(s.profile.foreground))
            .map_err(|_| Diagnostic::from("foreground unavailable")),
        Query::Accessibility(Accessibility { scope, role, name }) => {
            let mut tree = tree(node, model, scope).await?;
            tree.filter(role.as_deref(), name.as_deref());
            Ok(Reading::Tree(tree))
        }
        Query::History(History {
            task_id,
            offset,
            length,
        }) => {
            let invalid =
                |key, rule| Diagnostic::rule(format!("arguments.queries[{index}].{key}"), rule);
            let length = length.unwrap_or(4096);
            if !(1..=4096).contains(&length) {
                return Err(invalid("length", "1..4096 characters"));
            }
            let answer = history
                .iter()
                .find(|a| a.task_id == task_id)
                .ok_or_else(|| invalid("task_id", "history unavailable"))?;
            let slice = answer.range(offset.unwrap_or_default(), length);
            if slice.get("error").is_some() {
                return Err(invalid("offset", "offset within history"));
            }
            Ok(Reading::History(slice))
        }
    }
}

impl Driver<'_> {
    // A version only has meaning in the current window. Summary, query
    // results and assignment returns all cross this boundary before use.
    pub(super) fn current_tree(&self, tree: &Tree, model: &str) -> bool {
        self.evidence
            .window
            .as_ref()
            .is_some_and(|(a, w)| a == &tree.application && w == &tree.window)
            && self.evidence.ax_version.is_none_or(|v| v <= tree.version)
            && self
                .node
                .semantics()
                .is_some_and(|s| s.can_share_with_model(model))
    }
    pub(super) fn publish_tree(&mut self, tree: &Tree) -> Result<String, Failure> {
        if !self.current_tree(tree, &self.session.models.planner.config().model) {
            return Err("unmatched, expired or unauthorized accessibility snapshot");
        }
        let evidence = &mut self.evidence;
        if evidence.ax_version != Some(tree.version) {
            evidence.delivered.retain(|r| !r.starts_with("ax_"));
            evidence.ax_version = Some(tree.version);
        }
        Ok(evidence.add("ax"))
    }
    pub(super) async fn inspect(
        &mut self,
        items: Vec<Value>,
        operation: Option<&str>,
    ) -> Result<Value, &'static str> {
        let model = &self.session.models.planner.config().model;
        let history = self.control.lock().history.clone();
        let frames = self.frames.as_ref().ok_or("missing capture")?;
        let after = self.evidence.after;
        let baseline = if let Some(id) = operation {
            Some(
                self.operations()?
                    .into_iter()
                    .find(|o| o.operation_id == id)
                    .ok_or("unknown operation")?
                    .baseline,
            )
        } else {
            None
        };
        let node = self.node;
        self.trace
            .mark(json!({"event":"observe_start","queries":items.len()}));
        let readings =
            futures_util::future::join_all(items.into_iter().enumerate().map(|item| async {
                let result = timeout(
                    Duration::from_secs(1),
                    query(item, node, frames, &history, model, after),
                )
                .await
                .unwrap_or_else(|_| Err("query timeout".into()));
                (now(), result)
            }))
            .await;
        self.trace
            .mark(json!({"event":"observe_end","readings":readings.len()}));
        let mut results = vec![];
        for (ts, reading) in readings {
            let mut result = match reading {
                Ok(Reading::Frame(frame)) => {
                    let seq = frame.packet.frame_seq;
                    if let Some(id) = operation
                        && baseline.is_some_and(|b| seq > b)
                        && let Some(fact) = node.business_fact(id, seq)
                    {
                        self.evidence.set_frame(frame);
                        self.evidence
                            .facts
                            .insert(self.evidence.frame_id.clone(), fact);
                    } else {
                        self.evidence.set_frame(frame)
                    }
                    json!({"source":"screenshot","observation":self.evidence.frame_info()})
                }
                Ok(Reading::Tree(tree)) => match self.publish_tree(&tree) {
                    Ok(reference) => {
                        json!({"source":"accessibility","tree":tree,"evidence_ref":reference})
                    }
                    Err(e) => json!({"error":e}),
                },
                Ok(Reading::Window(Some(w))) => {
                    json!({"source":"foreground_window","window":w,"evidence_ref":self.evidence.add("window")})
                }
                Ok(Reading::Window(None)) => json!({"error":"foreground unavailable"}),
                Ok(Reading::History(h)) => h,
                Err(e) => json!({"error":e.message(),"diagnostic":e}),
            };
            result["received_ms"] = json!(ts);
            results.push(result)
        }
        self.evidence.latest = results.clone();
        Ok(json!(results))
    }
}

// Local motion (e.g. a clock) outside a click target does not
// by itself demonstrate progress. Tiles are advisory only. Identity and
// evidence freshness always use the original, full-resolution observations.
fn tile_hashes(pixels: &image::RgbaImage) -> std::sync::Arc<[u64; 64]> {
    use std::hash::{DefaultHasher, Hasher};
    let mut hashes: [DefaultHasher; 64] = std::array::from_fn(|_| DefaultHasher::new());
    let w = pixels.width() as usize;
    let h = pixels.height() as usize;
    for (y, row) in pixels.as_raw().chunks_exact(w * 4).enumerate() {
        let line = y / h.div_ceil(8);
        for (x, part) in row.chunks(4 * w.div_ceil(8)).enumerate() {
            hashes[line * 8 + x].write(part);
        }
    }
    std::sync::Arc::new(hashes.map(|h| h.finish()))
}
#[derive(Clone, Default)]
pub(super) struct Sample {
    scene: String,
    frame: Option<(u32, u32, std::sync::Arc<[u64; 64]>)>,
}
impl Sample {
    pub fn new(e: &Evidence, tree: Option<&Tree>, visual: bool) -> Self {
        let controls = tree.map(|t| json!([t.application, t.window, t.nodes]));
        let scene = super::storage::digest(&json!([e.window, controls]).to_string());
        let frame = e
            .image
            .as_ref()
            .filter(|_| visual)
            .map(|f| (f.packet.width, f.packet.height, f.tiles.clone()));
        Self { scene, frame }
    }
    fn target(&self, action: &Value) -> Option<usize> {
        let (w, h, _) = self.frame.as_ref()?;
        let first = action.as_array()?.first()?;
        if first["op"] != "pointer_move" {
            return None;
        }
        let index = |v: f64, n: u32| ((v * n as f64) as u32).min(n - 1) / n.div_ceil(8);
        Some((index(first["y"].as_f64()?, *h) * 8 + index(first["x"].as_f64()?, *w)) as usize)
    }
    fn equivalent(&self, new: &Self, target: Option<usize>) -> bool {
        if self.scene != new.scene {
            return false;
        }
        match (&self.frame, &new.frame, target) {
            (Some((w, h, a)), Some((x, y, b)), Some(t)) if w == x && h == y => {
                a[t] == b[t] && a.iter().zip(b.iter()).filter(|(a, b)| a != b).count() <= 8
            }
            _ => self.frame == new.frame,
        }
    }
}
// Group equivalent device commands per batch. State survives handoffs.
#[derive(Default)]
pub(super) struct Progress {
    sample: Sample,
    quiet: HashMap<String, (Option<usize>, usize)>,
    batch: BTreeSet<String>,
}
impl Progress {
    fn refresh(&mut self, sample: &Sample) {
        self.quiet
            .retain(|_, (tile, _)| self.sample.equivalent(sample, *tile));
        self.sample = sample.clone();
    }
    pub fn enter(&mut self, command: &Value, sample: &Sample, limit: usize) -> Result<(), Failure> {
        self.refresh(sample);
        let key = super::storage::digest(&command.to_string());
        let (_, count) = self
            .quiet
            .entry(key.clone())
            .or_insert_with(|| (sample.target(command), 0));
        if *count >= limit {
            return Err("unchanged result after warning; repeated action rejected");
        }
        self.batch.insert(key);
        Ok(())
    }
    pub fn observed(&mut self, sample: &Sample, limit: usize) -> bool {
        self.refresh(sample);
        let mut warning = false;
        for key in std::mem::take(&mut self.batch) {
            if let Some((_, count)) = self.quiet.get_mut(&key) {
                *count += 1;
                warning |= *count == limit;
            }
        }
        warning
    }
}
impl Driver<'_> {
    pub(super) async fn sample_after(&mut self, look_only: bool) -> Result<(), Failure> {
        let frames = self.frames.as_ref().ok_or("no capture")?;
        let last = self.evidence.image.as_ref().map(|f| f.packet.frame_seq);
        let after = last.max(self.evidence.after);
        match timeout(Duration::from_millis(750), screen(self.node, frames, after)).await {
            Ok(frame) => {
                self.evidence.set_frame(frame?);
                Ok(())
            }
            Err(_) if look_only => Err("no new sample available"),
            Err(_) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn query_diagnostics_preserve_serde_tagged_payloads() {
        for value in [
            json!({"type":"accessibility","scope":{"focused_element":{}}}),
            json!(["accessibility", "focused_element", null, null]),
        ] {
            assert!(matches!(
                parse_query(value, 0),
                Ok(Query::Accessibility(Accessibility {
                    scope: Region::FocusedElement,
                    role: None,
                    name: None,
                }))
            ));
        }
        assert!(parse_query(json!(["accessibility", "active_window"]), 0).is_err());
    }

    #[test]
    fn malformed_query_fields_retain_their_index_and_safe_path() {
        for (v, key) in [
            (
                json!({"type":"history","task_id":"t","length":"PRIVATE_MARKER"}),
                "length",
            ),
            (
                json!({"type":"history","task_id":"t","offset":-1}),
                "offset",
            ),
            (json!({"type":"history","task_id":false}), "task_id"),
            (json!({"type":"history"}), "task_id"),
            (
                json!({"type":"accessibility","scope":"PRIVATE_MARKER"}),
                "scope",
            ),
            (
                json!({"type":"accessibility","scope":"focused_element","role":false}),
                "role",
            ),
            (
                json!({"type":"accessibility","scope":"active_window","name":[]}),
                "name",
            ),
            (json!({"type":"PRIVATE_MARKER"}), "type"),
        ] {
            let err = parse_query(v, 7).err().unwrap();
            assert_eq!(err.field, format!("arguments.queries[7].{key}"));
            assert!(!err.message().contains("PRIVATE_MARKER"));
        }
        for bad in [
            json!({"type":"foreground_window","PRIVATE_MARKER":1}),
            json!({"type":"screenshot","focus":true}),
            json!({"history":{"task_id":"t"}}),
        ] {
            assert!(parse_query(bad, 0).is_err());
        }
    }
    #[test]
    fn observe_only_batch_does_not_clear_a_warning_without_progress() {
        let mut progress = Progress::default();
        let a = Sample::default();
        let b = Sample {
            scene: "changed".into(),
            ..Default::default()
        };
        let click = json!({"op":"vision.click","x":0.5,"y":0.5});
        progress.enter(&click, &a, 1).unwrap();
        assert!(progress.observed(&a, 1));
        progress.enter(&json!({"op":"look"}), &a, 1).unwrap();
        progress.observed(&a, 1);
        assert!(progress.enter(&click, &a, 1).is_err());
        assert!(progress.enter(&click, &b, 1).is_ok());
    }
}
