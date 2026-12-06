import { describe, expect, it } from "vitest";

import { formatBytes } from "./format-bytes";
import { deriveHandoffHints, type HandoffHintInput } from "./handoff-hints";

/**
 * 这组用例锁的是两个**真实发生过的缺陷**：
 * 1. 迁移（默认路径）下仍显示「超出单次复制上限，本次复制会被拒绝」；
 * 2. 迁移下仍显示「N 个会替换目标账号的完整内容」。
 * 两句都是复制语义，会把用户从默认路径上劝退，而当时没有任何测试能发现。
 */

const GB = 1024 * 1024 * 1024;

function input(overrides: Partial<HandoffHintInput> = {}): HandoffHintInput {
  return {
    mode: "move",
    copyCount: 0,
    syncCount: 0,
    selectedBytes: 0,
    limitBytes: 20 * GB,
    overwriteCount: 0,
    duplicatingCount: 0,
    maxLinkedMembers: 0,
    ...overrides,
  };
}

describe("迁移模式（默认）", () => {
  it("摘要用「迁移」，且绝不出现复制语义的提示", () => {
    const hints = deriveHandoffHints(
      input({
        copyCount: 3,
        // 故意让体积超过上限：迁移不产生副本，这条限制与它无关
        selectedBytes: 25 * GB,
        overwriteCount: 2,
        duplicatingCount: 2,
        maxLinkedMembers: 13,
      }),
    );

    expect(hints.verb).toBe("迁移");
    expect(hints.summaryMain).toBe("将迁移 3 个会话");
    // 回归点 1：不得出现「复制上限 / 会被拒绝」
    expect(hints.summarySub ?? "").not.toContain("上限");
    expect(hints.summarySub ?? "").not.toContain("拒绝");
    // 回归点 2：不得出现「替换目标账号的完整内容」
    expect(hints.summarySub ?? "").not.toContain("替换");
    // 体积与副本提示整体不出现
    expect(hints.overBudget).toBe(false);
    expect(hints.showVolumeHint).toBe(false);
    expect(hints.showDuplicateHint).toBe(false);
    expect(hints.budgetWarning).toBeNull();
    expect(hints.duplicateWarning).toBeNull();
  });

  it("未勾选会话时给出与模式一致的空态文案", () => {
    expect(deriveHandoffHints(input()).summarySub).toBe("未选择复制或同步会话");
    expect(
      deriveHandoffHints(input({ mode: "move", copyCount: 0, syncCount: 2 })).summarySub,
    ).toBe("未选择要迁移的会话");
    expect(
      deriveHandoffHints(input({ mode: "copy", copyCount: 0, syncCount: 2 })).summarySub,
    ).toBe("未选择要复制的会话");
  });
});

describe("复制模式", () => {
  it("超限时给出上限告警，且告警里带实际生效的上限", () => {
    const hints = deriveHandoffHints(
      input({ mode: "copy", copyCount: 2, selectedBytes: 25 * GB, limitBytes: 20 * GB }),
    );

    expect(hints.verb).toBe("复制");
    expect(hints.overBudget).toBe(true);
    expect(hints.showVolumeHint).toBe(true);
    expect(hints.budgetWarning).toContain("超过单次复制上限");
    // 上限来自入参（后端生效值），不是写死常量
    expect(hints.budgetWarning).toContain(formatBytes(20 * GB));
    expect(hints.summarySub).toContain("超出单次复制上限");
  });

  it("上限被后端调小后，提示随之变化（单源化回归点）", () => {
    const hints = deriveHandoffHints(
      input({ mode: "copy", copyCount: 1, selectedBytes: 3 * GB, limitBytes: 2 * GB }),
    );
    expect(hints.overBudget).toBe(true);
    expect(hints.budgetWarning).toContain(formatBytes(2 * GB));
  });

  it("未超限时只给体积说明，并保留「已在 N 个账号有副本」的告警", () => {
    const hints = deriveHandoffHints(
      input({
        mode: "copy",
        copyCount: 2,
        selectedBytes: 1 * GB,
        duplicatingCount: 1,
        maxLinkedMembers: 13,
      }),
    );

    expect(hints.overBudget).toBe(false);
    expect(hints.budgetWarning).toBeNull();
    expect(hints.volumeNote).toContain("会在目标账号各存一份");
    expect(hints.showDuplicateHint).toBe(true);
    expect(hints.duplicateWarning).toContain("最多 13 个账号");
  });

  it("同步里存在覆盖项时提示替换风险（仅复制模式）", () => {
    const copyHints = deriveHandoffHints(
      input({ mode: "copy", syncCount: 2, overwriteCount: 1 }),
    );
    expect(copyHints.summarySub).toContain("替换目标账号的完整内容");

    const moveHints = deriveHandoffHints(
      input({ mode: "move", copyCount: 1, syncCount: 2, overwriteCount: 1 }),
    );
    expect(moveHints.summarySub ?? "").not.toContain("替换");
  });
});
