#!/usr/bin/env python3
"""Exercise release preparation with a local Git remote and a dependency-free workspace."""

import os
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
NOTES = "docs/RELEASE_NOTES.md"


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name) / "repo"
        self.repo.mkdir()
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "Release Test")
        self.git("config", "user.email", "test@example.invalid")
        for path in ("scripts/release.py", "scripts/release-version.py", "README.md",
                     "packaging/docker/compose.yaml"):
            (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(ROOT / path, self.repo / path)
        (self.repo / "docs").mkdir()
        (self.repo / NOTES).write_text("Previous release\n")
        (self.repo / "src").mkdir()
        (self.repo / "src/lib.rs").touch()
        (self.repo / "Cargo.toml").write_text(
            '[package]\nname = "fixture"\nversion.workspace = true\nedition = "2021"\n'
            '[workspace]\n[workspace.package]\nversion = "1.0.0" # keep\n'
            '[workspace.dependencies.example]\nversion = "1.0.0"\n'
        )
        self.command("cargo", "generate-lockfile")
        self.git("add", ".")
        self.git("commit", "-qm", "release: prepare v1.0.0")

    def command(self, *args, check=True):
        return subprocess.run(
            args, cwd=self.repo, capture_output=True, text=True, check=check,
            env={**os.environ, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_ALLOW_PROTOCOL": "file",
                 "CARGO_NET_OFFLINE": "true", "RUSTC_WRAPPER": ""},
        )

    def git(self, *args):
        return self.command("git", *args).stdout.strip()

    def origin(self):
        self.git("clone", "-q", "--bare", ".", "../origin.git")
        self.git("remote", "add", "origin", "../origin.git")

    def release(self, *args, error=None):
        run = self.command(sys.executable, "scripts/release.py", *args, check=False)
        if error:
            self.assertNotEqual(run.returncode, 0)
            self.assertIn(error, run.stderr)
        else:
            self.assertEqual(run.returncode, 0, run.stderr)
        return run.stdout

    def test_semver(self):
        for version in ("v1.2.3", "1.2", "01.2.3", "1.2.3-01", "1.2.3-a..b", "1.2.3+"):
            with self.subTest(version=version):
                self.release(version, error="SemVer")

    def test_prepare(self):
        self.git("tag", "-a", "v1.0.0", "-m", "Release v1.0.0")
        (self.repo / NOTES).write_text("New release\n")
        self.git("commit", "-qam", "Update notes")
        self.origin()
        before = self.git("rev-parse", "HEAD")
        (self.repo / "AGENTS.md").touch()
        version = "1.2.3-rc.1+build.02"
        tag = "v" + version
        self.assertIn("git push origin main " + tag, self.release(version))
        manifest = (self.repo / "Cargo.toml").read_text()
        self.assertIn(f'version = "{version}" # keep', manifest)
        self.assertEqual(tomllib.loads(manifest)["workspace"]["dependencies"]["example"]["version"], "1.0.0")
        self.assertIn(f'version = "{version}"', (self.repo / "Cargo.lock").read_text())
        self.command(sys.executable, "scripts/release-version.py", "--check")
        self.assertEqual(self.git("log", "-1", "--format=%s"), "release: prepare " + tag)
        self.assertEqual(self.git("cat-file", "-t", tag), "tag")
        self.assertEqual(self.git("rev-parse", tag + "^{}"), self.git("rev-parse", "HEAD"))
        self.assertEqual(self.git("status", "--porcelain"), "?? AGENTS.md")
        self.assertEqual(self.git("ls-remote", "origin", "refs/heads/main").split()[0], before)
        self.assertFalse(self.git("ls-remote", "origin", "refs/tags/" + tag))

    def test_notes_checked_against_tag_before_prepare_commit_fallback(self):
        (self.repo / NOTES).write_text("Already published\n")
        self.git("commit", "-qam", "Publish updated notes")
        self.git("tag", "-a", "v1.0.0", "-m", "Release v1.0.0")
        self.origin()
        self.release("1.0.1", error=NOTES)
        self.assertEqual(self.git("status", "--porcelain"), "")
        self.assertFalse(self.git("tag", "--list", "v1.0.1"))

    def test_notes_fallback_and_override(self):
        self.origin()
        self.release("1.0.1", error=NOTES)
        self.assertEqual(self.git("status", "--porcelain"), "")
        self.release("1.0.1", "--allow-unchanged-notes")
        self.assertEqual(self.git("cat-file", "-t", "v1.0.1"), "tag")

    def test_preflight(self):
        self.origin()
        self.git("switch", "-qc", "work")
        self.release("1.0.1", error="main")
        self.git("switch", "-q", "main")
        (self.repo / "extra").touch()
        self.release("1.0.1", error="clean")
        (self.repo / "extra").unlink()
        self.git("tag", "v1.0.1")
        self.release("1.0.1", error="v1.0.1")
        self.git("--git-dir=../origin.git", "tag", "v1.0.2")
        self.release("1.0.2", error="v1.0.2")
        (self.repo / NOTES).write_text("Uncommitted\n")
        self.release("1.0.3", error="clean")
        self.git("commit", "-qam", "Local only")
        self.release("1.0.3", error="origin/main")


if __name__ == "__main__":
    unittest.main()
