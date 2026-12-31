use async_trait::async_trait;
use omni_cua_capture::{BgraFrameProcessor, FrameEncoding, LatestFrameSlot};
use omni_cua_harness_tests::{NoopDriver, StaticScanner};
use omni_cua_protocol::{AtomErrorCode, DisplayInfo, Rotation, StreamConfig};
use omni_cua_runtime::{DeviceNode, DeviceNodeError, LocalDeviceNode, LocalDisplayController};
use std::io::Cursor;
use std::sync::{Arc, Mutex};

fn solid_bgra(width: u32, height: u32, bgr: [u8; 3]) -> Vec<u8> {
    let mut buf = vec![0u8; (width as usize) * (height as usize) * 4];
    for px in buf.chunks_exact_mut(4) {
        px[0] = bgr[0];
        px[1] = bgr[1];
        px[2] = bgr[2];
        px[3] = 255;
    }
    buf
}

fn png_dimensions(bytes: &[u8]) -> (u32, u32) {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let reader = decoder.read_info().expect("valid png header");
    (reader.info().width, reader.info().height)
}

fn jpeg_dimensions(bytes: &[u8]) -> (u32, u32) {
    assert!(bytes.len() > 4 && bytes[0] == 0xFF && bytes[1] == 0xD8);
    let mut i = 2;
    while i + 9 < bytes.len() {
        assert_eq!(bytes[i], 0xFF);
        let marker = bytes[i + 1];
        i += 2;
        if matches!(marker, 0xC0..=0xC2) {
            let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]);
            let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]);
            return (u32::from(w), u32::from(h));
        }
        let seg_len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
        i += seg_len;
    }
    panic!("JPEG SOF marker not found");
}

fn primary_display() -> DisplayInfo {
    DisplayInfo {
        id: Some("display_1".to_string()),
        is_primary: true,
        origin: [0, 0],
        logical_size: [1440, 900],
        physical_size: [2880, 1800],
        scale_factor: 2.0,
        rotation: Rotation::Deg0,
    }
}

struct RecordingDisplayController {
    configured: Mutex<Vec<StreamConfig>>,
    fail_with: Mutex<Option<DeviceNodeError>>,
    slot: Option<Arc<LatestFrameSlot>>,
    processor: Option<Arc<Mutex<BgraFrameProcessor>>>,
    observed_dims_during_configure: Mutex<Vec<(u32, u32)>>,
}

impl RecordingDisplayController {
    fn new(
        slot: Option<Arc<LatestFrameSlot>>,
        processor: Option<Arc<Mutex<BgraFrameProcessor>>>,
    ) -> Self {
        Self {
            configured: Mutex::new(Vec::new()),
            fail_with: Mutex::new(None),
            slot,
            processor,
            observed_dims_during_configure: Mutex::new(Vec::new()),
        }
    }

    fn set_failure(&self, err: Option<DeviceNodeError>) {
        *self.fail_with.lock().unwrap() = err;
    }

    fn configured_configs(&self) -> Vec<StreamConfig> {
        self.configured.lock().unwrap().clone()
    }
}

#[async_trait]
impl LocalDisplayController for RecordingDisplayController {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, DeviceNodeError> {
        Ok(vec![primary_display()])
    }

    fn active_display(&self) -> DisplayInfo {
        primary_display()
    }

    async fn switch_display(&self, _display_id: &str) -> Result<DisplayInfo, DeviceNodeError> {
        Ok(primary_display())
    }

    async fn configure_stream(&self, cfg: &StreamConfig) -> Result<(), DeviceNodeError> {
        self.configured.lock().unwrap().push(cfg.clone());
        if let (Some(slot), Some(proc_arc)) = (self.slot.clone(), self.processor.clone()) {
            // Proves `FrameSubscription.sample` mutex is NOT held across `configure_stream` and
            // that `subscription.subscribe` has NOT updated the active config yet.
            let dims = tokio::task::spawn_blocking(move || {
                let pixels = solid_bgra(1920, 1200, [30, 60, 90]);
                let mut captured_dims = None;
                slot.capture_and_publish(|| {
                    let frame =
                        proc_arc
                            .lock()
                            .unwrap()
                            .process_bgra(&pixels, 1920, 1200, 1920 * 4, 1)?;
                    captured_dims = frame.as_ref().map(|f| (f.packet.width, f.packet.height));
                    Ok(frame)
                })
                .unwrap();
                captured_dims
            })
            .await
            .unwrap();
            if let Some(d) = dims {
                self.observed_dims_during_configure.lock().unwrap().push(d);
            }
        }
        if let Some(err) = self.fail_with.lock().unwrap().clone() {
            return Err(err);
        }
        Ok(())
    }

    async fn locate_app_display(
        &self,
        _app_id: Option<&str>,
    ) -> Result<Option<String>, DeviceNodeError> {
        Ok(Some("display_1".to_string()))
    }

    async fn shutdown(&self) {}
}

#[tokio::test]
async fn bound_processor_honors_subscribed_max_long_edge_and_resets_l1_gate_on_change() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1920, 1200, 2.0)),
        Arc::new(NoopDriver),
    );
    let mut processor =
        BgraFrameProcessor::for_slot(&slot, StreamConfig::default(), FrameEncoding::Png);
    let pixels = solid_bgra(1920, 1200, [40, 120, 200]);
    let stride = 1920 * 4;

    let _rx_640 = node
        .subscribe_frames(StreamConfig {
            max_long_edge: 640,
            ..Default::default()
        })
        .await
        .unwrap();

    let first = processor
        .process_bgra(&pixels, 1920, 1200, stride, 10)
        .unwrap()
        .expect("first frame should emit as keyframe");
    assert!(first.packet.is_keyframe);
    assert_eq!((first.packet.width, first.packet.height), (640, 400));
    assert_eq!(
        png_dimensions(&first.image.as_ref().unwrap().bytes),
        (640, 400)
    );
    assert!(
        processor
            .process_bgra(&pixels, 1920, 1200, stride, 20)
            .unwrap()
            .is_none(),
        "identical frame with unchanged max_long_edge should be suppressed"
    );

    let _rx_960 = node
        .subscribe_frames(StreamConfig {
            max_long_edge: 960,
            ..Default::default()
        })
        .await
        .unwrap();

    let resized = processor
        .process_bgra(&pixels, 1920, 1200, stride, 30)
        .unwrap()
        .expect("changing subscribed max_long_edge on a static frame must reset L1 gate");
    assert!(resized.packet.is_keyframe);
    assert_eq!((resized.packet.width, resized.packet.height), (960, 600));
    assert_eq!(
        png_dimensions(&resized.image.as_ref().unwrap().bytes),
        (960, 600)
    );
    assert!(
        processor
            .process_bgra(&pixels, 1920, 1200, stride, 40)
            .unwrap()
            .is_none(),
        "subsequent static frame at 960 should be suppressed"
    );

    let _rx_native = node
        .subscribe_frames(StreamConfig {
            max_long_edge: 0,
            ..Default::default()
        })
        .await
        .unwrap();

    let native = processor
        .process_bgra(&pixels, 1920, 1200, stride, 50)
        .unwrap()
        .expect("switching to unscaled max_long_edge=0 must reset L1 gate");
    assert!(native.packet.is_keyframe);
    assert_eq!((native.packet.width, native.packet.height), (1920, 1200));
    assert_eq!(
        png_dimensions(&native.image.as_ref().unwrap().bytes),
        (1920, 1200)
    );
}

#[tokio::test]
async fn bound_jpeg_processor_honors_subscribed_max_long_edge_and_resets_l1_gate() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1920, 1200, 2.0)),
        Arc::new(NoopDriver),
    );
    let mut processor = BgraFrameProcessor::for_slot(
        &slot,
        StreamConfig::default(),
        FrameEncoding::Jpeg { quality: 85 },
    );
    let pixels = solid_bgra(1920, 1200, [80, 160, 220]);
    let stride = 1920 * 4;

    let _rx_640 = node
        .subscribe_frames(StreamConfig {
            max_long_edge: 640,
            ..Default::default()
        })
        .await
        .unwrap();

    let first = processor
        .process_bgra(&pixels, 1920, 1200, stride, 10)
        .unwrap()
        .expect("first jpeg frame");
    assert!(first.packet.is_keyframe);
    assert_eq!((first.packet.width, first.packet.height), (640, 400));
    assert_eq!(
        jpeg_dimensions(&first.image.as_ref().unwrap().bytes),
        (640, 400)
    );
    assert!(
        processor
            .process_bgra(&pixels, 1920, 1200, stride, 20)
            .unwrap()
            .is_none()
    );

    let _rx_960 = node
        .subscribe_frames(StreamConfig {
            max_long_edge: 960,
            ..Default::default()
        })
        .await
        .unwrap();

    let resized = processor
        .process_bgra(&pixels, 1920, 1200, stride, 30)
        .unwrap()
        .expect("resized jpeg keyframe");
    assert!(resized.packet.is_keyframe);
    assert_eq!((resized.packet.width, resized.packet.height), (960, 600));
    assert_eq!(
        jpeg_dimensions(&resized.image.as_ref().unwrap().bytes),
        (960, 600)
    );
}

#[tokio::test]
async fn local_device_node_subscribe_frames_configures_controller_before_subscribing() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1440, 900, 2.0)),
        Arc::new(NoopDriver),
    );
    let slot = Arc::new(slot);
    let processor = Arc::new(Mutex::new(BgraFrameProcessor::for_slot(
        &slot,
        StreamConfig::default(),
        FrameEncoding::Png,
    )));
    let controller = Arc::new(RecordingDisplayController::new(
        Some(Arc::clone(&slot)),
        Some(Arc::clone(&processor)),
    ));
    node.attach_display_controller(Arc::clone(&controller) as Arc<dyn LocalDisplayController>);

    let target_cfg = StreamConfig {
        target_fps: 15,
        max_long_edge: 640,
        diff_threshold: 0.01,
        keyframe_ratio_threshold: 0.4,
    };
    let _rx = node.subscribe_frames(target_cfg.clone()).await.unwrap();

    assert_eq!(controller.configured_configs(), vec![target_cfg]);
    // During `configure_stream`, `subscription.subscribe` had not yet stored `640`, so the
    // processor still observed the startup fallback `1280` (and did not deadlock on `sample`).
    assert_eq!(
        *controller.observed_dims_during_configure.lock().unwrap(),
        vec![(1280, 800)]
    );

    // After `subscribe_frames` returns, the bound processor observes `640` and emits a keyframe.
    let pixels = solid_bgra(1920, 1200, [30, 60, 90]);
    let post_sub = processor
        .lock()
        .unwrap()
        .process_bgra(&pixels, 1920, 1200, 1920 * 4, 2)
        .unwrap()
        .expect("post-subscribe frame must reset gate and resize to 640");
    assert!(post_sub.packet.is_keyframe);
    assert_eq!((post_sub.packet.width, post_sub.packet.height), (640, 400));
}

#[tokio::test]
async fn local_device_node_subscribe_frames_propagates_controller_error_cleanly() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1440, 900, 2.0)),
        Arc::new(NoopDriver),
    );
    let mut processor =
        BgraFrameProcessor::for_slot(&slot, StreamConfig::default(), FrameEncoding::Png);
    let controller = Arc::new(RecordingDisplayController::new(None, None));
    node.attach_display_controller(Arc::clone(&controller) as Arc<dyn LocalDisplayController>);

    // First subscribe succeeds at 640.
    let _rx_ok = node
        .subscribe_frames(StreamConfig {
            max_long_edge: 640,
            ..Default::default()
        })
        .await
        .unwrap();

    let expected_err = DeviceNodeError::Disconnected {
        code: AtomErrorCode::DeviceDisconnected,
        message: "simulated updateConfiguration failure".to_string(),
    };
    controller.set_failure(Some(expected_err.clone()));

    let err = node
        .subscribe_frames(StreamConfig {
            target_fps: 60,
            max_long_edge: 1920,
            ..Default::default()
        })
        .await
        .expect_err("controller error must propagate from subscribe_frames");
    assert_eq!(err, expected_err);

    // Failed configure_stream must not overwrite the previously active subscription config (640).
    let pixels = solid_bgra(1920, 1200, [10, 20, 30]);
    let frame = processor
        .process_bgra(&pixels, 1920, 1200, 1920 * 4, 10)
        .unwrap()
        .expect("frame under preserved subscription");
    assert_eq!((frame.packet.width, frame.packet.height), (640, 400));
}

#[tokio::test]
async fn local_device_node_subscribe_frames_validates_thresholds_before_configuring_controller() {
    let (node, _slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1440, 900, 2.0)),
        Arc::new(NoopDriver),
    );
    let controller = Arc::new(RecordingDisplayController::new(None, None));
    node.attach_display_controller(Arc::clone(&controller) as Arc<dyn LocalDisplayController>);

    let err = node
        .subscribe_frames(StreamConfig {
            diff_threshold: f32::NAN,
            ..Default::default()
        })
        .await
        .expect_err("invalid threshold should fail before configure_stream");
    assert!(matches!(
        err,
        DeviceNodeError::Disconnected {
            code: AtomErrorCode::InternalError,
            ..
        }
    ));
    assert!(
        controller.configured_configs().is_empty(),
        "configure_stream must not be called when thresholds fail validation"
    );
}
