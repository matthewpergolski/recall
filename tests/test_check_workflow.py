"""CI and git hooks call the local scripts. They do not reimplement the rules."""

from __future__ import annotations

import json
import re
import shutil
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

from tests.git_env import without_hook_git
from tests.test_check_version_bump import git, init_repo, write_crate

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/pr-checks.yml"


def version_step(values: dict[str, str]) -> str:
    """The shell of the version-bump job, with GitHub's expressions filled in."""
    job = WORKFLOW.read_text(encoding="utf-8").split("\n  version-bump:\n", 1)[1]
    block = re.search(r"(?m)^        run: \|\n((?:          .*\n|\n)+)", job)
    assert block is not None, "the version-bump job has no run block"
    return re.sub(
        r"\$\{\{ *([\w.]+) *\}\}",
        lambda match: values.get(match.group(1), ""),
        textwrap.dedent(block.group(1)),
    )


class DevBranchVersionTests(unittest.TestCase):
    """Run the real version-bump step. main is at 0.7.3, so a batch on dev is 0.7.4."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = init_repo(Path(tmp.name) / "repo", "0.7.3")
        self.event = Path(tmp.name) / "event.json"
        (self.repo / "scripts").mkdir()
        for name in ("check_version_bump.py", "git_env.py"):
            shutil.copy(ROOT / "scripts" / name, self.repo / "scripts" / name)
        self.main = self.sha()
        git(self.repo, "checkout", "-q", "-b", "dev")

    def sha(self) -> str:
        return git(self.repo, "rev-parse", "HEAD").strip()

    def commit(self, path: str, version: str | None = None) -> str:
        """Commit a new file at `path`, and the crate version when one is given."""
        target = self.repo / path
        target.parent.mkdir(exist_ok=True)
        target.write_text("changed\n", encoding="utf-8")
        if version:
            write_crate(self.repo, version)
        git(self.repo, "add", path, "Cargo.toml", "Cargo.lock")
        git(self.repo, "commit", "-q", "-m", path)
        return self.sha()

    def run_step(self, values: dict[str, str], event: dict) -> subprocess.CompletedProcess[str]:
        self.event.write_text(json.dumps(event), encoding="utf-8")
        env = without_hook_git()
        env["GITHUB_EVENT_PATH"] = str(self.event)
        return subprocess.run(
            ["bash", "-c", version_step(values)],
            cwd=self.repo,
            capture_output=True,
            text=True,
            check=False,
            env=env,
        )

    def pull_request(self, base: str, head: str) -> subprocess.CompletedProcess[str]:
        return self.run_step(
            {
                "github.event_name": "pull_request",
                "github.ref": "refs/pull/1/merge",
                "github.event.pull_request.base.sha": base,
                "github.event.pull_request.head.sha": head,
            },
            {"pull_request": {"labels": []}},
        )

    def push(self, branch: str, before: str, head: str) -> subprocess.CompletedProcess[str]:
        # GitHub has already moved the branch when the workflow fetches it.
        git(self.repo, "update-ref", f"refs/remotes/origin/{branch}", head)
        return self.run_step(
            {
                "github.event_name": "push",
                "github.ref": f"refs/heads/{branch}",
                "github.event.before": before,
                "github.sha": head,
            },
            {"commits": []},
        )

    def assert_passes(self, result: subprocess.CompletedProcess[str]) -> None:
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("version-bump: ok", result.stdout)

    def assert_refused(self, result: subprocess.CompletedProcess[str], wanted: str) -> None:
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(f"Set Cargo.toml and Cargo.lock to {wanted}", result.stderr)

    def test_first_src_change_into_dev_passes(self) -> None:
        head = self.commit("src/one.rs", "0.7.4")
        self.assert_passes(self.pull_request(self.main, head))
        self.assert_passes(self.push("dev", self.main, head))

    def test_second_src_change_into_dev_shares_the_number(self) -> None:
        dev = self.commit("src/one.rs", "0.7.4")
        head = self.commit("src/two.rs")
        self.assert_passes(self.pull_request(dev, head))
        self.assert_passes(self.push("dev", dev, head))

    def test_docs_change_into_dev_passes_when_dev_equals_main(self) -> None:
        head = self.commit("docs/one.md")
        self.assert_passes(self.pull_request(self.main, head))
        self.assert_passes(self.push("dev", self.main, head))

    def test_docs_change_into_dev_passes_when_dev_is_one_step_ahead(self) -> None:
        dev = self.commit("src/one.rs", "0.7.4")
        head = self.commit("docs/one.md")
        self.assert_passes(self.pull_request(dev, head))
        self.assert_passes(self.push("dev", dev, head))

    def test_src_change_into_dev_without_a_new_number_is_refused(self) -> None:
        head = self.commit("src/one.rs")
        self.assert_refused(self.pull_request(self.main, head), "0.7.4")
        self.assert_refused(self.push("dev", self.main, head), "0.7.4")

    def test_second_step_above_main_is_refused(self) -> None:
        dev = self.commit("src/one.rs", "0.7.4")
        head = self.commit("src/two.rs", "0.7.5")
        self.assert_refused(self.pull_request(dev, head), "0.7.4")
        self.assert_refused(self.push("dev", dev, head), "0.7.4")

    def test_release_push_judges_the_batch_against_the_old_main(self) -> None:
        self.commit("src/one.rs", "0.7.4")
        self.commit("src/two.rs")
        good = self.commit("docs/one.md")
        self.assert_passes(self.push("main", self.main, good))
        bad = self.commit("src/three.rs", "0.7.5")
        self.assert_refused(self.push("main", self.main, bad), "0.7.4")


class CheckWorkflowTests(unittest.TestCase):
    def test_pr_workflow_strips_with_write_and_calls_the_scripts(self) -> None:
        text = (ROOT / ".github/workflows/pr-checks.yml").read_text(encoding="utf-8")
        self.assertIn("opened", text)
        self.assertIn("edited", text)
        self.assertIn("synchronize", text)
        self.assertIn("pull-requests: write", text)
        self.assertIn("scripts/check_pr_body.py", text)
        self.assertIn("--github", text)
        self.assertIn("scripts/check_version_bump.py", text)
        self.assertIn("scripts/check_identity.py", text)
        self.assertNotIn("CURSOR_AGENT_PR_BODY", text)

    def test_checks_run_on_pushes_to_main_and_dev(self) -> None:
        text = WORKFLOW.read_text(encoding="utf-8")
        push = re.search(r"(?m)^  push:\n    branches: \[(.+)\]$", text)
        assert push is not None, "the workflow has no push branches"
        self.assertEqual(push.group(1).split(", "), ["main", "dev"])

    def test_install_hooks_is_idempotent_and_does_not_replace_another_path(self) -> None:
        import os
        import shutil
        import subprocess
        import tempfile

        script = ROOT / "scripts" / "install-git-hooks.sh"
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            (repo / "scripts").mkdir(parents=True)
            shutil.copy(script, repo / "scripts" / "install-git-hooks.sh")
            subprocess.run(
                ["git", "init", "-q", "-b", "main"],
                cwd=repo,
                check=True,
                env=without_hook_git(),
            )
            first = subprocess.run(
                ["bash", "scripts/install-git-hooks.sh"],
                cwd=repo,
                capture_output=True,
                text=True,
                check=False,
                env=without_hook_git(),
            )
            self.assertEqual(first.returncode, 0, first.stderr)
            second = subprocess.run(
                ["bash", "scripts/install-git-hooks.sh"],
                cwd=repo,
                capture_output=True,
                text=True,
                check=False,
                env=without_hook_git(),
            )
            self.assertEqual(second.returncode, 0, second.stderr)
            got = subprocess.run(
                ["git", "config", "--get", "core.hooksPath"],
                cwd=repo,
                capture_output=True,
                text=True,
                check=True,
                env=without_hook_git(),
            ).stdout.strip()
            self.assertEqual(got, ".githooks")
            subprocess.run(
                ["git", "config", "core.hooksPath", "custom-hooks"],
                cwd=repo,
                check=True,
                env=without_hook_git(),
            )
            blocked = subprocess.run(
                ["bash", "scripts/install-git-hooks.sh"],
                cwd=repo,
                capture_output=True,
                text=True,
                check=False,
                env=without_hook_git(),
            )
            self.assertNotEqual(blocked.returncode, 0, blocked.stdout)
            still = subprocess.run(
                ["git", "config", "--get", "core.hooksPath"],
                cwd=repo,
                capture_output=True,
                text=True,
                check=True,
                env=without_hook_git(),
            ).stdout.strip()
            self.assertEqual(still, "custom-hooks")

    def test_hooks_call_the_shared_scripts(self) -> None:
        pre_commit = ROOT / ".githooks/pre-commit"
        self.assertTrue(pre_commit.is_file(), "add .githooks/pre-commit")
        self.assertIn("check_version_bump.py", pre_commit.read_text(encoding="utf-8"))
        commit_msg = (ROOT / ".githooks/commit-msg").read_text(encoding="utf-8")
        self.assertIn("check_identity.py", commit_msg)
        pre_push = (ROOT / ".githooks/pre-push").read_text(encoding="utf-8")
        self.assertIn("check.sh", pre_push)
        self.assertIn("check_version_bump.py", pre_push)
        self.assertIn("origin/main", pre_push)
        check = (ROOT / "scripts/check.sh").read_text(encoding="utf-8")
        self.assertIn("check_version_bump.py", check)
        self.assertIn("install-git-hooks.sh", check)
        installer = ROOT / "scripts/install-git-hooks.sh"
        self.assertTrue(installer.is_file(), "add scripts/install-git-hooks.sh")
        self.assertIn("core.hooksPath", installer.read_text(encoding="utf-8"))
        wrapper = ROOT / "scripts/pr_body_check"
        self.assertTrue(wrapper.is_file(), "add scripts/pr_body_check")
        self.assertIn("check_pr_body.py", wrapper.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
