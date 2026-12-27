import { describe, expect, it } from "vitest";

import { buildRequestRowsCsv, csvCell } from "./token-csv";
import type { TokenStatsRequestRow } from "./types";

describe("token-csv（请求明细导出）", () => {
  it("转义逗号、引号、换行，并拦截公式注入", () => {
    expect(csvCell('a,b"c')).toBe('"a,b""c"');
    expect(csvCell("line1\nline2")).toBe('"line1\nline2"');
    expect(csvCell("=HYPERLINK(1)")).toBe("'=HYPERLINK(1)");
    expect(csvCell("  -cmd")).toBe("'  -cmd");
    expect(csvCell("deepseek-v4")).toBe("deepseek-v4");
  });

  it("生成带 BOM 的全部行 CSV，包含数值与标题", () => {
    const rows: TokenStatsRequestRow[] = [
      {
        timestamp: 1_800_000_000_000,
        model: "m1",
        project: "p1",
        sessionId: "s1",
        title: "标题,带逗号",
        input: 10,
        output: 20,
        cacheRead: 5,
        cacheWrite: 0,
        uncachedInput: 5,
        thinking: 3,
        total: 30,
      },
    ];
    const csv = buildRequestRowsCsv(rows);
    expect(csv.startsWith("\uFEFF")).toBe(true);
    const lines = csv.slice(1).split("\r\n");
    expect(lines).toHaveLength(2);
    expect(lines[1]).toContain('"标题,带逗号"');
    expect(lines[1]).toContain(",30");
  });
});
