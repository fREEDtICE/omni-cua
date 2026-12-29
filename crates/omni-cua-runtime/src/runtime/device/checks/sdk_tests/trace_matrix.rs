#[cfg(test)]
mod cases {
    use super::super::*;
    use std::{fs, path::Path};

    async fn scenario(role: &str, exit: &str) {
        let mut node = TestNode::new(false);
        node.physical = role != "ax";
        node.takeover_on_drag = role == "hybrid";
        let mut f = Fixture::with_node(node).await;
        let (events_tx, rx) = mpsc::channel(32);
        let goal = format!("test-{role}-{exit}");
        let deadline = if exit == "timeout" { 1400 } else { 8000 };
        let req = serde_json::from_value(json!({"goal":goal,"timeout_ms":deadline})).unwrap();
        f.brain.try_spawn_task(req, events_tx).unwrap();
        let (mut ctx, mut tx) = f.next("planner").await;
        assert_eq!(ctx["task"]["goal"], goal);
        let mut count = 1;
        if role != "planner" {
            assert!(ctx["agents"].as_array().unwrap().contains(&json!(role)));
            tx.send(json!({"progress":"检查","criteria":[{"id":1,"description":"核实"}],"tool":"dispatch_agent",
            "arguments":{"agent":role,"objective":"核对","success_criteria":["已检查"],"constraints":[]}}).to_string()).unwrap();
            (_, tx) = f.next(if role == "ax" { "text" } else { "planner" }).await;
            count += 1;
        }
        match exit {
            "complete" => {
                if role != "planner" {
                    tx.send(
                        "{\"op\":\"report\",\"status\":\"blocked\",\"reason\":\"缺少信息\"}\n"
                            .into(),
                    )
                    .unwrap();
                    (ctx, tx) = f.next("planner").await;
                    count += 1;
                }
                let mut call = json!({"progress":"缺少信息","tool":"report_task_result","arguments":{"status":"blocked","summary":"无法核对","reason":"证据不足","evidence_refs":[ctx["observation"]["evidence_ref"]]}});
                if role == "planner" {
                    call["criteria"] = json!([{"id":1,"description":"核实"}]);
                }
                tx.send(call.to_string()).unwrap();
                assert!(matches!(
                    events(rx).await.last(),
                    Some(SseEvent::TaskStagnated { .. })
                ));
            }
            "timeout" => {
                assert!(matches!(
                    events(rx).await.last(),
                    Some(SseEvent::TaskFailed { .. })
                ));
                drop(tx);
            }
            "cancel" => f.cancel(rx, tx).await,
            "cut" => {
                let req =
                    serde_json::from_value(json!({"mode":"steer_amend","instruction":"另查"}))
                        .unwrap();
                assert!(f.brain.steer(req).unwrap().accepted);
                let (_, new) = f.next("planner").await;
                count += 1;
                drop(tx);
                f.cancel(rx, new).await;
            }
            _ => unreachable!(),
        }
        assert!(f.requests.try_recv().is_err());
        assert!(lock(&f.node.received).is_empty());
        // The endpoint has observed this many requests for this goal.
        let base = std::env::var_os("OMNI_CUA_TRACE_DIR").unwrap();
        let dir = timeout(TIMEOUT, async {
            loop {
                for entry in fs::read_dir(&base).unwrap() {
                    let path = entry.unwrap().path();
                    if path.join("closed.json").exists()
                        && fs::read_to_string(path.join("turn-001/request.json"))
                            .unwrap()
                            .contains(&goal)
                    {
                        return path;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        check(&dir, count, role, exit);
    }

    fn check(dir: &Path, count: usize, role: &str, exit: &str) {
        let closed: Value =
            serde_json::from_slice(&fs::read(dir.join("closed.json")).unwrap()).unwrap();
        assert_eq!(closed, json!({"dropped":0,"errors":0}));
        let rows: Vec<Value> = fs::read_to_string(dir.join("events.jsonl"))
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        let turns = |tag: &str| {
            rows.iter()
                .filter(|v| v["event"]["event"] == tag)
                .collect::<Vec<_>>()
        };
        assert_eq!(turns("request_start").len(), count);
        assert_eq!(turns("request_end").len(), count);
        let t = if role == "planner" { 1 } else { 2 };
        assert_eq!(turns("turn_start")[t - 1]["event"]["role"], role);
        for i in 1..=count {
            let one = |tag: &str| turns(tag).iter().filter(|v| v["turn"] == i).count();
            assert_eq!((one("request_start"), one("request_end")), (1, 1));
            let meta = fs::read(dir.join(format!("turn-{i:03}/meta.json"))).unwrap();
            let m: Value = serde_json::from_slice(&meta).unwrap();
            assert_eq!(
                m["outcome"],
                if i >= t && exit != "complete" {
                    "aborted"
                } else {
                    "complete"
                }
            );
        }
        if exit == "timeout" {
            assert!(
                turns("run_stopped")[0]["event"]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("deadline")
            );
        }
    }

    // Use an isolated process so no test ever mutates the runner's environment.
    #[tokio::test]
    async fn managed_trace_role_matrix() {
        if std::env::var_os("OMNI_TEST_TRACE_MATRIX_CHILD").is_some() {
            for exit in ["complete", "cut", "cancel", "timeout"] {
                tokio::join!(
                    scenario("planner", exit),
                    scenario("vision", exit),
                    scenario("ax", exit),
                    scenario("hybrid", exit)
                );
            }
        } else {
            let root = tempfile::tempdir().unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("managed_trace_role_matrix")
                .arg("--nocapture")
                .env("OMNI_TEST_TRACE_MATRIX_CHILD", "1")
                .env("OMNI_CUA_TRACE_DIR", root.path())
                .env_remove("OMNI_CUA_TRACE_FILE")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{} {}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 16);
        }
    }
}
