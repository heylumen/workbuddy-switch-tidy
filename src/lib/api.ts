import { invoke } from "@tauri-apps/api/core";
import type {
  LimitEvent,
  LimitsLedger,
  AccountMeta,
  AccountRecord,
  AppNotification,
  AppStatus,
  AutoRotateConfig,
  CodeBuddyCliInstallResult,
  CodeBuddyCliStatus,
  CodeBuddyCliSwitchResult,
  CodeBuddyCnIdeStatus,
  CodeBuddyCnIdeSwitchResult,
  CheckinConfig,
  CheckinLog,
  CheckinResult,
  CreditExpiry,
  DeletePropagationPreview,
  DeletePropagationResult,
  CreditStatistics,
  DisplayField,
  TokenStatistics,
  TokenRequests,
  ErrorLogKind,
  GithubConfig,
  ImportPreviewAccount,
  ImportResult,
  MemoryCopyResult,
  OAuthPollResult,
  OAuthStartResult,
  RateLimitConfig,
  RateLimitHookStatus,
  SyncDeleteConfig,
  RateLimitsPayload,
  RotateLog,
  RotateStatus,
  Session,
  SessionCopyReport,
  SessionDuplicateAudit,
  SessionDuplicateHideRecord,
  SessionLinksPreview,
  SessionSyncReport,
  SessionSyncSelection,
  SessionSyncMode,
  SessionGroupClient,
  SessionGroupList,
  SessionGroupDetail,
  SessionGroupPairPreview,
  SessionGroupActionReport,
  SwitchResult,
  TravelConfig,
  TravelStatus,
  UpdateInfo,
  UpdateSnapshot,
  VscodeExtStatus,
  VscodeExtSwitchResult,
  JetbrainsStatus,
  JetbrainsSwitchResult,
  VscodeSessionList,
  VscodeSessionRef,
  WbVariant,
} from "./types";
import { DEMO_UNAVAILABLE_MESSAGE, demoModeEnabled } from "./demo-mode";
import { screenshotDemoResponse } from "./screenshot-demo";

/**
 * 双通道适配层：
 * - 桌面 App（Tauri）：`invoke` 调用 Rust commands
 * - webui（浏览器）：HTTP fetch 调用同源服务（服务端口 / SSH 转发端口均可）
 */

const DEMO_READ_COMMANDS = new Set([
  "get_status", "get_accounts", "get_codebuddy_cli_status", "get_codebuddy_cn_ide_status", "get_codebuddy_ide_status", "get_vscode_ext_status", "get_jetbrains_status", "list_vscode_sessions", "list_codebuddy_ide_sessions", "list_codebuddy_intl_ide_sessions", "vscode_session_links_preview", "codebuddy_ide_session_links_preview", "codebuddy_intl_ide_session_links_preview", "list_account_sessions", "session_links_preview_cross", "list_session_groups", "get_session_group", "preview_session_group_pair", "get_checkin_status",
  "get_credit_expiry", "get_credit_statistics", "get_auto_checkin_config",
  "get_token_statistics", "get_token_requests",
  "get_checkin_logs", "get_auto_rotate_config", "rotate_status", "get_rotate_logs",
  "get_github_config", "check_update", "get_launch_at_login_enabled", "switch_progress",
  "get_travel_status", "get_auto_travel_config", "get_rate_limits",
  "get_rate_limit_hook_status", "get_rate_limit_config", "env_check",
]);

export function isDemoMode(): boolean {
  return demoModeEnabled;
}

export function isWebui(): boolean {
  return typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window);
}

/** Tauri mobile 也注入内部 API；用现有平台 UA 约定把桌面宿主与移动宿主区分开。 */
function isMobilePlatform(): boolean {
  if (typeof navigator === "undefined") return false;
  const ua = navigator.userAgent;
  return (
    /Android|iPhone|iPad|iPod/i.test(ua) ||
    (ua.includes("Macintosh") && navigator.maxTouchPoints > 1)
  );
}

/** 是否为提供桌面专属能力的 Tauri 宿主。 */
export function isDesktop(): boolean {
  return !isWebui() && !isMobilePlatform();
}

type Route = { method: "GET" | "POST"; path: string };

/** Tauri command → HTTP 路由映射（webui 模式）。 */
const ROUTES: Record<string, Route> = {
  get_status: { method: "GET", path: "/api/status" },
  get_accounts: { method: "GET", path: "/api/accounts" },
  copy_account_memory: { method: "POST", path: "/api/accounts/copy-memory" },
  get_codebuddy_cli_status: { method: "GET", path: "/api/codebuddy-cli/status" },
  install_codebuddy_cli_helper: { method: "POST", path: "/api/codebuddy-cli/install-helper" },
  switch_codebuddy_cli_account: { method: "POST", path: "/api/codebuddy-cli/switch" },
  get_codebuddy_cn_ide_status: { method: "GET", path: "/api/codebuddy-cn-ide/status" },
  switch_codebuddy_cn_ide_account: { method: "POST", path: "/api/codebuddy-cn-ide/switch" },
  detect_codebuddy_cn_ide_account: { method: "POST", path: "/api/codebuddy-cn-ide/detect" },
  list_codebuddy_ide_sessions: { method: "GET", path: "/api/codebuddy-cn-ide/sessions" },
  codebuddy_ide_session_links_preview: {
    method: "POST",
    path: "/api/codebuddy-cn-ide/session-links",
  },
  get_vscode_ext_status: { method: "GET", path: "/api/vscode-ext/status" },
  get_jetbrains_status: { method: "GET", path: "/api/jetbrains/status" },
  switch_jetbrains_account: { method: "POST", path: "/api/jetbrains/switch" },
  detect_jetbrains_account: { method: "POST", path: "/api/jetbrains/detect" },
  list_vscode_sessions: { method: "GET", path: "/api/vscode-ext/sessions" },
  switch_vscode_ext_account: { method: "POST", path: "/api/vscode-ext/switch" },
  vscode_session_links_preview: { method: "POST", path: "/api/vscode-ext/session-links" },
  detect_vscode_ext_account: { method: "POST", path: "/api/vscode-ext/detect" },
  get_codebuddy_ide_status: { method: "GET", path: "/api/codebuddy-ide/status" },
  switch_codebuddy_ide_account: { method: "POST", path: "/api/codebuddy-ide/switch" },
  detect_codebuddy_ide_account: { method: "POST", path: "/api/codebuddy-ide/detect" },
  list_codebuddy_intl_ide_sessions: { method: "GET", path: "/api/codebuddy-ide/sessions" },
  codebuddy_intl_ide_session_links_preview: {
    method: "POST",
    path: "/api/codebuddy-ide/session-links",
  },
  delete_account: { method: "POST", path: "/api/delete" },
  update_account_display: { method: "POST", path: "/api/update-account-display" },
  oauth_start: { method: "POST", path: "/api/oauth/start" },
  oauth_status: { method: "POST", path: "/api/oauth/status" },
  import_local: { method: "POST", path: "/api/import-local" },
  export_accounts: { method: "POST", path: "/api/export-accounts" },
  export_accounts_to_path: { method: "POST", path: "/api/export-accounts-to-path" },
  preview_import_accounts: { method: "POST", path: "/api/import/preview" },
  import_accounts: { method: "POST", path: "/api/import" },
  switch_account: { method: "POST", path: "/api/switch" },
  list_sessions: { method: "GET", path: "/api/sessions" },
  list_account_sessions: { method: "GET", path: "/api/sessions/account" },
  copy_sessions: { method: "POST", path: "/api/sessions/copy" },
  copy_sessions_cross: { method: "POST", path: "/api/sessions/copy-cross" },
  audit_session_duplicates: { method: "POST", path: "/api/sessions/audit-duplicates" },
  hide_duplicate_group: { method: "POST", path: "/api/sessions/hide-duplicate-group" },
  hide_exact_subgroup: { method: "POST", path: "/api/sessions/hide-exact-subgroup" },
  import_preview_file: { method: "POST", path: "/api/accounts/import-preview-file" },
  import_file: { method: "POST", path: "/api/accounts/import-file" },
  divergence_preview: { method: "POST", path: "/api/session-groups/divergence-preview" },
  canonical_audit: { method: "POST", path: "/api/sessions/canonical-audit" },
  canonical_resolve: { method: "POST", path: "/api/sessions/canonical" },
  search_sessions: { method: "POST", path: "/api/sessions/search" },
  export_session_markdown: { method: "POST", path: "/api/sessions/export-markdown" },
  account_merge_scan: { method: "POST", path: "/api/accounts/merge-scan" },
  account_merge_apply: { method: "POST", path: "/api/accounts/merge-apply" },
  env_check: { method: "GET", path: "/api/env-check" },
  storage_scan: { method: "POST", path: "/api/storage/scan" },
  storage_ownership_audit: { method: "POST", path: "/api/storage/ownership-audit" },
  auth_snapshot_status: { method: "POST", path: "/api/auth/snapshot-status" },
  auth_snapshot_capture: { method: "POST", path: "/api/auth/snapshot-capture" },
  auth_snapshot_seed: { method: "POST", path: "/api/auth/snapshot-seed" },
  storage_orphan_scan: { method: "POST", path: "/api/storage/orphan-scan" },
  storage_orphan_trash: { method: "POST", path: "/api/storage/orphan-trash" },
  detect_session_cwd_issues: { method: "POST", path: "/api/sessions/cwd-repair/detect" },
  find_sessions_by_old_cwd: { method: "POST", path: "/api/sessions/cwd-repair/find-by-old-cwd" },
  apply_session_cwd_repair_with_restart: { method: "POST", path: "/api/sessions/cwd-repair/apply" },
  scan_session_residuals: { method: "POST", path: "/api/sessions/residual-scan" },
  clean_session_residuals: { method: "POST", path: "/api/sessions/residual-clean" },
  get_session_transcript: { method: "POST", path: "/api/sessions/transcript" },
  session_recover_plan: { method: "POST", path: "/api/session/recover-plan" },
  session_recover_execute: { method: "POST", path: "/api/session/recover-execute" },
  session_purge_execute: { method: "POST", path: "/api/session/purge-execute" },
  session_handoff: { method: "POST", path: "/api/session/handoff" },
  storage_move_to_trash: { method: "POST", path: "/api/storage/move-to-trash" },
  storage_restore_trash: { method: "POST", path: "/api/storage/restore-trash" },
  storage_purge_trash: { method: "POST", path: "/api/storage/purge-trash" },
  storage_trim_plan: { method: "POST", path: "/api/storage/trim-plan" },
  storage_trim_batch: { method: "POST", path: "/api/storage/trim-batch" },
  storage_restore_trim: { method: "POST", path: "/api/storage/restore-trim" },
  list_duplicate_hides: { method: "POST", path: "/api/sessions/duplicate-hides" },
  restore_duplicate_hide: { method: "POST", path: "/api/sessions/restore-duplicate-hide" },
  session_links_preview: { method: "POST", path: "/api/session-links/preview" },
  session_links_preview_cross: { method: "POST", path: "/api/session-links/preview-cross" },
  session_sync_cross: { method: "POST", path: "/api/session-sync/cross" },
  list_session_groups: { method: "POST", path: "/api/session-groups/list" },
  get_session_group: { method: "POST", path: "/api/session-groups/detail" },
  preview_session_group_pair: { method: "POST", path: "/api/session-groups/preview" },
  sync_session_group_pair: { method: "POST", path: "/api/session-groups/sync" },
  sync_session_group_unify: { method: "POST", path: "/api/session-groups/unify" },
  sync_session_group_safe_batch: { method: "POST", path: "/api/session-groups/sync-safe" },
  add_session_group_member: { method: "POST", path: "/api/session-groups/add" },
  copy_linked_sessions: { method: "POST", path: "/api/session-groups/copy-linked" },
  vscode_restart_precheck: { method: "POST", path: "/api/vscode-ext/restart-precheck" },
  unlink_session_group_member: { method: "POST", path: "/api/session-groups/unlink" },
  delete_session_group: { method: "POST", path: "/api/session-groups/delete" },
  move_session_owner: { method: "POST", path: "/api/session-groups/move-owner" },
  get_checkin_status: { method: "GET", path: "/api/checkin/status" },
  get_credit_expiry: { method: "POST", path: "/api/credits" },
  get_credit_statistics: { method: "GET", path: "/api/credits/stats" },
  get_token_statistics: { method: "GET", path: "/api/token-stats" },
  get_token_requests: { method: "GET", path: "/api/token-stats/requests" },
  get_rate_limits: { method: "GET", path: "/api/rate-limits" },
  get_rate_limit_hook_status: { method: "GET", path: "/api/rate-limits/hook-status" },
  install_rate_limit_hook: { method: "POST", path: "/api/rate-limits/install-hook" },
  uninstall_rate_limit_hook: { method: "POST", path: "/api/rate-limits/uninstall-hook" },
  get_rate_limit_config: { method: "GET", path: "/api/rate-limits/config" },
  save_rate_limit_config: { method: "POST", path: "/api/rate-limits/config" },
  get_sync_delete_config: { method: "GET", path: "/api/session/sync-delete/config" },
  save_sync_delete_config: { method: "POST", path: "/api/session/sync-delete/config" },
  preview_delete_propagation: { method: "POST", path: "/api/session-groups/delete-propagation/preview" },
  execute_delete_propagation: { method: "POST", path: "/api/session-groups/delete-propagation/execute" },
  checkin: { method: "POST", path: "/api/checkin" },
  checkin_all: { method: "POST", path: "/api/checkin/all" },
  get_auto_checkin_config: { method: "GET", path: "/api/checkin/config" },
  save_auto_checkin_config: { method: "POST", path: "/api/checkin/config" },
  get_checkin_logs: { method: "GET", path: "/api/checkin/logs" },
  list_notifications: { method: "GET", path: "/api/notifications" },
  record_notification: { method: "POST", path: "/api/notifications/record" },
  clear_notifications: { method: "POST", path: "/api/notifications/clear" },
  get_travel_status: { method: "GET", path: "/api/travel/status" },
  get_auto_travel_config: { method: "GET", path: "/api/travel/config" },
  save_auto_travel_config: { method: "POST", path: "/api/travel/config" },
  get_auto_rotate_config: { method: "GET", path: "/api/rotate/config" },
  save_auto_rotate_config: { method: "POST", path: "/api/rotate/config" },
  rotate_status: { method: "GET", path: "/api/rotate/status" },
  run_rotate: { method: "POST", path: "/api/rotate/run" },
  get_rotate_logs: { method: "GET", path: "/api/rotate/logs" },
  refresh_account_token: { method: "POST", path: "/api/refresh-token" },
  get_github_config: { method: "GET", path: "/api/update/config" },
  save_github_config: { method: "POST", path: "/api/update/config" },
  check_update: { method: "GET", path: "/api/update/check" },
  switch_progress: { method: "GET", path: "/api/switch/progress" },
};

/**
 * 档位参数只在国际版时下发：缺省（国内版）保持改造前的请求体逐字一致，
 * Tauri 走 `invoke(cmd, undefined)`，HTTP 走无 query 的路径。
 */
function variantArgs(variant?: WbVariant): Record<string, unknown> | undefined {
  return variant === "ai" ? { variant } : undefined;
}

function queryString(args?: Record<string, unknown>): string {
  if (!args) return "";
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(args)) {
    if (value === undefined || value === null) continue;
    params.set(key, String(value));
  }
  const text = params.toString();
  return text ? `?${text}` : "";
}

/** 页面当前来源，仅用于错误提示；缺失时返回空串，调用方据此省略括号。 */
function currentOrigin(): string {
  if (typeof window === "undefined") return "";
  const origin = window.location?.origin;
  return typeof origin === "string" ? origin : "";
}

async function httpCall<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const route = ROUTES[cmd];
  if (!route) throw new Error(`webui 模式暂不支持该操作: ${cmd}`);
  let res: Response;
  try {
    // 相对路径以页面自身来源为基准（服务端口 / SSH 转发端口 / localhost 与
    // 127.0.0.1 混用都自动跟随），不能写死 127.0.0.1:57890。
    const url =
      route.method === "GET"
        ? `${route.path}${queryString(args)}`
        : route.path;
    res = await fetch(url, {
      method: route.method,
      headers: { "Content-Type": "application/json" },
      body: route.method === "POST" ? JSON.stringify(args ?? {}) : undefined,
    });
  } catch {
    const origin = currentOrigin();
    throw new Error(
      origin
        ? `无法连接 workbuddy-switch 服务（${origin}），请先运行 \`workbuddy-switch\``
        : `无法连接 workbuddy-switch 服务，请先运行 \`workbuddy-switch\``,
    );
  }
  const data = await res.json().catch(() => ({}));
  if (!res.ok) {
    throw new Error(data.message || data.error || `请求失败 (${res.status})`);
  }
  return data as T;
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (demoModeEnabled) {
    if (cmd === "get_credit_statistics" && args?.refresh === true) {
      throw new Error(DEMO_UNAVAILABLE_MESSAGE);
    }
    if (!DEMO_READ_COMMANDS.has(cmd)) throw new Error(DEMO_UNAVAILABLE_MESSAGE);
    return screenshotDemoResponse(cmd, args) as T;
  }
  if (!isWebui()) return invoke<T>(cmd, args);
  return httpCall<T>(cmd, args);
}

// ---------------------------------------------------------------------------
// 状态 / 账号
// ---------------------------------------------------------------------------

/** 运行状态 / 当前账号 / 应用路径；`variant` 缺省为国内版。 */
export function getStatus(variant?: WbVariant): Promise<AppStatus> {
  return call("get_status", variantArgs(variant));
}

/** 返回全部档位的账号，由调用方按 `variant` 过滤。 */
export function getAccounts(): Promise<{ accounts: AccountMeta[] }> {
  return call("get_accounts");
}

/** 复制一个账号的本地工作记忆（MEMORY.md）到另一个账号；目标已有内容时后端先备份。 */
export function copyAccountMemory(
  sourceAccountId: string,
  targetAccountId: string,
): Promise<MemoryCopyResult> {
  return call("copy_account_memory", { sourceAccountId, targetAccountId });
}

export function getCodebuddyCliStatus(): Promise<CodeBuddyCliStatus> {
  return call("get_codebuddy_cli_status");
}

export function installCodebuddyCliHelper(): Promise<CodeBuddyCliInstallResult> {
  return call("install_codebuddy_cli_helper");
}

/**
 * 切换 CodeBuddy CLI 默认账号。
 *
 * @param closeRunningCli 已废弃：后端一律先关闭正在运行的 CLI 再写状态，该入参被忽略。
 *   仅为兼容既有调用方保留（HTTP 路径仍会原样发送）。
 */
export function switchCodebuddyCliAccount(
  accountId: string,
  closeRunningCli = false,
): Promise<CodeBuddyCliSwitchResult> {
  if (demoModeEnabled) {
    return new Promise((resolve, reject) => {
      window.setTimeout(() => {
        try {
          resolve(
            screenshotDemoResponse("switch_codebuddy_cli_account", {
              accountId,
              closeRunningCli,
            }) as CodeBuddyCliSwitchResult,
          );
        } catch (error) {
          reject(error);
        }
      }, 1200);
    });
  }
  return call("switch_codebuddy_cli_account", { accountId, closeRunningCli });
}

export function getCodebuddyCnIdeStatus(): Promise<CodeBuddyCnIdeStatus> {
  return call("get_codebuddy_cn_ide_status");
}

/**
 * 切换 CodeBuddy IDE 账号（可同时复制 / 同步会话）。
 *
 * `restart` 默认 true：IDE 运行时由后端先关闭、写入后再重新打开。
 * `copySessions` 非空时切换前把勾选会话复制到目标账号（默认沿用会话 id，冲突才重随机）；
 * `syncSelections` 与 VS Code 侧同形；两者都不传时行为与纯切换逐字一致。
 */
export function switchCodebuddyCnIdeAccount(
  accountId: string,
  restart = true,
  copySessions?: VscodeSessionRef[],
  syncSelections?: SessionSyncSelection[],
): Promise<CodeBuddyCnIdeSwitchResult> {
  return call("switch_codebuddy_cn_ide_account", { accountId, restart, copySessions, syncSelections });
}

/** 列出当前 CodeBuddy IDE 账号可复制的会话（未登录/未安装时返回空列表）。 */
export function listCodebuddyIdeSessions(): Promise<VscodeSessionList> {
  return call("list_codebuddy_ide_sessions");
}

/**
 * 预览「当前 CodeBuddy IDE 账号 → 目标账号」可同步的关联会话。
 *
 * 只读：`defaultChecked` 与 `availableModes` 是勾选权限的唯一来源，前端不得自行扩大。
 */
export function codebuddyIdeSessionLinksPreview(
  targetAccountId: string,
): Promise<SessionLinksPreview> {
  return call("codebuddy_ide_session_links_preview", { targetAccountId });
}

export function detectCodebuddyCnIdeAccount(): Promise<{
  ok: boolean;
  found: boolean;
  matched?: boolean;
  accountId?: string;
  message?: string;
}> {
  return call("detect_codebuddy_cn_ide_account");
}

export function getVscodeExtStatus(): Promise<VscodeExtStatus> {
  return call("get_vscode_ext_status");
}

/** 列出当前 VS Code 扩展账号可复制的会话（未安装/未登录时返回空列表）。 */
export function listVscodeSessions(): Promise<VscodeSessionList> {
  return call("list_vscode_sessions");
}

/**
 * 预览「当前 VS Code CodeBuddy 插件账号 → 目标账号」可同步的关联会话。
 *
 * 只读：`defaultChecked` 与 `availableModes` 是勾选权限的唯一来源，前端不得自行扩大。
 */
export function vscodeSessionLinksPreview(targetAccountId: string): Promise<SessionLinksPreview> {
  return call("vscode_session_links_preview", { targetAccountId });
}

/**
 * 切换 VS Code CodeBuddy 扩展账号。
 *
 * `restart` 默认 true：VS Code 运行时由后端先优雅退出、写入后再重新打开；
 * 传 false 退回「请先完全退出 VS Code」的手动模式（不在编辑器中自动操作）。
 * `syncSelections` 与 WorkBuddy 侧同形；只传它（不传 `copySessions`）也能执行同步。
 */
export function switchVscodeExtAccount(
  accountId: string,
  restart = true,
  copySessions?: VscodeSessionRef[],
  syncSelections?: SessionSyncSelection[],
): Promise<VscodeExtSwitchResult> {
  return call("switch_vscode_ext_account", { accountId, restart, copySessions, syncSelections });
}

export function detectVscodeExtAccount(): Promise<{
  ok: boolean;
  found: boolean;
  matched?: boolean;
  accountId?: string;
  message?: string;
}> {
  return call("detect_vscode_ext_account");
}

export function getJetbrainsStatus(): Promise<JetbrainsStatus> {
  return call("get_jetbrains_status");
}

/**
 * 切换 JetBrains IDE（IDEA / PyCharm）CodeBuddy 插件账号。
 *
 * `restart` 默认 true：IDE 运行时由后端先优雅退出、写入后再重新打开；
 * 传 false 退回「请先完全退出 IDE」的手动模式（不在 IDE 中自动操作）。
 * `configDirs` 可选：目标配置目录名列表（如 ["PyCharm2026.2"]），缺省 / 空
 * = 全部装了插件的 IDE；非空时只写所选目录、只关闭/重开这些目录的运行实例。
 */
export function switchJetbrainsAccount(
  accountId: string,
  restart = true,
  configDirs?: string[],
): Promise<JetbrainsSwitchResult> {
  return call("switch_jetbrains_account", { accountId, restart, configDirs });
}

export function detectJetbrainsAccount(): Promise<{
  ok: boolean;
  found: boolean;
  matched?: boolean;
  accountId?: string;
  message?: string;
}> {
  return call("detect_jetbrains_account");
}

export function getCodebuddyIdeStatus(): Promise<CodeBuddyCnIdeStatus> {
  return call("get_codebuddy_ide_status");
}

/**
 * 切换 CodeBuddy IDE（国际版）账号（可同时复制 / 同步会话）。
 *
 * `restart` 默认 true：IDE 运行时由后端先关闭、写入后再重新打开。
 * `copySessions` 非空时切换前把勾选会话复制到目标账号（默认沿用会话 id，冲突才重随机）；
 * `syncSelections` 与国内版同形；两者都不传时行为与纯切换逐字一致。
 */
export function switchCodebuddyIdeAccount(
  accountId: string,
  restart = true,
  copySessions?: VscodeSessionRef[],
  syncSelections?: SessionSyncSelection[],
): Promise<CodeBuddyCnIdeSwitchResult> {
  return call("switch_codebuddy_ide_account", { accountId, restart, copySessions, syncSelections });
}

/** 列出当前国际版 CodeBuddy IDE 账号可复制的会话（未登录/未安装时返回空列表）。 */
export function listCodebuddyIntlIdeSessions(): Promise<VscodeSessionList> {
  return call("list_codebuddy_intl_ide_sessions");
}

/**
 * 预览「当前国际版 CodeBuddy IDE 账号 → 目标账号」可同步的关联会话。
 *
 * 只读：`defaultChecked` 与 `availableModes` 是勾选权限的唯一来源，前端不得自行扩大。
 */
export function codebuddyIntlIdeSessionLinksPreview(
  targetAccountId: string,
): Promise<SessionLinksPreview> {
  return call("codebuddy_intl_ide_session_links_preview", { targetAccountId });
}

export function detectCodebuddyIdeAccount(): Promise<{
  ok: boolean;
  found: boolean;
  matched?: boolean;
  accountId?: string;
  message?: string;
}> {
  return call("detect_codebuddy_ide_account");
}


export function deleteAccount(accountId: string): Promise<{ ok: boolean }> {
  return call("delete_account", { accountId });
}

/**
 * 更新账号本地展示字段（备注 / 显示选择）。
 * patch 只传需要改的项：`note`（字符串或 null 清空）、`displayField`。
 */
export function updateAccountDisplay(
  accountId: string,
  patch: { note?: string | null; displayField?: DisplayField },
): Promise<{ ok: boolean; account: AccountMeta }> {
  if (demoModeEnabled) {
    return Promise.resolve(
      screenshotDemoResponse("update_account_display", { accountId, patch }) as {
        ok: boolean;
        account: AccountMeta;
      },
    );
  }
  return call("update_account_display", { accountId, patch });
}

/** 发起登录：国内版为扫码授权，国际版为浏览器 Web 登录授权；`variant` 缺省为国内版（档位由后端记忆，轮询无需再传）。 */
export function oauthStart(variant?: WbVariant): Promise<OAuthStartResult> {
  return call("oauth_start", variantArgs(variant));
}

export function oauthStatus(loginId: string): Promise<OAuthPollResult> {
  return call("oauth_status", { loginId });
}

/** 导入本机当前登录态；`variant` 缺省为国内版（对应各自的登录态文件）。 */
export function importLocal(variant?: WbVariant): Promise<{ ok: boolean; account: AccountMeta }> {
  return call("import_local", variantArgs(variant));
}

export function exportAccounts(accountIds: string[]): Promise<{ ok: boolean; accounts: AccountRecord[] }> {
  return call("export_accounts", { accountIds });
}

/** 桌面端：把完整记录写入用户选择的路径（系统保存对话框产物）；给了口令即加密导出。 */
export function exportAccountsToPath(
  accountIds: string[],
  path: string,
  password?: string,
): Promise<{ ok: boolean; path: string }> {
  return call("export_accounts_to_path", { accountIds, path, password });
}

export function previewImportAccounts(
  fileText: string,
): Promise<{ accounts: ImportPreviewAccount[]; total: number }> {
  return call("preview_import_accounts", { fileText });
}

export function importAccounts(fileText: string, indexes: number[]): Promise<ImportResult> {
  return call("import_accounts", { fileText, indexes });
}

export function switchAccount(args: {
  accountId: string;
  restart?: boolean;
  /** 归属迁移（零拷贝）：切换时把这些会话的 owner 改到目标账号，不产生副本。 */
  moveOwnerSessionIds?: string[];
  copySessionIds?: string[];
  syncSelections?: SessionSyncSelection[];
}): Promise<SwitchResult> {
  return call("switch_account", args as unknown as Record<string, unknown>);
}

/** 切换进度（webui 轮询用；桌面端走事件，此函数无副作用）。 */
export function switchProgress(): Promise<{ running: boolean; progress: string | null }> {
  return call("switch_progress");
}

/** 当前登录态的会话列表；`variant` 缺省为国内版。 */
export function listSessions(variant?: WbVariant): Promise<{
  sessions: Session[];
  current: string | null;
  /** 后端生效的「单会话复制上限」字节数（界面不要自己写死）。 */
  copyLimitBytes?: number;
  /** 后端生效的「单次复制总量上限」字节数。 */
  copyTotalLimitBytes?: number;
}> {
  return call("list_sessions", variantArgs(variant));
}

/** 指定账号名下的会话列表（会话管理页的源账号视角）；账号不存在时后端返回明确错误。 */
export function listAccountSessions(accountId: string, client?: SessionGroupClient): Promise<{
  /** 插件侧会话没有 `cwd`（只有 `workspaceHash`）：调用方补齐默认值后再交给会话树。 */
  sessions: (Omit<Session, "cwd"> & { cwd?: string })[];
  current: string | null;
  variant?: WbVariant;
  /** 插件侧：插件数据仓根目录（`null` = 未找到目录，与「该账号无会话」区分）。 */
  dataRoot?: string | null;
  sourceUid?: string;
}> {
  return call("list_account_sessions", { accountId, ...(client ? { client } : {}) });
}

/** 把勾选会话复制到指定账号；返回 core 同形的复制报告（copied / alreadyLinked / errors）。 */
export function copySessions(
  targetAccountId: string,
  sessionIds: string[],
  allowBadLines = false,
): Promise<SessionCopyReport & { variant?: WbVariant }> {
  return call("copy_sessions", { targetAccountId, sessionIds, allowBadLines });
}

/**
 * 跨档把会话从**显式源账号**复制到**显式目标账号**（会话管理页用）。
 *
 * 与 `copySessions` 同形，只多一个 `sourceAccountId`：源可为国内版或国际版账号，
 * 不再要求源是当前登录账号；报告另带 `sourceVariant` / `targetVariant`。
 */
export function copySessionsCross(
  sourceAccountId: string,
  targetAccountId: string,
  sessionIds: string[],
  allowBadLines = false,
): Promise<SessionCopyReport & { variant?: WbVariant }> {
  return call("copy_sessions_cross", {
    sourceAccountId,
    targetAccountId,
    sessionIds,
    allowBadLines,
  });
}

/**
 * 预览「当前账号 → 目标账号」可同步的关联会话（只读）。
 *
 * 默认勾选与可选模式都来自后端：前端只按 `defaultChecked` / `availableModes` 渲染，
 * 不自行扩大权限。`variant` 缺省由后端取目标账号自身档位。
 */
export function sessionLinksPreview(
  targetAccountId: string,
  variant?: WbVariant,
): Promise<SessionLinksPreview> {
  const args: Record<string, unknown> = { targetAccountId };
  if (variant === "ai") args.variant = variant;
  return call("session_links_preview", args);
}

/**
 * 预览「显式来源账号 → 显式目标账号」可同步的关联会话（只读；跨档支持）。
 *
 * 与 `sessionLinksPreview` 同形，多一个 `sourceAccountId`；成员内容按成员自身档位读取
 * （跨档组的源读源档、目标读目标档）。报告在跨档时带 `sourceVariant` / `targetVariant`。
 */
export function sessionLinksPreviewCross(
  sourceAccountId: string,
  targetAccountId: string,
): Promise<SessionLinksPreview> {
  return call("session_links_preview_cross", { sourceAccountId, targetAccountId });
}

/**
 * 把显式来源账号的新增同步到显式目标账号（跨档支持；会话管理页用）。
 *
 * `syncSelections` 与切号弹窗同形（含预览凭据，执行时后端逐项复核）；
 * 目标档客户端运行时会返回明确错误（不写半成品）。
 */
export function sessionSyncCross(
  sourceAccountId: string,
  targetAccountId: string,
  syncSelections: SessionSyncSelection[],
): Promise<SessionSyncReport> {
  return call("session_sync_cross", { sourceAccountId, targetAccountId, syncSelections });
}

export function listSessionGroups(client: SessionGroupClient, variantScope?: WbVariant): Promise<SessionGroupList> {
  return call("list_session_groups", { client, ...(variantScope ? { variantScope } : {}) });
}

export function getSessionGroup(client: SessionGroupClient, groupId: string, variantScope?: WbVariant, fast = false): Promise<SessionGroupDetail> {
  return call("get_session_group", { client, groupId, fast, ...(variantScope ? { variantScope } : {}) });
}

export function previewSessionGroupPair(args: {
  client: SessionGroupClient;
  groupId: string;
  sourceMemberId: string;
  targetMemberId: string;
  variantScope?: WbVariant;
}): Promise<SessionGroupPairPreview> {
  return call("preview_session_group_pair", args as unknown as Record<string, unknown>);
}

export function syncSessionGroupPair(args: {
  client: SessionGroupClient;
  groupId: string;
  sourceMemberId: string;
  targetMemberId: string;
  previewToken: string;
  mode: SessionSyncMode;
  variantScope?: WbVariant;
  /** 已获用户授权（确认框）时传 `true`：插件侧运行中允许关闭并重开 VS Code。 */
  restart?: boolean;
}): Promise<SessionGroupActionReport> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  return call("sync_session_group_pair", args as unknown as Record<string, unknown>);
}

export function syncSessionGroupUnify(args: {
  client: "workbuddy" | "vscodeExt";
  groupId: string;
  sourceMemberId: string;
  targets: { targetMemberId: string; previewToken: string; mode: SessionSyncMode }[];
  /** 已获用户授权（确认框）时传 `true`：插件侧运行中允许关闭并重开 VS Code。 */
  restart?: boolean;
}): Promise<SessionGroupActionReport> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  return call("sync_session_group_unify", args as unknown as Record<string, unknown>);
}

export function syncSessionGroupSafeBatch(client: SessionGroupClient, groupId: string, variantScope?: WbVariant, restart?: boolean): Promise<SessionGroupActionReport> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  return call("sync_session_group_safe_batch", { client, groupId, ...(variantScope ? { variantScope } : {}), ...(restart ? { restart: true } : {}) });
}

export function addSessionGroupMember(args: {
  client: SessionGroupClient;
  groupId: string;
  sourceMemberId: string;
  targetAccountId: string;
  variantScope?: WbVariant;
  /** 已获用户授权（确认框）时传 `true`：插件侧运行中允许关闭并重开 VS Code。 */
  restart?: boolean;
}): Promise<{ status: "linked" | "alreadyLinked" | "copiedUnlinked" | "failed"; editorError?: string; restartedEditor?: boolean; /** 内容缺失 / 索引丢失而被跳过的会话。 */ skipped?: { id: string; error: string }[]; [key: string]: unknown }> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  return call("add_session_group_member", args as unknown as Record<string, unknown>);
}

/** 插件：把来源账号的勾选会话复制到目标账号并登记关联（无现成组则新建关联组）。 */
export function copyLinkedSessions(args: {
  client: SessionGroupClient;
  sourceAccountId: string;
  targetAccountId: string;
  sessionIds: string[];
  /** 已获用户授权（确认框）时传 `true`：运行中允许关闭并重开 VS Code。 */
  restart?: boolean;
}): Promise<{ status: "linked" | "alreadyLinked" | "copiedUnlinked" | "failed"; editorError?: string; restartedEditor?: boolean; [key: string]: unknown }> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  return call("copy_linked_sessions", args as unknown as Record<string, unknown>);
}

/** 预检：当前是否需要关闭 VS Code（运行中 且 目标账号含当前登录账号）；供前端决定是否先弹确认框。 */
export function vscodeRestartPrecheck(targetAccountIds: string[]): Promise<{ required: boolean; running: boolean }> {
  return call("vscode_restart_precheck", { targetAccountIds });
}

/**
 * 取消关联：把成员从会话组移除（只解除管理关系，不删除账号内的会话内容）。
 *
 * `groupRemoved` 表示移除后组内已无成员，该组已被删除。
 */
/**
 * 迁移会话归属：把会话改到另一个账号。
 *
 * 零拷贝 —— 正文留在原处，只改数据库里的 user_id，因此**不占额外磁盘**。
 * 后端会拒绝：同账号、已软删、属于关联组、已登记云端映射。
 */
export function moveSessionOwner(args: {
  variant: WbVariant;
  sourceUid: string;
  targetUid: string;
  sessionId: string;
}): Promise<{ sessionId: string; title: string }> {
  return call("move_session_owner", args as unknown as Record<string, unknown>);
}

export function unlinkSessionGroupMember(args: {
  client: SessionGroupClient;
  groupId: string;
  memberId: string;
  variantScope?: WbVariant;
}): Promise<{ status: "removed" | "groupRemoved"; client: SessionGroupClient; groupId: string; memberId: string; remaining: number }> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  return call("unlink_session_group_member", args as unknown as Record<string, unknown>);
}

/**
 * 删除会话组：组内所有成员一起解除关联（只解除管理关系，不删除账号内的会话内容）。
 */
export function deleteSessionGroup(args: {
  client: SessionGroupClient;
  groupId: string;
  variantScope?: WbVariant;
}): Promise<{ status: "groupRemoved"; client: SessionGroupClient; groupId: string; removed: number }> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  return call("delete_session_group", args as unknown as Record<string, unknown>);
}

/** 打开系统设置授权面板（桌面端专用；webui 模式由服务进程权限决定，无操作）。 */
export function openPermissionSettings(
  target?: "app_management" | "all_files",
): Promise<void> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  if (isWebui()) return Promise.resolve();
  return call("open_permission_settings", { target: target ?? "app_management" });
}

/** 权限自检：桌面端写探针（按档位写在对应登录态文件旁）；webui 模式由服务进程权限决定。 */
export function checkAuthPermission(variant?: WbVariant): Promise<{
  ok: boolean;
  message?: string;
  error?: string;
  dir?: string;
  hint?: string;
}> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  if (isWebui()) {
    return Promise.resolve({
      ok: true,
      message: "webui 模式由服务进程（终端启动）的权限决定，无需额外授权",
      hint: "",
    });
  }
  return call("check_auth_permission", variantArgs(variant));
}

/** 在 Finder 中显示当前 App（桌面端专用；webui 无操作）。 */
export function revealAppInFinder(): Promise<void> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  if (isWebui()) return Promise.resolve();
  return call("reveal_app_in_finder");
}
// ---------------------------------------------------------------------------
// 阶段 3：签到 + token 刷新
// ---------------------------------------------------------------------------

export async function getCheckinStatus(accountId: string): Promise<{
  ok: boolean;
  todayCheckedIn?: boolean;
  active?: boolean;
  inactive?: boolean;
  dailyCredit?: number;
  message?: string;
  result?: string;
  reason?: string;
  error?: string;
  raw?: unknown;
  /** 该行所属档位（档位取账号自身）；缺省按国内版处理。 */
  variant?: WbVariant;
}> {
  // 两个宿主都只查询目标账号；Web 端不再为每个账号重复请求整份列表。
  return call("get_checkin_status", { accountId });
}

export function getCreditExpiry(accountId: string): Promise<CreditExpiry> {
  return call("get_credit_expiry", { accountId });
}

export function getCreditStatistics(refresh = false): Promise<CreditStatistics> {
  return call("get_credit_statistics", refresh ? { refresh: true } : undefined);
}

export function getTokenStatistics(
  days?: number,
  requests?: boolean,
  refresh?: boolean,
): Promise<TokenStatistics> {
  const args: Record<string, unknown> = {};
  if (days) args.days = days;
  if (requests) args.requests = true;
  if (refresh) args.refresh = true;
  return call("get_token_statistics", Object.keys(args).length ? args : undefined);
}

/** 只取 CodeBuddy CLI 明细，不重算其他来源。 */
export function getTokenRequests(days?: number, refresh?: boolean): Promise<TokenRequests> {
  const args: Record<string, unknown> = {};
  if (days) args.days = days;
  if (refresh) args.refresh = true;
  return call("get_token_requests", Object.keys(args).length ? args : undefined);
}

/**
 * 模型限额台账：一次返回**全部账号**当前受限的模型与官方恢复时刻。
 *
 * 不传档位：扫描本身就是全局的（两档位各扫一遍）。后端把 hook 信号与日志扫描
 * 合并后返回，日志扫描按 5 分钟节流（`scannedAt` 是最近一次真实扫描时刻）。
 */
export function getRateLimits(): Promise<RateLimitsPayload> {
  return call("get_rate_limits");
}

/** 限额 hook 安装状态（脚本 + 三处客户端配置）。 */
export function getRateLimitHookStatus(): Promise<RateLimitHookStatus> {
  return call("get_rate_limit_hook_status");
}

/** 安装限额 hook（幂等、写前备份；返回安装后的状态）。 */
export function installRateLimitHook(): Promise<RateLimitHookStatus> {
  return call("install_rate_limit_hook");
}

/** 卸载限额 hook（移除注册条目并尽量逐字节还原配置）。 */
export function uninstallRateLimitHook(): Promise<RateLimitHookStatus> {
  return call("uninstall_rate_limit_hook");
}

/** 限额监听开关（关闭后不扫日志、不渲染限额 chip）。 */
export function getRateLimitConfig(): Promise<RateLimitConfig> {
  return call("get_rate_limit_config");
}

export function saveRateLimitConfig(config: RateLimitConfig): Promise<RateLimitConfig> {
  return call("save_rate_limit_config", {
    config: config as unknown as Record<string, unknown>,
  });
}

/** 同步删除状态开关：开启必须带二次确认。 */
export function getSyncDeleteConfig(): Promise<SyncDeleteConfig> {
  return call("get_sync_delete_config");
}

export function saveSyncDeleteConfig(
  enabled: boolean,
  confirmed = false,
): Promise<SyncDeleteConfig> {
  return call("save_sync_delete_config", { config: { enabled, confirmed } });
}

/** B-16：预览跨账号传播软删（只读）。 */
export function previewDeletePropagation(groupId: string, variantScope?: WbVariant): Promise<DeletePropagationPreview> {
  return call("preview_delete_propagation", { groupId, ...(variantScope ? { variantScope } : {}) });
}

/** B-16：带预览 token 执行传播。 */
export function executeDeletePropagation(groupId: string, token: string, variantScope?: WbVariant): Promise<DeletePropagationResult> {
  return call("execute_delete_propagation", { groupId, token, ...(variantScope ? { variantScope } : {}) });
}

export function checkin(accountId: string): Promise<CheckinResult> {
  return call("checkin", { accountId });
}

/**
 * 批量签到：不传档位时覆盖全部档位；显式传入时只处理该档位。
 * 关闭自动签到的账号会被跳过，并逐账号返回 skipped 原因（设置页与托盘同样遵守）。
 * `respectWindow=true` 时遵守签到时间段：窗口外整轮返回 skipped /
 * `outside_checkin_window`，不发起任何签到请求（账号页「刷新并签到」专用）；
 * 缺省不下发该字段，保持设置页 / 托盘 / 旧客户端的立即签到语义。
 *
 * 这里**不能**用 `variantArgs`：`checkin_all` 的缺省语义是「全部档位」，国内版若
 * 缺省不传参，账号页在国内版 Tab 触发的批量签到会打到国际版账号。显式下发 `cn`
 * 与改造前等价（改造前账号库里只有国内版账号）。
 */
export function checkinAll(variant?: WbVariant, respectWindow?: boolean): Promise<{
  accounts: {
    accountId: string;
    email: string;
    result: string;
    error?: string;
    inactive?: boolean;
    reason?: string;
    message?: string;
    credit?: number | null;
  }[];
  status?: string;
  reason?: string;
}> {
  const args: Record<string, unknown> = variant ? { variant } : {};
  if (respectWindow === true) args.respectWindow = true;
  return call("checkin_all", args);
}

export function getAutoCheckinConfig(): Promise<CheckinConfig> {
  return call("get_auto_checkin_config");
}

export function saveAutoCheckinConfig(config: CheckinConfig): Promise<CheckinConfig> {
  return call("save_auto_checkin_config", {
    config: config as unknown as Record<string, unknown>,
  });
}

export function getCheckinLogs(): Promise<{ logs: CheckinLog[] }> {
  return call("get_checkin_logs");
}

export async function getTravelStatus(accountId: string): Promise<TravelStatus> {
  if (demoModeEnabled) {
    return screenshotDemoResponse("get_travel_status", { accountId }) as TravelStatus;
  }
  if (isWebui()) {
    // webui 端为批量接口，按 accountId 过滤
    const all = await httpCall<{
      accounts: { accountId: string; email: string; label: TravelStatus["label"]; rewardCredit: number | null; locationName?: string | null; arriveAt?: number | null }[];
    }>("get_travel_status");
    const one = all.accounts.find((a) => a.accountId === accountId);
    return one
      ? { label: one.label, rewardCredit: one.rewardCredit, locationName: one.locationName ?? null, arriveAt: one.arriveAt ?? null }
      : { label: "untraveled", rewardCredit: null, locationName: null, arriveAt: null };
  }
  return call("get_travel_status", { accountId });
}

export function getAutoTravelConfig(): Promise<TravelConfig> {
  return call("get_auto_travel_config");
}

export function saveAutoTravelConfig(config: TravelConfig): Promise<TravelConfig> {
  return call("save_auto_travel_config", {
    config: config as unknown as Record<string, unknown>,
  });
}

export function getAutoRotateConfig(): Promise<AutoRotateConfig> {
  return call("get_auto_rotate_config");
}

export function saveAutoRotateConfig(config: AutoRotateConfig): Promise<AutoRotateConfig> {
  return call("save_auto_rotate_config", {
    config: config as unknown as Record<string, unknown>,
  });
}

export function getRotateStatus(): Promise<RotateStatus> {
  return call("rotate_status");
}

/**
 * 手动触发一次轮换检查。
 *
 * `notify`（可选）：因存活门控被推迟、但除门控外本来会切换时由 core 组装好的提示内容。
 * 桌面端由宿主（Rust）直接投递系统通知，这里只保留字段以描述完整返回契约；
 * 无头 server 不投递，调用方按需自行处理。
 */
export function runRotate(): Promise<{
  status: string;
  reason?: string;
  error?: string;
  to?: string;
  notify?: { title: string; body: string };
}> {
  return call("run_rotate");
}

export function getRotateLogs(): Promise<{ logs: RotateLog[] }> {
  return call("get_rotate_logs");
}

export function refreshAccountToken(accountId: string): Promise<AccountMeta> {
  return call("refresh_account_token", { accountId });
}

// ---------------------------------------------------------------------------
// 阶段 4：自动更新
// ---------------------------------------------------------------------------

export function getGithubConfig(): Promise<GithubConfig> {
  return call("get_github_config");
}

export function saveGithubConfig(config: GithubConfig): Promise<GithubConfig> {
  return call("save_github_config", {
    config: config as unknown as Record<string, unknown>,
  });
}

export function checkUpdate(proxy?: string, force?: boolean): Promise<UpdateInfo> {
  return call("check_update", { proxy: proxy?.trim() || null, force: force ?? false });
}

export function relaunchApp(): Promise<void> {
  return call("relaunch_app");
}

// ---------------------------------------------------------------------------
// 统一更新服务（桌面端；`update-state` 事件是阶段与进度的唯一来源）
// ---------------------------------------------------------------------------

/** 浏览器 / 演示模式没有更新服务：与弹窗既有文案逐字一致。 */
const UPDATE_UNSUPPORTED_MESSAGE = "浏览器 webui 模式不能直接安装桌面更新包";

/**
 * 更新状态快照（前端首屏初始化；之后由 `update-state` 事件推送）。
 *
 * webui 没有更新服务、演示模式禁止真实下载，两者都回落到静态快照：
 * 演示模式给「有新版」态，保证演示页 / 截图里的升级入口与外链完整。
 */
export function updateState(): Promise<UpdateSnapshot> {
  if (demoModeEnabled) {
    // 复用只读演示数据的版本号，避免版本号在两处硬编码。
    const demo = screenshotDemoResponse("check_update") as UpdateInfo;
    return Promise.resolve({
      phase: "available",
      latest: demo.latest ?? null,
      percent: null,
      message: null,
      checkedAt: null,
    });
  }
  if (isWebui()) {
    return Promise.resolve({
      phase: "idle",
      latest: null,
      percent: null,
      message: null,
      checkedAt: null,
    });
  }
  return call("update_state");
}

/** 启动更新包下载（异步，立即返回；进度走 `update-state` 事件与托盘）。 */
export function updateDownload(): Promise<void> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  if (isWebui()) return Promise.reject(new Error(UPDATE_UNSUPPORTED_MESSAGE));
  return call<unknown>("update_download").then(() => undefined);
}

/** 安装已下载的更新包并重启（用户点「重启以完成升级」时调用）。 */
export function updateRestart(): Promise<void> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  if (isWebui()) return Promise.reject(new Error(UPDATE_UNSUPPORTED_MESSAGE));
  return call<unknown>("update_restart").then(() => undefined);
}

// ---------------------------------------------------------------------------
// 开机自启（仅桌面端；webui 不提供同名接口，卡片也不在 webui 渲染）
// ---------------------------------------------------------------------------

/** 查询系统当前的开机自启注册状态（桌面端）。 */
export function getLaunchAtLoginEnabled(): Promise<boolean> {
  if (demoModeEnabled) return call("get_launch_at_login_enabled");
  if (!isDesktop()) return Promise.resolve(false);
  return call("get_launch_at_login_enabled");
}

/** 注册 / 移除系统开机自启，返回回读后的权威状态（桌面端）。 */
export function setLaunchAtLoginEnabled(enabled: boolean): Promise<boolean> {
  if (demoModeEnabled) return Promise.reject(new Error(DEMO_UNAVAILABLE_MESSAGE));
  if (!isDesktop()) return Promise.resolve(false);
  return call("set_launch_at_login_enabled", { enabled });
}

/** 把 Tauri command / HTTP 抛出的错误统一为 Error。 */
export function asError(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  return JSON.stringify(e ?? "未知错误");
}

/**
 * 限额台账（本 fork 适配层）。
 *
 * 上游 `getRateLimits()` 返回「按账号聚合的当前受限模型」；本函数把它摊平成
 * 单条事件列表，保持「限额台账」独立页的既有展示（事件表 + 倒计时 + 统计卡）。
 *
 * 注意：上游 payload 不含「扫描文件数 / 解析错误数」，故这两项恒为 0
 * （页面对 0 值做了隐藏处理）。
 */
export async function getLimits(_days?: number | null): Promise<LimitsLedger> {
  const payload = await getRateLimits();
  const now = Date.now();
  const events: LimitEvent[] = [];
  for (const account of payload.accounts ?? []) {
    for (const entry of account.limited ?? []) {
      events.push({
        occurredAt: entry.firstSeenAt,
        resetAt: entry.resetAt,
        sessionId: null,
        accountUid: account.accountId,
        model: entry.model,
        active: entry.resetAt > now,
        variant: account.variant ?? null,
      });
    }
  }
  events.sort((x, y) => y.occurredAt - x.occurredAt);
  return {
    generatedAt: payload.scannedAt ?? now,
    rangeDays: payload.windowDays ?? null,
    events,
    activeCount: events.filter((e) => e.active).length,
    filesScanned: 0,
    parseErrors: 0,
    coverageStartAt: null,
    coverageEndAt: null,
  };
}

export function dedupSessions(
  accountId: string,
): Promise<{ ok: boolean; removed: number; removedIds?: string[]; reason?: string }> {
  return call("dedup_sessions", { accountId });
}

/** 折叠同名/同目录会话（软隐藏冗余、保留数据）。每个 (工作区+标题) 分组仅保留最新一条。 */
export function collapseSessions(
  accountId: string,
): Promise<{ ok: boolean; removed: number; removedIds?: string[]; reason?: string }> {
  return call("collapse_sessions", { accountId });
}

/** 只读审计同名会话；不修改数据库、正文或关联表。 */
export function auditSessionDuplicates(accountId: string): Promise<SessionDuplicateAudit> {
  return call("audit_session_duplicates", { accountId });
}

/** 列出未恢复的软隐藏记录。 */
export function listDuplicateHides(accountId: string): Promise<{ ok: boolean; hides: SessionDuplicateHideRecord[] }> {
  return call("list_duplicate_hides", { accountId });
}

/** 恢复一次软隐藏；清 deleted_at 并重新激活关联。 */
export function restoreDuplicateHide(accountId: string, hideId: string): Promise<{
  ok: boolean;
  restored?: number;
  reactivated?: number;
  reason?: string;
  backup?: string;
  journalError?: string;
}> {
  return call("restore_duplicate_hide", { accountId, hideId });
}

/** 软隐藏重复组别名（正文保留、仅改 deleted_at）。 */
export function hideDuplicateGroup(
  accountId: string,
  cwd: string,
  title: string,
  keepSessionId: string,
  unlinkLinked = false,
): Promise<{
  ok: boolean;
  hidden?: number;
  unlinked?: number;
  skippedLinked?: number;
  reason?: string;
  backup?: string;
  restoreRecordSaved?: boolean;
  restoreRecordError?: string;
}> {
  return call("hide_duplicate_group", { accountId, cwd, title, keepSessionId, unlinkLinked });
}
// ---------------------------------------------------------------------------
// 通知存档（toast 事后可查）
// ---------------------------------------------------------------------------

/** 记录一条应用内提示（由 `lib/notify.ts` 统一调用；失败不影响提示本身）。 */
export function recordNotification(
  level: AppNotification["level"],
  title: string,
  description?: string,
): Promise<{ recorded: boolean }> {
  if (demoModeEnabled) return Promise.resolve({ recorded: false });
  return call("record_notification", { level, title, description });
}

/** 读取最近的通知（新的在前，最多 100 条）。 */
export function listNotifications(): Promise<{ items: AppNotification[] }> {
  if (demoModeEnabled) return Promise.resolve({ items: [] });
  return call("list_notifications");
}

/** 清空通知存档。 */
export function clearNotifications(): Promise<{ cleared: boolean }> {
  if (demoModeEnabled) return Promise.resolve({ cleared: false });
  return call("clear_notifications");
}

// ---------------------------------------------------------------------------
// 错误日志（前端崩溃 / 未捕获错误落盘，见 lib/error-report.ts）
// ---------------------------------------------------------------------------

/**
 * 上报一条错误到本地错误日志（桌面端落盘 `~/.wb-switch/error.log`）。
 *
 * webui / 演示模式没有落盘通道：静默忽略（调用方的本地提示不受影响）。
 */
export function logError(kind: ErrorLogKind, message: string, detail?: string): Promise<void> {
  if (demoModeEnabled || isWebui()) return Promise.resolve();
  return call<unknown>("log_error", { kind, message, detail: detail ?? null }).then(
    () => undefined,
  );
}

/** 错误日志文件路径（设置页展示）。 */
export function getErrorLogPath(): Promise<string> {
  // 演示模式给一条与其它演示路径同风格的值，保证演示页 / 截图里界面完整。
  if (demoModeEnabled) return Promise.resolve("/demo/.wb-switch/error.log");
  // webui 没有落盘通道（不写服务端日志），设置页不展示路径。
  if (isWebui()) return Promise.resolve("");
  return call<string>("get_error_log_path");
}

/** 在文件管理器中定位错误日志（桌面端；日志尚未生成时由后端打开所在目录）。 */
export function revealErrorLog(): Promise<void> {
  if (demoModeEnabled || isWebui()) return Promise.resolve();
  return call<unknown>("reveal_error_log").then(() => undefined);
}

/** 只软隐藏「完全相同子组」中除保留项外的成员（同组内的分叉成员不动）。 */
export function hideExactSubgroup(
  accountId: string,
  cwd: string,
  title: string,
  sessionIds: string[],
  keepSessionId: string,
  unlinkLinked = true,
): Promise<{
  ok: boolean;
  hidden?: number;
  unlinked?: number;
  skippedLinked?: number;
  keepSessionId?: string;
  kind?: string;
  backup?: string;
  restoreRecordSaved?: boolean;
  restoreRecordError?: string | null;
  reason?: string;
}> {
  return call("hide_exact_subgroup", {
    accountId,
    cwd,
    title,
    sessionIds,
    keepSessionId,
    unlinkLinked,
  });
}

export interface StorageCategory {
  id: string;
  label: string;
  hint: string;
  bytes: number;
  files: number;
  trashable: boolean;
  needsClientClosed: boolean;
  exists: boolean;
}

export interface TrashEntry {
  id: string;
  categoryId: string;
  label: string;
  variant: string;
  originalPath?: string;
  bytes: number;
  kind?: string;
  /** 单目录条目为文件数；`kind:"files"` 多文件条目为逐文件清单。 */
  files: number | { originalPath: string; stored: string; bytes?: number }[];
  createdAt: number;
}

export interface StorageScan {
  ok: boolean;
  variant: string;
  storeRoot: string;
  dataRoot: string;
  categories: StorageCategory[];
  trashableBytes: number;
  trash: { bytes: number; files: number; entries: TrashEntry[] };
  reason?: string;
}

export function storageScan(variant: "cn" | "ai"): Promise<StorageScan> {
  return call("storage_scan", { variant });
}

export function storageMoveToTrash(variant: "cn" | "ai", categoryId: string) {
  return call("storage_move_to_trash", { variant, categoryId }) as Promise<{
    ok: boolean;
    entry?: TrashEntry;
    reason?: string;
  }>;
}

export function storageRestoreTrash(entryId: string) {
  return call("storage_restore_trash", { entryId }) as Promise<{
    ok: boolean;
    restoredTo?: string;
    restored?: number;
    failed?: string[];
    reason?: string;
  }>;
}

export function storagePurgeTrash(olderThanDays: number) {
  return call("storage_purge_trash", { olderThanDays }) as Promise<{
    ok: boolean;
    purged?: number;
    bytes?: number;
  }>;
}

/** 一个可截断的关联组：已按可释放空间排序。 */
export interface StorageTrimCandidate {
  groupId: string;
  title: string;
  members: number;
  beforeBytes: number;
  freedBytes: number;
  /** 会被截断的副本份数（每组保留 1 份完整）。 */
  toTrim: number;
}

/** 批量截断计划（只读测算）。 */
export interface StorageTrimPlan {
  variant: string;
  budgetGb: number;
  keepLines: number;
  candidates: StorageTrimCandidate[];
  pickedBytes: number;
  freedBytes: number;
  skippedExisting: number;
  skippedDivergent: number;
  skippedNothing: number;
  /** 近期仍在被写的组（默认 15 分钟窗口）：正在用的对话不截断。 */
  skippedActive: number;
  /** 单组计划失败而跳过的数量（不静默吞掉）。 */
  skippedOthers: number;
  advice: string;
}

/** 执行结果：一个批次一个可回滚目录。 */
export interface StorageTrimOutcome {
  dir: string;
  groups: number;
  trimmed: number;
  freedBytes: number;
  skippedGroups: number;
  details: [string, string, number, number][];
  advice: string;
  /** 本次是否重新拉起了客户端（closeClient 生效时）。 */
  relaunched?: boolean;
}

export interface StorageRestoreTrimOutcome {
  restored: number;
  /** 截断后又被继续写过（哈希不符）而未覆盖的条数。 */
  changedOnDisk: number;
  missingBackup: number;
}

/** 只读测算本批可截断的组。 */
export function storageTrimPlan(
  variant: "cn" | "ai",
  budgetGb: number,
  turns: number,
): Promise<StorageTrimPlan> {
  return call("storage_trim_plan", { variant, budgetGb, turns });
}

/** 执行截断（先备份原件，整批可回滚）。`closeClient` 会先关客户端再执行。 */
export function storageTrimBatch(args: {
  variant: "cn" | "ai";
  groupIds: string[];
  turns: number;
  closeClient: boolean;
}): Promise<StorageTrimOutcome> {
  return call("storage_trim_batch", args);
}

/** 按批次目录整批回滚。 */
export function storageRestoreTrim(
  variant: "cn" | "ai",
  dir: string,
): Promise<StorageRestoreTrimOutcome> {
  return call("storage_restore_trim", { variant, dir });
}

export interface AccountMergeItem {
  id: string;
  label: string;
  hint: string;
  sourceExists: boolean;
  sourceBytes: number;
  targetExists: boolean;
  targetBytes: number;
}

export interface AccountMergeScan {
  ok: boolean;
  sourceUid: string;
  targetUid: string;
  items: AccountMergeItem[];
  notMigratable: string[];
  reason?: string;
}

export function accountMergeScan(accountId: string, targetAccountId: string): Promise<AccountMergeScan> {
  return call("account_merge_scan", { accountId, targetAccountId });
}

export function accountMergeApply(
  accountId: string,
  targetAccountId: string,
  itemIds: string[],
  overwrite: boolean,
) {
  return call("account_merge_apply", { accountId, targetAccountId, itemIds, overwrite }) as Promise<{
    ok: boolean;
    copied?: { id: string; label: string; bytes: number }[];
    skipped?: { id: string; label?: string; reason: string }[];
    backedUp?: number;
    backup?: string | null;
    reason?: string;
  }>;
}

export interface RecoverableSession {
  sessionId: string;
  title: string;
  userId: string;
  deletedAt: number;
  bodyBytes: number;
}

export interface RecoverPlan {
  variant: string;
  sessions: RecoverableSession[];
  missingBody: number;
  bodyBytes: number;
  advice: string;
}

export interface RecoverOutcome {
  restored: number;
  skipped: number;
  dbBackup: string;
}

export interface PurgeOutcome {
  dir: string;
  moved: number;
  bytes: number;
  skipped: number;
  advice: string;
}

export interface HandoffPlan {
  sessionId: string;
  fullBytes: number;
  tailBytes: number;
  turns: number;
  ratio: number;
  groupId?: string;
  members: number;
  advice: string;
}

export interface HandoffBrief {
  sessionId: string;
  title: string;
  turns: number;
  markdown: string;
}

export interface HandoffConflict {
  targetSessionId: string;
  title: string;
  otherGroup: string;
  sourceGroup: string;
  advice: string;
}

export interface HandoffShape {
  sessionId: string;
  beforeBytes: number;
  afterBytes: number;
  briefPath: string;
}

export interface HandoffResult {
  executed: boolean;
  plan: HandoffPlan;
  brief: HandoffBrief;
  conflict?: HandoffConflict | null;
  copyReport?: Record<string, unknown>;
  shape?: HandoffShape;
  sourceUid: string;
  targetUid: string;
}

export interface OrphanBodyScan {
  ok: boolean;
  count: number;
  bytes: number;
  deletedSessions?: number;
  sample?: { name: string; bytes: number }[];
  needsClientClosed?: boolean;
  reason?: string;
}

/** 一类体积统计（归属体检用）。 */
export interface OwnershipBucket {
  files: number;
  bytes: number;
}

/** 「只在本地」样本：id 与 uid 只给前缀，够定位又不整串外露。 */
export interface LocalOnlySample {
  sizeBytes: number;
  idPrefix: string;
  ownerPrefix: string;
  title: string;
  updatedAt: number;
}

/**
 * 归属体检结果：多少正文云端还有（丢了能回来）、多少只在本地（丢了就没了）。
 *
 * 判据来自客户端自己的数据：正文文件 + `edge-sync-mapping*.db` 的登记行；
 * 有映射只代表「云端有这个会话」，不代表内容已完整上传。
 */
/** 一条登录态快照：加密客户端切号的基本单位。 */
export interface AuthSnapshotInfo {
  uid: string;
  path: string;
  bytes: number;
  /** 快照文件修改时间（毫秒）；太旧说明已被客户端轮换作废。 */
  modifiedAt: number;
  isCurrent: boolean;
}

/** 从历史备份回填的结果（`auth_snapshot_seed`）。 */
export interface AuthSnapshotSeedReport {
  variant: string;
  seeded: number;
  skippedExisting: number;
  unusable: number;
  items: { uid: string; from: string; bytes: number; skipped: boolean; note: string }[];
  /** 仍然缺快照、只能登录一次的账号。 */
  missing: string[];
}

/** 登录态快照总览（`auth_snapshot_status`）。 */
export interface AuthSnapshotReport {
  variant: string;
  /** 客户端是否已启用加密登录态（5.13+）：决定切号走快照还是按令牌写。 */
  clientEncrypted: boolean;
  currentUid: string | null;
  currentNickname: string | null;
  accounts: number;
  accountsWithSnapshot: number;
  /** 仍缺快照、需要登录一次的账号。 */
  missing: string[];
  snapshots: AuthSnapshotInfo[];
  advice: string;
}

export interface StorageOwnershipReport {
  variant: string;
  scannedFiles: number;
  totalBytes: number;
  cloudBacked: OwnershipBucket;
  localOnly: OwnershipBucket;
  localTrashed: OwnershipBucket;
  orphan: OwnershipBucket;
  /** 侧边栏可见性五档：与云端映射/只在本地正交。旧后端可能不返回。 */
  sidebarVisibility?: {
    liveWithBody: number;
    liveMissingBody: number;
    trashedWithBody: number;
    trashedMissingBody: number;
    orphanBody: number;
  };
  /** 未删除但本地没有正文的会话数：客户端能看到、内容不在本地，属真异常。 */
  dbOnlyLive: number;
  /** 已进回收站且正文也不在的会话行数：正常残留，仅作对照。 */
  dbOnlyTrashed: number;
  mappingDbs: { file: string; rows: number; readable: boolean }[];
  localOnlyTop: LocalOnlySample[];
  verdict: string;
}

/** 一条环境变量体检结果：原始值 vs 实际生效值。 */
export interface EnvCheckEntry {
  name: string;
  raw: string | null;
  effective: string;
  /** default / applied / clamped / invalid */
  status: "default" | "applied" | "clamped" | "invalid";
  note: string;
}

export interface EnvCheckReport {
  entries: EnvCheckEntry[];
  warnings: string[];
}

/** 只读环境变量体检：上限被夹取/回落时能看见原因。 */
export function envCheck(): Promise<EnvCheckReport> {
  return call("env_check");
}

/** 登录态快照概览（只读，附带一次保鲜）。 */
export function authSnapshotStatus(variant: "cn" | "ai"): Promise<AuthSnapshotReport> {
  return call("auth_snapshot_status", { variant });
}

/** 从历史备份回填快照（只写工具快照目录，不碰客户端文件）。 */
export function authSnapshotSeed(
  variant: "cn" | "ai",
  execute: boolean,
): Promise<AuthSnapshotSeedReport> {
  return call("auth_snapshot_seed", { variant, execute });
}

/** 采集客户端当前登录账号的整份快照（加密客户端切号的前提）。 */
export function authSnapshotCapture(
  variant: "cn" | "ai",
): Promise<{ captured: boolean; path?: string | null; uid?: string | null }> {
  return call("auth_snapshot_capture", { variant });
}

/** 只读归属体检：不修改、不删除任何文件。 */
export function storageOwnershipAudit(variant: "cn" | "ai"): Promise<StorageOwnershipReport> {
  return call("storage_ownership_audit", { variant });
}

/** 只读扫描「已删除会话的正文残留」。 */
export function storageOrphanScan(variant: "cn" | "ai"): Promise<OrphanBodyScan> {
  return call("storage_orphan_scan", { variant });
}

/** 把残留正文移入回收站（多文件条目，可整条恢复；需先退出客户端）。 */
export function sessionRecoverPlan(variant: "cn" | "ai"): Promise<RecoverPlan> {
  return call("session_recover_plan", { variant });
}

export function sessionRecoverExecute(
  variant: "cn" | "ai",
  sessionIds: string[],
): Promise<RecoverOutcome> {
  return call("session_recover_execute", { variant, sessionIds });
}

export function sessionPurgeExecute(
  variant: "cn" | "ai",
  sessionIds: string[],
): Promise<PurgeOutcome> {
  return call("session_purge_execute", { variant, sessionIds });
}

export function sessionHandoff(
  sourceAccountId: string,
  targetAccountId: string,
  sessionId: string,
  turns: number,
  execute: boolean,
): Promise<HandoffResult> {
  return call("session_handoff", {
    sourceAccountId,
    targetAccountId,
    sessionId,
    turns,
    execute,
  });
}

export function storageOrphanTrash(variant: "cn" | "ai") {
  return call("storage_orphan_trash", { variant }) as Promise<{
    ok: boolean;
    moved?: number;
    bytes?: number;
    reason?: string;
  }>;
}

/** 导出指定会话为 Markdown（只读）。 */
export function exportSessionMarkdown(
  accountId: string,
  sessionId: string,
  title?: string,
): Promise<{
  ok: boolean;
  markdown?: string;
  messages?: number;
  records?: number;
  bytes?: number;
  fileName?: string;
  readError?: string | null;
  badLines?: { line: number; byteOffset: number; error: string }[];
  reason?: string;
}> {
  return call("export_session_markdown", { accountId, sessionId, title });
}

export interface SessionSearchHit {
  sessionId: string;
  uid: string;
  title: string;
  cwd: string;
  updatedAt: number;
  accountId: string | null;
  accountName: string | null;
  match: "title" | "body";
}

export interface SessionSearchResult {
  ok: boolean;
  items: SessionSearchHit[];
  total: number;
  bodyScanned?: number;
  truncated?: boolean;
  reason?: string;
}

/** 全局会话搜索：标题默认，可选正文扫描。 */
export function searchSessions(
  variant: "cn" | "ai",
  query: string,
  limit = 30,
  includeBody = false,
): Promise<SessionSearchResult> {
  return call("search_sessions", { variant, query, limit, includeBody });
}

/** 按路径预览导入文件（桌面端优先；解析在 Rust 侧完成）。加密备份需传口令。 */
export function previewImportFile(path: string, password?: string) {
  return call("import_preview_file", { path, password }) as Promise<{
    accounts: { index: number; uid: string; nickname: string; email: string; hasToken: boolean; encrypted: boolean }[];
    total: number;
  }>;
}

/** 按路径导入账号；加密备份需传口令。 */
export function importAccountsFile(
  path: string,
  indexes: number[],
  password?: string,
): Promise<ImportResult> {
  return call("import_file", { path, indexes, password });
}

export interface CanonicalCluster {
  title: string;
  cwd: string;
  accountCount: number;
  copyCount: number;
  bytes: number;
  covered: boolean;
  members: { sessionId: string; uid: string; updatedAt: number; bytes: number; covered: boolean }[];
}

export interface CanonicalAudit {
  ok: boolean;
  totalSessions?: number;
  oversized?: number;
  budgetExhausted?: boolean;
  cached?: boolean;
  cachedAt?: number;
  clusters: CanonicalCluster[];
  stats?: {
    logicalClusters: number;
    coveredClusters: number;
    uncoveredClusters: number;
    returned: number;
  };
  reason?: string;
}

/** 逻辑会话普查：跨账号同一段对话的族群（只读）。 */
export function auditCanonical(
  variant: "cn" | "ai",
  limit = 30,
  force = false,
): Promise<CanonicalAudit> {
  return call("canonical_audit", { variant, limit, force });
}

/** 解析某个会话所属的逻辑会话（canonical/alias）。 */
export function resolveSessionCanonical(
  variant: "cn" | "ai",
  uid: string,
  sessionId: string,
): Promise<{
  ok: boolean;
  covered: boolean;
  canonicalId: string | null;
  memberCount?: number;
  accountCount?: number;
  members?: { uid: string; sessionId: string; state: string; variant: string }[];
  reason?: string;
}> {
  return call("canonical_resolve", { variant, uid, sessionId });
}

export interface DivergenceMemberPreview {
  uid: string;
  sessionId: string;
  variant: string;
  messages: number;
  beyondCommon: number;
  items: { role: string; text: string }[];
}

export interface DivergencePreview {
  ok: boolean;
  group_id?: string;
  comparable?: number;
  commonPrefix?: number;
  /** 是否有副本因超大而采用"只比开头若干条"的采样模式。 */
  sampled?: boolean;
  members: DivergenceMemberPreview[];
  unavailable?: { sessionId: string; uid: string; reason: string; variant: string }[];
  reason?: string;
}

/** 消息级分叉预览：各副本「超出共同前缀」的消息。 */
export function divergencePreview(
  groupId: string,
  variant: "cn" | "ai",
  maxMessages = 10,
): Promise<DivergencePreview> {
  return call("divergence_preview", { groupId, variant, maxMessages });
}


import type {
  CwdOverride,
  ResidualCleanResult,
  ResidualScanReport,
  SessionCwdCandidate,
  SessionCwdDetectReport,
  SessionCwdRepairWithRestartResult,
  SessionTranscriptReport,
} from "./types";

/** 会话工作目录修复：只读检测 cwd 与空间目录不一致的会话。 */
export function detectSessionCwdIssues(
  variant?: WbVariant,
  uid?: string | null,
): Promise<SessionCwdDetectReport> {
  const trimmed = uid?.trim();
  return call("detect_session_cwd_issues", {
    ...variantArgs(variant),
    ...(trimmed ? { uid: trimmed } : {}),
  });
}

/** 会话工作目录修复：按旧目录检索会话（只读）。 */
export function findSessionsByOldCwd(
  variant?: WbVariant,
  oldCwd?: string,
  uid?: string | null,
): Promise<SessionCwdCandidate[]> {
  const trimmed = uid?.trim();
  return call("find_sessions_by_old_cwd", {
    ...variantArgs(variant),
    oldCwd: oldCwd ?? "",
    ...(trimmed ? { uid: trimmed } : {}),
  });
}

/** 会话工作目录修复（带守护）：按需关闭 WorkBuddy → 备份修复 → 重启 WorkBuddy。 */
export function applySessionCwdRepairWithRestart(
  variant: WbVariant | undefined,
  overrides: CwdOverride[],
  uid?: string | null,
): Promise<SessionCwdRepairWithRestartResult> {
  const trimmed = uid?.trim();
  return call("apply_session_cwd_repair_with_restart", {
    ...variantArgs(variant),
    overrides,
    ...(trimmed ? { uid: trimmed } : {}),
  });
}

/** 空间残留扫描：列出软删残留与无数据库记录的孤立产物（只读）。 */
export function scanSessionResiduals(
  variant?: WbVariant,
  uid?: string | null,
): Promise<ResidualScanReport> {
  const trimmed = uid?.trim();
  return call("scan_session_residuals", {
    ...variantArgs(variant),
    ...(trimmed ? { uid: trimmed } : {}),
  });
}

/** 空间残留清理：把选中残留产物移入工具回收站（可在存储管理恢复）。 */
export function cleanSessionResiduals(
  variant: WbVariant | undefined,
  sessionIds: string[],
  uid?: string | null,
): Promise<ResidualCleanResult> {
  const trimmed = uid?.trim();
  return call("clean_session_residuals", {
    ...variantArgs(variant),
    sessionIds,
    ...(trimmed ? { uid: trimmed } : {}),
  });
}


/** 会话正文只读解析：一轮工作一行摘要 + 对话/改动/全部三视图数据。 */
export function getSessionTranscript(
  variant?: WbVariant,
  sessionId?: string,
): Promise<SessionTranscriptReport> {
  return call("get_session_transcript", {
    ...variantArgs(variant),
    sessionId: sessionId ?? "",
  });
}
