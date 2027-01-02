"""scripts/versions.py names the last commit of each version on main."""

from __future__ import annotations

import subprocess
import tempfile
import unittest
from pathlib import Path

from tests.git_env import without_hook_git
from tests.test_check_version_bump import git, init_repo, write_crate

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "versions.py"


class VersionsTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = init_repo(Path(tmp.name) / "repo", "0.7.3")

    def commit(self, subject: str, version: str | None = None) -> str:
        (self.repo / "README.md").write_text(subject, encoding="utf-8")
        if version:
            write_crate(self.repo, version)
        git(self.repo, "commit", "-q", "-a", "-m", subject)
        git(self.repo, "update-ref", "refs/remotes/origin/main", "HEAD")
        return git(self.repo, "rev-parse", "HEAD").strip()[:7]

    def versions(self, *args: str) -> str:
        return subprocess.run(
            ["python3", str(SCRIPT), *args],
            cwd=self.repo,
            capture_output=True,
            text=True,
            check=True,
            env=without_hook_git(),
        ).stdout

    def test_each_version_names_the_last_commit_of_its_batch(self) -> None:
        self.commit("batch one, first", "0.7.4")
        older = self.commit("batch one, last")
        self.commit("batch two, first", "0.7.5")
        newest = self.commit("batch two, last")
        self.assertIn(f"git switch --detach {older}\n", self.versions("0.7.4"))
        self.assertIn(f"git switch --detach {newest}\n", self.versions("0.7.5"))
        listed = [line.split()[:2] for line in self.versions().splitlines() if line.startswith("  0.")]
        self.assertEqual([row[0] for row in listed], ["0.7.5", "0.7.4", "0.7.3"])
        self.assertEqual([row[1] for row in listed[:2]], [newest, older])

    def test_a_version_with_one_commit_names_that_commit(self) -> None:
        only = self.commit("only", "0.7.4")
        self.commit("next", "0.7.5")
        self.assertIn(f"git switch --detach {only}\n", self.versions("0.7.4"))


if __name__ == "__main__":
    unittest.main()
