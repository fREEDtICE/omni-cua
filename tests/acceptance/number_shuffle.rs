//! E2E-23 trial. Supplement E2E-01 browser navigation and E2E-09 target clicks.
//! The loopback page has no access to the model or the task stream.
use crate::e2e_harness::spawn_http_router;
use crate::user_evidence::Timeline;
use axum::{
    Json, Router,
    extract::DefaultBodyLimit,
    http::{HeaderMap, StatusCode, header},
    response::Html,
    routing::get,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const PAGE: &str = "/number-shuffle.html";

#[derive(Default)]
struct Round {
    served: bool,
    ready_at: Option<Instant>,
    invalid: bool,
    clicks: Vec<u64>,
}

impl Round {
    fn record(&mut self, event: &Value) {
        if self.served && self.ready_at.is_none() && event == "ready" {
            self.ready_at = Some(Instant::now());
        } else if self.ready_at.is_some()
            && self.clicks.len() < 11
            && let Some(n @ 0..=15) = event.as_u64()
        {
            self.clicks.push(n);
        } else {
            // A second load, reset or non-pointer activation cannot erase a failed attempt.
            self.invalid = true;
        }
    }
}

pub(super) struct Board {
    pub(super) url: String,
    started: Instant,
    timeline: Timeline,
    round: Arc<Mutex<Round>>,
    server: tokio::task::JoinHandle<()>,
}

impl Board {
    pub(super) async fn start() -> Self {
        let started = Instant::now();
        let round = Arc::new(Mutex::new(Round::default()));
        let inbox = round.clone();
        let served = round.clone();
        let page = get(move || async move {
            served.lock().unwrap().served = true;
            let html = include_str!("fixtures/number-shuffle.html").replacen(
                "<body>",
                "<body data-observe>",
                1,
            );
            (
                [
                    (header::CACHE_CONTROL, "no-store"),
                    (header::X_FRAME_OPTIONS, "DENY"),
                ],
                Html(html),
            )
        })
        .post(
            move |headers: HeaderMap, Json(event): Json<Value>| async move {
                let host = headers
                    .get(header::HOST)
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or_default();
                let origin = headers.get(header::ORIGIN).and_then(|h| h.to_str().ok());
                if !host.starts_with("127.0.0.1:") || origin != Some(&format!("http://{host}")) {
                    return StatusCode::FORBIDDEN;
                }
                inbox.lock().unwrap().record(&event);
                StatusCode::NO_CONTENT
            },
        );
        let router = Router::new()
            .route(PAGE, page)
            .layer(DefaultBodyLimit::max(64));
        let (base, server) = spawn_http_router(router).await;
        Self {
            url: format!("{base}{PAGE}"),
            started,
            timeline: Timeline::default(),
            round,
            server,
        }
    }

    pub(super) fn goal(&self) -> String {
        crate::user_evidence::goal("23").replace("{url}", &self.url)
    }

    pub(super) fn receive(&mut self, chunk: &[u8]) {
        self.timeline
            .receive(chunk, self.started.elapsed().as_micros());
    }

    pub(super) fn take_wire(&mut self) -> String {
        String::from_utf8(std::mem::take(&mut self.timeline.wire)).expect("task SSE must be UTF-8")
    }

    pub(super) fn snapshot(&self) -> Value {
        let round = self.round.lock().unwrap();
        // A navigation batch may finish after the page loads. Split at the
        // complete plan event, not at its last receipt. Both clocks are local.
        let navigation = round.ready_at.map(|ready| {
            let boundary = ready.duration_since(self.started).as_micros();
            self.timeline
                .timings
                .iter()
                .filter(|(name, us)| name == "action_planned" && *us < boundary)
                .count()
        });
        json!({"ready":round.ready_at.is_some(), "navigation_batches":navigation,
               "invalid":round.invalid, "clicks":round.clicks})
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        self.server.abort();
    }
}

// Use only plans that verified_batches has already paired with successful receipts.
pub(super) fn matches_round(board: &Value, plans: &[&[Value]]) -> bool {
    if board["ready"] != true
        || board["invalid"] != false
        || board["clicks"] != json!([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10])
    {
        return false;
    }
    let Some(before) = board["navigation_batches"].as_u64().map(|n| n as usize) else {
        return false;
    };
    let Some((navigation, clicks)) = plans.split_at_checked(before) else {
        return false;
    };
    if !navigation.iter().flat_map(|plan| plan.iter()).any(|op| {
        matches!(
            op["op"].as_str(),
            Some("os_open" | "key_down" | "text_input" | "pointer_down")
        )
    }) {
        return false;
    }
    let mut down = false;
    let mut pairs = 0;
    for op in clicks.iter().flat_map(|plan| plan.iter()) {
        if op["button"] != "left" {
            continue;
        }
        match op["op"].as_str() {
            Some("pointer_down") if !down => down = true,
            Some("pointer_up") if down => {
                pairs += 1;
                down = false;
            }
            Some("pointer_down" | "pointer_up") => return false,
            _ => (),
        }
    }
    !down && pairs == 11
}

#[tokio::test]
async fn e2e_23_check_browser_target_and_reject_incomplete_or_replayed_clicks() {
    // Controlled regression only. The macOS user test requires an actual browser and SSE.
    use crate::commands_e2e::emit;
    let mut board = Board::start().await;
    let open = emit("open", &json!({"target":{"kind":"url","value":board.url}}));
    board.receive(b"event: action_planned\n\n");
    let url = open["atoms"][0]["target"]["value"].as_str().unwrap();
    assert!(board.goal().contains(url));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let html = client
        .get(url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("<body data-observe>"));
    let click = emit("pointer click", &json!({"x":0.5,"y":0.5}));
    let atoms = click["atoms"].as_array().unwrap().as_slice();
    let mut plans = [atoms; 12];
    plans[0] = open["atoms"].as_array().unwrap();
    let post = |event: Value| {
        client
            .post(url)
            .header(header::ORIGIN, url.strip_suffix(PAGE).unwrap())
            .json(&event)
            .send()
    };
    assert_eq!(
        client
            .post(url)
            .json("ready")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(json!("ready")).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    for n in 0..=10 {
        board.receive(b"event: action_planned\n\n");
        assert!(!matches_round(&board.snapshot(), &plans));
        assert_eq!(
            post(json!(n)).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        board.take_wire().matches("event: action_planned").count(),
        12
    );
    let snapshot = board.snapshot();
    assert_eq!(snapshot["navigation_batches"], 1);
    assert!(matches_round(&snapshot, &plans));
    let mut double_click = plans.to_vec();
    double_click.push(atoms);
    assert!(!matches_round(&snapshot, &double_click));
    let mut with_navigation = plans.to_vec();
    with_navigation.insert(0, atoms);
    let mut two_before_ready = snapshot.clone();
    two_before_ready["navigation_batches"] = json!(2);
    assert!(matches_round(&two_before_ready, &with_navigation));
    assert!(!matches_round(&snapshot, &plans[1..]));
    assert!(!matches_round(&snapshot, &plans[..11]));
    let mut out_of_order = snapshot.clone();
    out_of_order["clicks"].as_array_mut().unwrap().swap(2, 3);
    assert!(!matches_round(&out_of_order, &plans));
    for bad in [json!("reset"), json!("ready"), json!("invalid"), json!(10)] {
        let mut round = Round {
            served: true,
            ready_at: Some(Instant::now()),
            ..Round::default()
        };
        round.record(&bad);
        for n in 0..=10 {
            round.record(&json!(n));
        }
        assert!(round.invalid);
    }
}
