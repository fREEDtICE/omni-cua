use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(super) fn spawn(models: &Path, root: Option<&Path>) -> (String, crate::ChildKillGuard) {
    let mut vars = vec![("OMNI_CUA_MODELS", models.to_str().unwrap())];
    if let Some(base) = root {
        vars.push(("OMNI_CUA_TRACE_DIR", base.to_str().unwrap()));
    }
    spawn_with_env(
        root.map(|_| models.with_extension("perf")).as_deref(),
        &vars,
    )
}
async fn recorded(root: &Path) -> PathBuf {
    timeout(Duration::from_secs(3), async {
        loop {
            if let Some(task) = fs::read_dir(root)
                .unwrap()
                .flatten()
                .map(|f| f.path())
                .find(|p| p.join("closed.json").exists())
            {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await
        }
    })
    .await
    .expect("managed trace must close")
}
fn rows(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
async fn same_shard(tx: &Reply, content: &str, prompt: u64, completion: u64) {
    let data = json!({
        "choices":[{"index":0,"delta":{"content":content}}],
        "usage":{"prompt_tokens":prompt,"prompt_cache_hit_tokens":0,"completion_tokens":completion}
    });
    tx.send(Ok(Event::default().data(data.to_string())))
        .await
        .unwrap();
}
fn usage_updates(body: &str) -> Vec<Value> {
    assert_terminal(body, "task_completed")
        .into_iter()
        .filter(|e| e["event"] == "usage_update")
        .collect()
}
#[tokio::test]
async fn e2e_08_managed_look_and_end_same_shard_usage_is_not_lost() {
    for boundary in ["look", "end"] {
        let mut f = Fixture::start().await;
        let response = f.task("核对计量").await;
        let (_, tx) = f.plan().await;
        let (_, agent) = f.delegate(&tx).await;
        f.device.publish_next_frame();
        let content = if boundary == "look" {
            "{\"op\":\"look\"}\n{\"op\":\"vision.type\",\"text\":\"tail\"}\n"
        } else {
            "{\"op\":\"system.scan_apps\",\"query\":\"calc\"}\n{\"op\":\"end\"}\n{\"op\":\"vision.type\",\"text\":\"tail\"}\n"
        };
        same_shard(&agent, content, 123, 22).await;
        let (_, next) = f.next().await;
        finish(
            &next,
            "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"stage\"}\n",
        )
        .await;
        let (ctx, reply) = f.plan().await;
        assert_eq!(ctx["task"]["usage"]["tokens"], 145);
        answer(&reply, done(&ctx, "完成")).await;
        let body = terminal(response, "completed").await;
        let usage = usage_updates(&body);
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0]["prompt_tokens"], 123);
        assert_eq!(usage[0]["completion_tokens"], 22);
        f.no_write();
    }
}
#[tokio::test]
async fn e2e_08_managed_report_same_shard_usage_is_counted_once() {
    let mut f = Fixture::start().await;
    let response = f.task("核对计量").await;
    let (_, tx) = f.plan().await;
    let (_, agent) = f.delegate(&tx).await;
    same_shard(
        &agent,
        "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"stage\"}\n",
        123,
        22,
    )
    .await;
    finish(&agent, "").await;
    let (ctx, reply) = f.plan().await;
    assert_eq!(ctx["task"]["usage"]["tokens"], 145);
    answer(&reply, done(&ctx, "完成")).await;
    let body = terminal(response, "completed").await;
    let usage = usage_updates(&body);
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0]["prompt_tokens"], 123);
    assert_eq!(usage[0]["completion_tokens"], 22);
    f.no_write();
}

#[tokio::test]
async fn e2e_14_stage_report_trace_valid_only_after_normal_single_object_end() {
    for trailing in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mut f = Fixture::configured(MockRemoteDevice::new(), 128000, Some(root.path())).await;
        let response = f.task("stage-trace").await;
        let (_, tx) = f.plan().await;
        let (_, agent) = f.delegate(&tx).await;
        piece(
            &agent,
            "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"stage\"}",
            Value::Null,
        )
        .await;
        if trailing {
            piece(&agent, "{\"op\":\"vision", Value::Null).await;
        } else {
            finish(&agent, "").await;
        }
        let (ctx, reply) = f.plan().await;
        assert_eq!(
            ctx["tool_result"]["status"],
            if trailing { "blocked" } else { "completed" },
            "trailing={trailing}"
        );
        if trailing {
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
                json!({"tool":"report_task_result","progress":"受阻","arguments":{"status":"blocked","summary":"尾随错误","reason":"协议错误","evidence_refs":refs}}),
            )
            .await;
            terminal(response, "stagnated").await;
        } else {
            answer(&reply, done(&ctx, "完成")).await;
            terminal(response, "completed").await;
        }
        let task = recorded(root.path()).await;
        let stream = rows(&task.join("events.jsonl"));
        let marked = stream.iter().any(|row| {
            row["event"]["event"] == "stage_report" && row["event"]["valid"] == json!(true)
        });
        assert_eq!(marked, !trailing, "trailing={trailing}");
        f.no_write();
    }
}
#[tokio::test]
async fn e2e_08_managed_wire_and_partial_execution_match_the_two_receivers() {
    let root = tempfile::tempdir().unwrap();
    let mut f = Fixture::configured(MockRemoteDevice::new(), 128000, Some(root.path())).await;
    let response = f.task("private-marker").await;
    let (p, t) = f.next().await;
    let (v, t) = f.delegate(&t).await;
    piece(
        &t,
        "{\"op\":\"vision.type\",\"text\":\"alpha\"}\n",
        Value::Null,
    )
    .await;
    timeout(Duration::from_secs(2), async {
        while f.device.received.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.device.publish_next_frame();
    piece(
        &t,
        "{\"op\":\"vision.press\",\"key\":\"INVALID\"}\n",
        Value::Null,
    )
    .await;
    let (ctx, t) = f.plan().await;
    assert_eq!(ctx["tool_result"]["status"], "blocked");
    answer(&t, dispatch()).await;
    let (ctx, t) = f.plan().await;
    answer(&t, done(&ctx, "readback")).await;
    terminal(response, "completed").await;
    assert_eq!(*f.device.executed_ops.lock().unwrap(), ["text_input"]);
    assert!(f.requests.try_recv().is_err());
    let task = recorded(root.path()).await;
    for (i, body) in [p, v].iter().enumerate() {
        let path = task.join(format!("turn-{:03}", i + 1));
        let req: Value =
            serde_json::from_slice(&fs::read(path.join("request.json")).unwrap()).unwrap();
        assert_eq!(body, &req);
        let meta: Value =
            serde_json::from_slice(&fs::read(path.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta["status"], 200);
        assert_eq!(meta["outcome"], if i == 0 { "complete" } else { "aborted" });
        assert!(meta["chunks"][0][0].is_number());
        assert!(
            fs::read_to_string(path.join("response.sse"))
                .unwrap()
                .contains(if i == 0 { "dispatch_agent" } else { "INVALID" })
        );
    }
    let events = rows(&task.join("events.jsonl"));
    let turns = |tag: &str| {
        events
            .iter()
            .filter(|e| e["event"]["event"] == tag)
            .map(|e| e["turn"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(turns("request_start"), [1, 2, 3, 4]);
    let mut ended = turns("request_end");
    ended.sort_unstable();
    assert_eq!(ended, [1, 2, 3, 4]);
    assert_eq!(turns("action_executed"), [2]);
    assert_eq!(turns("operation_end"), [2]);
    assert_eq!(turns("planner_rejection"), [3]);
    assert_eq!(turns("task_completed"), [4]);
    let perf = fs::read_to_string(f.dir.path().join("models.perf")).unwrap();
    assert!(
        perf.contains("request_start")
            && !perf.contains("alpha")
            && !perf.contains("private-marker")
    );
}

#[tokio::test]
async fn e2e_08_failed_private_destination_and_disabled_trace_preserve_decisions() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("not-a-directory");
    fs::write(&file, b"unchanged").unwrap();
    for dir in [None, Some(file.as_path()), Some(root.path())] {
        let mut f = Fixture::configured(MockRemoteDevice::new(), 128000, dir).await;
        let response = f.task("inspect-marker").await;
        let (ctx, tx) = f.plan().await;
        answer(&tx, done(&ctx, "done")).await;
        terminal(response, "completed").await;
        f.no_write();
        assert!(f.requests.try_recv().is_err());
        if dir == Some(root.path()) {
            let task = recorded(root.path()).await;
            let stream = rows(&task.join("events.jsonl"));
            assert_eq!(
                stream
                    .iter()
                    .filter(|r| r["event"]["event"] == "request_start")
                    .count(),
                1
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for p in [
                    &task,
                    &task.join("events.jsonl"),
                    &task.join("turn-001/request.json"),
                ] {
                    assert_eq!(fs::metadata(p).unwrap().permissions().mode() & 0o077, 0);
                }
            }
        } else {
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        }
    }
    assert_eq!(fs::read(&file).unwrap(), b"unchanged");
}
