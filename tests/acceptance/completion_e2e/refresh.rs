use super::*;

fn shade(value: u8) -> Option<String> {
    grayscale(&vec![value; 640 * 400])
}

async fn stale_after_action(
    source: fn(u64) -> Option<String>,
) -> (Session, MockRemoteDevice, tokio::task::JoinHandle<String>) {
    let (mut session, dev, task) = launch(source, 4).await;
    send(&mut session, CLICK.to_string()).await;
    publish_after_execution(&dev).await;
    let (observed, reply) = session.turn().await;
    assert!(image_count(&observed) >= 1);
    assert_message(&observed, "settled, frame_seq=2");
    assert!(observed.to_string().contains(&source(2).unwrap()));
    assert_eq!(dev.publish_next_frame(), 3);
    tokio::time::sleep(Duration::from_millis(100)).await;
    reply.send(FINISH.to_string()).unwrap();
    (session, dev, task)
}

#[tokio::test]
async fn e2e_14_json_stale_completion_requests_new_decision_with_latest_image() {
    for same_pixels in [true, false] {
        let source: fn(u64) -> Option<String> = if same_pixels {
            |_| shade(200)
        } else {
            |n| match n {
                1 => shade(10),
                2 => shade(200),
                _ => shade(100),
            }
        };
        let (mut session, dev, mut task) = stale_after_action(source).await;
        let (refresh, reply) = tokio::select! {
            result = &mut task => panic!(
                "stale JSON completion terminated early: {:?}",
                result
                    .unwrap()
                    .lines()
                    .filter(|line| line.starts_with("event:"))
                    .collect::<Vec<_>>()
            ),
            next = session.turn() => next,
        };
        assert_message(&refresh, "completion_deferred");
        assert_message(&refresh, r#""frame_seq":3"#);
        assert!(refresh.to_string().contains(&source(3).unwrap()));
        assert_eq!(dev.executed_ops.lock().unwrap().len(), 3);
        reply
            .send(json!({"done":true,"summary":"fresh decision"}).to_string())
            .unwrap();
        let events = assert_terminal(&task.await.unwrap(), "task_completed");
        assert_eq!(events.last().unwrap()["summary"], "fresh decision");
        assert_eq!(events.last().unwrap()["total_steps"], 1);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["event"] == "action_planned")
                .count(),
            1
        );
        assert_eq!(dev.executed_ops.lock().unwrap().len(), 3);
        let status = session.status().await;
        assert_eq!(status["completed_tasks"], 1);
        assert_eq!(status["pending_queue_len"], 0);
    }
}

#[tokio::test]
async fn e2e_14_json_stale_refresh_is_bounded_and_keeps_relay_closed() {
    let source: fn(u64) -> Option<String> = |n| shade((n as u8).wrapping_mul(60));
    let (mut session, dev, mut task) = stale_after_action(source).await;
    let (_, reply) = tokio::select! {
        result = &mut task => panic!(
            "stale JSON completion terminated early: {:?}",
            result
                .unwrap()
                .lines()
                .filter(|line| line.starts_with("event:"))
                .collect::<Vec<_>>()
        ),
        next = session.turn() => next,
    };
    assert!(
        session
            .steer("enqueue", "queued after stale reload")
            .await
            .is_success()
    );
    assert_eq!(dev.publish_next_frame(), 4);
    tokio::time::sleep(Duration::from_millis(100)).await;
    reply.send(FINISH.to_string()).unwrap();
    assert_failure(task, "stale").await;
    assert_eq!(dev.executed_ops.lock().unwrap().len(), 3);
    let status = session.status().await;
    assert_eq!(status["completed_tasks"], 0);
    assert_eq!(status["pending_queue_len"], 0);
}
