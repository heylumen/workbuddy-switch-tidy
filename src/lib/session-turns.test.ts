import { describe, expect, it } from "vitest";

import { filterTranscriptTurns, formatTurnDuration } from "./session-turns";
import type { SessionTurnSummary } from "./types";

function turn(index: number, patch: Partial<SessionTurnSummary>): SessionTurnSummary {
  return {
    index,
    hasUserMessage: true,
    userText: "",
    summary: "",
    assistantText: "",
    assistantTruncated: false,
    steps: 0,
    toolCalls: 0,
    commands: 0,
    filesChanged: [],
    filesChangedTotal: 0,
    toolsUsed: [],
    failures: 0,
    startedAt: 0,
    endedAt: 0,
    durationMs: 0,
    ...patch,
  };
}

const TURNS: SessionTurnSummary[] = [
  turn(1, { userText: "排查登录问题", summary: "排查登录问题", assistantText: "发现 refresh 失效", filesChanged: ["src/auth.rs"], filesChangedTotal: 1 }),
  turn(2, { userText: "写一份说明文档", summary: "写一份说明文档", assistantText: "已写入 docs/guide.md", filesChanged: ["docs/guide.md"], filesChangedTotal: 1 }),
  turn(3, { hasUserMessage: false, userText: "", assistantText: "后台补充分析", summary: "（用户提问前的工具/助手活动）" }),
];

describe("session-turns（三视图与查找）", () => {
  it("全部 / 对话 / 改动三视图各自过滤正确", () => {
    expect(filterTranscriptTurns(TURNS, "all", "")).toHaveLength(3);
    expect(filterTranscriptTurns(TURNS, "changes", "").map((t) => t.index)).toEqual([1, 2]);
    expect(filterTranscriptTurns(TURNS, "conversation", "")).toHaveLength(3);
    const pureTool = turn(4, { userText: "", assistantText: "", summary: "仅工具" });
    expect(filterTranscriptTurns([...TURNS, pureTool], "conversation", "")).toHaveLength(3);
  });

  it("会话内查找支持多关键词 AND 与文件路径匹配", () => {
    expect(filterTranscriptTurns(TURNS, "all", "登录 refresh").map((t) => t.index)).toEqual([1]);
    expect(filterTranscriptTurns(TURNS, "all", "登录 文档")).toHaveLength(0);
    expect(filterTranscriptTurns(TURNS, "all", "AUTH.RS").map((t) => t.index)).toEqual([1]);
    expect(filterTranscriptTurns(TURNS, "changes", "文档").map((t) => t.index)).toEqual([2]);
  });

  it("耗时格式覆盖秒、分、小时与空值", () => {
    expect(formatTurnDuration(0)).toBe("—");
    expect(formatTurnDuration(800)).toBe("<1 秒");
    expect(formatTurnDuration(5_400)).toBe("5 秒");
    expect(formatTurnDuration(65_000)).toBe("1 分 5 秒");
    expect(formatTurnDuration(60_000)).toBe("1 分");
    expect(formatTurnDuration(3_600_000)).toBe("1 小时");
    expect(formatTurnDuration(3_660_000)).toBe("1 小时 1 分");
  });
});
