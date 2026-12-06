//! 「轻量接续」的正文截断：把冗余副本压成「最近 N 行」，保留 1 份完整。
//!
//! 为什么需要：本机 18 个号都是主账号，同一段对话被逐个账号复制（单份可达 915 MB /
//! 87,671 行）。客户端**不会**从云端拉回缺失正文（已实测否证），所以不能删；
//! 但也没必要每个账号都存 900 MB 历史——每个账号需要的是「接着聊」的近期上下文。
//!
//! 安全设计（缺一不可）：
//! 1. **执行前先备份原件**到 `~/.wb-switch/trim-backups/<ts>-<uuid>/`，manifest 记两侧 sha256；
//! 2. 写入走临时文件 + rename（原子），不会留下半份；
//! 3. 回滚时若目标文件已被继续对话写过（哈希与截断后不符），**拒绝覆盖**并如实报告，
//!    避免把新消息冲掉；
//! 4. 每组件只保留 1 份完整（内容最新那份），其余截断——深度历史仍在那一份里。

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::session::SessionPaths;
use super::session_link::{self, MemberState};
use crate::modules::variant::WbVariant;

const MANIFEST_NAME: &str = "manifest.json";

/// 「近期仍在写」的时间窗：组内任一成员正文在这个窗口内被改过，就认为该对话正在使用。
///
/// 为什么按时间窗而不是「当前会话 id」：本工具看不到客户端此刻聚焦哪个会话，
/// 但能看到文件 mtime。用时间窗能同时挡住「当前对话」和「刚切走还在同步的对话」，
/// 且窗口过后自动恢复可截断，不需要人工解除。
const ACTIVE_WRITE_WINDOW_SECS: u64 = 15 * 60;

/// 一个成员的截断计划/结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrimEntry {
    pub session_id: String,
    pub uid: String,
    /// 是否为该组保留的完整副本（不截断）。
    pub kept_full: bool,
    /// 原路径。
    pub path: String,
    pub before_bytes: u64,
    /// 截断后字节数（`kept_full` 时等于 `before_bytes`）。
    pub after_bytes: u64,
    /// 截断后内容 sha256（回滚时据此判断文件是否被改过）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_sha256: Option<String>,
    /// 已备份的原件文件名（备份目录内）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_file: Option<String>,
    /// 跳过原因（成员无正文等）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    /// 操作序号：回滚按它**倒序**执行（后发生的先撤销）。
    /// 旧清单没有这个字段，回滚退化为「按数组倒序」，故用 Option + default 兼容。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<usize>,
    /// 操作类型：`keep` / `trim` / `skip`，仅供人工审查，不参与逻辑。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
    /// 正文**末条记录**的时间戳（毫秒）。分叉判定用它比大小，
    /// 比 mtime 可靠：mtime 会被复制/搬移改掉，末条记录时间是内容事实。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_timestamp: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrimManifest {
    pub version: u32,
    pub variant: String,
    pub group_id: String,
    pub keep_lines: usize,
    pub created_ms: u64,
    pub entries: Vec<TrimEntry>,
}

/// 计划：只算不写。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrimPlan {
    pub variant: String,
    pub group_id: String,
    pub title: String,
    /// 保留的用户轮次数（字段名沿用 keepLines 以兼容已有清单）。
    pub keep_lines: usize,
    /// 行数上限（0 = 不限制）。
    pub max_lines: usize,
    pub members: usize,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub freed_bytes: u64,
    pub to_trim: usize,
    /// 分叉提示：成员截断后的体积差异过大，说明它们**不是同一段对话**，
    /// 截断丢的会是各分支独有的历史（而不是重复副本）。非空时执行会被拒绝。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub divergent_hint: Option<String>,
    pub entries: Vec<TrimEntry>,
    pub advice: String,
}

/// 执行结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrimOutcome {
    pub dir: String,
    pub trimmed: usize,
    pub freed_bytes: u64,
    pub kept_full: usize,
    pub skipped: usize,
    /// 因正文变化而清除的配对基线数（避免下次同步把截断误判成 ahead）。
    pub baselines_reset: usize,
    pub advice: String,
}

/// 回滚结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreTrimOutcome {
    pub restored: usize,
    /// 截断后又被继续写过（哈希不符）而未覆盖的条数。
    pub changed_on_disk: usize,
    pub missing_backup: usize,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 读文件尾部 `lines` 行的字节数并返回这些行的原始字节（保持行完整）。
fn read_tail_lines(path: &Path, lines: usize) -> Result<(Vec<u8>, u64), String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("打开正文失败：{e}"))?;
    let size = file
        .metadata()
        .map_err(|e| format!("读取正文体积失败：{e}"))?
        .len();
    if lines == 0 {
        return Ok((Vec::new(), size));
    }
    // 从尾部按块回读，直到凑够 lines+1 个换行（多要一个用于切分）。
    let mut chunk = 1usize << 20;
    loop {
        let take = chunk.min(size as usize);
        let start = size - take as u64;
        let mut buf = vec![0u8; take];
        file.seek(SeekFrom::Start(start))
            .map_err(|e| format!("定位正文失败：{e}"))?;
        file.read_exact(&mut buf)
            .map_err(|e| format!("读取正文失败：{e}"))?;
        let newlines = buf.iter().filter(|b| **b == b'\n').count();
        if start == 0 || newlines > lines {
            let mut parts: Vec<&[u8]> = buf.split(|b| *b == b'\n').collect();
            // 末尾换行会切出空段，去掉它再取最后 lines 段。
            if parts.last().map(|p| p.is_empty()).unwrap_or(false) {
                parts.pop();
            }
            let begin = parts.len().saturating_sub(lines);
            let mut out: Vec<u8> = Vec::new();
            for part in &parts[begin..] {
                out.extend_from_slice(part);
                out.push(b'\n');
            }
            return Ok((out, size));
        }
        chunk = chunk.saturating_mul(2);
    }
}

/// 截断策略：优先按「最近 N 轮用户消息」切，`max_lines` 再兜一个上限。
///
/// 为什么不能只按行数：实测一段对话尾部 100 行里 68 行是 function_call / result，
/// 只有 1 条 user 消息——那是「一个巨大 agent 回合的尾巴」，拿它接续等于没有上下文。
/// 按用户轮次切，起点落在 user 消息上，接续才有意义。
#[derive(Debug, Clone, Copy)]
pub struct TrimPolicy {
    /// 保留最近几轮用户消息；`0` 表示**纯行数模式**（需同时给 `max_lines`）。
    pub turns: usize,
    /// 行数上限；0 表示不限制。
    pub max_lines: usize,
}

impl Default for TrimPolicy {
    fn default() -> Self {
        Self {
            turns: 3,
            max_lines: 0,
        }
    }
}

/// 判断一行是否是「用户消息」——解析确认，避免正文里出现 `"role":"user"` 字样误判。
fn is_user_message_line(line: &str) -> bool {
    if !line.contains("\"role\":\"user\"") {
        return false;
    }
    match serde_json::from_str::<serde_json::Value>(line) {
        Ok(value) => {
            value.get("type").and_then(|v| v.as_str()) == Some("message")
                && value.get("role").and_then(|v| v.as_str()) == Some("user")
        }
        Err(_) => false,
    }
}

/// 从尾部回读，定位「最近 `turns` 轮用户消息」的起点，返回这些行的字节。
///
/// 回读按块增长（900 MB 文件也只读尾部附近）；`max_lines` 会进一步把起点往后推。
/// 读正文最后一条非空记录的时间戳（毫秒）。
///
/// 只读文件尾部 64 KB：会话正文是追加写的，末条记录一定在末尾。
/// 取不到（坏行/无 timestamp 字段）时返回 None——调用方退化为原有判定，不猜。
fn last_record_timestamp(path: &Path) -> Option<i64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let window = 64 * 1024u64;
    let start = size.saturating_sub(window);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer).ok()?;
    let text = String::from_utf8_lossy(&buffer);
    for line in text.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        // 常见字段名：timestamp / createdAt / created_at，值可能是毫秒数或 ISO 字符串。
        for key in ["timestamp", "createdAt", "created_at"] {
            if let Some(raw) = value.get(key) {
                if let Some(ms) = raw.as_i64() {
                    return Some(ms);
                }
                if let Some(text) = raw.as_str() {
                    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(text) {
                        return Some(dt.timestamp_millis());
                    }
                }
            }
        }
        // 末条记录没有时间戳就不再往下翻：更早的记录不可能是「末行时间」。
        break;
    }
    None
}

pub(crate) fn read_tail_by_turns(
    path: &Path,
    policy: TrimPolicy,
) -> Result<(Vec<u8>, u64), String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("打开正文失败：{e}"))?;
    let size = file
        .metadata()
        .map_err(|e| format!("读取正文体积失败：{e}"))?
        .len();
    if policy.turns == 0 {
        if policy.max_lines == 0 {
            return Err("截断策略为空：turn 与 line 上限不能同时为 0".to_string());
        }
        return read_tail_lines(path, policy.max_lines);
    }
    let turns = policy.turns;
    let mut chunk = 1usize << 20;
    loop {
        let take = chunk.min(size as usize);
        let start = size - take as u64;
        let mut buf = vec![0u8; take];
        file.seek(SeekFrom::Start(start))
            .map_err(|e| format!("定位正文失败：{e}"))?;
        file.read_exact(&mut buf)
            .map_err(|e| format!("读取正文失败：{e}"))?;
        let text = String::from_utf8_lossy(&buf);
        let mut lines: Vec<&str> = text.split('\n').collect();
        // 文件末尾的换行会切出空段
        if lines.last() == Some(&"") {
            lines.pop();
        }
        // 从后往前数用户消息；块内不足则继续往前读。
        let mut seen = 0usize;
        let mut start_in_buf: Option<usize> = None;
        for index in (0..lines.len()).rev() {
            if is_user_message_line(lines[index]) {
                seen += 1;
                if seen == turns {
                    start_in_buf = Some(index);
                    break;
                }
            }
        }
        // 还有 `max_lines` 上限：取更靠后的起点。
        let line_cap_start = if policy.max_lines > 0 && lines.len() > policy.max_lines {
            Some(lines.len() - policy.max_lines)
        } else {
            None
        };
        let chosen = match (start_in_buf, line_cap_start) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let can_finish = start_in_buf.is_some() || start == 0;
        if let (true, Some(index)) = (can_finish, chosen) {
            let mut out = String::new();
            for line in &lines[index..] {
                out.push_str(line);
                out.push('\n');
            }
            return Ok((out.into_bytes(), size));
        }
        if start == 0 {
            // 全文都没有足够的用户消息：返回整个文件（调用方判定「无需截断」）。
            return Ok((
                std::fs::read(path).map_err(|e| format!("读取正文失败：{e}"))?,
                size,
            ));
        }
        chunk = chunk.saturating_mul(2);
    }
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// 「内容有多新」的判据：**客户端维护的 `sessions.updated_at`**，读不到才退回文件 mtime。
///
/// 为什么不能用文件 mtime：回滚（restore-trim）会把文件重新写一遍，mtime 变成"现在"，
/// 于是「保留最新那份完整」会误选刚恢复的副本——这与该逻辑的意图正好相反。
fn session_freshness_ms(paths: &SessionPaths, session_id: &str, file: &Path) -> u64 {
    if let Some(conn) = super::session::open_db(&paths.workbuddy_db(), true) {
        if let Ok((updated, created)) = conn.query_row(
            "SELECT updated_at, created_at FROM sessions WHERE id = ?1",
            [session_id],
            |row| {
                Ok((
                    row.get::<_, Option<i64>>(0)?.unwrap_or(0),
                    row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                ))
            },
        ) {
            let stamp = if updated > 0 { updated } else { created };
            if stamp > 0 {
                // 毫秒与秒两种历史写法都见过：>1e12 视为毫秒。
                return if stamp > 1_000_000_000_000 {
                    stamp as u64
                } else {
                    (stamp as u64).saturating_mul(1000)
                };
            }
        }
    }
    std::fs::metadata(file)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 组内活跃成员：(session_id, uid, 该成员所属档位)。
type GroupMembers = Vec<(String, String, WbVariant)>;

fn group_members(paths: &SessionPaths, group_id: &str) -> Result<GroupMembers, String> {
    let store = match session_link::load_store(paths) {
        session_link::StoreState::Ready(store) => store,
        session_link::StoreState::Missing => return Err("没有关联组记录".to_string()),
        session_link::StoreState::Unavailable(reason) => {
            return Err(format!("关联记录暂不可用（{reason}）"))
        }
    };
    let Some(group) = store.groups.iter().find(|g| g.id == group_id) else {
        return Err(format!("找不到关联组 {group_id}"));
    };
    let active: GroupMembers = group
        .members
        .iter()
        .filter(|m| m.state == MemberState::Active)
        .map(|m| {
            (
                m.session_id.clone(),
                m.uid.clone(),
                session_link::member_variant(group, m),
            )
        })
        .collect();
    if active.is_empty() {
        return Err("该组没有活跃成员".to_string());
    }
    Ok(active)
}

fn lookup_title(paths: &SessionPaths, session_id: &str) -> String {
    let Some(conn) = super::session::open_db(&paths.workbuddy_db(), true) else {
        return "（无标题）".to_string();
    };
    conn.query_row(
        "SELECT COALESCE(NULLIF(custom_title, ''), title, '') FROM sessions WHERE id = ?1",
        [session_id],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .filter(|t| !t.trim().is_empty())
    .unwrap_or_else(|| "（无标题）".to_string())
}

/// 只读计划：算出每个成员截断后的体积与可释放空间。
pub fn plan_trim(
    paths: &SessionPaths,
    variant: WbVariant,
    group_id: &str,
    policy: TrimPolicy,
) -> Result<TrimPlan, String> {
    let members = group_members(paths, group_id)?;
    let policy = TrimPolicy {
        turns: policy.turns.max(1),
        max_lines: policy.max_lines,
    };
    let title = lookup_title(
        paths,
        members.first().map(|(id, _, _)| id.as_str()).unwrap_or(""),
    );

    // 保留最新那份完整：继续用过的副本内容最全。
    let mut with_path: Vec<(u64, String, String, PathBuf)> = Vec::new();
    let mut missing = 0usize;
    for (session_id, uid, member_variant) in &members {
        // 成员档位优先（跨档组）：否则跨档成员的正文会被当成「不存在」而跳过。
        let member_paths = super::storage_dedupe::member_paths(paths, *member_variant);
        match super::session::find_project_jsonl(&member_paths, session_id) {
            Some(file) => {
                let modified = session_freshness_ms(&member_paths, session_id, &file);
                with_path.push((modified, session_id.clone(), uid.clone(), file));
            }
            None => missing += 1,
        }
    }
    with_path.sort_by_key(|(modified, _, _, _)| std::cmp::Reverse(*modified));

    let mut entries = Vec::new();
    let mut before = 0u64;
    let mut after = 0u64;
    let mut to_trim = 0usize;
    for (index, (_, session_id, uid, file)) in with_path.iter().enumerate() {
        let before_bytes = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
        before += before_bytes;
        if index == 0 {
            after += before_bytes;
            entries.push(TrimEntry {
                session_id: session_id.clone(),
                uid: uid.clone(),
                kept_full: true,
                path: file.display().to_string(),
                before_bytes,
                after_bytes: before_bytes,
                after_sha256: None,
                backup_file: None,
                skipped: None,
                seq: None,
                op: None,
                last_timestamp: last_record_timestamp(file),
            });
            continue;
        }
        match read_tail_by_turns(file, policy) {
            Ok((tail, _)) => {
                let after_bytes = tail.len() as u64;
                // 本来就不到 N 行：无需截断。
                if after_bytes >= before_bytes {
                    after += before_bytes;
                    entries.push(TrimEntry {
                        session_id: session_id.clone(),
                        uid: uid.clone(),
                        kept_full: false,
                        path: file.display().to_string(),
                        before_bytes,
                        after_bytes: before_bytes,
                        after_sha256: None,
                        backup_file: None,
                        skipped: Some(format!("不足 {} 轮用户消息，无需截断", policy.turns)),
                        seq: None,
                        op: None,
                        last_timestamp: last_record_timestamp(file),
                    });
                    continue;
                }
                after += after_bytes;
                to_trim += 1;
                entries.push(TrimEntry {
                    session_id: session_id.clone(),
                    uid: uid.clone(),
                    kept_full: false,
                    path: file.display().to_string(),
                    before_bytes,
                    after_bytes,
                    after_sha256: None,
                    backup_file: None,
                    skipped: None,
                    seq: None,
                    op: None,
                    last_timestamp: last_record_timestamp(file),
                });
            }
            Err(error) => entries.push(TrimEntry {
                session_id: session_id.clone(),
                uid: uid.clone(),
                kept_full: false,
                path: file.display().to_string(),
                before_bytes,
                after_bytes: before_bytes,
                after_sha256: None,
                backup_file: None,
                skipped: Some(error),
                seq: None,
                op: None,
                last_timestamp: last_record_timestamp(file),
            }),
        }
    }

    // 分叉检测：同一段对话的各副本，截成「最近 N 轮」后体积应当接近；
    // 实测分叉组会差 1.3–13 倍。末条记录时间戳是第二个证据：mtime 会被复制/回滚改掉，
    // 内容末条时间不会；同一段对话的副本应当完全一致，不一致就是分叉。
    let tails: Vec<u64> = entries
        .iter()
        .filter(|e| !e.kept_full && e.skipped.is_none() && e.after_bytes > 0)
        .map(|e| e.after_bytes)
        .collect();
    let timestamps: Vec<i64> = entries
        .iter()
        .filter(|e| e.skipped.is_none())
        .filter_map(|e| e.last_timestamp)
        .collect();
    let mut reasons: Vec<String> = Vec::new();
    if tails.len() >= 2 {
        let lo = *tails.iter().min().unwrap_or(&0);
        let hi = *tails.iter().max().unwrap_or(&0);
        if lo > 0 && hi as f64 / lo as f64 > 1.3 {
            reasons.push(format!(
                "各副本截断后体积相差 {:.1} 倍（{} KB ~ {} KB）",
                hi as f64 / lo as f64,
                lo / 1024,
                hi / 1024
            ));
        }
    }
    if timestamps.len() >= 2 {
        let lo = *timestamps.iter().min().unwrap_or(&0);
        let hi = *timestamps.iter().max().unwrap_or(&0);
        if hi > lo {
            reasons.push(format!(
                "正文末条时间戳不一致（相差 {} ms）",
                hi.saturating_sub(lo)
            ));
        }
    }
    let divergent_hint = if reasons.is_empty() {
        None
    } else {
        Some(format!(
            "{}，说明它们不是同一段对话：截断会丢掉每个分支独有的历史，而不是删重复。\
确认无妨后加 --allow-divergent",
            reasons.join("；")
        ))
    };

    let advice = format!(
        "保留最新那份完整，其余 {} 份截为最近 {} 轮用户消息{}：{:.1} MB → {:.1} MB，可释放 {:.1} MB。\
执行前会先把原件备份到 ~/.wb-switch/trim-backups/，回滚时可原样搬回；\
截断后那些账号仍能继续对话，但看不到更早的内容。",
        to_trim,
        policy.turns,
        if policy.max_lines > 0 {
            format!("（最多 {} 行）", policy.max_lines)
        } else {
            String::new()
        },
        before as f64 / 1024.0 / 1024.0,
        after as f64 / 1024.0 / 1024.0,
        before.saturating_sub(after) as f64 / 1024.0 / 1024.0
    );

    Ok(TrimPlan {
        variant: variant.as_str().to_string(),
        group_id: group_id.to_string(),
        title,
        keep_lines: policy.turns,
        max_lines: policy.max_lines,
        members: with_path.len() + missing,
        before_bytes: before,
        after_bytes: after,
        freed_bytes: before.saturating_sub(after),
        to_trim,
        divergent_hint,
        entries,
        advice,
    })
}

/// 执行截断：先整批备份，再逐个写（临时文件 + rename）。
/// 便捷入口：不分叉校验之外的默认行为（分叉组会被拒绝，见 [`execute_trim_into`]）。
pub fn execute_trim(
    paths: &SessionPaths,
    variant: WbVariant,
    group_id: &str,
    policy: TrimPolicy,
    is_running: impl Fn(WbVariant) -> bool,
) -> Result<TrimOutcome, String> {
    // 与 restore_trim / storage_quarantine 一致：写正文前先拿档位操作锁。
    // 少了这把锁，截断与复制/同步并发时会交错写同一批 jsonl（此前只有 restore 上锁，
    // 写路径裸奔——2026-12-05 审计发现）。
    let _lock = session_link::try_acquire_variant_ops_lock(paths, variant)?;
    execute_trim_into(paths, variant, group_id, policy, is_running, None, false)
}

/// `reuse_dir`：复用已有备份目录（原件已经在里面）。
///
/// 用途：**改策略重切**时先回滚原件、再按新策略切分；若另开新目录，
/// 回滚就会指向「上一次截断后的状态」，拿不回原件。复用同一目录才能保证
/// 「一个组只有一份真原件备份」。
pub fn execute_trim_into(
    paths: &SessionPaths,
    variant: WbVariant,
    group_id: &str,
    policy: TrimPolicy,
    is_running: impl Fn(WbVariant) -> bool,
    reuse_dir: Option<&Path>,
    allow_divergent: bool,
) -> Result<TrimOutcome, String> {
    if is_running(variant) {
        return Err("请先退出客户端再截断：客户端正在读这些正文".to_string());
    }
    let plan = plan_trim(paths, variant, group_id, policy)?;
    if plan.to_trim == 0 {
        return Err("该组没有需要截断的副本（都不足设定轮次）".to_string());
    }
    // 分叉组默认拒绝：那不是「删重复」，是删各分支独有的历史。
    if let Some(hint) = plan.divergent_hint.as_deref() {
        if !allow_divergent {
            return Err(format!("该组疑似分叉，已拒绝：{hint}"));
        }
    }

    let dir = match reuse_dir {
        Some(existing) => existing.to_path_buf(),
        None => paths.store_root.join("trim-backups").join(format!(
            "{}-{}",
            now_ms(),
            uuid::Uuid::new_v4().simple()
        )),
    };
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建备份目录失败：{e}"))?;

    let mut entries = plan.entries.clone();
    let mut manifest = TrimManifest {
        version: 1,
        variant: variant.as_str().to_string(),
        group_id: group_id.to_string(),
        keep_lines: plan.keep_lines,
        created_ms: now_ms(),
        entries: Vec::new(),
    };

    let mut trimmed = 0usize;
    let mut freed = 0u64;
    let mut kept_full = 0usize;
    let mut skipped = 0usize;

    for entry in entries.iter_mut() {
        if entry.kept_full {
            kept_full += 1;
            push_entry(&mut manifest, entry.clone());
            continue;
        }
        if entry.skipped.is_some() || entry.after_bytes >= entry.before_bytes {
            skipped += 1;
            push_entry(&mut manifest, entry.clone());
            continue;
        }
        let path = PathBuf::from(&entry.path);
        let (tail, size) = read_tail_by_turns(&path, policy)?;
        if size != entry.before_bytes {
            // 计划后被改动过：不猜，整条跳过并留痕。
            entry.skipped = Some("执行前体积已变化，跳过".to_string());
            skipped += 1;
            push_entry(&mut manifest, entry.clone());
            continue;
        }
        // 1) 备份原件
        let backup_name = format!("{}.full.jsonl", entry.session_id);
        let backup_path = dir.join(&backup_name);
        std::fs::copy(&path, &backup_path).map_err(|e| format!("备份原件失败：{e}"))?;
        let backup_size = std::fs::metadata(&backup_path)
            .map(|m| m.len())
            .unwrap_or(0);
        if backup_size != entry.before_bytes {
            return Err(format!(
                "备份体积不一致（{backup_size} != {}），已停止",
                entry.before_bytes
            ));
        }
        // 2) 临时文件 + rename（原子）
        let temp = path.with_extension("jsonl.trim-tmp");
        std::fs::write(&temp, &tail).map_err(|e| format!("写入临时文件失败：{e}"))?;
        if let Err(error) = std::fs::rename(&temp, &path) {
            // 清残片：失败也不掩盖原始错误，但要留痕（否则会悄悄留下 .trim-tmp）。
            if let Err(cleanup) = std::fs::remove_file(&temp) {
                crate::modules::error_log::record(
                    "trim",
                    "清理截断临时文件失败，需人工核对",
                    &format!("{}：{cleanup}", temp.display()),
                );
            }
            return Err(format!("替换正文失败：{error}"));
        }
        entry.after_bytes = tail.len() as u64;
        entry.after_sha256 = Some(sha256(&tail));
        entry.backup_file = Some(backup_name);
        trimmed += 1;
        freed = freed.saturating_add(entry.before_bytes.saturating_sub(entry.after_bytes));
        push_entry(&mut manifest, entry.clone());
        // 每截断一份就更新清单：中途失败也能按已写内容回滚。
        write_manifest(&dir, &manifest)?;
    }
    write_manifest(&dir, &manifest)?;

    if trimmed > 0 {
        append_history(
            paths,
            &TrimHistoryEntry {
                group_id: group_id.to_string(),
                created_ms: now_ms(),
                trimmed,
                freed_bytes: freed,
                turns: policy.turns,
            },
        );
    }
    // 正文变了，旧配对基线不再代表当前内容；保留它会让下次同步把“截断”误判成
    // ahead/identical。这里只清掉涉及已截断成员的配对，保留完整成员之间的基线。
    let baselines_reset = reset_trimmed_pair_bases(paths, group_id, &entries);

    Ok(TrimOutcome {
        dir: dir.display().to_string(),
        trimmed,
        freed_bytes: freed,
        kept_full,
        skipped,
        baselines_reset,
        advice: format!(
            "已截断 {} 份，释放 {:.1} MB；保留 {} 份完整；清除 {} 条受影响的同步基线。\
现在打开客户端，确认这些会话能正常显示、能在里面继续对话；\
确认后再删备份目录，有任何不对就运行 restore-trim --dir {}。",
            trimmed,
            freed as f64 / 1024.0 / 1024.0,
            kept_full,
            baselines_reset,
            dir.display()
        ),
    })
}

/// 对一个 trim 批次目录（单组目录或含多个组子目录）补做基线清理。
///
/// 用途：修复旧版本 trim 留下的“正文已截断、基线仍是完整内容”的存量数据。
/// 只改关联表，不碰正文；返回清除的配对基线数。
pub fn reset_trimmed_baselines_for_dir(paths: &SessionPaths, dir: &Path) -> Result<usize, String> {
    let mut manifests = Vec::new();
    let direct = dir.join(MANIFEST_NAME);
    if direct.is_file() {
        manifests.push(direct);
    } else {
        let entries =
            std::fs::read_dir(dir).map_err(|error| format!("读取批次目录失败：{error}"))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("读取批次目录失败：{error}"))?;
            let candidate = entry.path().join(MANIFEST_NAME);
            if candidate.is_file() {
                manifests.push(candidate);
            }
        }
    }
    if manifests.is_empty() {
        return Err(format!("{} 下没有找到 trim 清单", dir.display()));
    }
    let mut reset = 0usize;
    for manifest_path in manifests {
        let text = std::fs::read_to_string(&manifest_path)
            .map_err(|error| format!("读取清单失败：{error}"))?;
        let manifest: TrimManifest =
            serde_json::from_str(&text).map_err(|error| format!("解析清单失败：{error}"))?;
        reset = reset.saturating_add(reset_trimmed_pair_bases(
            paths,
            &manifest.group_id,
            &manifest.entries,
        ));
    }
    Ok(reset)
}

/// 清除涉及已截断成员的配对基线，返回清除条数。
///
/// 只动关联表的 `pairBases`，不碰正文；失败只记日志，不能让已成功的截断报失败。
fn reset_trimmed_pair_bases(paths: &SessionPaths, group_id: &str, entries: &[TrimEntry]) -> usize {
    let trimmed_sessions: std::collections::HashSet<&str> = entries
        .iter()
        .filter(|entry| !entry.kept_full && entry.skipped.is_none() && entry.after_sha256.is_some())
        .map(|entry| entry.session_id.as_str())
        .collect();
    if trimmed_sessions.is_empty() {
        return 0;
    }
    let mut removed = 0usize;
    let result = session_link::with_link_store_write(paths, |store| {
        let Some(group) = store.groups.iter_mut().find(|group| group.id == group_id) else {
            return Ok(());
        };
        let member_sessions: std::collections::HashMap<String, String> = group
            .members
            .iter()
            .map(|member| (member.member_id.clone(), member.session_id.clone()))
            .collect();
        let before = group.pair_bases.len();
        group.pair_bases.retain(|pair| {
            !pair.member_ids.iter().any(|member_id| {
                member_sessions
                    .get(member_id)
                    .is_some_and(|session_id| trimmed_sessions.contains(session_id.as_str()))
            })
        });
        removed = before.saturating_sub(group.pair_bases.len());
        Ok(())
    });
    if let Err(error) = result {
        crate::modules::error_log::record(
            "trim",
            "清除受影响的同步基线失败，需人工核对",
            &format!("组 {group_id}：{error}"),
        );
        0
    } else {
        removed
    }
}

/// 追加一条记录并**当场编号**：清单是边做边写的（中途失败也能回滚），
/// 所以 seq 必须在 push 时确定，不能等最后统一编号。
fn push_entry(manifest: &mut TrimManifest, mut entry: TrimEntry) {
    entry.seq = Some(manifest.entries.len());
    entry.op = Some(if entry.skipped.is_some() {
        "skip".to_string()
    } else if entry.kept_full {
        "keep".to_string()
    } else {
        "trim".to_string()
    });
    manifest.entries.push(entry);
}

/// 回滚顺序：有 `seq` 的按它倒序；旧清单没有 `seq` 时退化为「数组倒序」。
///
/// 为什么要倒序：一条流程里先备份后截断，回滚必须先撤销后发生的动作，
/// 否则中途失败会留下「备份已删、正文还短」的中间态。
fn restore_order(entries: &[TrimEntry]) -> Vec<&TrimEntry> {
    let mut ordered: Vec<(usize, &TrimEntry)> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.seq.unwrap_or(index), entry))
        .collect();
    ordered.sort_by_key(|(seq, _)| std::cmp::Reverse(*seq));
    ordered.into_iter().map(|(_, entry)| entry).collect()
}

fn write_manifest(dir: &Path, manifest: &TrimManifest) -> Result<(), String> {
    let text =
        serde_json::to_string_pretty(manifest).map_err(|e| format!("清单序列化失败：{e}"))?;
    std::fs::write(dir.join(MANIFEST_NAME), text).map_err(|e| format!("清单写入失败：{e}"))
}

/// 批次执行结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrimBatchOutcome {
    pub dir: String,
    pub groups: usize,
    pub trimmed: usize,
    pub freed_bytes: u64,
    pub skipped_groups: usize,
    pub details: Vec<(String, String, usize, u64)>,
    pub advice: String,
}

/// 批量截断：一批一个父目录（每组一个子目录 + 独立清单），
/// 回滚时对整个父目录执行一次即可覆盖全部组。
/// 批量截断的候选：已逐组预览过，界面据此勾选/确认。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrimBatchCandidate {
    pub group_id: String,
    pub title: String,
    pub members: usize,
    pub before_bytes: u64,
    pub freed_bytes: u64,
    /// 会被截断的副本份数（`0` 不会进候选）。
    pub to_trim: usize,
}

/// 批量截断计划：只算不写。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrimBatchPlan {
    pub variant: String,
    pub budget_gb: f64,
    pub keep_lines: usize,
    pub candidates: Vec<TrimBatchCandidate>,
    /// 候选原件合计与可释放合计。
    pub picked_bytes: u64,
    pub freed_bytes: u64,
    /// 跳过的组数：已处理过 / 分叉 / 没什么可截 / **近期仍在写** / 其它（计划失败）。
    pub skipped_existing: usize,
    pub skipped_divergent: usize,
    pub skipped_nothing: usize,
    /// 近期仍在被写的组：正在用的对话不该被截断（详见 `ACTIVE_WRITE_WINDOW_SECS`）。
    pub skipped_active: usize,
    /// 单组计划失败而跳过的数量：不静默吞掉，让用户知道有组没算进来。
    pub skipped_others: usize,
    pub advice: String,
}

/// 批量截断的候选挑选：按可释放空间排序、跳过已处理过的组、剔除分叉组与无可截断组，
/// 并在预算内尽量多取（单个组超过预算时，只要还没取到任何组仍会取它，否则大组永远轮不到）。
///
/// 这段逻辑原本只写在 CLI 里；界面要用同一套口径，所以收进 core 做单一来源——
/// 两边各写一份迟早会出现「界面说要清 8 GB、实际清了 6 GB」。
pub fn plan_trim_batch(
    paths: &SessionPaths,
    variant: WbVariant,
    budget_gb: f64,
    policy: TrimPolicy,
) -> Result<TrimBatchPlan, String> {
    let policy = TrimPolicy {
        turns: policy.turns.max(1),
        max_lines: policy.max_lines,
    };
    let dedupe = super::storage_dedupe::plan_dedupe(paths, variant, 1)?;
    // 「已处理」以处理记录为准：删掉备份后仍能认出，否则整库会被重复截断一遍。
    let done = trimmed_group_ids(paths);
    let budget_bytes = (budget_gb.max(0.0) * 1024.0 * 1024.0 * 1024.0) as u64;

    let mut candidates: Vec<TrimBatchCandidate> = Vec::new();
    let mut picked_bytes = 0u64;
    let mut skipped_existing = 0usize;
    let mut skipped_divergent = 0usize;
    let mut skipped_nothing = 0usize;
    let mut skipped_active = 0usize;
    let mut skipped_others = 0usize;
    let now = std::time::SystemTime::now();
    for item in &dedupe.plans {
        if item.total_bytes == 0 {
            continue;
        }
        if done.contains(&item.group_id) {
            skipped_existing += 1;
            continue;
        }
        // 选择阶段就排除两类组：分叉组（执行层也拒，但那时已占掉预算，白跑一趟）
        // 与「没有可截断副本」的组（成员本来就短，释放 0 还占名额）。
        let Ok(plan) = plan_trim(paths, variant, &item.group_id, policy) else {
            // 不静默跳过：用户至少要看到「有 N 个组没算进来」，否则候选变少无从解释。
            skipped_others += 1;
            continue;
        };
        if plan.divergent_hint.is_some() {
            skipped_divergent += 1;
            continue;
        }
        if plan.to_trim == 0 {
            skipped_nothing += 1;
            continue;
        }
        // 正在使用中的对话不截断：组内任一成员在窗口内被写过就跳过。
        if plan.entries.iter().any(|entry| {
            std::fs::metadata(&entry.path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|mtime| now.duration_since(mtime).ok())
                .is_some_and(|age| age.as_secs() <= ACTIVE_WRITE_WINDOW_SECS)
        }) {
            skipped_active += 1;
            continue;
        }
        if !candidates.is_empty() && picked_bytes.saturating_add(item.total_bytes) > budget_bytes {
            break;
        }
        picked_bytes = picked_bytes.saturating_add(item.total_bytes);
        candidates.push(TrimBatchCandidate {
            group_id: plan.group_id.clone(),
            title: plan.title.clone(),
            members: plan.members,
            before_bytes: plan.before_bytes,
            freed_bytes: plan.freed_bytes,
            to_trim: plan.to_trim,
        });
    }

    let freed_bytes = candidates.iter().map(|item| item.freed_bytes).sum();
    let advice = if candidates.is_empty() {
        "预算内没有新的可截断组：可能都已经处理过、是分叉组，或本来就没什么可截。".to_string()
    } else {
        format!(
            "本批 {} 个组，原件 {:.2} GB，预计释放 {:.2} GB（保留每组 1 份完整，其余各留最近 {} 轮用户消息）。\
执行前会先备份原件，整批可回滚。",
            candidates.len(),
            picked_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
            freed_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
            policy.turns,
        )
    };

    Ok(TrimBatchPlan {
        variant: variant.as_str().to_string(),
        budget_gb,
        keep_lines: policy.turns,
        candidates,
        picked_bytes,
        freed_bytes,
        skipped_existing,
        skipped_divergent,
        skipped_nothing,
        skipped_active,
        skipped_others,
        advice,
    })
}

pub fn execute_trim_batch(
    paths: &SessionPaths,
    variant: WbVariant,
    group_ids: &[String],
    policy: TrimPolicy,
    is_running: impl Fn(WbVariant) -> bool,
) -> Result<TrimBatchOutcome, String> {
    if is_running(variant) {
        return Err("请先退出客户端再截断：客户端正在读这些正文".to_string());
    }
    if group_ids.is_empty() {
        return Err("没有指定要截断的组".to_string());
    }
    // 同上：写路径必须持锁，否则两批截断/截断与同步会互相踩。
    let _lock = session_link::try_acquire_variant_ops_lock(paths, variant)?;
    let batch = paths.store_root.join("trim-backups").join(format!(
        "{}-{}",
        now_ms(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&batch).map_err(|e| format!("创建批次目录失败：{e}"))?;

    let mut trimmed = 0usize;
    let mut freed = 0u64;
    let mut skipped = 0usize;
    let mut details = Vec::new();
    for group_id in group_ids {
        let dir = batch.join(group_id);
        match execute_trim_into(
            paths,
            variant,
            group_id,
            policy,
            |_| false, // 已在入口统一检查，避免每组重复探测进程
            Some(&dir),
            false, // 分叉组一律跳过，由调用方单独处理
        ) {
            Ok(outcome) => {
                trimmed += outcome.trimmed;
                freed = freed.saturating_add(outcome.freed_bytes);
                details.push((
                    group_id.clone(),
                    outcome.dir.clone(),
                    outcome.trimmed,
                    outcome.freed_bytes,
                ));
            }
            Err(error) => {
                skipped += 1;
                details.push((group_id.clone(), format!("跳过：{error}"), 0, 0));
                if let Err(cleanup) = std::fs::remove_dir_all(&dir) {
                    // 空壳子目录留着不影响回滚，但留痕便于排查。
                    crate::modules::error_log::record(
                        "trim",
                        "清理空的批次子目录失败",
                        &format!("{}：{cleanup}", dir.display()),
                    );
                }
            }
        }
    }

    Ok(TrimBatchOutcome {
        dir: batch.display().to_string(),
        groups: group_ids.len(),
        trimmed,
        freed_bytes: freed,
        skipped_groups: skipped,
        details,
        advice: format!(
            "本批截断 {} 份，释放 {:.1} MB；{} 个组被跳过。\
打开客户端确认这些会话能显示并能继续对话；确认无误后可删掉本批备份目录释放空间，\
或运行 restore-trim --dir {} 整批回滚。",
            trimmed,
            freed as f64 / 1024.0 / 1024.0,
            skipped,
            batch.display()
        ),
    })
}

/// 处理记录文件名：删掉备份后仍能认出「哪些组已经截过」，避免重复处理。
///
/// 为什么不靠备份目录判断：备份是临时安全网，确认后会删掉（本机已删 11.4 GB），
/// 若以「有没有备份目录」当已处理标记，删备份后整库会被重复截断一遍。
const HISTORY_NAME: &str = "trim-history.jsonl";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrimHistoryEntry {
    pub group_id: String,
    pub created_ms: u64,
    pub trimmed: usize,
    pub freed_bytes: u64,
    pub turns: usize,
}

fn append_history(paths: &SessionPaths, entry: &TrimHistoryEntry) {
    use std::io::Write;
    let path = paths.store_root.join(HISTORY_NAME);
    let Ok(line) = serde_json::to_string(entry) else {
        return;
    };
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(mut file) => {
            if let Err(error) = writeln!(file, "{line}") {
                crate::modules::error_log::record(
                    "trim",
                    "写入截断处理记录失败（下次可能重复处理该组）",
                    &format!("{}：{error}", path.display()),
                );
            }
        }
        Err(error) => crate::modules::error_log::record(
            "trim",
            "打开截断处理记录失败（下次可能重复处理该组）",
            &format!("{}：{error}", path.display()),
        ),
    }
}

/// 已处理过的组 id 集合（含删掉备份的历史记录）。
pub fn trimmed_group_ids(paths: &SessionPaths) -> std::collections::HashSet<String> {
    let path = paths.store_root.join(HISTORY_NAME);
    let Ok(raw) = std::fs::read_to_string(path) else {
        return std::collections::HashSet::new();
    };
    // 同一组以**最后一条**记录为准：回滚会追加一条 trimmed=0，把该组从「已处理」里去掉，
    // 于是它重新回到候选（追加式日志 + 最新覆盖，不需要改写历史）。
    let mut latest: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for line in raw.lines() {
        if let Ok(entry) = serde_json::from_str::<TrimHistoryEntry>(line.trim()) {
            latest.insert(entry.group_id, entry.trimmed);
        }
    }
    latest
        .into_iter()
        .filter(|(_, trimmed)| *trimmed > 0)
        .map(|(group, _)| group)
        .collect()
}

/// 找该组最近一次截断的备份目录（用于「先回滚再按新策略重截」）。
pub fn latest_backup_for_group(paths: &SessionPaths, group_id: &str) -> Option<PathBuf> {
    let root = paths.store_root.join("trim-backups");
    let mut candidates: Vec<(u64, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(dir.join(MANIFEST_NAME)) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<TrimManifest>(&raw) else {
            continue;
        };
        if manifest.group_id == group_id {
            candidates.push((manifest.created_ms, dir));
        }
    }
    candidates.sort_by_key(|(created, _)| std::cmp::Reverse(*created));
    candidates.into_iter().next().map(|(_, dir)| dir)
}

/// 回滚：仅当目标文件仍是「截断后的样子」时才覆盖，避免冲掉之后的新对话。
pub fn restore_trim(paths: &SessionPaths, dir: &Path) -> Result<RestoreTrimOutcome, String> {
    // 批次目录（子目录各含 manifest）：逐个恢复后合并统计。
    if !dir.join(MANIFEST_NAME).is_file() {
        let mut total = RestoreTrimOutcome {
            restored: 0,
            changed_on_disk: 0,
            missing_backup: 0,
        };
        let mut found = false;
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let sub = entry.path();
                if sub.is_dir() && sub.join(MANIFEST_NAME).is_file() {
                    found = true;
                    let one = restore_trim(paths, &sub)?;
                    total.restored += one.restored;
                    total.changed_on_disk += one.changed_on_disk;
                    total.missing_backup += one.missing_backup;
                }
            }
        }
        return if found {
            Ok(total)
        } else {
            Err(format!("目录里没有可恢复的清单：{}", dir.display()))
        };
    }
    let raw = std::fs::read_to_string(dir.join(MANIFEST_NAME))
        .map_err(|e| format!("读取清单失败：{e}"))?;
    let manifest: TrimManifest =
        serde_json::from_str(&raw).map_err(|e| format!("清单解析失败：{e}"))?;

    // 档位校验与取锁都按**清单记录的真实档位**（与隔离模块同口径）：
    // 锁文件按档位区分，硬编码国内版会让国际版恢复与写入并行。
    let manifest_variant = WbVariant::parse(Some(&manifest.variant));
    let projects = paths.projects_dir();
    // 只校验「每条路径都落在当前数据根内」：这既是真正的安全边界，
    // 又能让单测注入临时目录（不依赖某档位的绝对路径）。
    for entry in &manifest.entries {
        if !PathBuf::from(&entry.path).starts_with(&projects) {
            return Err(format!(
                "清单里的路径不属于当前档位的数据根（{}…），拒绝恢复",
                entry.session_id.chars().take(8).collect::<String>()
            ));
        }
    }
    let _lock = session_link::try_acquire_variant_ops_lock(paths, manifest_variant)?;

    let mut restored = 0usize;
    let mut changed = 0usize;
    let mut missing = 0usize;
    for entry in restore_order(&manifest.entries) {
        let Some(backup_file) = entry.backup_file.as_deref() else {
            continue;
        };
        let backup = dir.join(backup_file);
        if !backup.is_file() {
            missing += 1;
            continue;
        }
        let target = PathBuf::from(&entry.path);
        if target.is_file() {
            let current = std::fs::read(&target).map_err(|e| format!("读取当前正文失败：{e}"))?;
            let matches = entry
                .after_sha256
                .as_deref()
                .map(|expected| sha256(&current) == expected)
                .unwrap_or(false);
            if !matches {
                // 截断后又被继续对话写过：覆盖会毁掉新消息。
                changed += 1;
                continue;
            }
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
        }
        let temp = target.with_extension("jsonl.restore-tmp");
        std::fs::copy(&backup, &temp).map_err(|e| format!("复制备份失败：{e}"))?;
        if let Err(error) = std::fs::rename(&temp, &target) {
            if let Err(cleanup) = std::fs::remove_file(&temp) {
                crate::modules::error_log::record(
                    "trim",
                    "清理回滚临时文件失败，需人工核对",
                    &format!("{}：{cleanup}", temp.display()),
                );
            }
            return Err(format!("写回原件失败：{error}"));
        }
        restored += 1;
    }
    if restored > 0 {
        // 销掉「已处理」标记：回滚的组重新回到批量候选，否则它会被永久跳过。
        append_history(
            paths,
            &TrimHistoryEntry {
                group_id: manifest.group_id.clone(),
                created_ms: now_ms(),
                trimmed: 0,
                freed_bytes: 0,
                turns: manifest.keep_lines,
            },
        );
    }
    Ok(RestoreTrimOutcome {
        restored,
        changed_on_disk: changed,
        missing_backup: missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, content: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wb-trim-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    /// 尾部切片：只要最后 N 行，且每行完整（行尾换行保留）。
    #[test]
    fn tail_keeps_last_lines_intact() {
        let path = temp_file("a.jsonl", "{\"a\":1}\n{\"a\":2}\n{\"a\":3}\n{\"a\":4}\n");
        let (tail, size) = read_tail_lines(&path, 2).unwrap();
        assert_eq!(size, 32, "{size}");
        assert_eq!(String::from_utf8(tail).unwrap(), "{\"a\":3}\n{\"a\":4}\n");
    }

    /// 文件行数不足 N：返回全部内容（长度等于原文件），调用方据此判定「无需截断」。
    #[test]
    fn tail_of_short_file_returns_everything() {
        let path = temp_file("b.jsonl", "{\"a\":1}\n{\"a\":2}\n");
        let (tail, size) = read_tail_lines(&path, 100).unwrap();
        assert_eq!(tail.len() as u64, size);
    }

    /// 大文件也能只读尾部（块大小会翻倍，不会一次读完 900 MB）。
    #[test]
    fn tail_handles_multi_chunk_files() {
        let mut content = String::new();
        for i in 0..5000 {
            content.push_str(&format!("{{\"i\":{i}}}\n"));
        }
        let path = temp_file("c.jsonl", &content);
        let (tail, size) = read_tail_lines(&path, 10).unwrap();
        assert!((tail.len() as u64) < size);
        let text = String::from_utf8(tail).unwrap();
        assert_eq!(text.lines().count(), 10);
        assert!(text.starts_with("{\"i\":4990}"), "{text}");
    }

    /// 按轮次切：起点落在用户消息上，且正好包含 N 条用户消息。
    #[test]
    fn tail_by_turns_starts_at_user_message() {
        let mut content = String::new();
        // 每轮 = 1 条 user + 4 条 assistant/工具记录
        for turn in 0..5 {
            content.push_str(&format!(
                "{{\"type\":\"message\",\"role\":\"user\",\"t\":{turn}}}\n"
            ));
            for step in 0..4 {
                content.push_str(&format!(
                    "{{\"type\":\"function_call\",\"role\":\"assistant\",\"t\":{turn},\"s\":{step}}}\n"
                ));
            }
        }
        let path = temp_file("turns.jsonl", &content);
        let (tail, size) = read_tail_by_turns(
            &path,
            TrimPolicy {
                turns: 2,
                max_lines: 0,
            },
        )
        .unwrap();
        assert!(tail.len() < size as usize);
        let text = String::from_utf8(tail).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // 最近 2 轮 = 2×(1 user + 4 工具) = 10 行，首行必须是 user
        assert_eq!(lines.len(), 10, "{text}");
        assert!(lines[0].contains("\"role\":\"user\""), "{}", lines[0]);
        assert!(lines[0].contains("\"t\":3"), "{}", lines[0]);
    }

    /// 用户消息不足 N 轮：返回全文，调用方据此判定「无需截断」。
    #[test]
    fn tail_by_turns_returns_everything_when_turns_missing() {
        let mut content = String::new();
        content.push_str("{\"type\":\"message\",\"role\":\"user\",\"t\":0}\n");
        for i in 0..20 {
            content.push_str(&format!("{{\"type\":\"function_call\",\"i\":{i}}}\n"));
        }
        let path = temp_file("few.jsonl", &content);
        let (tail, size) = read_tail_by_turns(
            &path,
            TrimPolicy {
                turns: 5,
                max_lines: 0,
            },
        )
        .unwrap();
        assert_eq!(tail.len() as u64, size);
    }

    /// `max_lines` 会把起点再往后推（轮次与行数取更靠后者）。
    #[test]
    fn tail_by_turns_respects_line_cap() {
        let mut content = String::new();
        for turn in 0..5 {
            content.push_str(&format!(
                "{{\"type\":\"message\",\"role\":\"user\",\"t\":{turn}}}\n"
            ));
            for step in 0..20 {
                content.push_str(&format!(
                    "{{\"type\":\"function_call\",\"t\":{turn},\"s\":{step}}}\n"
                ));
            }
        }
        let path = temp_file("cap.jsonl", &content);
        let (tail, _) = read_tail_by_turns(
            &path,
            TrimPolicy {
                turns: 5,
                max_lines: 12,
            },
        )
        .unwrap();
        assert_eq!(String::from_utf8(tail).unwrap().lines().count(), 12);
    }

    // ---- 端到端（沙箱）：执行 + 回滚，含「截断后被继续写过则拒绝覆盖」的守卫 ----

    use crate::modules::session_link::{LinkGroup, LinkMember, MemberState, PairBase};
    use rusqlite::Connection;

    /// 独立环境：数据根与工具存储根都在临时目录里，绝不碰真实目录。
    fn sandbox(tag: &str) -> (PathBuf, SessionPaths) {
        let base = std::env::temp_dir().join(format!(
            "wb-trim-e2e-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let data_root = base.join("data");
        let store_root = base.join("store");
        std::fs::create_dir_all(data_root.join("projects").join("ws")).unwrap();
        std::fs::create_dir_all(&store_root).unwrap();
        let conn = Connection::open(data_root.join("workbuddy.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT, title TEXT, custom_title TEXT, status INTEGER);",
        )
        .unwrap();
        let paths = SessionPaths {
            store_root,
            data_root,
            auth_file: base.join("auth.info"),
            link_namespace: crate::modules::session::LinkNamespace::WorkBuddy,
        };
        (base, paths)
    }

    /// 能控制「每轮行数」的正文：用于构造分叉组（各副本尾巴体积差很大）。
    fn add_member_body_with_turn_size(
        paths: &SessionPaths,
        sid: &str,
        uid: &str,
        turns: usize,
        lines_per_turn: usize,
    ) {
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        conn.execute(
            "INSERT INTO sessions (id, user_id, title, status) VALUES (?1, ?2, 't', 0)",
            rusqlite::params![sid, uid],
        )
        .unwrap();
        let dir = paths.projects_dir().join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        let mut content = String::new();
        for turn in 0..turns {
            content.push_str(&format!(
                "{{\"type\":\"message\",\"role\":\"user\",\"t\":{turn}}}\n"
            ));
            for step in 0..lines_per_turn {
                content.push_str(&format!(
                    "{{\"type\":\"function_call\",\"t\":{turn},\"s\":{step},\"pad\":\"{}\"}}\n",
                    "x".repeat(200)
                ));
            }
        }
        std::fs::write(dir.join(format!("{sid}.jsonl")), content).unwrap();
    }

    fn add_member_body(_base: &Path, paths: &SessionPaths, sid: &str, uid: &str, lines: usize) {
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        conn.execute(
            "INSERT INTO sessions (id, user_id, title, status) VALUES (?1, ?2, 't', 0)",
            rusqlite::params![sid, uid],
        )
        .unwrap();
        let dir = paths.projects_dir().join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        let mut content = String::new();
        for i in 0..lines {
            // 每 5 行放一条用户消息，其余当作 assistant/工具记录。
            let role = if i % 5 == 0 { "user" } else { "assistant" };
            content.push_str(&format!(
                "{{\"type\":\"message\",\"role\":\"{role}\",\"i\":{i},\"sid\":\"{sid}\"}}\n"
            ));
        }
        std::fs::write(dir.join(format!("{sid}.jsonl")), content).unwrap();
    }

    /// 把正文 mtime 调旧：批量计划会跳过「近期仍在写」的组，
    /// 测候选挑选时必须先让这些文件看起来是历史文件。
    fn age_body(paths: &SessionPaths, sid: &str) {
        let path = paths.projects_dir().join("ws").join(format!("{sid}.jsonl"));
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 3600);
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(old).unwrap();
    }

    fn seed_group(paths: &SessionPaths, ids: &[(&str, &str)]) {
        seed_group_as(paths, "g-1", ids);
    }

    fn seed_group_as(paths: &SessionPaths, group: &str, ids: &[(&str, &str)]) {
        crate::modules::session_link::with_link_store_write(paths, |store| {
            store.groups.push(LinkGroup {
                id: group.to_string(),
                variant: WbVariant::Cn,
                created_at: 1,
                members: ids
                    .iter()
                    .map(|(sid, uid)| LinkMember {
                        member_id: format!("m-{sid}"),
                        account_id: None,
                        uid: uid.to_string(),
                        session_id: sid.to_string(),
                        variant: Some(WbVariant::Cn),
                        state: MemberState::Active,
                        linked_at: 1,
                        last_synced_at: None,
                    })
                    .collect(),
                pair_bases: vec![],
            });
            Ok(())
        })
        .unwrap();
    }

    /// 执行后：最新那份保持完整、其余变短；回滚能把原件搬回。
    #[test]
    fn execute_trims_and_restore_brings_originals_back() {
        let (root, paths) = sandbox("exec");
        add_member_body(&root, &paths, "s-a", "uid-1", 300);
        add_member_body(&root, &paths, "s-b", "uid-2", 300);
        seed_group(&paths, &[("s-a", "uid-1"), ("s-b", "uid-2")]);

        let outcome = execute_trim(
            &paths,
            WbVariant::Cn,
            "g-1",
            TrimPolicy {
                turns: 2,
                max_lines: 10,
            },
            |_| false,
        )
        .unwrap();
        assert_eq!(outcome.trimmed, 1, "保留 1 份完整，只截另 1 份");
        assert!(outcome.freed_bytes > 0);

        let full = std::fs::read_to_string(paths.projects_dir().join("ws/s-a.jsonl")).unwrap();
        let trimmed_path = if full.lines().count() == 300 {
            paths.projects_dir().join("ws/s-b.jsonl")
        } else {
            paths.projects_dir().join("ws/s-a.jsonl")
        };
        let trimmed = std::fs::read_to_string(&trimmed_path).unwrap();
        assert!(
            trimmed.lines().count() < 300 && trimmed.lines().count() >= 10,
            "应被截短：{}",
            trimmed.lines().count()
        );

        let restored = restore_trim(&paths, Path::new(&outcome.dir)).unwrap();
        assert_eq!(restored.restored, 1);
        assert_eq!(restored.changed_on_disk, 0);
        let back = std::fs::read_to_string(&trimmed_path).unwrap();
        assert_eq!(back.lines().count(), 300, "回滚应搬回 300 行原件");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 截断会改变正文摘要：涉及被截成员的配对基线必须清除，避免下次同步误判 ahead。
    #[test]
    fn trim_clears_pair_bases_that_include_trimmed_members() {
        let (root, paths) = sandbox("trim-baseline-reset");
        add_member_body(&root, &paths, "s-a", "uid-1", 300);
        add_member_body(&root, &paths, "s-b", "uid-2", 300);
        seed_group(&paths, &[("s-a", "uid-1"), ("s-b", "uid-2")]);
        crate::modules::session_link::with_link_store_write(&paths, |store| {
            store.groups[0].pair_bases.push(PairBase {
                member_ids: ["m-s-a".to_string(), "m-s-b".to_string()],
                baseline_ref: "b-1".to_string(),
                normalization_version: 1,
            });
            Ok(())
        })
        .unwrap();

        let outcome = execute_trim(
            &paths,
            WbVariant::Cn,
            "g-1",
            TrimPolicy {
                turns: 2,
                max_lines: 10,
            },
            |_| false,
        )
        .unwrap();
        assert_eq!(outcome.trimmed, 1);
        assert_eq!(outcome.baselines_reset, 1);
        let store = crate::modules::session_link::load_store(&paths);
        let crate::modules::session_link::StoreState::Ready(store) = store else {
            panic!("store should be readable");
        };
        assert!(store.groups[0].pair_bases.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 批量：一批一个父目录（每组子目录），整批回滚一次覆盖全部组。
    #[test]
    fn batch_trim_then_restore_covers_all_groups() {
        let (root, paths) = sandbox("batch");
        for (sid, uid) in [("a-1", "u1"), ("a-2", "u2"), ("b-1", "u3"), ("b-2", "u4")] {
            add_member_body(&root, &paths, sid, uid, 300);
        }
        seed_group_as(&paths, "g-a", &[("a-1", "u1"), ("a-2", "u2")]);
        seed_group_as(&paths, "g-b", &[("b-1", "u3"), ("b-2", "u4")]);

        let outcome = execute_trim_batch(
            &paths,
            WbVariant::Cn,
            &["g-a".to_string(), "g-b".to_string()],
            TrimPolicy {
                turns: 2,
                max_lines: 0,
            },
            |_| false,
        )
        .unwrap();
        assert_eq!(outcome.trimmed, 2, "每组各截 1 份");
        let dir = PathBuf::from(&outcome.dir);
        assert!(dir.join("g-a").join(MANIFEST_NAME).is_file());
        assert!(dir.join("g-b").join(MANIFEST_NAME).is_file());

        // 处理记录应与备份解耦：删掉备份后仍要认出这两组已处理。
        let done = trimmed_group_ids(&paths);
        assert!(done.contains("g-a") && done.contains("g-b"), "{done:?}");

        let restored = restore_trim(&paths, &dir).unwrap();
        assert_eq!(restored.restored, 2, "整批回滚应覆盖两个组");
        // 回滚后必须销掉「已处理」标记，否则这两组会被永久跳过（对批次目录也成立）。
        let after = trimmed_group_ids(&paths);
        assert!(
            !after.contains("g-a") && !after.contains("g-b"),
            "{after:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 体积相同但正文末条时间戳不同：也是分叉，不能只看体积。
    #[test]
    fn divergent_group_detected_by_last_timestamp_without_volume_gap() {
        let (root, paths) = sandbox("divergent-ts");
        for (sid, uid, ts) in [
            ("s-a", "uid-1", 1_000),
            ("s-b", "uid-2", 2_000),
            ("s-c", "uid-3", 3_000),
        ] {
            let conn = Connection::open(paths.workbuddy_db()).unwrap();
            conn.execute(
                "INSERT INTO sessions (id, user_id, title, status) VALUES (?1, ?2, 't', 0)",
                rusqlite::params![sid, uid],
            )
            .unwrap();
            let dir = paths.projects_dir().join("ws");
            std::fs::create_dir_all(&dir).unwrap();
            let mut content = String::new();
            for turn in 0..4 {
                content.push_str(&format!(
                    "{{\"type\":\"message\",\"role\":\"user\",\"t\":{turn}}}\n"
                ));
                for step in 0..4 {
                    content.push_str(&format!(
                        "{{\"type\":\"function_call\",\"t\":{turn},\"s\":{step},\"pad\":\"{}\"}}\n",
                        "x".repeat(200)
                    ));
                }
                if turn == 3 {
                    content.push_str(&format!(
                        "{{\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{ts}}}\n"
                    ));
                }
            }
            std::fs::write(dir.join(format!("{sid}.jsonl")), content).unwrap();
        }
        seed_group(
            &paths,
            &[("s-a", "uid-1"), ("s-b", "uid-2"), ("s-c", "uid-3")],
        );

        let plan = plan_trim(
            &paths,
            WbVariant::Cn,
            "g-1",
            TrimPolicy {
                turns: 3,
                max_lines: 0,
            },
        )
        .unwrap();
        let hint = plan.divergent_hint.as_deref().unwrap_or_default();
        assert!(hint.contains("末条时间戳"), "{hint}");

        let _ = std::fs::remove_dir_all(root);
    }

    /// 分叉组（各副本不是同一段对话）默认拒绝截断：那不是删重复，是删各分支独有历史。
    #[test]
    fn divergent_group_is_refused_by_default() {
        let (root, paths) = sandbox("divergent");
        // 三个副本的「每轮体积」分别 2/6/12 行 → 尾巴体积差数倍，明显不是同一段对话。
        // 必须 ≥3 个成员：保留 1 份后还要剩 ≥2 份才便于比较。
        add_member_body_with_turn_size(&paths, "s-a", "uid-1", 4, 2);
        add_member_body_with_turn_size(&paths, "s-b", "uid-2", 4, 6);
        add_member_body_with_turn_size(&paths, "s-c", "uid-3", 4, 12);
        seed_group(
            &paths,
            &[("s-a", "uid-1"), ("s-b", "uid-2"), ("s-c", "uid-3")],
        );

        let plan = plan_trim(
            &paths,
            WbVariant::Cn,
            "g-1",
            TrimPolicy {
                turns: 3,
                max_lines: 0,
            },
        )
        .unwrap();
        assert!(
            plan.divergent_hint.is_some(),
            "应识别为分叉：{:?}",
            plan.divergent_hint
        );

        let refused = execute_trim(
            &paths,
            WbVariant::Cn,
            "g-1",
            TrimPolicy {
                turns: 3,
                max_lines: 0,
            },
            |_| false,
        );
        assert!(refused.is_err(), "分叉组默认必须拒绝");
        assert!(refused.unwrap_err().contains("分叉"));

        // 显式放行后才会执行。
        let allowed = execute_trim_into(
            &paths,
            WbVariant::Cn,
            "g-1",
            TrimPolicy {
                turns: 3,
                max_lines: 0,
            },
            |_| false,
            None,
            true,
        );
        assert!(allowed.is_ok(), "{allowed:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 截断后又被继续对话写过：回滚必须拒绝覆盖，否则会冲掉新消息。
    #[test]
    fn restore_refuses_when_body_was_written_after_trim() {
        let (root, paths) = sandbox("changed");
        add_member_body(&root, &paths, "s-a", "uid-1", 300);
        add_member_body(&root, &paths, "s-b", "uid-2", 300);
        seed_group(&paths, &[("s-a", "uid-1"), ("s-b", "uid-2")]);

        let outcome = execute_trim(
            &paths,
            WbVariant::Cn,
            "g-1",
            TrimPolicy {
                turns: 2,
                max_lines: 10,
            },
            |_| false,
        )
        .unwrap();
        // 模拟「截断后用户在这份会话里继续聊了两句」
        let mut target = None;
        for name in ["s-a.jsonl", "s-b.jsonl"] {
            let path = paths.projects_dir().join("ws").join(name);
            if std::fs::read_to_string(&path).unwrap().lines().count() < 300 {
                target = Some(path);
            }
        }
        let target = target.expect("应有一份被截断");
        let mut text = std::fs::read_to_string(&target).unwrap();
        text.push_str("{\"i\":9999}\n");
        std::fs::write(&target, text).unwrap();

        let restored = restore_trim(&paths, Path::new(&outcome.dir)).unwrap();
        assert_eq!(restored.restored, 0);
        assert_eq!(restored.changed_on_disk, 1);
        assert!(
            std::fs::read_to_string(&target).unwrap().contains("9999"),
            "不得覆盖新写入的内容"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 无尾随换行的文件：最后一行也要保留。
    #[test]
    fn tail_without_trailing_newline() {
        let path = temp_file("d.jsonl", "{\"a\":1}\n{\"a\":2}");
        let (tail, _) = read_tail_lines(&path, 1).unwrap();
        let text = String::from_utf8(tail).unwrap();
        assert_eq!(text.trim_end_matches('\n'), "{\"a\":2}");
    }

    /// 批量计划（只读）：只有「有可截断副本」的组进候选，单成员组计入 skippedNothing；
    /// 预算为 0 时仍取第一个组——否则大组永远轮不到。
    #[test]
    fn batch_plan_selects_candidates_and_reports_skips() {
        let (root, paths) = sandbox("batch-plan");
        add_member_body(&root, &paths, "p-a", "u1", 300);
        add_member_body(&root, &paths, "p-b", "u2", 300);
        seed_group_as(&paths, "g-pair", &[("p-a", "u1"), ("p-b", "u2")]);
        add_member_body(&root, &paths, "p-c", "u3", 300);
        seed_group_as(&paths, "g-single", &[("p-c", "u3")]);
        for sid in ["p-a", "p-b", "p-c"] {
            age_body(&paths, sid);
        }

        let plan = plan_trim_batch(
            &paths,
            WbVariant::Cn,
            1.0,
            TrimPolicy {
                turns: 2,
                max_lines: 0,
            },
        )
        .unwrap();
        assert_eq!(plan.candidates.len(), 1);
        assert_eq!(plan.candidates[0].group_id, "g-pair");
        assert_eq!(plan.candidates[0].to_trim, 1, "只截非完整的那份");
        assert!(plan.candidates[0].freed_bytes > 0);
        assert_eq!(plan.skipped_nothing, 1, "单成员组没有可截断副本");
        assert!(plan.freed_bytes <= plan.picked_bytes);

        // 预算 0：仍要取第一个组，否则大组会被预算永久挡住。
        let tight = plan_trim_batch(
            &paths,
            WbVariant::Cn,
            0.0,
            TrimPolicy {
                turns: 2,
                max_lines: 0,
            },
        )
        .unwrap();
        assert_eq!(tight.candidates.len(), 1, "{:?}", tight.candidates);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 写路径必须持档位锁：同档位已有操作在跑时，截断要直接拒绝而不是硬写。
    ///
    /// 2026-12-05 审计发现：`restore_trim` 上锁、`execute_trim*` 裸奔，
    /// 与复制/同步并发时会交错写同一批 jsonl。本用例锁住这条边界。
    #[test]
    fn execute_refuses_when_variant_lock_is_held() {
        let (root, paths) = sandbox("trim-lock");
        add_member_body(&root, &paths, "k-a", "u1", 300);
        add_member_body(&root, &paths, "k-b", "u2", 300);
        seed_group(&paths, &[("k-a", "u1"), ("k-b", "u2")]);
        let policy = TrimPolicy {
            turns: 2,
            max_lines: 0,
        };

        let held =
            crate::modules::session_link::try_acquire_variant_ops_lock(&paths, WbVariant::Cn)
                .expect("应先拿到锁");
        let err = execute_trim(&paths, WbVariant::Cn, "g-1", policy, |_| false).unwrap_err();
        assert!(
            err.contains("操作") || err.contains("锁") || err.contains("占用"),
            "拒绝原因应说明锁被占用：{err}"
        );
        let batch_err =
            execute_trim_batch(&paths, WbVariant::Cn, &["g-1".to_string()], policy, |_| {
                false
            })
            .unwrap_err();
        assert!(!batch_err.is_empty(), "批量入口同样要拒绝");
        drop(held);

        // 锁释放后必须能正常执行，证明拒绝来自锁而不是别的检查。
        assert!(execute_trim(&paths, WbVariant::Cn, "g-1", policy, |_| false).is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 正在写的组必须跳过：用户正在聊的对话不能被截成 3 轮。
    /// 窗口过后（mtime 调旧）自动恢复候选，不需要人工解除。
    #[test]
    fn batch_plan_skips_recently_written_groups() {
        let (root, paths) = sandbox("batch-plan-active");
        add_member_body(&root, &paths, "a-1", "u1", 300);
        add_member_body(&root, &paths, "a-2", "u2", 300);
        seed_group(&paths, &[("a-1", "u1"), ("a-2", "u2")]);
        let policy = TrimPolicy {
            turns: 2,
            max_lines: 0,
        };

        // 刚写完：视为正在使用，跳过。
        let plan = plan_trim_batch(&paths, WbVariant::Cn, 1.0, policy).unwrap();
        assert!(plan.candidates.is_empty(), "{:?}", plan.candidates);
        assert_eq!(plan.skipped_active, 1);

        // 调旧到窗口外：重新进入候选。
        age_body(&paths, "a-1");
        age_body(&paths, "a-2");
        let plan = plan_trim_batch(&paths, WbVariant::Cn, 1.0, policy).unwrap();
        assert_eq!(plan.candidates.len(), 1, "{:?}", plan.candidates);
        assert_eq!(plan.skipped_active, 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 清单必须带 seq/op，且回滚顺序是**倒序**；旧清单（无这两个字段）也要能解析。
    #[test]
    fn manifest_records_sequence_and_restores_in_reverse() {
        let (root, paths) = sandbox("seq");
        add_member_body(&root, &paths, "sx-a", "u1", 300);
        add_member_body(&root, &paths, "sx-b", "u2", 300);
        seed_group(&paths, &[("sx-a", "u1"), ("sx-b", "u2")]);

        let outcome = execute_trim(
            &paths,
            WbVariant::Cn,
            "g-1",
            TrimPolicy {
                turns: 2,
                max_lines: 0,
            },
            |_| false,
        )
        .unwrap();
        let manifest_path = std::path::PathBuf::from(&outcome.dir).join(MANIFEST_NAME);
        let raw = std::fs::read_to_string(&manifest_path).unwrap();
        let manifest: TrimManifest = serde_json::from_str(&raw).unwrap();
        assert!(!manifest.entries.is_empty());
        for (index, entry) in manifest.entries.iter().enumerate() {
            assert_eq!(entry.seq, Some(index), "seq 必须按数组顺序编号");
            assert!(entry.op.is_some(), "op 必须写入");
        }
        // 倒序：最后一条排在最前
        let ordered = restore_order(&manifest.entries);
        assert_eq!(ordered.len(), manifest.entries.len());
        assert_eq!(
            ordered.first().and_then(|e| e.seq),
            Some(manifest.entries.len() - 1)
        );

        // 旧清单兼容：从真实清单里删掉 seq/op 后再解析（保证其它必填字段齐全）。
        let mut value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        if let Some(entries) = value.get_mut("entries").and_then(|v| v.as_array_mut()) {
            for entry in entries.iter_mut() {
                if let Some(map) = entry.as_object_mut() {
                    map.remove("seq");
                    map.remove("op");
                }
            }
        }
        let legacy: TrimManifest = serde_json::from_value(value).unwrap();
        assert!(legacy.entries.iter().all(|e| e.seq.is_none()));
        let legacy_order = restore_order(&legacy.entries);
        let mut expected: Vec<&str> = legacy
            .entries
            .iter()
            .map(|e| e.session_id.as_str())
            .collect();
        expected.reverse();
        let got: Vec<&str> = legacy_order.iter().map(|e| e.session_id.as_str()).collect();
        assert_eq!(got, expected, "无 seq 的旧清单必须按数组倒序回滚");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 执行过的组不再进候选（以处理记录为准，与备份目录是否存在无关）。
    #[test]
    fn batch_plan_skips_already_trimmed_groups() {
        let (root, paths) = sandbox("batch-plan-done");
        add_member_body(&root, &paths, "q-a", "u1", 300);
        add_member_body(&root, &paths, "q-b", "u2", 300);
        seed_group_as(&paths, "g-q", &[("q-a", "u1"), ("q-b", "u2")]);
        for sid in ["q-a", "q-b"] {
            age_body(&paths, sid);
        }

        let policy = TrimPolicy {
            turns: 2,
            max_lines: 0,
        };
        execute_trim_batch(&paths, WbVariant::Cn, &["g-q".to_string()], policy, |_| {
            false
        })
        .unwrap();

        let plan = plan_trim_batch(&paths, WbVariant::Cn, 1.0, policy).unwrap();
        assert!(plan.candidates.is_empty(), "{:?}", plan.candidates);
        assert_eq!(plan.skipped_existing, 1);

        let _ = std::fs::remove_dir_all(&root);
    }
}
