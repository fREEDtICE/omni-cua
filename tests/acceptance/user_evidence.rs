//! Offline checks shared by the real-user cases and negative regression examples.
//! Only inspect public SSE and observations from the target UI. Never echo raw events.
use serde_json::Value;

pub(super) fn goal(id: &str) -> String {
    let (number, label) = match id.split_once('-') {
        Some((number, _)) => (number, format!("* **用户输入（{id}）**")),
        None => (id, "* **用户输入**".to_owned()),
    };
    let (file, level) = match number {
        "23" => ("plans/e2e-v1.2.md", "## "),
        _ => ("02-e2e-test-plan.md", "#### "),
    };
    let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
    let plan = std::fs::read_to_string(docs.join(file)).expect("read E2E plan");
    let heading = format!("{level}E2E-{number} ");
    let section = plan.split_once(&heading).expect("unknown E2E case").1;
    let line = section
        .lines()
        .take_while(|s| !s.starts_with(level))
        .find(|s| s.starts_with(&label))
        .expect("missing user input");
    line.split_once("goal = \"")
        .and_then(|(_, v)| v.split_once("\"`"))
        .expect("expected a literal goal in the E2E plan")
        .0
        .to_owned()
}

pub(super) fn verified_batches(
    events: &[Value],
    remote: bool,
    calculator: bool,
) -> Option<Vec<&[Value]>> {
    let (ready, rest) = events.split_first()?;
    let (end, body) = rest.split_last()?;
    if ready["event"] != "session_ready"
        || ready["deploy_mode"] != if remote { "remote" } else { "local" }
        || end["event"] != "task_completed"
    {
        return None;
    }
    let mut frame = false;
    let mut batches = 0;
    let mut missing = false;
    let mut successful = Vec::new();
    let mut pending: Option<&Vec<Value>> = None;
    for event in body {
        match event["event"].as_str() {
            Some("frame_delta") => frame = true,
            Some("usage_update") => (),
            Some("action_planned") if frame && pending.is_none() => {
                batches += 1;
                pending = event["atoms"].as_array();
                if pending.is_none_or(Vec::is_empty) || event["step"] != batches {
                    return None;
                }
            }
            Some("action_executed") if event["step"] == batches => {
                let plan = pending.take()?;
                let receipts = event["receipts"].as_array()?;
                // A failed launch aborts the batch. Never credit its unexecuted tail.
                if calculator
                    && plan[0]["op"] == "os_open"
                    && plan[0]["target"]["kind"] == "app_id"
                    && plan[0]["target"]["value"] == "FakeNonExistentApp999"
                {
                    if missing
                        || receipts.len() != 1
                        || receipts[0]["index"] != 0
                        || receipts[0]["op"] != "os_open"
                        || receipts[0]["ok"] != false
                        || receipts[0]["error_code"] != "APP_NOT_FOUND"
                    {
                        return None;
                    }
                    missing = true;
                    continue;
                }
                if plan.len() != receipts.len() {
                    return None;
                }
                for (index, (op, ack)) in plan.iter().zip(receipts).enumerate() {
                    if ack["index"] != index
                        || !op["op"].is_string()
                        || ack["op"] != op["op"]
                        || ack["ok"] != true
                        || !ack["error_code"].is_null()
                        || (calculator
                            && op["op"] == "os_open"
                            && op["target"]["value"] == "FakeNonExistentApp999")
                    {
                        return None;
                    }
                }
                successful.push(plan.as_slice());
            }
            _ => return None,
        }
    }
    (batches > 0 && pending.is_none() && end["total_steps"] == batches).then_some(successful)
}

pub(super) fn browser_profile(profile: &Value) -> bool {
    let id = profile["default_browser"]["id"]
        .as_str()
        .unwrap_or_default();
    !id.trim().is_empty()
        && profile["installed_apps"].as_array().is_some_and(|apps| {
            apps.iter()
                .any(|a| a["id"] == id && a["category"] == "browser")
        })
}

pub(super) fn page_at_bottom(form: &Value) -> bool {
    let (Some(y), Some(limit)) = (form["top"].as_f64(), form["limit"].as_f64()) else {
        return false;
    };
    form["scrolled"] == true && y > 0.0 && limit > 0.0 && (limit - y).abs() <= 1.0
}

pub(super) fn slider_result(form: &Value) -> bool {
    form["typed"] == true
        && form["nameMatches"] == true
        && form["percent"] == 80
        && form["lastInput"] == 80
}

pub(super) fn released(s: &Value) -> bool {
    s["shift"] == false && s["down"] == false && s["keysDown"] == false && s["buttonsDown"] == false
}

pub(super) fn editor_returns(state: &Value) -> bool {
    state["returnSequenceOK"] == true && state["returns"] == serde_json::json!([5, 10, 16])
}

pub(super) fn editor_result(state: &Value) -> bool {
    state["text"] == "alpha\nbeta\ngamma\n"
        && editor_returns(state)
        && state["editing"] == true
        && state["visible"] == true
}

// Match complete left-button strokes within each execution batch. An ordinary click
// or a release in another batch cannot contribute moves to the stroke.
pub(super) fn continuous_drag(batches: &[&[Value]], moves: usize, require_start: bool) -> bool {
    let mut found = false;
    for ops in batches {
        let mut pressed = None;
        for (i, op) in ops.iter().enumerate() {
            match op["op"].as_str() {
                Some("pointer_down") if op["button"] == "left" => {
                    if pressed.replace(i).is_some() {
                        return false;
                    }
                }
                Some("pointer_up") if op["button"] == "left" => {
                    let Some(start) = pressed.take() else {
                        return false;
                    };
                    let path = &ops[start + 1..i];
                    found |= (!require_start
                        || (start > 0 && ops[start - 1]["op"] == "pointer_move"))
                        && path
                            .iter()
                            .all(|a| matches!(a["op"].as_str(), Some("pointer_move" | "sleep")))
                        && path.iter().filter(|a| a["op"] == "pointer_move").count() >= moves;
                }
                _ => (),
            }
        }
        if pressed.is_some() {
            return false;
        }
    }
    found
}

pub(super) fn smooth_drag(form: &Value) -> bool {
    let Some(values) = form["values"].as_array() else {
        return false;
    };
    let mut previous = 20;
    for v in values {
        let Some(n) = v.as_i64() else { return false };
        // Local fixture samples a 60-point travel. Reject a click or a jump over 1/4 of it.
        if !(previous..=previous + 15).contains(&n) {
            return false;
        }
        previous = n;
    }
    form["percent"] == 80
        && form["initial"] == 20
        && form["starts"] == 1
        && form["ends"] == 1
        && form["cancelled"] == false
        && previous == 80
}

pub(super) fn circle(points: &[[f64; 2]]) -> bool {
    if points.len() < 16 || !points.iter().flatten().all(|v| v.is_finite()) {
        return false;
    }
    let axis = |i: usize| {
        let (min, max) = points
            .iter()
            .map(|p| p[i])
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), n| {
                (lo.min(n), hi.max(n))
            });
        ((min + max) / 2., max - min)
    };
    let ((x, w), (y, h)) = (axis(0), axis(1));
    let first = points[0];
    let last = points[points.len() - 1];
    let gap = (last[0] - first[0]).hypot(last[1] - first[1]);
    if !(0.75..=1.35).contains(&(w / h)) || gap > 0.15 * w.max(h) {
        return false;
    }
    let radii = points.iter().map(|p| (p[0] - x).hypot(p[1] - y));
    let n = points.len() as f64;
    let mean = radii.clone().sum::<f64>() / n;
    let cv = (radii.map(|r| (r - mean).powi(2)).sum::<f64>() / n).sqrt() / mean;
    // Repeating the four corners of a square also has zero radius variance.
    let mut sectors = [false; 12];
    let angle = |p: [f64; 2]| (p[1] - y).atan2(p[0] - x);
    // Use the drawn segments (including the closing gap). Circularity 4πA/P²
    // is 1 for a circle, ~0.987 for a regular 16-gon and π/4 for any sampled square.
    let cross = |a: [f64; 2], b: [f64; 2]| (a[0] - x) * (b[1] - y) - (a[1] - y) * (b[0] - x);
    let mut twice_area = cross(last, first);
    let mut perimeter = gap;
    let mut winding = 0.;
    let mut travel = 0.;
    for pair in points.windows(2) {
        twice_area += cross(pair[0], pair[1]);
        perimeter += (pair[1][0] - pair[0][0]).hypot(pair[1][1] - pair[0][1]);
        let a = angle(pair[0]);
        let delta = angle(pair[1]) - a;
        sectors
            [(a.rem_euclid(std::f64::consts::TAU) * 12. / std::f64::consts::TAU) as usize % 12] =
            true;
        let step = delta.sin().atan2(delta.cos());
        // The canvas joins consecutive samples by chords. Reject crossings through the
        // centre, even if forward and backward angles cancel out over the stroke.
        if step.abs() > std::f64::consts::FRAC_PI_2 {
            return false;
        }
        winding += step;
        travel += step.abs();
    }
    cv <= 0.15
        && std::f64::consts::TAU * twice_area.abs() / perimeter.powi(2) >= 0.95
        && travel - winding.abs() < 0.5
        && sectors.iter().filter(|v| **v).count() >= 10
        && (winding.abs() - std::f64::consts::TAU).abs() < 0.5
}

#[test]
fn real_goals_match_the_plan_without_added_instructions() {
    assert_eq!(goal("01-safari"), "打开 Safari 浏览器。");
    assert_eq!(
        goal("01-browser"),
        "打开这台电脑的默认浏览器，访问 https://example.com。"
    );
    assert_eq!(goal("01-scroll"), "将当前网页滚动到底部。");
    assert_eq!(
        goal("11"),
        "尝试打开名为 FakeNonExistentApp999 的软件；如果电脑上没装这个软件，就改打开系统计算器并计算 12 + 34"
    );
    assert_eq!(
        goal("18"),
        "打开本机画板应用（或在当前画布上），用鼠标一笔连续画出一个闭合的圆"
    );
    assert_eq!(
        goal("16"),
        "在当前网页的名称输入框里填入“测试”，再将进度滑块从20%调到80%。确认文字和滑块值后结束。"
    );
}

#[test]
fn completion_requires_frames_and_matching_successful_receipts() {
    use serde_json::json;
    let valid_stream = |events: &[Value], remote, calculator| {
        verified_batches(events, remote, calculator).is_some()
    };
    let mut ev = vec![
        json!({"event":"session_ready","deploy_mode":"local"}),
        json!({"event":"frame_delta"}),
        json!({"event":"action_planned","step":1,"atoms":[{"op":"wheel"}]}),
        json!({"event":"action_executed","step":1,"receipts":[{"index":0,"op":"wheel","ok":true}]}),
        json!({"event":"task_completed","total_steps":1}),
    ];
    assert!(valid_stream(&ev, false, false));
    assert!(!valid_stream(&ev, true, false));
    assert!(!valid_stream(&ev[..4], false, false));
    for i in 0..ev.len() {
        let mut bad = ev.clone();
        bad.remove(i);
        assert!(!valid_stream(&bad, false, false));
    }
    let mut twice = ev.clone();
    twice.push(ev[4].clone());
    assert!(!valid_stream(&twice, false, false));
    ev[3]["receipts"][0]["op"] = json!("os_open");
    assert!(!valid_stream(&ev, false, false));
    ev[2]["atoms"][0] =
        json!({"op":"os_open","target":{"kind":"app_id","value":"FakeNonExistentApp999"}});
    ev[3]["receipts"][0] =
        json!({"op":"os_open","index":0,"ok":false,"error_code":"APP_NOT_FOUND"});
    assert!(valid_stream(&ev, false, true));
    assert!(!valid_stream(&ev, false, false));
    ev[2]["atoms"]
        .as_array_mut()
        .unwrap()
        .push(json!({"op":"sleep","ms":500}));
    assert!(
        valid_stream(&ev, false, true),
        "no receipts for an unexecuted suffix"
    );
    assert!(verified_batches(&ev, false, true).unwrap().is_empty());
    ev[3]["receipts"][0]["ok"] = json!(true);
    assert!(!valid_stream(&ev, false, true));
}

#[test]
fn e2e_16_18_replay_anonymized_ui_observations_with_misleading_final_values() {
    use serde_json::json;
    // E2E-16 reached the requested value, but required three gestures.
    let observed = json!({"starts":3,"ends":3,"initial":63,"typed":true,"nameMatches":true,
        "percent":80,"values":[55,40,63,80],"cancelled":false});
    assert!(!smooth_drag(&observed));
    // E2E-18 delivered only the same start and end point to the canvas.
    assert!(!circle(&[[756.0, 392.8], [756.0, 392.8]]));
}

#[test]
fn e2e_16_rejects_a_jump_or_interrupted_drag_independently_of_text() {
    use serde_json::json;
    let form = json!({"starts":1,"ends":1,"initial":20,"typed":true,"nameMatches":true,
        "percent":80,"lastInput":80,"values":[30,40,50,60,70,80],"cancelled":false});
    assert!(smooth_drag(&form));
    assert!(slider_result(&form));
    for key in ["typed", "nameMatches"] {
        let mut wrong_text = form.clone();
        wrong_text[key] = json!(false);
        assert!(!slider_result(&wrong_text));
        assert!(smooth_drag(&wrong_text));
    }
    for (key, v) in [
        ("values", json!([80])),
        ("values", json!([30, 45, 40, 55, 65, 80])),
        ("cancelled", json!(true)),
        ("ends", json!(0)),
        ("percent", json!(82)),
    ] {
        let mut bad = form.clone();
        bad[key] = v;
        assert!(!smooth_drag(&bad));
    }
}

#[test]
fn e2e_18_rejects_a_sampled_square_but_accepts_a_round_stroke() {
    let square = [
        [0., 0.],
        [1., 0.],
        [2., 0.],
        [3., 0.],
        [4., 0.],
        [4., 1.],
        [4., 2.],
        [4., 3.],
        [4., 4.],
        [3., 4.],
        [2., 4.],
        [1., 4.],
        [0., 4.],
        [0., 3.],
        [0., 2.],
        [0., 1.],
        [0., 0.],
    ];
    assert!(!circle(&square));
    let round: Vec<_> = (0..=16)
        .map(|i| {
            let t = f64::from(i) * std::f64::consts::TAU / 16.;
            [90. * t.cos(), 80. * t.sin()]
        })
        .collect();
    assert!(circle(&round));
}

#[test]
fn e2e_18_uses_observed_geometry_not_the_model_claim() {
    let points: Vec<_> = (0..=24)
        .map(|i| {
            let a = std::f64::consts::TAU * f64::from(i) / 24.;
            [346. + 76. * a.cos(), 220. + 76. * a.sin()]
        })
        .collect();
    assert!(circle(&points));
    let mut star = vec![points[0]];
    for i in 0..24 {
        star.extend([points[(i + 10) % 24], points[i + 1]]);
    }
    assert!(!circle(&star));
    assert!(!circle(&points[..18]));
    assert!(!circle(&[[10., 10.]; 23]));
    assert!(!circle(
        &[[1., 1.], [-1., 1.], [-1., -1.], [1., -1.]].repeat(6)
    ));
    assert!(!circle(
        &points
            .iter()
            .map(|[x, y]| [2.39 * x, *y])
            .collect::<Vec<_>>()
    ));
}

#[test]
fn e2e_01_lists_the_default_without_a_brand_or_display_filter() {
    use serde_json::json;
    let safari = json!({"id":"com.apple.Safari","category":"browser"});
    let mut p = json!({"display":{"scale_factor":2.0},"default_browser":safari,
        "installed_apps":[safari,{"id":"com.apple.calculator"}]});
    assert!(browser_profile(&p));
    p["installed_apps"] = json!([]);
    assert!(!browser_profile(&p));
    p["installed_apps"] = json!([safari,{"id":"org.mozilla.firefox","category":"browser"}]);
    assert!(browser_profile(&p));
    let edge = json!({"id":"com.microsoft.edgemac","category":"browser"});
    p["installed_apps"] = json!([safari,edge,{"id":"com.google.Chrome","category":"browser"}]);
    p["default_browser"] = edge;
    p["display"]["scale_factor"] = json!(1.0);
    assert!(browser_profile(&p));
    for bad in [json!({}), json!({"id":""}), json!({"id":"missing"})] {
        p["default_browser"] = bad;
        assert!(!browser_profile(&p));
    }
}

#[test]
fn e2e_16_click_then_split_drag_is_not_a_drag_batch() {
    use serde_json::json;
    let m = json!({"op":"pointer_move"});
    let d = json!({"op":"pointer_down","button":"left"});
    let u = json!({"op":"pointer_up","button":"left"});
    let cases = [
        json!([m,m,m,d,u,{"op":"text_input"}]),
        json!([m, d, m, m]),
        json!([m, m, m, m, u]),
    ];
    let batches: Vec<_> = cases
        .iter()
        .map(|ops| ops.as_array().unwrap().as_slice())
        .collect();
    assert!(!continuous_drag(&batches, 3, false));
    let good = json!([m, d, m, m, m, m, u]);
    let path = good.as_array().unwrap().as_slice();
    assert!(continuous_drag(&[path], 3, false));
    assert!(!continuous_drag(&[path, batches[1], batches[2]], 3, false));
    assert!(!continuous_drag(&[path], 16, true));
    assert!(!continuous_drag(&[&path[1..]], 3, true));
}

/// Local client receive times. Record only events whose complete SSE delimiter has arrived.
#[derive(Default)]
pub(super) struct Timeline {
    pub wire: Vec<u8>,
    parsed: usize,
    pub timings: Vec<(String, u128)>,
}

impl Timeline {
    pub(super) fn receive(&mut self, chunk: &[u8], us: u128) {
        self.wire.extend_from_slice(chunk);
        while let Some(i) = self.wire[self.parsed..]
            .windows(2)
            .position(|v| v == b"\n\n")
        {
            let record = std::str::from_utf8(&self.wire[self.parsed..self.parsed + i]).unwrap();
            if let Some(kind) = record.lines().find_map(|s| s.strip_prefix("event:")) {
                self.timings.push((kind.trim().to_owned(), us));
            }
            self.parsed += i + 2;
        }
    }

    pub(super) fn first_plan(&self) -> Option<Value> {
        self.wire
            .split(|&b| b == b'\n')
            .filter_map(|l| serde_json::from_slice::<Value>(l.strip_prefix(b"data:")?).ok())
            .find(|e| e["event"] == "action_planned")
    }

    pub(super) fn alpha_first(&self, state: &Value) -> Option<bool> {
        let plan = self.first_plan()?;
        let atom = &plan["atoms"][0];
        if atom["op"] != "text_input" {
            return Some(false);
        }
        if atom["text"] != "[REDACTED]" {
            return atom["text"].as_str().map(|s| s == "alpha");
        }
        let mut actions = self
            .timings
            .iter()
            .filter(|(name, _)| matches!(name.as_str(), "action_planned" | "action_executed"));
        let (start, a) = actions.next()?;
        let (end, b) = actions.next()?;
        let ack = self
            .wire
            .split(|&b| b == b'\n')
            .filter_map(|l| serde_json::from_slice::<Value>(l.strip_prefix(b"data:")?).ok())
            .find(|e| e["event"] == "action_executed")?;
        let change = state["changeTimes"].as_array()?.first()?;
        let us = change[0].as_u64()? as u128;
        if plan["step"] != 1
            || ack["step"] != 1
            || ack["receipts"][0]["op"] != "text_input"
            || ack["receipts"][0]["ok"] != true
            || start != "action_planned"
            || end != "action_executed"
            || us < *a
            || us > *b
        {
            return None;
        }
        match change[1].as_i64()? {
            1 => Some(true),
            2..=6 => Some(false),
            _ => None,
        }
    }

    pub(super) fn ack(&self) -> Option<u128> {
        self.timings
            .iter()
            .find(|(kind, _)| kind == "action_executed")
            .map(|v| v.1)
    }

    pub(super) fn ack_before_end(&self, end: Option<u128>) -> Option<bool> {
        self.ack().zip(end).map(|(ack, end)| ack < end)
    }

    // A complete, ordered stream is a stricter property than receipt timing alone.
    fn ordered_early_completion(&self, end: Option<u128>) -> bool {
        let Some(end) = end else { return false };
        let mut plans = 0;
        let mut receipts = 0;
        for (name, _) in &self.timings {
            match name.as_str() {
                "action_planned" if plans == receipts => plans += 1,
                "action_executed" if plans == receipts + 1 => receipts += 1,
                "action_executed" | "action_planned" => return false,
                _ => {}
            }
        }
        self.ack_before_end(Some(end)) == Some(true)
            && plans == receipts
            && self
                .timings
                .last()
                .is_some_and(|(name, t)| name == "task_completed" && *t >= end)
            && self.timings.windows(2).all(|pair| pair[0].1 <= pair[1].1)
    }
}

#[test]
fn e2e_08_first_receipt_timing_is_independent_of_later_failure() {
    let mut stream = Timeline::default();
    stream.receive(b"event: action_planned\n\n", 100);
    stream.receive(b"event: action_executed\n", 103);
    stream.receive(b"\n", 104);
    stream.receive(b"event: task_failed\n\n", 110);
    assert_eq!(stream.ack_before_end(Some(105)), Some(true));
    assert_eq!(stream.ack_before_end(Some(104)), Some(false));
    assert_eq!(stream.ack_before_end(Some(103)), Some(false));
    assert_eq!(stream.ack_before_end(None), None);
    assert!(!stream.ordered_early_completion(Some(105)));
}

#[test]
fn e2e_08_incomplete_receipt_has_unknown_timing() {
    let mut stream = Timeline::default();
    stream.receive(b"event: action_planned\n\nevent: action_executed\n", 100);
    assert_eq!(stream.ack_before_end(Some(105)), None);
}

#[test]
fn e2e_08_only_count_a_complete_receipt_before_eof() {
    assert_eq!(
        goal("08"),
        "依次输入三行内容：第一行 alpha、第二行 beta、第三行 gamma，每行后按回车"
    );
    let mut stream = Timeline::default();
    stream.receive(
        b"event: action_planned\n\nevent: action_executed\ndata: {}\n",
        100,
    );
    assert_eq!(stream.ack(), None);
    stream.receive(b"\n", 104);
    assert_eq!(stream.ack(), Some(104));
    stream.receive(b"event: task_completed\n\n", 110);
    assert!(stream.ordered_early_completion(Some(105)));
    for end in [None, Some(103), Some(104)] {
        assert!(!stream.ordered_early_completion(end));
    }
    for payload in [
        "event: action_planned\n\nevent: action_executed\n\nevent: task_completed\n\n",
        "event: action_executed\n\nevent: action_planned\n\n",
    ] {
        let mut bad = Timeline::default();
        bad.receive(payload.as_bytes(), 100);
        assert!(!bad.ordered_early_completion(Some(101)));
    }
}

pub(super) fn first_receipt_turn(events: &str) -> Option<u64> {
    let mut plan = None;
    let mut ack = None;
    for line in events.lines() {
        let row: Value = serde_json::from_str(line).ok()?;
        let event = &row["event"];
        let kind = event["event"].as_str()?;
        if !matches!(kind, "action_planned" | "action_executed") {
            continue;
        }
        let turn = row["turn"].as_u64().filter(|n| *n > 0)?;
        match (kind, event["step"].as_u64()?) {
            ("action_planned", 1) if plan.is_none() => plan = Some(turn),
            ("action_executed", 1) if plan == Some(turn) && ack.is_none() => ack = Some(turn),
            (_, step) if step > 1 && ack.is_some() => (),
            _ => return None,
        }
    }
    ack
}

#[test]
fn e2e_08_do_not_substitute_a_later_model_turn_for_missing_evidence() {
    let plan = r#"{"turn":3,"event":{"event":"action_planned","step":1}}"#;
    let ack = r#"{"turn":3,"event":{"event":"action_executed","step":1}}"#;
    let later = r#"{"turn":4,"event":{"event":"action_executed","step":2}}"#;
    assert_eq!(first_receipt_turn(&[plan, ack, later].join("\n")), Some(3));
    for lines in [
        vec![plan, later],
        vec![ack],
        vec![plan, "{", later],
        vec![plan, r#"{"turn":3,"event":"withheld"}"#, later],
        vec![
            plan,
            r#"{"turn":4,"event":{"event":"action_executed","step":1}}"#,
        ],
        vec![plan, ack, ack],
        vec![
            plan,
            ack,
            r#"{"turn":4,"event":{"event":"action_executed","step":1}}"#,
        ],
    ] {
        assert_eq!(first_receipt_turn(&lines.join("\n")), None);
    }
}

#[test]
fn e2e_16_corrected_value_and_single_drag_are_independent() {
    use serde_json::json;
    let form = json!({"typed":true,"nameMatches":true,"percent":80,"lastInput":80,
        "starts":3,"ends":3,"initial":78,"values":[20,90,78,80],"cancelled":false});
    assert!(!smooth_drag(&form));
    assert!(slider_result(&form));
    for (key, value) in [
        ("typed", json!(false)),
        ("nameMatches", json!(false)),
        ("lastInput", Value::Null),
        ("lastInput", json!(78)),
        ("percent", json!(89)),
    ] {
        let mut wrong = form.clone();
        wrong[key] = value;
        assert!(!slider_result(&wrong));
    }
}

#[test]
fn e2e_08_late_client_receipt_does_not_invalidate_correct_editor_input() {
    use serde_json::json;
    let mut t = Timeline::default();
    t.receive(b"event: action_planned\n\n", 26_223);
    t.receive(b"event: action_executed\n\n", 26_240);
    t.receive(b"event: task_completed\n\n", 7_029_000);
    assert!(!t.ordered_early_completion(Some(0)));
    let state = json!({"text":"alpha\nbeta\ngamma\n","returns":[5,10,16],"returnSequenceOK":true,"editing":true,"visible":true});
    assert!(editor_result(&state));
    for (key, value) in [
        ("text", json!("alpha\nbeta\ngamma")),
        ("returns", json!([])),
        ("returns", json!([5, 11, 16])),
        ("visible", json!(false)),
        ("editing", json!(false)),
    ] {
        let mut wrong = state.clone();
        wrong[key] = value;
        assert!(!editor_result(&wrong));
    }
}

#[test]
fn e2e_08_rejects_equal_length_lines_in_wrong_order_followed_by_paste() {
    use serde_json::json;
    // gamma, beta, alpha produce exactly the same three Return offsets.
    let mut state = json!({"text":"alpha\nbeta\ngamma\n","returns":[5,10,16],
        "editing":true,"visible":true,"returnSequenceOK":false});
    assert!(!editor_result(&state));
    state["returnSequenceOK"] = Value::Null;
    assert!(!editor_result(&state));
}

#[test]
fn e2e_08_16_require_released_keys_and_buttons_beyond_shift_and_left() {
    use serde_json::json;
    let idle = json!({"shift":false,"down":false,"keysDown":false,"buttonsDown":false});
    assert!(released(&idle));
    for field in ["keysDown", "buttonsDown", "shift", "down"] {
        let mut state = idle.clone();
        state[field] = json!(true);
        assert!(!released(&state));
        state[field] = Value::Null;
        assert!(!released(&state));
    }
}

#[test]
fn e2e_01_requires_real_scroll_and_final_bottom_position() {
    use serde_json::json;
    let form = json!({"top":1599.5,"limit":1600,"scrolled":true});
    assert!(page_at_bottom(&form));
    for (key, value) in [
        ("scrolled", json!(false)),
        ("top", json!(0)),
        ("top", json!(1598)),
        ("top", json!(1603)),
        ("limit", Value::Null),
    ] {
        let mut wrong = form.clone();
        wrong[key] = value;
        assert!(!page_at_bottom(&wrong));
    }
    assert!(!page_at_bottom(&json!({"top":0,"limit":0,"scrolled":true})));
}

#[test]
fn e2e_08_redacted_input_needs_a_corresponding_editor_change() {
    let mut log = Timeline::default();
    log.receive(b"event: action_planned\ndata: {\"event\":\"action_planned\",\"step\":1,\"atoms\":[{\"op\":\"text_input\",\"text\":\"[REDACTED]\"}]}\n\n",100);
    assert_eq!(log.alpha_first(&serde_json::json!({})), None);
    log.receive(b"event: action_executed\ndata: {\"event\":\"action_executed\",\"step\":1,\"receipts\":[{\"op\":\"text_input\",\"ok\":true}]}\n\n",130);
    let first = |t, v| log.alpha_first(&serde_json::json!({"changeTimes":[[t,v]]}));
    assert_eq!(first(117, 1), Some(true));
    assert_eq!(first(117, 3), Some(false));
    assert_eq!(first(117, -1), None);
    assert_eq!(first(95, 1), None);
    assert_eq!(first(132, 1), None);
}
