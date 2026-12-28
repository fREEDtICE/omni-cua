"""Offline acceptance tests. Run with python3 .agents/skills/omni-cua-evolution-review/test_review.py."""
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SKILL = Path(__file__).resolve().parent
ROOT = SKILL.parents[2]
NOTE = """---
layer: K4
authority: reference
---

# 判断场景
**适用** 模块
**判断** 原因
**下一次** 操作
**去向** 建议
**状态** 观察中

## 证据

- `pr-1` 首次发现
"""


class ReviewTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.cli = self.root / SKILL.relative_to(ROOT) / "review.py"
        self.cli.parent.mkdir(parents=True)
        shutil.copyfile(SKILL / "review.py", self.cli)
        self.note = self.root / "docs/learnings/decision.md"
        self.note.parent.mkdir(parents=True)
        self.note.write_text(NOTE, encoding="utf-8")

    def invoke(self, *args, ok=True):
        proc = subprocess.run(
            [sys.executable, str(self.cli), *args], capture_output=True,
            text=True, encoding="utf-8", cwd=self.note.parent,
        )
        self.assertEqual(proc.returncode, 0 if ok else 1, proc.stderr)
        return proc.stdout if ok else proc.stderr

    def test_empty_review_does_not_write(self):
        self.note.unlink()
        self.assertIn("0/3", self.invoke())
        self.assertFalse((self.root / "runs").exists())
        self.assertFalse(list(self.note.parent.iterdir()))

    def test_repeat_is_candidate_not_promotion(self):
        self.assertNotIn("建议复核", self.invoke())
        text = NOTE + "- `pr-2` 同一根因\n"
        self.note.write_text(text, encoding="utf-8")
        self.assertIn("2 个事件", self.invoke())
        self.assertEqual(self.note.read_text(encoding="utf-8"), text)
        for state in ("已覆盖", "已归档"):
            self.note.write_text(text.replace("观察中", state), encoding="utf-8")
            self.assertNotIn("建议复核", self.invoke())

    def test_major_one_off(self):
        self.note.write_text(NOTE.replace("观察中", "待确认"), encoding="utf-8")
        self.assertIn("待确认，1 个事件", self.invoke())

    def test_retry_is_not_new_evidence(self):
        self.note.write_text(NOTE + "- `pr-1` 重跑\n", encoding="utf-8")
        self.assertIn("事件重复", self.invoke(ok=False))

    def test_wrong_layer_and_missing_evidence_block_ack(self):
        self.invoke("--pending-ci", "17.1")
        for bad in (NOTE.replace("K4", "K1"), NOTE.split("## 证据")[0]):
            self.note.write_text(bad, encoding="utf-8")
            self.invoke("--reviewed-ci", "17.1", ok=False)
        self.note.write_text(NOTE, encoding="utf-8")
        self.assertIn("17.1", self.invoke())

    def test_wave_threshold_and_idempotent_sweep(self):
        for key in ("pr-1", "pr-1", "wave-two"):
            self.assertNotIn("深度复盘", self.invoke("--wave", key))
        self.assertIn("深度复盘", self.invoke("--wave", "pr-3"))
        self.assertIn("深度复盘", self.invoke("--wave", "pr-4"))
        for _ in range(2):
            out = self.invoke("--swept", "pr-1", "wave-two", "pr-3")
            self.assertIn("1/3 pr-4", out)
        self.assertIn("1/3 pr-4", self.invoke("--wave", "pr-3"))

    def test_unknown_wave_does_not_clear_other_work(self):
        self.invoke("--wave", "pr-1")
        self.invoke("--swept", "pr-1", "pr-9", ok=False)
        self.assertIn("1/3 pr-1", self.invoke())

    def test_ci_attempts_do_not_count_as_waves(self):
        for attempt in ("87.1", "87.1", "87.2"):
            self.assertIn("0/3", self.invoke("--pending-ci", attempt))
        out = self.invoke("--reviewed-ci", "87.1")
        self.assertIn("87.2", out)
        self.assertNotIn("87.1", self.invoke("--pending-ci", "87.1"))

    def test_only_identifiers_are_accepted(self):
        self.invoke("--wave", "../outside", ok=False)
        self.invoke("--pending-ci", "log text", ok=False)
        self.assertFalse((self.root / "runs").exists())

    def test_symlink_does_not_redirect_progress(self):
        (self.root / "runs").symlink_to(self.note.parent, target_is_directory=True)
        self.assertIn("符号链接", self.invoke("--wave", "pr-1", ok=False))
        self.assertEqual(list(self.note.parent.iterdir()), [self.note])

    def test_project_hook_is_a_static_reminder(self):
        config = json.loads((ROOT / ".codex/hooks.json").read_text(encoding="utf-8"))
        command = config["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"]
        self.assertRegex(command, r"^echo '[^'\n]+'$")
        path = str((SKILL / "SKILL.md").relative_to(ROOT).as_posix())
        self.assertIn(path, command)
        gate = (SKILL.parent / "omni-cua-pr-gate/SKILL.md").read_text(encoding="utf-8")
        self.assertLess(gate.index("../" + SKILL.name + "/SKILL.md"), gate.index("## Step 4"))


if __name__ == "__main__":
    unittest.main()
