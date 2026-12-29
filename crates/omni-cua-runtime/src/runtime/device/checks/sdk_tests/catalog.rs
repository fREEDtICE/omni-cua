#[cfg(test)]
mod cases {
    use super::super::*;

    // Go through the real HTTP adapter. Permissions can change while the model is answering.
    #[tokio::test]
    async fn role_catalog_matches_device_authority_before_and_after_inference() {
        for role in ["vision", "ax", "hybrid"] {
            for state in ["available", "missing", "revoked"] {
                let mut node = TestNode::new(false);
                node.physical = role != "ax";
                node.takeover_on_drag = role == "hybrid";
                node.denied.store(state == "missing", Ordering::SeqCst);
                let mut f = Fixture::with_node(node).await;
                let stream = f.start();
                let (ctx, tx) = f.next("planner").await;
                assert_eq!(
                    ctx["agents"].as_array().unwrap().contains(&json!(role)),
                    state != "missing"
                );
                tx.send(json!({"progress":"检查","criteria":[{"id":1,"description":"核对"}],"tool":"dispatch_agent",
                "arguments":{"agent":role,"objective":"修改","success_criteria":["已修改"],"constraints":[]}}).to_string()).unwrap();
                if state != "missing" {
                    let (body, tx) = timeout(TIMEOUT, f.requests.recv()).await.unwrap().unwrap();
                    let system = body["messages"][0]["content"].as_str().unwrap();
                    assert_eq!(system.contains("vision.press"), role != "ax");
                    assert_eq!(system.contains("system.os_open"), role != "ax");
                    assert_eq!(system.contains("ax.set_value"), role != "vision");
                    assert_eq!(body.to_string().contains("image_url"), role != "ax");
                    assert!(!body.to_string().contains("not-for-model"));
                    if state == "available" {
                        f.cancel(stream, tx).await;
                        continue;
                    }
                    f.node.denied.store(true, Ordering::SeqCst);
                    let call = if role == "vision" {
                        json!({"op":"vision.press","key":"enter"})
                    } else {
                        json!({"op":"ax.set_value","node_ref":"n1","value":"18"})
                    };
                    tx.send(format!("{call}\n")).unwrap();
                }
                let (after, tx) = f.next("planner").await;
                assert!(after["agents"].as_array().unwrap().is_empty());
                assert!(
                    after["tool_result"]["error"].is_string()
                        || after["tool_result"]["status"] == "blocked"
                );
                assert!(lock(&f.node.received).is_empty());
                assert_eq!(f.node.writes.load(Ordering::SeqCst), 0);
                f.cancel(stream, tx).await;
            }
        }
    }
}
