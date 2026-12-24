//! E2E-08/13/14/15. Exercise error feedback on the wire and the device boundary.
use super::*;

#[tokio::test]
async fn e2e_08_only_the_new_response_can_resume_after_an_invalid_key() {
    let mut device = MockRemoteDevice::new();
    device.png_frame = Some(|seq| grayscale(&vec![seq as u8; 640 * 400]));
    let mut session = Session::start(device).await;
    let mut response = reqwest::Client::new()
        .post(format!("{}/tasks", session.url))
        .json(&json!({"goal":"输入 alpha，按回车，再输入 beta","max_steps":3,"timeout_ms":6000}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let (_, feed) = session.next().await;
    send(&feed, "#type \"alpha\"\n#press end\n#type \"beta\"\n#end").await;
    let mut bytes = wait_for_usage(&feed, &mut response).await;
    assert!(session.requests.try_recv().is_err());
    assert_eq!(
        *session.device.received.lock().unwrap(),
        vec![json!({"op":"text_input","text":"alpha"})]
    );
    session.device.publish_next_frame();
    feed.send(Ok(Event::default().data("[DONE]")))
        .await
        .unwrap();

    let (body, retry) = session.next().await;
    let history = message_texts(&body).join("\n");
    assert!(history.contains("action_receipts step=1") && history.contains("frame_seq=2"));
    assert!(history.contains("Rejected: #press (key: end)") && !history.contains("#type \"beta\""));
    assert_eq!(image_count(&body), 2);
    send(&retry, "#press enter\n#type \"beta\"\n").await;
    until(&mut response, &mut bytes, 3).await;
    session.device.publish_next_frame();
    finish(&retry, "#end").await;
    let (_, next) = session.next().await;
    finish(&next, "#done \"checked\"\n#end").await;
    let (_, verifier) = session.next().await;
    finish(&verifier, "#verify 3 verified \"two lines\"\n#end").await;
    bytes.extend(response.bytes().await.unwrap());
    let events = assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_completed");
    assert_eq!(events.last().unwrap()["total_steps"], 3);
    let atoms = session.device.received.lock().unwrap();
    assert_eq!(atoms.len(), 5);
    assert_eq!(atoms[0]["text"], "alpha");
    assert_eq!(atoms[1]["key"], "enter");
    assert_eq!(atoms[3]["op"], "key_up");
    assert_eq!(atoms[4]["text"], "beta");
}

#[tokio::test]
async fn e2e_08_invalid_arguments_only_report_safe_labels_and_drop_later_deltas() {
    for (line, code, label) in [
        (r#"#done "   ""#, "INVALID_COMMAND", "#done"),
        (r#"#blocked "\t""#, "INVALID_COMMAND", "#blocked"),
        ("#click 1001 3", "INVALID_COMMAND", "#click"),
        ("#type \"private_argument", "INVALID_COMMAND", "#type"),
        ("#press private_argument", "INVALID_KEY", "#press"),
        ("#hotkey primary+private_argument", "INVALID_KEY", "#hotkey"),
        ("#drag 12 34 56 78 11", "INVALID_GESTURE", "#drag"),
        ("#private_argument", "INVALID_COMMAND", "unknown command"),
    ] {
        let mut session = Session::start(MockRemoteDevice::new()).await;
        let response = session.task().await;
        let (_, feed) = session.next().await;
        send(&feed, &format!("{line}\n")).await;
        finish(&feed, "#type \"discarded_tail\"\n#end").await;
        let (body, retry) = session.next().await;
        let text = message_texts(&body).join("\n");
        assert!(
            text.contains(&format!(
                "ERROR: {code}\nRejected: {label}\nExecuted: 0 commands this turn."
            )),
            "{line}"
        );
        assert!(!text.contains("private_argument") && !text.contains("discarded_tail"));
        finish(&retry, "#blocked \"no safe action\"\n#end").await;
        assert_terminal(&response.text().await.unwrap(), "task_stagnated");
        assert!(session.device.received.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn e2e_13_15_timeout_or_device_disconnect_during_rejection_never_retries() {
    for disconnect in [true, false] {
        let mut session = Session::start(MockRemoteDevice::new()).await;
        let mut response = reqwest::Client::new()
            .post(format!("{}/tasks", session.url))
            .json(&json!({"goal":"input alpha","timeout_ms":if disconnect {5000} else {1000}}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let (_, feed) = session.next().await;
        send(&feed, "#press end\n#type \"discarded_tail\"\n").await;
        let mut bytes = wait_for_usage(&feed, &mut response).await;
        if disconnect {
            session.device.end_stream.notify_one();
        }
        // No [DONE]. A pending syntax error must not bypass a hard stop.
        bytes.extend(
            timeout(Duration::from_secs(3), response.bytes())
                .await
                .unwrap()
                .unwrap(),
        );
        let events = assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_failed");
        let last = events.last().unwrap();
        if disconnect {
            assert_eq!(last["error_code"], "DEVICE_DISCONNECTED");
        } else {
            assert!(last["reason"].as_str().unwrap().contains("timeout_ms"));
        }
        assert!(session.requests.try_recv().is_err());
        assert!(session.device.received.lock().unwrap().is_empty());
    }
}
