import { displayName } from "./account-display";
import { accountVariant } from "./variant";
import type { AccountMeta, WbVariant } from "./types";

export interface SnapshotMissingEntry {
  uid: string;
  shortUid: string;
  /** 已入库时显示账号名（昵称/备注偏好）；未入库时显示提示文案。 */
  label: string;
  inLibrary: boolean;
}

export function shortSnapshotUid(uid: string): string {
  return uid.length > 8 ? `${uid.slice(0, 8)}…` : uid;
}

/** 按 uid 找同档账号在账号库中的显示名（找不到返回 null）。 */
export function snapshotAccountLabel(
  uid: string,
  accounts: AccountMeta[],
  variant: WbVariant,
): string | null {
  const found = accounts.find(
    (a) => accountVariant(a) === variant && (a.uid === uid || a.id === uid),
  );
  return found ? displayName(found) : null;
}

/** 把「仍缺快照」的 uid 列表转成可读的逐条名单（账号名 + 短 uid，不再只有一排截断 uid）。 */
export function resolveMissingSnapshotEntries(
  missing: string[],
  accounts: AccountMeta[],
  variant: WbVariant,
): SnapshotMissingEntry[] {
  return missing.map((uid) => {
    const label = snapshotAccountLabel(uid, accounts, variant);
    return {
      uid,
      shortUid: shortSnapshotUid(uid),
      label: label ?? "未入库账号（需先在客户端登录）",
      inLibrary: label !== null,
    };
  });
}
