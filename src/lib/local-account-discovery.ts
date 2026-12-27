import { accountVariant, normalizeVariant } from "./variant";
import type { AccountMeta, AppStatus, WbVariant } from "./types";

export interface MissingLocalAccount {
  uid: string | null;
  nickname: string | null;
  email: string | null;
  label: string;
}

/**
 * 本机已登录但未加入当前档位账号库的账号（用于横幅提醒，不自动写入）。
 *
 * 口径与账号页 `isWorkbuddyCurrent` 一致：优先按 uid（或账号 id）匹配；
 * 本机登录态没有 uid 时才退回非空邮箱匹配。`status.variant` 与页面档位不一致时不判定，
 * 避免国内版状态串到国际版页面上。
 */
export function findMissingLocalAccount(
  status: AppStatus | null,
  accounts: AccountMeta[],
  variant: WbVariant,
): MissingLocalAccount | null {
  if (!status?.current) return null;
  const targetVariant = normalizeVariant(variant);
  if (status.variant && normalizeVariant(status.variant) !== targetVariant) return null;

  const uid = status.current.uid?.trim() || null;
  const email = status.current.email?.trim() || null;
  if (!uid && !email) return null;

  const exists = accounts.some((account) => {
    if (accountVariant(account) !== targetVariant) return false;
    if (uid) return account.uid === uid || account.id === uid;
    return Boolean(email && account.email === email);
  });
  if (exists) return null;

  const nickname = status.current.nickname?.trim() || null;
  return {
    uid,
    nickname,
    email,
    label: nickname || email || uid || "当前账号",
  };
}
