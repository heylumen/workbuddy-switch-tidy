import { describe, expect, it } from "vitest";

import { screenshotDemoResponse } from "./screenshot-demo";
import type { AccountMeta, CreditExpiry, CreditStatistics } from "./types";

/**
 * 企业版 demo 数据（issue #167）：
 * - C 为企业版有限配额、D 为企业版不限量，卡片数据与后端企业形态一致；
 * - 个人版账号 mock 不回归；
 * - 统计页 mock 覆盖全部演示账号（`usageSeeds` / `creditPackages` 与 `accounts` 同索引，
 *   新增账号后索引错位会在这里直接抛错）。
 */

function creditExpiry(accountId: string): CreditExpiry {
  return screenshotDemoResponse("get_credit_expiry", { accountId }) as CreditExpiry;
}

describe("企业版 demo 数据", () => {
  it("demo-account-c：企业版有限配额（单条「企业配额」）", () => {
    const credit = creditExpiry("demo-account-c");
    expect(credit.ok).toBe(true);
    expect(credit.unlimited).toBe(false);
    expect(credit.totalRemaining).toBe(1500);
    expect(credit.resources).toHaveLength(1);
    expect(credit.resources?.[0].packageName).toBe("企业配额");
  });

  it("demo-account-d：企业版不限量（数字字段为 null、无资源）", () => {
    const credit = creditExpiry("demo-account-d");
    expect(credit.ok).toBe(true);
    expect(credit.unlimited).toBe(true);
    expect(credit.totalRemaining).toBeNull();
    expect(credit.totalCapacity).toBeNull();
    expect(credit.resources).toEqual([]);
  });

  it("个人版账号 mock 不回归（不携带 unlimited 标记）", () => {
    const credit = creditExpiry("demo-account-a");
    expect(credit.unlimited).toBeUndefined();
    expect(credit.resources).toHaveLength(1);
  });

  it("统计页 mock 覆盖全部演示账号", () => {
    const stats = screenshotDemoResponse("get_credit_statistics") as CreditStatistics;
    expect(stats.accounts).toHaveLength(6);
    const enterprise = stats.accounts.find((row) => row.accountId === "demo-account-d");
    expect(enterprise).toBeDefined();
    expect(enterprise?.currentRemaining).toBeNull();
  });

  it("账号列表对企业版下发 isEnterprise，个人版不下发", () => {
    const payload = screenshotDemoResponse("get_accounts") as { accounts: AccountMeta[] };
    expect(payload.accounts).toHaveLength(6);
    expect(payload.accounts.find((row) => row.id === "demo-account-c")?.isEnterprise).toBe(true);
    expect(payload.accounts.find((row) => row.id === "demo-account-d")?.isEnterprise).toBe(true);
    expect(payload.accounts.find((row) => row.id === "demo-account-a")?.isEnterprise).toBeUndefined();
  });

  it("国际版个人号纳入签到演示统计，企业号不计入个人签到", () => {
    const stats = screenshotDemoResponse("get_credit_statistics") as CreditStatistics;
    const byId = new Map(stats.accounts.map((row) => [row.accountId, row]));
    expect(byId.get("demo-account-ai-a")?.checkedInToday).toBe(true);
    expect(byId.get("demo-account-ai-b")?.checkedInToday).toBe(true);
    expect(byId.get("demo-account-c")?.checkedInToday).toBeNull();
    expect(byId.get("demo-account-d")?.checkedInToday).toBeNull();
    expect(stats.summary.todayCheckedInAccounts).toBe(4);
    expect(stats.summary.todaySuccess).toBe(3);
    expect(stats.summary.todayAlready).toBe(1);
  });

  it("Token 明细命令有 demo 分支，不会抛缺少只读数据", () => {
    const result = screenshotDemoResponse("get_token_requests", { days: 7 }) as {
      rangeDays?: number | null;
      requests?: unknown[];
    };
    expect(result.rangeDays).toBe(7);
    expect(result.requests?.length).toBeGreaterThan(0);
  });

  it("JetBrains 状态命令有 demo 分支", () => {
    const result = screenshotDemoResponse("get_jetbrains_status") as {
      installed: boolean;
      targets?: unknown[];
    };
    expect(result.installed).toBe(true);
    expect(result.targets?.length).toBeGreaterThan(0);
  });
});
