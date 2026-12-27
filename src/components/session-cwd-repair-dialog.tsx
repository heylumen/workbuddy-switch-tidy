import { useCallback, useEffect, useState } from "react";
import { AlertTriangle, ArrowRight, CheckCircle2, FolderOpen, Loader2, RefreshCw, Search } from "lucide-react";
import { toast } from "sonner";

import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Badge } from "@/components/ui/badge";
import * as api from "@/lib/api";
import type { CwdOverride, SessionCwdDetectReport, SessionCwdIssue, SessionCwdRepairWithRestartResult, WbVariant } from "@/lib/types";

const SOURCE_LABEL: Record<string, string> = {
  spacePrimaryFolder: "空间主目录",
  spaceFolder: "空间文件夹",
  recentWorkspace: "最近工作区",
  userSpecified: "手工指定",
  // 目录失效 / 缺目录：没有可靠的自动目标目录，需要用户在下方手工指定。
  unknown: "待指定新目录",
};

const CONFIDENCE_VARIANT: Record<string, "default" | "secondary" | "outline"> = {
  high: "default",
  medium: "secondary",
  low: "outline",
  none: "outline",
};

function shortPath(path: string): string {
  // 按 Unicode 码点截断，避免截断 emoji 等 UTF-16 代理对。
  const chars = Array.from(path);
  if (chars.length <= 52) return path;
  return `${chars.slice(0, 24).join("")}…${chars.slice(-24).join("")}`;
}

/**
 * 目录输入框：手动输入 + 系统目录选择器（仅桌面端显示选择按钮）。
 * 选中的目录回填到输入框；用户取消对话框时不改动原值。
 */
function DirectoryInput({
  value,
  onChange,
  placeholder,
  ariaLabel,
  disabled,
  available,
  className,
}: {
  value: string;
  onChange: (value: string) => void;
  placeholder?: string;
  ariaLabel: string;
  disabled?: boolean;
  available: boolean;
  className?: string;
}) {
  async function pickDirectory() {
    try {
      const { open } = await import("@tauri-apps/plugin-dialog");
      const selected = await open({
        directory: true,
        multiple: false,
        title: ariaLabel,
        defaultPath: value.trim() || undefined,
      });
      if (typeof selected === "string" && selected) onChange(selected);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e));
    }
  }

  return (
    <div className={`flex min-w-0 gap-2 ${className ?? ""}`}>
      <Input
        value={value}
        onChange={(e) => onChange(e.target.value)}
        placeholder={placeholder}
        aria-label={ariaLabel}
        className="h-8 min-w-0 flex-1 text-xs"
        disabled={disabled}
      />
      {available && (
        <Button
          type="button"
          variant="outline"
          size="sm"
          className="h-8 shrink-0 px-2.5"
          onClick={() => void pickDirectory()}
          disabled={disabled}
          title="从磁盘选择目录"
          aria-label={`${ariaLabel}，从磁盘选择`}
        >
          <FolderOpen />
          选择
        </Button>
      )}
    </div>
  );
}

/** 面板里统一展示的一行：来自自动检测或手动检索。 */
type Row = {
  sessionId: string;
  title: string;
  oldCwd: string;
  suggested: string | null;
  source: string;
  confidence: string;
  spaceName: string | null;
  bodyFound: boolean;
};

/**
 * 会话工作目录修复面板（独立入口，只读检测 → 用户确认 → 原子修复）。
 *
 * 两种取数方式：
 * - 自动检测：对比 session.cwd 与所属空间目录，适合用户已在界面改好空间的场景；
 * - 手动映射：按旧目录检索会话，适合用户连 space 都没改、自动检测无结果的场景。
 *
 * 只服务桌面宿主：修复改写本机 WorkBuddy 客户端数据与正文，webui / 演示模式不提供。
 */
export function SessionCwdRepairDialog({
  open,
  onOpenChange,
  variant,
  uid,
  accountLabel,
  onRepaired,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** 由页面选中账号决定；面板内不再切换档位，避免账号与档位对不上修复错库。 */
  variant: WbVariant;
  /** 选中账号的 uid；检测/检索/修复只作用于该账号。缺省时退化为全库（兼容旧调用）。 */
  uid?: string | null;
  accountLabel?: string;
  /** 修复成功后的回调：供页面刷新会话列表（cwd / cwdStatus / contentSize 可能已变化）。 */
  onRepaired?: () => void;
}) {
  const [report, setReport] = useState<SessionCwdDetectReport | null>(null);
  const [rows, setRows] = useState<Row[]>([]);
  const [manual, setManual] = useState<Record<string, string>>({});
  const [oldCwd, setOldCwd] = useState("");
  const [loading, setLoading] = useState(false);
  const [applying, setApplying] = useState(false);
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [result, setResult] = useState<SessionCwdRepairWithRestartResult | null>(null);

  const available = api.isDesktop();

  const issueToRow = (issue: SessionCwdIssue): Row => ({
    sessionId: issue.sessionId,
    title: issue.title,
    oldCwd: issue.oldCwd,
    suggested: issue.newCwd,
    source: issue.source,
    confidence: issue.confidence,
    spaceName: issue.spaceName,
    bodyFound: issue.bodyFound,
  });

  const runDetect = useCallback(async () => {
    setLoading(true);
    setError(null);
    setResult(null);
    setManual({});
    try {
      const data = await api.detectSessionCwdIssues(variant, uid ?? undefined);
      setReport(data);
      setRows(data.issues.map(issueToRow));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setReport(null);
      setRows([]);
    } finally {
      setLoading(false);
    }
  }, [variant, uid]);

  useEffect(() => {
    if (open && available) void runDetect();
  }, [open, available, runDetect]);

  async function runManualFind() {
    if (!oldCwd.trim()) {
      toast.error("请先填写旧目录");
      return;
    }
    setLoading(true);
    setError(null);
    setResult(null);
    try {
      const candidates = await api.findSessionsByOldCwd(variant, oldCwd.trim(), uid ?? undefined);
      // 手动映射：建议目录由后端按 space_id 解析并只返回真实存在的目录，前端不再猜测。
      const nextManual: Record<string, string> = {};
      const newRows = candidates.map((c) => {
        const suggested = c.suggestedCwd?.trim() ?? "";
        const source = suggested ? c.suggestedSource ?? "spacePrimaryFolder" : "userSpecified";
        if (!suggested) nextManual[c.sessionId] = "";
        return {
          sessionId: c.sessionId,
          title: c.title,
          oldCwd: c.oldCwd,
          suggested: suggested || null,
          source,
          confidence: suggested ? "medium" : "none",
          spaceName: c.spaceName,
          bodyFound: c.bodyFound,
        } satisfies Row;
      });
      setRows(newRows);
      setManual(nextManual);
      if (candidates.length === 0) toast.info("该旧目录下没有找到会话");
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setRows([]);
    } finally {
      setLoading(false);
    }
  }

  function targetOf(row: Row): string {
    return row.sessionId in manual ? manual[row.sessionId] : row.suggested ?? "";
  }

  function collectOverrides(): CwdOverride[] {
    // 逐行显式提交（含空目标）：空目标表示「跳过该会话」，后端据此把它排除在
    // 自动检测基线之外；若只提交非空项，清空输入框的行会因不在覆盖表里而被自动修复。
    return rows.map((row) => ({ sessionId: row.sessionId, newCwd: targetOf(row).trim() }));
  }

  function requestApply() {
    if (fixableCount === 0) {
      toast.error("请至少为一条会话指定新目录");
      return;
    }
    setConfirmOpen(true);
  }

  async function runApply() {
    const overrides = collectOverrides();
    if (fixableCount === 0) return;
    setApplying(true);
    setError(null);
    try {
      const data = await api.applySessionCwdRepairWithRestart(variant, overrides, uid ?? undefined);
      setResult(data);
      onRepaired?.();
      if (data.restartError) {
        // 修复已落盘但重启失败：留在弹框内展示恢复清单与手工启动提示。
        toast.error(`已修复 ${data.sessionsUpdated} 条会话，但 WorkBuddy 重新启动失败`);
      } else {
        toast.success(
          `已修复 ${data.sessionsUpdated} 条会话` +
            (data.bodiesMoved > 0 ? `，迁移正文 ${data.bodiesMoved} 个` : "") +
            (data.closed && data.restarted ? "，WorkBuddy 已重启" : ""),
        );
        onOpenChange(false);
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setApplying(false);
    }
  }

  const fixableCount = rows.filter((row) => targetOf(row).trim()).length;

  return (
    <>
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        className="max-h-[85vh] overflow-y-auto sm:max-w-3xl"
        onInteractOutside={(e) => e.preventDefault()}
      >
        <DialogHeader>
          <DialogTitle>修复会话工作目录</DialogTitle>
          <DialogDescription>检测并重绑定当前账号仍挂在旧目录的会话。</DialogDescription>
        </DialogHeader>

        {!available && (
          <div role="alert" className="rounded-lg border border-destructive/30 bg-destructive/5 p-3 text-sm text-destructive">
            该功能仅桌面版可用：需要直接读写本机 WorkBuddy 客户端数据。
          </div>
        )}

        <div className="flex flex-wrap items-center gap-2">
          <Badge variant="secondary" className="text-xs">
            当前账号：{accountLabel ?? "未指定"}
          </Badge>
          {!uid && (
            <span className="text-xs text-muted-foreground">未指定账号，将检测全库会话</span>
          )}
          <Button variant="outline" size="sm" className="ml-auto" onClick={() => void runDetect()} disabled={loading || applying || !available}>
            {loading ? <Loader2 className="animate-spin" /> : <RefreshCw />}自动检测
          </Button>
        </div>

        {error && <div role="alert" className="rounded-lg border border-destructive/30 p-3 text-sm text-destructive">{error}</div>}

        {result && (
          <div role="status" className="rounded-lg border border-emerald-500/30 bg-emerald-500/5 p-3 text-sm">
            <p className="flex items-center gap-2 font-medium"><CheckCircle2 className="size-4" />修复完成</p>
            <ul className="mt-2 space-y-1 text-muted-foreground">
              <li>
                更新会话：{result.sessionsUpdated} 条 · 迁移正文：{result.bodiesMoved} 个
                {(result.bodiesSkipped ?? 0) > 0 ? ` · 跳过正文：${result.bodiesSkipped} 个` : ""}
                {(result.sidecarsMoved ?? 0) > 0 ? ` · 迁移关联数据：${result.sidecarsMoved} 项` : ""}
                {(result.sidecarsSkipped ?? 0) > 0 ? ` · 跳过关联数据：${result.sidecarsSkipped} 项` : ""} · 更新快照：{result.snapshotsUpdated} 条
              </li>
              <li className="break-all">数据库备份：{result.dbBackup}</li>
              <li className={result.restartError ? "text-destructive" : ""}>
                {result.restartError
                  ? `WorkBuddy 重新启动失败，请手动打开：${result.restartError}`
                  : result.closed
                    ? result.restarted
                      ? "WorkBuddy 已自动重启"
                      : "WorkBuddy 保持关闭状态，请手动打开"
                    : "WorkBuddy 未运行，无需重启"}
              </li>
            </ul>
            {result.restoreNotes.length > 0 && (
              <details className="mt-2">
                <summary className="cursor-pointer text-xs">恢复清单（{result.restoreNotes.length}）</summary>
                <pre className="mt-2 max-h-40 overflow-auto whitespace-pre-wrap break-all text-xs">{result.restoreNotes.join("\n")}</pre>
              </details>
            )}
          </div>
        )}

        <div className="rounded-lg border border-border p-3">
          <p className="text-xs font-medium">自动检测不到？手动按旧目录查找</p>
          <p className="mt-1 text-xs text-muted-foreground">适用于连空间目录都还没改的情况：填入旧目录，找出仍挂在它的会话，再指定新目录。</p>
          <div className="mt-2 flex gap-2">
            <DirectoryInput
              value={oldCwd}
              onChange={setOldCwd}
              placeholder="旧目录，如 D:/projects/old-app 或 /Users/alice/project"
              ariaLabel="要查找的旧目录"
              available={available}
              disabled={loading || applying}
              className="flex-1"
            />
            <Button variant="outline" size="sm" className="h-8 shrink-0" onClick={() => void runManualFind()} disabled={loading || applying || !available}>
              <Search />查找
            </Button>
          </div>
        </div>

        {report && report.issueCount === 0 && rows.length === 0 && !result && (
          <div className="flex flex-col items-center gap-2 py-6 text-center">
            <CheckCircle2 className="size-8 text-emerald-500" />
            <p className="text-sm">自动检测未发现需要修复的会话。</p>
            <p className="text-xs text-muted-foreground">已覆盖目录缺失、目录失效（原目录在磁盘上不存在）与目录不匹配三类；若确知旧目录，也可用上方「手动按旧目录查找」。</p>
          </div>
        )}

        {rows.length > 0 && (
          <div className="space-y-2">
            <p className="text-xs text-muted-foreground">共 {rows.length} 条会话，确认后按指定目标目录修复（留空的行将被跳过）。</p>
            {rows.map((row) => {
              const hasTarget = Boolean(targetOf(row).trim());
              return (
                <div key={row.sessionId} className="rounded-lg border border-border p-3">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="min-w-0 flex-1 truncate text-sm font-medium">{row.title || "（无标题会话）"}</span>
                    <Badge variant={CONFIDENCE_VARIANT[row.confidence] ?? "outline"} className="text-[11px]">
                      {SOURCE_LABEL[row.source] ?? row.source}
                    </Badge>
                    {!row.bodyFound && <Badge variant="outline" className="text-[11px] text-muted-foreground">正文未找到</Badge>}
                  </div>
                  <div className="mt-2 flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
                    <span className="break-all font-mono" title={row.oldCwd}>{shortPath(row.oldCwd)}</span>
                    <ArrowRight className="size-3.5 shrink-0" />
                    <span className="break-all font-mono text-foreground" title={targetOf(row)}>{hasTarget ? shortPath(targetOf(row)) : row.suggested ? "已跳过" : "未指定"}</span>
                  </div>
                  <div className="mt-2">
                    <DirectoryInput
                      value={row.sessionId in manual ? manual[row.sessionId] : ""}
                      onChange={(value) => setManual((prev) => ({ ...prev, [row.sessionId]: value }))}
                      placeholder={
                        row.suggested
                          ? `留空则跳过本次修复（建议：${row.suggested}）`
                          : "输入新目录，留空则跳过"
                      }
                      ariaLabel={`${row.title || row.sessionId} 的目标目录`}
                      available={available}
                      disabled={applying}
                    />
                    {row.suggested && row.sessionId in manual && !manual[row.sessionId].trim() && (
                      <button
                        type="button"
                        className="mt-1 text-xs text-primary underline-offset-2 hover:underline disabled:opacity-50"
                        disabled={applying}
                        onClick={() =>
                          setManual((prev) => {
                            const next = { ...prev };
                            delete next[row.sessionId];
                            return next;
                          })
                        }
                      >
                        恢复建议目录
                      </button>
                    )}
                  </div>
                </div>
              );
            })}
          </div>
        )}

        <DialogFooter className="gap-2">
          <Button variant="outline" onClick={() => onOpenChange(false)} disabled={applying}>取消</Button>
          <Button
            onClick={requestApply}
            disabled={!available || applying || loading || fixableCount === 0}
            title={fixableCount === 0 ? "请先为会话指定新目录" : undefined}
          >
            {applying ? <Loader2 className="animate-spin" /> : <AlertTriangle />}
            {applying ? "修复中…" : `确认修复 ${fixableCount} 条`}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>

    <AlertDialog open={confirmOpen} onOpenChange={setConfirmOpen}>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>关闭 WorkBuddy 并修复？</AlertDialogTitle>
          <AlertDialogDescription>
            修复需要独占会话数据库，将自动关闭当前 WorkBuddy、完成修复后再重新启动。
            WorkBuddy 里尚未保存的内容会丢失，请先保存手头工作再继续。
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel disabled={applying}>取消</AlertDialogCancel>
          <AlertDialogAction
            disabled={applying}
            onClick={(e) => {
              e.preventDefault();
              setConfirmOpen(false);
              void runApply();
            }}
          >
            关闭并修复
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
    </>
  );
}

export default SessionCwdRepairDialog;
