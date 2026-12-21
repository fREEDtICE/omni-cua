use async_trait::async_trait;
use axum::Router;
use omni_cua_action::macos::parse::parse_lsappinfo_pid;
use omni_cua_action::{ActionDriver, ActionExecError, display_for_logical_rect};
use omni_cua_capture::{BgraFrameProcessor, LatestFrameSlot};
use omni_cua_harness_tests::{StaticScanner, spawn_router};
use omni_cua_model::{ModelEvent, ModelTransport, ModelTransportError, ModelTurnRequest};
use omni_cua_node_server::build_node_router;
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, CoordSpace, DeployMode, DeviceEndpoint, DisplayInfo, FramePacket,
    KeyCode, ModelConfig, ModelProvider, OpenTarget, PointerButton, RectNorm, Rotation,
    ScanRequest, SseEvent, StreamConfig,
};
use omni_cua_runtime::{
    DeviceFactory, DeviceFactoryError, DeviceNode, DeviceNodeError, LocalDeviceNode,
    LocalDisplayController, SessionBrain, TaskRequest, build_router, serve_mcp_io,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

fn sample_dual_displays() -> Vec<DisplayInfo> {
    vec![
        DisplayInfo {
            id: Some("display_1".to_string()),
            is_primary: true,
            origin: [0, 0],
            logical_size: [1512, 982],
            physical_size: [3024, 1964],
            scale_factor: 2.0,
            rotation: Rotation::Deg0,
        },
        DisplayInfo {
            id: Some("display_2".to_string()),
            is_primary: false,
            origin: [-223, -1080],
            logical_size: [1920, 1080],
            physical_size: [3840, 2160],
            scale_factor: 2.0,
            rotation: Rotation::Deg0,
        },
    ]
}

#[derive(Default)]
struct RecordingDriver {
    ops: Mutex<Vec<AtomOp>>,
    first_op_at: Mutex<Option<std::time::Instant>>,
}

#[async_trait]
impl ActionDriver for RecordingDriver {
    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        {
            let mut ts = self.first_op_at.lock().unwrap();
            if ts.is_none() {
                *ts = Some(std::time::Instant::now());
            }
        }
        self.ops.lock().unwrap().push(op.clone());
        Ok(None)
    }
}

struct MockDisplayController {
    displays: Vec<DisplayInfo>,
    active_idx: Mutex<usize>,
    switch_calls: Mutex<Vec<String>>,
    locate_target: Mutex<Option<String>>,
    shutdown_count: AtomicUsize,
    slot: Option<Arc<LatestFrameSlot>>,
    next_seq: AtomicU64,
    switch_delay: Duration,
    emit_stale_delta_before_keyframe: bool,
}

impl MockDisplayController {
    fn new(slot: Option<Arc<LatestFrameSlot>>, initial_seq: u64) -> Self {
        Self {
            displays: sample_dual_displays(),
            active_idx: Mutex::new(0),
            switch_calls: Mutex::new(Vec::new()),
            locate_target: Mutex::new(None),
            shutdown_count: AtomicUsize::new(0),
            slot,
            next_seq: AtomicU64::new(initial_seq),
            switch_delay: Duration::ZERO,
            emit_stale_delta_before_keyframe: false,
        }
    }

    fn set_locate_target(&self, target: Option<&str>) {
        *self.locate_target.lock().unwrap() = target.map(ToOwned::to_owned);
    }

    fn switch_calls(&self) -> Vec<String> {
        self.switch_calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl LocalDisplayController for MockDisplayController {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, DeviceNodeError> {
        Ok(self.displays.clone())
    }

    fn active_display(&self) -> DisplayInfo {
        let idx = *self.active_idx.lock().unwrap();
        self.displays[idx].clone()
    }

    async fn switch_display(&self, display_id: &str) -> Result<DisplayInfo, DeviceNodeError> {
        let Some((idx, target)) = self
            .displays
            .iter()
            .enumerate()
            .find(|(_, d)| d.id.as_deref() == Some(display_id))
        else {
            return Err(DeviceNodeError::ActionFailed(ActionExecError::Driver {
                code: AtomErrorCode::InvalidCoordinate,
                message: format!("display '{display_id}' not found"),
            }));
        };
        if !self.switch_delay.is_zero() {
            tokio::time::sleep(self.switch_delay).await;
        }
        *self.active_idx.lock().unwrap() = idx;
        self.switch_calls
            .lock()
            .unwrap()
            .push(display_id.to_string());
        if let Some(slot) = &self.slot {
            if self.emit_stale_delta_before_keyframe {
                // Simulate a stale pre-switch non-keyframe (old 1280x831 dims) followed 100ms
                // later by the true new-display keyframe (1280x720).
                let stale_seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
                slot.publish(FramePacket {
                    frame_seq: stale_seq,
                    ts_ms: stale_seq * 50,
                    width: 1280,
                    height: 831,
                    is_keyframe: false,
                    changed_ratio: 0.01,
                    dirty_rects: vec![RectNorm::new(0.0, 0.0, 0.2, 0.2).unwrap()],
                });
                let slot_bg = Arc::clone(slot);
                let kf_seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    slot_bg.publish(FramePacket {
                        frame_seq: kf_seq,
                        ts_ms: kf_seq * 50,
                        width: 1280,
                        height: 720,
                        is_keyframe: true,
                        changed_ratio: 1.0,
                        dirty_rects: vec![RectNorm::new(0.0, 0.0, 1.0, 1.0).unwrap()],
                    });
                });
            } else {
                let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
                slot.publish(FramePacket {
                    frame_seq: seq,
                    ts_ms: seq * 50,
                    width: 1280,
                    height: 720,
                    is_keyframe: true,
                    changed_ratio: 1.0,
                    dirty_rects: vec![RectNorm::new(0.0, 0.0, 1.0, 1.0).unwrap()],
                });
            }
        }
        Ok(target.clone())
    }

    async fn locate_app_display(
        &self,
        _app_id: Option<&str>,
    ) -> Result<Option<String>, DeviceNodeError> {
        Ok(self.locate_target.lock().unwrap().clone())
    }

    async fn shutdown(&self) {
        self.shutdown_count.fetch_add(1, Ordering::SeqCst);
    }
}

struct MultiDisplayTestFactory {
    controllers: Mutex<Vec<Arc<MockDisplayController>>>,
}

impl MultiDisplayTestFactory {
    fn new() -> Self {
        Self {
            controllers: Mutex::new(Vec::new()),
        }
    }

    fn shutdown_total(&self) -> usize {
        self.controllers
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.shutdown_count.load(Ordering::SeqCst))
            .sum()
    }
}

#[async_trait]
impl DeviceFactory for MultiDisplayTestFactory {
    async fn create_device(
        &self,
        _endpoint: &DeviceEndpoint,
    ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
        let scanner = Arc::new(StaticScanner::macos(1512, 982, 2.0));
        let driver = Arc::new(RecordingDriver::default());
        let (node, slot) = LocalDeviceNode::new(scanner, driver);
        let slot_arc = Arc::new(slot);
        slot_arc.publish(FramePacket {
            frame_seq: 1,
            ts_ms: 10,
            width: 1280,
            height: 831,
            is_keyframe: true,
            changed_ratio: 1.0,
            dirty_rects: vec![RectNorm::new(0.0, 0.0, 1.0, 1.0).unwrap()],
        });
        let controller = Arc::new(MockDisplayController::new(Some(Arc::clone(&slot_arc)), 2));
        node.attach_display_controller(Arc::clone(&controller) as Arc<dyn LocalDisplayController>);
        self.controllers.lock().unwrap().push(controller);
        Ok((Arc::new(node), DeployMode::Local))
    }
}

struct OsOpenTwoTurnModel {
    cfg: ModelConfig,
    turns: Mutex<Vec<ModelTurnRequest>>,
    slot: Arc<LatestFrameSlot>,
    next_seq: AtomicU64,
}

impl OsOpenTwoTurnModel {
    fn new(slot: Arc<LatestFrameSlot>) -> Self {
        Self {
            cfg: ModelConfig {
                provider: ModelProvider::Deepseek,
                model: "deepseek-flash".to_string(),
                base_url: "https://api.deepseek.com/v1".to_string(),
                api_key_env: None,
                coord_space: CoordSpace::Normalized1000,
                image_max_long_edge: 1280,
                stream: true,
            },
            turns: Mutex::new(Vec::new()),
            slot,
            next_seq: AtomicU64::new(2),
        }
    }

    fn captured_turns(&self) -> Vec<ModelTurnRequest> {
        self.turns.lock().unwrap().clone()
    }
}

#[async_trait]
impl ModelTransport for OsOpenTwoTurnModel {
    fn config(&self) -> &ModelConfig {
        &self.cfg
    }

    async fn next_turn(&self) -> Result<Vec<ModelEvent>, ModelTransportError> {
        Ok(vec![ModelEvent::Done {
            summary: Some("ok".to_string()),
        }])
    }

    async fn stream_turn(
        &self,
        request: &ModelTurnRequest,
        tx: mpsc::Sender<ModelEvent>,
    ) -> Result<(), ModelTransportError> {
        let turn_idx = {
            let mut guard = self.turns.lock().unwrap();
            guard.push(request.clone());
            guard.len()
        };
        if turn_idx == 1 {
            let _ = tx
                .send(ModelEvent::ActionBatch {
                    atoms: vec![AtomOp::OsOpen {
                        target: OpenTarget::AppId("com.apple.calculator".to_string()),
                    }],
                    raw_macro: Some("open_calculator".to_string()),
                })
                .await;
            // Simulate a tiny primary-screen macOS Dock bounce (< 0.05 changed_ratio) right after
            // os_open while the actual Calculator window appears on secondary display_2.
            let slot = Arc::clone(&self.slot);
            let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                slot.publish(FramePacket {
                    frame_seq: seq,
                    ts_ms: seq * 50,
                    width: 1280,
                    height: 831,
                    is_keyframe: false,
                    changed_ratio: 0.006,
                    dirty_rects: vec![RectNorm::new(0.25, 0.9, 0.25, 0.1).unwrap()],
                });
            });
        } else {
            let _ = tx
                .send(ModelEvent::Done {
                    summary: Some("done on active display".to_string()),
                })
                .await;
        }
        Ok(())
    }
}

#[test]
fn display_for_logical_rect_handles_negative_secondary_overlap_and_lsappinfo_pid() {
    let displays = sample_dual_displays();
    // Window inside secondary negative-origin display (-223, -1080, 1920x1080):
    let calc = display_for_logical_rect(287.0, -541.0, 230.0, 408.0, &displays).unwrap();
    assert_eq!(calc.id.as_deref(), Some("display_2"));
    assert!(!calc.is_primary);

    // Window inside primary display (0, 0, 1512x982):
    let primary_win = display_for_logical_rect(100.0, 100.0, 800.0, 600.0, &displays).unwrap();
    assert_eq!(primary_win.id.as_deref(), Some("display_1"));
    assert!(primary_win.is_primary);

    // Window straddling boundary (75% on display_2, 25% on display_1): picks larger overlap.
    let straddle = display_for_logical_rect(200.0, -300.0, 400.0, 400.0, &displays).unwrap();
    assert_eq!(straddle.id.as_deref(), Some("display_2"));

    // Window off-edge above secondary monitor: falls back to nearest display.
    let off = display_for_logical_rect(100.0, -1400.0, 200.0, 100.0, &displays).unwrap();
    assert_eq!(off.id.as_deref(), Some("display_2"));

    // Invalid/zero dimensions return None.
    assert!(display_for_logical_rect(0.0, 0.0, 0.0, 100.0, &displays).is_none());
    assert!(display_for_logical_rect(f64::NAN, 0.0, 100.0, 100.0, &displays).is_none());

    // lsappinfo PID parser:
    assert_eq!(parse_lsappinfo_pid("\"pid\"=71301\n"), Some(71301));
    assert_eq!(parse_lsappinfo_pid("\"pid\"=[ NULL ]\n"), None);
    assert_eq!(parse_lsappinfo_pid("\"pid\"=0\n"), None);
}

#[test]
fn bgra_processor_reset_for_display_switch_forces_keyframe_even_at_same_dimensions() {
    let (w, h) = (320u32, 200u32);
    let stride = (w as usize) * 4;
    let solid = vec![120u8; stride * (h as usize)];
    let mut proc = BgraFrameProcessor::new(StreamConfig::default());

    let f1 = proc
        .process_bgra(&solid, w, h, stride, 10)
        .unwrap()
        .unwrap();
    assert!(f1.packet.is_keyframe);
    // Identical frame suppressed as static before switch.
    assert!(
        proc.process_bgra(&solid, w, h, stride, 20)
            .unwrap()
            .is_none()
    );

    // After display hot-switch reset, even identical dimensions & pixels MUST emit a fresh keyframe.
    proc.reset_for_display_switch();
    let f2 = proc
        .process_bgra(&solid, w, h, stride, 30)
        .unwrap()
        .expect("first frame after reset_for_display_switch must emit");
    assert!(f2.packet.is_keyframe);
    assert!(f2.packet.frame_seq > f1.packet.frame_seq);
}

#[tokio::test]
async fn local_display_switch_releases_held_keys_updates_scan_profile_and_rejects_unknown_id() {
    let scanner = Arc::new(StaticScanner::macos(1512, 982, 2.0));
    let driver = Arc::new(RecordingDriver::default());
    let (node, _slot) = LocalDeviceNode::new(scanner, Arc::clone(&driver));
    let controller = Arc::new(MockDisplayController::new(None, 2));
    node.attach_display_controller(Arc::clone(&controller) as Arc<dyn LocalDisplayController>);

    // Hold Shift + Left button before switching displays.
    node.execute_atoms(vec![
        AtomOp::KeyDown {
            key: KeyCode::Shift,
        },
        AtomOp::PointerDown {
            button: PointerButton::Left,
            pointer_id: 0,
        },
    ])
    .await
    .unwrap();
    assert!(!node.is_action_state_clean().await);

    // Switching to display_2 MUST release held state first (zero stuck keys) and update scan().
    let switched = node.select_display("display_2").await.unwrap();
    assert_eq!(switched.id.as_deref(), Some("display_2"));
    assert!(node.is_action_state_clean().await);
    let ops = driver.ops.lock().unwrap().clone();
    assert!(ops.contains(&AtomOp::KeyUp {
        key: KeyCode::Shift
    }));
    assert!(ops.contains(&AtomOp::PointerUp {
        button: PointerButton::Left,
        pointer_id: 0,
    }));

    let scanned = node.scan(ScanRequest::default()).await.unwrap();
    assert_eq!(scanned.profile.display.id.as_deref(), Some("display_2"));

    // Selecting already-active display is a zero-switch no-op.
    let same = node.select_display("display_2").await.unwrap();
    assert_eq!(same.id.as_deref(), Some("display_2"));
    assert_eq!(controller.switch_calls(), vec!["display_2"]);

    // Unknown or empty display_id returns InvalidCoordinate error.
    assert!(node.select_display(" ").await.is_err());
    assert!(node.select_display("nonexistent_99").await.is_err());
}

#[tokio::test]
async fn auto_follow_display_on_os_open_switches_preserves_l2_prefix_and_respects_opt_out() {
    // Part A: default auto_follow_display = true switches to secondary display_2 on OsOpen,
    // emits display_switched at the tail, and keeps L2 static_prefix_json byte-for-byte immutable.
    let scanner = Arc::new(StaticScanner::macos(1512, 982, 2.0));
    let driver = Arc::new(RecordingDriver::default());
    let (node, slot) = LocalDeviceNode::new(scanner, driver);
    let slot_arc = Arc::new(slot);
    slot_arc.publish(FramePacket {
        frame_seq: 1,
        ts_ms: 10,
        width: 1280,
        height: 831,
        is_keyframe: true,
        changed_ratio: 1.0,
        dirty_rects: vec![RectNorm::new(0.0, 0.0, 1.0, 1.0).unwrap()],
    });
    let mut ctrl = MockDisplayController::new(Some(Arc::clone(&slot_arc)), 10);
    ctrl.emit_stale_delta_before_keyframe = true;
    let controller = Arc::new(ctrl);
    controller.set_locate_target(Some("display_2"));
    node.attach_display_controller(Arc::clone(&controller) as Arc<dyn LocalDisplayController>);

    let transport = Arc::new(OsOpenTwoTurnModel::new(Arc::clone(&slot_arc)));
    let brain = SessionBrain::new(
        "sess_autofollow_on",
        DeployMode::Local,
        Arc::new(node),
        Arc::clone(&transport) as Arc<dyn ModelTransport>,
    );
    let (sse_tx, mut sse_rx) = mpsc::channel(32);
    let (_ctx, crx) = watch::channel(false);
    brain
        .run_task(
            TaskRequest {
                goal: "open calculator".to_string(),
                max_steps: 4,
                timeout_ms: 10_000,
                dry_run: false,
                max_stagnant_steps: 3,
                stream_config: StreamConfig::default(),
                context_mode: Default::default(),
            },
            sse_tx,
            crx,
        )
        .await;
    let mut events = Vec::new();
    while let Some(ev) = sse_rx.recv().await {
        events.push(ev);
    }
    assert!(matches!(
        events.last(),
        Some(SseEvent::TaskCompleted { .. })
    ));
    assert_eq!(controller.switch_calls(), vec!["display_2"]);

    let turns = transport.captured_turns();
    assert_eq!(turns.len(), 2);
    // L2 Prefix KV Cache immutability across display switch AND new-display keyframe (1280x720)
    // selected instead of the stale pre-switch 1280x831 non-keyframe:
    assert_eq!(turns[0].static_prefix_json, turns[1].static_prefix_json);
    assert_eq!(turns[1].resized_width, 1280);
    assert_eq!(turns[1].resized_height, 720);
    assert!(
        turns[1]
            .messages
            .iter()
            .any(|m| m.role == "user" && m.content.starts_with("display_switched:"))
    );

    // Part B: opt-out via with_auto_follow_display(false) never switches displays.
    let scanner2 = Arc::new(StaticScanner::macos(1512, 982, 2.0));
    let driver2 = Arc::new(RecordingDriver::default());
    let (node2, slot2) = LocalDeviceNode::new(scanner2, driver2);
    let slot2_arc = Arc::new(slot2);
    slot2_arc.publish(FramePacket {
        frame_seq: 1,
        ts_ms: 10,
        width: 1280,
        height: 831,
        is_keyframe: true,
        changed_ratio: 1.0,
        dirty_rects: vec![RectNorm::new(0.0, 0.0, 1.0, 1.0).unwrap()],
    });
    let controller2 = Arc::new(MockDisplayController::new(Some(Arc::clone(&slot2_arc)), 10));
    controller2.set_locate_target(Some("display_2"));
    node2.attach_display_controller(Arc::clone(&controller2) as Arc<dyn LocalDisplayController>);

    let transport2 = Arc::new(OsOpenTwoTurnModel::new(Arc::clone(&slot2_arc)));
    let brain2 = SessionBrain::new(
        "sess_autofollow_off",
        DeployMode::Local,
        Arc::new(node2),
        Arc::clone(&transport2) as Arc<dyn ModelTransport>,
    )
    .with_auto_follow_display(false);
    let (sse_tx2, mut sse_rx2) = mpsc::channel(32);
    let (_ctx2, crx2) = watch::channel(false);
    brain2
        .run_task(
            TaskRequest {
                goal: "open calculator without auto follow".to_string(),
                max_steps: 4,
                timeout_ms: 10_000,
                dry_run: false,
                max_stagnant_steps: 3,
                stream_config: StreamConfig::default(),
                context_mode: Default::default(),
            },
            sse_tx2,
            crx2,
        )
        .await;
    while sse_rx2.recv().await.is_some() {}
    assert!(controller2.switch_calls().is_empty());

    // Part C: dry_run = true with default auto_follow_display = true MUST NOT mutate active display.
    let scanner3 = Arc::new(StaticScanner::macos(1512, 982, 2.0));
    let driver3 = Arc::new(RecordingDriver::default());
    let (node3, slot3) = LocalDeviceNode::new(scanner3, driver3);
    let slot3_arc = Arc::new(slot3);
    slot3_arc.publish(FramePacket {
        frame_seq: 1,
        ts_ms: 10,
        width: 1280,
        height: 831,
        is_keyframe: true,
        changed_ratio: 1.0,
        dirty_rects: vec![RectNorm::new(0.0, 0.0, 1.0, 1.0).unwrap()],
    });
    let controller3 = Arc::new(MockDisplayController::new(Some(Arc::clone(&slot3_arc)), 10));
    controller3.set_locate_target(Some("display_2"));
    node3.attach_display_controller(Arc::clone(&controller3) as Arc<dyn LocalDisplayController>);

    let transport3 = Arc::new(OsOpenTwoTurnModel::new(Arc::clone(&slot3_arc)));
    let brain3 = SessionBrain::new(
        "sess_autofollow_dry_run",
        DeployMode::Local,
        Arc::new(node3),
        Arc::clone(&transport3) as Arc<dyn ModelTransport>,
    );
    let (sse_tx3, mut sse_rx3) = mpsc::channel(32);
    let (_ctx3, crx3) = watch::channel(false);
    brain3
        .run_task(
            TaskRequest {
                goal: "dry run open calculator".to_string(),
                max_steps: 4,
                timeout_ms: 10_000,
                dry_run: true,
                max_stagnant_steps: 3,
                stream_config: StreamConfig::default(),
                context_mode: Default::default(),
            },
            sse_tx3,
            crx3,
        )
        .await;
    while sse_rx3.recv().await.is_some() {}
    assert!(
        controller3.switch_calls().is_empty(),
        "dry_run must never call select_display"
    );
}

#[tokio::test]
async fn display_switch_serializes_against_concurrent_atoms_and_rejects_mid_task_http_switch() {
    // 1. Concurrent execute_atoms racing a 100ms switch_display cannot leave ActiveState dirty
    //    when switch_display completes.
    let scanner = Arc::new(StaticScanner::macos(1512, 982, 2.0));
    let driver = Arc::new(RecordingDriver::default());
    let (node, _slot) = LocalDeviceNode::new(scanner, Arc::clone(&driver));
    let mut ctrl = MockDisplayController::new(None, 2);
    ctrl.switch_delay = Duration::from_millis(100);
    let controller = Arc::new(ctrl);
    node.attach_display_controller(Arc::clone(&controller) as Arc<dyn LocalDisplayController>);
    let node = Arc::new(node);

    let node_sw = Arc::clone(&node);
    let sw_handle = tokio::spawn(async move {
        let res = node_sw.select_display("display_2").await;
        (res, std::time::Instant::now())
    });
    tokio::time::sleep(Duration::from_millis(15)).await;
    let node_atoms = Arc::clone(&node);
    let atoms_handle = tokio::spawn(async move {
        node_atoms
            .execute_atoms(vec![
                AtomOp::KeyDown {
                    key: KeyCode::Shift,
                },
                AtomOp::Sleep { ms: 20 },
                AtomOp::KeyUp {
                    key: KeyCode::Shift,
                },
            ])
            .await
    });
    let (sw_res, sw_done_at) = sw_handle.await.unwrap();
    sw_res.unwrap();
    atoms_handle.await.unwrap().unwrap();
    let first_atom_at = driver
        .first_op_at
        .lock()
        .unwrap()
        .expect("atoms batch should execute after switch_display releases write lock");
    assert!(
        first_atom_at + Duration::from_millis(5) >= sw_done_at,
        "concurrent execute_atoms must not run while select_display holds exclusive display write lock"
    );
    assert!(node.is_action_state_clean().await);

    // 2. HTTP POST /v1/sessions/{id}/display while a task holds task_slot MUST return 409 Conflict.
    let (vlm_url, vlm_srv) = spawn_router(axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(|| async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            "data: [DONE]\n\n"
        }),
    ))
    .await
    .unwrap();
    let factory = Arc::new(MultiDisplayTestFactory::new());
    let (api_url, api_srv) = spawn_router(build_router(factory)).await.unwrap();
    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&json!({
            "endpoint": { "kind": "local_desktop" },
            "model": {
                "provider": "openai_compatible",
                "model": "mock-slow",
                "base_url": format!("{vlm_url}/v1"),
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap().to_string();

    let client_task = client.clone();
    let task_url = format!("{api_url}/v1/sessions/{sid}/tasks");
    let task_handle = tokio::spawn(async move {
        if let Ok(resp) = client_task
            .post(task_url)
            .json(&json!({ "goal": "hold task slot", "max_steps": 1, "timeout_ms": 5000 }))
            .send()
            .await
        {
            let _ = resp.text().await;
        }
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    let conflict = client
        .post(format!("{api_url}/v1/sessions/{sid}/display"))
        .json(&json!({ "display_id": "display_2" }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);

    let _ = client
        .post(format!("{api_url}/v1/sessions/{sid}/stop"))
        .send()
        .await;
    let _ = task_handle.await;
    let _ = client
        .delete(format!("{api_url}/v1/sessions/{sid}"))
        .send()
        .await;
    api_srv.abort();
    vlm_srv.abort();
}

#[tokio::test]
async fn http_and_remote_dual_mode_and_mcp_display_endpoints_are_equivalent() {
    let factory = Arc::new(MultiDisplayTestFactory::new());
    let node_router: Router = build_node_router(Arc::clone(&factory) as Arc<dyn DeviceFactory>);
    let (node_url, node_srv) = spawn_router(node_router).await.unwrap();

    let api_router: Router = build_router(Arc::clone(&factory) as Arc<dyn DeviceFactory>);
    let (api_url, api_srv) = spawn_router(api_router).await.unwrap();
    let client = reqwest::Client::new();

    let model_cfg = json!({
        "provider": "deepseek",
        "model": "deepseek-flash",
        "base_url": "https://api.deepseek.com/v1",
        "coord_space": "normalized_1000",
        "image_max_long_edge": 1280,
        "stream": true
    });

    // 1. Invalid initial display_id MUST fail cleanly AND shut down the remote device (zero leak).
    let bad_resp = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&json!({
            "remote_node_url": node_url,
            "display_id": "invalid_display_999",
            "model": model_cfg
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(factory.shutdown_total(), 1);

    // 2. Valid Remote session created directly on secondary display_2 via HTTP.
    let create_resp: Value = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&json!({
            "remote_node_url": node_url,
            "display_id": "display_2",
            "auto_follow_display": false,
            "model": model_cfg
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = create_resp["session_id"].as_str().unwrap().to_string();
    assert_eq!(create_resp["deploy_mode"], "remote");

    let displays_body: Value = client
        .get(format!("{api_url}/v1/sessions/{sid}/displays"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(displays_body["displays"].as_array().unwrap().len(), 2);

    let scan_body: Value = client
        .get(format!("{api_url}/v1/sessions/{sid}/scan"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(scan_body["profile"]["display"]["id"], "display_2");

    let switch_body: Value = client
        .post(format!("{api_url}/v1/sessions/{sid}/display"))
        .json(&json!({ "display_id": "display_1" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(switch_body["display"]["id"], "display_1");
    let _ = client
        .delete(format!("{api_url}/v1/sessions/{sid}"))
        .send()
        .await
        .unwrap();

    // 3. MCP stdio parity: create_session(display_id) + list_displays + select_display.
    let (mut c_in, s_in) = tokio::io::duplex(16 * 1024);
    let (s_out, c_out) = tokio::io::duplex(16 * 1024);
    let mcp_factory = Arc::clone(&factory) as Arc<dyn DeviceFactory>;
    let mcp_task = tokio::spawn(async move { serve_mcp_io(mcp_factory, s_in, s_out).await });
    let mut reader = BufReader::new(c_out);

    let mut rpc = async |req: Value| -> Value {
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        c_in.write_all(line.as_bytes()).await.unwrap();
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).await.unwrap();
        serde_json::from_str(&resp_line).unwrap()
    };

    let created = rpc(json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "create_session",
            "arguments": {
                "endpoint": { "kind": "local_desktop" },
                "display_id": "display_2",
                "model": model_cfg
            }
        }
    }))
    .await;
    let mcp_sid = created["result"]["structuredContent"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let scanned = rpc(json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {
            "name": "scan_device",
            "arguments": { "session_id": mcp_sid, "include_installed_apps": false }
        }
    }))
    .await;
    assert_eq!(
        scanned["result"]["structuredContent"]["profile"]["display"]["id"],
        "display_2"
    );
    assert_eq!(
        scanned["result"]["structuredContent"]["displays"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    drop(c_in);
    let _ = mcp_task.await;
    api_srv.abort();
    node_srv.abort();
}

#[cfg(all(target_os = "macos", feature = "live-device"))]
#[tokio::test]
async fn live_macos_single_active_capture_hot_switches_displays_when_secondary_present() {
    use omni_cua_action::{MacosActionDriver, MacosSystemScanner};
    use omni_cua_capture::{FrameEncoding, MacosScreenCapture};

    assert!(
        MacosScreenCapture::is_screen_capture_authorized(),
        "macOS Screen Recording permission required for live-device capture test"
    );
    let scanner = MacosSystemScanner::new();
    let displays = scanner.list_displays().unwrap();
    assert!(!displays.is_empty());

    let primary = displays[0].clone();
    let primary_id = primary.id.as_deref().unwrap().parse::<u32>().unwrap();
    let driver = MacosActionDriver::new(primary.clone()).unwrap();
    let (slot, mut rx) = LatestFrameSlot::new();
    let capture = MacosScreenCapture::start_for_display_with_encoding(
        slot,
        StreamConfig::default(),
        FrameEncoding::Jpeg { quality: 85 },
        Some(primary_id),
    )
    .unwrap();

    // Wait for initial primary frame.
    let mut seq = 0u64;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(f) = rx.borrow_and_update().clone()
                && f.frame_seq > seq
            {
                seq = f.frame_seq;
                break;
            }
            rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    if let Some(secondary) = displays.get(1) {
        let sec_id = secondary.id.as_deref().unwrap().parse::<u32>().unwrap();
        capture.switch_display(sec_id).unwrap();
        driver.set_display(secondary.clone()).unwrap();
        assert_eq!(driver.active_display().id, secondary.id);

        let keyframe = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(f) = rx.borrow_and_update().clone()
                    && f.frame_seq > seq
                {
                    seq = f.frame_seq;
                    if f.is_keyframe {
                        return f;
                    }
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .expect("secondary display hot-switch must emit a fresh keyframe");
        assert!(keyframe.is_keyframe);
        assert!(keyframe.width > 0 && keyframe.height > 0);
    }

    capture.stop();
}
