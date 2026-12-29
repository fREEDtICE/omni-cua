"""Small clock fixtures for the offline W1 report. No desktop or model."""
import json
import tempfile
import unittest
from pathlib import Path
from managed_trace import render, summarize, union


class Trace(unittest.TestCase):
    def setUp(self):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        self.path = Path(d.name)
        self.turn = self.path / "turn-001"
        self.turn.mkdir()
        self.body = b"data: [DONE]\n\n"
        (self.turn / "request.json").write_bytes(b"{}")
        (self.turn / "response.sse").write_bytes(self.body)
        (self.path / "closed.json").write_text('{"dropped":0,"errors":0}')
        self.client = dict(trace_run_id="run", first_operation_id="o", ack_us=142, model_end_us=150,
                           sse=[("session_ready", 100), ("action_planned", 120), ("action_executed", 142),
                                ("task_completed", 160)])
        self.events = [
            (5, "session_ready", {}), (8, "turn_start", {"role": "vision", "config": "private"}),
            (10, "request_start", {"request_bytes": 2}), (13, "first_byte", {}),
            (16, "first_content", {}), (20, "line", {}), (22, "device_submit", {}),
            (33, "device_receipt", {}), (34, "action_executed", {"step": 1}), (35, "observe_start", {}),
            (40, "request_end", {"outcome": "complete", "status": 200, "response_bytes": len(self.body)}),
            (47, "observe_end", {}), (55, "task_completed", {"summary": "<script>private</script>"}),
            (0, "run_start", {"run_id": "run"}), (20, "registered", {"operation_id": "o", "step": 1}),
            (21, "action_planned", {"step": 1})]
        self.meta = dict(request="saved", response="saved", status=200, outcome="complete",
                         last_chunk_unix_us=150, chunks=[[30, len(self.body)]])

    def summary(self):
        (self.turn / "meta.json").write_text(json.dumps(self.meta))
        with (self.path / "events.jsonl").open("w") as out:
            for i, (us, name, info) in enumerate(self.events, 1):
                print(json.dumps(dict(turn=int(i > 1), elapsed_us=us, seq=i, event=dict(event=name, **info))), file=out)
        return summarize(self.path, self.client)

    def test_overlap_clipped_and_redacted(self):
        self.assertEqual(union([(0, 5), (1, 7), (8, 18)], 3, 10), 6)
        data = self.summary()
        self.assertEqual(data["issues"], [])
        self.assertEqual(data["timing"]["model_us"], 30)
        self.assertEqual(data["timing"]["wall_us"], 50)
        self.assertEqual(data["timing"]["other_us"], 13)
        self.assertEqual(data["client"]["stream_end_minus_ack_us"], 8)
        self.assertEqual(data["requests"][0]["first_line_us"], 10)
        self.assertNotIn("private", render(data)+json.dumps(data))
        self.assertEqual(render(data).count('href="#t1"'), 3)
        self.assertNotIn("#tNone", render(data))

    def test_abort_does_not_imply_stream_end_or_zero_tokens(self):
        self.events[10][2]["outcome"] = self.meta["outcome"] = "aborted"
        self.client["model_end_us"] = None
        data = self.summary()
        self.assertIsNone(data["client"]["stream_end_minus_ack_us"])
        self.assertIsNone(data["requests"][0]["usage"]["prompt_tokens"])

    def test_cancelled_before_headers_is_observed(self):
        self.events[10][2].update(outcome="aborted", status=None, response_bytes=0)
        self.events = [e for e in self.events if e[1] not in
                       ("first_byte", "line", "first_content", "action_executed", "action_planned", "device_submit", "device_receipt")]
        self.client["sse"] = [self.client["sse"][0], self.client["sse"][-1]]
        self.meta.update(outcome="aborted", status=None, response="no_response", chunks=[])
        (self.turn / "response.sse").unlink()
        self.assertEqual(self.summary()["issues"], [])

    def test_no_early_credit_for_wrong_role_owner_run_or_stream_end(self):
        from copy import deepcopy
        source = self.events, self.client
        for kind in ("role", "plan", "run", "end", "missing", "operation", "bad_order"):
            self.events, self.client = deepcopy(source)
            with self.subTest(kind=kind):
                if kind=="role":
                    self.events[1][2]["role"]="planner"
                elif kind=="plan":
                    self.events.insert(5,(19,"action_planned",{"step":2}))
                elif kind=="run":
                    self.client["trace_run_id"]="wrong"
                elif kind=="end":
                    self.client["model_end_us"]=130
                elif kind == "operation":
                    self.client["first_operation_id"] = "wrong"
                elif kind == "bad_order":
                    self.client["sse"].reverse()
                else:
                    self.client.pop("trace_run_id", None)
                self.assertIsNone(self.summary()["client"]["stream_end_minus_ack_us"])

    def test_partial_usage_and_repeated_chunks(self):
        self.events.append((38,"provider_usage",{"prompt_tokens":7}))
        self.assertEqual(self.summary()["usage_missing"],1)
        self.events.append((39,"provider_usage",{"prompt_tokens":8,"completion_tokens":0}))
        report=self.summary()
        self.assertEqual(report["usage_missing"],0)
        self.assertEqual(report["requests"][0]["usage"]["prompt_tokens"],8)

    def test_failed_device_duration(self):
        self.events[7]=(33,"device_error",{})
        self.assertEqual(self.summary()["timing"]["by_track_us"]["device"],11)

    def test_cancel_before_worker_and_truncated_file(self):
        self.events=self.events[:2]+[(16,"task_cancelled",{})]
        self.assertEqual(self.summary()["calls"],0)
        for row in (b"",b'{"seq":1',b'\xff'):
            (self.path/"events.jsonl").write_bytes(row)
            data=summarize(self.path)
            self.assertEqual(data["calls"],0)
            self.assertTrue(data["issues"])
            self.assertIn("采集存在缺口",render(data))

    def test_gap_and_missing_tail(self):
        (self.path / "closed.json").unlink()
        (self.turn / "response.sse").write_bytes(b"cut")
        data = self.summary()
        self.assertIn(["trace_incomplete", None], data["issues"])
        self.assertIn([1, "response.sse", "saved"], data["issues"])
        self.assertIsNone(data["client"]["stream_end_minus_ack_us"])


if __name__ == "__main__":
    unittest.main()
