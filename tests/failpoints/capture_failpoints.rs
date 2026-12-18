#[cfg(feature = "failpoints")]
mod injected_capture {
    use omni_cua_capture::{
        BgraFrameProcessor, CaptureError, CapturedFrame, EncodedFrameImage, LatestFrameSlot,
    };
    use omni_cua_failpoints::fail;
    use omni_cua_protocol::{FramePacket, StreamConfig};
    use std::sync::Arc;

    fn solid_bgra(width: u32, height: u32, bgr: [u8; 3]) -> (Vec<u8>, usize) {
        let w = usize::try_from(width).unwrap();
        let h = usize::try_from(height).unwrap();
        let stride = w * 4;
        let mut buf = vec![0u8; stride * h];
        for px in buf.chunks_exact_mut(4) {
            px[0] = bgr[0];
            px[1] = bgr[1];
            px[2] = bgr[2];
            px[3] = 255;
        }
        (buf, stride)
    }

    #[test]
    fn failpoint_capture_device_disconnect_returns_disconnected() {
        let scenario = fail::FailScenario::setup();
        fail::cfg(
            "capture::stream::device_disconnect",
            "1*return(display_unplugged)",
        )
        .unwrap();

        let mut proc = BgraFrameProcessor::new(StreamConfig::default());
        let (bgra, stride) = solid_bgra(320, 200, [10, 20, 30]);
        let err = proc.process_bgra(&bgra, 320, 200, stride, 10).unwrap_err();
        assert!(
            matches!(err, CaptureError::Disconnected(ref msg) if msg.contains("display_unplugged")),
            "expected CaptureError::Disconnected, got {err:?}"
        );

        scenario.teardown();
    }

    #[test]
    fn failpoint_capture_unexpected_geometry_change_forces_keyframe() {
        let scenario = fail::FailScenario::setup();
        let mut proc = BgraFrameProcessor::new(StreamConfig::default());
        let (bgra, stride) = solid_bgra(320, 200, [40, 80, 120]);

        let f1 = proc
            .process_bgra(&bgra, 320, 200, stride, 10)
            .unwrap()
            .expect("first frame must emit");
        assert!(f1.packet.is_keyframe);
        // Without failpoint, identical frame is suppressed.
        assert!(
            proc.process_bgra(&bgra, 320, 200, stride, 20)
                .unwrap()
                .is_none()
        );

        // Inject unexpected geometry change on an identical static BGRA frame.
        fail::cfg(
            "capture::tile_diff::unexpected_geometry_change",
            "1*return(rotation_90)",
        )
        .unwrap();
        let f2 = proc
            .process_bgra(&bgra, 320, 200, stride, 30)
            .unwrap()
            .expect("unexpected geometry change must reset gate and emit keyframe");
        assert!(f2.packet.is_keyframe);
        assert!(f2.image.is_some());

        scenario.teardown();
    }

    #[test]
    fn failpoint_capture_frame_drop_preserves_image_ring_and_increments_counter() {
        let scenario = fail::FailScenario::setup();
        let (slot, _rx) = LatestFrameSlot::new();
        let reader = slot.image_reader();

        let pkt1 = FramePacket {
            frame_seq: 1,
            ts_ms: 10,
            width: 320,
            height: 200,
            is_keyframe: true,
            changed_ratio: 1.0,
            dirty_rects: vec![],
        };
        let img1 = EncodedFrameImage {
            mime_type: "image/png",
            bytes: Arc::from(vec![1u8, 2, 3, 4]),
        };
        assert!(slot.publish_captured(CapturedFrame::with_image(pkt1, img1)));

        fail::cfg("capture::stream::frame_drop", "1*return(drop)").unwrap();
        let pkt2 = FramePacket {
            frame_seq: 2,
            ts_ms: 20,
            width: 320,
            height: 200,
            is_keyframe: false,
            changed_ratio: 0.5,
            dirty_rects: vec![],
        };
        let img2 = EncodedFrameImage {
            mime_type: "image/png",
            bytes: Arc::from(vec![9u8, 9, 9, 9]),
        };
        assert!(!slot.publish_captured(CapturedFrame::with_image(pkt2, img2)));
        assert_eq!(slot.dropped_frames(), 1);
        assert!(reader.image_for_seq(2).is_none());
        assert_eq!(
            reader.image_for_seq(1).unwrap().bytes.as_ref(),
            &[1, 2, 3, 4]
        );

        scenario.teardown();
    }
}
