import { describe, expect, it } from "vitest";

import { resolveMissingSnapshotEntries, snapshotAccountLabel } from "./snapshot-overview";
import type { AccountMeta } from "./types";

function acc(id: string, uid: string, nickname: string, variant: "cn" | "ai"): AccountMeta {
  return {
    id,
    uid,
    nickname,
    email: null,
    enterpriseName: null,
    expiresAt: null,
    refreshExpiresAt: null,
    refreshedAt: null,
    createdAt: null,
    needsRelogin: false,
    needsReloginReason: null,
    variant,
  };
}

describe("snapshot-overview（快照缺失账号具名）", () => {
  const accounts = [
    acc("a1", "12345678-aaaa", "主力号", "ai"),
    acc("a2", "12345678-bbbb", "国内同前缀", "cn"),
  ];

  it("按档位把缺快照 uid 解析为账号显示名，未入库的标注未入库", () => {
    const rows = resolveMissingSnapshotEntries(["12345678-aaaa", "99999999-cccc"], accounts, "ai");
    expect(rows[0].label).toBe("主力号");
    expect(rows[0].inLibrary).toBe(true);
    expect(rows[0].shortUid).toBe("12345678…");
    expect(rows[1].inLibrary).toBe(false);
    expect(rows[1].label).toContain("未入库");
  });

  it("不会把另一档位同 uid 的账号名贴到当前档位", () => {
    expect(snapshotAccountLabel("12345678-bbbb", accounts, "ai")).toBeNull();
    expect(snapshotAccountLabel("12345678-bbbb", accounts, "cn")).toBe("国内同前缀");
  });
});
