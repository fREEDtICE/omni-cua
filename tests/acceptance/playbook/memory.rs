//! E2E-08/14/19/20. Playbook history is read-only and cannot move the live frame.
use super::*;

fn pictures(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| {
            m["content"][1]["image_url"]["url"]
                .as_str()
                .map(str::to_owned)
        })
        .collect()
}

#[tokio::test]
async fn e2e_08_actor_and_verifier_recall_with_live_frame_pinned() {
    let mut device = MockRemoteDevice::new();
    device.png_frame = Some(|seq| grayscale(&vec![seq as u8; 640 * 400]));
    let mut session = Session::start(device).await;
    let mut response = session.task().await;
    let (first, feed) = session.next().await;
    send(&feed, "#press enter\n").await;
    let mut bytes = vec![];
    until(&mut response, &mut bytes, 1).await;
    session.device.publish_next_frame();
    finish(&feed, "#end").await;
    let (live, feed) = session.next().await;
    let current = pictures(&live).pop().unwrap();
    let old = pictures(&first).pop().unwrap();
    assert_ne!(current, old);
    send(&feed, "#history\n#click 1 1\n").await;
    let (index, feed) = session.next().await;
    let text = message_texts(&index).pop().unwrap();
    assert!(
        text.contains("frame_seq") && text.contains("ts_ms") && text.contains("enter"),
        "{text}"
    );
    send(&feed, "#recall 1\n#type \"discarded\"\n").await;
    let (actor, feed) = session.next().await;
    assert!(pictures(&actor).ends_with(&[old.clone(), current.clone()]));
    finish(&feed, "#done \"private claim\"\n#end").await;
    let (verify, feed) = session.next().await;
    assert!(!verify.to_string().contains("private claim"));
    let shared = &actor["messages"].as_array().unwrap()[2..];
    assert!(verify["messages"].as_array().unwrap()[2..].starts_with(shared));
    finish(&feed, "#history\n#end").await;
    let (index, feed) = session.next().await;
    assert!(message_texts(&index).last().unwrap().contains("ts_ms"));
    finish(&feed, "#recall 1\n#end").await;
    let (again, feed) = session.next().await;
    assert!(pictures(&again).ends_with(&[old, current]));
    let live = again["messages"].as_array().unwrap().last().unwrap();
    let label = live["content"][0]["text"].as_str().unwrap();
    assert!(
        label.contains("\"width\":640") && label.contains("\"height\":400"),
        "{label}"
    );
    finish(&feed, "#verify 2 verified \"live\"\n#end").await;
    bytes.extend(response.bytes().await.unwrap());
    let events = assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_completed");
    assert_eq!(events.last().unwrap()["total_steps"], 1);
    assert_eq!(session.device.received.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn e2e_19_continue_can_recall_but_fresh_discards_old_ids() {
    let mut s = Session::start(MockRemoteDevice::new()).await;
    let response = s.task().await;
    let (_, feed) = s.next().await;
    finish(&feed, "#blocked \"cannot proceed\"\n#end").await;
    assert_terminal(&response.text().await.unwrap(), "task_stagnated");
    for mode in ["continue", "fresh"] {
        let res = reqwest::Client::new()
            .post(format!("{}/tasks", s.url))
            .json(&json!({"goal":"recall first observation","context_mode":mode,"timeout_ms":5000}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let (_, feed) = s.next().await;
        send(&feed, "#recall 1\n").await;
        let (body, feed) = s.next().await;
        let messages = message_texts(&body);
        if mode == "continue" {
            assert!(
                messages
                    .iter()
                    .any(|m| m.starts_with("Historical observation only"))
            );
        } else {
            assert!(messages.last().unwrap().starts_with("FRAME_UNAVAILABLE"));
            assert_eq!(image_count(&body), 1);
        }
        finish(&feed, "#blocked \"end of test\"\n#end").await;
        assert_terminal(&res.text().await.unwrap(), "task_stagnated");
    }
}

#[tokio::test]
async fn e2e_21_preempt_revokes_old_frame_even_on_unchanged_screen() {
    let mut s = Session::start(MockRemoteDevice::new()).await;
    let res = s.task().await;
    let (_, old) = s.next().await;
    reqwest::Client::new()
        .post(format!("{}/steer", s.url))
        .json(&json!({"instruction":"inspect new task","mode":"preempt_reset"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let (_, next) = s.next().await;
    drop(old);
    send(&next, "#recall 1\n").await;
    let (after, feed) = s.next().await;
    assert!(
        message_texts(&after)
            .last()
            .unwrap()
            .contains("FRAME_UNAVAILABLE")
    );
    assert_eq!(image_count(&after), 1);
    finish(&feed, "#blocked \"stopped\"\n#end").await;
    assert_terminal(&res.text().await.unwrap(), "task_stagnated");
}

#[tokio::test]
async fn e2e_20_offloaded_frame_is_restored_without_changing_the_current_observation() {
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(|seq| grayscale(&vec![seq as u8; 640 * 400]));
    let mut s =
        Session::with_context(dev, json!({"max_context_images":2,"keep_recent_images":1})).await;
    let mut res = s.task().await;
    let mut wire = vec![];
    let (first, mut feed) = s.next().await;
    let old = pictures(&first).pop().unwrap();
    for step in 1..=2 {
        send(&feed, "#type \"sample-private\"\n").await;
        until(&mut res, &mut wire, step).await;
        s.device.publish_next_frame();
        finish(&feed, "#end").await;
        let (next, f) = s.next().await;
        feed = f;
        if step == 2 {
            assert_eq!(image_count(&next), 1);
            assert!(!pictures(&next).contains(&old));
        }
    }
    send(&feed, "#history\n").await;
    let (history, feed) = s.next().await;
    assert!(
        !message_texts(&history)
            .last()
            .unwrap()
            .contains("sample-private")
    );
    send(&feed, "#recall 1\n").await;
    let (replay, feed) = s.next().await;
    let current = pictures(&history).pop().unwrap();
    assert_eq!(pictures(&replay), [old, current]);
    finish(&feed, "#done \"ready\"\n#end").await;
    let (_, feed) = s.next().await;
    finish(&feed, "#verify 1 verified \"old is ineligible\"\n#end").await;
    wire.extend(res.bytes().await.unwrap());
    assert_terminal(std::str::from_utf8(&wire).unwrap(), "task_failed");
}

#[tokio::test]
async fn e2e_14_read_only_reformat_once_after_clean_eof_never_replays_actions() {
    let mut s = Session::start(MockRemoteDevice::new()).await;
    let res = s.task().await;
    let (_, feed) = s.next().await;
    finish(&feed, "#done \"claim\"\n#end").await;
    let (_, feed) = s.next().await;
    finish(&feed, "#verify 1 verified \"checked\"").await;
    let (retry, feed) = s.next().await;
    assert!(
        message_texts(&retry)
            .last()
            .unwrap()
            .contains("Missing newline")
    );
    finish(&feed, "#verify 1 verified \"checked\"\n#end").await;
    assert_terminal(&res.text().await.unwrap(), "task_completed");
    assert!(s.device.received.lock().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_14_mixed_memory_and_write_response_is_not_a_read_only_verdict() {
    let mut s = Session::start(MockRemoteDevice::new()).await;
    let res = s.task().await;
    let (_, feed) = s.next().await;
    finish(&feed, "#done \"claim\"\n#end").await;
    let (_, feed) = s.next().await;
    finish(&feed, "#recall 1\n#click 100 100\n#end").await;
    assert_terminal(&res.text().await.unwrap(), "task_failed");
    assert!(s.device.received.lock().unwrap().is_empty());
}

fn archives(parent: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(parent)
        .unwrap()
        .flat_map(|entry| std::fs::read_dir(entry.unwrap().path()).unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|p| p.is_dir())
        .collect()
}

async fn session_on(parent: &std::path::Path) -> Session {
    Session::configured(
        MockRemoteDevice::new(),
        json!({}),
        &[("OMNI_CUA_MEMORY_DIR", parent.to_str().unwrap())],
    )
    .await
}

#[tokio::test]
async fn e2e_19_disk_cleanup_handles_concurrent_runtime_crash_and_delete() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let parent =
        std::env::temp_dir().join(format!("omni-memory-test-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&parent).unwrap();
    let mut a = session_on(&parent).await;
    let _a_response = a.task().await;
    let (_, feed) = a.next().await;
    send(&feed, "#history\n").await;
    let (_, _active) = a.next().await;
    let dirs = archives(&parent);
    assert_eq!(dirs.len(), 1);
    assert!(dirs[0].join("1.img").is_file());
    let mut b = session_on(&parent).await;
    let b_response = b.task().await;
    let (_, feed) = b.next().await;
    send(&feed, "#history\n").await;
    let (_, feed) = b.next().await;
    assert_eq!(archives(&parent).len(), 2);
    assert!(dirs[0].join("1.img").is_file());
    drop(a);
    finish(&feed, "#blocked \"test\"\n#end").await;
    assert_terminal(&b_response.text().await.unwrap(), "task_stagnated");
    let mut c = session_on(&parent).await;
    let _current = c.task().await;
    let (_, feed) = c.next().await;
    send(&feed, "#history\n").await;
    let (_, _waiting) = c.next().await;
    assert!(!dirs[0].exists());
    assert_eq!(archives(&parent).len(), 2);
    for s in [&b, &c] {
        reqwest::Client::new()
            .delete(&s.url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    assert!(archives(&parent).is_empty());
    drop((b, c));
    std::fs::remove_dir_all(parent).unwrap();
}

#[tokio::test]
async fn e2e_14_unknown_allows_evidence_only_and_unmet_has_one_recheck() {
    for verdict in ["unknown", "unmet"] {
        let mut s = Session::start(MockRemoteDevice::new()).await;
        let res = s.task().await;
        let (_, feed) = s.next().await;
        finish(&feed, "#done \"claim\"\n#end").await;
        let (_, feed) = s.next().await;
        let report = format!("#verify 1 {verdict} \"no proof\"\n#end");
        finish(&feed, &report).await;
        let (body, feed) = s.next().await;
        assert!(message_texts(&body).last().unwrap().contains("no proof"));
        if verdict == "unknown" {
            send(&feed, "#type \"forbidden\"\n").await;
        } else {
            send(&feed, "#history\n").await;
            let (_, feed) = s.next().await;
            finish(&feed, "#done \"claim\"\n#end").await;
            let (again, feed) = s.next().await;
            assert!(!again.to_string().contains("no proof"));
            finish(&feed, &report).await;
        }
        let events = assert_terminal(&res.text().await.unwrap(), "task_failed");
        let reason = events.last().unwrap()["reason"].as_str().unwrap();
        assert!(reason.contains(if verdict == "unknown" {
            "read-only evidence"
        } else {
            "unmet requirement"
        }));
        assert!(s.device.received.lock().unwrap().is_empty());
        assert!(s.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn e2e_14_screen_change_during_review_never_reopens_actor_writes() {
    for verdict in ["unknown", "unmet", "verified"] {
        let mut s = Session::start(MockRemoteDevice::new()).await;
        let res = s.task().await;
        let (_, actor) = s.next().await;
        finish(&actor, "#done \"claim\"\n#end").await;
        let (_, verifier) = s.next().await;
        s.device.publish_next_frame();
        tokio::time::sleep(Duration::from_millis(100)).await;
        finish(
            &verifier,
            &format!("#verify 1 {verdict} \"frame one\"\n#end"),
        )
        .await;
        let body = tokio::select! {
            body = res.text() => body.unwrap(),
            _ = s.next() => panic!("stale {verdict} reopened the actor"),
        };
        let events = assert_terminal(&body, "task_failed");
        assert!(
            events.last().unwrap()["reason"]
                .as_str()
                .unwrap()
                .contains("stale")
        );
        assert!(s.device.received.lock().unwrap().is_empty());
        assert!(s.requests.try_recv().is_err());
    }
}
