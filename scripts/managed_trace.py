#!/usr/bin/env python3
"""Summarize an opt-in managed task locally. Never include raw text in the report."""
import argparse
import collections
import html
import json
import os
from pathlib import Path

TERMINALS = {"task_completed", "task_failed", "task_cancelled", "task_stagnated"}
ROLES = ("planner", "vision", "ax", "hybrid")
LABELS = {"initial_plan": "首轮规划", "planner_correction": "纠正输出", "recheck": "重新核验",
          "dispatch": "执行委派", "assignment_result": "核验委派", "batch_feedback": "批后决策",
          "inspection_result": "核验补证"}
COLORS = dict(planner="#2856aa", vision="#058478", ax="#803dad", hybrid="#a54b71",
              device="#b04e20", observe="#bb8510", validation="#804830")


def read(path):
    try:
        return json.loads(path.read_bytes())
    except (OSError, ValueError):
        return None


def union(spans, start, end):
    """Time covered at least once, clipped to the measurement window."""
    total, cursor = 0, start
    for a, b in sorted(spans):
        total += max(0, min(b, end) - max(cursor, a))
        cursor = max(cursor, b)
    return total


def pairs(events, opening, closing):
    starts = {}
    for ev in events:
        key = ev["turn"], ev.get("operation_id")
        if ev["event"] == opening:
            starts[key] = ev["us"]
        if (ev["event"] == closing or (closing == "device_receipt" and ev["event"] == "device_error")) and key in starts:
            yield starts.pop(key), ev["us"], ev["turn"]


def decision(events):
    names = {e["event"]: e for e in events}
    if error := names.get("planner_rejection"):
        if "expected criteria only" in str(error.get("reason")):
            return "清单模式被拒"
        return "规划被拒"
    if "report_accepted" in names:
        return "完成报告" if names["report_accepted"]["completed"] else "受阻报告"
    if "planner_tool" in names:
        return {"dispatch_agent": "派发", "inspect": "补证",
                "report_task_result": "尝试报告"}.get(names["planner_tool"].get("tool"), "其他")
    if "assignment_error" in names:
        if names["assignment_error"]["reason"] == "unterminated action":
            return "指令未闭合"
        if names.get("call_end", {}).get("error"):
            return "工具调用出错"
        return "委派中断"
    if "stage_report" in names:
        return "阶段报告" if names["stage_report"]["valid"] else "报告被拒"
    if "batch_end" in names:
        return "操作批次" if names["batch_end"]["calls"] else "请求观测"
    return "未决或中断"


def wire_info(path, row, issues):
    meta_path = path / "meta.json"
    if not meta_path.is_file():
        issues.append([row["turn"], "missing_meta"])
        return
    meta = read(meta_path)
    if not isinstance(meta, dict) or not all(k in meta for k in ("request", "response", "status", "outcome", "chunks")):
        issues.append([row["turn"], "invalid_meta"])
        return
    row["wire"] = [meta.get("request"), meta.get("response")]
    if meta["outcome"] != row["outcome"] or meta["status"] != row["status"]:
        issues.append([row["turn"], "inconsistent_meta"])
    for state, name, size in [(meta["request"], "request.json", row["request_bytes"]),
                              (meta["response"], "response.sse" if (path / "response.sse").exists()
                               else "response.json", row["response_bytes"])]:
        # A cancelled connection can have no HTTP response at all. Its lack
        # of an entity is an observed outcome, not a missing trace file.
        if (name.startswith("response.") and state == "no_response" and size == 0
                and row["status"] is None and row["outcome"] != "complete"):
            continue
        file = path / name
        if state != "saved" or not file.is_file() or file.stat().st_size != size:
            issues.append([row["turn"], name, state])
            continue
        if name == "response.sse" and row["outcome"] == "complete" and 200 <= (row["status"] or 0) < 300:
            # A local cut is not an upstream terminator. Never infer it from usage.
            with file.open("rb") as src:
                if any(line.strip() in (b"data: [DONE]", b"data:[DONE]") for line in src):
                    row["stream_end_unix_us"] = meta.get("last_chunk_unix_us")
    if sum(n for _, n in meta["chunks"]) != row["response_bytes"]:
        issues.append([row["turn"], "chunk_size_mismatch"])


def request(path, turn, events, issues):
    def get(tag):
        return next((e for e in events if e["event"] == tag), {})
    info, start, end = get("turn_start"), get("request_start"), get("request_end")
    for key in ("turn_start", "request_start", "request_end"):
        if sum(e["event"] == key for e in events) != 1:
            issues.append([turn, key])
    role = info.get("role")
    if role not in ROLES:
        issues.append([turn, "unknown_role"])
    origin = start.get("us")
    def delta(tag):
        at = get(tag).get("us")
        return at-origin if at is not None and origin is not None else None
    usage = {}
    for event in events:
        if event["event"] == "provider_usage":
            usage.update({k: n for k, n in event.items() if type(n) is int and n >= 0})
    row = dict(turn=turn, parent=info.get("parent_turn"), role=role, trigger=info.get("trigger"),
               start_us=origin, end_us=end.get("us"), duration_us=delta("request_end"),
               first_byte_us=delta("first_byte"), first_content_us=delta("first_content"),
               first_line_us=delta("line"), decision=decision(events),
               status=end.get("status"), outcome=end.get("outcome"),
               request_bytes=start.get("request_bytes"), response_bytes=end.get("response_bytes"),
               receipts=sum(e["event"] == "action_executed" for e in events),
               usage={k: usage.get(k) for k in ("prompt_tokens", "completion_tokens",
                      "prompt_cache_hit_tokens", "reasoning_tokens")})
    wire_info(path / f"turn-{turn:03}", row, issues)
    return row


def first_owner(observation, events, rows):
    starts = [e.get("run_id") for e in events if e["event"] == "run_start"]
    op = observation.get("first_operation_id")
    if not op or not starts or not starts[0] or starts != [observation.get("trace_run_id")]:
        return None
    actions = [e for e in events if e["event"] in ("action_planned", "action_executed")]
    if len(actions) < 2 or [e["event"] for e in actions[:2]] != ["action_planned", "action_executed"]:
        return None
    owner = actions[0]["turn"]
    if any(e.get("step") != 1 or e["turn"] != owner for e in actions[:2]):
        return None
    if any((e.get("step") or 0) <= 1 for e in actions[2:]):
        return None
    registered = [e for e in events if e["event"] == "registered" and e.get("step") == 1]
    if len(registered) != 1 or registered[0]["turn"] != owner or registered[0].get("operation_id") != op:
        return None
    matching = [r for r in rows if r["turn"] == owner]
    if len(matching) != 1 or matching[0]["role"] not in ("vision", "hybrid"):
        return None
    return owner


def client_metrics(observation, events, rows, issues=None):
    timings = observation["sse"]
    ready = next((us for tag, us in timings if tag == "session_ready"), None)
    term = next((us for tag, us in timings if tag in TERMINALS), None)
    acks = [us for tag, us in timings if tag == "action_executed"]
    owner = first_owner(observation, events, rows)
    tail = next((r.get("stream_end_unix_us") for r in rows if r["turn"] == owner), None)
    signal = [tag for tag, _ in timings if tag in ("action_planned", "action_executed")]
    expected = [e["event"] for e in events if e["event"] in ("action_planned", "action_executed")]
    if (signal != expected or (acks and (not owner or observation.get("ack_us") != acks[0]))
            or (acks and tail != observation.get("model_end_us"))
            or [t for t, _ in timings if t in TERMINALS] != [e["event"] for e in events if e["event"] in TERMINALS]
            or any(b[1] < a[1] for a, b in zip(timings, timings[1:]))):
        if issues is not None:
            issues.append(["client_trace_mismatch"])
        tail = None
    if issues:
        tail = None
    submit = observation.get("client_submit_us")
    return dict(startup_us=ready-submit if ready and submit else None,
                first_ack_us=acks[0]-ready if ready and acks else None,
                last_ack_us=acks[-1]-ready if ready and acks else None,
                ready_terminal_us=term-ready if term and ready else None,
                submit_terminal_us=term-submit if term and submit else None,
                after_last_ack_us=term-acks[-1] if term and acks else None,
                first_ack_turn=owner, stream_end_minus_ack_us=tail-acks[0] if tail and acks else None,
                client_acks=len(acks), editor_ok=observation.get("editor_ok"),
                returns_ok=observation.get("returns_ok"), released=observation.get("released"))


def summarize(path, observation=None):
    closed = path / "closed.json"
    health = read(closed) if closed.is_file() else None
    issues = [] if health == {"errors": 0, "dropped": 0} else [["trace_incomplete", health]]
    events = []
    try:
        lines = (path / "events.jsonl").read_bytes().splitlines()
    except OSError:
        lines = []
        issues.append(["missing_events"])
    for seq, line in enumerate(lines, 1):
        try:
            row = json.loads(line)
            if (not isinstance(row["event"]["event"], str) or type(row["turn"]) is not int
                    or type(row["elapsed_us"]) is not int or row["seq"] != seq):
                raise ValueError
            events.append(dict(row["event"], turn=row["turn"], us=row["elapsed_us"]))
        except (KeyError, ValueError, TypeError):
            issues.append([seq, "missing_event"])
    events.sort(key=lambda e: e["us"])
    tasks = [e for e in events if e["event"] in TERMINALS]
    if len(tasks) != 1:
        issues.append(["terminals", len(tasks)])
    start = next((e["us"] for e in events if e["event"] == "session_ready"), None)
    last = tasks[-1] if tasks else (events[-1] if events else {"us": 0})
    end = last["us"]
    by_turn = collections.defaultdict(list)
    for e in events:
        if e["turn"]:
            by_turn[e["turn"]].append(e)
    rows, unsent = [], []
    for turn, group in sorted(by_turn.items()):
        if any(e["event"] == "request_start" for e in group):
            rows.append(request(path, turn, group, issues))
        elif any(e["event"] == "request_end" for e in group):
            issues.append([turn, "missing_request_start"])
        else:
            unsent.append(turn)
    spans = [(r["role"], r["start_us"], r["end_us"], r["turn"]) for r in rows
             if None not in (r["start_us"], r["end_us"]) and r["role"] in ROLES]
    for k, begin, finish in [("device", "device_submit", "device_receipt"),
                            ("observe", "observe_start", "observe_end"),
                            ("validation", "validation_start", "planner_validation")]:
        spans.extend((k, a, b, turn) for a, b, turn in pairs(events, begin, finish))
    covered = lambda subset: union([(a, b) for k, a, b, _ in spans if k in subset], start, end)
    timing = {} if start is None or not tasks else dict(wall_us=end-start, model_us=covered(ROLES),
                                           other_us=end-start-covered(COLORS),
                                           by_track_us={k: covered([k]) for k in COLORS})
    res = dict(issues=issues, terminal=last["event"] if tasks else None,
               ready_us=start, end_us=end, timing=timing, calls=len(rows), unsent=unsent,
               by_role=collections.Counter(r["role"] for r in rows),
               by_decision=collections.Counter(r["decision"] for r in rows),
               usage_missing=sum(None in (r["usage"]["prompt_tokens"], r["usage"]["completion_tokens"]) for r in rows),
               spans=spans, requests=rows)
    if observation is not None:
        res["client"] = client_metrics(observation, events, rows, issues)
        if res["client"]["client_acks"] != sum(r["receipts"] for r in rows):
            issues.append(["ack_count_mismatch"])
    return res


def sec(v):
    return "—" if v is None else f"{v/1e6:.3f}"


def render(data):
    duration = data["end_us"] or 1
    timing = data["timing"]
    out = ["""<!doctype html><html lang="zh"><meta charset="UTF-8">
<title>Runtime · 执行时间轴</title><style>
body{margin:3% auto;padding:0 3%;max-width:1450px;color:#172b43;background:#f7f9fc;font:15px/1.6 system-ui}
header,section{background:white;padding:1.4rem;border:1px solid #dae2ea;border-radius:12px;margin:18px 0;overflow:auto}
h1,h2,p{margin:0 0 .65rem}h2{font-size:19px}.track{display:grid;grid-template-columns:95px 1fr;align-items:center}
.lane{position:relative;height:30px;background:repeating-linear-gradient(90deg,#dae3ed 0 1px,transparent 1px 10%)}
.lane a{position:absolute;top:4px;min-width:2px;line-height:22px;height:22px;text-align:center;color:white;
text-decoration:none;overflow:hidden;border-radius:3px}small{color:#56687f}
table{font-size:14px;width:100%;white-space:nowrap;border-collapse:collapse;font-variant-numeric:tabular-nums}
td,th{text-align:right;border-bottom:1px solid #e0e8f0;padding:8px}tr:target,tr:hover{background:#fff1c9}
</style><header><small>OMNI-CUA / RUNTIME · W1</small><h1>执行时间轴</h1>"""]
    terminal = data["terminal"] or "无终态"
    quality = "采集存在缺口" if data["issues"] else "采集记录齐全"
    out.append(f'<b>{terminal}　·　{data["calls"]} 次请求　·　{quality}</b>')
    out.append(f'<p>服务端就绪至终态 {sec(timing.get("wall_us"))} s　模型请求覆盖 {sec(timing.get("model_us"))} s'
               f'　未归入轨道 {sec(timing.get("other_us"))} s　缺少用量 {data["usage_missing"]} 次</p>')
    if c := data.get("client"):
        out.append(f'<p>客户端就绪至首回执 {sec(c["first_ack_us"])} s　末回执 {sec(c["last_ack_us"])} s'
                   f'　终态 {sec(c["ready_terminal_us"])} s　收到 {c["client_acks"]} 条动作回执</p>')
    out.append('</header><section><h2>并行轨道</h2><p>从运行开始计时，点击色块查看请求。重叠区间只计一次。</p>')
    for track, color in COLORS.items():
        out.append(f'<div class="track"><b>{track}</b><div class="lane">')
        for k, a, b, turn in data["spans"]:
            if k == track:
                out.append(f'<a href="#t{turn}" title="{sec(a)}–{sec(b)} s" '
                           f'style="background:{color};left:{100*a/duration}%;width:{100*(b-a)/duration}%">{turn or ""}</a>')
        out.append('</div></div>')
    ticks = ''.join(f'<span>{duration*i/1e7:.1f}s</span>' for i in range(0, 11, 2))
    out.append(f'<div style="margin-left:95px;display:flex;justify-content:space-between">{ticks}</div></section>')
    out.append('<section><h2>逐请求归因</h2><p>时间单位为秒。首字节、首正文和首行从发出该请求起算。'
               '首行指执行方收到的完整指令。缺测显示为 —，截停的流仅统计实收区间。</p><table><thead><tr>')
    out.extend(f"<th>{name}</th>" for name in
               "序号 角色 前轮 触发 输出或结果 起点 首字节 首正文 首行 请求时长 HTTP 流状态 回执 输入 输出 缓存".split())
    out.append('</tr></thead><tbody>')
    for r in data["requests"]:
        out.append(f'<tr id="t{r["turn"]}">')
        usage = r["usage"]
        for value in [r["turn"], r["role"], r["parent"], LABELS.get(r["trigger"]), r["decision"],
                      sec(r["start_us"]), sec(r["first_byte_us"]), sec(r["first_content_us"]), sec(r["first_line_us"]),
                      sec(r["duration_us"]), r["status"], r["outcome"], r["receipts"],
                      usage["prompt_tokens"], usage["completion_tokens"], usage["prompt_cache_hit_tokens"]]:
            out.append("<td>"+("—" if value is None else html.escape(str(value)))+"</td>")
        out.append("</tr>")
    return "".join(out)+"</tbody></table></section></html>"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("task", type=Path, help="one private task directory")
    parser.add_argument("--client", type=Path, help="matching single-path user JSON with client SSE times")
    parser.add_argument("--output", required=True, type=Path, help="new private output folder")
    args = parser.parse_args()
    os.umask(0o077)
    observation = None
    if args.client:
        observation, = read(args.client)["observations"]
    data = summarize(args.task, observation)
    args.output.mkdir(mode=0o700)
    (args.output/"summary.json").write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf8")
    (args.output/"timeline.html").write_text(render(data), encoding="utf8")
    print(data["terminal"], data["calls"], "requests,", len(data["issues"]), "capture issues")
    return int(bool(data["issues"]))


if __name__ == "__main__":
    raise SystemExit(main())
