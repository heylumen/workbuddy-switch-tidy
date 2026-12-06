#!/usr/bin/env python3
"""Validate a local release package before handing it to a human.

Checks:
- exactly one EXE, named `workbuddy-switch-tidy_<version>.exe`
- EXE is large enough to be a real build
- SHA256SUMS.txt contains the actual EXE hash
- latest.json version matches
- release notes file exists
- no forbidden installer/signature assets

Exit code 0 = usable local package; 1 = structure/content mismatch.
"""

from __future__ import annotations

import hashlib
import json
import re
import sys
from pathlib import Path


def repo_version() -> str:
    root = Path("Cargo.toml")
    if root.is_file():
        match = re.search(r'^version\s*=\s*"([^"]+)"', root.read_text(encoding="utf-8"), re.M)
        if match:
            return match.group(1)
    package = Path("package.json")
    if package.is_file():
        try:
            return json.loads(package.read_text(encoding="utf-8")).get("version", "")
        except json.JSONDecodeError:
            return ""
    return ""


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def main() -> int:
    if len(sys.argv) < 2:
        print("用法：python scripts/check-local-package.py <包目录> [版本]")
        return 2
    directory = Path(sys.argv[1])
    version = sys.argv[2] if len(sys.argv) > 2 else repo_version()
    problems: list[str] = []

    if not directory.is_dir():
        print(f"包目录不存在：{directory}")
        return 1

    files = [path for path in directory.iterdir() if path.is_file()]
    exes = [path for path in files if path.suffix.lower() == ".exe"]
    expected = f"workbuddy-switch-tidy_{version}.exe"
    if len(exes) != 1:
        problems.append(f"应只有 1 个 EXE，实际 {len(exes)} 个")
    elif exes[0].name != expected:
        problems.append(f"EXE 命名应为 {expected}，实际 {exes[0].name}")
    elif exes[0].stat().st_size < 20 * 1024 * 1024:
        problems.append(f"EXE 体积 {exes[0].stat().st_size} 字节偏小，疑似构建残次")

    sums = directory / "SHA256SUMS.txt"
    if not sums.is_file():
        problems.append("缺少 SHA256SUMS.txt")
    elif exes:
        actual = sha256(exes[0])
        declared = ""
        for line in sums.read_text(encoding="utf-8").splitlines():
            parts = line.split()
            if len(parts) == 2 and parts[1].lstrip("*") == exes[0].name:
                declared = parts[0]
                break
        if declared != actual:
            problems.append(f"SHA256 不匹配：清单 {declared or '缺失'}，实际 {actual}")

    manifest = directory / "latest.json"
    if not manifest.is_file():
        problems.append("缺少 latest.json")
    else:
        try:
            data = json.loads(manifest.read_text(encoding="utf-8"))
        except json.JSONDecodeError as error:
            problems.append(f"latest.json 不是合法 JSON：{error}")
            data = {}
        if data.get("version") != version:
            problems.append(f"latest.json version={data.get('version')!r} 与 {version} 不一致")

    notes = [path for path in files if path.name.startswith("更新日志") and path.suffix in {".md", ".txt"}]
    if not notes:
        problems.append("缺少更新日志文件")

    forbidden = [path.name for path in files if path.suffix.lower() in {".sig", ".msi", ".dmg", ".deb", ".appimage"}]
    if forbidden:
        problems.append(f"出现不应随包分发的资产：{forbidden}")

    if problems:
        print("❌ 本地发布包不合规：")
        for problem in problems:
            print(" -", problem)
        return 1

    print(f"✅ 本地发布包合规：{expected}，{exes[0].stat().st_size:,} B，SHA256 {sha256(exes[0])[:8]}…")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
