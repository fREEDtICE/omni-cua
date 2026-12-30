use super::*;
use axum::extract::Path as AxumPath;
use axum::http::StatusCode;
use std::sync::{Arc, Mutex};

fn display_route(device: MockRemoteDevice) -> (Router, Arc<Mutex<Vec<Value>>>) {
    display_route_with_pause(device, None)
}

fn display_route_with_pause(
    mut device: MockRemoteDevice,
    pause: Option<Arc<tokio::sync::Notify>>,
) -> (Router, Arc<Mutex<Vec<Value>>>) {
    device.png_frame = Some(|seq| grayscale(&vec![seq as u8; 640 * 400]));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    let router = build_external_device_router(device).route(
        "/node/v1/sessions/{id}/display",
        post(
            move |AxumPath(_id): AxumPath<String>, Json(body): Json<Value>| {
                let seen = Arc::clone(&seen);
                let pause = pause.clone();
                async move {
                    let first = {
                        let mut calls = seen.lock().unwrap();
                        calls.push(body);
                        calls.len() == 1
                    };
                    if first && let Some(pause) = pause {
                        pause.notified().await;
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "id": "display_2",
                            "is_primary": false,
                            "origin": [-1280, 0],
                            "logical_size": [1280, 720],
                            "physical_size": [2560, 1440],
                            "scale_factor": 2.0,
                            "rotation": 0
                        })),
                    )
                }
            },
        ),
    );
    (router, calls)
}

async fn second_managed_session(f: &Fixture, node_url: &str) -> String {
    let api = f.url.rsplit_once("/v1/sessions/").unwrap().0;
    let created: Value = reqwest::Client::new()
        .post(format!("{api}/v1/sessions"))
        .json(&json!({
            "remote_node_url": node_url,
            "model": {
                "model": "unused",
                "provider": "openai_compatible",
                "coord_space": "normalized_1",
                "stream": true,
                "base_url": "http://127.0.0.1:1",
                "image_max_long_edge": 640
            }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    format!(
        "{api}/v1/sessions/{}",
        created["session_id"].as_str().unwrap()
    )
}

#[tokio::test]
async fn e2e_09_managed_http_idle_display_switch_reaches_remote_once() {
    let f = Fixture::start().await;
    let (router, calls) = display_route(MockRemoteDevice::new());
    let (node_url, node_srv) = spawn_http_router(router).await;
    let session = second_managed_session(&f, &node_url).await;
    let response = reqwest::Client::new()
        .post(format!("{session}/display"))
        .json(&json!({ "display_id": "display_2" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["display"]["id"], "display_2");
    assert_eq!(body["display"]["origin"], json!([-1280, 0]));
    assert_eq!(body["display"]["logical_size"], json!([1280, 720]));
    assert_eq!(body["display"]["physical_size"], json!([2560, 1440]));
    assert_eq!(body["display"]["scale_factor"], 2.0);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![json!({ "display_id": "display_2" })]
    );
    let _ = reqwest::Client::new().delete(&session).send().await;
    node_srv.abort();
}

#[tokio::test]
async fn e2e_09_disconnecting_during_display_switch_keeps_session_exclusive() {
    let f = Fixture::start().await;
    let release = Arc::new(tokio::sync::Notify::new());
    let (router, calls) = display_route_with_pause(MockRemoteDevice::new(), Some(release.clone()));
    let (node_url, node_srv) = spawn_http_router(router).await;
    let session = second_managed_session(&f, &node_url).await;
    let url = format!("{session}/display");
    let request = || {
        reqwest::Client::new()
            .post(&url)
            .json(&json!({"display_id":"display_2"}))
    };
    let first = tokio::spawn(request().send());
    timeout(Duration::from_secs(4), async {
        while calls.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    // Other HTTP connections cannot take over while the device is mid-switch.
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(
            request().send().await.unwrap().status(),
            StatusCode::CONFLICT
        );
    }
    assert_eq!(calls.lock().unwrap().len(), 1);
    release.notify_one();
    let display = timeout(Duration::from_secs(4), async {
        loop {
            let reply = request().send().await.unwrap();
            if reply.status() != StatusCode::CONFLICT {
                break reply
                    .error_for_status()
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(display["display"]["origin"], json!([-1280, 0]));
    assert_eq!(calls.lock().unwrap().len(), 2);
    reqwest::Client::new()
        .delete(&session)
        .send()
        .await
        .unwrap();
    node_srv.abort();
}

#[tokio::test]
async fn e2e_09_managed_http_busy_display_switch_is_rejected_without_dispatch() {
    let mut f = Fixture::start().await;
    let (router, calls) = display_route(MockRemoteDevice::new());
    let (node_url, node_srv) = spawn_http_router(router).await;
    let session = second_managed_session(&f, &node_url).await;
    let client = reqwest::Client::new();
    let task_client = client.clone();
    let task_url = format!("{session}/tasks");
    let task = tokio::spawn(async move {
        let response = task_client
            .post(task_url)
            .json(&json!({ "goal": "hold task lock", "timeout_ms": 8000 }))
            .send()
            .await
            .unwrap();
        let _ = response.text().await;
    });
    let (_body, reply) = timeout(Duration::from_secs(4), f.requests.recv())
        .await
        .unwrap()
        .unwrap();
    let response = client
        .post(format!("{session}/display"))
        .json(&json!({ "display_id": "display_2" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    assert!(calls.lock().unwrap().is_empty());
    let _ = client.post(format!("{session}/stop")).send().await;
    drop(reply);
    let _ = timeout(Duration::from_secs(4), task).await;
    let _ = client.delete(&session).send().await;
    node_srv.abort();
}

#[tokio::test]
async fn e2e_08_vision_receives_the_allowed_keys_and_rejects_invalid_commands() {
    for bad in [
        json!({"op":"vision.pointer_move","x":0.5,"y":0.5,"pointer_id":1}),
        json!({"op":"vision.press","key":"back"}),
        json!({"op":"vision.key_combo","keys":["primary","recents"]}),
        json!({"op":"vision.press","key":{"char":"字"}}),
        json!({"op":"vision.press","key":"not_a_key"}),
        json!({"op":"vision.key_combo","keys":["enter","enter"]}),
        json!({"op":"ax.set_value","node_ref":"n1","value":"x"}),
        json!({"op":"vision.drag","from":[0,0],"to":[1,1],"duration_ms":11}),
    ] {
        let mut f = Fixture::start().await;
        let r = f.task("检查允许的输入").await;
        let (_, tx) = f.plan().await;
        let (body, agent) = f.delegate(&tx).await;
        let prompt = body["messages"][0]["content"].as_str().unwrap();
        for rule in [
            "vision.press",
            "\"enter\"",
            "\"arrow_left\"",
            "{\"char\":\"a\"}",
            "distinct",
            "duration_ms",
            "30000",
            "multiple of 10",
        ] {
            assert!(prompt.contains(rule), "missing {rule}");
        }
        assert!(!prompt.contains("ax.set_value"));
        assert!(!prompt.contains("execute_atoms"));
        assert!(!prompt.contains("\"back\"") && !prompt.contains("\"recents\""));
        assert!(prompt.contains("pointer_id must be 0"));
        assert!(prompt.contains("printable ASCII"));
        piece(&agent, &format!("{bad}\n"), Value::Null).await;
        let (ctx, next) = f.plan().await;
        assert_eq!(ctx["tool_result"]["status"], "blocked");
        answer(&next,json!({"tool":"report_task_result","progress":"受阻","arguments":{"status":"blocked","summary":"无法输入","reason":"参数无效","evidence_refs":[ctx["observation"]["evidence_ref"]]}})).await;
        terminal(r, "stagnated").await;
        f.no_write();
    }
}
