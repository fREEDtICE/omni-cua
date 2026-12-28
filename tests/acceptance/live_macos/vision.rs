//! Real local VLM tests. No screenshots leave loopback.
use super::*;
use crate::e2e_harness::spawn_http_router;
use axum::{Router, extract::DefaultBodyLimit, routing::post};

const OLLAMA: &str = "http://127.0.0.1:11434/v1/chat/completions";

fn selected_model() -> String {
    std::env::var("OMNI_CUA_OLLAMA_MODEL")
        .ok()
        .filter(|name| !name.trim().is_empty())
        .expect("Set OMNI_CUA_OLLAMA_MODEL to an installed local vision model")
}

#[tokio::test]
async fn live_e2e_19_20_21_22_screen_and_local_vision() {
    let model_name = selected_model();
    let _idle = DESKTOP.lock().await;
    let mut c = Canvas::start();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, observer) = spawn_http_router(
        Router::new()
            .route(
                "/v1/chat/completions",
                post(move |body: axum::body::Bytes| {
                    let tx = tx.clone();
                    async move {
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        let outcomes = message_texts(&request)
                            .into_iter()
                            .filter(|s| s.starts_with("task_outcome(completed):"))
                            .collect::<Vec<_>>();
                        tx.send((screen_color(&request), image_count(&request), outcomes))
                            .unwrap();
                        let response = ollama().body(body).send().await.unwrap();
                        axum::response::Response::builder()
                            .status(response.status())
                            .header("content-type", "text/event-stream")
                            .body(axum::body::Body::from_stream(response.bytes_stream()))
                            .unwrap()
                    }
                }),
            )
            .layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
    )
    .await;
    let model = json!({"provider":"openai_compatible","model":model_name,
        "base_url":format!("{url}/v1"),"coord_space":"normalized_1",
        "image_max_long_edge":1280,"stream":true,"request_timeout_secs":60,
        "max_context_images":2,"keep_recent_images":1,"compaction_mode":"deterministic",
        "extra_body":{"temperature":0,"max_tokens":256,"reasoning_effort":"none",
        "response_format":{"type":"json_schema","json_schema":{"name":"observe","schema":{
            "type":"object","additionalProperties":false,"properties":{
                "done":{"type":"boolean","enum":[true]},
                "summary":{"type":"string","enum":["BLUE","RED"]}},"required":["done","summary"]}}}}});
    let d = Desktop::open(false, model).await;
    let goal = "Inspect the last image only. What color fills the background? Check your answer by reading the huge white word in the center. Return that exact uppercase word in summary. Output only JSON.";
    let status_url = format!("{}/status", d.url);
    let steer_url = format!("{}/steer", d.url);
    let task = |mode: &str, question: &str| {
        d.client.post(format!("{}/tasks", d.url)).json(&json!({
            "goal":question,"context_mode":mode,"dry_run":true,"timeout_ms":30000,"stream_config":{"target_fps":30,"diff_threshold":0.0,"keyframe_ratio_threshold":0.35,"max_long_edge":1280}
        }))
    };
    for (i, color) in ["blue", "blue", "red", "red"].into_iter().enumerate() {
        assert_eq!(c.read(color)["visible"], true);
        tokio::time::sleep(Duration::from_millis(350)).await;
        c.state();
        let question = format!("Observation {}. {goal}", i + 1);
        let response = task(if i == 3 { "fresh" } else { "continue" }, &question)
            .send()
            .await
            .unwrap();
        let sse = response.text().await.unwrap();
        check_model_failure(&sse);
        let events = assert_terminal(&sse, "task_completed");
        let end = events.last().unwrap();
        eprintln!(
            "vision frame {:?}",
            events
                .iter()
                .find(|e| e["event"] == "frame_delta")
                .map(|f| (&f["frame_seq"], &f["changed_ratio"]))
        );
        let (sent_color, images, previous) = rx.try_recv().unwrap();
        assert_eq!(sent_color, color);
        assert_eq!(images, [1, 2, 1, 1][i]);
        assert_eq!(previous.len(), [0, 1, 2, 0][i]);
        assert!(previous.iter().all(|s| s.ends_with("BLUE")));
        assert_eq!(end["summary"], color.to_uppercase());
        assert_eq!(end["total_steps"], 0);
        assert!(events.iter().any(|e| e["event"] == "frame_delta"));
        let status: Value = d
            .client
            .get(&status_url)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["completed_tasks"], i + 1);
        assert_eq!(status["images_in_memory"], [1, 2, 1, 1][i]);
        if i == 2 {
            assert!(status["compaction_count"].as_u64().unwrap() >= 1);
        }
        eprintln!("Ollama vision turn {}: {color}", i + 1);
    }
    assert!(rx.try_recv().is_err());
    let response = task("fresh", goal).send().await.unwrap();
    for mode in ["steer_amend", "preempt_reset", "add_subgoal", "enqueue"] {
        d.client
            .post(&steer_url)
            .json(&json!({"mode":mode,"instruction":goal}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let sse = response.text().await.unwrap();
    check_model_failure(&sse);
    assert_terminal(&sse, "task_completed");
    let status: Value = d
        .client
        .get(&status_url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["completed_tasks"], 6);
    assert_eq!(status["pending_queue_len"], 0);
    d.close().await;
    observer.abort();
    assert_eq!(
        Client::new().get(status_url).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}

fn check_model_failure(stream: &str) {
    for event in stream.lines().filter_map(|line| line.strip_prefix("data:")) {
        let data: Value = serde_json::from_str(event).unwrap();
        if data["event"] == "task_failed" {
            panic!("vision task failed: {}", data["reason"]);
        }
    }
}

// Inspect the actual model-bound PNG in memory. Forward the request and response unchanged.
fn screen_color(request: &Value) -> &'static str {
    use base64::Engine as _;

    let last = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find_map(|msg| msg["content"][1]["image_url"]["url"].as_str())
        .unwrap();
    let png = base64::engine::general_purpose::STANDARD
        .decode(last.strip_prefix("data:image/png;base64,").unwrap())
        .unwrap();
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .unwrap();
    let mut pixels = vec![
        0;
        decoder
            .output_buffer_size()
            .expect("PNG output size must fit in memory")
    ];
    decoder.next_frame(&mut pixels).unwrap();
    let red = pixels
        .chunks_exact(3)
        .filter(|rgb| rgb[0] > 200 && rgb[2] < 100)
        .count();
    let blue = pixels
        .chunks_exact(3)
        .filter(|rgb| rgb[2] > 150 && rgb[0] < 100)
        .count();
    eprintln!(
        "outbound PNG red {}% blue {}%",
        300 * red / pixels.len(),
        300 * blue / pixels.len()
    );
    if red > pixels.len() / 5 {
        "red"
    } else if blue > pixels.len() / 5 {
        "blue"
    } else {
        panic!("canvas obscured");
    }
}

fn ollama() -> reqwest::RequestBuilder {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap()
        .post(OLLAMA)
        .header("content-type", "application/json")
}

// Real Ollama responses only. Restrict the first turn to typing one of two words,
// then accept only a completion. Never forward arbitrary model output to the desktop.
#[tokio::test]
async fn live_e2e_08_16_vision_to_native_text() {
    use tokio::sync::{mpsc, oneshot};
    let model_name = selected_model();
    let _idle = DESKTOP.lock().await;
    let mut canvas = Canvas::start();
    let (tx, mut rx) = mpsc::channel::<(Value, oneshot::Sender<Value>)>(1);
    let (url, relay) = spawn_http_router(
        Router::new()
            .route(
                "/v1/chat/completions",
                post(move |axum::Json(body): axum::Json<Value>| {
                    let tx = tx.clone();
                    async move {
                        let (reply, response) = oneshot::channel();
                        tx.send((body, reply)).await.unwrap();
                        axum::Json(response.await.unwrap())
                    }
                }),
            )
            .layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
    )
    .await;
    let model = json!({"provider":"openai_compatible","model":model_name,
        "base_url":format!("{url}/v1"),"coord_space":"normalized_1","stream":false,
        "image_max_long_edge":1280,"request_timeout_secs":60,
        "extra_body":{"temperature":0,"max_tokens":256,"reasoning_effort":"none"}});
    let d = Desktop::open(true, model).await;
    canvas.read("blue");
    tokio::time::sleep(Duration::from_millis(350)).await;
    let task=d.client.post(format!("{}/tasks",d.url)).json(&json!({
        "goal":"Read the large white word. Type the exact uppercase word once using text_input. After the receipt, report completion.",
        "max_steps":2, "timeout_ms":60000,
        "stream_config":{"target_fps":30,"diff_threshold":0.0,"keyframe_ratio_threshold":0.35,"max_long_edge":1280}
    })).send().await.unwrap().error_for_status().unwrap();
    for step in 0..2 {
        let (mut request, reply) = tokio::time::timeout(Duration::from_secs(6), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(screen_color(&request), "blue");
        let schema = if step == 0 {
            json!({"type":"object","properties":{"op":{"type":"string","enum":["text_input"]},
                "text":{"type":"string","enum":["RED","BLUE"]}},"required":["op","text"],"additionalProperties":false})
        } else {
            assert!(
                message_texts(&request)
                    .iter()
                    .any(|s| s.contains("action_receipts step=1"))
            );
            assert_eq!(canvas.state()["text"], "BLUE");
            json!({"type":"object","properties":{"done":{"type":"boolean","enum":[true]}},"required":["done"],"additionalProperties":false})
        };
        request["response_format"] =
            json!({"type":"json_schema","json_schema":{"name":"canvas","schema":schema}});
        let response: Value = ollama()
            .json(&request)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let choices = response["choices"].as_array().unwrap();
        assert_eq!(choices.len(), 1);
        let output: Value =
            serde_json::from_str(choices[0]["message"]["content"].as_str().unwrap()).unwrap();
        if step == 0 {
            assert_eq!(output, json!({"op":"text_input","text":"BLUE"}));
            assert_eq!(canvas.state()["text"], "");
        } else {
            assert_eq!(output, json!({"done":true}));
        }
        assert!(reply.send(response).is_ok());
    }
    let events = assert_terminal(&task.text().await.unwrap(), "task_completed");
    let actions: Vec<_> = events
        .iter()
        .filter(|e| e["event"] == "action_executed")
        .collect();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["receipts"][0]["op"], "text_input");
    assert_eq!(actions[0]["receipts"][0]["ok"], true);
    assert_eq!(canvas.state()["text"], "BLUE");
    d.close().await;
    relay.abort();
}
