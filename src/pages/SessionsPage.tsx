import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ChevronLeft, ChevronRight, CheckCircle2, Ellipsis, Folder, Link2, Loader2, MessageCircle, Layers3, RefreshCw, SlidersHorizontal, Trash2 } from "lucide-react";
import { toast } from "sonner";

import { CodeBuddyCnIdeMark, VscodeExtMark, WorkBuddyAiMark, WorkBuddyMark } from "@/components/product-marks";
import { DemoAction } from "@/components/demo-action";
import {
  BulkSyncResultDialog,
  type BulkSyncReport,
  type BulkSyncResultItem,
} from "@/components/bulk-sync-result-dialog";
import { GroupDetailPanel } from "@/components/session-group-detail";
import { SessionTreeList } from "@/components/session-tree";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { Card, CardContent } from "@/components/ui/card";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle, DialogTrigger } from "@/components/ui/dialog";
import { AlertDialog, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from "@/components/ui/alert-dialog";
import { DialogAutoHeight } from "@/components/ui/dialog-auto-height";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Skeleton } from "@/components/ui/skeleton";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { displayName } from "@/lib/account-display";
import * as api from "@/lib/api";
import type { AccountMeta, Session, SessionGroupClient, SessionGroupCurrentAccount, SessionGroupDetail, SessionGroupList, SessionGroupMemberDetail, SessionGroupSummary, SessionGroupUnifyPlan, SessionSyncMode, DeletePropagationPreview, WbVariant } from "@/lib/types";
import { CanonicalAuditDialog } from "@/components/canonical-audit-dialog";
import { SessionCwdRepairDialog } from "@/components/session-cwd-repair-dialog";
import { SessionSearchDialog } from "@/components/session-search-dialog";
import { accountVariant, variantLabel } from "@/lib/variant";
import { useAccountsStore } from "@/stores/accounts";

const PAGE_SIZE = 8;
/**
 * 「轻量列表回填」的并发数。
 *
 * 注意：这里的 N 是**同时拉几个组**，不是同时扫几个文件。每个组详情会把该组
 * 所有成员的正文各扫一遍（5 个成员 = 5 次扫描），所以实际并发扫描数约等于
 * N × 组内成员数。机器一般/会话很大时把它调成 1，CPU 会明显降下来。
 */
const ENRICH_CONCURRENCY = 2;
/** 每组之间留一点空隙，避免连续大文件扫描把 CPU 一直顶满。 */
const ENRICH_GAP_MS = 60;
/** 列表不超过该数量时隐藏底部分页条：一页装得下，去掉更清爽。 */
const PAGINATION_HIDE_MAX = 4;
const CLIENTS: { id: SessionGroupClient; title: string; description: string }[] = [
  { id: "workbuddy", title: "WorkBuddy", description: "含国内版与国际版会话" },
  { id: "vscodeExt", title: "CodeBuddy 插件", description: "VS Code 扩展会话" },
  { id: "codebuddyIde", title: "CodeBuddy IDE", description: "国内版 / 国际版独立分组" },
];

export default function SessionsPage() {
  const { accounts, fetchAll } = useAccountsStore();
  const [client, setClient] = useState<SessionGroupClient>("workbuddy");
  const [variantScope, setVariantScope] = useState<WbVariant>("cn");
  const [groups, setGroups] = useState<SessionGroupSummary[]>([]);
  const [groupsRevision, setGroupsRevision] = useState(0);
  const [lightweight, setLightweight] = useState(false);
  const [enriching, setEnriching] = useState(false);
  const [storeStatus, setStoreStatus] = useState<"missing" | "ready" | "unavailable">("missing");
  const [storeError, setStoreError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [selectedGroupId, setSelectedGroupId] = useState<string | null>(null);
  const [detail, setDetail] = useState<SessionGroupDetail | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailPending, setDetailPending] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [statusFilter, setStatusFilter] = useState("all");
  const [sortOrder, setSortOrder] = useState("recent");
  const [page, setPage] = useState(1);
  const [sourceMemberId, setSourceMemberId] = useState("");
  const [addTargetId, setAddTargetId] = useState("");
  const [deletePropagation, setDeletePropagation] = useState<DeletePropagationPreview | null>(null);
  const [deletePropagationBusy, setDeletePropagationBusy] = useState(false);
  const [unifyPlan, setUnifyPlan] = useState<SessionGroupUnifyPlan | null>(null);
  const [unifyLoading, setUnifyLoading] = useState<string | null>(null);
  const [currentAccounts, setCurrentAccounts] = useState<SessionGroupCurrentAccount[]>([]);
  const [actionBusy, setActionBusy] = useState(false);
  const [detailOpen, setDetailOpen] = useState(false);
  const [addOpen, setAddOpen] = useState(false);
  /** 列表卡片「… → 删除关联」的待确认目标；非空时展示确认框。 */
  const [deleteTarget, setDeleteTarget] = useState<SessionGroupSummary | null>(null);
  const [contentWidth, setContentWidth] = useState(0);
  /**
   * 是否已由用户主动加载过列表。
   *
   * 关联会话的列表需要扫全部会话组；本地会话多时（上万条）一进页面就自动扫，
   * 会让人以为界面卡死。因此进入页面先不请求，由用户点「加载」再跑。
   * 切换客户端/档位后沿用同一次授权（不需要再点一次）。
   */
  const [listRequested, setListRequested] = useState(false);
  /** 批量同步进度；null 表示没在跑。 */
  const [bulkSync, setBulkSync] = useState<{ done: number; total: number } | null>(null);
  /** 一键同步的逐组结果：结束后弹面板，关掉即清空。 */
  const [bulkReport, setBulkReport] = useState<BulkSyncReport | null>(null);
  const bulkCancelRef = useRef(false);
  /** 插件侧「VS Code 运行中」的确认框：确认后执行 `run`（带 restart），取消则丢弃。 */
  const [restartPrompt, setRestartPrompt] = useState<{ actionLabel: string; run: () => Promise<void> } | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const openerRef = useRef<HTMLElement | null>(null);
  const detailMode = "modal";
  useEffect(() => {
    const root = rootRef.current;
    if (!root) return;
    const observer = new ResizeObserver(([entry]) => setContentWidth(entry.contentRect.width));
    observer.observe(root);
    return () => observer.disconnect();
  }, []);
  function closeDetail() {
    setDetailOpen(false);
    requestAnimationFrame(() => openerRef.current?.focus({ preventScroll: true }));
  }
  // 弹窗关闭动画结束后释放详情正文与预览数据：详情对象包含每个成员的正文预览，
  // 长时间保留会让“关掉弹窗后内存不回收”的体感非常明显。重新打开会走加载流程。
  useEffect(() => {
    if (detailOpen) return;
    const timer = window.setTimeout(() => {
      setDetail(null);
      setDetailError(null);
    }, 300);
    return () => window.clearTimeout(timer);
  }, [detailOpen]);
  function openDetail(id: string) {
    openerRef.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    setDetail(null);
    setDetailError(null);
    setDetailLoading(true);
    setDetailPending(false);
    setSelectedGroupId(id);
    setAddOpen(false);
    setDetailOpen(true);
  }
  /**
   * 预检：本次写入目标是否包含当前登录账号（只有涉及才需要「关闭并重开」确认框）。
   * 探测失败按「不需要」处理：后端在各写入口仍有实时判定兜底，不会误关编辑器。
   */
  async function needsEditorRestart(targetAccountIds: string[]): Promise<boolean> {
    if (client !== "vscodeExt") return false;
    try {
      return (await api.vscodeRestartPrecheck(targetAccountIds)).required === true;
    } catch {
      return false;
    }
  }
  const scope = client === "codebuddyIde" ? variantScope : undefined;
  const listRequestId = useRef(0);
  /** 回填结果缓存：同组「最后活动时间 + 成员数」不变时不重复拉详情（防翻页/切档位重复扫）。 */
  const summaryCacheRef = useRef(new Map<string, Pick<SessionGroupSummary, "title" | "projectLabel" | "latestActivityAt" | "summaryStatus" | "summaryText" | "safeSourceMemberId" | "hasSafeSource">>());
  const detailRequestId = useRef(0);
  const previewRequestId = useRef(0);
  const contextRef = useRef({ client, scope, selectedGroupId, sourceMemberId });
  contextRef.current = { client, scope, selectedGroupId, sourceMemberId };
  const listContextKey = `${client}:${scope ?? "all"}`;
  const detailContextKey = `${listContextKey}:${selectedGroupId ?? "none"}`;

  useEffect(() => {
    if (!selectedGroupId) { setCurrentAccounts([]); return; }
    let live = true;
    setCurrentAccounts([]);
    const reads = client === "workbuddy"
      ? [api.getStatus("cn").then((status) => ({ variant: "cn" as const, uid: status.current?.uid, running: status.running })),
        api.getStatus("ai").then((status) => ({ variant: "ai" as const, uid: status.current?.uid, running: status.running }))]
      : client === "codebuddyIde"
        ? [api.getCodebuddyCnIdeStatus().then((status) => ({ variant: "cn" as const, accountId: status.activeAccountId })),
          api.getCodebuddyIdeStatus().then((status) => ({ variant: "ai" as const, accountId: status.activeAccountId }))]
        : [api.getVscodeExtStatus().then((status) => ({ accountId: status.activeAccountId, running: status.running }))];
    void Promise.allSettled(reads).then((results) => {
      if (live) setCurrentAccounts(results.flatMap((result) => result.status === "fulfilled" ? [result.value] : []));
    });
    return () => { live = false; };
    // 依赖只取「客户端 / 选中组 / 弹窗开关」：detail 内容变化不需要重新探测本机登录态。
  }, [client, selectedGroupId, detailOpen]);

  useEffect(() => {
    if (accounts.length === 0) void fetchAll();
  }, [accounts.length, fetchAll]);

  /**
   * 应用列表结果。整表刷新时后端返回的是**轻量行**（摘要状态为 unknown/pending），
   * 若直接覆盖，回填 effect 会把当前页每一组都重新 `getSessionGroup` 一遍
   * （每次都要读成员与正文预览）——这就是“刷新一下仿佛重扫所有会话”。
   * 这里按「最后活动时间 + 成员数」判断该组确实没变时，沿用已有的摘要结果。
   */
  const applyListResult = useCallback((result: SessionGroupList) => {
    setGroups((previous) => {
      if (previous.length === 0) return result.groups;
      const known = new Map(previous.map((item) => [item.groupId, item]));
      return result.groups.map((item) => {
        const old = known.get(item.groupId);
        const lightweightRow = item.summaryStatus === "unknown" || item.summaryStatus === "pending";
        const unchanged = old
          && old.latestActivityAt === item.latestActivityAt
          && old.memberCount === item.memberCount
          && old.activeMemberCount === item.activeMemberCount;
        if (lightweightRow && unchanged && old.summaryStatus !== "unknown" && old.summaryStatus !== "pending") {
          return {
            ...item,
            summaryStatus: old.summaryStatus,
            summaryText: old.summaryText,
            safeSourceMemberId: old.safeSourceMemberId,
            hasSafeSource: old.hasSafeSource,
          };
        }
        return item;
      });
    });
    setLightweight(Boolean(result.lightweight));
    setGroupsRevision((value) => value + 1);
    setStoreStatus(result.storeStatus);
    setStoreError(result.storeError ?? null);
  }, []);

  /**
   * 就地更新列表里的一行。写操作（同步 / 统一 / 新增 / 取消关联）后只有这一组会变，
   * 以前一律 `reloadGroups()` 整表重扫，会把 `groupsRevision` +1 并触发「轻量列表回填」
   * 对整页 pending 组逐个重拉详情 —— 一个操作就能引发几十次请求，越用越卡。
   */
  const patchGroupRow = useCallback((next: SessionGroupDetail) => {
    setGroups((current) => current.map((item) => item.groupId === next.groupId ? {
      ...item,
      title: next.title,
      projectLabel: next.projectLabel,
      latestActivityAt: next.latestActivityAt,
      memberCount: next.members.length,
      activeMemberCount: next.members.filter((member) => member.linkState === "active").length,
      accountNames: next.members.map((member) => member.accountName),
      summaryStatus: next.summaryStatus,
      summaryText: next.summaryText,
      safeSourceMemberId: next.safeSourceMemberId,
      hasSafeSource: next.hasSafeSource,
    } : item));
  }, []);

  /** 组已不存在（取消关联到空组 / 删除关联）：从列表移除这一行，不重扫整表。 */
  const dropGroupRow = useCallback((groupId: string) => {
    setGroups((current) => current.filter((item) => item.groupId !== groupId));
  }, []);

  const reloadGroups = useCallback(async () => {
    const key = `${client}:${scope ?? "all"}`;
    const requestId = ++listRequestId.current;
    setLoading(true);
    setLoadError(null);
    setStoreError(null);
    try {
      const result = await api.listSessionGroups(client, scope);
      if (`${contextRef.current.client}:${contextRef.current.scope ?? "all"}` !== key || listRequestId.current !== requestId) return;
      applyListResult(result);
    } catch (error) {
      if (`${contextRef.current.client}:${contextRef.current.scope ?? "all"}` !== key || listRequestId.current !== requestId) return;
      setGroups([]);
      setLoadError(api.asError(error));
    } finally {
      if (`${contextRef.current.client}:${contextRef.current.scope ?? "all"}` === key && listRequestId.current === requestId) setLoading(false);
    }
  }, [client, scope, applyListResult]);

  useEffect(() => {
    // 未获得用户授权前不扫列表：直接置为空闲态，等用户点「加载」。
    if (!listRequested) {
      setLoading(false);
      return;
    }
    let live = true;
    const requestId = ++listRequestId.current;
    const key = listContextKey;
    setLoading(true);
    setLoadError(null);
    setDetail(null);
    setSelectedGroupId(null);
    previewRequestId.current += 1;
    setUnifyPlan(null);
    setUnifyLoading(null);
    api.listSessionGroups(client, scope).then((result) => {
      if (!live || listRequestId.current !== requestId || `${contextRef.current.client}:${contextRef.current.scope ?? "all"}` !== key) return;
      applyListResult(result);
    }).catch((error) => {
      if (!live || listRequestId.current !== requestId || `${contextRef.current.client}:${contextRef.current.scope ?? "all"}` !== key) return;
      setGroups([]);
      setLoadError(api.asError(error));
    }).finally(() => {
      if (live && listRequestId.current === requestId && `${contextRef.current.client}:${contextRef.current.scope ?? "all"}` === key) setLoading(false);
    });
    return () => { live = false; };
  }, [client, scope, listContextKey, applyListResult, listRequested]);

  useEffect(() => {
    // 只有弹窗打开且已选中会话组才需要详情：关闭时同样进入这里，作废在途请求并停掉加载态，
    // 但保留已渲染内容给退场动画（重开时加载流程会清空）。
    if (!detailOpen || !selectedGroupId) {
      detailRequestId.current += 1;
      previewRequestId.current += 1;
      setDetailLoading(false);
      setUnifyPlan(null);
      setUnifyLoading(null);
      if (!selectedGroupId) {
        setDetail(null);
        setDetailError(null);
        setSourceMemberId("");
        setAddTargetId("");
      }
      return;
    }
    let live = true;
    const requestId = ++detailRequestId.current;
    const key = detailContextKey;
    setDetail(null);
    setDetailError(null);
    setDetailLoading(true);
    setDetailPending(false);
    previewRequestId.current += 1;
    setUnifyPlan(null);
    setUnifyLoading(null);
    const stale = () => !live
      || detailRequestId.current !== requestId
      || `${contextRef.current.client}:${contextRef.current.scope ?? "all"}:${contextRef.current.selectedGroupId ?? "none"}` !== key;
    // 先出成员/体积，正文与矩阵随后后台校验；避免数百 MB 的组把弹窗卡成白屏。
    api.getSessionGroup(client, selectedGroupId, scope, true).then((result) => {
      if (stale()) return;
      setDetail(result);
      setSourceMemberId(result.safeSourceMemberId ?? "");
      setAddTargetId(result.addTargets[0]?.id ?? "");
      setDetailLoading(false);
      setDetailPending(true);
    }).catch((error) => {
      if (stale()) return;
      setDetailError(api.asError(error));
    }).finally(() => {
      if (!stale()) setDetailLoading(false);
    });
    return () => { live = false; };
  }, [client, scope, selectedGroupId, detailContextKey, detailOpen]);

  /**
   * 按需校验当前组：只在用户点「开始校验内容」时扫描正文。
   *
   * 不再自动后台跑：最大组要 15 分钟，关掉弹窗后继续占 CPU 没有意义。
   */
  async function verifySelectedGroup() {
    const groupId = selectedGroupId;
    if (!groupId) return;
    const key = `${client}:${scope ?? "all"}:${groupId}`;
    const requestId = ++detailRequestId.current;
    setDetailLoading(true);
    setDetailError(null);
    try {
      const full = await api.getSessionGroup(client, groupId, scope, false);
      if (detailRequestId.current !== requestId
        || `${contextRef.current.client}:${contextRef.current.scope ?? "all"}:${contextRef.current.selectedGroupId ?? "none"}` !== key) return;
      setDetail(full);
      // 快速路径的内容尚未校验，safeSource 往往为空；完整结果回来后补默认来源，
      // 但用户已经手动选过的不覆盖。
      setSourceMemberId((previous) => previous || full.safeSourceMemberId || "");
      setAddTargetId((previous) => previous || full.addTargets[0]?.id || "");
      setDetailPending(false);
    } catch (error) {
      if (detailRequestId.current === requestId) setDetailError(api.asError(error));
    } finally {
      if (detailRequestId.current === requestId) setDetailLoading(false);
    }
  }

  const filteredGroups = useMemo(() => {
    const result = groups.filter((group) => {
      return statusFilter === "all" || group.summaryStatus === statusFilter;
    });
    result.sort((left, right) => sortOrder === "oldest" ? left.latestActivityAt - right.latestActivityAt : left.latestActivityAt === right.latestActivityAt ? left.title.localeCompare(right.title) : right.latestActivityAt - left.latestActivityAt);
    return result;
  }, [groups, statusFilter, sortOrder]);
  const pageCount = Math.max(1, Math.ceil(filteredGroups.length / PAGE_SIZE));
  const currentPage = Math.min(page, pageCount);
  const visibleGroups = filteredGroups.slice((currentPage - 1) * PAGE_SIZE, currentPage * PAGE_SIZE);
  const visibleGroupKey = visibleGroups.map((group) => group.groupId).join("|");

  useEffect(() => { setPage(1); }, [statusFilter, sortOrder, client, scope]);

  /**
   * 轻量列表只回填当前页可见组。
   *
   * 三个防卡要点（2026-11-23 优化）：
   * 1. **摘要缓存**：键为「档位:范围:组:最后活动时间:成员数」，三者不变就不重复拉详情——
   *    翻页来回、切换档位再切回、手动刷新后都不会再扫一遍；
   * 2. **批量提交**：结果先在 Map 里攒 4 条再 `setGroups` 一次，避免逐条 setState 触发
   *    连续重渲染（列表越大越明显）；
   * 3. **只扫当前页**：`visibleGroupKey` 变化才重启，且 2 个 worker 兜住并发上限。
   */
  useEffect(() => {
    // 同步/删除等写操作进行中时暂停回填：正在批量改数据时再并发读详情，
    // 既抢 IO 又让「同步进度」看起来卡住。写操作结束后 actionBusy 变 false 会重启回填。
    if (actionBusy) return;
    const visibleIds = new Set(visibleGroups.map((group) => group.groupId));
    const pending = groups.filter((group) => (group.summaryStatus === "unknown" || group.summaryStatus === "pending") && visibleIds.has(group.groupId));
    if (!lightweight || pending.length === 0) return;

    const cache = summaryCacheRef.current;
    const keyOf = (group: SessionGroupSummary) =>
      `${client}:${scope ?? "all"}:${group.groupId}:${group.latestActivityAt}:${group.memberCount}`;

    type SummaryPatch = Pick<SessionGroupSummary, "title" | "projectLabel" | "latestActivityAt"
      | "summaryStatus" | "summaryText" | "safeSourceMemberId" | "hasSafeSource">;

    // ① 先消化缓存命中项
    const cached = new Map<string, SummaryPatch>();
    const missed: SessionGroupSummary[] = [];
    for (const group of pending) {
      const hit = cache.get(keyOf(group));
      if (hit) cached.set(group.groupId, hit);
      else missed.push(group);
    }
    if (cached.size > 0) {
      setGroups((current) => current.map((item) => cached.has(item.groupId)
        ? { ...item, ...cached.get(item.groupId)! }
        : item));
    }
    if (missed.length === 0) return;

    let cancelled = false;
    let cursor = 0;
    const batch = new Map<string, SummaryPatch>();
    const flush = () => {
      if (batch.size === 0) return;
      const patch = new Map(batch);
      batch.clear();
      setGroups((current) => current.map((item) => patch.has(item.groupId)
        ? { ...item, ...patch.get(item.groupId)! }
        : item));
    };
    setEnriching(true);
    const worker = async () => {
      while (!cancelled) {
        const group = missed[cursor++];
        if (!group) return;
        try {
          const next = await api.getSessionGroup(client, group.groupId, scope);
          if (cancelled) return;
          const summary: SummaryPatch = {
            title: next.title,
            projectLabel: next.projectLabel,
            latestActivityAt: next.latestActivityAt,
            summaryStatus: next.summaryStatus,
            summaryText: next.summaryText,
            safeSourceMemberId: next.safeSourceMemberId,
            hasSafeSource: next.hasSafeSource,
          };
          if (cache.size > 200) cache.clear();
          cache.set(keyOf(group), summary);
          batch.set(group.groupId, summary);
          if (batch.size >= 4) flush();
        } catch {
          // 单组确认失败保留“无法确认”，不影响其它组。
        }
        if (!cancelled && ENRICH_GAP_MS > 0) {
          await new Promise((resolve) => setTimeout(resolve, ENRICH_GAP_MS));
        }
      }
    };
    void Promise.all(
      Array.from({ length: ENRICH_CONCURRENCY }, () => worker()),
    ).finally(() => {
      if (cancelled) return;
      flush();
      setEnriching(false);
    });
    return () => {
      cancelled = true;
      flush();
      setEnriching(false);
    };
    // 只看当前页；groups 更新由 revision/visibleGroupKey 触发，避免每次回填重启任务。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [client, scope, groupsRevision, lightweight, visibleGroupKey, actionBusy]);

  function changeClient(value: string) {
    const next = value as SessionGroupClient;
    setClient(next);
    setDetailOpen(false);
    setSelectedGroupId(null);
    setDetail(null);
    previewRequestId.current += 1;
    setUnifyPlan(null);
    setUnifyLoading(null);
  }

  async function prepareUnify(source: SessionGroupMemberDetail) {
    if (!detail || !source.canBeSource || actionBusy || unifyLoading) return;
    const requestId = ++previewRequestId.current;
    const key = detailContextKey;
    const groupId = detail.groupId;
    const targets = detail.members.filter((member) => member.linkState === "active" && member.memberId !== source.memberId);
    setUnifyPlan(null);
    setUnifyLoading(source.memberId);
    const results = await Promise.allSettled(targets.map((target) => api.previewSessionGroupPair({
      client, groupId, sourceMemberId: source.memberId, targetMemberId: target.memberId, variantScope: scope,
    })));
    if (previewRequestId.current !== requestId || `${contextRef.current.client}:${contextRef.current.scope ?? "all"}:${contextRef.current.selectedGroupId ?? "none"}` !== key) return;
    setUnifyLoading(null);
    setUnifyPlan({
      client, groupId, sourceMemberId: source.memberId, sourceName: source.accountName,
      targets: targets.map((target, index) => {
        const result = results[index];
        return { memberId: target.memberId, accountName: target.accountName,
          preview: result.status === "fulfilled" ? result.value : null,
          error: result.status === "rejected" ? api.asError(result.reason) : null };
      }),
    });
  }

  /**
   * 单对校验并同步：大组不必等整组矩阵。
   *
   * 预览接口本身会重新读取来源/目标正文并签发一次性 token；这里只做这一对，
   * 失败或内容变化都由后端拒绝，不会用快速详情的占位状态做写判断。
   */
  async function syncSelectedPair(sourceMemberId: string, targetMemberId: string) {
    if (!detail || actionBusy || sourceMemberId === targetMemberId) return;
    setActionBusy(true);
    try {
      const preview = await api.previewSessionGroupPair({
        client, groupId: detail.groupId, sourceMemberId, targetMemberId, variantScope: scope,
      });
      if (preview.verdict === "identical") {
        toast.info("这两个副本内容一致，无需同步");
        return;
      }
      const mode = ["fastForward", "overwrite", "unifyOverwrite"].find(
        (candidate) => preview.availableModes.includes(candidate as SessionSyncMode),
      ) as SessionSyncMode | undefined;
      if (!mode || !preview.previewToken) {
        throw new Error(preview.reason || "当前内容不支持单对同步");
      }
      const targetAccountId = detail.members.find((member) => member.memberId === targetMemberId)?.accountId;
      const restart = client === "vscodeExt"
        && Boolean(targetAccountId)
        && await needsEditorRestart([targetAccountId!]);
      const report = await api.syncSessionGroupPair({
        client, groupId: detail.groupId, sourceMemberId, targetMemberId,
        previewToken: preview.previewToken, mode, variantScope: scope,
        ...(restart ? { restart: true } : {}),
      });
      notifyResult(report);
      // 单对同步后只刷新快速详情，不再触发整组 15 分钟扫描。
      await reloadSelectedGroup({ fast: true });
    } catch (error) {
      toast.error("单对同步失败", { description: api.asError(error) });
    } finally {
      setActionBusy(false);
    }
  }

  async function previewDeletePropagation() {
    if (!detail || actionBusy || deletePropagationBusy) return;
    setDeletePropagationBusy(true);
    try {
      const plan = await api.previewDeletePropagation(detail.groupId, scope);
      setDeletePropagation(plan);
    } catch (error) {
      toast.error("无法预览传播删除", { description: api.asError(error) });
    } finally {
      setDeletePropagationBusy(false);
    }
  }

  async function confirmDeletePropagation() {
    const plan = deletePropagation;
    if (!plan || !detail || plan.groupId !== detail.groupId || actionBusy) return;
    setDeletePropagationBusy(true);
    try {
      const report = await api.executeDeletePropagation(plan.groupId, plan.token, scope);
      setDeletePropagation(null);
      toast.success(`已传播删除 ${report.deleted.length} 个副本`, { description: `备份清单：${report.backupDir}` });
      await reloadSelectedGroup({ fast: true });
    } catch (error) {
      toast.error("传播删除失败", { description: api.asError(error) });
    } finally {
      setDeletePropagationBusy(false);
    }
  }

  async function confirmUnify() {
    const plan = unifyPlan;
    if (!plan || !detail || plan.client !== client || plan.groupId !== detail.groupId || actionBusy) return;
    const actions = plan.targets.flatMap((target) => {
      const preview = target.preview;
      if (!preview || preview.verdict === "identical") return [];
      const mode: SessionSyncMode | undefined = ["fastForward", "overwrite", "unifyOverwrite"].find(
        (candidate) => preview.availableModes.includes(candidate as SessionSyncMode),
      ) as SessionSyncMode | undefined;
      return mode && preview.previewToken && preview.client === client && preview.groupId === plan.groupId
        && preview.sourceMemberId === plan.sourceMemberId && preview.targetMemberId === target.memberId
        ? [{ target, preview, mode }] : [];
    });
    if (plan.targets.some((target) => target.error || !target.preview
      || target.preview.client !== client || target.preview.groupId !== plan.groupId
      || target.preview.sourceMemberId !== plan.sourceMemberId || target.preview.targetMemberId !== target.memberId
      || (target.preview.verdict !== "identical" && !actions.some((action) => action.target.memberId === target.memberId)))) return;
    setUnifyPlan(null);
    setActionBusy(true);
    try {
      if ((client === "workbuddy" || client === "vscodeExt") && actions.length > 0) {
        // 插件侧：只有写入目标含当前登录账号才需要关闭/重开（统一确认框已提前告知）。
        const targetAccountIds = actions
          .map(({ target }) => detail?.members.find((member) => member.memberId === target.memberId)?.accountId)
          .filter((id): id is string => Boolean(id));
        const restart = client === "vscodeExt" && (await needsEditorRestart(targetAccountIds));
        const report = await api.syncSessionGroupUnify({
          client, groupId: plan.groupId, sourceMemberId: plan.sourceMemberId,
          targets: actions.map(({ target, preview, mode }) => ({ targetMemberId: target.memberId, previewToken: preview.previewToken!, mode })),
          ...(restart ? { restart: true } : {}),
        });
        notifyResult(report);
      } else {
        const combined: { synced: unknown[]; skipped: unknown[]; errors: { error: string }[]; needsRecovery: boolean } = { synced: [], skipped: [], errors: [], needsRecovery: false };
        for (const { target, preview, mode } of actions) {
          try {
            const report = await api.syncSessionGroupPair({
              client, groupId: plan.groupId, sourceMemberId: plan.sourceMemberId, targetMemberId: target.memberId,
              previewToken: preview.previewToken!, mode, variantScope: scope,
            });
            combined.synced.push(...report.synced);
            combined.skipped.push(...report.skipped);
            combined.errors.push(...report.errors);
            combined.needsRecovery ||= Boolean(report.needsRecovery);
            if (report.needsRecovery) break;
          } catch (error) {
            combined.errors.push({ error: `${target.accountName}：${api.asError(error)}` });
            break;
          }
        }
        notifyResult(combined);
      }
      await reloadSelectedGroup();
    } catch (error) {
      toast.error("统一会话内容失败", { description: api.asError(error) });
    } finally {
      setActionBusy(false);
    }
  }

  /**
   * 一键同步全部会话组。
   *
   * 串行执行、可中途取消：每组都走现有的「安全批量同步」，分叉组由后端自行跳过。
   * 超大会话后端会返回「文件过大」类错误，这里单独归类，不混进普通失败。
   */
  async function syncAllGroups() {
    if (bulkSync || actionBusy) return;
    // 只挑「确实落后且能安全快进」的组：latest/single 无需同步，diverge 需要人工选保留项，
    // missing/unknown/pending 无法确认，都交给后端跳过而不是在这里猜。
    const targets = groups.filter(
      (group) => group.hasSafeSource && group.summaryStatus === "behind",
    );
    if (targets.length === 0) {
      toast.info("没有需要同步的会话组");
      return;
    }
    bulkCancelRef.current = false;
    setBulkSync({ done: 0, total: targets.length });
    let synced = 0;
    let skipped = 0;
    let errors = 0;
    let oversized = 0;
    let cancelled = false;
    // 逐组留痕：toast 只能报总数，「哪几组被跳过、为什么」必须能查。
    const items: BulkSyncResultItem[] = [];
    for (const [index, group] of targets.entries()) {
      if (bulkCancelRef.current) {
        cancelled = true;
        break;
      }
      const label = group.title || group.groupId;
      try {
        const report = await api.syncSessionGroupSafeBatch(client, group.groupId, scope, false);
        synced += report.synced.length;
        skipped += report.skipped.length;
        errors += report.errors.length;
        if (report.synced.length > 0) {
          items.push({
            groupId: group.groupId,
            title: label,
            status: "synced",
            message: `同步 ${report.synced.length} 条`,
          });
        }
        // 跳过原因逐条保留：预览过期、源已变更、无法确认这类信息是用户唯一线索。
        const skipReasons = report.skipped.map((item) => item.message).filter(Boolean);
        if (skipReasons.length > 0) {
          items.push({
            groupId: `${group.groupId}-skipped`,
            title: label,
            status: "skipped",
            message: skipReasons.join("；"),
          });
        }
        const failReasons = report.errors.map((item) => item.error).filter(Boolean);
        if (failReasons.length > 0) {
          items.push({
            groupId: `${group.groupId}-failed`,
            title: label,
            status: "failed",
            message: failReasons.join("；"),
          });
        }
      } catch (error) {
        const message = api.asError(error);
        const tooLarge = message.includes("过大") || message.includes("超过校验上限");
        if (tooLarge) oversized += 1;
        else errors += 1;
        items.push({
          groupId: group.groupId,
          title: label,
          status: tooLarge ? "oversized" : "failed",
          message,
        });
      }
      setBulkSync({ done: index + 1, total: targets.length });
    }
    setBulkSync(null);
    await reloadGroups();
    setBulkReport({
      items,
      synced,
      skipped,
      errors,
      oversized,
      cancelled,
      total: targets.length,
    });
    const summary = `同步 ${synced} 条，跳过 ${skipped} 条`;
    const extra = [
      oversized > 0 ? `${oversized} 组超大未同步` : "",
      errors > 0 ? `${errors} 组失败` : "",
      cancelled ? "已取消" : "",
    ].filter(Boolean).join("，");
    if (errors > 0) toast.warning(summary, { description: extra || undefined });
    else toast.success(summary, { description: extra || undefined });
  }

  async function syncSafeBatch() {
    if (!detail?.safeSourceMemberId || actionBusy) return;
    // 插件侧：写入目标含当前登录账号时才会被运行中的 VS Code 覆盖，先确认「关闭并重开」再执行。
    const targetAccountIds = (detail.members ?? [])
      .filter((member) => member.linkState === "active" && member.versionStatus === "behind")
      .map((member) => member.accountId)
      .filter((id): id is string => Boolean(id));
    if (await needsEditorRestart(targetAccountIds)) {
      setRestartPrompt({ actionLabel: "关闭并同步", run: () => runSafeBatch(true) });
      return;
    }
    await runSafeBatch(false);
  }

  async function runSafeBatch(restart: boolean) {
    if (!detail?.safeSourceMemberId || actionBusy) return;
    setActionBusy(true);
    try {
      const report = await api.syncSessionGroupSafeBatch(client, detail.groupId, scope, restart);
      notifyResult(report);
      await reloadSelectedGroup();
    } catch (error) {
      toast.error("批量同步失败", { description: api.asError(error) });
    } finally {
      setActionBusy(false);
    }
  }

  async function addMember() {
    if (!detail || !sourceMemberId || !addTargetId || actionBusy) return;
    if (await needsEditorRestart([addTargetId])) {
      setRestartPrompt({ actionLabel: "关闭并复制", run: () => runAddMember(true) });
      return;
    }
    await runAddMember(false);
  }

  async function runAddMember(restart: boolean) {
    if (!detail || !sourceMemberId || !addTargetId || actionBusy) return;
    setActionBusy(true);
    try {
      const report = await api.addSessionGroupMember({
        client,
        groupId: detail.groupId,
        sourceMemberId,
        targetAccountId: addTargetId,
        variantScope: scope,
        restart,
      });
      if (report.status === "linked") toast.success("已复制并添加到关联组", report.restartedEditor ? { description: "已重新打开 VS Code" } : undefined);
      else if (report.status === "alreadyLinked") toast.info("该账号已在关联组中");
      else if (report.status === "copiedUnlinked") toast.warning("会话已复制，但没有建立关联", { description: JSON.stringify(report.linkErrors ?? []) });
      else toast.error("添加关联账号失败");
      if (report.editorError) toast.warning("VS Code 未能自动重新打开", { description: report.editorError });
      await reloadSelectedGroup();
    } catch (error) {
      toast.error("添加关联账号失败", { description: api.asError(error) });
    } finally {
      setActionBusy(false);
    }
  }

  /** 确认框「关闭并继续」：执行动作，结束后关闭确认框（失败由动作内部 toast）。 */
  async function confirmRestart() {
    const prompt = restartPrompt;
    if (!prompt || actionBusy) return;
    try {
      await prompt.run();
    } finally {
      setRestartPrompt(null);
    }
  }

  /**
   * 把某个成员的会话归属迁移到当前登录账号（零拷贝）。
   *
   * 与复制不同：不产生副本、磁盘不增加；迁移后来源账号里不再显示这条会话。
   * 后端会拒绝同账号 / 已软删 / 属于关联组 / 已登记云端映射，并返回原因。
   */
  async function moveMemberToCurrentAccount(member: SessionGroupMemberDetail) {
    const current = currentAccounts.find((item) => item.variant === member.variant);
    if (!current?.uid) {
      toast.error("迁移失败", { description: "无法确认当前账号的登录态，请刷新后重试" });
      return;
    }
    setActionBusy(true);
    try {
      const outcome = await api.moveSessionOwner({
        variant: member.variant,
        sourceUid: member.uid,
        targetUid: current.uid,
        sessionId: member.sessionId,
      });
      toast.success(`已迁移「${outcome.title || member.accountName}」到本账号`, {
        description: "正文未复制，磁盘占用不变；该账号里已不再显示这条会话",
      });
      await reloadSelectedGroup();
    } catch (error) {
      toast.error("迁移失败", { description: api.asError(error) });
    } finally {
      setActionBusy(false);
    }
  }

  async function unlinkMember(member: SessionGroupMemberDetail) {
    if (actionBusy) {
      const error = new Error("请等待当前操作完成");
      toast.error("取消关联失败", { description: error.message });
      throw error;
    }
    if (!detail || detail.client !== client || detail.groupId !== selectedGroupId) {
      const error = new Error("会话组已变化，请刷新后重试");
      toast.error("取消关联失败", { description: error.message });
      throw error;
    }
    const groupId = detail.groupId;
    setActionBusy(true);
    try {
      const report = await api.unlinkSessionGroupMember({
        client,
        groupId,
        memberId: member.memberId,
        variantScope: scope,
      });
      if (report.status === "groupRemoved") {
        toast.success("已取消关联，该会话组已无成员，已删除");
        // 组已删除，再拉详情只会得到「不存在」。关掉弹窗并只刷新列表。
        closeDetail();
        setSelectedGroupId(null);
        setDetail(null);
        setDetailError(null);
        dropGroupRow(groupId);
      } else {
        toast.success(`已取消「${member.accountName}」的关联`);
        await reloadSelectedGroup();
      }
    } catch (error) {
      toast.error("取消关联失败", { description: api.asError(error) });
      throw error;
    } finally {
      setActionBusy(false);
    }
  }

  /** 删除整个会话组：组内所有成员一起解除关联，只解除管理关系，不删除会话内容。 */
  async function deleteGroup() {
    const group = deleteTarget;
    if (!group || actionBusy) return;
    setActionBusy(true);
    try {
      const report = await api.deleteSessionGroup({ client, groupId: group.groupId, variantScope: scope });
      toast.success(`已删除「${group.title}」的关联`, { description: `共解除 ${report.removed} 个账号的关联，账号内的会话内容不受影响` });
      setDeleteTarget(null);
      if (group.groupId === selectedGroupId) {
        closeDetail();
        setSelectedGroupId(null);
        setDetail(null);
        setDetailError(null);
      }
      dropGroupRow(group.groupId);
    } catch (error) {
      // 失败时保留确认框，方便直接重试。
      toast.error("删除关联失败", { description: api.asError(error) });
    } finally {
      setActionBusy(false);
    }
  }

  /**
   * 刷新当前打开的会话组。
   *
   * `refreshList` 默认 **false**：写操作（同步/新增/解除关联）后只需要更新这一组。
   * 早先这里无条件 `await reloadGroups()`，导致每次同步都要重扫整张列表；
   * 而列表重扫会把 `groupsRevision` +1 → 触发「轻量列表回填」effect 对当前页
   * **所有** pending 组逐个重新 `getSessionGroup`（每次都要读成员与正文预览），
   * 于是「同步一次 = 全量刷新 + N 次详情请求」，表现为重复刷新、越用越卡。
   * 现在的做法：拿回这一组的详情后，只就地替换 `groups` 中对应的那一行。
   * 需要整表刷新时由调用方显式传 `{ refreshList: true }`（顶部「刷新」按钮 / 新增关联）。
   */
  async function reloadSelectedGroup(options: { refreshList?: boolean; fast?: boolean } = {}) {
    const key = `${client}:${scope ?? "all"}:${selectedGroupId ?? "none"}`;
    // An operation may finish after the user selected another group/client.
    if (`${contextRef.current.client}:${contextRef.current.scope ?? "all"}:${contextRef.current.selectedGroupId ?? "none"}` !== key || !selectedGroupId) return;
    const requestId = ++detailRequestId.current;
    setDetailLoading(true);
    setDetailPending(false);
    setDetailError(null);
    previewRequestId.current += 1;
    setUnifyPlan(null);
    setUnifyLoading(null);
    if (options.refreshList) {
      await reloadGroups();
      if (`${contextRef.current.client}:${contextRef.current.scope ?? "all"}:${contextRef.current.selectedGroupId ?? "none"}` !== key) return;
      if (!selectedGroupId) return;
    }
    try {
      const next = await api.getSessionGroup(client, selectedGroupId, scope, options.fast === true);
      if (`${contextRef.current.client}:${contextRef.current.scope ?? "all"}:${contextRef.current.selectedGroupId ?? "none"}` !== key || detailRequestId.current !== requestId) return;
      setDetail(next);
      setDetailPending(options.fast === true);
      setSourceMemberId(next.safeSourceMemberId ?? sourceMemberId);
      setAddTargetId(next.addTargets[0]?.id ?? "");
      previewRequestId.current += 1;
      setUnifyPlan(null);
      setUnifyLoading(null);
      // 只替换这一行：同步后列表里需要变的也就是标题/时间/成员数/摘要状态，
      // 不必整表重扫（也不动 groupsRevision，避免触发回填 effect 重启）。
      patchGroupRow(next);
    } catch (error) {
      if (`${contextRef.current.client}:${contextRef.current.scope ?? "all"}:${contextRef.current.selectedGroupId ?? "none"}` === key && detailRequestId.current === requestId) setDetailError(api.asError(error));
    } finally {
      if (detailRequestId.current === requestId) setDetailLoading(false);
    }
  }

  const detailPanel = (
    <GroupDetailPanel
      client={client} detail={detail} sourceMemberId={sourceMemberId}
      currentAccounts={currentAccounts}
      setSourceMemberId={setSourceMemberId}
      addTargetId={addTargetId} setAddTargetId={setAddTargetId}
      unifyPlan={unifyPlan} unifyLoading={unifyLoading} setUnifyPlan={setUnifyPlan} busy={actionBusy || detailLoading || detailPending || !!detailError}
      error={detailError} loading={detailLoading} contentPending={detailPending} onVerify={() => void verifySelectedGroup()} onPairSync={syncSelectedPair} onPreviewDeletePropagation={() => void previewDeletePropagation()} onConfirmDeletePropagation={confirmDeletePropagation} deletePropagation={deletePropagation} deletePropagationBusy={deletePropagationBusy} onDismissDeletePropagation={() => setDeletePropagation(null)} onClose={closeDetail}
      onRetry={() => { setDetailError(null); void reloadSelectedGroup(); }}
      onPrepareUnify={prepareUnify} onConfirmUnify={confirmUnify} onBatchSync={syncSafeBatch} onAdd={addMember}
      onUnlinkMember={unlinkMember}
      onMoveToCurrentAccount={moveMemberToCurrentAccount}
      addOpen={addOpen} setAddOpen={setAddOpen} fullPage={false}
    />
  );
  const statusOptions = [
    ["all", "全部"], ["behind", "待同步"], ["diverge", "有分歧"], ["latest", "内容一致"], ["single", "单副本"], ["pending", "待确认"],
    ["missing", "内容缺失"], ["unknown", "无法确认"],
  ];
  const pages = Array.from({ length: pageCount }, (_, index) => index + 1)
    .filter((value) => value === 1 || value === pageCount || Math.abs(value - currentPage) <= 1);

  return (
    <div data-detail-mode={detailMode} className="mx-auto w-full max-w-[1180px] min-w-0 px-6 py-8 sm:px-8 sm:py-9">
      <div ref={rootRef} className="flex min-w-0 flex-col">
        <header className="mb-6">
          <div className="flex min-w-0 flex-wrap items-start justify-between gap-4">
            <div className="min-w-0">
              <h1 className="text-[28px] font-semibold tracking-tight">关联会话</h1>
              <p className="mt-2 max-w-2xl text-sm leading-6 text-muted-foreground">统一管理各账号下的会话副本，按需复制或同步。</p>
            </div>
            <div className="flex max-w-full flex-wrap items-center justify-end gap-2">
              <SessionSearchDialog variant={variantScope} />
              <CanonicalAuditDialog variant={variantScope} />
              <CwdRepairEntryButton
                variant={variantScope}
                onRepaired={() => void (selectedGroupId ? reloadSelectedGroup({ refreshList: true }) : reloadGroups())}
              />
              {bulkSync ? (
                <Button variant="outline" size="sm" className="shrink-0" onClick={() => { bulkCancelRef.current = true; }}><Loader2 className="animate-spin" />同步中 {bulkSync.done}/{bulkSync.total}</Button>
              ) : (
                <Button variant="outline" size="sm" className="shrink-0" onClick={() => void syncAllGroups()} disabled={loading || detailLoading || actionBusy || !listRequested}><RefreshCw />同步全部</Button>
              )}
              <Button variant="outline" size="sm" className="shrink-0" onClick={() => void (selectedGroupId ? reloadSelectedGroup({ refreshList: true }) : reloadGroups())} disabled={loading || detailLoading}><RefreshCw className={loading ? "animate-spin" : undefined} />刷新</Button>
              <AddLinkedSessionDialog client={client} disabled={loading} onDone={() => void (selectedGroupId ? reloadSelectedGroup({ refreshList: true }) : reloadGroups())} requestRestartConfirm={(actionLabel, run) => setRestartPrompt({ actionLabel, run })} />
            </div>
          </div>
          <Tabs value={client} onValueChange={changeClient} className="mt-4">
            <TabsList aria-label="会话客户端" className="grid h-auto w-full grid-cols-[repeat(auto-fit,minmax(160px,1fr))] gap-2 bg-transparent p-0">
              {CLIENTS.map((item) => <TabsTrigger key={item.id} value={item.id} className="relative h-auto min-w-0 justify-start gap-3 rounded-lg border border-border bg-background px-3 py-4 text-left hover:border-brand/50 data-[state=active]:border-brand data-[state=active]:bg-brand/5 data-[state=active]:shadow-sm">
                <ClientMark client={item.id} />
                <span className="min-w-0"><span className="block truncate text-sm font-semibold text-foreground">{item.title}</span><span className="mt-1 block truncate text-xs font-normal text-muted-foreground">{item.id === "workbuddy" ? "国内版 · 国际版" : item.id === "codebuddyIde" ? "国内版 / 国际版" : "VS Code"}</span></span>
                {client === item.id && <CheckCircle2 className="absolute right-2 top-2 size-3.5 text-brand" />}
              </TabsTrigger>)}
            </TabsList>
          </Tabs>
        </header>
        <section aria-labelledby="session-groups-title" className="min-w-0">
          <div className="mb-4 flex flex-wrap items-center gap-2">
            <h2 id="session-groups-title" className="text-base font-semibold tracking-tight">{CLIENTS.find((item) => item.id === client)?.title} 会话</h2>
            <Badge variant="secondary" className="h-6 min-w-6 rounded-full border-0 px-1.5 text-[11px] tabular-nums text-muted-foreground shadow-none" aria-label={`${groups.length} 个会话组`}>{groups.length}</Badge>
          </div>
          <div className="my-4 flex flex-wrap items-center justify-between gap-2">
            <div className="flex min-w-0 max-w-full flex-wrap items-center gap-2">
              {client === "codebuddyIde" && <Select value={variantScope} onValueChange={(value) => { setVariantScope(value as WbVariant); setSelectedGroupId(null); setDetailOpen(false); }}><SelectTrigger size="sm" className="w-32 bg-background text-xs" aria-label="选择 CodeBuddy IDE 档位"><SelectValue /></SelectTrigger><SelectContent><SelectItem value="cn">国内版</SelectItem><SelectItem value="ai">国际版</SelectItem></SelectContent></Select>}
              <Tabs value={statusFilter} onValueChange={setStatusFilter} className="min-w-0 max-w-full gap-0">
                <TabsList className="h-auto max-w-full flex-wrap justify-start gap-0.5" aria-label="按状态筛选">
                  {statusOptions.filter(([value]) => ["all", "behind", "diverge", "latest"].includes(value) || value === statusFilter || groups.some((group) => group.summaryStatus === value)).map(([value, label]) => <TabsTrigger key={value} value={value} className="h-8 gap-1.5 px-2.5 hover:bg-background/60">
                    {label}<span className={`rounded-full px-1.5 text-[11px] tabular-nums ${statusFilter === value ? "bg-muted" : "bg-background/70"}`}>{value === "all" ? groups.length : groups.filter((group) => group.summaryStatus === value).length}</span>
                  </TabsTrigger>)}
                </TabsList>
              </Tabs>
            </div>
            <Select value={sortOrder} onValueChange={setSortOrder}><SelectTrigger size="sm" className="w-auto min-w-28 gap-1.5 border-0 bg-transparent px-2 text-xs text-muted-foreground shadow-none hover:bg-accent hover:text-foreground" aria-label="排序方式"><SlidersHorizontal className="size-4" aria-hidden="true" /><SelectValue /></SelectTrigger><SelectContent><SelectItem value="recent">最近更新</SelectItem><SelectItem value="oldest">最早更新</SelectItem></SelectContent></Select>
          </div>
          {(storeStatus === "unavailable" || storeError) && <p role="status" className="mb-3 rounded-lg border border-amber-500/30 p-3 text-sm text-muted-foreground">{storeError ?? "关联组存储暂不可用，当前只展示可读取的数据。"}</p>}
          {loadError && <div role="alert" className="mb-3 rounded-lg border border-destructive/30 p-3 text-sm text-destructive">{loadError}<Button variant="outline" size="sm" className="ml-2" onClick={() => void reloadGroups()}>重试</Button></div>}
          {!listRequested ? <div className="flex min-h-56 flex-col items-center justify-center rounded-xl border border-dashed p-6 text-center"><Layers3 className="size-7 text-muted-foreground" /><h3 className="mt-3 text-sm font-medium">未加载关联会话</h3><p className="mt-2 max-w-md text-sm text-muted-foreground">会话较多时，扫描全部关联组会占用一段时间。为避免一进入页面就卡顿，这里改为按需加载；点击下方按钮开始。</p><Button className="mt-4" onClick={() => setListRequested(true)}><RefreshCw />加载关联会话</Button></div> : loading ? <GroupSkeleton /> : filteredGroups.length === 0 ? <div className="flex min-h-56 flex-col items-center justify-center rounded-xl border border-dashed p-6 text-center"><Layers3 className="size-7 text-muted-foreground" /><h3 className="mt-3 text-sm font-medium">{groups.length === 0 ? "还没有关联会话组" : "没有符合条件的会话"}</h3><p className="mt-2 text-sm text-muted-foreground">{groups.length === 0 ? "从账号切换时复制会话后，关联组会显示在这里。" : "试试其它筛选条件。"}</p></div> : <div className={`grid min-w-0 gap-3 ${contentWidth >= 600 ? "grid-cols-2" : "grid-cols-1"}`}>{visibleGroups.map((group) => <SessionGroupCard key={group.key} group={group} confirming={lightweight && enriching} selected={group.groupId === selectedGroupId} onSelect={() => openDetail(group.groupId)} onRequestDelete={() => setDeleteTarget(group)} />)}</div>}
          {!loading && filteredGroups.length > PAGINATION_HIDE_MAX && <div className="mt-6 flex flex-wrap items-center justify-between gap-3 text-xs text-muted-foreground"><span>显示 {(currentPage - 1) * PAGE_SIZE + 1}–{Math.min(currentPage * PAGE_SIZE, filteredGroups.length)}，共 {filteredGroups.length} 个会话</span><nav aria-label="会话分页" className="flex flex-wrap items-center gap-1.5"><Button variant="outline" size="icon" className="size-8" aria-label="上一页" disabled={currentPage <= 1} onClick={() => setPage(currentPage - 1)}><ChevronLeft /></Button>{pages.map((value, index) => <span key={value} className="flex items-center gap-1.5">{index > 0 && value - pages[index - 1] > 1 && <span>…</span>}<Button variant={value === currentPage ? "default" : "outline"} className={`size-8 p-0 ${value === currentPage ? "bg-brand text-brand-foreground hover:bg-brand/90" : ""}`} aria-label={`第 ${value} 页`} aria-current={value === currentPage ? "page" : undefined} onClick={() => setPage(value)}>{value}</Button></span>)}<Button variant="outline" size="icon" className="size-8" aria-label="下一页" disabled={currentPage >= pageCount} onClick={() => setPage(currentPage + 1)}><ChevronRight /></Button></nav></div>}
        </section>
      </div>
      <Dialog open={detailOpen} onOpenChange={(open) => { if (!open) closeDetail(); }}>
        <DialogContent showCloseButton={false} aria-describedby={undefined} onCloseAutoFocus={(event) => { event.preventDefault(); if (!detailOpen) openerRef.current?.focus({ preventScroll: true }); }} className="session-detail-modal flex flex-col gap-0 overflow-hidden p-0">
          <DialogTitle className="sr-only">会话详情</DialogTitle>
          <DialogAutoHeight>{detailPanel}</DialogAutoHeight>
        </DialogContent>
      </Dialog>
      {/* 插件侧写操作的运行中确认框：写入会被运行中的 VS Code 覆盖，需要先关闭并在结束后重开。 */}
      <AlertDialog open={!!restartPrompt} onOpenChange={(open) => { if (!open && !actionBusy) setRestartPrompt(null); }}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>同步前需要重启 VS Code</AlertDialogTitle>
            <AlertDialogDescription>
              检测到 VS Code 正在运行：运行中的写入会被编辑器覆盖。确认后将先关闭 VS Code（未保存内容由 VS Code 自身提示保护，最多等待 60 秒），完成后再自动重新打开。
            </AlertDialogDescription>
          </AlertDialogHeader>
          {actionBusy && <p role="status" className="flex items-center gap-2 text-sm text-muted-foreground"><Loader2 className="size-4 animate-spin" />正在关闭 VS Code 并处理，请勿关闭本窗口…</p>}
          <AlertDialogFooter>
            <AlertDialogCancel disabled={actionBusy}>取消</AlertDialogCancel>
            <DemoAction><Button disabled={actionBusy} onClick={() => void confirmRestart()}>{actionBusy ? "处理中…" : restartPrompt?.actionLabel ?? "关闭并继续"}</Button></DemoAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
      <AlertDialog open={!!deleteTarget} onOpenChange={(open) => { if (!open && !actionBusy) setDeleteTarget(null); }}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>删除「{deleteTarget?.title}」的关联？</AlertDialogTitle>
            <AlertDialogDescription>
              组内 {deleteTarget?.memberCount} 个账号会一起解除关联，不再参与同步；账号里的会话内容不会被删除。
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={actionBusy}>取消</AlertDialogCancel>
            <DemoAction><Button variant="destructive" disabled={actionBusy} onClick={() => void deleteGroup()}>{actionBusy ? "处理中…" : "确认删除关联"}</Button></DemoAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
      <BulkSyncResultDialog
        report={bulkReport}
        onOpenChange={(open) => {
          if (!open) setBulkReport(null);
        }}
        onSync={() => void reloadGroups()}
      />
    </div>
  );
}

function ClientMark({ client, variantScope }: { client: SessionGroupClient; variantScope?: WbVariant }) {
  if (client === "workbuddy") return variantScope === "ai" ? <WorkBuddyAiMark size={34} /> : <WorkBuddyMark size={34} />;
  if (client === "codebuddyIde") return <CodeBuddyCnIdeMark size={34} />;
  return <VscodeExtMark size={34} className="text-foreground" />;
}

/** 会话树区最小高度：加载态、空态与列表共用同一下沿，避免弹窗高度跳变。 */
const LINKED_TREE_MIN_H = "min-h-[min(10rem,30vh)]";

/**
 * 右上角「新增关联会话」弹窗（与切号弹窗同构）：来源账号 → 会话树勾选 → 目标账号，
 * 一次提交全部勾选。会话树复用 `SessionTreeList`（任务平铺 / 空间按文件夹分组 / 组头三态勾选）。
 *
 * 本次仅 WorkBuddy 客户端开放；其他客户端入口禁用（其复制 / 关联能力后续再补）。执行沿用
 * `copySessionsCross`：来源会话已属于某关联组则加入该组，未关联则新建关联组。
 */
function AddLinkedSessionDialog({ client, disabled, onDone, requestRestartConfirm }: {
  client: SessionGroupClient;
  disabled: boolean;
  onDone: () => void;
  /** 插件侧运行中：请求页面统一的「关闭并重开」确认框；用户确认后执行 `run`。 */
  requestRestartConfirm: (actionLabel: string, run: () => Promise<void>) => void;
}) {
  const accounts = useAccountsStore((state) => state.accounts);
  const accountsLoading = useAccountsStore((state) => state.loading);
  const accountsError = useAccountsStore((state) => state.error);
  const fetchAll = useAccountsStore((state) => state.fetchAll);
  const [open, setOpen] = useState(false);
  const [sourceAccountId, setSourceAccountId] = useState("");
  const [targetAccountId, setTargetAccountId] = useState("");
  const [sessions, setSessions] = useState<Session[]>([]);
  const [sessionsLoading, setSessionsLoading] = useState(false);
  const [sessionsError, setSessionsError] = useState("");
  /** 插件侧数据目录：`null` = 未找到（与「该账号无会话」区分）；`undefined` = 返回未携带该字段。 */
  const [dataRoot, setDataRoot] = useState<string | null | undefined>(undefined);
  /** 勾选 / 展开集合由调用方持有（会话树契约），执行时一次提交全部勾选。 */
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const [busy, setBusy] = useState(false);
  const requestId = useRef(0);
  /** 复制请求代号。关窗换代后，晚到的结果不得再关闭或改写当前这次弹窗。 */
  const copyRequestId = useRef(0);
  // 账号库就是本机 WorkBuddy 账号，国内版 / 国际版都可以作为来源或目标。
  const workbuddyAccounts = accounts;
  const sourceAccount = workbuddyAccounts.find((account) => account.id === sourceAccountId) ?? null;
  const targetAccount = workbuddyAccounts.find((account) => account.id === targetAccountId) ?? null;
  const targetOptions = workbuddyAccounts.filter((account) => account.id !== sourceAccountId);
  // 三个客户端都走各自的数据通道；IDE 仅要求先退出，不做自动重启。
  const supported = client === "workbuddy" || client === "vscodeExt" || client === "codebuddyIde";
  const unsupportedTitle = "当前客户端暂不支持新增关联会话";
  /** 弹窗文案用：来源账号的客户端称呼。 */
  const clientAccountLabel = client === "workbuddy" ? "WorkBuddy 账号" : client === "codebuddyIde" ? "CodeBuddy IDE 账号" : "CodeBuddy 插件账号";

  async function loadSessions(account: AccountMeta) {
    const id = ++requestId.current;
    setSessionsLoading(true);
    setSessionsError("");
    try {
      const result = await api.listAccountSessions(account.id, client);
      if (requestId.current !== id) return;
      // 插件会话没有工作目录概念（只有 workspaceHash）：补空 cwd，交给会话树平铺展示。
      setSessions(result.sessions.map((session) => ({ ...session, cwd: session.cwd ?? "" })));
      setDataRoot(result.dataRoot);
    } catch (error) {
      if (requestId.current !== id) return;
      setSessions([]);
      setSessionsError(api.asError(error));
    } finally {
      if (requestId.current === id) setSessionsLoading(false);
    }
  }
  // 换来源账号：作废在途请求，勾选 / 展开 / 目标账号全部重来，源会话按新账号重新加载。
  function changeSource(id: string) {
    setSourceAccountId(id);
    setTargetAccountId("");
    setSessions([]);
    setSessionsError("");
    setSelected(new Set());
    setExpanded(new Set());
    requestId.current += 1;
    setSessionsLoading(false);
    const account = workbuddyAccounts.find((item) => item.id === id);
    if (account) void loadSessions(account);
  }
  function blockDismissWhileBusy(event: { preventDefault: () => void }) {
    // 遮罩写明执行中不可关闭；只藏关闭按钮挡不住 Esc 和点遮罩。
    if (busy) event.preventDefault();
  }
  function openChange(next: boolean) {
    if (!next) {
      if (busy) return;
      // 关闭时作废在途的会话读取和复制回写：晚到结果不得写回下一次打开。
      requestId.current += 1;
      copyRequestId.current += 1;
      setSessionsLoading(false);
      setOpen(false);
      return;
    }
    // 重新打开回到干净状态：来源 / 目标 / 勾选都重选，不复用上一次的会话列表。
    requestId.current += 1;
    copyRequestId.current += 1;
    setSessionsLoading(false);
    setBusy(false);
    setSourceAccountId("");
    setTargetAccountId("");
    setSessions([]);
    setSessionsError("");
    setSelected(new Set());
    setExpanded(new Set());
    setOpen(true);
  }
  function toggleSession(id: string) {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }
  function toggleGroup(ids: string[]) {
    setSelected((prev) => {
      const next = new Set(prev);
      const allOn = ids.length > 0 && ids.every((id) => next.has(id));
      if (allOn) ids.forEach((id) => next.delete(id));
      else ids.forEach((id) => next.add(id));
      return next;
    });
  }
  function toggleExpanded(key: string) {
    setExpanded((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  }
  /** 预检：目标账号含当前登录账号才需要「关闭并重开」（失败按不需要处理，后端仍有实时判定兜底）。 */
  async function pluginNeedsRestart(): Promise<boolean> {
    try {
      return (await api.vscodeRestartPrecheck([targetAccountId])).required === true;
    } catch {
      return false;
    }
  }
  async function copyAndLink() {
    if (!sourceAccount || !targetAccountId || sourceAccount.id === targetAccountId || selected.size === 0 || busy) return;
    if (client === "vscodeExt") {
      // 运行中的写入会被 VS Code 覆盖：先走页面统一的确认框授权「关闭并重开」。
      if (await pluginNeedsRestart()) {
        requestRestartConfirm("关闭并复制", () => copyAndLinkPlugin(true));
        return;
      }
      await copyAndLinkPlugin(false, "vscodeExt");
      return;
    }
    if (client === "codebuddyIde") {
      // IDE 运行中后端会拒绝写入；这里不自动重启，错误会原样反馈给用户。
      await copyAndLinkPlugin(false, "codebuddyIde");
      return;
    }
    await copyAndLinkWorkbuddy();
  }
  async function copyAndLinkPlugin(
    restart: boolean,
    pluginClient: "vscodeExt" | "codebuddyIde" = "vscodeExt",
  ) {
    if (!sourceAccount || !targetAccountId || sourceAccount.id === targetAccountId || selected.size === 0 || busy) return;
    const copyId = ++copyRequestId.current;
    setBusy(true);
    try {
      const report = await api.copyLinkedSessions({
        client: pluginClient,
        sourceAccountId: sourceAccount.id,
        targetAccountId,
        sessionIds: [...selected],
        restart,
      });
      const targetName = targetAccount ? displayName(targetAccount) : "目标账号";
      const status = String(report.status);
      const skipped = Array.isArray(report.skipped) ? report.skipped : [];
      const copiedCount = (report.report as { copied?: unknown[] } | undefined)?.copied?.length ?? 0;
      if (status === "linked") {
        toast.success(`已复制 ${copiedCount} 个会话到「${targetName}」并建立关联`, report.restartedEditor ? { description: "已重新打开 VS Code" } : undefined);
      } else if (status === "copiedUnlinked") {
        toast.warning("会话已复制，但没有建立关联", { description: JSON.stringify(report.linkErrors ?? []) });
      } else {
        toast.error("复制并关联失败");
      }
      if (skipped.length > 0) toast.info(`有 ${skipped.length} 个会话因内容缺失被跳过`, { description: skipped.map((item) => item.error).join("；") });
      if (report.editorError) toast.warning("VS Code 未能自动重新打开", { description: report.editorError });
      // 关窗换代后，结果已经提示过；不要把新打开的弹窗关掉，也不要清掉新一次执行的 busy。
      if (copyRequestId.current !== copyId) {
        if (status === "linked") onDone();
        return;
      }
      if (status === "linked") {
        requestId.current += 1;
        setSessionsLoading(false);
        setOpen(false);
        onDone();
      }
    } catch (error) {
      // 换代后也要报失败：请求已经发出，静默会让用户以为没执行。
      toast.error("复制并关联失败", { description: api.asError(error) });
    } finally {
      if (copyRequestId.current === copyId) setBusy(false);
    }
  }
  async function copyAndLinkWorkbuddy() {
    if (!sourceAccount || !targetAccountId || sourceAccount.id === targetAccountId || selected.size === 0 || busy) return;
    const copyId = ++copyRequestId.current;
    setBusy(true);
    try {
      let report = await api.copySessionsCross(sourceAccount.id, targetAccountId, [...selected]);
      const badLineErrors = (report.errors ?? []).filter((item) => item.error.includes("坏行"));
      if (badLineErrors.length > 0) {
        const confirmed = window.confirm(
          `有 ${badLineErrors.length} 个会话因正文含坏行未复制。\n\n` +
            "确认后继续：坏行会原样保留在副本里，不会丢弃或改写；每一条都会在结果中列出。\n" +
            "如果坏行来自正文本身，建议先在源会话里修复后再复制。",
        );
        if (confirmed) {
          report = await api.copySessionsCross(sourceAccount.id, targetAccountId, [...selected], true);
        }
      }
      const copied = report.copied?.length ?? 0;
      const alreadyLinked = report.alreadyLinked?.length ?? 0;
      const skippedDeleted = report.skippedDeleted?.length ?? 0;
      const errors = report.errors ?? [];
      const badLines = (report.copied ?? []).flatMap((item) => item.badLines ?? []);
      const targetName = targetAccount ? displayName(targetAccount) : "目标账号";
      // 同一份报告可能同时含已复制、已存在与失败项：各分支各自提示，互不隐藏。
      if (copied > 0) toast.success(`已复制 ${copied} 个会话到「${targetName}」并建立关联`);
      if (badLines.length > 0) {
        toast.warning(`已保留 ${badLines.length} 条坏行`, {
          description: badLines
            .slice(0, 3)
            .map((line) => `第 ${line.line} 行：${line.error}`)
            .join("；"),
        });
      }
      if (alreadyLinked > 0) toast.info(`「${targetName}」已存在 ${alreadyLinked} 个会话的副本，未重复复制`);
      if (skippedDeleted > 0) {
        toast.info(`${skippedDeleted} 个会话在「${targetName}」已删除，按设置跳过复制`);
      }
      if (errors.length > 0) {
        const allFailed = copied === 0 && alreadyLinked === 0 && skippedDeleted === 0;
        toast.error(allFailed ? "复制失败" : "部分会话复制失败", {
          description: errors.map((item) => `${sessions.find((session) => session.id === item.id)?.title || item.id}：${item.error}`).join("；"),
        });
      }
      if (report.needsRecovery) toast.error("会话操作待恢复", { description: "已保留恢复所需材料。" });
      if (copied === 0 && alreadyLinked === 0 && skippedDeleted === 0 && errors.length === 0 && !report.needsRecovery) {
        toast.error("复制并关联失败", report.error ? { description: report.error } : undefined);
      }
      // 关窗换代后，结果已经提示过；不要把新打开的弹窗关掉，也不要清掉新一次执行的 busy。
      if (copyRequestId.current !== copyId) {
        if (copied > 0 || alreadyLinked > 0 || skippedDeleted > 0) onDone();
        return;
      }
      // 有成功复制，或没有 errors 的已存在/已删除跳过项：关闭并刷新。纯失败留在弹窗。
      if (copied > 0 || ((alreadyLinked > 0 || skippedDeleted > 0) && errors.length === 0)) {
        requestId.current += 1;
        setSessionsLoading(false);
        setOpen(false);
        onDone();
      }
    } catch (error) {
      // 换代后也要报失败：请求已经发出，静默会让用户以为没执行。
      toast.error("复制并关联失败", { description: api.asError(error) });
    } finally {
      if (copyRequestId.current === copyId) setBusy(false);
    }
  }
  // 页脚摘要固定带目标账号名：摘要随勾选数与目标变化，执行前就能确认去向。
  const summarySub = !sourceAccount
    ? "先选择来源账号"
    : !targetAccount
      ? "再选择目标账号"
      : selected.size > 0
        ? `复制并关联到「${displayName(targetAccount)}」`
        : `勾选要复制到「${displayName(targetAccount)}」的会话`;
  return <Dialog open={open} onOpenChange={openChange}>
    <span className="inline-flex" title={supported ? undefined : unsupportedTitle}>
      <DialogTrigger asChild>
        <Button size="sm" className="shrink-0 bg-brand text-brand-foreground hover:bg-brand/90" disabled={disabled || !supported} title={supported ? "新增关联会话" : unsupportedTitle}><Link2 />新增关联会话</Button>
      </DialogTrigger>
    </span>
    <DialogContent showCloseButton={!busy} onEscapeKeyDown={blockDismissWhileBusy} onPointerDownOutside={blockDismissWhileBusy} onInteractOutside={blockDismissWhileBusy} className="flex max-h-[min(90vh,calc(100vh-2rem))] min-w-0 flex-col overflow-hidden">
      <DialogHeader className="shrink-0">
        <DialogTitle>新增关联会话</DialogTitle>
        <DialogDescription>选择一个来源账号的会话，复制到目标账号并建立关联。</DialogDescription>
      </DialogHeader>
      {busy && <div className="absolute inset-0 z-50 flex flex-col items-center justify-center gap-3 rounded-lg bg-background/85 backdrop-blur-sm">
        <Loader2 className="size-8 animate-spin text-primary" />
        <p className="text-sm font-medium">正在复制并关联…</p>
        <p className="max-w-xs text-center text-xs text-muted-foreground">正在处理中，请勿关闭窗口</p>
      </div>}
      <div className="flex min-h-0 flex-col gap-3 overflow-x-hidden overflow-y-auto">
        <div className="min-w-0 space-y-1.5"><p className="text-xs font-medium">来源账号</p>
          <Select value={sourceAccountId} onValueChange={changeSource} disabled={busy}>
            <SelectTrigger size="sm" className="w-full min-w-0 bg-background text-xs" aria-label="选择来源账号"><SelectValue placeholder={`选择${clientAccountLabel}`} /></SelectTrigger>
            <SelectContent>{workbuddyAccounts.map((account) => <SelectItem key={account.id} value={account.id} className="text-xs">{displayName(account)} · {variantLabel(accountVariant(account))}</SelectItem>)}</SelectContent>
          </Select>
          {accountsLoading
            ? <p className="text-xs text-muted-foreground">正在加载账号库…</p>
            : accountsError
              ? <p className="flex flex-wrap items-center gap-2 text-xs text-destructive">账号加载失败：{accountsError}<Button variant="outline" size="sm" onClick={() => void fetchAll()}>重试</Button></p>
              : workbuddyAccounts.length === 0 && <p className="text-xs text-muted-foreground">账号库里还没有{clientAccountLabel}。</p>}
        </div>
        <div className="min-w-0 space-y-1.5"><p className="text-xs font-medium">来源会话</p>
          {!sourceAccountId
            ? <p className={`flex items-center justify-center px-3 text-center text-sm text-muted-foreground ${LINKED_TREE_MIN_H}`}>先选择来源账号，再从会话树里勾选要复制的会话。</p>
            : sessionsLoading
              ? <div className={`flex items-center justify-center gap-2 text-sm text-muted-foreground ${LINKED_TREE_MIN_H}`}><Loader2 className="animate-spin" />正在读取会话…</div>
              : sessionsError
                ? <div role="alert" className={`flex flex-col items-center justify-center gap-2 px-3 text-center ${LINKED_TREE_MIN_H}`}><p className="text-sm text-destructive">{sessionsError}</p><Button variant="outline" size="sm" onClick={() => { if (sourceAccount) void loadSessions(sourceAccount); }}>重试</Button></div>
                : sessions.length === 0
                  ? <p className={`flex items-center justify-center px-3 text-center text-sm text-muted-foreground ${LINKED_TREE_MIN_H}`}>{client === "vscodeExt" && dataRoot === null ? "未找到插件数据目录：请先打开 VS Code 并登录 CodeBuddy 插件。" : "该账号没有可复制的会话。"}</p>
                  : <SessionTreeList
                    sessions={sessions}
                    selected={selected}
                    expanded={expanded}
                    onToggleSession={toggleSession}
                    onToggleGroup={toggleGroup}
                    onToggleExpanded={toggleExpanded}
                    className={`max-h-[min(22rem,45vh)] overflow-y-auto pr-1 ${LINKED_TREE_MIN_H}`}
                  />}
        </div>
        <div className="min-w-0 space-y-1.5"><p className="text-xs font-medium">目标账号</p>
          <Select value={targetAccountId} onValueChange={setTargetAccountId} disabled={busy || !sourceAccountId || targetOptions.length === 0}>
            <SelectTrigger size="sm" className="w-full min-w-0 bg-background text-xs" aria-label="选择目标账号"><SelectValue placeholder={sourceAccountId ? "选择目标账号" : "先选择来源账号"} /></SelectTrigger>
            <SelectContent>{targetOptions.map((account) => <SelectItem key={account.id} value={account.id} className="text-xs">{displayName(account)} · {variantLabel(accountVariant(account))}</SelectItem>)}</SelectContent>
          </Select>
        </div>
      </div>
      <DialogFooter className="shrink-0 sm:justify-between">
        <div className="min-w-0 space-y-0.5">
          <div className="text-sm font-medium">已选 {selected.size} 个会话</div>
          <div className="text-xs text-muted-foreground">{summarySub}</div>
        </div>
        <div className="flex shrink-0 gap-2">
          <Button variant="outline" onClick={() => openChange(false)} disabled={busy}>取消</Button>
          <DemoAction><Button onClick={() => void copyAndLink()} disabled={busy || !sourceAccount || !targetAccountId || sourceAccount.id === targetAccountId || selected.size === 0}>{busy ? <Loader2 className="animate-spin" /> : <Link2 />}{busy ? "处理中…" : "复制并关联"}</Button></DemoAction>
        </div>
      </DialogFooter>
    </DialogContent>
  </Dialog>;
}

function GroupSkeleton() {
  return <div className="grid min-w-0 grid-cols-1 gap-3 sm:grid-cols-2" aria-label="正在加载会话组">
    {Array.from({ length: 4 }, (_, index) => <Card key={index} className="gap-3 rounded-xl py-3 shadow-none"><CardContent className="space-y-3 px-3"><Skeleton className="h-4 w-2/3" /><Skeleton className="h-3 w-1/2" /><Skeleton className="h-7 w-full" /></CardContent></Card>)}
  </div>;
}

function SessionGroupCard({ group, confirming, selected, onSelect, onRequestDelete }: { group: SessionGroupSummary; confirming: boolean; selected: boolean; onSelect: () => void; onRequestDelete: () => void }) {
  // 「…」不能嵌在整卡按钮里（button 不能嵌套 button），所以绝对定位到卡片右上角。
  return <div className="relative min-w-0">
    <button type="button" onClick={onSelect} aria-pressed={selected} className={`w-full min-w-0 cursor-pointer rounded-lg border bg-card px-4 py-3.5 text-left transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring ${selected ? "border-brand shadow-sm" : "border-border hover:border-brand/50"}`}>
      <div className="flex min-w-0 items-center justify-between gap-2 pr-7 text-xs text-muted-foreground"><span className="flex min-w-0 items-center gap-2"><Folder className="size-4 shrink-0" /><span className="truncate" title={group.projectLabel}>{group.projectLabel || "未标记项目"}</span></span><span className="shrink-0" title={formatDate(group.latestActivityAt)}>{relativeDate(group.latestActivityAt)}</span></div>
      <h3 className="my-3 truncate text-base font-semibold" title={group.title}>{group.title}</h3>
      <div className="flex flex-wrap items-center justify-between gap-2 text-sm text-muted-foreground"><span className="flex items-center gap-2" title={group.accountNames.join("、")}><MessageCircle className="size-4" />{group.memberCount} 个账号</span><span className="flex min-w-0 items-center gap-2 text-xs"><span className={`size-2 shrink-0 rounded-full ${group.summaryStatus === "latest" ? "bg-brand" : group.summaryStatus === "behind" ? "bg-amber-500" : group.summaryStatus === "diverge" ? "bg-destructive" : "bg-muted-foreground"}`} /><span className="truncate" title={group.summaryText}>{groupStatusLabel(group, confirming)}</span></span></div>
    </button>
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button variant="ghost" size="icon" className="absolute right-2 top-2.5 size-6 text-muted-foreground hover:text-foreground" aria-label={`${group.title} 的操作`} title="更多操作"><Ellipsis className="size-3.5" /></Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-36">
        <DropdownMenuItem onSelect={onRequestDelete}><Trash2 />删除关联</DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  </div>;
}

function groupStatusLabel(group: SessionGroupSummary, confirming: boolean): string {
  if (group.summaryText.includes("无有效副本")) return "无有效副本";
  if (group.summaryText.includes("唯一副本内容缺失")) return "唯一副本内容缺失";
  if (group.summaryText.includes("唯一副本不可写")) return "唯一副本不可写";
  if (group.summaryStatus === "pending") return confirming ? "正在确认…" : "待确认";
  if (group.summaryStatus === "unknown") {
    if (group.summaryText.includes("文件过大")) return "文件过大";
    return confirming ? "正在确认…" : "无法确认";
  }
  return { latest: "内容一致", behind: "待同步", diverge: "有分歧", missing: "内容缺失", single: "仅一个副本" }[group.summaryStatus] ?? "无法确认";
}

function relativeDate(timestamp: number): string {
  if (!timestamp) return "—";
  const minutes = Math.floor((Date.now() - timestamp) / 60000);
  if (minutes < 1) return "刚刚";
  if (minutes < 60) return `${minutes}分钟前`;
  if (minutes < 1440) return `${Math.floor(minutes / 60)}小时前`;
  return formatDate(timestamp);
}

function formatDate(timestamp: number): string {
  if (!timestamp) return "—";
  return new Intl.DateTimeFormat("zh-CN", { month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit" }).format(timestamp);
}

function notifyResult(report: { synced?: unknown[]; skipped?: unknown[]; errors?: { error: string }[]; needsRecovery?: boolean; temporaryFiles?: { reason: string }[]; restartedVariants?: WbVariant[]; restartedEditor?: boolean; editorError?: string }, targetName?: string) {
  const synced = report.synced?.length ?? 0;
  const skipped = report.skipped?.length ?? 0;
  const errors = report.errors ?? [];
  const restartHint = report.restartedVariants?.length
    ? `，已重新打开 ${report.restartedVariants.map(variantLabel).join("、")}`
    : report.restartedEditor ? "，已重新打开 VS Code" : "";
  if (synced > 0) toast.success(targetName ? `已同步到「${targetName}」` : `已同步 ${synced} 个会话`, { description: `完成 ${synced} 项${restartHint}` });
  if (skipped > 0) toast.warning(`有 ${skipped} 项跳过`, { description: "预览过期或复核后不再符合安全条件的项不会计为成功。" });
  if (errors.length > 0) toast.error(`已执行全部目标，${errors.length} 项失败`, { description: errors.map((item) => item.error).join("；") });
  if (report.needsRecovery) toast.error("会话操作待恢复", { description: report.temporaryFiles?.map((item) => item.reason).join("；") || "已保留恢复所需材料。" });
  if (report.editorError) toast.warning("VS Code 未能自动重新打开", { description: report.editorError });
  if (synced === 0 && skipped === 0 && errors.length === 0 && !report.needsRecovery) toast.info("当前没有需要同步的副本");
}


/** 会话工作目录修复入口：显式选择目标档位（国内版/国际版），避免跨档误修 workbuddy.db。 */
function CwdRepairEntryButton({ variant, onRepaired }: { variant: WbVariant; onRepaired: () => void }) {
  const [open, setOpen] = useState(false);
  const [targetVariant, setTargetVariant] = useState<WbVariant>(variant);
  return (
    <>
      <div className="flex items-center gap-1">
        <Select value={targetVariant} onValueChange={(value) => setTargetVariant(value as WbVariant)}>
          <SelectTrigger size="sm" className="h-9 w-24 shrink-0 bg-background text-xs" aria-label="目录修复目标档位">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="cn">国内版</SelectItem>
            <SelectItem value="ai">国际版</SelectItem>
          </SelectContent>
        </Select>
        <DemoAction>
          <Button
            variant="outline"
            size="sm"
            className="shrink-0"
            title="检测并修复会话 cwd 与空间目录不一致的问题（迁移正文与关联附件、同步侧边栏快照，自动备份数据库）"
            onClick={() => setOpen(true)}
          >
            目录修复
          </Button>
        </DemoAction>
      </div>
      <SessionCwdRepairDialog
        open={open}
        onOpenChange={setOpen}
        variant={targetVariant}
        onRepaired={onRepaired}
      />
    </>
  );
}
