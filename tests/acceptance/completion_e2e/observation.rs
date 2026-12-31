use super::*;

#[tokio::test]
async fn e2e_14_decision_seals_actions_and_preserves_usage_across_deltas() {
    const STOP: &str = r#"{"stagnated":"no response"}"#;
    const WRITE: &str = r#"{"op":"text_input","text":"late"}"#;
    for (first, extra, terminal) in [
        (STOP, WRITE, "task_stagnated"),
        (FINISH, CLICK, "task_completed"),
        (STOP, FINISH, "task_stagnated"),
        (FINISH, STOP, "task_completed"),
    ] {
        for split in [false, true] {
            let mut dev = MockRemoteDevice::new();
            dev.png_frame = Some(frame);
            let fault = Fault {
                extra_delta: split.then_some(extra),
                ..Fault::default()
            };
            let mut session =
                Session::attach(build_external_device_router(dev.clone()), fault).await;
            let mut task = session.task("inspect the screen", 4500);
            let response = if split {
                first.into()
            } else {
                format!("{first}\n{extra}")
            };
            send(&mut session, response).await;
            let out = tokio::select! {
                result = &mut task => result.unwrap(),
                _ = session.turn() => panic!("unexpected next turn, device received {:?}", dev.received.lock().unwrap()),
            };
            assert!(dev.received.lock().unwrap().is_empty());
            let events = assert_terminal(&out, terminal);
            assert!(!events.iter().any(|e| e["event"] == "action_planned"));
            assert!(
                events
                    .iter()
                    .any(|e| e["event"] == "usage_update" && e["prompt_tokens"] == 1000)
            );
            let last = events.last().unwrap();
            assert_eq!(last["total_steps"], 0);
            if first == STOP {
                assert_eq!(last["reason"], "no response");
            } else {
                assert_eq!(last["summary"], "success page visible");
            }
        }
    }
}

#[tokio::test]
async fn e2e_14_decision_seals_only_its_turn_after_a_real_input() {
    let (mut session, dev, task) = launch(frame, 2).await;
    let input = r#"{"op":"text_input","text":"first"}"#;
    send(
        &mut session,
        format!("{input}\n{{\"stagnated\":\"early\"}}\n{CLICK}"),
    )
    .await;
    let (next, reply) = session.turn().await;
    assert_message(&next, "post_action_observation");
    assert_eq!(dev.executed_ops.lock().unwrap().as_slice(), ["text_input"]);
    reply
        .send(r#"{"stagnated":"after feedback"}"#.into())
        .unwrap();
    let events = assert_terminal(&task.await.unwrap(), "task_stagnated");
    assert_eq!(events.last().unwrap()["reason"], "after feedback");
    assert_eq!(events.last().unwrap()["total_steps"], 1);
}

#[tokio::test]
async fn e2e_14_coalescing_progress_cannot_erase_the_presented_frame() {
    fn sequence(n: u64) -> Option<String> {
        match n {
            2 => frame(2),
            3 => {
                let mut pixels = vec![255; 640 * 400];
                for row in pixels.chunks_exact_mut(640) {
                    row[630..].fill(0);
                }
                grayscale(&pixels)
            }
            _ => frame(1),
        }
    }
    for missing in [false, true] {
        let mut dev = MockRemoteDevice::new();
        dev.png_frame = Some(if missing {
            |n| if n == 1 { None } else { sequence(n) }
        } else {
            sequence
        });
        dev.frame_ratio = |n| if n == 3 { 1.0 / 64.0 } else { 0.5 };
        let mut session =
            Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
        let request=session.client.post(format!("{}/tasks",session.url)).json(&json!({
            "goal":"Type abc then verify the screen stays white","timeout_ms":4500,"max_steps":4,
            "stream_config":{"target_fps":30,"diff_threshold":0.015625,"keyframe_ratio_threshold":0.35,"max_long_edge":1280}
        }));
        let mut task = tokio::spawn(async move {
            request
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap()
        });
        let ops = ["a", "b", "c"].map(|s| json!({"op":"text_input","text":s}));
        send(&mut session, json!({"atoms":ops}).to_string()).await;
        publish_after_execution(&dev).await;
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert_eq!(dev.publish_next_frame(), 3);
        let (input, reply) = session.turn().await;
        assert!(!input.to_string().contains(&frame(2).unwrap()));
        assert!(input.to_string().contains(&sequence(3).unwrap()));
        assert_message(&input, "settled, frame_seq=3");
        assert_eq!(dev.publish_next_frame(), 4);
        tokio::time::sleep(Duration::from_millis(140)).await;
        reply.send(FINISH.to_string()).unwrap();
        let (_, refreshed) = await_refresh(&mut session, &mut task, 4).await;
        assert_eq!(dev.publish_next_frame(), 5);
        tokio::time::sleep(Duration::from_millis(100)).await;
        refreshed.send(FINISH.to_string()).unwrap();
        assert_failure(task, "stale").await;
        assert_eq!(session.status().await["completed_tasks"], 0);
    }
}

#[tokio::test]
async fn e2e_14_unchanged_heartbeat_cannot_overwrite_a_real_intervening_change() {
    for changed in [true, false] {
        let mut dev = MockRemoteDevice::new();
        dev.png_frame = Some(|n| if n == 3 { frame(1) } else { None });
        dev.frame_ratio = |n| if n == 4 { 0.0 } else { 0.5 };
        let mut session =
            Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
        let task = session.task("Type abc, then verify the result", 4000);
        let ops = ["a", "b", "c"].map(|s| json!({"op":"text_input","text":s}));
        send(&mut session, json!({"atoms":ops}).to_string()).await;
        publish_after_execution(&dev).await;
        let (request, reply) = session.turn().await;
        assert_eq!(image_count(&request), 0);
        if changed {
            assert_eq!(dev.publish_next_frame(), 3);
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert_eq!(dev.publish_next_frame(), 4);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        reply.send(FINISH.to_string()).unwrap();
        assert_terminal(
            &task.await.unwrap(),
            if changed {
                "task_failed"
            } else {
                "task_completed"
            },
        );
        assert_eq!(
            session.status().await["completed_tasks"],
            u32::from(!changed)
        );
    }
}

#[tokio::test]
async fn e2e_14_no_change_feedback_expires_while_waiting_for_done() {
    for (op, goal) in [
        (
            json!({"op":"pointer_move","x":0.1,"y":0.2}),
            "Move the pointer to 10%,20%",
        ),
        (json!({"op":"text_input","text":"a"}), "Type a"),
    ] {
        for changed in [true, false] {
            let mut dev = MockRemoteDevice::new();
            dev.png_frame = Some(|n| frame(if n == 1 { 2 } else { 1 }));
            let mut session =
                Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
            let mut task =
                session.task(&format!("{goal}, then verify the screen stays white"), 4500);
            send(&mut session, op.to_string()).await;
            let (input, reply) = session.turn().await;
            assert_message(&input, "post_action_observation: latest_available");
            assert!(input.to_string().contains(&frame(2).unwrap()));
            if changed {
                assert_eq!(dev.publish_next_frame(), 2);
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            reply
                .send(json!({"done":true,"summary":"Still white"}).to_string())
                .unwrap();
            if changed {
                let (fresh, refreshed) = await_refresh(&mut session, &mut task, 2).await;
                assert!(fresh.to_string().contains(&frame(1).unwrap()));
                assert_eq!(dev.publish_next_frame(), 3);
                tokio::time::sleep(Duration::from_millis(150)).await;
                refreshed
                    .send(json!({"done":true,"summary":"Still white"}).to_string())
                    .unwrap();
                assert_failure(task, "stale").await;
            } else {
                assert_terminal(&task.await.unwrap(), "task_completed");
            }
            assert_eq!(
                session.status().await["completed_tasks"],
                u32::from(!changed)
            );
            assert_eq!(dev.executed_ops.lock().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn e2e_14_wait_cannot_refresh_an_expired_no_change_report() {
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(frame);
    let mut session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    let mut task = session.task(
        "Type a and check the screen stays black after a short wait",
        4500,
    );
    send(
        &mut session,
        json!({"op":"text_input","text":"a"}).to_string(),
    )
    .await;
    let (input, reply) = session.turn().await;
    assert_message(&input, "latest_available");
    assert_eq!(dev.publish_next_frame(), 2);
    tokio::time::sleep(Duration::from_millis(125)).await;
    reply
        .send(json!({"op":"sleep","ms":15}).to_string())
        .unwrap();
    let (last, done) = session.turn().await;
    assert!(last.to_string().contains(&frame(2).unwrap()));
    assert_message(&last, "latest_available, frame_seq=2");
    assert_eq!(dev.publish_next_frame(), 3);
    tokio::time::sleep(Duration::from_millis(120)).await;
    done.send(FINISH.to_owned()).unwrap();
    let (fresh, refreshed) = await_refresh(&mut session, &mut task, 3).await;
    assert!(fresh.to_string().contains(&frame(2).unwrap()));
    assert_eq!(dev.publish_next_frame(), 4);
    tokio::time::sleep(Duration::from_millis(120)).await;
    refreshed.send(FINISH.to_owned()).unwrap();
    assert_failure(task, "stale").await;
    assert_eq!(session.status().await["completed_tasks"], 0);
}

#[tokio::test]
async fn e2e_14_a_second_write_cannot_relabel_an_unseen_frame() {
    for (first, missing, revert) in [
        (false, false, true),
        (false, false, false),
        (true, false, true),
        (false, true, false),
    ] {
        let mut dev = MockRemoteDevice::new();
        dev.png_frame = Some(if missing {
            |n| if n == 2 { None } else { frame(1) }
        } else {
            |n| frame(if n == 2 { 2 } else { 1 })
        });
        let mut session =
            Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
        let mut task = session.task(
            "Type a, move the pointer, then report the current screen color",
            5000,
        );
        if !first {
            send(
                &mut session,
                json!({"op":"text_input","text":"a"}).to_string(),
            )
            .await;
        }
        let (original, reply) = session.turn().await;
        assert!(original.to_string().contains(&frame(1).unwrap()));
        assert_eq!(dev.publish_next_frame(), 2);
        tokio::time::sleep(Duration::from_millis(120)).await;
        reply
            .send(json!({"op":"pointer_move","x":0.1,"y":0.2}).to_string())
            .unwrap();
        let (last, done) = session.turn().await;
        if !missing {
            assert!(
                last.to_string().contains(&frame(2).unwrap()),
                "changed screen never delivered"
            );
            assert_message(&last, "latest_available");
        }
        if revert {
            assert_eq!(dev.publish_next_frame(), 3);
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        done.send(json!({"done":true,"summary":"white"}).to_string())
            .unwrap();
        if revert {
            let (fresh, refreshed) = await_refresh(&mut session, &mut task, 3).await;
            assert!(fresh.to_string().contains(&frame(1).unwrap()));
            assert_eq!(dev.publish_next_frame(), 4);
            tokio::time::sleep(Duration::from_millis(120)).await;
            refreshed
                .send(json!({"done":true,"summary":"white"}).to_string())
                .unwrap();
        }
        if revert || missing {
            assert_failure(task, "stale").await;
        } else {
            assert_terminal(&task.await.unwrap(), "task_completed");
        }
        assert_eq!(
            session.status().await["completed_tasks"],
            u32::from(!revert && !missing)
        );
    }
}

fn portrait() -> String {
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, 400, 640);
    encoder.set_color(png::ColorType::Grayscale);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&vec![255; 400 * 640])
        .unwrap();
    STANDARD.encode(png)
}
#[tokio::test]
async fn e2e_08_pixel_center_uses_the_dimensions_of_the_delivered_image() {
    for limit in [Some(1), None] {
        let mut dev = MockRemoteDevice::new();
        dev.frame_size = |n| if n == 1 { (640, 400) } else { (400, 640) };
        dev.png_frame = Some(|n| if n == 1 { frame(1) } else { Some(portrait()) });
        let mut session = Session::attach_model(
            build_external_device_router(dev.clone()),
            Fault::default(),
            "pixel_resized",
            if let Some(cap) = limit {
                json!({"max_context_images":cap,"keep_recent_images":1})
            } else {
                json!({})
            },
        )
        .await;
        let task = session.task("Type a then move the pointer to the center", 4500);
        let (_, reply) = session.turn().await;
        assert_eq!(dev.publish_next_frame(), 2);
        tokio::time::sleep(Duration::from_millis(120)).await;
        reply
            .send(json!({"op":"text_input","text":"a"}).to_string())
            .unwrap();
        let (input, reply) = session.turn().await;
        assert_message(&input, "latest_available");
        assert!(input.to_string().contains(&portrait()));
        assert_eq!(image_count(&input), if limit.is_some() { 1 } else { 2 });
        reply
            .send(format!(
                "{}\n{FINISH}",
                json!({"op":"pointer_move","x":200,"y":320})
            ))
            .unwrap();
        send(&mut session, FINISH.to_owned()).await;
        assert_terminal(&task.await.unwrap(), "task_completed");
        let atoms = dev.received.lock().unwrap();
        assert_eq!(atoms.len(), 2);
        assert_eq!(
            (atoms[1]["x"].as_f64(), atoms[1]["y"].as_f64()),
            (Some(0.5), Some(0.5))
        );
    }
}

#[tokio::test]
async fn e2e_11_switch_without_a_keyframe_cannot_reuse_the_previous_display() {
    verify_switch("display_1", false, false, Some("keyframe")).await;
}

#[tokio::test]
async fn e2e_11_switch_requires_a_matching_receipt_and_usable_keyframe() {
    tokio::join!(
        verify_switch("display_0", true, true, Some("display")),
        verify_switch("display_1", true, false, Some("image")),
        verify_switch("display_1", true, true, None),
    );
}

async fn verify_switch(returned: &'static str, publish: bool, image: bool, failure: Option<&str>) {
    use axum::{Json, routing::post};
    let mut dev = MockRemoteDevice::new();
    dev.is_keyframe = |_| true;
    dev.png_frame = Some(if image {
        frame
    } else {
        |n| if n == 1 { frame(1) } else { None }
    });
    let feeder = dev.clone();
    let router=build_external_device_router(dev.clone())
        .route(
            "/node/v1/sessions/{id}/locate-display",
            post(|| async { Json(json!({"display_id":"display_1"})) }),
        )
        .route(
            "/node/v1/sessions/{id}/display",
            post(move |Json(body): Json<Value>| {
                let feeder=feeder.clone();
                async move{
                    assert_eq!(body["display_id"],"display_1");
                    if publish {
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            feeder.publish_next_frame();
                        });
                    }
                    Json(json!({"id":returned,"is_primary":false,"origin":[640,0],
                        "logical_size":[640,400],"physical_size":[640,400],"scale_factor":1.0,"rotation":0}))
                }
            }),
        );
    let mut session = Session::attach(router, Fault::default()).await;
    let mut task = session.task("Open test-app and check its screen", 5000);
    send(
        &mut session,
        json!({"op":"os_open","target":{"kind":"app_id","value":"test-app"}}).to_string(),
    )
    .await;
    let raw = tokio::select! {
        result=&mut task=>result.unwrap(),
        (input, reply)=session.turn()=>{
            assert_message(&input,"display_switched");
            assert!(input.to_string().contains(&frame(2).unwrap()));
            reply.send(FINISH.to_owned()).unwrap();
            task.await.unwrap()
        },
    };
    if let Some(reason) = failure {
        let events = assert_terminal(&raw, "task_failed");
        assert!(
            events.last().unwrap()["reason"]
                .as_str()
                .unwrap()
                .contains(reason)
        );
        assert_eq!(session.status().await["completed_tasks"], 0);
    } else {
        assert_terminal(&raw, "task_completed");
        assert_eq!(session.status().await["completed_tasks"], 1);
    }
    assert_eq!(dev.executed_ops.lock().unwrap().as_slice(), ["os_open"]);
}

#[tokio::test]
async fn e2e_08_different_image_header_or_zero_size_cannot_dispatch_pixels() {
    for invalid in [(640, 400), (0, 640), (400, 0)] {
        let mut dev = MockRemoteDevice::new();
        dev.frame_size = match invalid {
            (0, _) => |n| if n == 1 { (640, 400) } else { (0, 640) },
            (_, 0) => |n| if n == 1 { (640, 400) } else { (400, 0) },
            _ => |_| (640, 400),
        };
        dev.png_frame = Some(|n| if n == 1 { frame(1) } else { Some(portrait()) });
        let mut session = Session::attach_model(
            build_external_device_router(dev.clone()),
            Fault::default(),
            "pixel_resized",
            json!({}),
        )
        .await;
        let mut task = session.task("Type a then move to center", 4500);
        let (_, reply) = session.turn().await;
        dev.publish_next_frame();
        tokio::time::sleep(Duration::from_millis(120)).await;
        reply
            .send(json!({"op":"text_input","text":"a"}).to_string())
            .unwrap();
        let raw = tokio::select! {
            out=&mut task=>out.unwrap(),
            (_,reply)=session.turn()=>{
                reply.send(format!("{}\n{FINISH}",json!({"op":"pointer_move","x":200,"y":320}))).unwrap();
                task.await.unwrap()
            }
        };
        assert_eq!(dev.executed_ops.lock().unwrap().as_slice(), ["text_input"]);
        let events = assert_terminal(&raw, "task_failed");
        assert!(
            events.last().unwrap()["reason"]
                .as_str()
                .unwrap()
                .contains("dimensions")
        );
    }
}

#[tokio::test]
async fn e2e_14_compaction_cannot_pair_an_old_image_with_new_metadata() {
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(|n| if n == 1 { frame(1) } else { None });
    let mut session=Session::attach_model(build_external_device_router(dev.clone()),Fault::default(),"normalized_1",
        json!({"context_window":32768,"compaction_mode":"deterministic","compaction_trigger_ratio":0.001})).await;
    let task = session.task(
        "Type a, scan the device and verify the screen stays black",
        4500,
    );
    let ops = ["a", "b", "c"].map(|s| json!({"op":"text_input","text":s}));
    send(&mut session, json!({"atoms":ops}).to_string()).await;
    publish_after_execution(&dev).await;
    let (second, reply) = session.turn().await;
    assert_message(&second, r#""frame_seq":2"#);
    reply.send(json!({"op":"scan_device"}).to_string()).unwrap();
    let (last, reply) = session.turn().await;
    assert!(last.to_string().contains(&frame(1).unwrap()));
    reply.send(FINISH.to_string()).unwrap();
    assert_failure(task, "post-action").await;
    assert_message(&last, r#""frame_seq":2"#);
    assert_eq!(session.status().await["completed_tasks"], 0);
}

// Black-box submit page. The mouse target is inert. A complete Enter
// keystroke replaces the button with a check mark. Shift is a negative control.
fn submit_page(seq: u64) -> Option<String> {
    let mut pixels = vec![255; 640 * 400];
    for (i, pixel) in pixels.iter_mut().enumerate() {
        let (x, y) = ((i % 640) as i32 - 320, (i / 640) as i32 - 200);
        let button = x.abs() < 90 && y.abs() < 26;
        let tick = (-55..=-17).contains(&x) && (y - x - 52).abs() < 6
            || (-17..=56).contains(&x) && (y + x - 18).abs() < 6;
        if (seq == 1 && button) || (seq != 1 && tick) {
            *pixel = 0;
        }
    }
    grayscale(&pixels)
}

async fn submit_on_enter(dev: &MockRemoteDevice) -> bool {
    tokio::time::timeout(Duration::from_secs(1), async {
        while dev.executed_ops.lock().unwrap().len() < 11 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let submitted = matches!(&dev.received.lock().unwrap()[9..], [down,up]
        if down["op"]=="key_down" && down["key"]=="enter" && up["op"]=="key_up" && up["key"]=="enter");
    if submitted {
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(dev.publish_next_frame(), 2);
    }
    submitted
}

#[tokio::test]
async fn e2e_14_new_strategy_after_three_quiet_rounds_can_complete_on_last_image() {
    for (key, success) in [("enter", true), ("shift", false)] {
        let (mut session, dev, task) = launch(submit_page, 4).await;
        for _ in 0..3 {
            send(&mut session, CLICK.into()).await;
        }
        let (request, reply) = session.turn().await;
        assert_message(&request, "Several actions");
        assert_eq!(image_count(&request), 1);
        assert!(request.to_string().contains(&submit_page(1).unwrap()));
        assert_eq!(
            dev.executed_ops.lock().unwrap().as_slice(),
            ["pointer_move", "pointer_down", "pointer_up"].repeat(3)
        );
        reply
            .send(
                json!({"atoms":[{"op":"key_down","key":key},{"op":"key_up","key":key}]})
                    .to_string(),
            )
            .unwrap();
        let submitted = submit_on_enter(&dev).await;
        assert_eq!(submitted, success);
        let (latest, decision) = session.turn().await;
        let last_image = latest["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["content"].is_array())
            .unwrap()
            .to_string();
        assert_eq!(last_image.contains(&submit_page(2).unwrap()), success);
        assert_eq!(last_image.contains(&submit_page(1).unwrap()), !success);
        let terminal = if submitted {
            assert_message(&latest, "settled, frame_seq=2");
            decision.send(FINISH.into()).unwrap();
            "task_completed"
        } else {
            assert_message(&latest, "latest_available, frame_seq=1");
            decision
                .send(json!({"stagnated":"submit still visible"}).to_string())
                .unwrap();
            "task_stagnated"
        };
        let events = assert_terminal(&task.await.unwrap(), terminal);
        assert_eq!(events.last().unwrap()["total_steps"], 4);
        assert_eq!(dev.executed_ops.lock().unwrap().len(), 11);
    }
}

#[tokio::test]
async fn e2e_14_continuous_motion_returns_one_latest_image_with_timeout_and_no_replay() {
    let (mut session, dev, task) = launch(frame, 1).await;
    send(&mut session, CLICK.into()).await;
    publish_after_execution(&dev).await;
    let mut seq = 2;
    let (body, reply) = tokio::time::timeout(Duration::from_millis(900), async {
        let result = session.turn();
        tokio::pin!(result);
        loop {
            tokio::select! {
                ready=&mut result=>break ready,
                _=tokio::time::sleep(Duration::from_millis(40))=>{seq=dev.publish_next_frame();}
            }
        }
    })
    .await
    .unwrap();
    assert!(seq >= 5);
    assert_message(&body, "settle_timeout");
    assert_eq!(image_count(&body), 2);
    assert!(body.to_string().contains(&frame(2).unwrap()));
    reply
        .send(json!({"stagnated":"screen still moving"}).to_string())
        .unwrap();
    let events = assert_terminal(&task.await.unwrap(), "task_stagnated");
    assert_eq!(events.last().unwrap()["total_steps"], 1);
    assert_eq!(dev.executed_ops.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn e2e_11_keyboard_fallback_cannot_confirm_launch_with_the_input_screen() {
    let mut session = missing_app_session().await;
    let task = session.task("Open the calculator", 4400);
    send(&mut session, OPEN.to_string()).await;
    send(
        &mut session,
        r#"{"atoms":[{"op":"key_down","key":"shift"},{"op":"key_up","key":"shift"}]}"#.into(),
    )
    .await;
    let (req, reply) = session.turn().await;
    assert_message(&req, "latest_available");
    reply.send(FINISH.into()).unwrap();
    assert_failure(task, "post-action").await;
    assert_eq!(session.status().await["completed_tasks"], 0);
}

#[tokio::test]
async fn e2e_14_strategy_switch_needs_an_observation_after_the_last_input() {
    let (mut session, dev, task) = launch(frame, 2).await;
    send(&mut session, CLICK.into()).await;
    publish_after_execution(&dev).await;
    let (req, reply) = session.turn().await;
    assert_message(&req, "settled, frame_seq=2");
    reply
        .send(r#"{"atoms":[{"op":"key_down","key":"enter"},{"op":"key_up","key":"enter"}]}"#.into())
        .unwrap();
    let (req, reply) = session.turn().await;
    assert_message(&req, "latest_available, frame_seq=2");
    reply.send(FINISH.into()).unwrap();
    assert_failure(task, "post-action").await;
}

#[tokio::test]
async fn e2e_14_stream_tail_delay_cannot_turn_new_final_images_into_a_quiet_streak() {
    for delay in [220, 5] {
        let mut dev = MockRemoteDevice::new();
        dev.png_frame = Some(|n| grayscale(&vec![(n / 2 * 50) as u8; 640 * 400]));
        dev.frame_ratio = |n| if n % 2 == 0 { 1.0 } else { 0.0 };
        let request = three_clicks_with_two_frames(&dev, delay).await;
        assert_eq!(image_count(&request), 4);
        for n in [3, 5, 7] {
            assert_message(&request, &format!("frame_seq={n}"));
            assert!(
                request
                    .to_string()
                    .contains(&dev.png_frame.unwrap()(n).unwrap())
            );
        }
        assert!(
            !request.to_string().contains("Several actions without"),
            "delay={delay}"
        );
    }
}

#[tokio::test]
async fn e2e_14_reverted_screen_reuses_final_image_despite_motion_and_keyframes() {
    for delay in [220, 5] {
        let mut dev = MockRemoteDevice::new();
        dev.png_frame = Some(|n| frame(if n % 2 == 0 { 2 } else { 1 }));
        dev.frame_ratio = |_| 1.0;
        dev.is_keyframe = |n| n == 1 || n == 5;
        let request = three_clicks_with_two_frames(&dev, delay).await;
        assert_eq!(image_count(&request), 1, "delay={delay}");
        assert!(request.to_string().contains(&frame(1).unwrap()));
        assert!(!request.to_string().contains(&frame(2).unwrap()));
        for n in [3, 5, 7] {
            assert_message(&request, &format!("frame_seq={n}"));
        }
        assert_message(&request, "Several actions without");
    }
}

async fn three_clicks_with_two_frames(dev: &MockRemoteDevice, delay: u64) -> Value {
    let mut session = Session::attach(
        build_external_device_router(dev.clone()),
        Fault {
            model_tail_delay: Duration::from_millis(delay),
            ..Fault::default()
        },
    )
    .await;
    let task = session.task("click submit", 5000);
    for step in 1..=3 {
        send(&mut session, CLICK.into()).await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while dev.executed_ops.lock().unwrap().len() < 3 * step {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(35)).await;
        dev.publish_next_frame();
        tokio::time::sleep(Duration::from_millis(55)).await;
        dev.publish_next_frame();
    }
    let (request, reply) = session.turn().await;
    reply
        .send(json!({"stagnated":"still blocked"}).to_string())
        .unwrap();
    assert_terminal(&task.await.unwrap(), "task_stagnated");
    request
}

#[tokio::test]
async fn e2e_14_duplicate_action_and_terminal_keys_are_rejected_before_dispatch() {
    for raw in [
        r#"{"done":false,"done":true}"#,
        r#"{"stagnated":"a","stagnated":"b"}"#,
        r#"{"op":"scan_device","op":"text_input","text":"x"}"#,
        r#"{"atoms":[{"op":"scan_device","op":"text_input","text":"x"}]}"#,
        r#"{"atoms":[],"atoms":[{"op":"text_input","text":"x"}]}"#,
        r#"{"op":"text_input","text":"x","text":"y"}"#,
    ] {
        let (mut session, dev, task) = launch(frame, 1).await;
        send(&mut session, raw.into()).await;
        assert_failure(task, "malformed action").await;
        assert!(dev.received.lock().unwrap().is_empty());
        assert_eq!(session.status().await["completed_tasks"], 0);
    }
}

#[tokio::test]
async fn e2e_14_mixed_action_and_terminal_fields_are_rejected_before_dispatch() {
    let kinds = [
        serde_json::from_str::<Value>(CLICK).unwrap(),
        json!({"op":"text_input","text":"x"}),
        json!({"done":true}),
        json!({"stagnated":"stop"}),
    ];
    for (i, first) in kinds.iter().enumerate() {
        for second in &kinds[i + 1..] {
            let mut action = first.clone();
            action
                .as_object_mut()
                .unwrap()
                .extend(second.as_object().unwrap().clone());
            let (mut session, dev, task) = launch(frame, 1).await;
            send(&mut session, action.to_string()).await;
            assert_failure(task, "malformed action").await;
            assert!(dev.received.lock().unwrap().is_empty());
            assert_eq!(session.status().await["completed_tasks"], 0);
        }
    }
}
