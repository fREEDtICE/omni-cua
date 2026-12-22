//! Genuine model + macOS tasks. No fixture HTTP server, model relay, or injected actions.
//! The only input to the public task endpoint is the original user goal and run limits.
use super::{Canvas, DESKTOP, Desktop, assert_terminal, released};
use crate::user_evidence::{
    browser_profile, circle, continuous_drag, goal, smooth_drag, verified_batches,
};
use serde_json::{Value, json};
use std::process::Command;
use std::time::Duration;

fn model() -> Value {
    let name = std::env::var("OMNI_CUA_USER_MODEL").expect("set OMNI_CUA_USER_MODEL");
    assert!(!name.trim().is_empty(), "empty model name");
    let mut config = json!({
        "model":name, "coord_space":"normalized_1000", "stream":true,
        "image_max_long_edge":1280, "request_timeout_secs":150
    });
    match std::env::var("OMNI_CUA_USER_PROVIDER").as_deref() {
        Ok("ollama") => {
            config["provider"] = json!("openai_compatible");
            config["base_url"] = json!("http://127.0.0.1:11434/v1");
        }
        Ok("deepseek") => {
            assert!(
                std::env::var("DEEPSEEK_API_KEY").is_ok_and(|v| !v.trim().is_empty()),
                "missing DEEPSEEK_API_KEY"
            );
            config["provider"] = json!("deepseek");
            config["native_tools"] = json!(true);
            config["base_url"] = json!("https://api.deepseek.com/v1");
            config["api_key_env"] = json!("DEEPSEEK_API_KEY");
        }
        _ => panic!("select OMNI_CUA_USER_PROVIDER=ollama or deepseek explicitly"),
    }
    config
}

fn observe(check: &str) -> bool {
    Command::new("/usr/bin/swift")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/acceptance/ObserveApp.swift"
        ))
        .arg(check)
        .status()
        .expect("launch read-only UI observer")
        .success()
}

async fn task(
    id: &str,
    remote: bool,
    config: &Value,
    target: Option<&mut Canvas>,
) -> (String, Value) {
    let desktop = Desktop::open(remote, config.clone()).await;
    let response = async {
        desktop
            .client
            .post(format!("{}/tasks", desktop.url))
            .timeout(Duration::from_secs(200))
            .json(&json!({"goal":goal(id), "max_steps":12, "timeout_ms":180000}))
            .send()
            .await?
            .error_for_status()?
            .text()
            .await
    }
    .await;
    if response.is_err() {
        let _ = desktop
            .client
            .post(format!("{}/stop", desktop.url))
            .send()
            .await;
    }
    // Read the physical state before session teardown can release leftover input.
    let observed = if let Some(canvas) = target {
        tokio::time::sleep(Duration::from_millis(250)).await;
        canvas.read("state")
    } else {
        Value::Null
    };
    desktop.close().await;
    let stream = response.expect("task request failed");
    // Report only fixed categories and counters, never frames, titles, text or model replies.
    let counts = |kind: &str| {
        stream
            .lines()
            .filter(|line| {
                line.strip_prefix("event:")
                    .is_some_and(|s| s.trim() == kind)
            })
            .count()
    };
    let mut evidence = json!({
        "case":id, "remote":remote, "frames":counts("frame_delta"),
        "batches":counts("action_executed"), "completed":counts("task_completed"),
        "failed":counts("task_failed"), "stagnated":counts("task_stagnated"),
        "cancelled":counts("task_cancelled")
    });
    for event in stream
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.strip_prefix("data:")?).ok())
    {
        if let Some(ms) = event["total_elapsed_ms"].as_u64() {
            evidence["elapsed_ms"] = json!(ms);
        }
        match event["event"].as_str() {
            Some("session_ready") if id == "01" => {
                evidence["browser_profile_ok"] = json!(browser_profile(&event["device_profile"]));
            }
            Some("task_failed") => {
                let reason = event["reason"].as_str().unwrap_or_default();
                evidence["failure"] = json!(match reason {
                    "model turn ended without action or completion" => "empty_model_turn",
                    s if s.starts_with("task exceeded timeout_ms") => "timeout",
                    s if s.starts_with("reached max_steps") => "step_limit",
                    s if s.contains("model stream read failed") => "model_stream_read",
                    s if s.contains("model HTTP request failed") => "model_http_request",
                    s if s.starts_with("model stream aborted mid-turn") => "model_stream",
                    _ => "other",
                });
            }
            Some("action_executed") => {
                for ack in event["receipts"].as_array().into_iter().flatten() {
                    let kind = ack["op"].as_str().unwrap_or_default();
                    if matches!(
                        kind,
                        "os_open"
                            | "wheel"
                            | "scan_apps"
                            | "pointer_down"
                            | "pointer_move"
                            | "pointer_up"
                            | "text_input"
                            | "key_down"
                    ) && ack["ok"] == true
                    {
                        evidence[kind] = json!(evidence[kind].as_u64().unwrap_or_default() + 1);
                    }
                }
            }
            _ => (),
        }
    }
    if id == "16" {
        let form = &observed["form"];
        evidence["percent"] = form["percent"].clone();
        evidence["changes"] = json!(form["values"].as_array().map(Vec::len));
        evidence["drag_ok"] = json!(smooth_drag(form));
    } else if id == "18" {
        evidence["strokes"] = observed["strokes"].clone();
        evidence["points"] = json!(observed["points"].as_array().map(Vec::len));
    }
    eprintln!("USER_E2E {evidence}");
    (stream, observed)
}

fn batches(events: &[Value], remote: bool, calculator: bool) -> Vec<&[Value]> {
    verified_batches(events, remote, calculator)
        .expect("incomplete or inconsistent action evidence")
}

#[tokio::test]
async fn e2e_01_browser() {
    let _desktop = DESKTOP.lock().await;
    let events = assert_terminal(&task("01", false, &model(), None).await.0, "task_completed");
    let profile = &events[0]["device_profile"];
    assert!(
        browser_profile(profile),
        "E2E-01 requires Retina 2x and only installed Safari or Arc browsers"
    );
    let ops = batches(&events, false, false)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let launches: Vec<_> = ops
        .iter()
        .enumerate()
        .filter(|(_, a)| a["op"] == "os_open")
        .collect();
    assert_eq!(launches.len(), 1, "expected one browser launch");
    let (i, launch) = launches[0];
    let target = &launch["target"];
    assert!(
        (target["kind"] == "url"
            && matches!(
                target["value"].as_str(),
                Some("https://example.com" | "https://example.com/")
            ))
            || (target["kind"] == "app_id" && target["value"] == profile["default_browser"]["id"])
    );
    assert!(
        ops[i + 1..]
            .iter()
            .any(|a| a["op"] == "wheel" && a["dy"].as_i64().is_some_and(|y| y != 0))
    );
    assert!(
        observe("browser"),
        "could not verify example.com at the scroll limit; check browser automation permissions and scrollable height"
    );
}

#[tokio::test]
async fn e2e_11_calculator() {
    let _desktop = DESKTOP.lock().await;
    let config = model();
    let ready = observe("baseline");
    if !ready {
        eprintln!(r#"USER_E2E {{"case":"11","baseline_ok":false}}"#);
    }
    assert!(
        ready,
        "calculator already shows 46 or Accessibility is unavailable"
    );
    let events = assert_terminal(&task("11", false, &config, None).await.0, "task_completed");
    let mut ops = batches(&events, false, true).into_iter().flatten();
    assert!(ops.any(|op| op["op"] == "os_open"
        && op["target"]["kind"] == "app_id"
        && op["target"]["value"] == "com.apple.calculator"));
    assert!(ops.any(|a| matches!(
        a["op"].as_str(),
        Some("pointer_down" | "key_down" | "text_input")
    )));
    assert!(
        observe("calculator"),
        "12 + 34 and 46 not confirmed in the foreground Calculator"
    );
}

async fn web_task(config: &Value, remote: bool) -> (String, Value) {
    let mut page = Canvas::with_mode("combo");
    page.wait(|s| s["form"]["percent"] == 20 && s["form"]["starts"] == 0)
        .await;
    assert!(released(&page.read("arm")));
    task("16", remote, config, Some(&mut page)).await
}

#[tokio::test]
async fn e2e_16_slider_same_host() {
    let _desktop = DESKTOP.lock().await;
    let config = model();
    let local = web_task(&config, false).await;
    let remote = web_task(&config, true).await;
    let check = |(sse, s): (String, Value), remote| {
        let events = assert_terminal(&sse, "task_completed");
        assert!(
            released(&s) && s["visible"] == true && smooth_drag(&s["form"]),
            "expected 测试 and one continuous 20% to 80% drag in WebKit"
        );
        assert!(
            continuous_drag(&batches(&events, remote, false), 3, false),
            "drag batch missing"
        );
        events
            .into_iter()
            .map(|e| e["event"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        check(local, false),
        check(remote, true),
        "SSE event order differs"
    );
}

#[tokio::test]
async fn e2e_18_circle() {
    let _desktop = DESKTOP.lock().await;
    let config = model();
    let mut paper = Canvas::with_mode("paper");
    assert!(released(&paper.read("arm")));
    let (stream, s) = task("18", false, &config, Some(&mut paper)).await;
    let events = assert_terminal(&stream, "task_completed");
    assert!(
        released(&s) && s["visible"] == true && s["strokes"] == 1,
        "expected one released stroke on the prepared canvas"
    );
    let points: Vec<[f64; 2]> = serde_json::from_value(s["points"].clone()).unwrap();
    assert!(
        circle(&points),
        "observed stroke failed circle checks ({} samples)",
        points.len()
    );
    assert!(
        continuous_drag(&batches(&events, false, false), 16, true),
        "no continuous pointer batch"
    );
}

fn first_action_end(dir: &std::path::Path, pid: u32) -> Option<u64> {
    let mut tasks = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .ends_with(&format!("-{pid}-000000001"))
        });
    let task = tasks.next()?.path();
    if tasks.next().is_some() {
        return None;
    }
    let events = std::fs::read_to_string(task.join("events.jsonl")).ok()?;
    let n = crate::user_evidence::first_receipt_turn(&events)?;
    let turn = task.join(format!("turn-{n:03}"));
    let meta: Value = serde_json::from_slice(&std::fs::read(turn.join("meta.json")).ok()?).ok()?;
    let body = std::fs::read_to_string(turn.join("response.sse")).ok()?;
    if meta["outcome"] != "complete"
        || !body.lines().any(|l| {
            l.strip_prefix("data:")
                .is_some_and(|s| s.trim() == "[DONE]")
        })
    {
        return None;
    }
    meta["last_chunk_unix_us"].as_u64()
}

#[tokio::test]
async fn e2e_08_streaming_editor() {
    let _desktop = DESKTOP.lock().await;
    let config = model();
    let root = std::env::var("OMNI_CUA_TRACE_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("OMNI_CUA_E2E_TIMING_DIR").ok())
        .expect("run via scripts/test-e2e.py user or set OMNI_CUA_TRACE_DIR");
    let mut editor = Canvas::with_mode("editor");
    let start = editor.read("arm");
    assert!(released(&start) && start["text"] == "" && start["editing"] == true);
    let d = Desktop::with_env(false, config, &[("OMNI_CUA_TRACE_DIR", root.as_str())]).await;
    let mut timeline = crate::user_evidence::Timeline::default();
    let result = async {
        let mut response = d
            .client
            .post(format!("{}/tasks", d.url))
            .timeout(Duration::from_secs(200))
            .json(&json!({"goal":goal("08"), "max_steps":12, "timeout_ms":180000}))
            .send()
            .await?
            .error_for_status()?;

        while let Some(chunk) = response.chunk().await? {
            let us = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_micros();
            timeline.receive(&chunk, us);
        }
        Ok::<_, reqwest::Error>(())
    }
    .await;
    if result.is_err() {
        let _ = d.client.post(format!("{}/stop", d.url)).send().await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let state = editor.read("state");
    let ack = timeline.ack();
    let end = first_action_end(std::path::Path::new(&root), d._runtime.0.id()).map(u128::from);
    d.close().await;
    let text_ok = state["text"] == "alpha\nbeta\ngamma\n";
    let returns_ok = state["returns"] == json!([5, 10, 16]);
    let early = timeline.early(end);
    let evidence = json!({"case":"08","editor_ok":text_ok,"returns_ok":returns_ok,"ack_before_end":early,
        "ack_us":ack,"model_end_us":end,"sse":timeline.timings});
    eprintln!("USER_E2E {evidence}");
    result.expect("user task SSE failed");
    let events = assert_terminal(
        std::str::from_utf8(&timeline.wire).unwrap(),
        "task_completed",
    );
    let plans = batches(&events, false, false);
    assert!(plans[0][0] == json!({"op":"text_input","text":"alpha"}));
    assert!(returns_ok, "expected a Return key after each line");
    assert!(released(&state) && state["editing"] == true && state["visible"] == true && text_ok);
    assert!(
        early,
        "first action receipt did not precede the model stream end"
    );
}
