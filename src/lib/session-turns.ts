import type { SessionTurnSummary } from "./types";

export type SessionTranscriptTab = "all" | "conversation" | "changes";

export const SESSION_TRANSCRIPT_TAB_OPTIONS: {
  value: SessionTranscriptTab;
  label: string;
}[] = [
  { value: "all", label: "全部（一轮一行）" },
  { value: "conversation", label: "对话" },
  { value: "changes", label: "改动" },
];

/**
 * 三视图 + 会话内查找过滤（纯前端即时过滤，不重扫文件）：
 * - `all`：全部轮次；
 * - `conversation`：含用户发言或助手回复的轮次（默认展开正文）；
 * - `changes`：本轮有文件改动的轮次；
 * - `query`：按空格拆成多个关键词，全部命中（AND）才算匹配，匹配范围含摘要/用户/助手/文件路径。
 */
export function filterTranscriptTurns(
  turns: SessionTurnSummary[],
  tab: SessionTranscriptTab,
  query: string,
): SessionTurnSummary[] {
  const tokens = query
    .trim()
    .toLowerCase()
    .split(/\s+/)
    .filter(Boolean);
  return turns.filter((turn) => {
    if (tab === "changes" && turn.filesChangedTotal === 0 && turn.filesChanged.length === 0) {
      return false;
    }
    if (
      tab === "conversation" &&
      !turn.userText.trim() &&
      !turn.assistantText.trim()
    ) {
      return false;
    }
    if (tokens.length === 0) return true;
    const haystack = [
      turn.summary,
      turn.userText,
      turn.assistantText,
      ...turn.filesChanged,
    ]
      .join("\n")
      .toLowerCase();
    return tokens.every((token) => haystack.includes(token));
  });
}

/** 轮次耗时人性化格式（0 或负值显示「—」）。 */
export function formatTurnDuration(durationMs: number): string {
  if (!Number.isFinite(durationMs) || durationMs <= 0) return "—";
  if (durationMs < 1_000) return "<1 秒";
  const totalSec = Math.floor(durationMs / 1_000);
  if (totalSec < 60) return `${totalSec} 秒`;
  const minutes = Math.floor(totalSec / 60);
  const sec = totalSec % 60;
  if (minutes < 60) return sec > 0 ? `${minutes} 分 ${sec} 秒` : `${minutes} 分`;
  const hours = Math.floor(minutes / 60);
  const remMin = minutes % 60;
  return remMin > 0 ? `${hours} 小时 ${remMin} 分` : `${hours} 小时`;
}
