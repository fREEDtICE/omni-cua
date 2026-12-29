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
#[tokio::test]
async fn e2e_08_managed_wire_and_partial_execution_match_the_two_receivers() {
    let root = tempfile::tempdir().unwrap();
    let mut f = Fixture::configured(MockRemoteDevice::new(), 128000, Some(root.path())).await;
    let response = f.task("private-marker").await;
    let (p, t) = f.next().await;
    answer(&t, dispatch()).await;
    let (v, t) = f.next().await;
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
