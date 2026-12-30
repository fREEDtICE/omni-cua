use super::{AtomicUsize, Ordering};
use std::sync::atomic::AtomicBool;

#[derive(Default)]
pub(super) struct Sharing {
    withdrawn: AtomicBool,
    hidden: AtomicBool,
    pub(super) resized: AtomicBool,
    pub(super) role: Option<&'static str>,
    revoke_at: AtomicUsize,
    checks: AtomicUsize,
}

impl Sharing {
    pub(super) fn available(&self) -> bool {
        !self.hidden.load(Ordering::Acquire)
    }

    pub(super) fn planner_allowed(&self) -> bool {
        let limit = self.revoke_at.load(Ordering::Acquire);
        if limit != 0 && self.checks.fetch_add(1, Ordering::AcqRel) + 1 >= limit {
            self.withdrawn.store(true, Ordering::Release);
        }
        !self.withdrawn.load(Ordering::Acquire)
    }
}

#[cfg(test)]
impl super::TestNode {
    pub(super) fn advance_frame(&self) {
        self.frames
            .send_modify(|p| p.as_mut().unwrap().frame_seq += 1);
    }
    pub(super) fn for_role(role: &str) -> Self {
        let mut node = Self::new(false);
        node.physical = role != "ax";
        node.takeover_on_drag = role == "hybrid";
        node
    }
}

#[cfg(test)]
mod cases {
    use super::super::*;
    #[tokio::test]
    async fn ax_summaries_follow_receiver_permission_across_amendments() {
        const PRIVATE: &str = "only-executor-16";
        for (initially_allowed, remove_interface, agent) in [
            (false, false, json!({"ax":null})),
            (false, false, json!("ax")),
            (true, false, json!("ax")),
            (true, true, json!("ax")),
        ] {
            let mut f = Fixture::new(false).await;
            f.node
                .sharing
                .withdrawn
                .store(!initially_allowed, Ordering::Release);
            let stream = f.start();
            let (_, planner) = f.next("planner").await;
            planner.send(json!({"progress":"查看字号","criteria":[{"id":1,"description":"字号"}],
            "tool":"dispatch_agent","arguments":{"agent":agent,"objective":"查看字号","success_criteria":["字号"],"constraints":[]}}).to_string()).unwrap();
            let (actor, reply) = f.next("text").await;
            assert_eq!(actor["tree"]["nodes"][0]["value"], "16");
            reply
                .send(format!(
                    "{}\n",
                    json!({"op":"report","status":"completed","summary":PRIVATE})
                ))
                .unwrap();
            let (first, _hold) = f.next("planner").await;
            assert_eq!(first.to_string().contains(PRIVATE), initially_allowed);
            if remove_interface {
                f.node.sharing.hidden.store(true, Ordering::Release);
            } else {
                f.node.sharing.withdrawn.store(true, Ordering::Release);
            }
            let mut holds = Vec::new();
            for revision in 2..=3 {
                let req = serde_json::from_value(
                    json!({"mode":"steer_amend","instruction":format!("另查 {revision}")}),
                )
                .unwrap();
                assert!(f.brain.steer(req).unwrap().accepted);
                let (next, hold) = f.next("planner").await;
                holds.push(hold);
                assert_eq!(next["task"]["revision"], revision);
                assert_eq!(next["tool_result"]["interrupted"], true);
                assert!(next["task"]["checklist"]["items"]["1"].is_object());
                assert!(!next.to_string().contains(PRIVATE));
            }
            f.brain.stop().await.unwrap();
            let all = events(stream).await;
            assert!(matches!(all.last(), Some(SseEvent::TaskCancelled { .. })));
            assert_eq!(f.node.writes.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn amended_progress_survives_window_change_without_authorizing_old_refs() {
        let mut f = Fixture::new(false).await;
        let rx = f.start();
        let (_, tx) = f.next("planner").await;
        tx.send(json!({"progress":"已核对窗口","criteria":[{"id":1,"description":"字号"}],"tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]}}).to_string()).unwrap();
        let (first, _hold) = f.next("planner").await;
        let old = first["tool_result"][0]["evidence_ref"].clone();
        assert!(old.is_string());
        f.node.switched.store(true, Ordering::SeqCst);
        f.node.advance_frame();
        let req =
            serde_json::from_value(json!({"mode":"steer_amend","instruction":"在新窗口核对"}))
                .unwrap();
        assert!(f.brain.steer(req).unwrap().accepted);
        let (ctx, tx) = f.next("planner").await;
        assert_eq!(ctx["tool_result"]["interrupted"], true);
        assert!(ctx["records"].to_string().contains("已核对窗口"));
        assert!(!ctx["valid_refs"].as_array().unwrap().contains(&old));
        f.cancel(rx, tx).await;
    }

    #[tokio::test]
    async fn revoked_inspection_drops_trees_but_keeps_shareable_results() {
        let object =
            json!({"type":"accessibility","scope":"active_window","role":"textbox","name":"字号"});
        for (ax, check) in [
            (
                json!(["accessibility", "active_window", "textbox", "字号"]),
                1,
            ),
            (object.clone(), 1),
            (object, 3),
        ] {
            let mut f = Fixture::new(false).await;
            let stream = f.start();
            let (_, tx) = f.next("planner").await;
            tx.send(json!({"progress":"查字号","criteria":[{"id":1,"description":"字号"}],"tool":"inspect","arguments":{"queries":[ax,{"type":"foreground_window"}]}}).to_string()).unwrap();
            let (before, _hold) = f.next("planner").await;
            assert_eq!(
                before["tool_result"][0]["tree"]["nodes"][0]["node_ref"],
                "n1"
            );
            f.node.sharing.revoke_at.store(check, Ordering::Release);
            let req =
                serde_json::from_value(json!({"mode":"steer_amend","instruction":"核对窗口"}))
                    .unwrap();
            assert!(f.brain.steer(req).unwrap().accepted);
            let (ctx, tx) = f.next("planner").await;
            assert!(!ctx.to_string().contains("n1"));
            assert_eq!(ctx["tool_result"]["interrupted"], true);
            assert_eq!(
                ctx["tool_result"]["previous"][0]["source"],
                "foreground_window"
            );
            assert!(ctx["records"].to_string().contains("foreground_window"));
            assert!(!ctx["records"].to_string().contains("accessibility"));
            f.cancel(stream, tx).await;
        }
    }

    #[tokio::test]
    async fn revoked_final_review_cannot_commit_even_with_identical_pixels() {
        for animate in [true, false] {
            let mut node = TestNode::new(false);
            node.animate_corner = animate;
            let mut f = Fixture::with_node(node).await;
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

            f.node.advance_frame();
            f.node.sharing.revoke_at.store(2, Ordering::Release);
            tx.send(json!({"progress":"已读取","criteria_updates":[{"id":1,"status":"verified","evidence_refs":refs}],"tool":"report_task_result","arguments":{"status":"completed","summary":"字号 16","evidence_refs":refs}}).to_string()).unwrap();

            let (review, tx) = f.next("planner").await;
            assert!(!review["valid_refs"].as_array().unwrap().contains(&refs[0]));
            assert!(!review["records"].to_string().contains("accessibility"));
            assert_eq!(review["observation"]["frame_seq"], 9);
            assert!(
                f.brain
                    .administration()
                    .unwrap()
                    .results()
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            f.cancel(stream, tx).await;
        }
    }

    #[tokio::test]
    async fn consecutive_steers_are_traced_in_acceptance_order() {
        const CHILD: &str = "OMNI_AMEND_TRACE_TEST";
        if let Some(file) = std::env::var_os(CHILD) {
            let mut f = Fixture::new(false).await;
            let stream = f.start();
            let (_, _held) = f.next("planner").await;
            for mode in ["preempt_reset", "steer_amend", "steer_amend"] {
                let req =
                    serde_json::from_value(json!({"mode":mode,"instruction":"private-steer"}))
                        .unwrap();
                assert!(f.brain.steer(req).unwrap().accepted);
            }
            let (ctx, tx) = f.next("planner").await;
            assert_eq!(ctx["task"]["revision"], 3);
            f.cancel(stream, tx).await;
            let perf = timeout(Duration::from_secs(2), async {
                loop {
                    let perf = std::fs::read_to_string(&file).unwrap_or_default();
                    if perf.contains("run_stopped") || perf.matches("steer_applied").count() >= 3 {
                        break perf;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let modes: Vec<_> = perf
                .lines()
                .filter(|l| l.contains("steer_applied"))
                .map(|l| {
                    if l.contains("steer_amend") {
                        "amend"
                    } else if l.contains("preempt_reset") {
                        "reset"
                    } else {
                        "missing"
                    }
                })
                .collect();
            assert_eq!(modes, ["reset", "amend", "amend"]);
            assert!(!perf.contains("private-steer"));
        } else {
            let root = tempfile::tempdir().unwrap();
            let file = root.path().join("test.perf");
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("consecutive_steers_are_traced_in_acceptance_order")
                .arg("--nocapture")
                .env(CHILD, &file)
                .env("OMNI_CUA_TRACE_FILE", &file)
                .env_remove("OMNI_CUA_TRACE_DIR")
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "{}",
                String::from_utf8_lossy(&child.stderr)
            );
        }
    }

    #[tokio::test]
    async fn matching_keyframe_keeps_the_submitted_business_fact() {
        let mut node = TestNode::for_role("vision");
        node.protected = true;
        let mut f = Fixture::with_node(node).await;
        let mut stream = f.start();
        let (plan, tx) = f.next("planner").await;
        let refs = json!([plan["observation"]["evidence_ref"]]);
        tx.send(json!({"progress":"已核实前提","criteria":[{"id":1,"description":"前提","status":"verified","evidence_refs":refs}],"tool":"dispatch_agent",
            "arguments":{"agent":"vision","objective":"确认提交","success_criteria":["已提交"],"constraints":[],"irreversible":true,"evidence_refs":refs}}).to_string()).unwrap();
        let (_, agent) = f.next("planner").await;
        agent
            .send("{\"op\":\"vision.click\",\"x\":0.1,\"y\":0.2}\n{\"op\":\"look\"}\n".into())
            .unwrap();
        assert_eq!(executed(&mut stream).await, 1);
        let req =
            serde_json::from_value(json!({"mode":"steer_amend","instruction":"核对结果"})).unwrap();
        assert!(f.brain.steer(req).unwrap().accepted);
        let (ctx, tx) = f.next("planner").await;
        let id = ctx["operations"][0]["operation_id"].clone();
        assert!(id.is_string());
        f.node.advance_frame();
        tx.send(json!({"progress":"核对","tool":"inspect","arguments":{"operation_id":id,"queries":[{"type":"screenshot"}]}}).to_string()).unwrap();
        let (ctx, tx) = f.next("planner").await;
        let evidence = &ctx["tool_result"][0]["observation"];
        assert_eq!(evidence["frame_seq"], 9, "{}", ctx["tool_result"]);
        let refs = json!([evidence["evidence_ref"]]);
        f.node.advance_frame();
        tx.send(json!({"progress":"已确认","criteria_updates":[{"id":1,"status":"verified","evidence_refs":refs}],"tool":"report_task_result","arguments":{"status":"completed","summary":"已提交","evidence_refs":refs,
        "effects":[{"operation_id":id,"state":"confirmed","evidence_refs":refs}]}}).to_string()).unwrap();
        let all = tokio::select! {
            all=events(stream)=>all,
            (ctx,_)=f.next("planner")=>panic!("unexpected correction: {}",ctx["tool_result"]),
        };
        assert!(matches!(all.last(), Some(SseEvent::TaskCompleted { .. })));
        let ops = f.brain.administration().unwrap().operations().unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].state, Outcome::Confirmed);
    }

    #[tokio::test]
    async fn withdrawal_clears_later_planner_text_but_keeps_the_window_reading() {
        let mut f = Fixture::new(false).await;
        *lock(&f.node.value) = "AX_PRIVATE_16".into();
        let stream = f.start();
        let (_, tx) = f.next("planner").await;
        tx.send(json!({"progress":"读取字号","criteria":[{"id":1,"description":"字号"}],"tool":"inspect","arguments":{"queries":[{"type":"accessibility","scope":"active_window","role":"textbox","name":"字号"}]}}).to_string()).unwrap();
        let (first, tx) = f.next("planner").await;
        let source = &first["tool_result"][0];
        assert_eq!(source["tree"]["nodes"][0]["value"], "AX_PRIVATE_16");
        tx.send(json!({"progress":"字号为 AX_PRIVATE_16","criteria_updates":[{"id":1,"status":"verified","evidence_refs":[source["evidence_ref"]]},{"op":"add","id":2,"description":"核对 AX_PRIVATE_16"}],"tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]}}).to_string()).unwrap();
        let (second, _hold) = f.next("planner").await;
        assert_eq!(second["tool_result"][0]["source"], "foreground_window");
        assert!(second["records"].to_string().contains("AX_PRIVATE_16"));
        f.node.sharing.withdrawn.store(true, Ordering::Release);
        let req =
            serde_json::from_value(json!({"mode":"steer_amend","instruction":"核对窗口"})).unwrap();
        assert!(f.brain.steer(req).unwrap().accepted);
        let (ctx, tx) = f.next("planner").await;
        assert!(!ctx.to_string().contains("AX_PRIVATE_16"));
        assert!(ctx["records"].to_string().contains("foreground_window"));
        assert_eq!(
            ctx["task"]["checklist"]["items"]["1"]["description"],
            "字号"
        );
        assert_eq!(ctx["task"]["checklist"]["items"]["2"]["status"], "unknown");
        f.cancel(stream, tx).await;
    }

    #[tokio::test]
    async fn initial_capabilities_never_relay_custom_role_text() {
        let mut node = TestNode::new(false);
        node.sharing.role = Some("AX_ROLE_PRIVATE");
        let mut f = Fixture::with_node(node).await;
        let stream = f.start();
        let (initial, tx) = f.next("planner").await;
        assert!(initial["accessibility"]["roles"].is_array());
        assert!(!initial.to_string().contains("AX_ROLE_PRIVATE"));
        f.cancel(stream, tx).await;
    }

    #[tokio::test]
    async fn recovered_amendment_respects_current_receiver_authority() {
        for revoked in [true, false] {
            let mut f = Fixture::new(false).await;
            *lock(&f.node.value) = "AX_PRIVATE_16".into();
            let stream = f.start();
            let (_, tx) = f.next("planner").await;
            tx.send(json!({"progress":"读取字号","criteria":[{"id":1,"description":"字号"}],"tool":"inspect","arguments":{"queries":[{"type":"accessibility","scope":"active_window","role":"textbox","name":"字号"}]}}).to_string()).unwrap();
            let (first, tx) = f.next("planner").await;
            assert_eq!(
                first["tool_result"][0]["tree"]["nodes"][0]["value"],
                "AX_PRIVATE_16"
            );
            tx.send(json!({"progress":"核实","criteria_updates":[{"op":"add","id":2,"description":"核对 AX_PRIVATE_16"}],"tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]}}).to_string()).unwrap();
            let (_, _before) = f.next("planner").await;
            let req =
                serde_json::from_value(json!({"mode":"steer_amend","instruction":"核对窗口"}))
                    .unwrap();
            assert!(f.brain.steer(req).unwrap().accepted);
            let (ctx, held) = f.next("planner").await;
            assert_eq!(
                ctx["task"]["checklist"]["items"]["2"]["description"],
                "核对 AX_PRIVATE_16"
            );
            let session = f.brain.administration().unwrap().0;
            let control = session.current().unwrap();
            let state = control.lock().state.clone();
            session.models.store.crash(&state.run_id).unwrap();
            f.cancel(stream, held).await;
            f.node.sharing.withdrawn.store(revoked, Ordering::Release);
            let brain = f.brain.clone();
            let (tx, rx) = mpsc::channel(16);
            let (_keep, cancel) = watch::channel(false);
            let job = tokio::spawn(async move {
                brain
                    .resume(&state.run_id, state.version, false, tx, cancel)
                    .await
            });
            let (ctx, held) = f.next("planner").await;
            assert_eq!(ctx["task"]["revision"], 2);
            assert_eq!(
                ctx["task"]["checklist"]["items"]["1"]["description"],
                "字号"
            );
            assert_eq!(ctx["task"]["checklist"]["items"]["2"]["status"], "unknown");
            assert_eq!(ctx.to_string().contains("AX_PRIVATE_16"), !revoked);
            f.cancel(rx, held).await;
            job.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn display_change_keeps_authorized_stage_history_but_expires_refs() {
        let mut f = Fixture::new(false).await;
        let stream = f.start();
        let (_, planner) = f.next("planner").await;
        planner.send(json!({"progress":"查看字号","criteria":[{"id":1,"description":"字号"}],
            "tool":"dispatch_agent","arguments":{"agent":"ax","objective":"查看字号","success_criteria":["字号"],"constraints":[]}}).to_string()).unwrap();
        let (_, reply) = f.next("text").await;
        reply
            .send(format!(
                "{}\n",
                json!({"op":"report","status":"completed","summary":"字号已查"})
            ))
            .unwrap();
        let (first, _hold) = f.next("planner").await;
        assert!(first["records"].to_string().contains("字号已查"));
        let old = first["valid_refs"].as_array().unwrap();
        assert!(!old.is_empty());
        f.node.sharing.resized.store(true, Ordering::SeqCst);
        f.node.advance_frame();
        let req =
            serde_json::from_value(json!({"mode":"steer_amend","instruction":"复核第一个窗口"}))
                .unwrap();
        assert!(f.brain.steer(req).unwrap().accepted);
        let (ctx, tx) = f.next("planner").await;
        assert_eq!(ctx["foreground_window"], first["foreground_window"]);
        assert!(ctx["tool_result"]["interrupted"] == true);
        assert!(
            ctx["valid_refs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|id| !old.contains(id))
        );
        assert!(ctx["records"].to_string().contains("字号已查"));
        f.cancel(stream, tx).await;
    }

    #[tokio::test]
    async fn revoked_amended_assignment_never_reaches_the_vision_model() {
        for check in [3, 5, 7, 8] {
            let mut f = Fixture::with_node(TestNode::for_role("vision")).await;
            *lock(&f.node.value) = "AX_PRIVATE_16".into();
            let stream = f.start();
            let (_, tx) = f.next("planner").await;
            tx.send(json!({"progress":"查看字号","criteria":[{"id":1,"description":"字号"}],
                "tool":"inspect","arguments":{"queries":[{"type":"accessibility","scope":"active_window","role":"textbox","name":"字号"}]}}).to_string()).unwrap();
            let (first, _hold) = f.next("planner").await;
            assert_eq!(
                first["tool_result"][0]["tree"]["nodes"][0]["value"],
                "AX_PRIVATE_16"
            );
            let req =
                serde_json::from_value(json!({"mode":"steer_amend","instruction":"核对字号"}))
                    .unwrap();
            assert!(f.brain.steer(req).unwrap().accepted);
            let (ctx, tx) = f.next("planner").await;
            assert!(ctx["records"].to_string().contains("AX_PRIVATE_16"));
            f.node.advance_frame();
            f.node.sharing.revoke_at.store(check, Ordering::Release);
            tx.send(json!({"progress":"核对","tool":"dispatch_agent",
                "arguments":{"agent":"vision","objective":"核对 AX_PRIVATE_16","success_criteria":["核对"],"constraints":[]}}).to_string()).unwrap();
            let (next, tx) = f.next("planner").await;
            assert!(f.node.sharing.withdrawn.load(Ordering::Acquire));
            assert!(
                !next.to_string().contains("AX_PRIVATE_16"),
                "leaked at check {check}"
            );
            assert!(next.get("assignment").is_none());
            assert_eq!(next["task"]["revision"], 2);
            assert_eq!(f.node.writes.load(Ordering::SeqCst), 0);
            f.cancel(stream, tx).await;
        }
    }
}
