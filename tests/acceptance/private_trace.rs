//! E2E-08/12. Observe a real server at both HTTP boundaries.
use crate::e2e_harness::*;
use axum::{Router, response::IntoResponse, routing::post};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

fn children(root: &Path) -> Vec<PathBuf> {
    let mut dirs = fs::read_dir(root)
        .unwrap()
        .map(|d| d.unwrap().path())
        .collect::<Vec<_>>();
    dirs.sort();
    dirs
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_trace_matches_wire_and_isolates_tasks() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let secret = format!("synthetic-{nonce}");
    let root = std::env::temp_dir().join(format!("omni-wire-{nonce}"));
    let (node, node_handle) =
        spawn_http_router(build_external_device_router(MockRemoteDevice::new())).await;
    let incoming = Arc::new(Mutex::new(Vec::new()));
    let seen = incoming.clone();
    let chunk =
        json!({"choices":[{"delta":{"content":"{\"done\":true,\"summary\":\"observed\"}"}}]});
    let payload = format!("data: {chunk}\n\ndata: [DONE]\n\n");
    let data = payload.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: axum::http::HeaderMap, body: String| {
            let mut seen = seen.lock().unwrap();
            seen.push(body);
            let n = seen.len();
            let data = data.clone();
            async move {
                let encoded = headers["authorization"]
                    .to_str()
                    .unwrap()
                    .strip_prefix("Bearer ")
                    .unwrap()
                    .replace('-', r"\u002d");
                match n {
                    7 => {
                        let a = json!({"choices":[{"delta":{"content":"synthetic-"}}]});
                        let b = json!({"choices":[{"delta":{"content":nonce.to_string()}}]});
                        (
                            axum::http::StatusCode::BAD_REQUEST,
                            format!("data: {a}\n\ndata: {b}\n\n"),
                        )
                            .into_response()
                    }
                    6 => {
                        let (tx, rx) = tokio::sync::mpsc::channel(2);
                        tokio::spawn(async move {
                            let _ = tx.send(Ok("prefix")).await;
                            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                            let _ = tx.send(Err(std::io::Error::other("cut"))).await;
                        });
                        let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
                        (
                            axum::http::StatusCode::BAD_REQUEST,
                            axum::body::Body::from_stream(stream),
                        )
                            .into_response()
                    }
                    4 => {
                        let action = format!(r#"{{"done":true,"summary":"{encoded}"}}"#);
                        let event = json!({"choices":[{"delta":{"content":action}}]});
                        format!("data: {event}\n\ndata: [DONE]\n\n").into_response()
                    }
                    5 => (
                        axum::http::StatusCode::BAD_REQUEST,
                        format!(r#"{{"error":"{encoded}"}}"#),
                    )
                        .into_response(),
                    1 => data.into_response(),
                    2 => (
                        axum::http::StatusCode::BAD_REQUEST,
                        headers["authorization"].to_str().unwrap().to_owned(),
                    )
                        .into_response(),
                    _ => "data: {\"choices\":[]}\n\n".into_response(),
                }
            }
        }),
    );
    let (model, model_handle) = spawn_http_router(router).await;
    let (api, _child) = spawn_with_env(
        None,
        &[
            ("OMNI_CUA_TRACE_DIR", root.to_str().unwrap()),
            ("TEST_WIRE_KEY", &secret),
        ],
    );
    let client = reqwest::Client::new();
    let session:Value=client.post(format!("{api}/v1/sessions")).json(&json!({
        "remote_node_url":node,
        "model":{"provider":"openai_compatible","model":"test","base_url":format!("{model}/v1"),
        "api_key_env":"TEST_WIRE_KEY","coord_space":"normalized_1","image_max_long_edge":640,"stream":true}
    })).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let sid = session["session_id"].as_str().unwrap();
    for (i, goal) in [
        "inspect",
        secret.as_str(),
        "retry",
        "nested",
        "escaped",
        "truncated",
        "fragment",
    ]
    .iter()
    .enumerate()
    {
        let body = client
            .post(format!("{api}/v1/sessions/{sid}/tasks"))
            .json(&json!({"goal":goal,"context_mode":"fresh","timeout_ms":3000}))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let expected = if i == 0 || i == 3 {
            "task_completed"
        } else {
            "task_failed"
        };
        assert_terminal(&body, expected);
        let dirs = children(&root);
        assert_eq!(dirs.len(), i + 1);
        let task = dirs.last().unwrap();
        let events = fs::read_to_string(task.join("events.jsonl")).unwrap();
        assert!(events.contains(expected), "{events}");
        let turn = task.join("turn-001");
        let meta: Value =
            serde_json::from_slice(&fs::read(turn.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta["status"], if i == 1 || i >= 4 { 400 } else { 200 });
        assert_eq!(
            meta["outcome"],
            [
                "complete",
                "http_error",
                "aborted",
                "complete",
                "http_error",
                "aborted",
                "http_error"
            ][i]
        );
        if i == 0 {
            assert!(
                meta["last_chunk_unix_us"]
                    .as_u64()
                    .is_some_and(|v| v >= u64::try_from(nonce / 1000).unwrap())
            );
            assert_eq!(
                fs::read_to_string(turn.join("request.json")).unwrap(),
                incoming.lock().unwrap()[0]
            );
            assert_eq!(
                fs::read_to_string(turn.join("response.sse")).unwrap(),
                payload
            );
            assert_eq!(
                meta["chunks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v[1].as_u64().unwrap())
                    .sum::<u64>(),
                payload.len() as u64
            );
        }
        if i == 1 {
            assert_eq!(meta["request"], "withheld");
            assert_eq!(meta["response"], "withheld");
        }
        if i == 6 {
            assert_eq!(meta["response"], "withheld");
            assert!(!body.contains("synthetic-") && !events.contains("synthetic-"));
        }
        if i == 5 {
            assert_eq!(fs::read(turn.join("response.sse")).unwrap(), b"prefix");
        }
        if i == 3 || i == 4 {
            assert_eq!(meta["response"], "withheld");
            assert!(!body.contains("002d") && !events.contains("002d"));
        }
        for path in children(&turn)
            .into_iter()
            .chain([task.join("events.jsonl")])
        {
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains(&secret) && !text.contains("Bearer "));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
            }
        }
    }
    node_handle.abort();
    model_handle.abort();
    fs::remove_dir_all(root).unwrap();
}
