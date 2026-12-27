import { describe, expect, it } from "vitest";

import {
  accountHealth,
  matchesHealthFilter,
} from "./account-health";

const NOW = 1_800_000_000_000;

describe("accountHealth（失效状态细分）", () => {
  it("已确认吊销优先于需重登与过期，且 tone 为 danger", () => {
    const h = accountHealth(
      {
        needsRelogin: true,
        needsReloginReason: "刷新失败(code=12153): invalid_grant: session revoked",
        expiresAt: NOW - 1,
      },
      NOW,
    );
    expect(h.kind).toBe("revoked");
    expect(h.label).toBe("已确认吊销");
    expect(h.tone).toBe("danger");
  });

  it("非吊销文案的 needsRelogin 归为需重新登录", () => {
    const h = accountHealth(
      { needsRelogin: true, needsReloginReason: "登录态已失效", expiresAt: null },
      NOW,
    );
    expect(h.kind).toBe("relogin");
    expect(h.tone).toBe("warning");
  });

  it("token 过期支持秒级/字符串时间戳；加密停用刷新时附原因", () => {
    const seconds = Math.floor((NOW - 60_000) / 1000);
    const h = accountHealth(
      { needsRelogin: false, expiresAt: String(seconds), refreshSkippedReason: "客户端加密登录态，自动刷新停用" },
      NOW,
    );
    expect(h.kind).toBe("expired");
    expect(h.detail).toContain("客户端加密登录态");
  });

  it("刷新失败与积分取数失败区分文案", () => {
    expect(
      accountHealth(
        { needsRelogin: false, expiresAt: NOW + 1000, last_refresh_error: "超时" },
        NOW,
      ).label,
    ).toBe("刷新失败");
    expect(
      accountHealth(
        { needsRelogin: false, expiresAt: NOW + 1000 },
        NOW,
        { ok: false, error: "401 unauthorized" },
      ).label,
    ).toBe("积分取数失败");
  });

  it("企业配额：取数失败/用尽归为企业配额异常，不限量不报警", () => {
    expect(
      accountHealth({ isEnterprise: true }, NOW, { ok: false, error: "企业接口 500" }).kind,
    ).toBe("enterprise_quota");
    expect(
      accountHealth({ isEnterprise: true }, NOW, { ok: true, totalRemaining: 0 }).label,
    ).toBe("企业配额已用完");
    expect(
      accountHealth({ isEnterprise: true }, NOW, { ok: true, unlimited: true, totalRemaining: null }).kind,
    ).toBe("ok");
  });

  it("状态筛选支持单状态与「需关注（全部异常）」", () => {
    const revoked = accountHealth({ needsRelogin: true, needsReloginReason: "revoked" }, NOW);
    const ok = accountHealth({}, NOW);
    expect(matchesHealthFilter(revoked, "attention")).toBe(true);
    expect(matchesHealthFilter(ok, "attention")).toBe(false);
    expect(matchesHealthFilter(ok, "all")).toBe(true);
    expect(matchesHealthFilter(revoked, "revoked")).toBe(true);
    expect(matchesHealthFilter(revoked, "expired")).toBe(false);
  });
});
