import { useEffect, useState } from "react";
import { toast } from "sonner";
import { Loader2, Scissors, Undo2 } from "lucide-react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import * as api from "@/lib/api";

function formatGb(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 GB";
  if (bytes >= 1024 ** 3) return `${(bytes / 1024 ** 3).toFixed(2)} GB`;
  return `${(bytes / 1024 ** 2).toFixed(1)} MB`;
}

/**
 * 执行前的确认文案。
 *
 * 抽成纯函数是为了能测：这三句话（每组留 1 份完整 / 原件有备份可回滚 / 会关客户端）
 * 少说一句，用户就是在不知情的前提下点了一个会关掉客户端的按钮。
 */
export function describeTrimConfirm(
  groups: number,
  freedBytes: number,
  turns: number,
): string {
  return (
    `将截断 ${groups} 个组，预计释放 ${formatGb(freedBytes)}。\n\n` +
    `· 每组保留 1 份完整副本，其余只留最近 ${turns} 轮用户消息\n` +
    `· 执行前把原件备份到工具存储目录的 trim-backups 下（整批可回滚）\n` +
    `· 执行期间会关闭 WorkBuddy（正在进行的对话会中断），完成后自动重新打开\n\n继续？`
  );
}

/** 回滚确认文案：必须点明「被继续写过的文件不会被覆盖」。 */
export function describeRestoreConfirm(dir: string): string {
  return (
    `回滚本批（${dir}）？\n\n原件会搬回原位；若截断后又被继续聊过，那些文件不会被覆盖，会单独报告。`
  );
}

/**
 * 会话正文压缩（trim）：把同一关联组里除「一份完整」之外的副本，压成「最近 N 轮用户消息」。
 *
 * 为什么放在界面上：这是本机唯一被验证有效、且已实际释放 26 GB 的手段，但此前只有 CLI。
 * 界面必须把三件事说清楚，否则用户不敢点：
 * ① 每组保留 1 份完整，深度历史还在；② 执行前备份原件、整批可回滚；③ 执行会关客户端。
 */
export function TrimPanel({ variant }: { variant: "cn" | "ai" }) {
  const [budgetGb, setBudgetGb] = useState(12);
  const [turns, setTurns] = useState(3);
  const [plan, setPlan] = useState<api.StorageTrimPlan | null>(null);
  const [outcome, setOutcome] = useState<api.StorageTrimOutcome | null>(null);
  const [busy, setBusy] = useState<"plan" | "execute" | "restore" | null>(null);
  const [error, setError] = useState<string | null>(null);

  // 档位切换后旧计划/旧结果都不再适用：不清掉会拿着 A 档的组 id 去 B 档执行。
  useEffect(() => {
    setPlan(null);
    setOutcome(null);
    setError(null);
  }, [variant]);

  async function runPlan() {
    setBusy("plan");
    setError(null);
    setOutcome(null);
    try {
      setPlan(await api.storageTrimPlan(variant, budgetGb, turns));
    } catch (e) {
      setError(api.asError(e));
      setPlan(null);
    } finally {
      setBusy(null);
    }
  }

  async function execute() {
    if (!plan || plan.candidates.length === 0) return;
    const confirmed = window.confirm(
      describeTrimConfirm(plan.candidates.length, plan.freedBytes, turns),
    );
    if (!confirmed) return;
    setBusy("execute");
    setError(null);
    try {
      const result = await api.storageTrimBatch({
        variant,
        groupIds: plan.candidates.map((item) => item.groupId),
        turns,
        closeClient: true,
      });
      setOutcome(result);
      toast.success(`已截断 ${result.trimmed} 份，释放 ${formatGb(result.freedBytes)}`, {
        description: result.relaunched ? "客户端已重新打开" : "客户端未能自动重开，请手动打开",
      });
      setPlan(null);
    } catch (e) {
      setError(api.asError(e));
    } finally {
      setBusy(null);
    }
  }

  async function restore() {
    if (!outcome) return;
    const confirmed = window.confirm(describeRestoreConfirm(outcome.dir));
    if (!confirmed) return;
    setBusy("restore");
    setError(null);
    try {
      const result = await api.storageRestoreTrim(variant, outcome.dir);
      toast.success(`已回滚 ${result.restored} 份`, {
        description:
          result.changedOnDisk > 0 || result.missingBackup > 0
            ? `另有 ${result.changedOnDisk} 份已被继续写入、${result.missingBackup} 份缺备份，均未覆盖`
            : undefined,
      });
      setOutcome(null);
    } catch (e) {
      setError(api.asError(e));
    } finally {
      setBusy(null);
    }
  }

  return (
    <div className="rounded-md border p-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="text-sm">会话正文压缩</span>
        <div className="flex items-center gap-2 text-xs text-muted-foreground">
          <label className="flex items-center gap-1">
            预算
            <input
              type="number"
              min={1}
              max={512}
              value={budgetGb}
              onChange={(event) => setBudgetGb(Number(event.target.value) || 12)}
              className="w-14 rounded border bg-background px-1 py-0.5 text-right tabular-nums"
              aria-label="单批预算（GB）"
            />
            GB
          </label>
          <label className="flex items-center gap-1">
            保留
            <input
              type="number"
              min={1}
              max={200}
              value={turns}
              onChange={(event) => setTurns(Number(event.target.value) || 3)}
              className="w-12 rounded border bg-background px-1 py-0.5 text-right tabular-nums"
              aria-label="保留最近几轮用户消息"
            />
            轮
          </label>
          <Button size="sm" variant="outline" disabled={busy !== null} onClick={() => void runPlan()}>
            {busy === "plan" ? <Loader2 className="size-3.5 animate-spin" /> : <Scissors className="size-3.5" />}
            测算
          </Button>
        </div>
      </div>

      <p className="mt-1 text-[11px] text-muted-foreground">
        同一段对话被复制到多个账号时，每组只保留 1 份完整副本，其余压成「最近 N
        轮用户消息」。执行前备份原件、整批可回滚；分叉组（成员内容已不同）不会进候选。
      </p>

      {error && (
        <p className="mt-2 rounded-md border border-destructive/30 bg-destructive/5 p-2 text-xs text-destructive">
          {error}
        </p>
      )}

      {plan && (
        <div className="mt-2 space-y-1.5">
          <div className="flex flex-wrap items-center gap-2 text-xs">
            <Badge variant="outline" className="tabular-nums">
              {plan.candidates.length} 组
            </Badge>
            <span className="tabular-nums text-muted-foreground">
              原件 {formatGb(plan.pickedBytes)} → 预计释放 {formatGb(plan.freedBytes)}
            </span>
            {(plan.skippedExisting > 0 ||
              plan.skippedDivergent > 0 ||
              plan.skippedNothing > 0 ||
              plan.skippedActive > 0 ||
              plan.skippedOthers > 0) && (
              <span className="text-muted-foreground">
                跳过：已处理 {plan.skippedExisting} · 分叉 {plan.skippedDivergent} · 无需{" "}
                {plan.skippedNothing} · 正在使用 {plan.skippedActive} · 计划失败{" "}
                {plan.skippedOthers}
              </span>
            )}
          </div>
          {plan.candidates.length > 0 ? (
            <>
              <div className="max-h-56 space-y-1 overflow-y-auto pr-1">
                {plan.candidates.map((item) => (
                  <div
                    key={item.groupId}
                    className="flex items-center justify-between gap-2 rounded border px-2 py-1 text-xs"
                  >
                    <span className="min-w-0 truncate">
                      {item.title || item.groupId.slice(0, 8)}
                      <span className="ml-1.5 text-muted-foreground">
                        {item.members} 份 / 截 {item.toTrim} 份
                      </span>
                    </span>
                    <span className="shrink-0 tabular-nums text-muted-foreground">
                      {formatGb(item.beforeBytes)} → 释放 {formatGb(item.freedBytes)}
                    </span>
                  </div>
                ))}
              </div>
              <div className="flex items-center gap-2">
                <Button size="sm" disabled={busy !== null} onClick={() => void execute()}>
                  {busy === "execute" ? (
                    <Loader2 className="size-3.5 animate-spin" />
                  ) : (
                    <Scissors className="size-3.5" />
                  )}
                  {busy === "execute" ? "正在截断…" : `执行截断（${formatGb(plan.freedBytes)}）`}
                </Button>
                <span className="text-[11px] text-muted-foreground">
                  会关闭客户端，完成后自动重开
                </span>
              </div>
            </>
          ) : (
            <p className="text-xs text-muted-foreground">{plan.advice}</p>
          )}
        </div>
      )}

      {outcome && (
        <div className="mt-2 rounded-md border border-emerald-500/40 bg-emerald-500/5 p-2 text-xs">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span>
              本批完成：截断 {outcome.trimmed} 份 · 释放 {formatGb(outcome.freedBytes)}
              {outcome.skippedGroups > 0 ? ` · 跳过 ${outcome.skippedGroups} 组` : ""}
            </span>
            <Button size="sm" variant="outline" disabled={busy !== null} onClick={() => void restore()}>
              {busy === "restore" ? (
                <Loader2 className="size-3.5 animate-spin" />
              ) : (
                <Undo2 className="size-3.5" />
              )}
              回滚本批
            </Button>
          </div>
          <p className="mt-1 break-all text-[11px] text-muted-foreground">批次目录：{outcome.dir}</p>
        </div>
      )}
    </div>
  );
}
