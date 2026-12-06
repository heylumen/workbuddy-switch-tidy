#!/usr/bin/env python
"""发布前 PII 检查：更新日志 / README 等公开文本不得包含个人身份信息。

为什么需要：更新日志会原样成为 GitHub Release 正文（对全网可见）。
曾把用户截图里的真实账号 ID 前缀写进草稿，靠人工发现才避免泄露。

用法：
    python scripts/check-pii.py <文件> [文件...]
命中即退出码 1，可接入发布流程做闸门。
"""
import io
import os
import re
import subprocess
import sys

PATTERNS = {
    "疑似截断账号 ID（8 位十六进制）": r"\b[0-9a-f]{8}\b",
    "UUID": r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}",
    "邮箱": r"[\w.+-]+@[\w-]+\.[a-z]{2,}",
    "Windows 用户路径": r"[A-Za-z]:\\{1,2}Users\\{1,2}[^\\\s]+",
    "手机号": r"\b1[3-9]\d{9}\b",
}
# 白名单：常见非 PII 的十六进制串（版本号、颜色、占位符、hash 前缀示例）
ALLOW = {
    "0xdeadbe", "cafebabe", "deadbeef", "xxxxxxxx", "12345678",
    "128x128@2x.png",
}


def strip_rust_tests(text: str) -> str:
    """发布包不含 Rust 测试模块；扫描前剔除，避免测试夹具的假邮箱/UUID 误报。"""
    lines = text.splitlines(keepends=True)
    out: list[str] = []
    index = 0
    while index < len(lines):
        if "#[cfg(test)]" not in lines[index]:
            out.append(lines[index])
            index += 1
            continue
        end = index
        depth = 0
        started = False
        while end < len(lines):
            depth += lines[end].count("{") - lines[end].count("}")
            if "{" in lines[end]:
                started = True
            if started and depth <= 0:
                end += 1
                break
            end += 1
        index = end
    return "".join(out)


def scan(path: str) -> list[str]:
    text = io.open(path, encoding="utf-8", errors="ignore").read()
    if path.endswith(".rs"):
        text = strip_rust_tests(text)
    problems = []
    for label, pattern in PATTERNS.items():
        for m in re.finditer(pattern, text):
            value = m.group(0)
            if value.lower() in ALLOW or value.isdigit():
                continue
            if label.startswith("疑似截断") and not re.search(r"[a-f]", value):
                continue
            line = text[: m.start()].count("\n") + 1
            problems.append(f"{path}:{line} [{label}] {value}")
    return problems


def changed_files() -> list[str]:
    """CI 改动文件模式：只看本次变更，避免全仓测试夹具/演示素材的既有误报。"""
    base = os.environ.get("GITHUB_BASE_SHA", "").strip() or "origin/main"
    try:
        result = subprocess.run(
            ["git", "diff", "--name-only", "--diff-filter=ACMR", f"{base}...HEAD"],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return []
    if result.returncode != 0:
        return []
    suffixes = {".rs", ".ts", ".tsx", ".md", ".json", ".css", ".html"}
    skip = (
        "dist/",
        "node_modules/",
        "target/",
        "src/lib/screenshot-demo.ts",
    )
    files = []
    for line in result.stdout.splitlines():
        path = line.strip()
        if not path or path in skip or any(path.startswith(part) for part in skip):
            continue
        if not path.endswith(tuple(suffixes)):
            continue
        # CSS 颜色值、测试夹具误报概率高；测试文件单独靠人工/专项检查。
        if path.endswith(".css") or path.endswith(".test.ts") or path.endswith(".test.tsx"):
            continue
        if path.startswith("docs/repair-ledger-"):
            continue
        files.append(path)
    return files


def main() -> int:
    changed = "--changed" in sys.argv
    paths = [arg for arg in sys.argv[1:] if arg != "--changed"]
    if changed:
        paths.extend(changed_files())
        if not paths:
            print("改动文件 PII 检查跳过：没有可扫描的变更文件")
            return 0
    if not paths:
        print(__doc__)
        return 2
    all_problems = []
    for path in dict.fromkeys(paths):
        all_problems.extend(scan(path))
    if all_problems:
        print("发现疑似隐私信息（发布前必须处理）：")
        for item in all_problems:
            print("  -", item)
        return 1
    print("PII 检查通过")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
