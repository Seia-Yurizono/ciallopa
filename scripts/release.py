#!/usr/bin/env python3
"""Prepare a release commit and annotated tag on main (Python 3.11+)."""

import argparse
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
NOTES = "docs/RELEASE_NOTES.md"
FILES = ("Cargo.toml", "Cargo.lock", "README.md", "packaging/docker/compose.yaml")
NUMBER = r"(?:0|[1-9][0-9]*)"
PRERELEASE = rf"(?:{NUMBER}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
SEMVER = re.compile(
    rf"{NUMBER}\.{NUMBER}\.{NUMBER}"
    rf"(?:-{PRERELEASE}(?:\.{PRERELEASE})*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
)


def git(*args: str) -> str:
    return subprocess.check_output(["git", *args], cwd=ROOT, text=True).rstrip("\n")


def check_notes() -> None:
    previous = subprocess.run(
        ["git", "describe", "--tags", "--abbrev=0", "--match", "v[0-9]*"],
        cwd=ROOT, text=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
    )
    base = previous.stdout.strip() or git("log", "-1", "--format=%H", "--grep=^release: prepare ")
    if not base or not git("diff", "--name-only", base, "HEAD", "--", NOTES):
        raise ValueError(f"update {NOTES} since {base or 'the previous release'} "
                         "or pass --allow-unchanged-notes")


def preflight(tag: str, allow_unchanged_notes: bool) -> None:
    if git("branch", "--show-current") != "main":
        raise ValueError("run on main")
    status = git("status", "--porcelain", "--untracked-files=all")
    if status not in ("", "?? AGENTS.md"):
        raise ValueError("release requires a clean working tree")
    if git("tag", "--list", tag):
        raise ValueError(f"{tag} already exists locally")
    git("fetch", "origin", "main")
    if git("rev-parse", "HEAD") != git("rev-parse", "origin/main"):
        raise ValueError("main must match origin/main")
    if git("ls-remote", "--tags", "origin", f"refs/tags/{tag}"):
        raise ValueError(f"{tag} already exists on origin")
    if not (ROOT / NOTES).is_file():
        raise ValueError(f"missing {NOTES}")
    if not allow_unchanged_notes:
        check_notes()


def set_version(version: str) -> None:
    manifest = ROOT / "Cargo.toml"
    text = manifest.read_text()
    old = tomllib.loads(text)["workspace"]["package"]["version"]
    if old == version:
        raise ValueError(f"workspace is already at {version}")
    section = re.search(r"(?ms)^\[workspace\.package\].*?(?=^\[|\Z)", text)
    if not section:
        raise ValueError("missing [workspace.package]")
    updated, count = re.subn(
        rf'''(?m)^([ \t]*version[ \t]*=[ \t]*["']){re.escape(old)}(["'])''',
        lambda m: m[1] + version + m[2], section[0],
    )
    if count != 1:
        raise ValueError("expected one workspace.package.version in Cargo.toml")
    manifest.write_text(text[:section.start()] + updated + text[section.end():])


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", help="SemVer without the v prefix")
    parser.add_argument("--allow-unchanged-notes", action="store_true",
                        help="allow reuse of the previous release notes")
    parser.add_argument("--push", action="store_true", help="push main and the new tag to origin")
    args = parser.parse_args()
    if not SEMVER.fullmatch(args.version):
        parser.error("expected SemVer without a v prefix")

    tag = "v" + args.version
    push = ["push", "origin", "main", tag]
    try:
        preflight(tag, args.allow_unchanged_notes)
        set_version(args.version)
        subprocess.run(["cargo", "update", "--workspace"], cwd=ROOT, check=True)
        subprocess.run([sys.executable, "scripts/release-version.py"], cwd=ROOT, check=True)
        git("add", "--", *FILES)
        git("commit", "-m", f"release: prepare {tag}")
        git("tag", "-a", tag, "-m", f"Release {tag}")
        print(f"Prepared {tag} at {git('rev-parse', '--short', 'HEAD')}")
        if args.push:
            git(*push)
        else:
            print("git", *push)
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f"release: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
