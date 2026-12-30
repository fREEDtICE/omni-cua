#[cfg(test)]
mod sdk_tests {
    //! Exercise managed SDK calls through the real model adapter and inspect the
    //! endpoint's own state. The device is entirely in memory.
    use crate::runtime::*;
    use crate::{DeviceNodeError, SessionBrain};
    use async_trait::async_trait;
    use axum::{
        Json, Router,
        response::sse::{Event, Sse},
        routing::post,
    };
    use omni_cua_capture::EncodedFrameImage;
    use omni_cua_model::OpenAiCompatibleTransport;
    use omni_cua_protocol::{AtomOp, AtomReceipt, FramePacket, ScanRequest, ScanResult};
    use std::{
        convert::Infallible,
        io::Cursor,
        sync::atomic::{AtomicUsize, Ordering},
    };

    mod amendment;
    mod catalog;
    mod trace_matrix;
    struct TestNode {
        identity: String,
        frames: watch::Sender<Option<FramePacket>>,
        value: Mutex<String>,
        writes: AtomicUsize,
        recalls: AtomicUsize,
        input: Mutex<Option<InputHandler>>,
        sharing: amendment::Sharing,
        read_only: bool,
        physical: bool,
        denied: std::sync::atomic::AtomicBool,
        takeover_on_drag: bool,
        physical_stops: AtomicUsize,
        animate_corner: bool,
        protected: bool,
        switched: std::sync::atomic::AtomicBool,
        received: Mutex<Vec<AtomOp>>,
        revoke_gate: tokio::sync::Notify,
        delayed_revoke: std::sync::atomic::AtomicBool,
        delayed_tree: std::sync::atomic::AtomicBool,
        tree_ready: tokio::sync::Notify,
    }

    impl TestNode {
        fn new(read_only: bool) -> Self {
            let frame = FramePacket {
                frame_seq: 8,
                ts_ms: 1,
                width: 2,
                height: 2,
                is_keyframe: true,
                changed_ratio: 1.0,
                dirty_rects: vec![],
            };
            Self {
                identity: id(),
                frames: watch::channel(Some(frame)).0,
                value: Mutex::new("16".into()),
                writes: AtomicUsize::new(0),
                recalls: AtomicUsize::new(0),
                input: Mutex::default(),
                sharing: Default::default(),
                read_only,
                physical: false,
                denied: Default::default(),
                takeover_on_drag: false,
                physical_stops: AtomicUsize::new(0),
                animate_corner: false,
                protected: false,
                switched: Default::default(),
                received: Default::default(),
                revoke_gate: Default::default(),
                delayed_revoke: Default::default(),
                delayed_tree: Default::default(),
                tree_ready: Default::default(),
            }
        }
    }

    #[async_trait]
    impl DeviceNode for TestNode {
        fn device_identity(&self) -> &str {
            &self.identity
        }
        fn business_object(&self, _: &[AtomOp]) -> Option<BusinessObject> {
            self.protected.then(|| BusinessObject {
                id: "message".into(),
                message_only: true,
            })
        }
        fn business_fact(&self, id: &str, _seq: u64) -> Option<EvidenceFact> {
            self.protected.then(|| EvidenceFact {
                operation_id: id.into(),
                object: "message".into(),
                conclusion: Outcome::Confirmed,
            })
        }
        fn physical_input_available(&self) -> bool {
            self.physical && !self.denied.load(Ordering::SeqCst)
        }
        async fn execute_managed(
            &self,
            generation: &str,
            id: &str,
            batch: Vec<AtomOp>,
        ) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
            assert!(self.physical);
            assert_ne!(generation, id);
            if self.takeover_on_drag {
                assert!(matches!(batch[1], AtomOp::PointerDown { .. }));
                lock(&self.received).extend(batch.into_iter().take(2));
                let notify = lock(&self.input).clone().unwrap();
                notify(Input::User { app: None });
                return std::future::pending().await;
            }
            let receipts = batch
                .iter()
                .enumerate()
                .map(|(index, a)| AtomReceipt {
                    index,
                    op: a.op_name().into(),
                    ok: true,
                    elapsed_ms: 1,
                    error_code: None,
                    error_message: None,
                    clipboard_text: None,
                })
                .collect();
            lock(&self.received).extend(batch);
            Ok(receipts)
        }
        async fn revoke_managed(&self, _: &str) -> Result<(), DeviceNodeError> {
            assert!(self.physical);
            self.recalls.fetch_add(1, Ordering::SeqCst);
            self.physical_stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn semantics(&self) -> Option<&dyn SemanticDevice> {
            self.sharing.available().then_some(self)
        }
        fn subscribe_input(&self, h: InputHandler) -> bool {
            *lock(&self.input) = Some(h);
            true
        }
        async fn subscribe_frames(
            &self,
            _: StreamConfig,
        ) -> Result<FrameReceiver, DeviceNodeError> {
            Ok(self.frames.subscribe())
        }
        async fn latest_frame_image(&self, seq: u64) -> Option<EncodedFrameImage> {
            let mut bytes = Cursor::new(Vec::new());
            let mut frame = image::RgbImage::new(2, 2);
            if self.animate_corner {
                frame.put_pixel(1, 1, image::Rgb([seq as u8, 0, 0]));
            }
            frame.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
            Some(EncodedFrameImage {
                mime_type: "image/png",
                bytes: bytes.into_inner().into(),
            })
        }
        async fn scan(&self, _: ScanRequest) -> Result<ScanResult, DeviceNodeError> {
            let switched = self.switched.load(Ordering::SeqCst);
            let window = if switched { "other" } else { "window1" };
            let wide = switched || self.sharing.resized.load(Ordering::SeqCst);
            let width = if wide { 4 } else { 2 };
            Ok(serde_json::from_value(json!({"profile":{"os":"macos","display":{"origin":[0,0],"logical_size":[width,2],"physical_size":[width,2],"scale_factor":1.0,"rotation":0},
            "foreground":{"app_id":"editor","title":window}}})).unwrap())
        }
        async fn execute_atoms(&self, _: Vec<AtomOp>) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
            panic!("physical input not authorized")
        }
        async fn emergency_stop(&self) -> Result<(), DeviceNodeError> {
            panic!("AX scope must not stop unrelated applications")
        }
    }

    #[async_trait]
    impl SemanticDevice for TestNode {
        fn isolated_app(&self) -> Option<String> {
            Some("editor".into())
        }
        fn can_share_with_model(&self, m: &str) -> bool {
            m == "text" || (m == "planner" && self.sharing.planner_allowed())
        }
        fn can_write(&self) -> bool {
            !self.denied.load(Ordering::SeqCst)
        }
        async fn read(&self, _: Region) -> Result<Tree, DeviceNodeError> {
            if self.delayed_tree.swap(false, Ordering::SeqCst) {
                self.tree_ready.notified().await;
            }
            let font = Node {
                node_ref: "n1".into(),
                role: self.sharing.role.unwrap_or("textbox").into(),
                name: "字号".into(),
                value: Some(lock(&self.value).clone()),
                path: vec!["文档".into(), "样式".into()],
                bounds: [0, 0, 2, 2],
                enabled: true,
                writable: !self.read_only,
                sensitive: false,
            };
            let secret = Node {
                node_ref: "n2".into(),
                value: Some("not-for-model".into()),
                sensitive: true,
                ..font.clone()
            };
            Ok(Tree {
                application: "editor".into(),
                window: "window1".into(),
                version: 1 + self.writes.load(Ordering::SeqCst) as u64,
                sampled_ms: storage::now(),
                truncated: false,
                nodes: vec![font, secret],
            })
        }
        async fn set_value(&self, cmd: SetValue<'_>) -> Result<(), DeviceNodeError> {
            assert!(!self.read_only);
            assert_eq!(cmd.node_ref, "n1");
            assert_eq!(cmd.application, "editor");
            assert_eq!(cmd.window, "window1");
            assert_eq!(cmd.version, 1);
            assert_ne!(cmd.generation, cmd.operation_id);
            self.writes.fetch_add(1, Ordering::SeqCst);
            *lock(&self.value) = cmd.value.into();
            Ok(())
        }
        async fn revoke(&self, scope: &Scope, _: &str) -> Result<(), DeviceNodeError> {
            if self.takeover_on_drag {
                assert_eq!(*scope, Scope::Device);
            } else {
                assert_eq!(*scope, Scope::App("editor".into()));
            }
            self.recalls.fetch_add(1, Ordering::SeqCst);
            if self.delayed_revoke.load(Ordering::SeqCst) {
                self.revoke_gate.notified().await;
            }
            Ok(())
        }
    }

    type Exchange = (Value, tokio::sync::oneshot::Sender<String>);
    struct Fixture {
        node: Arc<TestNode>,
        brain: Arc<SessionBrain>,
        requests: mpsc::Receiver<Exchange>,
        _dir: tempfile::TempDir,
        server: tokio::task::JoinHandle<()>,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort()
        }
    }
    impl Fixture {
        async fn new(read_only: bool) -> Self {
            Self::with_node(TestNode::new(read_only)).await
        }
        async fn with_node(node: TestNode) -> Self {
            let node = Arc::new(node);
            let (tx, requests) = mpsc::channel::<Exchange>(8);
            let router = Router::new().route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let tx = tx.clone();
                    async move {
                        let (reply, rx) = tokio::sync::oneshot::channel();
                        tx.send((body, reply)).await.unwrap();
                        let text = rx.await.unwrap_or_default();
                        let chunk =
                            json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]});
                        Sse::new(tokio_stream::iter([
                            Ok::<_, Infallible>(Event::default().data(chunk.to_string())),
                            Ok(Event::default().data("[DONE]")),
                        ]))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/v1", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("models.toml");
            let mut config = String::from("[roles]\nplanner='p'\nax='a'\nvision='p'\nhybrid='p'\n");
            for (key, name, caps) in [
                ("p", "planner", "'text','image','json','vision','ax'"),
                ("a", "text", "'text','ax'"),
            ] {
                config += &format!(
                    "[models.{key}]\nmodel='{name}'\nprovider='openai_compatible'\nbase_url='{url}'\ncoord_space='normalized_1'\nimage_max_long_edge=640\nstream=true\ncapabilities=[{caps}]\n"
                )
            }
            std::fs::write(&path, config).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }

            let transport=OpenAiCompatibleTransport::new(serde_json::from_value(json!({"model":"test","base_url":url,"provider":"openai_compatible","coord_space":"normalized1","stream":true,"image_max_long_edge":640})).unwrap()).unwrap();
            let brain = Arc::new(
                SessionBrain::new("sdk", DeployMode::Local, node.clone(), Arc::new(transport))
                    .with_role_models(&path)
                    .unwrap(),
            );
            Self {
                node,
                brain,
                requests,
                _dir: dir,
                server,
            }
        }
        async fn cancel(
            &self,
            rx: mpsc::Receiver<SseEvent>,
            tx: tokio::sync::oneshot::Sender<String>,
        ) {
            self.brain.stop().await.unwrap();
            drop(tx);
            assert!(matches!(
                events(rx).await.last(),
                Some(SseEvent::TaskCancelled { .. })
            ));
        }
        fn start(&self) -> mpsc::Receiver<SseEvent> {
            let (tx, rx) = mpsc::channel(16);
            let goal = if self.node.physical {
                "在当前网页的名称输入框里填入“测试”，再将进度滑块从20%调到80%。确认文字和滑块值后结束。"
            } else {
                "编辑器字号"
            };
            let req = serde_json::from_value(json!({"goal":goal,"timeout_ms":5000})).unwrap();
            self.brain.try_spawn_task(req, tx).unwrap();
            rx
        }
        async fn delegate(&mut self, role: &str) -> Exchange {
            let (plan, tx) = self.next("planner").await;
            let agents = plan["agents"].as_array().unwrap();
            assert!(agents.contains(&json!(role)));
            tx.send(json!({"progress":"操作","criteria":[{"id":1,"description":"检查结果"}],"tool":"dispatch_agent",
                "arguments":{"agent":role,"objective":"尝试","success_criteria":["成功"],"constraints":[]}}).to_string()).unwrap();
            self.next("planner").await
        }
        async fn next(&mut self, role: &str) -> Exchange {
            let (body, reply) = timeout(TIMEOUT, self.requests.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(body["model"], role);
            let raw = body.to_string();
            assert!(!raw.contains("not-for-model"));
            if role == "text" {
                assert!(
                    !raw.contains("image_url")
                        && !raw.contains("frame_")
                        && !raw.contains("vision.type")
                );
            }
            (
                serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap(),
                reply,
            )
        }
    }
    async fn executed(rx: &mut mpsc::Receiver<SseEvent>) -> u32 {
        loop {
            let event = timeout(TIMEOUT, rx.recv()).await.unwrap().unwrap();
            assert!(!event.is_terminal());
            if let SseEvent::ActionExecuted { step, .. } = event {
                return step;
            }
        }
    }
    async fn events(mut rx: mpsc::Receiver<SseEvent>) -> Vec<SseEvent> {
        timeout(TIMEOUT, async {
            let mut all = vec![];
            while let Some(ev) = rx.recv().await {
                all.push(ev)
            }
            assert_eq!(all.iter().filter(|e| e.is_terminal()).count(), 1);
            all
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn read_font_with_two_planner_requests_and_no_grant() {
        let mut f = Fixture::new(false).await;
        let stream = f.start();
        let (initial, tx) = f.next("planner").await;
        assert_eq!(initial["agents"], json!(["ax"]));
        assert!(initial["accessibility"]["roles"].is_array());
        assert!(!initial.to_string().contains("n1"));
        tx.send(json!({"progress":"读取字号","criteria":[{"id":1,"description":"字号"}],"tool":"inspect","arguments":{"queries":[{"type":"accessibility","scope":"active_window","role":"textbox","name":"字号"}]}}).to_string()).unwrap();
        let (result, tx) = f.next("planner").await;
        let data = &result["tool_result"][0];
        assert_eq!(data["tree"]["nodes"][0]["value"], "16");
        assert_eq!(data["tree"]["nodes"].as_array().unwrap().len(), 1);
        let refs = json!([data["evidence_ref"]]);
        tx.send(json!({"progress":"已读取","criteria_updates":[{"id":1,"status":"verified","evidence_refs":refs}],"tool":"report_task_result","arguments":{"status":"completed","summary":"字号 16","evidence_refs":refs}}).to_string()).unwrap();
        let all = events(stream).await;
        assert!(
            matches!(all.last(),Some(SseEvent::TaskCompleted{summary:Some(s),..}) if s=="字号 16")
        );
        let admin = f.brain.administration().unwrap();
        assert!(admin.operations().unwrap().is_empty());
        assert_eq!(admin.results()[0]["summary"], "字号 16");
        assert_eq!(admin.terminal().as_ref(), all.last());
        assert_eq!(f.node.recalls.load(Ordering::SeqCst), 0);
        assert_eq!(f.node.writes.load(Ordering::SeqCst), 0);
        assert!(f.requests.try_recv().is_err());
        admin.preferences(true, Preference::Manual).unwrap();
        admin.hand_back();
        assert!(admin.recoveries().unwrap().as_array().unwrap().is_empty());
        assert!(admin.discard("nonexistent", 1, false).is_err());
    }

    #[tokio::test]
    async fn ax_only_sees_controls_and_runtime_checks_writability_and_releases_once() {
        for read_only in [true, false] {
            let mut f = Fixture::new(read_only).await;
            let stream = f.start();
            let (_, tx) = f.next("planner").await;
            tx.send(json!({"progress":"修改字号","criteria":[{"id":1,"description":"字号18"}],"tool":"dispatch_agent",
            "arguments":{"agent":"ax","objective":"字号18","success_criteria":["18"],"constraints":[]}}).to_string()).unwrap();
            let (actor, tx) = f.next("text").await;
            assert_eq!(actor["tree"]["nodes"][0]["writable"], !read_only);
            tx.send(
            "{\"op\":\"ax.set_value\",\"node_ref\":\"n1\",\"value\":\"18\"}\n{\"op\":\"look\"}\n"
                .into(),
        )
        .unwrap();
            if !read_only {
                let (after, tx) = f.next("text").await;
                assert_eq!(after["tree"]["nodes"][0]["value"], "18");
                tx.send(
                    "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"已设置\"}\n".into(),
                )
                .unwrap();
            }
            let (result, tx) = f.next("planner").await;
            assert_eq!(f.node.recalls.load(Ordering::SeqCst), 1);
            assert_eq!(
                f.node.writes.load(Ordering::SeqCst),
                usize::from(!read_only)
            );
            assert_eq!(
                result["tool_result"]["status"],
                if read_only { "blocked" } else { "completed" }
            );
            assert_eq!(*lock(&f.node.value), if read_only { "16" } else { "18" });
            let reference = &result["evidence"][0]["evidence_ref"];
            let status = if read_only { "blocked" } else { "completed" };
            let update = if read_only { "unmet" } else { "verified" };
            tx.send(json!({"progress":"已检查","criteria_updates":[{"id":1,"status":update,"evidence_refs":[reference]}],"tool":"report_task_result",
            "arguments":{"status":status,"summary":"核实字号","reason":"权限限制","evidence_refs":[reference]}}).to_string()).unwrap();
            let all = events(stream).await;
            assert!(!all.iter().any(|e| matches!(
                e,
                SseEvent::ActionPlanned { .. } | SseEvent::ActionExecuted { .. }
            )));
            let operations = f.brain.administration().unwrap().operations().unwrap();
            assert_eq!(operations.len(), usize::from(!read_only));
            assert!(
                operations
                    .iter()
                    .all(|o| o.semantic && o.executed == 1 && o.state == Outcome::Confirmed)
            );
            assert_eq!(
                result["tool_result"]["execution"].as_array().unwrap().len(),
                usize::from(!read_only)
            );
            assert_eq!(
                matches!(all.last(), Some(SseEvent::TaskCompleted { .. })),
                !read_only
            );
        }
    }
    #[tokio::test]
    async fn isolated_16_local_slider() {
        let mut f = Fixture::with_node(TestNode::for_role("vision")).await;
        let mut rx = f.start();
        let (_, tx) = f.next("planner").await;
        tx.send(json!({"progress":"拖动滑块","criteria":[{"id":1,"description":"名称测试，进度80%"}],"tool":"dispatch_agent",
        "arguments":{"agent":"vision","objective":"名称测试，进度80%","success_criteria":["一次平滑拖动"],"constraints":[]}}).to_string()).unwrap();
        let (_, tx) = f.next("planner").await;
        tx.send(concat!("{\"op\":\"vision.type\",\"text\":\"测试\"}\n",
            "{\"op\":\"vision.drag\",\"from\":[0.2,0.5],\"to\":[0.8,0.5],\"duration_ms\":500}\n",
            "{\"op\":\"look\"}\n").into()).unwrap();
        for step in 1..=2 {
            assert_eq!(executed(&mut rx).await, step);
        }
        f.node.advance_frame();
        let (a, tx) = f.next("planner").await;
        assert_eq!(a["observation"]["frame_seq"], 9);
        tx.send("{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"80%\"}\n".into())
            .unwrap();
        let (plan, tx) = f.next("planner").await;
        let refs = json!([plan["observation"]["evidence_ref"]]);
        tx.send(json!({"progress":"已核实","criteria_updates":[{"id":1,"status":"verified","evidence_refs":refs}],"tool":"report_task_result",
        "arguments":{"status":"completed","summary":"测试，80%","evidence_refs":refs}}).to_string()).unwrap();
        assert!(matches!(
            events(rx).await.last(),
            Some(SseEvent::TaskCompleted { .. })
        ));
        let ops = json!(*lock(&f.node.received));
        let ops = ops.as_array().unwrap();
        assert_eq!(ops.len(), 104);
        assert_eq!(ops[0]["text"], "测试");
        assert_eq!(ops[2]["op"], "pointer_down");
        assert_eq!(ops[103]["op"], "pointer_up");
        for n in 0..=50 {
            let p = &ops[2 * n + 1];
            assert_eq!(p["op"], "pointer_move");
            assert!((p["x"].as_f64().unwrap() - (0.2 + 0.012 * n as f64)).abs() < 1e-5);
        }
    }

    #[tokio::test]
    async fn late_summary_does_not_trigger_planning_and_takeover_joins_the_same_stop() {
        let mut f = Fixture::new(false).await;
        f.node.delayed_tree.store(true, Ordering::SeqCst);
        f.node.delayed_revoke.store(true, Ordering::SeqCst);
        let rx = f.start();
        let (first, tx) = f.next("planner").await;
        assert_eq!(first["accessibility"], "pending");
        f.node.tree_ready.notify_one();
        assert!(
            timeout(Duration::from_millis(60), f.requests.recv())
                .await
                .is_err()
        );
        tx.send(json!({"progress":"检查","criteria":[{"id":1,"description":"字号"}],"tool":"inspect","arguments":{"queries":[{"type":"screenshot"}]}}).to_string()).unwrap();
        let (after, tx) = f.next("planner").await;
        assert!(after["accessibility"]["roles"].is_array());
        tx.send(json!({"progress":"修改","tool":"dispatch_agent",
            "arguments":{"agent":"ax","objective":"字号18","success_criteria":["18"],"constraints":[]}}).to_string()).unwrap();
        let (_, tx) = f.next("text").await;
        tx.send("{\"op\":\"report\",\"status\":\"blocked\",\"summary\":\"字号不可写\",\"reason\":\"不可写\"}\n".into())
            .unwrap();
        timeout(TIMEOUT, async {
            while f.node.recalls.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let notify = lock(&f.node.input).clone().unwrap();
        notify(Input::User {
            app: Some("editor".into()),
        });
        tokio::task::yield_now().await;
        f.node.revoke_gate.notify_one();
        assert!(matches!(
            events(rx).await.last(),
            Some(SseEvent::TaskCancelled { .. })
        ));
        assert_eq!(f.node.recalls.load(Ordering::SeqCst), 1);
        assert_eq!(f.node.writes.load(Ordering::SeqCst), 0);
        assert!(f.requests.try_recv().is_err());
        f.brain.administration().unwrap().hand_back();
    }

    #[tokio::test]
    async fn closing_idle_ax_session_does_not_emergency_stop_other_apps() {
        let f = Fixture::new(false).await;
        f.brain.shutdown().await;
        assert_eq!(f.node.recalls.load(Ordering::SeqCst), 0);
    }
    #[tokio::test]
    async fn slow_consumer_still_receives_one_terminal() {
        let f = Fixture::new(false).await;
        let (tx, rx) = mpsc::channel(1);
        let req = serde_json::from_value(json!({"goal":"read"})).unwrap();
        f.brain.try_spawn_task(req, tx).unwrap();
        tokio::time::sleep(Duration::from_millis(6400)).await;
        let all = events(rx).await;
        assert!(matches!(all.last(), Some(SseEvent::TaskFailed { .. })));
    }
    #[tokio::test]
    async fn profile_prefix_is_sealed_across_display_changes() {
        let mut f = Fixture::new(false).await;
        let mut prev = Value::Null;
        for _ in 0..2 {
            let rx = f.start();
            let (body, tx) = f.requests.recv().await.unwrap();
            let prefix = &body["messages"][0];
            if prev != Value::Null {
                assert_eq!(prev, *prefix);
            }
            prev = prefix.clone();
            f.brain.stop().await.unwrap();
            drop(tx);
            events(rx).await;
            f.node.switched.store(true, Ordering::SeqCst);
        }
    }
    #[tokio::test]
    async fn old_window_ax_evidence_cannot_be_used_after_focus_change() {
        let mut f = Fixture::new(false).await;
        let rx = f.start();
        let (_, tx) = f.next("planner").await;
        tx.send(json!({"progress":"查询","criteria":[{"id":1,"description":"字号"}],"tool":"inspect","arguments":{"queries":[{"type":"accessibility","scope":"active_window"}]}}).to_string()).unwrap();
        let (ctx, tx) = f.next("planner").await;
        let old = &ctx["tool_result"][0]["evidence_ref"];
        f.node.switched.store(true, Ordering::SeqCst);
        f.node.advance_frame();
        tx.send(json!({"progress":"继续","tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]}}).to_string()).unwrap();
        let (ctx, tx) = f.next("planner").await;
        assert!(!ctx["valid_refs"].as_array().unwrap().contains(old));
        f.cancel(rx, tx).await;
    }
    #[tokio::test]
    async fn protected_action_without_preconditions_is_rejected() {
        let mut n = TestNode::for_role("vision");
        n.protected = true;
        let mut f = Fixture::with_node(n).await;
        let rx = f.start();
        let (_, tx) = f.delegate("vision").await;
        tx.send("{\"op\":\"vision.click\",\"x\":0.1,\"y\":0.2}\n{\"op\":\"look\"}\n".into())
            .unwrap();
        let (ctx, tx) = f.next("planner").await;
        assert!(lock(&f.node.received).is_empty());
        assert!(
            ctx["tool_result"]["reason"]
                .as_str()
                .unwrap()
                .contains("evidence")
        );
        f.cancel(rx, tx).await;
    }
    #[tokio::test]
    async fn quiet_pixels_across_frames_warn_exactly_on_third_post_action_turn() {
        for (x, animated) in [(0.1, false), (0.10000000001, false), (0.1, true)] {
            let mut n = TestNode::for_role("vision");
            n.animate_corner = animated;
            let mut f = Fixture::with_node(n).await;
            let mut rx = f.start();
            let (_, mut tx) = f.delegate("vision").await;
            for i in 1..=3 {
                tx.send(
                    "{\"op\":\"vision.click\",\"x\":0.1,\"y\":0.2}\n{\"op\":\"look\"}\n".into(),
                )
                .unwrap();
                assert_eq!(executed(&mut rx).await, i);
                f.node.advance_frame();
                let (ctx, next) = f.next("planner").await;
                assert_eq!(ctx["observation"]["frame_seq"], 8 + i);
                assert_eq!(ctx["stagnation_warning"].is_string(), i == 3);
                tx = next;
            }
            tx.send(format!(
                "{}\n{}\n",
                json!({"op":"vision.click","x":x,"y":0.2}),
                json!({"op":"look"})
            ))
            .unwrap();
            let (review, tx) = f.next("planner").await;
            assert!(!review["stagnation_warning"].is_string());
            assert_eq!(
                review["tool_result"]["execution"].as_array().unwrap().len(),
                3
            );
            assert_eq!(lock(&f.node.received).len(), 12);
            f.cancel(rx, tx).await;
        }
    }
    #[tokio::test]
    async fn changing_window_without_new_frame_withdraws_old_pixels() {
        for queued in [false, true] {
            let mut f = Fixture::new(false).await;
            let rx = f.start();
            let (first, tx) = f.next("planner").await;
            if queued {
                f.node.advance_frame();
            }
            f.node.switched.store(true, Ordering::SeqCst);
            tx.send(json!({"progress":"查询","criteria":[{"id":1,"description":"字号"}],"tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]}}).to_string()).unwrap();
            let (ctx, tx) = f.next("planner").await;
            assert!(
                !ctx["valid_refs"]
                    .as_array()
                    .unwrap()
                    .contains(&first["observation"]["evidence_ref"])
            );
            assert_eq!(ctx["observation"]["stale"], true);
            assert!(ctx["observation"]["evidence_ref"].is_null());
            f.cancel(rx, tx).await;
        }
    }
    #[tokio::test]
    async fn standalone_look_takes_new_sample_without_an_action() {
        let mut f = Fixture::with_node(TestNode::for_role("vision")).await;
        let rx = f.start();
        let (_, tx) = f.delegate("vision").await;
        tx.send("{\"op\":\"look\"}\n".into()).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        f.node.advance_frame();
        let (ctx, tx) = f.next("planner").await;
        assert_eq!(ctx["observation"]["frame_seq"], 9);
        assert_eq!(ctx["assignment"]["agent"], "vision");
        assert!(lock(&f.node.received).is_empty());
        f.cancel(rx, tx).await;
    }

    #[tokio::test]
    async fn unchanged_pixels_during_final_review_need_no_additional_inference() {
        let mut f = Fixture::new(false).await;
        let rx = f.start();
        let (first, tx) = f.next("planner").await;
        let refs = json!([first["observation"]["evidence_ref"]]);
        f.node.advance_frame();
        tx.send(json!({"progress":"已检查","criteria":[{"description":"字号","id":1,"status":"verified","evidence_refs":refs}],"tool":"report_task_result",
        "arguments":{"status":"completed","summary":"16","evidence_refs":refs}}).to_string()).unwrap();
        assert!(matches!(
            events(rx).await.last(),
            Some(SseEvent::TaskCompleted { .. })
        ));
        assert!(f.requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_new_ax_version_retires_old_evidence_for_the_same_window() {
        let mut f = Fixture::new(false).await;
        let rx = f.start();
        let (_, tx) = f.next("planner").await;
        let mut inspect = json!({"progress":"读取","criteria":[{"id":1,"description":"当前字号"}],"tool":"inspect","arguments":{"queries":[{"type":"accessibility","scope":"active_window"}]}});
        tx.send(inspect.to_string()).unwrap();
        let (first, tx) = f.next("planner").await;
        let old = &first["tool_result"][0]["evidence_ref"];
        assert_eq!(first["tool_result"][0]["tree"]["nodes"][0]["value"], "16");
        *lock(&f.node.value) = "18".into();
        f.node.writes.fetch_add(1, Ordering::SeqCst);
        inspect.as_object_mut().unwrap().remove("criteria");
        tx.send(inspect.to_string()).unwrap();
        let (second, tx) = f.next("planner").await;
        assert_eq!(second["tool_result"][0]["tree"]["nodes"][0]["value"], "18");
        assert!(!second["valid_refs"].as_array().unwrap().contains(old));
        tx.send(json!({"progress":"核实","criteria_updates":[{"id":1,"status":"verified","evidence_refs":[old]}],"tool":"report_task_result","arguments":{"status":"completed","summary":"16","evidence_refs":[old]}}).to_string()).unwrap();
        let (next, tx) = f.next("planner").await;
        assert_eq!(next["tool_result"]["correction"], 1);
        f.cancel(rx, tx).await;
    }

    #[tokio::test]
    async fn active_queries_never_authorize_another_window_even_on_the_first_turn() {
        let mut f = Fixture::new(false).await;
        f.node.switched.store(true, Ordering::SeqCst);
        let rx = f.start();
        let (first, tx) = f.next("planner").await;
        assert_eq!(first["foreground_window"][1], "other");
        assert!(first["accessibility"]["roles"].is_null());
        tx.send(json!({"progress":"查询","criteria":[{"id":1,"description":"字号"}],"tool":"inspect","arguments":{"queries":[{"type":"accessibility","scope":"active_window"},{"type":"accessibility","scope":"focused_element"}]}}).to_string()).unwrap();
        let (ctx, tx) = f.next("planner").await;
        for read in ctx["tool_result"].as_array().unwrap() {
            assert!(read["error"].is_string() && read["tree"].is_null());
        }
        assert!(
            ctx["valid_refs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| !r.as_str().unwrap().starts_with("ax_"))
        );
        f.cancel(rx, tx).await;
    }
    #[tokio::test]
    async fn hybrid_takeover_during_drag_revokes_both_channels_and_cancels_once() {
        let mut f = Fixture::with_node(TestNode::for_role("hybrid")).await;
        let rx = f.start();
        let (agent, tx) = f.delegate("hybrid").await;
        assert_eq!(agent["tree"]["window"], "window1");
        assert_eq!(agent["observation"]["frame_seq"], 8);
        tx.send("{\"op\":\"vision.drag\",\"from\":[0.2,0.5],\"to\":[0.8,0.5],\"duration_ms\":500}\n{\"op\":\"look\"}\n".into()).unwrap();
        let all = events(rx).await;
        assert!(matches!(all.last(), Some(SseEvent::TaskCancelled { .. })));
        assert!(
            !all.iter()
                .any(|e| matches!(e, SseEvent::ActionExecuted { .. }))
        );
        assert_eq!(f.node.recalls.load(Ordering::SeqCst), 2);
        assert_eq!(f.node.physical_stops.load(Ordering::SeqCst), 1);
        assert_eq!(lock(&f.node.received).len(), 2);
        assert_eq!(
            f.brain.administration().unwrap().operations().unwrap()[0].state,
            Outcome::Unknown
        );
    }
}
