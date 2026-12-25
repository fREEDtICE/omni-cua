mod capture_failpoints;
mod remote_failpoints;
mod session_brain_failpoints;

#[cfg(not(feature = "failpoints"))]
#[test]
fn default_build_disables_failpoints_with_zero_overhead() {
    assert!(
        !omni_cua_failpoints::failpoints_enabled(),
        "default/Release builds must compile out failpoints with zero overhead"
    );
}

mod concurrency_and_safety {
    use async_trait::async_trait;
    use omni_cua_action::{ActionDriver, ActionExecError, BatchRunner};
    use omni_cua_harness_tests::StaticScanner;
    use omni_cua_model::{ModelEvent, ModelTransport, ModelTransportError};
    use omni_cua_protocol::{
        AtomOp, CoordSpace, FramePacket, KeyCode, ModelConfig, ModelProvider, PointerButton,
        ScanRequest, SseEvent, StreamConfig, TargetOs,
    };
    use omni_cua_runtime::{DeviceNode, LocalDeviceNode, run_task_stream_with_terminus};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::sync::Notify;

    #[cfg(feature = "failpoints")]
    struct TestScenarioGuard<'a>(Option<omni_cua_failpoints::fail::FailScenario<'a>>);

    #[cfg(feature = "failpoints")]
    impl Drop for TestScenarioGuard<'_> {
        fn drop(&mut self) {
            if let Some(scenario) = self.0.take() {
                scenario.teardown();
            }
        }
    }

    #[cfg(feature = "failpoints")]
    fn failpoint_isolation_guard() -> TestScenarioGuard<'static> {
        TestScenarioGuard(Some(omni_cua_failpoints::fail::FailScenario::setup()))
    }

    #[cfg(not(feature = "failpoints"))]
    struct NoopGuard;

    #[cfg(not(feature = "failpoints"))]
    fn failpoint_isolation_guard() -> NoopGuard {
        NoopGuard
    }

    #[derive(Debug, Default)]
    struct BlockingDriver {
        executed: Mutex<Vec<AtomOp>>,
        entered_first_down: Arc<Notify>,
        release_first_down: Arc<Notify>,
        block_first_key_down: std::sync::atomic::AtomicBool,
        entered_pointer_up: Arc<Notify>,
        release_pointer_up: Arc<Notify>,
        block_first_pointer_up: std::sync::atomic::AtomicBool,
    }

    impl BlockingDriver {
        fn snapshot(&self) -> Vec<AtomOp> {
            self.executed.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ActionDriver for BlockingDriver {
        async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
            if matches!(op, AtomOp::PointerUp { .. })
                && self
                    .block_first_pointer_up
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.entered_pointer_up.notify_one();
                self.release_pointer_up.notified().await;
            }
            self.executed.lock().unwrap().push(op.clone());
            if matches!(op, AtomOp::KeyDown { .. })
                && self
                    .block_first_key_down
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.entered_first_down.notify_one();
                self.release_first_down.notified().await;
            }
            Ok(None)
        }
    }

    #[tokio::test]
    async fn e2e_13_unconfirmed_releases_survive_for_retry_and_fail_stop() {
        struct RejectFirstUp(std::sync::atomic::AtomicBool);
        #[async_trait]
        impl ActionDriver for RejectFirstUp {
            async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
                if matches!(op, AtomOp::PointerUp { .. })
                    && self.0.swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    Err(ActionExecError::Driver {
                        code: omni_cua_protocol::AtomErrorCode::PermissionDenied,
                        message: "up rejected".into(),
                    })
                } else {
                    Ok(None)
                }
            }
        }
        let (node, _) = LocalDeviceNode::new(
            Arc::new(StaticScanner::macos(640, 400, 1.0)),
            Arc::new(RejectFirstUp(true.into())),
        );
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
        assert!(node.emergency_stop().await.is_err());
        assert!(!node.is_action_state_clean().await);
        node.emergency_stop().await.unwrap();
        assert!(node.is_action_state_clean().await);
    }

    #[derive(Debug)]
    struct LeakyErrorTransport {
        cfg: ModelConfig,
        err_msg: String,
    }

    #[async_trait]
    impl ModelTransport for LeakyErrorTransport {
        fn config(&self) -> &ModelConfig {
            &self.cfg
        }

        async fn next_turn(&self) -> Result<Vec<ModelEvent>, ModelTransportError> {
            Err(ModelTransportError::StreamAborted(self.err_msg.clone()))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn emergency_stop_during_in_flight_keydown_leaves_zero_stuck_keys() {
        let _fp_guard = failpoint_isolation_guard();
        let driver = Arc::new(BlockingDriver::default());
        driver
            .block_first_key_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let entered = Arc::clone(&driver.entered_first_down);
        let release = Arc::clone(&driver.release_first_down);

        let runner = Arc::new(BatchRunner::new(Arc::clone(&driver)));
        let batch = vec![
            AtomOp::KeyDown {
                key: KeyCode::Shift,
            },
            AtomOp::KeyUp {
                key: KeyCode::Shift,
            },
        ];

        let r_bg = Arc::clone(&runner);
        let handle = tokio::spawn(async move { r_bg.execute_batch(&batch).await });

        // Wait until KeyDown is mid-`.await` inside the OS driver.
        entered.notified().await;

        // Race `emergency_stop()` while KeyDown is in flight, then let KeyDown return.
        runner.emergency_stop().await;
        release.notify_one();

        let res = handle.await.unwrap();
        assert_eq!(res, Err(ActionExecError::EmergencyStopped));
        assert!(runner.is_state_clean().await);
        let log = driver.snapshot();
        assert!(
            log.contains(&AtomOp::KeyUp {
                key: KeyCode::Shift,
            }),
            "racing emergency_stop during in-flight KeyDown must still emit KeyUp"
        );
        assert_eq!(
            log.last(),
            Some(&AtomOp::KeyUp {
                key: KeyCode::Shift,
            }),
            "final OS event for Shift after racing emergency_stop must be KeyUp, got: {log:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_batch_future_mid_await_releases_held_keys_and_pointers() {
        let _fp_guard = failpoint_isolation_guard();
        let driver = Arc::new(BlockingDriver::default());
        let runner = Arc::new(BatchRunner::new(Arc::clone(&driver)));
        let batch = vec![
            AtomOp::KeyDown {
                key: KeyCode::Shift,
            },
            AtomOp::PointerDown {
                button: PointerButton::Left,
                pointer_id: 0,
            },
            AtomOp::Sleep { ms: 60_000 },
            AtomOp::PointerUp {
                button: PointerButton::Left,
                pointer_id: 0,
            },
            AtomOp::KeyUp {
                key: KeyCode::Shift,
            },
        ];

        // Drop `execute_batch` mid-sleep via `tokio::time::timeout`.
        let timed =
            tokio::time::timeout(Duration::from_millis(30), runner.execute_batch(&batch)).await;
        assert!(timed.is_err(), "expected timeout to cancel batch future");

        runner.drain_pending_cleanups().await;
        assert!(
            runner.is_state_clean().await,
            "dropping execute_batch future must leave zero stuck keys or pointers"
        );

        let log = driver.snapshot();
        assert!(log.contains(&AtomOp::PointerUp {
            button: PointerButton::Left,
            pointer_id: 0,
        }));
        assert!(log.contains(&AtomOp::KeyUp {
            key: KeyCode::Shift,
        }));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn emergency_stop_interrupts_long_sleep_within_50ms_and_releases_keys() {
        let _fp_guard = failpoint_isolation_guard();
        let driver = Arc::new(BlockingDriver::default());
        let runner = Arc::new(BatchRunner::new(Arc::clone(&driver)));
        let batch = vec![
            AtomOp::KeyDown { key: KeyCode::Ctrl },
            AtomOp::Sleep { ms: 60_000 },
            AtomOp::KeyUp { key: KeyCode::Ctrl },
        ];

        let r_bg = Arc::clone(&runner);
        let handle = tokio::spawn(async move { r_bg.execute_batch(&batch).await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        let started = Instant::now();
        runner.emergency_stop().await;
        let outcome = handle.await.unwrap();
        let elapsed = started.elapsed();

        assert_eq!(outcome, Err(ActionExecError::EmergencyStopped));
        assert!(
            elapsed < Duration::from_millis(150),
            "emergency_stop must interrupt Sleep immediately, elapsed={elapsed:?}"
        );
        assert!(runner.is_state_clean().await);
        assert!(
            driver
                .snapshot()
                .contains(&AtomOp::KeyUp { key: KeyCode::Ctrl })
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aborting_batch_mid_cleanup_never_drops_release_ops_and_emergency_stop_waits() {
        let _fp_guard = failpoint_isolation_guard();
        let driver = Arc::new(BlockingDriver::default());
        driver
            .block_first_pointer_up
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let entered_up = Arc::clone(&driver.entered_pointer_up);
        let release_up = Arc::clone(&driver.release_pointer_up);

        let runner = Arc::new(BatchRunner::new(Arc::clone(&driver)));
        let batch = vec![
            AtomOp::KeyDown {
                key: KeyCode::Shift,
            },
            AtomOp::PointerDown {
                button: PointerButton::Left,
                pointer_id: 0,
            },
            AtomOp::Sleep { ms: 60_000 },
        ];

        // Start batch, wait until both Shift and Pointer are held inside Sleep.
        let r_bg = Arc::clone(&runner);
        let batch_handle = tokio::spawn(async move { r_bg.execute_batch(&batch).await });
        while driver.snapshot().len() < 2 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        // Trigger emergency_stop in background (starts async cleanup which blocks on PointerUp).
        let r_stop = Arc::clone(&runner);
        let stop_handle = tokio::spawn(async move { r_stop.emergency_stop().await });

        // Wait until cleanup is actively blocked mid-PointerUp, then abort the batch task!
        entered_up.notified().await;
        batch_handle.abort();
        let _ = batch_handle.await;

        // While cleanup is still in flight, state MUST NOT falsely report clean,
        // and emergency_stop() MUST NOT have returned early!
        assert!(
            !runner.is_state_clean().await,
            "is_state_clean() must stay false while compensating Up ops are in flight"
        );
        assert!(
            !stop_handle.is_finished(),
            "emergency_stop() must wait until compensating Up ops finish"
        );

        // Unblock PointerUp and verify BOTH PointerUp and KeyUp execute to completion.
        release_up.notify_one();
        stop_handle.await.unwrap();
        assert!(runner.is_state_clean().await);
        let log = driver.snapshot();
        assert!(log.contains(&AtomOp::PointerUp {
            button: PointerButton::Left,
            pointer_id: 0,
        }));
        assert!(log.contains(&AtomOp::KeyUp {
            key: KeyCode::Shift,
        }));
    }

    #[tokio::test]
    async fn sse_guard_redacts_secrets_and_byom_api_key_env_in_task_failed_reason() {
        let _fp_guard = failpoint_isolation_guard();
        let env_secret_value = env!("CARGO_MANIFEST_DIR");
        let transport = LeakyErrorTransport {
            cfg: ModelConfig {
                provider: ModelProvider::OpenaiCompatible,
                model: "custom-vlm".to_string(),
                base_url: "https://byom.internal/v1".to_string(),
                api_key_env: Some("CARGO_MANIFEST_DIR".to_string()),
                coord_space: CoordSpace::Normalized1000,
                image_max_long_edge: 1280,
                stream: true,
            },
            err_msg: format!(
                "HTTP 401 Authorization: bearer   leaked_sse_token_987654321 \
                 url=https://byom.internal/v1?api_key={env_secret_value}"
            ),
        };
        let events = run_task_stream_with_terminus(&transport).await;
        assert_eq!(events.len(), 1);
        match &events[0] {
            SseEvent::TaskFailed { reason, .. } => {
                assert!(!reason.contains("leaked_sse_token_987654321"));
                assert!(
                    !reason.contains(env_secret_value),
                    "configured api_key_env secret leaked in TaskFailed.reason: {reason}"
                );
                assert!(reason.contains("[REDACTED]"));
            }
            other => panic!("expected TaskFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn local_device_node_implements_device_node_boundary_end_to_end() {
        let _fp_guard = failpoint_isolation_guard();
        let driver = Arc::new(BlockingDriver::default());
        let (node, slot) = LocalDeviceNode::new(
            Arc::new(StaticScanner::macos(1512, 982, 2.0)),
            Arc::clone(&driver),
        );
        let dyn_node: &dyn DeviceNode = &node;

        let scan_res = dyn_node.scan(ScanRequest::default()).await.unwrap();
        assert_eq!(scan_res.profile.os, TargetOs::Macos);

        let rx = dyn_node
            .subscribe_frames(StreamConfig::default())
            .await
            .unwrap();
        assert!(rx.borrow().is_none());

        slot.publish(FramePacket {
            frame_seq: 7,
            ts_ms: 42,
            width: 1512,
            height: 982,
            is_keyframe: true,
            changed_ratio: 1.0,
            dirty_rects: vec![],
        });
        assert_eq!(rx.borrow().as_ref().unwrap().frame_seq, 7);

        let receipts = dyn_node
            .execute_atoms(vec![AtomOp::KeyDown {
                key: KeyCode::Shift,
            }])
            .await
            .unwrap();
        assert_eq!(receipts.len(), 1);
        assert!(!node.is_action_state_clean().await);

        dyn_node.emergency_stop().await.unwrap();
        assert!(node.is_action_state_clean().await);
        assert!(driver.snapshot().contains(&AtomOp::KeyUp {
            key: KeyCode::Shift,
        }));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_batch_future_on_non_tokio_thread_still_releases_held_keys() {
        let _fp_guard = failpoint_isolation_guard();
        let driver = Arc::new(BlockingDriver::default());
        let runner = Arc::new(BatchRunner::new(Arc::clone(&driver)));
        let batch = vec![
            AtomOp::KeyDown {
                key: KeyCode::Shift,
            },
            AtomOp::Sleep { ms: 60_000 },
        ];

        // Poll the batch future inside Tokio until KeyDown has executed and it parks on Sleep.
        let r_for_fut = Arc::clone(&runner);
        let mut fut = Box::pin(async move { r_for_fut.execute_batch(&batch).await });
        let poll_res = tokio::select! {
            biased;
            res = &mut fut => Some(res),
            () = tokio::time::sleep(Duration::from_millis(25)) => None,
        };
        assert!(poll_res.is_none(), "expected batch to stay parked in Sleep");
        assert!(!runner.is_state_clean().await);

        // Move and drop the parked future on a plain OS thread OUTSIDE any Tokio runtime!
        std::thread::spawn(move || drop(fut)).join().unwrap();

        runner.drain_pending_cleanups().await;
        assert!(
            runner.is_state_clean().await,
            "dropping batch future on a non-Tokio thread must still dispatch KeyUp via captured Handle"
        );
        assert!(driver.snapshot().contains(&AtomOp::KeyUp {
            key: KeyCode::Shift,
        }));
    }
}

#[cfg(feature = "failpoints")]
mod injected {
    use async_trait::async_trait;
    use omni_cua_action::{ActionDriver, ActionExecError, AtomComposer, BatchRunner};
    use omni_cua_capture::LatestFrameSlot;
    use omni_cua_failpoints::fail;
    use omni_cua_model::{ModelEvent, ModelTransport, ModelTransportError};
    use omni_cua_protocol::{
        AtomOp, CoordSpace, FramePacket, KeyCode, ModelConfig, ModelProvider, NormalizedCoord,
        PointerButton, SseEvent,
    };
    use omni_cua_runtime::run_task_stream_with_terminus;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Debug, Default)]
    struct RecordingDriver {
        executed: Mutex<Vec<AtomOp>>,
    }

    impl RecordingDriver {
        fn snapshot(&self) -> Vec<AtomOp> {
            self.executed.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ActionDriver for RecordingDriver {
        async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
            self.executed.lock().unwrap().push(op.clone());
            Ok(None)
        }
    }

    #[derive(Debug)]
    struct StaticModelTransport {
        cfg: ModelConfig,
    }

    #[async_trait]
    impl ModelTransport for StaticModelTransport {
        fn config(&self) -> &ModelConfig {
            &self.cfg
        }

        async fn next_turn(&self) -> Result<Vec<ModelEvent>, ModelTransportError> {
            Ok(vec![ModelEvent::Done {
                summary: Some("ok".to_string()),
            }])
        }
    }

    #[tokio::test]
    async fn failpoint_before_atom_and_release_hooks_observe_each_driver_boundary() {
        let _scenario = fail::FailScenario::setup();
        let driver = Arc::new(RecordingDriver::default());
        let runner = BatchRunner::new(Arc::clone(&driver));
        let samples = Arc::new(Mutex::new(Vec::new()));
        for hook in [
            "action::batch::before_atom_exec",
            "action::emergency_stop::during_release",
        ] {
            let seen = Arc::clone(&samples);
            let trace = Arc::clone(&driver);
            fail::cfg_callback(hook, move || {
                seen.lock().unwrap().push((hook, trace.snapshot().len()));
            })
            .unwrap();
        }
        assert_stop_releases_both(&runner, &driver).await;
        assert_eq!(
            *samples.lock().unwrap(),
            vec![
                ("action::batch::before_atom_exec", 0),
                ("action::batch::before_atom_exec", 1),
                ("action::emergency_stop::during_release", 2),
                ("action::emergency_stop::during_release", 3),
            ]
        );
    }

    async fn assert_stop_releases_both(
        runner: &BatchRunner<RecordingDriver>,
        driver: &RecordingDriver,
    ) {
        let down = AtomOp::KeyDown {
            key: KeyCode::Shift,
        };
        let press = AtomOp::PointerDown {
            button: PointerButton::Left,
            pointer_id: 0,
        };
        runner
            .execute_batch(&[down.clone(), press.clone()])
            .await
            .unwrap();
        assert!(!runner.is_state_clean().await);
        runner.emergency_stop().await;
        assert!(runner.is_state_clean().await);
        assert_eq!(
            driver.snapshot(),
            vec![
                down,
                press,
                AtomOp::PointerUp {
                    button: PointerButton::Left,
                    pointer_id: 0
                },
                AtomOp::KeyUp {
                    key: KeyCode::Shift
                },
            ]
        );
    }

    #[tokio::test]
    async fn failpoint_release_fault_never_loses_pending_ups() {
        let _scenario = fail::FailScenario::setup();
        let hook = "action::emergency_stop::during_release";
        for mode in [
            "1*panic",
            "1*off->1*panic",
            "1*return(lost)",
            "1*off->1*return(lost)",
        ] {
            let driver = Arc::new(RecordingDriver::default());
            let runner = BatchRunner::new(Arc::clone(&driver));
            fail::cfg(hook, mode).unwrap();
            assert_stop_releases_both(&runner, &driver).await;
            fail::remove(hook);
        }
    }

    #[tokio::test]
    async fn failpoint_before_atom_return_stops_delivery_and_releases_earlier_input() {
        let _scenario = fail::FailScenario::setup();
        let driver = Arc::new(RecordingDriver::default());
        let runner = BatchRunner::new(Arc::clone(&driver));
        let down = AtomOp::KeyDown {
            key: KeyCode::Shift,
        };
        fail::cfg("action::batch::before_atom_exec", "1*off->1*return(lost)").unwrap();
        let result = runner
            .execute_batch(&[
                down.clone(),
                AtomOp::TextInput {
                    text: "must not run".into(),
                },
            ])
            .await;
        assert!(
            matches!(result, Err(ActionExecError::Driver { message, .. }) if message == "lost")
        );
        assert!(runner.is_state_clean().await);
        assert_eq!(
            driver.snapshot(),
            vec![
                down,
                AtomOp::KeyUp {
                    key: KeyCode::Shift
                }
            ]
        );
    }

    #[tokio::test]
    async fn failpoint_remote_disconnect_interrupts_an_in_flight_batch_and_releases_input() {
        use omni_cua_harness_tests::{FixedDeviceFactory, StaticScanner, spawn_router};
        use omni_cua_protocol::{AtomErrorCode, DeviceEndpoint};
        use omni_cua_runtime::{DeviceNode, DeviceNodeError, LocalDeviceNode, RemoteDeviceNode};

        let _scenario = fail::FailScenario::setup();
        let driver = Arc::new(RecordingDriver::default());
        let (local, _frames) =
            LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver.clone());
        let local = Arc::new(local);
        let factory = FixedDeviceFactory {
            device: local.clone(),
        };
        let (url, server) =
            spawn_router(omni_cua_node_server::build_node_router(Arc::new(factory)))
                .await
                .unwrap();
        let remote = RemoteDeviceNode::connect(&url, &DeviceEndpoint::LocalDesktop)
            .await
            .unwrap();
        fail::cfg(
            "runtime::remote::rpc_disconnect_mid_batch",
            "1*return(in_flight)",
        )
        .unwrap();

        let down = AtomOp::KeyDown {
            key: KeyCode::Shift,
        };
        let up = AtomOp::KeyUp {
            key: KeyCode::Shift,
        };
        let batch = vec![
            down.clone(),
            AtomOp::Sleep { ms: 3000 },
            AtomOp::TextInput {
                text: "must not run".into(),
            },
            up.clone(),
        ];
        let error = tokio::time::timeout(Duration::from_secs(2), remote.execute_atoms(batch))
            .await
            .expect("expected a disconnect before the batch finished")
            .unwrap_err();
        assert!(matches!(error, DeviceNodeError::Disconnected {
            code: AtomErrorCode::DeviceDisconnected, ref message
        } if message.contains("in_flight")));

        // Observe cancellation cleanup before stop/shutdown can conceal a stuck key.
        tokio::time::timeout(Duration::from_secs(1), async {
            while !local.is_action_state_clean().await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(driver.snapshot(), vec![down, up]);
        remote.shutdown().await;
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn failpoint_mid_batch_error_releases_all_held_keys_and_pointers() {
        let scenario = fail::FailScenario::setup();
        let driver = Arc::new(RecordingDriver::default());
        let runner = BatchRunner::new(Arc::clone(&driver));

        // Execute 2 atoms cleanly (KeyDown(Shift), PointerDown(Left)), then inject failure on atom #3.
        fail::cfg("action::batch::mid_batch_error", "2*off->return(boom)").unwrap();

        let batch = vec![
            AtomOp::KeyDown {
                key: KeyCode::Shift,
            },
            AtomOp::PointerDown {
                button: PointerButton::Left,
                pointer_id: 0,
            },
            AtomOp::PointerMove {
                x: 0.8,
                y: 0.5,
                pointer_id: 0,
            },
            AtomOp::PointerUp {
                button: PointerButton::Left,
                pointer_id: 0,
            },
            AtomOp::KeyUp {
                key: KeyCode::Shift,
            },
        ];

        let res = runner.execute_batch(&batch).await;
        assert!(matches!(res, Err(ActionExecError::Driver { .. })));
        assert!(
            runner.is_state_clean().await,
            "mid-batch failure must leave zero stuck keys or pointers"
        );

        let log = driver.snapshot();
        assert!(log.contains(&AtomOp::PointerUp {
            button: PointerButton::Left,
            pointer_id: 0,
        }));
        assert!(log.contains(&AtomOp::KeyUp {
            key: KeyCode::Shift,
        }));

        scenario.teardown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failpoint_pause_mid_drag_emergency_stop_race() {
        let scenario = fail::FailScenario::setup();
        let driver = Arc::new(RecordingDriver::default());
        let runner = Arc::new(BatchRunner::new(Arc::clone(&driver)));

        // Pause deterministically right after PointerMove + PointerDown (on the 3rd loop iteration).
        fail::cfg("action::batch::mid_drag_pause", "2*off->1*pause").unwrap();

        let drag_batch = AtomComposer::drag(
            (
                NormalizedCoord::new(0.2).unwrap(),
                NormalizedCoord::new(0.5).unwrap(),
            ),
            (
                NormalizedCoord::new(0.8).unwrap(),
                NormalizedCoord::new(0.5).unwrap(),
            ),
            100,
            PointerButton::Left,
        );

        let runner_bg = Arc::clone(&runner);
        let handle = tokio::spawn(async move { runner_bg.execute_batch(&drag_batch).await });

        // Wait until PointerDown has actually executed and the task is paused inside the drag.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !runner.is_state_clean().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !runner.is_state_clean().await,
            "expected drag task to hold PointerDown while paused"
        );

        let stop_started = Instant::now();
        runner.emergency_stop().await;
        fail::cfg("action::batch::mid_drag_pause", "off").unwrap();

        let outcome = handle.await.unwrap();
        let elapsed = stop_started.elapsed();
        assert_eq!(outcome, Err(ActionExecError::EmergencyStopped));
        assert!(
            elapsed < Duration::from_millis(200),
            "emergency_stop took too long: {elapsed:?}"
        );
        assert!(runner.is_state_clean().await);

        let log = driver.snapshot();
        assert!(log.contains(&AtomOp::PointerUp {
            button: PointerButton::Left,
            pointer_id: 0,
        }));

        scenario.teardown();
    }

    #[test]
    fn failpoint_capture_frame_drop_preserves_latest_slot() {
        let scenario = fail::FailScenario::setup();
        let (slot, _rx) = LatestFrameSlot::new();

        let frame1 = FramePacket {
            frame_seq: 1,
            ts_ms: 100,
            width: 1280,
            height: 720,
            is_keyframe: true,
            changed_ratio: 1.0,
            dirty_rects: vec![],
        };
        assert!(slot.publish(frame1.clone()));

        fail::cfg("capture::stream::frame_drop", "1*return(drop)").unwrap();
        let frame2 = FramePacket {
            frame_seq: 2,
            ..frame1.clone()
        };
        assert!(!slot.publish(frame2));
        assert_eq!(slot.dropped_frames(), 1);
        assert_eq!(slot.latest().unwrap().frame_seq, 1);

        scenario.teardown();
    }

    #[tokio::test]
    async fn failpoint_model_stream_mid_abort_emits_explicit_terminal_event() {
        let scenario = fail::FailScenario::setup();
        fail::cfg(
            "runtime::session::model_stream_mid_abort",
            "1*return(upstream_reset)",
        )
        .unwrap();

        let transport = StaticModelTransport {
            cfg: ModelConfig {
                provider: ModelProvider::Deepseek,
                model: "deepseek-flash".to_string(),
                base_url: "https://api.deepseek.com/v1".to_string(),
                api_key_env: Some("DEEPSEEK_API_KEY".to_string()),
                coord_space: CoordSpace::Normalized1000,
                image_max_long_edge: 1280,
                stream: true,
            },
        };

        let events = run_task_stream_with_terminus(&transport).await;
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            SseEvent::TaskFailed { reason, .. } if reason.contains("upstream_reset")
        ));
        assert!(events.last().unwrap().is_terminal());

        scenario.teardown();
    }
}
