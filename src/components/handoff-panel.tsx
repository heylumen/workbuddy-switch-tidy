import { useEffect, useState } from "react";
import { ClipboardCopy, Loader2, Play, Search } from "lucide-react";
import { toast } from "sonner";

import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { displayName } from "@/lib/account-display";
import * as api from "@/lib/api";
import type { AccountMeta } from "@/lib/types";

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let value = bytes;
  let index = 0;
  while (value >= 1024 && index < units.length - 1) {
    value /= 1024;
    index += 1;
  }
  return `${value.toFixed(value >= 100 || index === 0 ? 0 : 1)} ${units[index]}`;
}

/**
 * 接续副本：先只读预览（体积 + 交接简报 + 目标冲突），确认后才复制并截尾。
 *
 * 不在预览阶段写任何文件；执行入口有二次确认。目标账号已有同名对话且登记在别组时，
 * 后端会直接拒绝，界面只展示原因。
 */
export function HandoffPanel() {
  const [accounts, setAccounts] = useState<AccountMeta[]>([]);
  const [sourceId, setSourceId] = useState("");
  const [targetId, setTargetId] = useState("");
  const [sessionId, setSessionId] = useState("");
  const [turns, setTurns] = useState("3");
  const [result, setResult] = useState<api.HandoffResult | null>(null);
  const [previewedKey, setPreviewedKey] = useState<string | null>(null);
  const [busy, setBusy] = useState<"preview" | "execute" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const inputKey = `${sourceId}\u0000${targetId}\u0000${sessionId.trim()}\u0000${turns}`;

  useEffect(() => {
    let cancelled = false;
    void api
      .getAccounts()
      .then(({ accounts }) => {
        if (cancelled) return;
        setAccounts(accounts);
        if (accounts[0]) setSourceId(accounts[0].id);
        if (accounts[1]) setTargetId(accounts[1].id);
      })
      .catch(() => {
        if (!cancelled) setError("读取账号列表失败");
      });
    return () => {
      cancelled = true;
    };
  }, []);

  // 输入一变就作废旧预览：执行按钮必须基于「刚刚看过的这一组」才可点。
  useEffect(() => {
    setResult(null);
    setPreviewedKey(null);
  }, [sourceId, targetId, sessionId, turns]);

  // 源账号被改到与目标相同时，自动换一个目标，避免留下必然报错的组合。
  useEffect(() => {
    if (!sourceId || !targetId || sourceId !== targetId) return;
    const next = accounts.find((account) => account.id !== sourceId);
    if (next) setTargetId(next.id);
  }, [accounts, sourceId, targetId]);

  async function run(execute: boolean) {
    if (!sourceId || !targetId || !sessionId.trim()) {
      setError("请选择源账号、目标账号并填写会话 ID（或前缀）");
      return;
    }
    if (sourceId === targetId) {
      setError("源账号与目标账号不能相同");
      return;
    }
    if (execute) {
      const confirmed = window.confirm(
        `在「${displayName(accounts.find((a) => a.id === targetId) ?? {})}」生成接续副本？\n\n` +
          "会先复制一份正文，再截为最近几轮用户消息并保存交接简报。\n" +
          "复制前会备份数据库；目标已有同名对话且登记在别组时会被拒绝。",
      );
      if (!confirmed) return;
    }
    const requestedKey = inputKey;
    setBusy(execute ? "execute" : "preview");
    setError(null);
    if (!execute) {
      // 同一组输入重新预览失败时，不能继续沿用上一次的成功预览。
      setResult(null);
      setPreviewedKey(null);
    }
    try {
      const next = await api.sessionHandoff(
        sourceId,
        targetId,
        sessionId.trim(),
        Math.max(1, Number.parseInt(turns, 10) || 3),
        execute,
      );
      setResult(next);
      if (!execute) setPreviewedKey(requestedKey);
      if (execute && next.shape) {
        toast.success(`已生成接续副本 ${next.shape.sessionId.slice(0, 8)}…`, {
          description: `${formatBytes(next.shape.beforeBytes)} → ${formatBytes(next.shape.afterBytes)}`,
        });
      }
    } catch (e) {
      setError(api.asError(e));
    } finally {
      setBusy(null);
    }
  }

  async function copyBrief() {
    const text = result?.brief?.markdown;
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
      toast.success("交接简报已复制");
    } catch {
      toast.error("复制失败，请手动选择简报文本");
    }
  }

  return (
    <div className="rounded-md border p-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="text-sm">接续副本</span>
        <span className="text-[11px] text-muted-foreground">预览不写文件；执行前二次确认</span>
      </div>
      <div className="mt-2 grid gap-2 sm:grid-cols-2">
        <div className="space-y-1">
          <Label className="text-[11px]">源账号</Label>
          <Select value={sourceId} onValueChange={setSourceId}>
            <SelectTrigger className="h-8 text-xs">
              <SelectValue placeholder="选择源账号" />
            </SelectTrigger>
            <SelectContent>
              {accounts.map((account) => (
                <SelectItem key={account.id} value={account.id} className="text-xs">
                  {displayName(account)}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
        <div className="space-y-1">
          <Label className="text-[11px]">目标账号</Label>
          <Select value={targetId} onValueChange={setTargetId}>
            <SelectTrigger className="h-8 text-xs">
              <SelectValue placeholder="选择目标账号" />
            </SelectTrigger>
            <SelectContent>
              {accounts
                .filter((account) => account.id !== sourceId)
                .map((account) => (
                  <SelectItem key={account.id} value={account.id} className="text-xs">
                    {displayName(account)}
                  </SelectItem>
                ))}
            </SelectContent>
          </Select>
        </div>
        <div className="space-y-1 sm:col-span-2">
          <Label className="text-[11px]">会话 ID（可只填前缀）</Label>
          <Input
            className="h-8 text-xs"
            value={sessionId}
            onChange={(event) => setSessionId(event.target.value)}
            placeholder="输入会话 ID 前缀"
          />
        </div>
        <div className="space-y-1">
          <Label className="text-[11px]">保留最近几轮用户消息</Label>
          <Input
            className="h-8 text-xs"
            type="number"
            min={1}
            max={50}
            value={turns}
            onChange={(event) => setTurns(event.target.value)}
          />
        </div>
        <div className="flex items-end gap-2">
          <Button
            size="sm"
            variant="outline"
            disabled={busy !== null}
            onClick={() => void run(false)}
          >
            {busy === "preview" ? <Loader2 className="size-3.5 animate-spin" /> : <Search className="size-3.5" />}
            预览
          </Button>
          <Button
            size="sm"
            disabled={
              busy !== null ||
              !result ||
              result.executed ||
              previewedKey !== inputKey ||
              Boolean(result.conflict)
            }
            onClick={() => void run(true)}
          >
            {busy === "execute" ? <Loader2 className="size-3.5 animate-spin" /> : <Play className="size-3.5" />}
            生成接续副本
          </Button>
        </div>
      </div>

      {error && <p className="mt-2 text-[11px] text-destructive">{error}</p>}
      {result && (
        <div className="mt-2 space-y-1.5 rounded-md bg-foreground/[0.04] p-2">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-xs font-medium">{result.brief.title}</span>
            <span className="tabular-nums text-[11px] text-muted-foreground">
              完整 {formatBytes(result.plan.fullBytes)} → 接续 {formatBytes(result.plan.tailBytes)}
            </span>
          </div>
          <p className="text-[11px] text-muted-foreground">{result.plan.advice}</p>
          {result.conflict && (
            <p className="rounded-md border border-destructive/30 bg-destructive/5 p-1.5 text-[11px] text-destructive">
              目标账号已有同名对话且登记在另一个关联组：{result.conflict.advice}
            </p>
          )}
          {result.shape && (
            <p className="text-[11px] text-muted-foreground">
              已生成：{result.shape.sessionId.slice(0, 8)}… · 简报 {result.shape.briefPath}
            </p>
          )}
          <div className="flex items-center justify-between gap-2">
            <span className="text-[11px] text-muted-foreground">
              交接简报（执行前可先复制，三节留空需人工补充）
            </span>
            <Button size="sm" variant="ghost" className="h-7 px-2" onClick={() => void copyBrief()}>
              <ClipboardCopy className="size-3.5" />
              复制简报
            </Button>
          </div>
          <pre className="max-h-64 overflow-auto whitespace-pre-wrap break-words rounded-md border bg-background/60 p-2 text-[11px] leading-4">
            {result.brief.markdown}
          </pre>
        </div>
      )}
    </div>
  );
}
