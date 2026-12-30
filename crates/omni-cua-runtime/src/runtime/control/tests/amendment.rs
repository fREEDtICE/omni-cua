use super::*;

#[test]
fn amend_keeps_committed_checklist_ids_retirement_and_progress_while_reset_replaces_task() {
    let (_dir, c) = setup();
    let checklist: Checklist = serde_json::from_value(json!({
        "items": {"7":{"id":7,"description":"窗口","status":"verified","evidence_refs":["frame_1"]},
            "9":{"id":9,"description":"字号","status":"unknown","evidence_refs":[]}},
        "retired": [11]
    }))
    .unwrap();
    {
        let mut run = c.lock();
        let token = run.request(0).unwrap();
        run.consume(0, token, checklist).unwrap();
        run.progress = "已提交进度".into();
    }
    steer(&c, SteerMode::SteerAmend, "修订");
    {
        let run = c.lock();
        let items = &run.state.task.checklist.items;
        assert_eq!(
            (
                items.len(),
                items[&7].description.as_str(),
                items[&9].description.as_str()
            ),
            (2, "窗口", "字号")
        );
        assert_eq!(items[&7].status, crate::planner::Status::Unknown);
        assert!(items[&7].evidence_refs.is_empty());
        assert_eq!(run.progress, "已提交进度");
        let mut list = run.state.task.checklist.clone();
        assert!(list.decide(
                r#"{"progress":"复用","criteria_updates":[{"id":11,"op":"add","description":"旧编号"}],"tool":"inspect","arguments":{"queries":[{"type":"screenshot"}]}}"#,
                &Default::default()
            ).is_err());
    }
    steer(&c, SteerMode::PreemptReset, "全新任务");
    let run = c.lock();
    assert!(
        run.state.task.checklist.items.is_empty()
            && run.progress.is_empty()
            && run.state.task.amendments.is_empty()
    );
}
