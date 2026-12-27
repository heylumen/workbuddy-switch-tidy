import type { CreditExpiry } from "./types";

/**
 * 账号登录态/配额细分状态（借鉴 workbuddy-shift 的状态分组）：
 * 已确认吊销、需重新登录、令牌过期、刷新/积分取数失败、企业配额异常、正常。
 *
 * 设计原则：
 * - 卡片头部只显示一个最高优先级的状态徽标（`label` 为 null 时不渲染），避免一排红黄字；
 * - 详细依据放 `detail`（tooltip），并如实区分「客户端加密登录态导致本地不能刷新」与「账号坏了」。
 */
export type AccountHealthKind =
  | "revoked"
  | "relogin"
  | "expired"
  | "fetch_error"
  | "enterprise_quota"
  | "ok";

export type AccountHealthFilter =
  | "all"
  | "attention"
  | AccountHealthKind;

export const ACCOUNT_HEALTH_FILTER_OPTIONS: {
  value: AccountHealthFilter;
  label: string;
}[] = [
  { value: "all", label: "全部状态" },
  { value: "attention", label: "需关注（全部异常）" },
  { value: "revoked", label: "已确认吊销" },
  { value: "relogin", label: "需重新登录" },
  { value: "expired", label: "Token 已过期" },
  { value: "fetch_error", label: "刷新/取数失败" },
  { value: "enterprise_quota", label: "企业配额异常" },
  { value: "ok", label: "正常" },
];

export interface AccountHealth {
  kind: AccountHealthKind;
  /** 展示文案；`ok` 为 null（不渲染状态徽标）。 */
  label: string | null;
  /** 徽标样式：吊销=红（danger），其余异常=警示（warning），正常=none。 */
  tone: "danger" | "warning" | "none";
  /** 提示详情（title），说明判断依据。 */
  detail: string | null;
}

export interface AccountHealthInput {
  needsRelogin?: boolean;
  needsReloginReason?: string | null;
  expiresAt?: number | string | null;
  refreshSkippedReason?: string | null;
  last_refresh_error?: string | null;
  isEnterprise?: boolean;
}

/** 归一为毫秒：兼容秒级时间戳与数字字符串（与 AccountsHealthBar 口径一致）。 */
function toMillis(value: unknown): number | null {
  const num =
    typeof value === "number"
      ? value
      : typeof value === "string" && value.trim()
        ? Number(value)
        : NaN;
  if (!Number.isFinite(num) || num <= 0) return null;
  return num < 10_000_000_000 ? num * 1000 : num;
}

/** 判断吊销类文案：服务端撤销 token / refresh token 被平台作废（12153 等）。 */
function isRevocationReason(reason: string | null | undefined): boolean {
  if (!reason) return false;
  return /revok|吊销|12153/i.test(reason);
}

export function matchesHealthFilter(
  health: AccountHealth,
  filter: AccountHealthFilter,
): boolean {
  if (filter === "all") return true;
  if (filter === "attention") return health.kind !== "ok";
  return health.kind === filter;
}

/**
 * 纯函数：按优先级判定账号健康状态。
 * 优先级：已确认吊销 > 需重新登录 > Token 过期 > 刷新失败 > 企业配额异常 > 积分取数失败 > 正常。
 */
export function accountHealth(
  account: AccountHealthInput,
  now: number = Date.now(),
  credit?: CreditExpiry | null,
): AccountHealth {
  if (account.needsRelogin && isRevocationReason(account.needsReloginReason)) {
    return {
      kind: "revoked",
      label: "已确认吊销",
      tone: "danger",
      detail: account.needsReloginReason || "平台已吊销该会话凭据，需重新登录",
    };
  }
  if (account.needsRelogin) {
    return {
      kind: "relogin",
      label: "需重新登录",
      tone: "warning",
      detail: account.needsReloginReason || "登录态已失效，需重新登录",
    };
  }
  const expiresAt = toMillis(account.expiresAt);
  if (expiresAt !== null && expiresAt <= now) {
    return {
      kind: "expired",
      label: "Token 已过期",
      tone: "warning",
      detail: account.refreshSkippedReason
        ? `访问令牌已过有效期。${account.refreshSkippedReason}`
        : "访问令牌已过有效期（可尝试刷新或重新登录）",
    };
  }
  if (account.last_refresh_error) {
    return {
      kind: "fetch_error",
      label: "刷新失败",
      tone: "warning",
      detail: String(account.last_refresh_error),
    };
  }
  if (account.isEnterprise) {
    if (credit && !credit.ok) {
      return {
        kind: "enterprise_quota",
        label: "企业配额取数失败",
        tone: "warning",
        detail: credit.error || "企业配额查询失败",
      };
    }
    if (
      credit?.ok &&
      !credit.unlimited &&
      typeof credit.totalRemaining === "number" &&
      credit.totalRemaining <= 0
    ) {
      return {
        kind: "enterprise_quota",
        label: "企业配额已用完",
        tone: "warning",
        detail: "企业配额剩余额度为 0",
      };
    }
  }
  if (credit && !credit.ok) {
    return {
      kind: "fetch_error",
      label: "积分取数失败",
      tone: "warning",
      detail: credit.error || "积分查询失败",
    };
  }
  return {
    kind: "ok",
    label: null,
    tone: "none",
    detail: account.refreshSkippedReason || null,
  };
}
