use super::*;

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
        answer(&tx, dispatch()).await;
        let (body, agent) = f.next().await;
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
