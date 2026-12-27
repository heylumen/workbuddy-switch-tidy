import { useCallback, useEffect, useMemo, useState } from "react";
import { ChevronDown, Loader2, MessageSquareText, RefreshCw, Search } from "lucide-react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import * as api from "@/lib/api";
import {
  filterTranscriptTurns,
  formatTurnDuration,
  SESSION_TRANSCRIPT_TAB_OPTIONS,
  type SessionTranscriptTab,
} from "@/lib/session-turns";
import type { SessionTranscriptReport, WbVariant } from "@/lib/types";
import { cn } from "@/lib/utils";

function formatSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

export function SessionTranscriptDialog({
  open,
  onOpenChange,
  variant,
  sessionId,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  variant: WbVariant;
  sessionId: string;
}) {
  const [report, setReport] = useState<SessionTranscriptReport | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [tab, setTab] = useState<SessionTranscriptTab>("all");
  const [query, setQuery] = useState("");
  const [expanded, setExpanded] = useState<Record<number, boolean>>({});

  const load = useCallback(async () => {
    if (!sessionId) return;
    setLoading(true);
    setError(null);
    try {
      const data = await api.getSessionTranscript(variant, sessionId);
      setReport(data);
      setExpanded({});
    } catch (e) {
      setError(api.asError(e));
    } finally {
      setLoading(false);
    }
  }, [variant, sessionId]);

  useEffect(() => {
    if (open) {
      setReport(null);
      setTab("all");
      setQuery("");
      void load();
    }
  }, [open, load]);

  const filtered = useMemo(
    () => (report ? filterTranscriptTurns(report.turns, tab, query) : []),
    [report, tab, query],
  );
  const changeTurnCount = useMemo(
    () => (report ? report.turns.filter((t) => t.filesChangedTotal > 0 || t.filesChanged.length > 0).length : 0),
    [report],
  );

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        className="flex max-h-[88vh] flex-col sm:max-w-4xl"
        onInteractOutside={(e) => e.preventDefault()}
      >
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2 pr-8">
            <MessageSquareText className="size-4 shrink-0 text-muted-foreground" />
            <span className="truncate">{report?.title || `会话 ${sessionId.slice(0, 8)}…`}</span>
          </DialogTitle>
          <DialogDescription>
            {variant === "ai" ? "国际版" : "国内版"}正文只读视图 · 按「一轮工作」汇总，不修改任何会话数据
          </DialogDescription>
        </DialogHeader>

        {report && (
          <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
            <span>{report.turnCount} 轮</span>
            <span>工具调用 {report.totalToolCalls} 次</span>
            <span>命令 {report.totalCommands} 次</span>
            <span>改动 {report.totalFilesChanged} 个文件</span>
            <span className={cn(report.totalFailures > 0 && "font-medium text-destructive")}>
              失败 {report.totalFailures} 次
            </span>
            <span className="ml-auto">正文 {formatSize(report.fileBytes)}</span>
            <Button variant="ghost" size="sm" className="h-7 px-2 text-xs" disabled={loading} onClick={() => void load()}>
              <RefreshCw className={cn(loading && "animate-spin")} />
              重读正文
            </Button>
          </div>
        )}

        {(report?.truncated || report && (report.badLines > 0 || report.skippedLargeLines > 0)) && (
          <div className="rounded-md border border-amber-500/30 bg-amber-500/5 px-3 py-2 text-xs text-muted-foreground">
            {report?.truncated && <p>文件过大，已按安全预算只解析前 128 MB / 12 万行（之后的轮次未展示）。</p>}
            {report && (report.badLines > 0 || report.skippedLargeLines > 0) && (
              <p>
                解析时跳过 {report.badLines} 行损坏 JSON
                {report.skippedLargeLines > 0 ? `、${report.skippedLargeLines} 行超过 4 MB 的超大行` : ""}（不影响其余内容）。
              </p>
            )}
          </div>
        )}

        <div className="flex flex-wrap items-center gap-2">
          <Tabs value={tab} onValueChange={(v) => setTab(v as SessionTranscriptTab)} className="gap-0">
            <TabsList>
              {SESSION_TRANSCRIPT_TAB_OPTIONS.map((opt) => (
                <TabsTrigger key={opt.value} value={opt.value}>
                  {opt.value === "changes" && report ? `${opt.label}（${changeTurnCount}）` : opt.label}
                </TabsTrigger>
              ))}
            </TabsList>
          </Tabs>
          <div className="relative ml-auto min-w-[200px] flex-1 sm:max-w-xs">
            <Search className="pointer-events-none absolute left-2.5 top-1/2 size-3.5 -translate-y-1/2 text-muted-foreground" />
            <Input
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder="会话内查找（空格分隔多关键词）"
              aria-label="会话内查找"
              className="h-9 pl-8 text-xs"
            />
          </div>
        </div>

        {error && (
          <div role="alert" className="rounded-lg border border-destructive/30 p-3 text-sm text-destructive">
            {error}
            <Button variant="outline" size="sm" className="ml-3" disabled={loading} onClick={() => void load()}>
              重试
            </Button>
          </div>
        )}

        <div className="min-h-0 flex-1 space-y-2 overflow-y-auto rounded-lg pr-1">
          {loading && !report ? (
            <div className="flex items-center justify-center gap-2 py-16 text-sm text-muted-foreground">
              <Loader2 className="animate-spin" />
              正在读取并整理会话正文…
            </div>
          ) : filtered.length === 0 && report && !error ? (
            <div className="rounded-lg border border-dashed px-4 py-12 text-center text-sm text-muted-foreground">
              <p>{report.turnCount === 0 ? "此会话正文暂无可解析的对话或工具记录。" : "当前视图或查找条件下没有匹配的轮次。"}</p>
              {(tab !== "all" || query) && (
                <Button
                  variant="outline"
                  size="sm"
                  className="mt-3"
                  onClick={() => {
                    setTab("all");
                    setQuery("");
                  }}
                >
                  重置视图与查找
                </Button>
              )}
            </div>
          ) : (
            filtered.map((turn) => {
              const isOpen = expanded[turn.index] ?? tab === "conversation";
              return (
                <article key={turn.index} className="rounded-lg border bg-card">
                  <button
                    type="button"
                    className="flex w-full flex-col gap-1.5 px-3 py-2.5 text-left hover:bg-muted/40"
                    onClick={() => setExpanded((prev) => ({ ...prev, [turn.index]: !isOpen }))}
                    aria-expanded={isOpen}
                  >
                    <div className="flex items-start gap-2 text-xs">
                      <span className="shrink-0 rounded bg-muted px-1.5 py-0.5 font-mono text-[11px] tabular-nums text-muted-foreground">
                        第 {turn.index} 轮
                      </span>
                      <span className="min-w-0 flex-1 break-words font-medium leading-5 text-foreground">
                        {turn.summary}
                      </span>
                      <ChevronDown className={cn("mt-0.5 size-4 shrink-0 text-muted-foreground transition-transform", isOpen && "rotate-180")} />
                    </div>
                    <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1 text-[11px] text-muted-foreground">
                      {turn.steps > 0 && <span>{turn.steps} 步</span>}
                      {turn.toolCalls > 0 && <span>工具 {turn.toolCalls}</span>}
                      {turn.commands > 0 && <span>命令 {turn.commands}</span>}
                      {turn.filesChangedTotal > 0 && <span>改动 {turn.filesChangedTotal} 文件</span>}
                      {turn.failures > 0 && (
                        <Badge variant="destructive" className="h-5 px-1.5 text-[10px]">
                          失败 {turn.failures}
                        </Badge>
                      )}
                      {turn.durationMs > 0 && <span>耗时 {formatTurnDuration(turn.durationMs)}</span>}
                      {turn.startedAt > 0 && (
                        <span className="ml-auto tabular-nums">{new Date(turn.startedAt).toLocaleString()}</span>
                      )}
                    </div>
                  </button>

                  {isOpen && (
                    <div className="space-y-2 border-t px-3 py-2.5 text-xs leading-5">
                      {turn.userText ? (
                        <div>
                          <p className="mb-1 font-medium text-muted-foreground">用户</p>
                          <p className="whitespace-pre-wrap break-words rounded-md bg-muted/30 p-2 text-foreground">{turn.userText}</p>
                        </div>
                      ) : (
                        <p className="text-muted-foreground">（本轮由用户提问前的工具/助手活动构成，无对应用户提问文本）</p>
                      )}
                      {turn.assistantText && (
                        <div>
                          <p className="mb-1 font-medium text-muted-foreground">助手</p>
                          <p className="max-h-80 overflow-y-auto whitespace-pre-wrap break-words rounded-md bg-muted/30 p-2 text-foreground">
                            {turn.assistantText}
                          </p>
                        </div>
                      )}
                      {turn.filesChanged.length > 0 && (
                        <div>
                          <p className="mb-1 font-medium text-muted-foreground">
                            本轮改动文件（{turn.filesChangedTotal}）
                            {turn.filesChangedTotal > turn.filesChanged.length ? "，仅列前 200 个" : ""}
                          </p>
                          <ul className="max-h-32 space-y-0.5 overflow-y-auto rounded-md border px-2 py-1.5 font-mono text-[11px]">
                            {turn.filesChanged.map((path) => (
                              <li key={path} className="break-all">{path}</li>
                            ))}
                          </ul>
                        </div>
                      )}
                      {turn.toolsUsed.length > 0 && (
                        <div className="flex flex-wrap items-center gap-1.5">
                          <span className="text-muted-foreground">工具：</span>
                          {turn.toolsUsed.map((tool) => (
                            <Badge key={tool} variant="secondary" className="text-[10px]">{tool}</Badge>
                          ))}
                        </div>
                      )}
                    </div>
                  )}
                </article>
              );
            })
          )}
        </div>

        {report?.cwd && (
          <p className="truncate text-[11px] text-muted-foreground" title={report.cwd}>
            工作目录：{report.cwd}
          </p>
        )}
      </DialogContent>
    </Dialog>
  );
}

/** 成员卡片上的轻量入口按钮：自带弹框状态，避免在列表 map 里调用 Hook。 */
export function SessionTranscriptButton({ variant, sessionId }: { variant: WbVariant; sessionId: string }) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <Button
        variant="outline"
        size="sm"
        className="mt-1.5 ml-1.5 h-7 px-2 text-xs"
        title="按「一轮工作」查看本会话的摘要、对话与改动，并支持会话内查找（只读）"
        onClick={() => setOpen(true)}
      >
        <MessageSquareText className="size-3.5" />
        记录视图
      </Button>
      <SessionTranscriptDialog
        open={open}
        onOpenChange={setOpen}
        variant={variant}
        sessionId={sessionId}
      />
    </>
  );
}
