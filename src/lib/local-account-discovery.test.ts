import { describe, expect, it } from "vitest";

import { findMissingLocalAccount } from "./local-account-discovery";
import type { AccountMeta, AppStatus } from "./types";

function status(current: AppStatus["current"], variant: "cn" | "ai" = "ai"): AppStatus {
  return {
    running: true,
    authFile: "",
    current,
    appPath: "",
    version: "",
    variant,
  };
}

function acc(partial: Partial<AccountMeta>): AccountMeta {
  return {
    id: "local-id",
    uid: null,
    email: null,
    nickname: null,
    enterpriseName: null,
    expiresAt: null,
    refreshExpiresAt: null,
    refreshedAt: null,
    createdAt: null,
    needsRelogin: false,
    needsReloginReason: null,
    ...partial,
  };
}

describe("findMissingLocalAccount（本机已登录未入库发现）", () => {
  it("国际版当前登录账号不在库中时提示，且不会跨档位误判国内版账号", () => {
    const accounts = [acc({ id: "cn-id", uid: "u-1", variant: "cn" })];
    const found = findMissingLocalAccount(status({ uid: "u-1", nickname: "第二账号", email: null }, "ai"), accounts, "ai");
    expect(found?.label).toBe("第二账号");
    // 同一 uid 在国内版库里已有 → 国内版页不提示
    expect(findMissingLocalAccount(status({ uid: "u-1", nickname: "第二账号", email: null }, "cn"), accounts, "cn")).toBeNull();
  });

  it("已入库（按 uid 或本地 id 匹配）时不提示", () => {
    const accounts = [acc({ id: "acc-9", uid: "u-9", variant: "ai" })];
    expect(findMissingLocalAccount(status({ uid: "u-9", nickname: null, email: null }, "ai"), accounts, "ai")).toBeNull();
    expect(findMissingLocalAccount(status({ uid: "acc-9", nickname: null, email: null }, "ai"), accounts, "ai")).toBeNull();
  });

  it("uid 缺失时退回邮箱匹配；uid 存在但不同则不用邮箱误抵消", () => {
    const accounts = [acc({ uid: "u-other", email: "a@b.c", variant: "ai" })];
    expect(findMissingLocalAccount(status({ uid: null, nickname: null, email: "a@b.c" }, "ai"), accounts, "ai")).toBeNull();
    expect(findMissingLocalAccount(status({ uid: "u-new", nickname: null, email: "a@b.c" }, "ai"), accounts, "ai")?.uid).toBe("u-new");
  });

  it("status 档位与页面档位不一致、或没有登录态时不提示", () => {
    expect(findMissingLocalAccount(status({ uid: "u-1", nickname: null, email: null }, "cn"), [], "ai")).toBeNull();
    expect(findMissingLocalAccount(status(null), [], "ai")).toBeNull();
  });
});
