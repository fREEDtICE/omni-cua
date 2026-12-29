"""Exercise gate baselines with an integration branch, a topic and a diverged target."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]


class GateBaseTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.repo = Path(temp.name)
        self.env = {
            k: v for k, v in os.environ.items()
            if not k.startswith(("GIT_", "GITHUB_"))
            and k not in ("BASE_REF", "PR_BASE_SHA", "GC_WAVE", "ALLOW_LAYER_COCHANGE", "ALLOW_PROTECTED_TEST_EDIT")
        }
        self.env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", PYTHONDONTWRITEBYTECODE="1")
        self.git("init", "-q", "-b", "feature")
        self.git("config", "user.name", "Gate test")
        self.git("config", "user.email", "gate@example.invalid")
        self.main = self.commit("main")
        self.git("update-ref", "refs/remotes/origin/main", self.main)
        self.integration = self.commit("integration")
        self.git("update-ref", "refs/remotes/origin/team/integration", self.integration)
        self.topic = self.commit("topic")
        self.git("update-ref", "refs/remotes/origin/feature", self.topic)
        self.git("config", "branch.feature.gh-merge-base", "team/integration")

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.repo, env=self.env, text=True).strip()

    def commit(self, name):
        (self.repo / name).write_text(name)
        self.git("add", name)
        self.git("commit", "-qm", name)
        return self.git("rev-parse", "HEAD")

    def resolve(self, *args, **env):
        return subprocess.run(
            ["bash", str(ROOT / "scripts/resolve-gate-base.sh"), *args],
            env={**self.env, **env}, cwd=self.repo, capture_output=True, text=True,
        )

    def check_base(self, expected, *args, **env):
        result = self.resolve(*args, **env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), expected)

    def test_local_config_and_overrides(self):
        self.check_base(self.integration)
        self.check_base(self.main, BASE_REF="origin/main")
        self.check_base(self.integration, "origin/team/integration", BASE_REF="origin/main")
        self.check_base(self.main, self.main)

    def test_own_push_branch_is_not_a_target(self):
        self.git("config", "--unset", "branch.feature.gh-merge-base")
        self.git("config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*")
        self.git("branch", "-u", "origin/feature")
        self.check_base(self.main)

    def test_remote_shorthand_cannot_be_shadowed_by_local_branch(self):
        self.git("branch", "origin/main")
        self.check_base(self.main, "origin/main")
        self.check_base(self.main, BASE_REF="origin/main")
        self.git("update-ref", "-d", "refs/remotes/origin/main")
        self.assertNotEqual(self.resolve("origin/main").returncode, 0)

    def test_pr_target_wins_even_for_final_merge_to_main(self):
        self.check_base(self.main, "HEAD", GITHUB_BASE_REF="main", BASE_REF="origin/feature")
        self.check_base(self.integration, GITHUB_BASE_REF="team/integration")
        self.git("update-ref", "refs/remotes/origin/main", self.integration)
        self.check_base(self.main, GITHUB_BASE_REF="main", PR_BASE_SHA=self.main)

    def install_gate_scripts(self):
        shutil.copytree(ROOT / "scripts", self.repo / "scripts", ignore=shutil.ignore_patterns("__pycache__"))
        (self.repo / "docs").mkdir()
        self.git("add", "scripts")
        self.git("update-ref", "refs/remotes/origin/main", self.commit("baseline"))

    def hook(self, **env):
        return subprocess.run(
            ["bash", str(ROOT / ".githooks/pre-commit")], cwd=self.repo,
            env={**self.env, **env}, capture_output=True, text=True,
        )

    def test_hook_checks_topic_and_local_changes_and_preserves_main_gate(self):
        # A rule has already landed on the integration branch. A new implementation
        # change is isolated there, but the accumulated diff to main is still mixed.
        self.install_gate_scripts()
        self.git("update-ref", "refs/remotes/origin/team/integration", self.commit("AGENTS.md"))
        self.commit("scripts/topic.py")
        topic = self.hook()
        self.assertEqual(topic.returncode, 0, topic.stderr)
        self.git("branch", "origin/main")
        final = self.hook(BASE_REF="origin/main")
        self.assertNotEqual(final.returncode, 0)
        self.assertIn("Cross-layer", final.stderr)
        (self.repo / "AGENTS.md").write_text("local rule")
        local = self.hook()
        self.assertNotEqual(local.returncode, 0)
        self.assertIn("Cross-layer", local.stderr)

    def test_gc_requires_non_growth_against_both_target_and_main(self):
        self.install_gate_scripts()
        extra = self.repo / "extra"
        extra.write_text("one\ntwo\nthree\n")
        self.git("add", "extra")
        self.git("commit", "-qm", "growth on integration")
        self.git("update-ref", "refs/remotes/origin/team/integration", "HEAD")
        extra.write_text("one\ntwo\n")
        growth = self.hook(GC_WAVE="1")
        self.assertNotEqual(growth.returncode, 0)
        self.assertIn("GC-WAVE VIOLATION", growth.stderr)
        extra.unlink()
        (self.repo / "topic").unlink()
        cleanup = self.hook(GC_WAVE="1")
        self.assertEqual(cleanup.returncode, 0, cleanup.stderr)
        self.git("update-ref", "-d", "refs/remotes/origin/main")
        self.assertNotEqual(self.hook(GC_WAVE="1").returncode, 0)

    def integration_cleanup(self):
        self.install_gate_scripts()
        extra = self.repo / "extra"
        extra.write_text("one\ntwo\nthree\n")
        self.git("add", "extra")
        self.git("commit", "-qm", "previous growth")
        self.git("update-ref", "refs/remotes/origin/codex/runtime-agent-base", "HEAD")
        extra.write_text("one\ntwo\n")
        return extra

    def test_integrated_gc_counts_only_cleanup_and_audits_main(self):
        extra = self.integration_cleanup()
        target = "origin/codex/runtime-agent-base"
        self.git("branch", target, self.main)
        result = self.hook(BASE_REF=target, GC_WAVE="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("main cumulative +3 -> +2", result.stdout)
        self.git("config", "branch.feature.gh-merge-base", "codex/runtime-agent-base")
        self.assertEqual(self.hook(GC_WAVE="1").returncode, 0)
        (self.repo / "untracked").write_text("four\nfive\n")
        self.assertNotEqual(self.hook(GC_WAVE="1").returncode, 0)
        (self.repo / "untracked").unlink()
        extra.write_text("one\ntwo\nthree\n")
        self.assertNotEqual(self.hook(GC_WAVE="1").returncode, 0)
        extra.write_text("one\n")
        self.git("update-ref", "-d", "refs/remotes/origin/main")
        self.assertNotEqual(self.hook(GC_WAVE="1").returncode, 0)

    def test_coincident_tips_keep_the_integration_audit(self):
        self.integration_cleanup()
        target = "codex/runtime-agent-base"
        head = self.git("rev-parse", "HEAD")
        self.git("update-ref", "refs/remotes/origin/main", head)
        for env in (dict(BASE_REF="origin/" + target), dict(GITHUB_BASE_REF=target, PR_BASE_SHA=head)):
            with self.subTest(env=env):
                result = self.hook(GC_WAVE="1", **env)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("main cumulative +0 -> -1", result.stdout)
        main = self.hook(GITHUB_BASE_REF="main", PR_BASE_SHA=head, GC_WAVE="1")
        self.assertEqual(main.returncode, 0, main.stderr)
        self.assertNotIn("main cumulative", main.stdout)

    def test_direct_gc_ignores_shadow_branch_and_requires_remote(self):
        self.integration_cleanup()
        target = "origin/codex/runtime-agent-base"
        self.git("branch", target, self.main)

        def check():
            return subprocess.run(
                ["python3", "scripts/check-anti-bloat.py", "--base", target, "--gc-wave"],
                cwd=self.repo, env=self.env, capture_output=True, text=True,
            )

        result = check()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("main cumulative +3 -> +2", result.stdout)
        self.git("update-ref", "-d", "refs/remotes/" + target)
        self.assertNotEqual(check().returncode, 0)

    def test_integrated_gc_requires_actual_event_target(self):
        self.integration_cleanup()
        target = "codex/runtime-agent-base"
        self.git("update-ref", "refs/remotes/origin/team/integration", "HEAD")
        self.assertNotEqual(self.hook(GC_WAVE="1").returncode, 0)
        result = self.hook(GITHUB_BASE_REF=target, GC_WAVE="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("main cumulative +3 -> +2", result.stdout)
        other = self.hook(GITHUB_BASE_REF="team/integration", BASE_REF="origin/" + target, GC_WAVE="1")
        self.assertNotEqual(other.returncode, 0)

    def test_diverged_target_uses_the_fork_point(self):
        self.git("checkout", "-q", "--detach", self.integration)
        new_tip = self.commit("target-only")
        self.git("update-ref", "refs/remotes/origin/team/integration", new_tip)
        self.git("checkout", "-q", "feature")
        self.check_base(self.integration)

    def test_missing_or_unrelated_target_fails_closed(self):
        self.git("checkout", "-q", "--orphan", "orphan")
        unrelated = self.commit("unrelated")
        self.git("checkout", "-q", "feature")
        for args, env in [
            (["origin/missing"], {}), ([unrelated], {}), ([""], {}),
            ([], {"GITHUB_BASE_REF": "missing"}), ([], {"GITHUB_EVENT_NAME": "pull_request"}),
            ([], {"GITHUB_BASE_REF": "main", "PR_BASE_SHA": "missing"}),
            (["--help"], {}), (["origin/main", "HEAD"], {}),
        ]:
            with self.subTest(args=args, env=env):
                result = self.resolve(*args, **env)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
