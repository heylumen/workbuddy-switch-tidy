import { describe } from "vitest";
import { expect, it } from "vitest";

import { describeRestoreConfirm, describeTrimConfirm } from "@/components/trim-panel";

/**
 * 执行截断是会关客户端、动正文的操作。确认文案必须同时说清三件事，
 * 少一句就等于让用户在不知情下点按钮：
 * ① 每组仍留 1 份完整；② 有原件备份、整批可回滚；③ 会关闭客户端。
 */
describe("trim 确认文案", () => {
  it("执行确认必须包含完整/备份/关客户端三要素", () => {
    const text = describeTrimConfirm(218, 6.5 * 1024 ** 3, 3);
    expect(text).toContain("218 个组");
    expect(text).toContain("6.50 GB");
    expect(text).toContain("保留 1 份完整副本");
    expect(text).toContain("最近 3 轮用户消息");
    expect(text).toContain("trim-backups");
    expect(text).not.toContain("~/.wb-switch");
    expect(text).toContain("可回滚");
    expect(text).toContain("会关闭 WorkBuddy");
    expect(text).toContain("正在进行的对话会中断");
    expect(text).toContain("自动重新打开");
  });

  it("体积不足 1 GB 时用 MB 表示，不显示 0.00 GB", () => {
    expect(describeTrimConfirm(3, 512 * 1024 ** 2, 5)).toContain("512.0 MB");
  });

  it("回滚确认必须点明不覆盖已继续写入的文件", () => {
    const text = describeRestoreConfirm("/home/u/.wb-switch/trim-backups/1-a");
    expect(text).toContain("trim-backups");
    expect(text).not.toContain("~/.wb-switch");
    expect(text).toContain("不会被覆盖");
    expect(text).toContain("单独报告");
  });
});
