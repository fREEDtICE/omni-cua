//! Genuine model + macOS tasks. No model relay or injected actions.
//! E2E-23 serves only the target page and records its clicks on loopback.
//! The only input to the public task endpoint is the original user goal and run limits.
use super::{Canvas, DESKTOP, Desktop, assert_terminal, released};
use crate::number_shuffle::{Board, matches_round};
use crate::user_evidence::{
    browser_profile, circle, continuous_drag, editor_result, editor_returns, goal, page_at_bottom,
    slider_result, smooth_drag, verified_batches,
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
            config["base_url"] = json!("https://api.deepseek.com/v1");
            config["api_key_env"] = json!("DEEPSEEK_API_KEY");
        }
        _ => panic!("select OMNI_CUA_USER_PROVIDER=ollama or deepseek explicitly"),
    }
    let protocol = std::env::var("OMNI_CUA_USER_PROTOCOL").unwrap_or_else(|_| {
        if config["provider"] == "deepseek" {
            "native".into()
        } else {
            "json".into()
        }
    });
    match protocol.as_str() {
        "json" => (),
        "playbook" => {
            config["playbook"] = json!(true);
            config["coord_space"] = json!("pixel_resized");
        }
        "native" => config["native_tools"] = json!(true),
        _ => panic!("expected json, native or playbook"),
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
    // Include navigation and eleven independently shuffled layouts in the same user task.
    let mut board = if id == "23" {
        Some(Board::start().await)
    } else {
        None
    };
    let (instruction, steps, seconds) = match &board {
        Some(page) => (page.goal(), 32, 600),
        None => (goal(id), 12, 180),
    };
    let response = async {
        let mut response = desktop
            .client
            .post(format!("{}/tasks", desktop.url))
            .timeout(Duration::from_secs(seconds + 20))
            .json(&json!({"goal":instruction, "max_steps":steps, "timeout_ms":seconds * 1000}))
            .send()
            .await?
            .error_for_status()?;
        let Some(page) = &mut board else {
            return response.text().await;
        };
        while let Some(chunk) = response.chunk().await? {
            page.receive(&chunk);
        }
        Ok(page.take_wire())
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
    let mut observed = if let Some(canvas) = target {
        tokio::time::sleep(Duration::from_millis(250)).await;
        canvas.read("state")
    } else {
        Value::Null
    };
    if let Some(page) = board {
        observed["board"] = page.snapshot();
        observed["board"]["foreground"] = json!(observe(&page.url));
    }
    desktop.close().await;
    let stream = response.expect("task request failed");
    // Only measurements and the board's numeric path, never frames, titles, text or model replies.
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
    let events: Vec<Value> = stream
        .lines()
        .filter_map(|line| serde_json::from_str(line.strip_prefix("data:")?).ok())
        .collect();
    for event in &events {
        if let Some(ms) = event["total_elapsed_ms"].as_u64() {
            evidence["elapsed_ms"] = json!(ms);
        }
        match event["event"].as_str() {
            Some("session_ready") if id == "01-browser" => {
                evidence["default_listed"] = json!(browser_profile(&event["device_profile"]));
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
        evidence["form_ok"] = json!(slider_result(form));
        evidence["drag_ok"] = json!(smooth_drag(form));
        evidence["drag_batch"] = json!(
            verified_batches(&events, remote, false).map(|plans| continuous_drag(&plans, 3, false))
        );
        evidence["event_order"] = json!(events.iter().map(|e| &e["event"]).collect::<Vec<_>>());
    } else if id == "01-scroll" {
        evidence["bottom"] = json!(page_at_bottom(&observed["form"]));
    } else if id == "18" {
        evidence["strokes"] = observed["strokes"].clone();
        evidence["points"] = json!(observed["points"].as_array().map(Vec::len));
    } else if id == "23" {
        evidence["board"] = observed["board"].clone();
        evidence["released"] = json!(released(&observed));
    }
    eprintln!("USER_E2E {evidence}");
    (stream, observed)
}

fn batches(events: &[Value], remote: bool, calculator: bool) -> Vec<&[Value]> {
    verified_batches(events, remote, calculator)
        .expect("incomplete or inconsistent action evidence")
}

async fn launch_browser(id: &str, check: &str) {
    // Both launches start outside the browser. Do not credit an already active window.
    let mut start = Canvas::with_mode("launcher");
    assert!(released(&start.read("arm")));
    let (wire, state) = task(id, false, &model(), Some(&mut start)).await;
    let events = assert_terminal(&wire, "task_completed");
    assert!(released(&state) && state["focused"] == false);
    assert!(
        batches(&events, false, false)
            .into_iter()
            .flatten()
            .any(|op| matches!(
                op["op"].as_str(),
                Some("os_open" | "key_down" | "pointer_down" | "text_input")
            )),
        "no application launch or interaction"
    );
    assert!(
        observe(check),
        "cannot verify foreground target for {id} with Accessibility"
    );
}

#[tokio::test]
async fn e2e_01_safari() {
    let _desktop = DESKTOP.lock().await;
    launch_browser("01-safari", "safari").await;
}

#[tokio::test]
async fn e2e_01_browser() {
    let _desktop = DESKTOP.lock().await;
    launch_browser("01-browser", "browser").await;
}

// E2E-01 and E2E-09 supplementary trial, not a substitute for either baseline.
#[tokio::test]
async fn e2e_23_number_shuffle() {
    let _desktop = DESKTOP.lock().await;
    let mut start = Canvas::with_mode("launcher");
    assert!(released(&start.read("arm")));
    let (wire, state) = task("23", false, &model(), Some(&mut start)).await;
    let events = assert_terminal(&wire, "task_completed");
    let plans = batches(&events, false, false);
    assert!(released(&state) && state["focused"] == false);
    let board = &state["board"];
    assert_eq!(
        board["foreground"], true,
        "cannot verify this run's browser URL"
    );
    assert!(
        matches_round(board, &plans),
        "expected clicks 0 through 10 in one round, got {board}"
    );
}

#[tokio::test]
async fn e2e_01_scroll() {
    let _desktop = DESKTOP.lock().await;
    let mut page = Canvas::with_mode("scroll");
    page.wait(|s| {
        s["form"]["limit"].as_f64().is_some_and(|v| v > 0.)
            && s["form"]["top"] == 0
            && s["form"]["scrolled"] == false
    })
    .await;
    assert!(released(&page.read("arm")));
    let (wire, state) = task("01-scroll", false, &model(), Some(&mut page)).await;
    let events = assert_terminal(&wire, "task_completed");
    assert!(
        batches(&events, false, false)
            .into_iter()
            .flatten()
            .any(|op| matches!(
                op["op"].as_str(),
                Some("wheel" | "key_down" | "pointer_down")
            )),
        "no scrolling input"
    );
    assert!(
        released(&state)
            && state["visible"] == true
            && state["focused"] == true
            && page_at_bottom(&state["form"]),
        "long page did not end at its scroll limit"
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

async fn web_task(remote: bool) {
    let mut page = Canvas::with_mode("combo");
    page.wait(|s| {
        s["form"]["percent"] == 20
            && s["form"]["starts"] == 0
            && s["form"]["typed"] == false
            && s["form"]["lastInput"].is_null()
    })
    .await;
    assert!(released(&page.read("arm")));
    let (wire, state) = task("16", remote, &model(), Some(&mut page)).await;
    let events = assert_terminal(&wire, "task_completed");
    batches(&events, remote, false);
    assert!(
        released(&state)
            && state["visible"] == true
            && state["focused"] == true
            && slider_result(&state["form"]),
        "WebKit did not confirm 测试 and 80%"
    );
}

#[tokio::test]
async fn e2e_16_local() {
    let _desktop = DESKTOP.lock().await;
    web_task(false).await;
}

#[tokio::test]
async fn e2e_16_remote() {
    let _desktop = DESKTOP.lock().await;
    web_task(true).await;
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

fn task_dir(dir: &std::path::Path, pid: u32) -> Option<std::path::PathBuf> {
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
    Some(task)
}

fn first_action_end(
    task: &std::path::Path,
    events: &str,
    operation: Option<&str>,
    managed: bool,
) -> Option<u64> {
    let n = crate::user_evidence::first_receipt_turn(events)?;
    if managed {
        let op = operation?;
        let closed: Value =
            serde_json::from_slice(&std::fs::read(task.join("closed.json")).ok()?).ok()?;
        if closed != json!({"dropped":0,"errors":0}) {
            return None;
        }
        let same = events
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|r| r["turn"] == n);
        let count = |tag: &str| same.clone().filter(|r| r["event"]["event"] == tag).count();
        if count("turn_start") != 1
            || count("request_start") != 1
            || count("request_end") != 1
            || !same.clone().any(|r| {
                r["event"]["event"] == "turn_start"
                    && matches!(r["event"]["role"].as_str(), Some("vision" | "hybrid"))
            })
            || !same.clone().any(|r| {
                r["event"]["event"] == "registered"
                    && r["event"]["step"] == 1
                    && r["event"]["operation_id"] == op
            })
        {
            return None;
        }
    }
    let turn = task.join(format!("turn-{n:03}"));
    let meta: Value = serde_json::from_slice(&std::fs::read(turn.join("meta.json")).ok()?).ok()?;
    let body = std::fs::read_to_string(turn.join("response.sse")).ok()?;
    if meta["outcome"] != "complete"
        || meta["response"] != "saved"
        || meta["request"] != "saved"
        || !meta["status"]
            .as_u64()
            .is_some_and(|s| (200..300).contains(&s))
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
        .or_else(|| {
            std::env::var("OMNI_CUA_E2E_TIMING_DIR")
                .ok()
                .filter(|s| !s.is_empty())
        });
    let mut editor = Canvas::with_mode("editor");
    let start = editor.read("arm");
    assert!(released(&start) && start["text"] == "" && start["editing"] == true);
    let d = match root.as_deref() {
        Some(dir) => Desktop::with_env(false, config, &[("OMNI_CUA_TRACE_DIR", dir)]).await,
        None => Desktop::open(false, config).await,
    };
    let mut timeline = crate::user_evidence::Timeline::default();
    let submit_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros();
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
    let managed = std::env::var_os("OMNI_CUA_MODELS").is_some();
    let task = root
        .as_deref()
        .and_then(|dir| task_dir(std::path::Path::new(dir), d._runtime.0.id()));
    if managed && let Some(path) = &task {
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while !path.join("closed.json").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }
    let log = task
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p.join("events.jsonl")).ok())
        .unwrap_or_default();
    let run_id = log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|r| r["event"]["event"] == "run_start")
        .map(|r| r["event"]["run_id"].clone());
    let operation = timeline
        .first_plan()
        .filter(|_| managed)
        .and_then(|p| p["raw_macro"].as_str().map(str::to_owned))
        .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    let end = task
        .as_deref()
        .and_then(|p| first_action_end(p, &log, operation.as_deref(), managed))
        .map(u128::from);
    d.close().await;
    let early = timeline.ack_before_end(end);
    let first = timeline.alpha_first(&state);
    let evidence = json!({"case":"08","editor_ok":editor_result(&state),
        "returns_ok":editor_returns(&state),"ack_before_end":early,"alpha_first":first,
        "trace_run_id":run_id,"first_operation_id":operation,"client_submit_us":submit_us,"released":released(&state),"editor_prefix":state["prefixIndex"],
        "return_offsets":state["returns"],"editor_changes":state["changeTimes"],"ack_us":ack,"model_end_us":end,"sse":timeline.timings});
    eprintln!("USER_E2E {evidence}");
    result.expect("user task SSE failed");
    let events = assert_terminal(
        std::str::from_utf8(&timeline.wire).unwrap(),
        "task_completed",
    );
    batches(&events, false, false);
    assert!(
        released(&state) && editor_result(&state),
        "expected alpha, beta, gamma and a Return after every line"
    );
}
