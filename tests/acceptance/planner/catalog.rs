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

async fn checklist_with_evidence_ref(
    f: &mut Fixture,
    goal: &str,
) -> (reqwest::Response, Value, Reply, Value) {
    let response = f.task(goal).await;
    let (_, tx) = f.plan().await;
    answer(
        &tx,
        json!({
            "progress":"检查",
            "criteria":[{"id":1,"description":"画面"},{"id":2,"description":"窗口"}],
            "tool":"inspect",
            "arguments":{"queries":[{"type":"screenshot"}]}
        }),
    )
    .await;
    let (ctx, tx) = f.plan().await;
    let frame = ctx["observation"]["evidence_ref"].clone();
    assert!(frame.is_string());
    (response, ctx, tx, frame)
}

#[tokio::test]
async fn e2e_08_sse_final_report_omission_terminal_subpath() {
    let mut f = Fixture::start().await;
    let (response, _, tx, frame) = checklist_with_evidence_ref(&mut f, "核对画面").await;
    answer(
        &tx,
        json!({
            "progress":"已核对",
            "criteria_updates":[
                {"id":1,"status":"verified","evidence_refs":[frame]},
                {"id":2,"status":"verified","evidence_refs":[frame]}
            ],
            "tool":"report_task_result",
            "arguments":{"status":"completed","summary":"已核对画面"}
        }),
    )
    .await;
    let body = terminal(response, "completed").await;
    assert!(body.contains("已核对画面"));
    assert!(f.requests.try_recv().is_err());
    f.no_write();
}

#[tokio::test]
async fn e2e_08_sse_final_report_rejects_explicit_invalid_refs_terminal_subpath() {
    let mut f = Fixture::start().await;
    let (response, _, tx, frame) = checklist_with_evidence_ref(&mut f, "核对画面").await;
    answer(
        &tx,
        json!({
            "progress":"已核对",
            "criteria_updates":[
                {"id":1,"status":"verified","evidence_refs":[frame]},
                {"id":2,"status":"verified","evidence_refs":[frame]}
            ],
            "tool":"report_task_result",
            "arguments":{"status":"completed","summary":"企图空集","evidence_refs":[]}
        }),
    )
    .await;
    let (ctx, tx) = f.plan().await;
    assert!(
        ctx["tool_result"]["error"]
            .as_str()
            .unwrap()
            .contains("report evidence_refs")
    );
    assert_eq!(ctx["task"]["checklist"]["items"]["1"]["status"], "verified");
    assert_eq!(ctx["task"]["checklist"]["items"]["2"]["status"], "verified");
    answer(
        &tx,
        json!({
            "progress":"空值",
            "tool":"report_task_result",
            "arguments":{"status":"completed","summary":"企图空值","evidence_refs":null}
        }),
    )
    .await;
    let (ctx, tx) = f.plan().await;
    assert!(
        ctx["tool_result"]["error"]
            .as_str()
            .unwrap()
            .contains("report evidence_refs")
    );
    answer(
        &tx,
        json!({"progress":"补充","tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]}}),
    )
    .await;
    let (_, tx) = f.plan().await;
    answer(
        &tx,
        json!({
            "progress":"伪造",
            "tool":"report_task_result",
            "arguments":{"status":"completed","summary":"企图伪造","evidence_refs":[frame,"never-sent"]}
        }),
    )
    .await;
    let (ctx, tx) = f.plan().await;
    assert!(
        ctx["tool_result"]["error"]
            .as_str()
            .unwrap()
            .contains("report evidence_refs")
    );
    answer(
        &tx,
        json!({
            "progress":"修正",
            "tool":"report_task_result",
            "arguments":{"status":"completed","summary":"已核对画面"}
        }),
    )
    .await;
    let body = terminal(response, "completed").await;
    assert!(body.contains("已核对画面") && !body.contains("企图"));
    assert!(f.requests.try_recv().is_err());
    f.no_write();
}

#[tokio::test]
async fn e2e_08_sse_final_report_rejects_unverified_and_expired_terminal_subpath() {
    let mut f = Fixture::start().await;
    let response = f.task("核对画面").await;
    let (_, tx) = f.plan().await;
    answer(
        &tx,
        json!({
            "progress":"检查",
            "criteria":[{"id":1,"description":"画面"}],
            "tool":"inspect",
            "arguments":{"queries":[{"type":"screenshot"}]}
        }),
    )
    .await;
    let (ctx, tx) = f.plan().await;
    let frame = ctx["observation"]["evidence_ref"].clone();
    answer(
        &tx,
        json!({
            "progress":"未核实",
            "tool":"report_task_result",
            "arguments":{"status":"completed","summary":"未核实完成"}
        }),
    )
    .await;
    let (ctx, tx) = f.plan().await;
    assert!(
        ctx["tool_result"]["error"]
            .as_str()
            .unwrap()
            .contains("not all criteria")
    );
    assert_eq!(ctx["task"]["checklist"]["items"]["1"]["status"], "unknown");
    answer(
        &tx,
        json!({
            "progress":"核实",
            "criteria_updates":[{"id":1,"status":"verified","evidence_refs":[frame]}],
            "tool":"inspect",
            "arguments":{"queries":[{"type":"foreground_window"}]}
        }),
    )
    .await;
    let (ctx, tx) = f.plan().await;
    assert_eq!(ctx["task"]["checklist"]["items"]["1"]["status"], "verified");
    f.device.publish_next_frame();
    tokio::time::sleep(Duration::from_millis(60)).await;
    answer(
        &tx,
        json!({
            "progress":"过期",
            "tool":"report_task_result",
            "arguments":{"status":"completed","summary":"过期完成"}
        }),
    )
    .await;
    let (ctx, tx) = f.plan().await;
    assert!(
        ctx["tool_result"]["error"]
            .as_str()
            .unwrap()
            .contains("new observation")
    );
    assert_eq!(ctx["task"]["checklist"]["items"]["1"]["status"], "unknown");
    assert_eq!(f.status().await["completed_tasks"], 0);
    answer(
        &tx,
        json!({
            "progress":"旧引用",
            "tool":"report_task_result",
            "arguments":{"status":"completed","summary":"旧引用完成","evidence_refs":[frame]}
        }),
    )
    .await;
    let (ctx, tx) = f.plan().await;
    assert!(
        ctx["tool_result"]["error"]
            .as_str()
            .unwrap()
            .contains("report evidence_refs")
    );
    answer(
        &tx,
        json!({"progress":"重查","tool":"inspect","arguments":{"queries":[{"type":"screenshot"}]}}),
    )
    .await;
    let (ctx, tx) = f.plan().await;
    let fresh = ctx["observation"]["evidence_ref"].clone();
    answer(
        &tx,
        json!({
            "progress":"已重新核实",
            "criteria_updates":[{"id":1,"status":"verified","evidence_refs":[fresh]}],
            "tool":"report_task_result",
            "arguments":{"status":"completed","summary":"重新核实完成"}
        }),
    )
    .await;
    let body = terminal(response, "completed").await;
    assert!(
        body.contains("重新核实完成") && !body.contains("过期完成") && !body.contains("旧引用完成")
    );
    assert!(f.requests.try_recv().is_err());
    f.no_write();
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

#[tokio::test]
async fn e2e_14_stage_report_accepts_summary_without_reason_for_all_statuses() {
    for status in [
        "completed",
        "partial",
        "unsupported",
        "uncertain",
        "blocked",
    ] {
        let mut f = Fixture::start().await;
        let response = f.task(&format!("阶段-{status}")).await;
        let (_, reply) = f.plan().await;
        let (body, agent) = f.delegate(&reply).await;
        let prompt = body["messages"][0]["content"].as_str().unwrap();
        assert!(
            prompt.contains("All five statuses")
                && prompt.contains("non-empty summary")
                && prompt.contains("reason is optional"),
            "stage report prompt must require summary and make reason optional"
        );
        let summary = format!("阶段摘要-{status}");
        finish(
            &agent,
            &json!({"op":"report","status":status,"summary":summary}).to_string(),
        )
        .await;
        let (ctx, reply) = f.plan().await;
        assert_eq!(ctx["tool_result"]["status"], status);
        assert_eq!(ctx["tool_result"]["summary"], summary);
        assert!(ctx["tool_result"].get("reason").is_none());
        answer(&reply, done(&ctx, "核实后完成")).await;
        terminal(response, "completed").await;
        f.no_write();
    }
}

#[tokio::test]
async fn e2e_14_stage_report_rejects_missing_or_blank_summary_even_with_reason() {
    for status in [
        "completed",
        "partial",
        "unsupported",
        "uncertain",
        "blocked",
    ] {
        for (label, summary) in [("missing", None), ("blank", Some(" \t "))] {
            let mut f = Fixture::start().await;
            let response = f.task(&format!("阶段-{status}-{label}")).await;
            let (_, reply) = f.plan().await;
            let (_, agent) = f.delegate(&reply).await;
            let mut report = json!({"op":"report","status":status,"reason":"原因原文-marker"});
            if let Some(summary) = summary {
                report["summary"] = json!(summary);
            }
            finish(&agent, &report.to_string()).await;
            let (ctx, reply) = f.plan().await;
            assert_eq!(ctx["tool_result"]["status"], "blocked", "{status} {label}");
            assert!(ctx["tool_result"].get("summary").is_none());
            let reason = ctx["tool_result"]["reason"].as_str().unwrap();
            assert!(reason.contains("summary"), "{status} {label}: {reason}");
            assert!(
                !reason.contains("原因原文-marker"),
                "{status} {label}: {reason}"
            );
            let refs = if ctx["observation"]["evidence_ref"]
                .as_str()
                .is_some_and(|r| !r.is_empty())
            {
                json!([ctx["observation"]["evidence_ref"]])
            } else {
                json!([])
            };
            answer(
                &reply,
                json!({"tool":"report_task_result","progress":"受阻","arguments":{"status":"blocked","summary":"摘要无效","reason":"字段无效","evidence_refs":refs}}),
            )
            .await;
            terminal(response, "stagnated").await;
            f.no_write();
        }
    }
}

#[tokio::test]
async fn e2e_14_stage_report_field_diagnostics_stay_fixed_and_distinct() {
    let cases = [
        (
            "missing status",
            json!({"op":"report","summary":"原文-marker-secret"}),
            "status",
        ),
        (
            "unknown status",
            json!({"op":"report","status":"finished-secret","summary":"进展"}),
            "status",
        ),
        (
            "invalid evidence",
            json!({"op":"report","status":"completed","summary":"进展","evidence_refs":["missing-frame-secret"]}),
            "evidence_refs",
        ),
        (
            "unknown field",
            json!({"op":"report","status":"completed","summary":"进展","extra":"unknown-secret"}),
            "report",
        ),
    ];
    let leaks = [
        "原文-marker-secret",
        "finished-secret",
        "missing-frame-secret",
        "unknown-secret",
    ];
    for (label, report, expected) in cases {
        let mut f = Fixture::start().await;
        let response = f.task(label).await;
        let (_, reply) = f.plan().await;
        let (_, agent) = f.delegate(&reply).await;
        finish(&agent, &report.to_string()).await;
        let (ctx, reply) = f.plan().await;
        assert_eq!(ctx["tool_result"]["status"], "blocked", "{label}");
        assert!(ctx["tool_result"].get("summary").is_none(), "{label}");
        let reason = ctx["tool_result"]["reason"].as_str().unwrap();
        assert!(reason.contains(expected), "{label}: {reason}");
        for leak in leaks {
            assert!(!reason.contains(leak), "{label}: {reason}");
        }
        let refs = if ctx["observation"]["evidence_ref"]
            .as_str()
            .is_some_and(|r| !r.is_empty())
        {
            json!([ctx["observation"]["evidence_ref"]])
        } else {
            json!([])
        };
        answer(
            &reply,
            json!({"tool":"report_task_result","progress":"受阻","arguments":{"status":"blocked","summary":"字段无效","reason":"诊断已固定","evidence_refs":refs}}),
        )
        .await;
        terminal(response, "stagnated").await;
        f.no_write();
    }
}

#[tokio::test]
async fn e2e_08_control_character_keys_report_validation_errors_without_input() {
    assert_control_key_error(json!({"op":"vision.press","key":{"char":"\r"}}), "key").await;
}

#[tokio::test]
async fn e2e_08_control_character_combo_reports_validation_error_without_input() {
    assert_control_key_error(
        json!({"op":"vision.key_combo","keys":["primary",{"char":"\t"}]}),
        "keys",
    )
    .await;
}

async fn assert_control_key_error(bad: Value, field: &str) {
    let mut f = Fixture::start().await;
    let response = f.task("检查按键参数").await;
    let (_, reply) = f.plan().await;
    let (_, agent) = f.delegate(&reply).await;
    piece(&agent, &format!("{bad}\n"), Value::Null).await;
    let (ctx, next) = f.plan().await;
    let result = &ctx["tool_result"];
    assert_eq!(result["status"], "blocked");
    let diagnostic = &result["diagnostic"];
    assert_eq!(diagnostic["stage"], "validation", "{diagnostic}");
    assert_eq!(diagnostic["code"], "invalid_value");
    assert_eq!(diagnostic["field"], field);
    assert!(diagnostic["expected"].as_str().unwrap().contains("enter"));
    answer(
        &next,
        json!({
            "tool": "report_task_result",
            "progress": "受阻",
            "arguments": {
                "status": "blocked",
                "summary": "无法输入",
                "reason": "参数无效",
                "evidence_refs": [ctx["observation"]["evidence_ref"]]
            }
        }),
    )
    .await;
    terminal(response, "stagnated").await;
    f.no_write();
}
