"""Offline report checks. No device, model or test process is launched."""
from contextlib import redirect_stdout
from io import StringIO
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

RUNNER = Path(__file__).with_name("test-e2e.py")
runner = runpy.run_path(str(RUNNER))


class AttributionTests(unittest.TestCase):
    def setUp(self):
        self.report = {"layer": "user", "passed": 1, "total": 4, "exit_code": 101,
                       "tests": {"ok": "ok", "a": "FAILED", "b": "FAILED", "c": "incomplete"}}
        self.model = {"attribution": "model", "reason": "verifier misread",
                      "evidence": "turn 6", "engineering_exclusion": "same image and UI readback"}
        self.engineering = {"attribution": "engineering", "reason": "wrong coordinate conversion",
                            "evidence": "replay of step 2"}

    def review(self, notes):
        return runner["attribution"](self.report, notes)

    def test_no_inference_from_failure_or_incomplete_run(self):
        self.report["observations"] = [{"failure": "step_limit", "drag_ok": False}]
        result = self.review({})
        self.assertEqual(set(result["failures"]), {"a", "b", "c"})
        self.assertEqual(result["engineering_fixes"], [])
        for record in result["failures"].values():
            self.assertEqual(record["attribution"], "undetermined")
            self.assertEqual(record["action"], "collect_evidence")

    def test_only_engineering_enters_fix_list(self):
        result = self.review({"a": self.model, "b": self.engineering,
                              "c": {"attribution": "undetermined", "reason": "missing focus"}})
        self.assertEqual(result["engineering_fixes"], ["b"])
        self.assertEqual(result["failures"]["a"]["action"], "no_model_fix")
        self.assertEqual(result["failures"]["b"]["action"], "fix_engineering")
        self.assertEqual(result["failures"]["c"]["reason"], "missing focus")
        self.assertEqual(self.report["tests"]["a"], "FAILED")

    def test_reject_unsupported_classifications(self):
        for note in [dict(self.model, engineering_exclusion="  "), dict(self.model, evidence=[]),
                     dict(self.engineering, evidence=""), dict(self.engineering, reason=None),
                     {"attribution": "pass"}, dict(self.model, action="fix_engineering"), {}, None]:
            with self.subTest(note=note), self.assertRaises(ValueError):
                self.review({"a": note})
        for key in ["ok", "absent", "c"]:
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.review({key: self.model})
        self.report["layer"] = "regression"
        with self.assertRaises(ValueError):
            self.review({"a": self.model})

    def test_runner_writes_pending_entries_without_guessing(self):
        names = ["live_macos::real_user::e2e_" + suffix for suffix in ("01_scroll", "08", "11")]
        listing = "".join(f"{name}: test\n" for name in names)
        run = subprocess.CompletedProcess([], 101, f"test {names[0]} ... ok\ntest {names[1]} ... FAILED\n")
        main = runner["main"]
        with tempfile.TemporaryDirectory() as tmp, patch.dict(main.__globals__, {"ROOT": Path(tmp)}), \
                patch("os.chdir"), redirect_stdout(StringIO()), patch.object(sys, "platform", "darwin"), \
                patch.object(sys, "argv", ["test-e2e.py", "user", "--provider", "ollama", "--model", "test"]), \
                patch("subprocess.check_output", return_value=listing), patch("subprocess.run", return_value=run):
            self.assertEqual(main(), 1)
            report, = (Path(tmp) / "runs").glob("*-user.json")
            data = json.loads(report.read_text(encoding="utf-8"))
            self.assertEqual(data["tests"], dict(zip(names, ["ok", "FAILED", "incomplete"])))
            self.assertEqual(set(data["failures"]), set(names[1:]))
            self.assertEqual(data["engineering_fixes"], [])
            self.assertEqual(data["passed"], 1)
            self.assertEqual(data["exit_code"], 101)
            if os.name == "posix":
                self.assertEqual(report.stat().st_mode & 0o777, 0o600)

    def test_review_refuses_credentials_before_creating_a_file(self):
        token = "FAKE" * 5
        for prefix in ["sk-", "ghp_", "github_pat_", "bEaReR ", "Bearer\t", r"\u0073k-", ""]:
            notes = {"source": "run.json", "failures": {
                "a": dict(self.model, evidence=prefix + token)
            }}
            env = {} if prefix else {"DEEPSEEK_API_KEY": token}
            bodies = [json.dumps(self.report), json.dumps(notes)]
            with self.subTest(prefix=prefix), patch.dict(os.environ, env, clear=True), \
                    patch.object(Path, "read_text", side_effect=bodies), \
                    patch("builtins.open") as output, redirect_stdout(StringIO()):
                with self.assertRaisesRegex(ValueError, "credentials"):
                    runner["review"](Path("run.json"), Path("notes.json"))
                output.assert_not_called()

    def test_offline_cli_preserves_original_and_failure_exit(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "run.json"
            notes = Path(tmp) / "notes.json"
            original = json.dumps(self.report)
            path.write_text(original, encoding="utf-8")
            for source, status in [("other.json", 2), (path.name, 1)]:
                notes.write_text(json.dumps({"source": source, "failures": {"a": self.model}}),
                                 encoding="utf-8")
                proc = subprocess.run([sys.executable, str(RUNNER), "--review", str(path), str(notes)],
                                      capture_output=True, text=True)
                self.assertEqual(proc.returncode, status, proc.stderr)
            self.assertEqual(path.read_text(encoding="utf-8"), original)
            output, = Path(tmp).glob("*-review.json")
            result = json.loads(output.read_text(encoding="utf-8"))
            for field in ("tests", "passed", "total", "exit_code"):
                self.assertEqual(result[field], self.report[field])
            self.assertEqual(result["failures"]["a"]["attribution"], "model")
            self.assertEqual(result["failures"]["b"]["attribution"], "undetermined")


if __name__ == "__main__":
    unittest.main()
