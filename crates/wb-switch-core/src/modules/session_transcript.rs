//! 会话正文只读视图：把 WorkBuddy jsonl 解析为「一轮工作一行摘要」与对话/改动视图数据。
//!
//! 设计约束（借鉴 cc-switch 4.0.0 会话查看器，按本项目安全口径自研）：
//! - **完全只读**：只打开 jsonl 与只读 `workbuddy.db`，绝不写库、不改正文、不碰认证；
//! - **资源有界**：流式按行读取，累计扫描字节上限 128 MB、行数上限 12 万行、单行 JSON 解析上限
//!   4 MB；用户/助手展示文本按轮封顶，超大对话也不会撑爆内存或 IPC；
//! - **坏行容错**：单行 JSON 损坏跳过并计数，不让一整行坏数据毁掉整个会话查看；
//! - **文本降噪**：复用 `session_handoff` 的去注入块、HTML 反转义与工具回报剔除，解包
//!   `<user_query>` 拿到真实用户提问；命令回显与系统通知不会被误当成一轮新用户提问。

use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use crate::modules::session::{open_db, table_exists};
use crate::modules::session_handoff::{is_tool_echo, unescape_html};
use crate::modules::variant::WbVariant;

const MAX_LINES: usize = 120_000;
const MAX_SCAN_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PARSE_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_USER_CHARS: usize = 8_000;
const MAX_ASSISTANT_CHARS: usize = 16_000;
const MAX_FILES_SHOWN: usize = 200;
const MAX_TOOLS_SHOWN: usize = 10;
const MAX_SUMMARY_CHARS: usize = 72;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnSummary {
    /// 轮次序号（从 1 开始，按正文顺序递增；无用户消息的前序活动组排在最前也占一个序号）。
    pub index: usize,
    pub has_user_message: bool,
    pub user_text: String,
    /// 一行摘要：用户本轮核心意图（单行压缩、去首尾空白、最多 72 字）。
    pub summary: String,
    pub assistant_text: String,
    pub assistant_truncated: bool,
    /// 步数 = 本轮工具调用次数 + 助手回复条数。
    pub steps: usize,
    pub tool_calls: usize,
    pub commands: usize,
    /// 本轮去重后的改动文件路径（最多展示 200 条，完整数量看 `files_changed_total`）。
    pub files_changed: Vec<String>,
    pub files_changed_total: usize,
    pub tools_used: Vec<String>,
    pub failures: usize,
    pub started_at: i64,
    pub ended_at: i64,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTranscriptReport {
    pub session_id: String,
    pub variant: String,
    pub title: String,
    pub cwd: String,
    pub path: String,
    pub file_bytes: u64,
    pub scanned_bytes: u64,
    pub bad_lines: usize,
    pub skipped_large_lines: usize,
    pub truncated: bool,
    pub turn_count: usize,
    pub total_tool_calls: usize,
    pub total_commands: usize,
    pub total_files_changed: usize,
    pub total_failures: usize,
    pub turns: Vec<TurnSummary>,
}

/// 会话 id 只允许安全文件名片段（字母数字、`-`、`_`），从根上杜绝 `../` 路径穿越。
pub(crate) fn is_safe_session_id(raw: &str) -> bool {
    let s = raw.trim();
    !s.is_empty()
        && s.len() <= 64
        && s != "."
        && s != ".."
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn now_ts_ms(v: &serde_json::Value) -> Option<i64> {
    let raw = v.get("timestamp").and_then(|t| {
        t.as_i64()
            .or_else(|| t.as_f64().map(|f| f as i64))
            .or_else(|| t.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    })?;
    if raw <= 0 {
        return None;
    }
    Some(if raw < 10_000_000_000 {
        raw * 1000
    } else {
        raw
    })
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let kept: String = text.chars().take(max_chars).collect();
    format!("{kept}…（已截断）")
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 提取并清洗用户消息：去掉注入块与 HTML 实体；有 `<user_query>` 时解包取真实提问。
/// 返回空串表示这是工具回报 / 斜杠命令回显 / 系统通知，**不应当作新的一轮用户提问**。
const INJECTED_TAGS: [&str; 12] = [
    "system-reminder",
    "user_info",
    "identity_context",
    "project_context",
    "working_memory_content",
    "available_skills",
    "craft_mode",
    "additional-data",
    "current-expert",
    "connector-status",
    "panel_tabs",
    "result_presentation",
];

/// 按标签区间精确删除 `<tag ...>...</tag>`（只删标签与内容区间，不删相邻真实文字）。
/// 与简报里的按词过滤不同，这里会保留 `a < b`、紧贴标签的中文首词等合法内容。
fn strip_tag_spans(text: &str, tag: &str) -> String {
    let mut out = text.to_string();
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    while let Some(start) = out.find(&open_prefix) {
        let after = &out[start..];
        let Some(open_end_rel) = after.find('>') else {
            out.truncate(start);
            break;
        };
        let content_start = start + open_end_rel + 1;
        let Some(close_rel) = out[content_start..].find(&close_tag) else {
            out.truncate(start);
            break;
        };
        let end = content_start + close_rel + close_tag.len();
        out.replace_range(start..end, " ");
    }
    out
}

fn strip_known_injections(text: &str) -> String {
    let mut out = text.to_string();
    for tag in INJECTED_TAGS {
        out = strip_tag_spans(&out, tag);
    }
    out
}

pub(crate) fn clean_user_prompt(raw: &str) -> String {
    // 顺序：先去原始注入块（避免把用户转义文本里的 <system-reminder> 字样当真注入），
    // 解包 <user_query> 后再清一次内部注入，最后反转义 HTML 实体。
    let cleaned = strip_known_injections(raw);
    let unwrapped = extract_user_query(&cleaned);
    let inner_clean = strip_known_injections(&unwrapped);
    let text = unescape_html(&inner_clean).trim().to_string();
    let text = text.as_str();
    if text.is_empty() || is_tool_echo(text) {
        return String::new();
    }
    let lower = text.to_ascii_lowercase();
    const NON_USER_PREFIXES: [&str; 6] = [
        "<command-name>",
        "<command-message>",
        "<command-args>",
        "<local-command-stdout>",
        "<task-notification>",
        "<system-reminder>",
    ];
    if NON_USER_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return String::new();
    }
    text.to_string()
}

fn extract_user_query(text: &str) -> String {
    if !text.contains("<user_query") {
        return text.to_string();
    }
    let mut parts: Vec<&str> = Vec::new();
    let mut rest = text;
    while let Some(open_start) = rest.find("<user_query") {
        let after_open = &rest[open_start..];
        let Some(tag_end) = after_open.find('>') else {
            break;
        };
        let content_start = open_start + tag_end + 1;
        let Some(close_rel) = rest[content_start..].find("</user_query>") else {
            parts.push(&rest[content_start..]);
            return parts.join("\n");
        };
        let content_end = content_start + close_rel;
        parts.push(&rest[content_start..content_end]);
        rest = &rest[content_end + "</user_query>".len()..];
    }
    if parts.is_empty() {
        text.to_string()
    } else {
        parts.join("\n")
    }
}

fn extract_text_content(content: Option<&serde_json::Value>) -> String {
    match content {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(items)) => {
            let mut out = Vec::new();
            for item in items {
                if let Some(obj) = item.as_object() {
                    let kind = obj.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    if kind.is_empty() || kind == "text" || kind == "input_text" {
                        if let Some(t) = obj.get("text").and_then(|t| t.as_str()) {
                            if !t.trim().is_empty() {
                                out.push(t);
                            }
                        }
                    }
                }
            }
            out.join("\n")
        }
        _ => String::new(),
    }
}

fn message_role_and_text(d: &serde_json::Value) -> Option<(&str, String)> {
    if d.get("type").and_then(|t| t.as_str()) != Some("message") {
        return None;
    }
    let text = extract_text_content(d.get("content"));
    if text.trim().is_empty() {
        return None;
    }
    let role = d.get("role").and_then(|r| r.as_str()).or_else(|| {
        d.get("message")
            .and_then(|m| m.get("role"))
            .and_then(|r| r.as_str())
    });
    match role {
        Some("user") => Some(("user", text)),
        Some("assistant") => Some(("assistant", text)),
        None => {
            if text.contains("<user_query>") {
                Some(("user", text))
            } else {
                Some(("assistant", text))
            }
        }
        _ => None,
    }
}

fn is_command_tool(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(
        n.as_str(),
        "bash"
            | "shell"
            | "powershell"
            | "cmd"
            | "terminal"
            | "executecommand"
            | "execute_command"
            | "run_command"
    ) || n.contains("powershell")
        || n.ends_with("_bash")
}

fn is_file_mutating_tool(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(
        n.as_str(),
        "edit"
            | "write"
            | "multiedit"
            | "multi_edit"
            | "notebookedit"
            | "notebook_edit"
            | "apply_patch"
            | "patch"
            | "createfile"
            | "create_file"
            | "replaceinfile"
            | "replace_in_file"
            | "write_to_file"
    ) || n.contains("edit")
        || n.contains("replace_in_")
        || n.starts_with("write_")
}

fn collect_changed_paths(
    name: &str,
    args: &serde_json::Value,
    turn_out: &mut BTreeSet<String>,
    all_out: &mut BTreeSet<String>,
) {
    if !is_file_mutating_tool(name) {
        return;
    }
    let parsed_storage;
    let obj_val = match args {
        serde_json::Value::Object(_) => args,
        serde_json::Value::String(s) if s.len() <= 8 * 1024 * 1024 => {
            parsed_storage = match serde_json::from_str::<serde_json::Value>(s) {
                Ok(v) => v,
                Err(_) => return,
            };
            &parsed_storage
        }
        _ => return,
    };
    for key in ["file_path", "filePath", "notebook_path", "path"] {
        if let Some(p) = obj_val.get(key).and_then(|v| v.as_str()) {
            let p = p.trim();
            if !p.is_empty() {
                turn_out.insert(p.to_string());
                all_out.insert(p.to_string());
            }
        }
    }
}

/// 工具结果失败判定：对齐 WorkBuddy 实际格式（`status` / `is_error` / `output.error` /
/// 文本尾部 `Exit Code: N`），不对普通文本里出现的 "error" 单词误报红点。
pub(crate) fn is_failed_tool_result(d: &serde_json::Value) -> bool {
    let status = d
        .get("status")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if status == "failed" || status == "error" {
        return true;
    }
    for key in ["is_error", "isError"] {
        if d.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
            || d.get("output")
                .and_then(|o| o.get(key))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        {
            return true;
        }
    }
    if let Some(err) = d.get("output").and_then(|o| o.get("error")) {
        match err {
            serde_json::Value::Null => {}
            serde_json::Value::Bool(b) if !b => {}
            serde_json::Value::String(s) if s.trim().is_empty() => {}
            _ => return true,
        }
    }
    let text = match d.get("output") {
        Some(serde_json::Value::String(s)) => s.as_str().to_string(),
        Some(o) => o
            .get("text")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string(),
        None => String::new(),
    };
    let low = text.to_ascii_lowercase();
    let needle = "exit code: ";
    let mut rest = low.as_str();
    let mut last_code: Option<i64> = None;
    while let Some(pos) = rest.find(needle) {
        let digits: String = rest[pos + needle.len()..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if !digits.is_empty() {
            last_code = digits.parse::<i64>().ok();
        }
        rest = &rest[pos + needle.len()..];
    }
    last_code.is_some_and(|code| code != 0)
}

struct TurnBuilder {
    has_user_message: bool,
    user_parts: Vec<String>,
    assistant_parts: Vec<String>,
    assistant_chars: usize,
    assistant_truncated: bool,
    steps: usize,
    tool_calls: usize,
    commands: usize,
    paths: BTreeSet<String>,
    tool_counts: BTreeMap<String, usize>,
    failures: usize,
    started_at: i64,
    ended_at: i64,
}

impl TurnBuilder {
    fn new(has_user_message: bool, ts: i64) -> Self {
        Self {
            has_user_message,
            user_parts: Vec::new(),
            assistant_parts: Vec::new(),
            assistant_chars: 0,
            assistant_truncated: false,
            steps: 0,
            tool_calls: 0,
            commands: 0,
            paths: BTreeSet::new(),
            tool_counts: BTreeMap::new(),
            failures: 0,
            started_at: ts,
            ended_at: ts,
        }
    }

    fn touch(&mut self, ts: i64) {
        if ts > 0 {
            if self.started_at <= 0 || ts < self.started_at {
                self.started_at = ts;
            }
            if ts > self.ended_at {
                self.ended_at = ts;
            }
        }
    }

    fn finish(self, index: usize) -> TurnSummary {
        let raw_user = self.user_parts.join("\n");
        let user_text = clip_chars(&raw_user, MAX_USER_CHARS);
        let assistant_text = if self.assistant_truncated {
            format!("{}…（已截断）", self.assistant_parts.join("\n\n"))
        } else {
            self.assistant_parts.join("\n\n")
        };
        let summary_source = one_line(&raw_user);
        let summary = if summary_source.is_empty() {
            "（用户提问前的工具/助手活动）".to_string()
        } else {
            clip_chars(&summary_source, MAX_SUMMARY_CHARS)
        };
        let mut tools_sorted: Vec<(String, usize)> = self.tool_counts.into_iter().collect();
        tools_sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let tools_used: Vec<String> = tools_sorted
            .into_iter()
            .take(MAX_TOOLS_SHOWN)
            .map(|(name, _)| name)
            .collect();
        let files_changed_total = self.paths.len();
        let files_changed: Vec<String> = self.paths.into_iter().take(MAX_FILES_SHOWN).collect();
        TurnSummary {
            index,
            has_user_message: self.has_user_message,
            user_text,
            summary,
            assistant_text,
            assistant_truncated: self.assistant_truncated,
            steps: self.steps,
            tool_calls: self.tool_calls,
            commands: self.commands,
            files_changed,
            files_changed_total,
            tools_used,
            failures: self.failures,
            started_at: self.started_at,
            ended_at: self.ended_at,
            duration_ms: if self.ended_at > self.started_at {
                self.ended_at - self.started_at
            } else {
                0
            },
        }
    }
}

fn append_assistant_text(b: &mut TurnBuilder, text: &str, ts: i64) {
    let cleaned = unescape_html(&strip_known_injections(text));
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return;
    }
    if b.assistant_chars >= MAX_ASSISTANT_CHARS {
        b.assistant_truncated = true;
    } else {
        let remaining = MAX_ASSISTANT_CHARS - b.assistant_chars;
        if trimmed.chars().count() > remaining {
            b.assistant_parts
                .push(trimmed.chars().take(remaining).collect::<String>());
            b.assistant_chars = MAX_ASSISTANT_CHARS;
            b.assistant_truncated = true;
        } else {
            b.assistant_chars += trimmed.chars().count();
            b.assistant_parts.push(trimmed.to_string());
        }
    }
    b.steps += 1;
    b.touch(ts);
}

fn parse_transcript_lines<R: Read>(reader: R) -> (Vec<TurnSummary>, ParseStats) {
    let mut reader = BufReader::new(reader);
    let mut turns: Vec<TurnSummary> = Vec::new();
    let mut current: Option<TurnBuilder> = None;
    let mut all_paths: BTreeSet<String> = BTreeSet::new();
    let mut stats = ParseStats::default();
    let mut raw_line: Vec<u8> = Vec::new();

    loop {
        raw_line.clear();
        let n = match reader.read_until(b'\n', &mut raw_line) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        stats.line_count += 1;
        stats.scanned_bytes = stats.scanned_bytes.saturating_add(n as u64);
        if stats.line_count > MAX_LINES || stats.scanned_bytes > MAX_SCAN_BYTES {
            stats.truncated = true;
            break;
        }
        if raw_line.len() > MAX_PARSE_LINE_BYTES {
            stats.skipped_large_lines += 1;
            continue;
        }
        let text = String::from_utf8_lossy(&raw_line);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let d: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                stats.bad_lines += 1;
                continue;
            }
        };
        let ts = now_ts_ms(&d).unwrap_or_else(|| current.as_ref().map(|c| c.ended_at).unwrap_or(0));
        if stats.fallback_cwd.is_empty() {
            if let Some(c) = d.get("cwd").and_then(|v| v.as_str()).map(str::trim) {
                if !c.is_empty() {
                    stats.fallback_cwd = c.to_string();
                }
            }
        }

        if let Some((role, content)) = message_role_and_text(&d) {
            if role == "user" {
                let prompt = clean_user_prompt(&content);
                if !prompt.is_empty() {
                    if let Some(prev) = current.take() {
                        turns.push(prev.finish(turns.len() + 1));
                    }
                    let mut b = TurnBuilder::new(true, ts);
                    b.user_parts.push(prompt);
                    current = Some(b);
                } else if let Some(b) = current.as_mut() {
                    // 工具回显类 user 行不开启新轮，只更新本轮时间范围。
                    b.touch(ts);
                }
            } else {
                let b = current.get_or_insert_with(|| TurnBuilder::new(false, ts));
                append_assistant_text(b, &content, ts);
            }
            continue;
        }

        match d.get("type").and_then(|t| t.as_str()) {
            Some("function_call") => {
                let b = current.get_or_insert_with(|| TurnBuilder::new(false, ts));
                b.tool_calls += 1;
                b.steps += 1;
                let name = d.get("name").and_then(|v| v.as_str()).unwrap_or("unknown");
                *b.tool_counts.entry(name.to_string()).or_insert(0) += 1;
                if is_command_tool(name) {
                    b.commands += 1;
                }
                if let Some(args) = d.get("arguments") {
                    collect_changed_paths(name, args, &mut b.paths, &mut all_paths);
                }
                b.touch(ts);
            }
            Some("function_call_result") => {
                if let Some(b) = current.as_mut() {
                    if is_failed_tool_result(&d) {
                        b.failures += 1;
                    }
                    b.touch(ts);
                }
            }
            Some("reasoning") => {
                if let Some(b) = current.as_mut() {
                    b.touch(ts);
                }
            }
            _ => {}
        }
    }

    if let Some(prev) = current {
        turns.push(prev.finish(turns.len() + 1));
    }
    stats.all_files_changed = all_paths.len();
    (turns, stats)
}

#[derive(Default)]
struct ParseStats {
    line_count: usize,
    scanned_bytes: u64,
    bad_lines: usize,
    skipped_large_lines: usize,
    truncated: bool,
    all_files_changed: usize,
    fallback_cwd: String,
}

fn find_body_path(projects: &Path, session_id: &str) -> Option<PathBuf> {
    let file_name = format!("{session_id}.jsonl");
    let direct = projects.join(&file_name);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = std::fs::read_dir(projects).ok()?;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        // 不跟随符号链接目录，避免扫到 projects 之外的重复树或环路。
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let candidate = entry.path().join(&file_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn read_session_row(data_root: &Path, session_id: &str) -> Option<(String, String)> {
    let db = data_root.join("workbuddy.db");
    let conn = open_db(&db, true)?;
    if !table_exists(&conn, "sessions") {
        return None;
    }
    conn.query_row(
        "SELECT COALESCE(NULLIF(TRIM(COALESCE(custom_title, '')), ''), COALESCE(title, '')), COALESCE(cwd, '') \
         FROM sessions WHERE id = ?1 LIMIT 1",
        rusqlite::params![session_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )
    .ok()
}

pub fn get_session_transcript(
    variant: WbVariant,
    session_id: &str,
) -> Result<SessionTranscriptReport, String> {
    read_transcript_at(&variant.data_root(), variant, session_id)
}

fn read_transcript_at(
    data_root: &Path,
    variant: WbVariant,
    session_id: &str,
) -> Result<SessionTranscriptReport, String> {
    if !is_safe_session_id(session_id) {
        return Err("会话 id 格式不合法".to_string());
    }
    let projects = data_root.join("projects");
    let path = find_body_path(&projects, session_id)
        .ok_or_else(|| format!("未找到会话 {session_id} 的正文文件（可能已移动或本机无正文）"))?;
    let file = std::fs::File::open(&path).map_err(|e| format!("打开会话正文失败：{e}"))?;
    let file_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    let (turns, stats) = parse_transcript_lines(file);
    let (db_title, db_cwd) = read_session_row(data_root, session_id).unwrap_or_default();
    let short = session_id.get(..8).unwrap_or(session_id);
    let title = if db_title.trim().is_empty() {
        format!("会话 {short}…")
    } else {
        db_title
    };
    let cwd = if db_cwd.trim().is_empty() {
        stats.fallback_cwd.clone()
    } else {
        db_cwd
    };
    Ok(SessionTranscriptReport {
        session_id: session_id.to_string(),
        variant: variant.as_str().to_string(),
        title,
        cwd,
        path: path.to_string_lossy().into_owned(),
        file_bytes,
        scanned_bytes: stats.scanned_bytes,
        bad_lines: stats.bad_lines,
        skipped_large_lines: stats.skipped_large_lines,
        truncated: stats.truncated,
        turn_count: turns.len(),
        total_tool_calls: turns.iter().map(|t| t.tool_calls).sum(),
        total_commands: turns.iter().map(|t| t.commands).sum(),
        total_files_changed: stats.all_files_changed,
        total_failures: turns.iter().map(|t| t.failures).sum(),
        turns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const SID: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    struct Fixture {
        root: PathBuf,
    }

    fn fixture(tag: &str) -> Fixture {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "wb-transcript-test-{}-{tag}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("projects").join("ws-a")).expect("创建测试目录");
        Fixture { root }
    }

    impl Fixture {
        fn write_lines(&self, values: &[Value]) {
            let mut text = String::new();
            for v in values {
                text.push_str(&v.to_string());
                text.push('\n');
            }
            std::fs::write(self.ws_dir().join(format!("{SID}.jsonl")), text).expect("写测试正文");
        }
        fn ws_dir(&self) -> PathBuf {
            self.root.join("projects").join("ws-a")
        }
        fn cleanup(self) {
            drop(std::fs::remove_dir_all(&self.root));
        }
    }

    fn user_line(text: &str, ts: i64) -> Value {
        json!({"type":"message","role":"user","timestamp":ts,"cwd":"D:/proj",
            "content":[{"type":"input_text","text":text}]})
    }

    fn assistant_line(text: &str, ts: i64) -> Value {
        json!({"type":"message","role":"assistant","timestamp":ts,"cwd":"D:/proj",
            "content":[{"type":"text","text":text}]})
    }

    fn call_line(name: &str, args: &str, ts: i64) -> Value {
        json!({"type":"function_call","name":name,"arguments":args,"timestamp":ts,"cwd":"D:/proj"})
    }

    fn result_line(name: &str, text: &str, ts: i64) -> Value {
        json!({"type":"function_call_result","name":name,"status":"completed","timestamp":ts,
            "output":{"type":"text","text":text}})
    }

    #[test]
    fn session_id_guard_blocks_path_traversal() {
        assert!(is_safe_session_id(SID));
        assert!(!is_safe_session_id("../../etc/passwd"));
        assert!(!is_safe_session_id("a/b"));
        assert!(!is_safe_session_id(".."));
        let fx = fixture("traversal");
        assert!(read_transcript_at(&fx.root, WbVariant::Cn, "../../outside").is_err());
        fx.cleanup();
    }

    #[test]
    fn groups_turns_and_computes_summary_metrics() {
        let fx = fixture("metrics");
        let base = 1_800_000_000_000i64;
        fx.write_lines(&[
            user_line("<system-reminder>忽略注入</system-reminder><user_query>修复登录失败 &amp; 超时</user_query>", base),
            assistant_line("我先定位问题", base + 1_000),
            call_line("Bash", r#"{"command":"cargo test"}"#, base + 2_000),
            result_line("Bash", "Command: cargo test\nStdout: fail\nExit Code: 101", base + 5_000),
            call_line("Edit", r#"{"file_path":"src/auth.rs","old_string":"a","new_string":"b"}"#, base + 6_000),
            result_line("Bash", "ok\nExit Code: 0", base + 7_000),
            user_line("很好，继续补测试", base + 10_000),
            call_line("MultiEdit", r#"{"file_path":"src/auth_test.rs"}"#, base + 11_000),
            assistant_line("已补齐测试", base + 12_000),
        ]);
        let report = read_transcript_at(&fx.root, WbVariant::Cn, SID).expect("解析成功");
        assert_eq!(report.turn_count, 2);
        assert_eq!(report.total_tool_calls, 3);
        assert_eq!(report.total_commands, 1);
        assert_eq!(report.total_failures, 1);
        assert_eq!(report.total_files_changed, 2);
        assert_eq!(report.bad_lines, 0);

        let t1 = &report.turns[0];
        assert!(t1.has_user_message);
        assert_eq!(t1.user_text, "修复登录失败 & 超时");
        assert_eq!(t1.summary, "修复登录失败 & 超时");
        assert_eq!(t1.tool_calls, 2);
        assert_eq!(t1.steps, 3, "2 次工具调用 + 1 条助手回复 = 3 步");
        assert_eq!(t1.commands, 1);
        assert_eq!(t1.failures, 1);
        assert_eq!(t1.files_changed, vec!["src/auth.rs"]);
        assert_eq!(t1.duration_ms, 7_000);

        let t2 = &report.turns[1];
        assert_eq!(t2.user_text, "很好，继续补测试");
        assert_eq!(t2.files_changed, vec!["src/auth_test.rs"]);
        fx.cleanup();
    }

    #[test]
    fn tool_echo_and_slash_command_users_do_not_start_turns() {
        let fx = fixture("echo");
        let base = 1_800_000_000_000i64;
        // 首条用户之前的前序工具活动单独归为一组（has_user_message=false），随后用户开新一轮。
        fx.write_lines(&[
            call_line("Read", r#"{"file_path":"README.md"}"#, base),
            user_line("command \"ls\" completed with exit code 0", base + 1_000),
            user_line(
                "<local-command-stdout>ok</local-command-stdout>",
                base + 2_000,
            ),
            user_line("真正的问题", base + 3_000),
            user_line("command \"ps\" completed with exit code 0", base + 4_000),
            assistant_line("这是本轮回答", base + 5_000),
        ]);
        let report = read_transcript_at(&fx.root, WbVariant::Cn, SID).expect("解析成功");
        assert_eq!(report.turn_count, 2);
        assert!(!report.turns[0].has_user_message);
        assert!(report.turns[1].has_user_message);
        assert_eq!(report.turns[1].user_text, "真正的问题");
        assert_eq!(report.turns[1].assistant_text, "这是本轮回答");
        // 代码比较符 a < b 中的尖括号不应被当作标签误删。
        assert_eq!(
            clean_user_prompt("<user_query>判断 a < b 是否成立</user_query>"),
            "判断 a < b 是否成立"
        );
        assert_eq!(report.total_files_changed, 0, "Read 工具不算修改文件");
        fx.cleanup();
    }

    #[test]
    fn bad_json_and_huge_line_are_skipped_and_reported() {
        let fx = fixture("bad-line");
        let base = 1_800_000_000_000i64;
        let mut raw = String::new();
        raw.push_str("{broken json line\n");
        raw.push_str(&user_line("有效提问", base).to_string());
        raw.push('\n');
        raw.push_str(&format!("\"{}\"\n", "x".repeat(MAX_PARSE_LINE_BYTES + 16)));
        raw.push_str(&assistant_line("有效回答", base + 100).to_string());
        raw.push('\n');
        std::fs::write(fx.ws_dir().join(format!("{SID}.jsonl")), raw).expect("写文件");
        let report = read_transcript_at(&fx.root, WbVariant::Cn, SID).expect("坏行不应导致失败");
        assert_eq!(report.bad_lines, 1);
        assert_eq!(report.skipped_large_lines, 1);
        assert_eq!(report.turn_count, 1);
        assert_eq!(report.turns[0].assistant_text, "有效回答");
        fx.cleanup();
    }

    #[test]
    fn long_user_and_assistant_text_are_bounded() {
        let fx = fixture("clip");
        let base = 1_800_000_000_000i64;
        fx.write_lines(&[
            user_line(&"问".repeat(MAX_USER_CHARS + 500), base),
            assistant_line(&"答".repeat(MAX_ASSISTANT_CHARS + 500), base + 1_000),
        ]);
        let report = read_transcript_at(&fx.root, WbVariant::Cn, SID).expect("解析成功");
        let t = &report.turns[0];
        assert!(t.user_text.chars().count() <= MAX_USER_CHARS + 10);
        assert!(t.assistant_text.chars().count() <= MAX_ASSISTANT_CHARS + 10);
        assert!(t.assistant_truncated);
        fx.cleanup();
    }

    #[test]
    fn pre_mutation_tools_and_snake_case_tools_classified() {
        assert!(is_file_mutating_tool("replace_in_file"));
        assert!(is_file_mutating_tool("Write"));
        assert!(!is_file_mutating_tool("Read"));
        assert!(!is_file_mutating_tool("Grep"));
        assert!(is_command_tool("Bash"));
        assert!(is_command_tool("PowerShell"));
        assert!(!is_command_tool("Edit"));
        assert!(is_failed_tool_result(
            &json!({"status":"completed","output":{"text":"Exit Code: 127"}})
        ));
        assert!(!is_failed_tool_result(
            &json!({"status":"completed","output":{"text":"error 字样但 Exit Code: 0"}})
        ));
        assert!(is_failed_tool_result(&json!({"status":"failed"})));
    }

    #[test]
    fn missing_body_and_db_title_lookup() {
        let fx = fixture("db-title");
        assert!(read_transcript_at(&fx.root, WbVariant::Cn, SID).is_err());
        fx.write_lines(&[user_line("来自正文的 cwd 测试", 1_800_000_000_000)]);
        let db = rusqlite::Connection::open(fx.root.join("workbuddy.db")).expect("建测试库");
        db.execute(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT, custom_title TEXT, cwd TEXT)",
            [],
        )
        .expect("建表");
        db.execute(
            "INSERT INTO sessions (id, title, custom_title, cwd) VALUES (?1, '默认标题', '自定义标题', 'D:/custom-dir')",
            rusqlite::params![SID],
        )
        .expect("插入");
        drop(db);
        let report = read_transcript_at(&fx.root, WbVariant::Cn, SID).expect("解析成功");
        assert_eq!(report.title, "自定义标题");
        assert_eq!(report.cwd, "D:/custom-dir");
        fx.cleanup();
    }
}
