//! E2E-01/08/16. Capture the real DeepSeek request on loopback, without a key.
use super::*;

fn sample(seq: u64) -> Option<String> {
    rgb(seq, 640, 400)
}

fn rgb(seq: u64, width: u32, height: u32) -> Option<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let mut pixels = vec![255; (width * height * 3) as usize];
    let x = if seq == 1 { 160 } else { 480 };
    let color = if seq == 1 { [255, 0, 0] } else { [0, 0, 255] };
    for row in 97..104 {
        let i = (row * width as usize + x) * 3;
        pixels[i..i + 3].copy_from_slice(&color);
    }
    let mut bytes = vec![];
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&pixels)
        .unwrap();
    Some(STANDARD.encode(bytes))
}

fn check_frames(body: &Value, count: usize) {
    let frames = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["content"].is_array())
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), count);
    for (i, message) in frames.into_iter().enumerate() {
        let seq = i as u64 + 1;
        let parts = &message["content"];
        assert_eq!(message["role"], "user");
        assert_eq!(parts[0]["type"], "text");
        let line = parts[0]["text"].as_str().unwrap().lines().next().unwrap();
        let packet: Value =
            serde_json::from_str(line.strip_prefix("frame_delta: ").unwrap()).unwrap();
        assert_eq!(packet["frame_seq"], seq);
        assert_eq!(packet["width"], 640);
        assert_eq!(packet["height"], 400);
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(
            parts[1]["image_url"]["url"],
            format!("data:image/png;base64,{}", sample(seq).unwrap())
        );
    }
}

async fn deepseek_request(config: Value) -> (Session, reqwest::Response, Value, Feed) {
    let mut device = MockRemoteDevice::new();
    device.png_frame = Some(sample);
    let mut session = Session::with_context(device, config).await;
    let response = session.task().await;
    let (first, feed) = session.next().await;
    assert_eq!(first["model"], "deepseek-flash");
    assert_eq!(first["stream"], true);
    assert_eq!(first["messages"][0]["role"], "system");
    (session, response, first, feed)
}

#[tokio::test]
async fn e2e_16_json_retains_explicit_thousandths() {
    let (mut session, response, first, feed) = deepseek_request(
        json!({"provider":"deepseek","model":"deepseek-flash","playbook":false,"coord_space":"normalized_1000"}),
    ).await;
    let device: Value =
        serde_json::from_str(first["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(device["coordinates"], "normalized1000");
    finish(
        &feed,
        r#"{"op":"pointer_move","x":250,"y":750,"pointer_id":0}"#,
    )
    .await;
    let (_, feed) = session.next().await;
    finish(&feed, r#"{"stagnated":"stop"}"#).await;
    assert_terminal(&response.text().await.unwrap(), "task_stagnated");
    let received = session.device.received.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0]["x"], 0.25);
    assert_eq!(received[0]["y"], 0.75);
}

#[tokio::test]
async fn e2e_16_deepseek_preserves_frame_bytes_order_and_normalized_drag() {
    let (mut session, mut response, first, feed) =
        deepseek_request(json!({"provider":"deepseek","model":"deepseek-flash"})).await;
    let device: Value =
        serde_json::from_str(first["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(device["coordinates"], "pixel_resized");
    let prompt = first["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("screenshot pixels") && !prompt.contains("0..1000"));
    assert_eq!(first["messages"][2]["content"], "输入三行");
    check_frames(&first, 1);
    send(&feed, "#drag 160 100 480 100 100\n").await;
    let mut bytes = vec![];
    until(&mut response, &mut bytes, 1).await;
    session.device.publish_next_frame();
    finish(&feed, "#end").await;
    let (next, feed) = session.next().await;
    assert!(
        next["messages"]
            .as_array()
            .unwrap()
            .starts_with(first["messages"].as_array().unwrap())
    );
    check_frames(&next, 2);
    finish(&feed, "#done \"claim\"\n#end").await;
    let (verify, feed) = session.next().await;
    check_frames(&verify, 2);
    finish(&feed, "#verify 2 verified \"checked\"\n#end").await;
    bytes.extend(response.bytes().await.unwrap());
    assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_completed");
    let received = session.device.received.lock().unwrap();
    let moves = received
        .iter()
        .filter(|op| op["op"] == "pointer_move")
        .collect::<Vec<_>>();
    assert_eq!(moves.first().unwrap()["x"], 0.25);
    assert_eq!(moves.last().unwrap()["x"], 0.75);
    assert!(moves.iter().all(|op| op["y"] == 0.25));
}

#[tokio::test]
async fn e2e_16_pixels_follow_the_live_frame_after_resize_and_recall() {
    fn size(seq: u64) -> (u32, u32) {
        if seq == 1 { (640, 400) } else { (1280, 831) }
    }
    let mut device = MockRemoteDevice::new();
    device.frame_size = size;
    device.png_frame = Some(|seq| {
        let (w, h) = size(seq);
        rgb(seq, w, h)
    });
    let mut session = Session::with_context(
        device,
        json!({"image_max_long_edge":1280,"max_context_images":2}),
    )
    .await;
    let mut response = session.task().await;
    let (_, feed) = session.next().await;
    send(&feed, "#move 320 200\n").await;
    let mut bytes = vec![];
    until(&mut response, &mut bytes, 1).await;
    session.device.publish_next_frame();
    finish(&feed, "#end").await;
    let (_, feed) = session.next().await;
    finish(&feed, "#recall 1\n#end").await;
    let (body, feed) = session.next().await;
    assert!(
        message_texts(&body)
            .iter()
            .any(|msg| msg.starts_with("Historical observation only"))
    );
    // The remote profile and recalled frame are still 640x400. The live image is 1280x831.
    assert_eq!(image_count(&body), 2);
    let live = body["messages"].as_array().unwrap().last().unwrap();
    let label = live["content"][0]["text"].as_str().unwrap();
    assert!(
        label.contains("\"width\":1280") && label.contains("\"height\":831"),
        "{label}"
    );
    assert_eq!(
        live["content"][1]["image_url"]["url"],
        format!("data:image/png;base64,{}", rgb(2, 1280, 831).unwrap())
    );
    finish(&feed, "#click 1280 20\n#click 2 2\n#end").await;
    let (retry, feed) = session.next().await;
    let error = message_texts(&retry).pop().unwrap();
    assert!(error.contains("INVALID_COMMAND") && error.contains("X < width"));
    finish(&feed, "#drag 396 469 739 831 800\n#press enter\n#end").await;
    let (retry, feed) = session.next().await;
    let error = message_texts(&retry).pop().unwrap();
    assert!(error.contains("INVALID_GESTURE") && error.contains("Y < height"));
    assert_eq!(session.device.received.lock().unwrap().len(), 1);
    send(&feed, "#click 1279 830\n#drag 396 469 739 469 800\n").await;
    until(&mut response, &mut bytes, 3).await;
    session.device.publish_next_frame();
    finish(&feed, "#end").await;
    let (_, feed) = session.next().await;
    finish(&feed, "#blocked \"stop\"\n#end").await;
    bytes.extend(response.bytes().await.unwrap());
    assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_stagnated");
    let received = session.device.received.lock().unwrap();
    let moves = received
        .iter()
        .filter(|op| op["op"] == "pointer_move")
        .collect::<Vec<_>>();
    assert_eq!(moves.len(), 83);
    for (i, x, y) in [
        (0, 0.5, 0.5),
        (1, 1279. / 1280., 830. / 831.),
        (2, 396. / 1280., 469. / 831.),
        (82, 739. / 1280., 469. / 831.),
    ] {
        assert!((moves[i]["x"].as_f64().unwrap() - x).abs() < 1e-6);
        assert!((moves[i]["y"].as_f64().unwrap() - y).abs() < 1e-6);
    }
}

#[tokio::test]
async fn e2e_16_mismatched_png_and_packet_fail_before_playbook_inference() {
    let mut dev = MockRemoteDevice::new();
    dev.frame_size = |_| (640, 401);
    dev.png_frame = Some(sample);
    let mut session = Session::start(dev).await;
    let wire = session.task().await.text().await.unwrap();
    assert_terminal(&wire, "task_failed");
    assert!(wire.contains("invalid image dimensions"));
    assert!(session.requests.try_recv().is_err());
    assert!(session.device.received.lock().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_01_16_playbook_repairs_scroll_and_arrow_without_replaying_input() {
    let mut session = Session::start(MockRemoteDevice::new()).await;
    let mut response = session.task().await;
    let (first, feed) = session.next().await;
    let manual = first["messages"][0]["content"].as_str().unwrap();
    assert!(manual.contains("#end exactly once") && manual.contains("never between commands"));
    assert!(manual.contains("#scroll 0 -600") && manual.contains("macOS"));
    assert!(manual.contains("screenshot width") && manual.contains("screenshot height"));
    assert!(manual.contains("thumb") && manual.contains("both axes"));
    finish(&feed, "#scroll 400 500 0 -600\n#click 1 1\n#end").await;
    let (retry, feed) = session.next().await;
    let error = message_texts(&retry).pop().unwrap();
    assert!(
        error.contains("INVALID_COMMAND")
            && error.contains("#scroll DX DY")
            && error.contains("#scroll 0 -600")
    );
    finish(&feed, "#press right\n#click 1 1\n#end").await;
    let (retry, feed) = session.next().await;
    let error = message_texts(&retry).pop().unwrap();
    assert!(error.contains("INVALID_KEY") && error.contains("arrow_right"));
    assert!(session.device.received.lock().unwrap().is_empty());
    send(&feed, "#scroll 0 -600\n#press arrow_right\n").await;
    let mut bytes = vec![];
    until(&mut response, &mut bytes, 2).await;
    session.device.publish_next_frame();
    finish(&feed, "#end").await;
    let (_, feed) = session.next().await;
    finish(&feed, "#blocked \"stop\"\n#end").await;
    bytes.extend(response.bytes().await.unwrap());
    assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_stagnated");
    let ops = session.device.received.lock().unwrap();
    assert_eq!(
        *ops,
        [
            json!({"op":"wheel","dx":0,"dy":-600}),
            json!({"op":"key_down","key":"arrow_right"}),
            json!({"op":"sleep","ms":20}),
            json!({"op":"key_up","key":"arrow_right"}),
        ]
    );
}
