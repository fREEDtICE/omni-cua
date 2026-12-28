//! E2E-14/16/18. Deliver an external device frame while the actor is deciding.
use super::*;
use std::time::Duration;

fn picture(seq: u64) -> Option<String> {
    encode(seq as u8, seq)
}

fn encode(gray: u8, seq: u64) -> Option<String> {
    encode_pixels(&vec![gray; 640 * 400], seq)
}

fn encode_pixels(pixels: &[u8], seq: u64) -> Option<String> {
    use base64::Engine as _;
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 640, 400);
    encoder
        .add_text_chunk("frame".into(), seq.to_string())
        .unwrap();
    encoder
        .write_header()
        .unwrap()
        .write_image_data(pixels)
        .unwrap();
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

// The PNG stream changes its metadata even when the displayed pixels are stationary.
fn stationary_device() -> MockRemoteDevice {
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(|seq| encode(1, seq));
    dev.frame_ratio = |seq| if seq == 1 { 1.0 } else { 0.0 };
    dev
}

#[tokio::test]
async fn e2e_15_video_loss_prevents_late_native_click() {
    interrupt_native_request(false).await;
}

#[tokio::test]
async fn e2e_15_video_loss_interrupts_isolated_verifier() {
    interrupt_native_request(true).await;
}

async fn interrupt_native_request(verifying: bool) {
    let dev = stationary_device();
    let device = dev.clone();
    let (tx, mut loss) = tokio::sync::mpsc::unbounded_channel();
    let (out, requests) = run_script(
        build_external_device_router(dev.clone()),
        "inspect the screen",
        true,
        "deepseek",
        move |index| {
            let dev = device.clone();
            let tx = tx.clone();
            async move {
                if verifying && index == 0 {
                    reply(done()).into_bytes()
                } else {
                    tx.send(std::time::Instant::now()).unwrap();
                    dev.end_stream.notify_one();
                    let late = if verifying {
                        verified(1)
                    } else {
                        call("late", "click", json!({"x":0.5,"y":0.5}))
                    };
                    tokio::time::sleep(Duration::from_millis(if verifying { 2500 } else { 200 }))
                        .await;
                    reply(late).into_bytes()
                }
            }
        },
    )
    .await;
    let elapsed = loss.try_recv().unwrap().elapsed();
    assert!(
        dev.received.lock().unwrap().is_empty(),
        "late input reached the device"
    );
    assert!(
        elapsed <= Duration::from_secs(2),
        "detection took {elapsed:?}"
    );
    let events = assert_terminal(&out, "task_failed");
    assert_eq!(events.last().unwrap()["error_code"], "DEVICE_DISCONNECTED");
    assert_eq!(dev.stop_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(requests.len(), 1 + usize::from(verifying));
    if verifying {
        check_review(&requests[1], 1);
    }
}

#[tokio::test]
async fn e2e_14_late_samples_allow_model_to_continue_regardless_of_delta() {
    for (dev, query, expected) in [
        (MockRemoteDevice::new(), claim(1), "task_completed"),
        (
            MockRemoteDevice::new(),
            call("fresh", "get_current_screen", json!({})),
            "task_completed",
        ),
        (
            stationary_device(),
            call("same", "get_current_screen", json!({})),
            "task_completed",
        ),
    ] {
        let click = call("click", "click", json!({"x":0.1,"y":0.1}));
        let cursor = call("move", "pointer_move", json!({"x":0.3,"y":0.3}));
        let wait = call("wait", "sleep", json!({"ms":20}));
        let (out, requests) = play(
            &dev,
            "click submit",
            vec![click, query, cursor, wait, claim(2), verified(2)],
            &[1],
        )
        .await;
        let events = assert_terminal(&out, expected);
        assert_eq!(
            events
                .iter()
                .filter(|e| e["event"] == "action_executed")
                .count(),
            3
        );
        assert_eq!(requests.len(), 6);
        assert!(requests[4].to_string().contains("post_action_observation"));
    }
}

#[tokio::test]
async fn e2e_14_stationary_frame_is_reviewed_for_an_ineffective_click() {
    let dev = stationary_device();
    let click = call("click", "click", json!({"x":0.1,"y":0.1}));
    let (out, requests) = play(
        &dev,
        "click submit",
        vec![
            click,
            claim(1),
            claim(2),
            call(
                "review",
                "report_verification",
                json!({"frame_seq":2,"verdict":"unmet","observation":"still on submit"}),
            ),
        ],
        &[1],
    )
    .await;
    let events = assert_terminal(&out, "task_failed");
    assert_eq!(requests.len(), 4);
    assert!(out.contains("unmet requirement"));
    assert!(requests[3].to_string().contains(&encode(1, 2).unwrap()));
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event"] == "frame_delta")
            .count(),
        2
    );
}

#[tokio::test]
async fn e2e_14_screen_query_returns_latest_sample_even_at_zero_delta() {
    let dev = stationary_device();
    let (out, requests) = play(
        &dev,
        "inspect",
        vec![
            call("same", "get_current_screen", json!({})),
            claim(2),
            verified(2),
        ],
        &[0],
    )
    .await;
    let messages = requests[1]["messages"].as_array().unwrap();
    let tool = messages
        .iter()
        .find(|m| m["tool_call_id"] == "same")
        .unwrap();
    let result: Value = serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["data"]["frame_seq"], 2);
    assert_eq!(result["data"]["reused"], false);
    assert_eq!(image_count(&requests[1]), 2);
    assert_terminal(&out, "task_completed");
    assert_eq!(requests.len(), 3);
}

fn claim(seq: u64) -> Value {
    call(
        &format!("finish-{seq}"),
        "propose_completion",
        json!({"summary":"checked","frame_seq":seq}),
    )
}

fn verified(seq: u64) -> Value {
    call(
        "check",
        "report_verification",
        json!({"frame_seq":seq,"verdict":"verified","observation":"visible"}),
    )
}

async fn play(
    dev: &MockRemoteDevice,
    goal: &str,
    calls: Vec<Value>,
    publish: &[usize],
) -> (String, Vec<Value>) {
    let mut device = dev.clone();
    device.png_frame.get_or_insert(picture);
    let publish = publish.to_vec();
    run_script(
        build_external_device_router(device.clone()),
        goal,
        true,
        "deepseek",
        move |index| {
            let update = publish.contains(&index);
            let device = device.clone();
            let response = calls.get(index).cloned().map(reply).unwrap_or_default();
            async move {
                if update {
                    device.publish_next_frame();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                response.into_bytes()
            }
        },
    )
    .await
}

fn check_review(request: &Value, seq: u64) {
    assert_eq!(
        request["tools"][0]["function"]["name"],
        "report_verification"
    );
    assert_eq!(image_count(request), 1);
    assert!(request.to_string().contains(&picture(seq).unwrap()));
}

async fn after_stroke(dev: &MockRemoteDevice, next: Value) -> (String, Vec<Value>) {
    let draw = call(
        "draw",
        "draw_path",
        json!({"circle":{"center":[0.5,0.5],"radius":0.2,"segments":16},"duration_ms":320}),
    );
    let run = play(
        dev,
        "一笔连续画一个圆",
        vec![draw, next, claim(2), verified(2)],
        &[],
    );
    let (result, _) = tokio::join!(run, async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while dev.executed_ops.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        dev.publish_next_frame();
    });
    result
}

#[tokio::test]
async fn e2e_18_move_after_observed_stroke_preserves_drawing() {
    let dev = MockRemoteDevice::new();
    let cursor = call("move", "pointer_move", json!({"x":0.1,"y":0.1}));
    let (out, requests) = after_stroke(&dev, cursor).await;
    let events = assert_terminal(&out, "task_completed");
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event"] == "action_executed")
            .count(),
        2
    );
    assert_eq!(
        dev.executed_ops.lock().unwrap().last().unwrap(),
        "pointer_move"
    );
    check_review(&requests[3], 2);
}

#[tokio::test]
async fn e2e_14_click_cannot_reuse_a_previous_stroke_as_proof() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = after_stroke(&dev, call("next", "click", json!({"x":0.1,"y":0.1}))).await;
    assert_terminal(&out, "task_failed");
    assert!(out.contains("missing post-action sample"));
    assert_eq!(requests.len(), 3);
    assert_eq!(
        dev.executed_ops.lock().unwrap().last().unwrap(),
        "pointer_up"
    );
}

#[tokio::test]
async fn e2e_16_screen_query_delivers_new_image_once() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = play(
        &dev,
        "inspect the slider",
        vec![
            call("fresh", "get_current_screen", json!({})),
            call("same", "get_current_screen", json!({})),
            claim(2),
            verified(2),
        ],
        &[0],
    )
    .await;
    for (index, id, reused) in [(1, "fresh", false), (2, "same", true)] {
        let req = &requests[index];
        let messages = req["messages"].as_array().unwrap();
        assert!(messages.starts_with(requests[index - 1]["messages"].as_array().unwrap()));
        let tool = messages.iter().find(|m| m["tool_call_id"] == id).unwrap();
        let result: Value = serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["data"]["frame_seq"], 2);
        assert_eq!(result["data"]["reused"], reused);
        assert_eq!(image_count(req), 2);
        assert!(req.to_string().contains(&picture(2).unwrap()));
    }
    let events = assert_terminal(&out, "task_completed");
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event"] == "frame_delta")
            .count(),
        2
    );
    assert!(dev.received.lock().unwrap().is_empty());
    check_review(&requests[3], 2);
}

#[tokio::test]
async fn e2e_16_stale_claim_requires_a_new_decision_before_review() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = play(
        &dev,
        "inspect the slider",
        vec![claim(1), claim(2), verified(2)],
        &[0],
    )
    .await;
    assert_terminal(&out, "task_completed");
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    assert_eq!(image_count(&requests[1]), 2);
    assert!(requests[1].to_string().contains(&picture(2).unwrap()));
    assert!(dev.received.lock().unwrap().is_empty());
    check_review(&requests[2], 2);
}

#[tokio::test]
async fn e2e_16_late_drag_frame_reaches_actor_without_replaying_input() {
    let dev = MockRemoteDevice::new();
    let drag = call(
        "drag",
        "drag",
        json!({"from":[0.2,0.5],"to":[0.8,0.5],"duration_ms":900}),
    );
    let (out, requests) = play(
        &dev,
        "平滑拖到80%",
        vec![drag, claim(1), claim(2), verified(2)],
        &[1],
    )
    .await;
    let events = assert_terminal(&out, "task_completed");
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event"] == "action_executed")
            .count(),
        1
    );
    assert_eq!(requests.len(), 4);
    assert!(requests[2].to_string().contains("completion_deferred"));
    assert!(requests[2].to_string().contains(&picture(2).unwrap()));
    check_review(&requests[3], 2);
}

#[tokio::test]
async fn e2e_14_changing_screen_allows_only_one_deferred_claim() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = play(
        &dev,
        "inspect",
        vec![claim(1), claim(2), claim(3), verified(3)],
        &[0, 1],
    )
    .await;
    assert_terminal(&out, "task_failed");
    assert!(out.contains("stale post-action observation"));
    assert_eq!(requests.len(), 2);
    assert!(dev.received.lock().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_14_changed_frame_during_review_cannot_commit_or_retry() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = play(&dev, "inspect", vec![claim(1), verified(1)], &[1]).await;
    assert_terminal(&out, "task_failed");
    assert!(out.contains("stale post-action observation"));
    assert_eq!(requests.len(), 2);
    check_review(&requests[1], 1);
}

#[tokio::test]
async fn e2e_14_duplicate_pixels_can_refresh_a_claim_but_missing_pixels_cannot() {
    for missing in [false, true] {
        let mut dev = MockRemoteDevice::new();
        dev.png_frame = Some(if missing {
            |seq| (seq == 1).then(|| picture(1).unwrap())
        } else {
            |_| picture(1)
        });
        let (out, requests) =
            play(&dev, "inspect", vec![claim(1), claim(2), verified(2)], &[0]).await;
        assert_terminal(
            &out,
            if missing {
                "task_failed"
            } else {
                "task_completed"
            },
        );
        assert_eq!(requests.len(), if missing { 1 } else { 3 });
        assert!(dev.received.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn e2e_14_third_quiet_result_reaches_model_before_it_reports_stagnation() {
    let dev = stationary_device();
    let mut replies = Vec::new();
    for id in ["first", "second", "third"] {
        replies.push(reply(call(id, "click", json!({"x":0.1,"y":0.1}))));
    }
    replies.push(reply(call(
        "stop",
        "report_stagnation",
        json!({"reason":"submit remains unavailable"}),
    )));
    let (out, requests) = run(
        dev.clone(),
        "click submit until success",
        replies,
        true,
        "deepseek",
    )
    .await;
    let events = assert_terminal(&out, "task_stagnated");
    assert_eq!(requests.len(), 4);
    let last = events.last().unwrap();
    assert_eq!(last["total_steps"], 3);
    assert_eq!(last["reason"], "submit remains unavailable");
    assert_eq!(image_count(&requests[3]), 1);
    assert_eq!(
        message_texts(&requests[3])
            .iter()
            .filter(|s| s.starts_with("post_action_observation:"))
            .count(),
        3
    );
    assert_eq!(
        dev.executed_ops
            .lock()
            .unwrap()
            .iter()
            .filter(|op| *op == "pointer_up")
            .count(),
        3
    );
}

#[tokio::test]
async fn e2e_14_reencoded_pixels_count_once_and_restart_on_one_changed_pixel() {
    let mut dev = stationary_device();
    dev.png_frame = Some(|seq| {
        let mut pixels = vec![1; 640 * 400];
        if seq >= 6 {
            pixels[640 * 400 - 1] = 2;
        }
        encode_pixels(&pixels, seq)
    });
    let mut calls: Vec<_> = (1..=8)
        .map(|i| call(&format!("wait-{i}"), "sleep", json!({"ms":15})))
        .collect();
    calls.push(call(
        "stop",
        "report_stagnation",
        json!({"reason":"still waiting"}),
    ));
    let (result, ()) = tokio::join!(play(&dev, "observe", calls, &[]), async {
        for step in 1..=8 {
            tokio::time::timeout(Duration::from_secs(2), async {
                while dev.executed_ops.lock().unwrap().len() < step {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
            dev.publish_next_frame();
        }
    });
    let (output, requests) = result;
    let events = assert_terminal(&output, "task_stagnated");
    assert_eq!(events.last().unwrap()["total_steps"], 8);
    assert_eq!(requests.len(), 9);
    for (index, request) in requests.iter().enumerate().skip(1) {
        let seq = index as u64 + 1;
        let text = message_texts(request);
        let note = text
            .iter()
            .rev()
            .find(|s| s.contains("post_action_observation:"))
            .unwrap_or_else(|| panic!("missing feedback for {seq}: {text:?}"));
        assert!(
            note.contains(&format!("settled, frame_seq={seq}")),
            "{note}"
        );
        assert_eq!(
            note.contains("Several actions without"),
            matches!(seq, 4 | 9),
            "{note}"
        );
        assert!(
            request
                .to_string()
                .contains(&dev.png_frame.unwrap()(seq).unwrap())
        );
    }
}

#[tokio::test]
async fn e2e_14_reencoded_query_preserves_streak_without_claiming_image_reuse() {
    let dev = stationary_device();
    let wait = |id| call(id, "sleep", json!({"ms":15}));
    let calls = vec![
        wait("first"),
        wait("second"),
        call("read", "get_current_screen", json!({})),
        wait("third"),
        call("end", "report_stagnation", json!({"reason":"no response"})),
    ];
    let (out, requests) = play(&dev, "observe", calls, &[2]).await;
    assert_terminal(&out, "task_stagnated");
    assert_eq!(requests.len(), 5);
    let message = requests[3]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap();
    let result: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["data"]["frame_seq"], 2);
    assert_eq!(result["data"]["reused"], false);
    assert!(requests[3].to_string().contains(&encode(1, 2).unwrap()));
    assert!(!requests[3].to_string().contains("Several actions without"));
    assert!(requests[4].to_string().contains("Several actions without"));
}

#[tokio::test]
async fn e2e_14_identical_sample_reuses_pixels_and_advances_review_reference() {
    let mut dev = stationary_device();
    dev.png_frame = Some(|_| picture(1));
    let (out, requests) = play(
        &dev,
        "Inspect the current screen",
        vec![
            call("check", "get_current_screen", json!({})),
            claim(2),
            verified(2),
        ],
        &[0],
    )
    .await;
    assert_terminal(&out, "task_completed");
    let result = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    let data: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    assert_eq!(data["data"]["reused"], true);
    assert_eq!(data["data"]["frame_seq"], 2);
    assert_eq!(image_count(&requests[1]), 1);
    assert!(requests[2].to_string().contains(&picture(1).unwrap()));
}

#[tokio::test]
async fn e2e_14_quiet_tail_cannot_erase_motion_or_reset_streak_on_query() {
    for motion in [true, false] {
        let mut dev = stationary_device();
        dev.frame_ratio = if motion {
            |n| if n % 2 == 1 { 0.0 } else { 1.0 }
        } else {
            |_| 0.0
        };
        dev.png_frame = Some(if motion {
            |n| picture(n / 2 + 1)
        } else {
            |_| picture(1)
        });
        let wait = |id| call(id, "sleep", json!({"ms":15}));
        let mut calls = vec![wait("one"), wait("two")];
        if !motion {
            calls.push(call("read", "get_current_screen", json!({})));
        }
        calls.push(wait("three"));
        calls.push(call(
            "stop",
            "report_stagnation",
            json!({"reason":"end observation"}),
        ));
        let (output, requests) = if motion {
            let (result, _) = tokio::join!(play(&dev, "observe", calls, &[]), async {
                for step in 1..=3 {
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while dev.executed_ops.lock().unwrap().len() < step {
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
            });
            result
        } else {
            play(&dev, "observe", calls, &[2]).await
        };
        assert_terminal(&output, "task_stagnated");
        let last = requests.last().unwrap().to_string();
        assert_eq!(last.contains("Several actions without"), !motion);
        if motion {
            assert!(last.contains("frame_seq=7"));
            assert!(last.contains(&picture(4).unwrap()));
        }
    }
}
