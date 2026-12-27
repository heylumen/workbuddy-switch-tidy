import type { TokenStatsRequestRow } from "./types";

const HEADERS = [
  "时间",
  "模型",
  "会话标题",
  "会话ID",
  "项目",
  "输入Token",
  "输出Token",
  "缓存读取Token",
  "缓存写入Token",
  "未缓存输入Token",
  "思考Token",
  "总Token",
] as const;

/**
 * CSV 单元格转义：
 * - 双引号翻倍、含逗号/换行/引号时整体加引号；
 * - 防公式注入：以 = + - @ 或前导空白后紧跟这些字符开头的文本前置 `'`（Excel 安全惯例）。
 */
export function csvCell(raw: string | number | null | undefined): string {
  let text = raw === null || raw === undefined ? "" : String(raw);
  if (/^[\s]*[=+\-@]/.test(text)) text = `'${text}`;
  if (/[",\r\n]/.test(text)) {
    text = `"${text.replace(/"/g, '""')}"`;
  }
  return text;
}

function formatLocalTimestamp(ms: number): string {
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return "";
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

/** 生成带 UTF-8 BOM 的请求明细 CSV（Excel 直接双击不乱码），导出全部传入行而非仅当前页。 */
export function buildRequestRowsCsv(rows: TokenStatsRequestRow[]): string {
  const lines: string[] = [HEADERS.map(csvCell).join(",")];
  for (const row of rows) {
    lines.push(
      [
        formatLocalTimestamp(row.timestamp),
        row.model,
        row.title ?? "",
        row.sessionId,
        row.project,
        row.input,
        row.output,
        row.cacheRead,
        row.cacheWrite,
        row.uncachedInput,
        row.thinking,
        row.total,
      ]
        .map(csvCell)
        .join(","),
    );
  }
  return `\uFEFF${lines.join("\r\n")}`;
}
