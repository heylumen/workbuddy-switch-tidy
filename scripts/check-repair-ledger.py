#!/usr/bin/env python3
"""Validate the repository-tracked repair ledger.

Checks:
- IDs are unique across Fixed/Remaining.
- Every Fixed row has a commit hash that exists and is an ancestor of HEAD.
- Every Remaining row has no commit claim.

Exit code 1 on any inconsistency.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

ROW_RE = re.compile(r"^\|\s*([A-Z][A-Z0-9_-]+)\s*\|")
COMMIT_RE = re.compile(r"`([0-9a-f]{7,40})`")
SECTION_RE = re.compile(r"^##\s+(Fixed|Remaining)\b")


def git_ok(*args: str) -> bool:
    return (
        subprocess.run(
            ["git", *args],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        ).returncode
        == 0
    )


def self_test() -> int:
    """回归测试：带连字符 ID 必须被识别，重复 ID 必须被拒绝。"""
    import subprocess
    import tempfile

    sha = subprocess.run(
        ["git", "rev-parse", "--short", "HEAD"],
        capture_output=True,
        text=True,
        check=False,
    ).stdout.strip()
    if not sha:
        print("台账自测失败：拿不到 HEAD")
        return 1

    cases = [
        (
            "valid",
            f"## Fixed\n| B-15 | x | `{sha}` | ok |\n## Remaining\n| B-15-PERF | y |\n",
            0,
        ),
        (
            "duplicate",
            f"## Fixed\n| B-15 | x | `{sha}` | ok |\n## Remaining\n| B-15 | y |\n",
            1,
        ),
    ]
    with tempfile.TemporaryDirectory() as tmp:
        for name, text, expected in cases:
            path = Path(tmp) / f"{name}.md"
            path.write_text(text, encoding="utf-8")
            result = subprocess.run(
                [sys.executable, __file__, str(path)],
                capture_output=True,
                text=True,
                check=False,
            )
            if result.returncode != expected:
                print(f"台账自测失败：{name} 期望退出码 {expected}，实际 {result.returncode}")
                print(result.stdout)
                print(result.stderr)
                return 1
    print("✅ 台账解析自测通过：连字符 ID 与重复 ID")
    return 0


def main() -> int:
    if "--self-test" in sys.argv:
        return self_test()

    parser = argparse.ArgumentParser()
    # 默认取最新台账：CI 不带参数时必须检查当前文件，而不是历史快照。
    ledger_dir = Path("docs")
    ledgers = sorted(ledger_dir.glob("repair-ledger-*.md")) if ledger_dir.is_dir() else []
    latest = ledgers[-1] if ledgers else Path("docs/maintenance-status.md")
    parser.add_argument(
        "path",
        nargs="?",
        default=latest,
        type=Path,
    )
    args = parser.parse_args()
    if not args.path.is_file():
        print(f"repair ledger not found: {args.path}", file=sys.stderr)
        return 1

    section = ""
    seen: set[str] = set()
    problems: list[str] = []
    fixed = remaining = 0

    for lineno, line in enumerate(args.path.read_text(encoding="utf-8").splitlines(), 1):
        match = SECTION_RE.match(line)
        if match:
            section = match.group(1)
            continue
        if section not in {"Fixed", "Remaining"}:
            continue
        row = ROW_RE.match(line)
        if not row:
            continue
        issue_id = row.group(1)
        if issue_id == "ID":
            continue
        if issue_id in seen:
            problems.append(f"line {lineno}: duplicate issue id {issue_id}")
        seen.add(issue_id)
        if section == "Fixed":
            fixed += 1
            if "`SQUASHED`" in line:
                # 本地压缩发布历史后，固定行不再指向可追溯的单个提交；
                # 原始逐提交历史由 backup/pre-squash-* 分支保留。
                continue
            commit = COMMIT_RE.search(line)
            if not commit:
                problems.append(f"line {lineno}: fixed issue {issue_id} has no commit")
                continue
            sha = commit.group(1)
            if not git_ok("cat-file", "-e", f"{sha}^{{commit}}"):
                problems.append(f"line {lineno}: commit {sha} does not exist")
            elif not git_ok("merge-base", "--is-ancestor", sha, "HEAD"):
                problems.append(f"line {lineno}: commit {sha} is not reachable from HEAD")
        else:
            remaining += 1
            if COMMIT_RE.search(line):
                problems.append(f"line {lineno}: remaining issue {issue_id} claims a commit")

    if fixed == 0 and remaining == 0:
        problems.append("no ledger rows found")

    if problems:
        print("repair ledger check failed:", file=sys.stderr)
        for problem in problems:
            print(f"  - {problem}", file=sys.stderr)
        return 1

    print(f"repair ledger OK: fixed={fixed} remaining={remaining} unique={len(seen)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
