#!/usr/bin/env python3
"""Static safety gate for destructive CLI commands.

为什么需要：B-06 曾出现「trim 有 --print-script，quarantine/prune 没有」的缺口，
而 cargo/前端契约都查不出这类命令行参数缺失。这里只做轻量静态检查：

- 写命令必须真的解析 `--execute`；
- 文件搬移类写命令必须支持 `--print-script`；
- 跨账号软删必须要求 `--token`。

不执行命令本身，也不验证业务语义（业务语义由集成测试覆盖）。
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

MAIN = Path("crates/wb-switch-server/src/main.rs")

# 命令 -> 必须出现在对应函数体里的参数。
REQUIRED_FLAGS: dict[str, tuple[str, ...]] = {
    "trim-group": ("--execute",),
    "trim-batch": ("--execute", "--print-script"),
    "quarantine-bodies": ("--execute", "--print-script"),
    "prune-baselines": ("--execute", "--print-script"),
    "trim-reset-baselines": ("--execute",),
    "propagate-delete": ("--execute", "--token"),
}


def function_body(text: str, command: str) -> tuple[str, str] | None:
    """从 `"cmd" => fn(&args)` 找到函数，并截出函数体（到下一个顶层 fn）。"""
    match = re.search(rf'"{re.escape(command)}"\s*=>\s*(\w+)\(', text)
    if not match:
        return None
    function = match.group(1)
    start = text.find(f"fn {function}(")
    if start < 0:
        return None
    end = text.find("\nfn ", start + 1)
    return function, text[start : end if end >= 0 else len(text)]


def main() -> int:
    if not MAIN.is_file():
        print(f"找不到 CLI 入口：{MAIN}")
        return 2
    text = MAIN.read_text(encoding="utf-8")
    problems: list[str] = []
    for command, required in REQUIRED_FLAGS.items():
        found = function_body(text, command)
        if found is None:
            problems.append(f"{command}: 找不到命令分派或函数")
            continue
        function, body = found
        for flag in required:
            if flag not in body:
                problems.append(f"{command}（{function}）缺少 {flag}")
    if problems:
        print("❌ CLI 写命令安全门禁未通过：")
        for problem in problems:
            print(" -", problem)
        return 1
    print(f"✅ CLI 写命令安全门禁通过：{len(REQUIRED_FLAGS)} 个命令")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
