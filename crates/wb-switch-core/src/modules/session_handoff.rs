//! 「接续副本」的**只读测算**：换账号继续一段长对话，需要多大成本。
//!
//! 背景：本机 18 个号都在用，遇到限额就换号继续同一段对话；而一段长对话的正文可达
//! 900 MB，逐个账号复制会让占用按月增长 20 GB 以上（实测 10 月 20.58 GB / 11 月 23.96 GB）。
//! 真正需要的只是「最近的上下文」，不是整段历史。
//!
//! 本模块只回答一个问题：**如果只带最近 N 轮用户消息，体积是多少**。
//! 写路径（真的在另一账号生成接续副本）暂不实现——它涉及产品语义（是否登记关联组、
//! 标题如何标注、与完整副本如何共存），需先定口径。

use serde::Serialize;
use serde_json::{json, Value};

use super::session::SessionPaths;
use super::session_link;
use super::storage_trim::{read_tail_by_turns, TrimPolicy};
use crate::modules::account;

/// 一个会话的接续成本测算。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffPlan {
    pub session_id: String,
    /// 正文完整体积。
    pub full_bytes: u64,
    /// 只带最近 `turns` 轮用户消息时的体积。
    pub tail_bytes: u64,
    pub turns: usize,
    /// 截取后预计占完整正文的比例（0–1）。
    pub ratio: f64,
    /// 该会话所在关联组（不在组里为 None）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// 组内已有该会话副本的账号数（含自己）。
    pub members: usize,
    pub advice: String,
}

/// 只读测算：给定会话，算出「接续副本」的体积。
pub fn plan_handoff(
    paths: &SessionPaths,
    session_id_prefix: &str,
    turns: usize,
) -> Result<HandoffPlan, String> {
    let prefix = session_id_prefix.trim();
    if prefix.is_empty() {
        return Err("缺少会话 id".to_string());
    }
    let turns = turns.max(1);
    // 允许只给前缀：会话 id 很长，命令行里逐字复制容易错。
    let (session_id, body) = find_body_by_prefix(paths, prefix)?;
    let full_bytes = std::fs::metadata(&body).map(|m| m.len()).unwrap_or(0);
    let (tail, _) = read_tail_by_turns(
        &body,
        TrimPolicy {
            turns,
            max_lines: 0,
        },
    )?;
    let tail_bytes = tail.len() as u64;

    let (group_id, members) = match session_link::load_store(paths) {
        session_link::StoreState::Ready(store) => {
            let found = store
                .groups
                .iter()
                .find(|group| group.members.iter().any(|m| m.session_id == session_id));
            match found {
                Some(group) => (
                    Some(group.id.clone()),
                    group
                        .members
                        .iter()
                        .filter(|m| m.state == session_link::MemberState::Active)
                        .count(),
                ),
                None => (None, 1),
            }
        }
        _ => (None, 1),
    };

    let ratio = if full_bytes > 0 {
        tail_bytes as f64 / full_bytes as f64
    } else {
        0.0
    };
    let advice = format!(
        "完整正文 {:.1} MB，只带最近 {} 轮用户消息约 {:.2} MB（{:.2}%）。\
该会话在 {} 个账号里有副本{}。换账号继续时用接续副本，可把一次复制的占用从 {:.1} MB 降到 {:.2} MB。",
        full_bytes as f64 / 1024.0 / 1024.0,
        turns,
        tail_bytes as f64 / 1024.0 / 1024.0,
        ratio * 100.0,
        members,
        group_id
            .as_deref()
            .map(|id| format!("（关联组 {}…）", &id[..8.min(id.len())]))
            .unwrap_or_default(),
        full_bytes as f64 / 1024.0 / 1024.0,
        tail_bytes as f64 / 1024.0 / 1024.0
    );

    Ok(HandoffPlan {
        session_id,
        full_bytes,
        tail_bytes,
        turns,
        ratio,
        group_id,
        members,
        advice,
    })
}

// ---------------------------------------------------------------------------
// 写路径：把「刚复制出来的副本」改造成接续副本（截尾 + 交接简报）
// ---------------------------------------------------------------------------

/// 交接简报（纯文本，Markdown）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffBrief {
    pub session_id: String,
    pub title: String,
    pub turns: usize,
    /// 简报正文（可直接粘到新会话里）。
    pub markdown: String,
}

/// 成形结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContinuationShape {
    pub session_id: String,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub brief_path: String,
}

fn read_jsonl(path: &std::path::Path) -> Result<Vec<serde_json::Value>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("读取正文失败：{e}"))?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
            out.push(value);
        }
    }
    Ok(out)
}

/// 生成交接简报：**只用文件里的事实**，需要人工判断的三节明确留空。
///
/// 为什么不自动「总结」：总结要么调模型（本工具不联网、不发正文），要么靠规则猜，
/// 猜出来的「已决策/待办」比没有更危险。所以这里给出可核对的事实 + 明确的填空位。
pub fn build_brief(
    paths: &SessionPaths,
    session_id_prefix: &str,
    turns: usize,
) -> Result<HandoffBrief, String> {
    let turns = turns.max(1);
    let (session_id, body) = find_body_by_prefix(paths, session_id_prefix)?;
    let records = read_jsonl(&body)?;
    let title = super::session::find_project_jsonl(paths, &session_id)
        .and_then(|_| session_title(paths, &session_id))
        .unwrap_or_else(|| "（无标题）".to_string());

    let user_texts: Vec<String> = records
        .iter()
        .filter(|r| {
            r.get("type").and_then(|v| v.as_str()) == Some("message")
                && r.get("role").and_then(|v| v.as_str()) == Some("user")
        })
        .map(|r| unescape_html(&strip_injected(&flatten_content(r.get("content")))))
        .filter(|s| !s.trim().is_empty() && !is_tool_echo(s))
        .collect();
    let pick: Vec<&String> = user_texts.iter().rev().take(turns).collect::<Vec<_>>();
    let recent: Vec<String> = pick.into_iter().rev().map(|s| clip(s, 300)).collect();
    let first_ms = records
        .first()
        .and_then(|r| r.get("timestamp"))
        .and_then(|v| v.as_i64());
    let last_ms = records
        .last()
        .and_then(|r| r.get("timestamp"))
        .and_then(|v| v.as_i64());

    let mut md = String::new();
    md.push_str("# 交接简报（接续副本）\n\n");
    md.push_str(&format!("- 原标题：{title}\n"));
    md.push_str(&format!(
        "- 原会话：{}\n",
        &session_id[..8.min(session_id.len())]
    ));
    md.push_str(&format!(
        "- 原对话规模：{} 条记录 / {} 条用户消息\n",
        records.len(),
        user_texts.len()
    ));
    if let (Some(a), Some(b)) = (first_ms, last_ms) {
        md.push_str(&format!("- 时间跨度：{} → {}\n", stamp(a), stamp(b)));
    }
    md.push_str("\n## 需要你补充的三节（这三节决定接续是否安全）\n\n");
    md.push_str("1. **硬约束**：早期说过、后面必须一直遵守的要求（例：不要推送 / 不要删某目录 / 只改 D 盘副本）。\n");
    md.push_str("2. **已决策**：已经选定并否决替代方案的做法（模型看不到就会被重做一遍）。\n");
    md.push_str("3. **待办与现状**：已经完成到哪、下一步做什么、有没有未验证的推断。\n");
    md.push_str("\n## 最近几轮用户消息（原文，供核对）\n\n");
    for (index, text) in recent.iter().enumerate() {
        md.push_str(&format!("{}. {}\n", index + 1, text.replace('\n', " ")));
    }
    md.push_str(
        "\n> 本简报由工具按文件事实生成，**未做自动总结**：三节填空必须人工确认后再接续。\n",
    );

    Ok(HandoffBrief {
        session_id,
        title,
        turns,
        markdown: md,
    })
}

fn session_title(paths: &SessionPaths, session_id: &str) -> Option<String> {
    let conn = super::session::open_db(&paths.workbuddy_db(), true)?;
    conn.query_row(
        "SELECT COALESCE(NULLIF(custom_title,''), title, '') FROM sessions WHERE id = ?1",
        [session_id],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .filter(|t| !t.trim().is_empty())
}

/// 消息内容可能是字符串，也可能是 block 数组；统一压成文本。
fn flatten_content(value: Option<&serde_json::Value>) -> String {
    match value {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.get("text")
                    .and_then(|t| t.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| item.as_str().map(|s| s.to_string()))
            })
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// 去掉客户端注入的块（`<system-reminder>` / `<user_info>` 等），只留用户真正说的话。
///
/// 为什么必须做：实测用户消息内容以 `<system-reminder data-role="user-context">` 开头，
/// 直接截断会得到一堆注入上下文，简报里看起来「有内容」其实毫无信息量。
fn strip_injected(text: &str) -> String {
    const BLOCKS: [&str; 12] = [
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
    let mut out = text.to_string();
    for tag in BLOCKS {
        loop {
            let open = format!("<{tag}");
            let Some(start) = out.find(&open) else { break };
            let close_tag = format!("</{tag}>");
            let end = match out[start..].find(&close_tag) {
                Some(offset) => start + offset + close_tag.len(),
                None => {
                    // 没有闭合：从开标签处一直删到结尾，避免把注入内容当正文。
                    out.truncate(start);
                    break;
                }
            };
            out.replace_range(start..end, " ");
        }
    }
    // 折叠空白，去掉零散尖括号残留。
    out.split_whitespace()
        .filter(|part| !part.starts_with('<') && !part.ends_with('>'))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 反转义正文里的 HTML 实体（客户端把内容按 HTML 转义存储）。
pub(crate) fn unescape_html(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// 判断一条 role=user 记录其实是「工具回报」而不是用户发言。
///
/// 实测该客户端把命令结果也记成 user 消息（`command "..." completed with exit code`），
/// 若不剔除，简报里「最近几轮用户消息」会全是工具日志。
pub(crate) fn is_tool_echo(text: &str) -> bool {
    let head = text.trim_start();
    head.starts_with("command \"")
        || head.starts_with("[tool]")
        || head.starts_with("<tool")
        || head.contains("completed with exit code")
        || head.contains("File created successfully")
        || head.contains("has been updated")
}

fn clip(text: &str, limit: usize) -> String {
    let flat = text.trim();
    if flat.chars().count() <= limit {
        return flat.to_string();
    }
    let head: String = flat.chars().take(limit).collect();
    format!("{head}…")
}

fn stamp(ms: i64) -> String {
    let secs = if ms > 1_000_000_000_000 {
        ms / 1000
    } else {
        ms
    };
    // 不引入时区依赖：给 UTC 日期，够用于核对时间范围。
    let days = secs / 86_400;
    let rem = secs % 86_400;
    format!(
        "第 {} 天 {:02}:{:02}Z",
        days,
        rem / 3600,
        (rem % 3_600) / 60
    )
}

/// 把「已复制出来的副本」改造成接续副本：正文只留最近 `turns` 轮，并落一份简报文件。
///
/// 只动**目标副本**，绝不动源会话。简报写成独立文件而不是往正文里塞记录：
/// 伪造客户端记录格式的风险远大于收益（客户端如何校验首条记录没有文档）。
pub fn shape_continuation(
    paths: &SessionPaths,
    new_session_id: &str,
    policy: TrimPolicy,
    brief: &HandoffBrief,
) -> Result<ContinuationShape, String> {
    let body = super::session::find_project_jsonl(paths, new_session_id)
        .ok_or_else(|| "找不到刚复制出来的正文".to_string())?;
    let before = std::fs::metadata(&body).map(|m| m.len()).unwrap_or(0);
    let (tail, _) = read_tail_by_turns(&body, policy)?;
    if (tail.len() as u64) < before {
        let temp = body.with_extension("jsonl.tail-tmp");
        std::fs::write(&temp, &tail).map_err(|e| format!("写入临时正文失败：{e}"))?;
        if let Err(error) = std::fs::rename(&temp, &body) {
            if let Err(cleanup) = std::fs::remove_file(&temp) {
                crate::modules::error_log::record(
                    "handoff",
                    "清理接续临时正文失败",
                    &format!("{}：{cleanup}", temp.display()),
                );
            }
            return Err(format!("替换接续正文失败：{error}"));
        }
    }
    let brief_dir = paths.store_root.join("handoff-briefs");
    std::fs::create_dir_all(&brief_dir).map_err(|e| format!("创建简报目录失败：{e}"))?;
    let brief_path = brief_dir.join(format!("{new_session_id}.md"));
    std::fs::write(&brief_path, &brief.markdown).map_err(|e| format!("写入简报失败：{e}"))?;

    Ok(ContinuationShape {
        session_id: new_session_id.to_string(),
        before_bytes: before,
        after_bytes: tail.len() as u64,
        brief_path: brief_path.display().to_string(),
    })
}

/// 前置检查结果：目标账号是否已有一段「同一段对话」且登记在**别的组**里。
///
/// 为什么必须前置：复制路径会做内容等价判定，若目标已有等价副本，它会试图把那个
/// 会话登记进源会话的组——而存储不变量是「一个会话只能属于一个组」，于是整次复制被拒，
/// 用户只看到一坨 JSON。实测就撞上过（报错「同时属于多个同步组」）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetConflict {
    pub target_session_id: String,
    pub title: String,
    /// 该等价副本当前所在的组。
    pub other_group: String,
    /// 源会话所在的组。
    pub source_group: String,
    pub advice: String,
}

fn same_title_key(title: &str) -> String {
    title.trim().to_lowercase()
}

/// 纯判定：源组与「目标等价副本所在组」是否冲突。
pub(crate) fn group_conflict(
    source_group: Option<&str>,
    candidate: Option<(&str, &str)>,
) -> Option<String> {
    let (other_group, _) = candidate?;
    let source_group = source_group?;
    if other_group == source_group {
        return None;
    }
    Some(other_group.to_string())
}

/// 查目标账号里与源会话同标题、且已登记在别组的会话。
pub fn precheck_target(
    source_paths: &SessionPaths,
    target_paths: &SessionPaths,
    source_session_id: &str,
    target_uid: &str,
) -> Result<Option<TargetConflict>, String> {
    // 源组与源标题必须在**源档位**数据根里查：目标账号可能属于另一档位，
    // 拿目标库去查源会话会永远查不到，从而漏掉「同名对话已在别组」的冲突。
    let Some(source_group) = source_group_of(source_paths, source_session_id) else {
        return Ok(None);
    };
    let source_title = session_title(source_paths, source_session_id).unwrap_or_default();
    if source_title.trim().is_empty() {
        return Ok(None);
    }
    let Some(conn) = super::session::open_db(&target_paths.workbuddy_db(), true) else {
        return Ok(None);
    };
    let key = same_title_key(&source_title);
    let ids: Vec<String> = conn
        .prepare(
            "SELECT id FROM sessions WHERE user_id = ?1 AND deleted_at IS NULL \
             AND lower(trim(COALESCE(NULLIF(custom_title,''), title, ''))) = ?2",
        )
        .map_err(|e| format!("查询目标账号会话失败：{e}"))?
        .query_map([target_uid, key.as_str()], |row| row.get::<_, String>(0))
        .map_err(|e| format!("读取目标账号会话失败：{e}"))?
        .flatten()
        .collect();
    for id in ids {
        let other = source_group_of(target_paths, &id);
        if let Some(other_group) =
            group_conflict(Some(&source_group), other.as_deref().map(|g| (g, "")))
        {
            let advice = format!(
                "目标账号已有一段同名对话（{}…）并登记在另一个关联组 {}…。\
同一个会话不能同时属于两个组，因此这次复制会被存储校验拒绝。\
可选：① 直接在那个已有副本里继续；② 先把两个组合并/解除其中一个再复制；③ 换一个目标账号。",
                &id[..8.min(id.len())],
                &other_group[..8.min(other_group.len())]
            );
            return Ok(Some(TargetConflict {
                target_session_id: id,
                title: source_title.clone(),
                other_group,
                source_group,
                advice,
            }));
        }
    }
    Ok(None)
}

/// 会话当前所在的关联组（Active 成员）。
fn source_group_of(paths: &SessionPaths, session_id: &str) -> Option<String> {
    match session_link::load_store(paths) {
        session_link::StoreState::Ready(store) => store
            .groups
            .iter()
            .find(|group| {
                group.members.iter().any(|m| {
                    m.session_id == session_id && m.state == session_link::MemberState::Active
                })
            })
            .map(|group| group.id.clone()),
        _ => None,
    }
}

/// 把会话 id 前缀解析成完整 id（前缀必须唯一）。
pub fn resolve_session_id(paths: &SessionPaths, prefix: &str) -> Result<String, String> {
    find_body_by_prefix(paths, prefix).map(|(id, _)| id)
}

/// 按 id 前缀在数据根里找正文（前缀必须唯一）。
fn find_body_by_prefix(
    paths: &SessionPaths,
    prefix: &str,
) -> Result<(String, std::path::PathBuf), String> {
    let root = paths.projects_dir();
    let mut hits: Vec<(String, std::path::PathBuf)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Err(format!("数据根不可读：{}", root.display()));
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".jsonl") else {
                continue;
            };
            if stem.starts_with(prefix) {
                hits.push((stem.to_string(), path));
            }
        }
    }
    match hits.len() {
        0 => Err(format!("没有找到以 {prefix} 开头的会话正文")),
        1 => Ok(hits.remove(0)),
        _ => Err(format!(
            "前缀 {prefix} 命中 {} 个会话，请提供更长前缀",
            hits.len()
        )),
    }
}

/// 接续副本的完整预览/执行：源账号 → 目标账号。
///
/// `execute=false` 只返回计划、简报与目标冲突检查；`true` 才复制、截尾并落简报。
/// 目标账号可能是另一档位，复制与截尾必须用**目标档位**的路径（CLI 已踩过这个坑）。
pub fn handoff_to_account(
    source_acc: &Value,
    target_acc: &Value,
    session_prefix: &str,
    turns: usize,
    execute: bool,
) -> Result<Value, String> {
    let source_variant = account::variant_of(source_acc);
    let target_variant = account::variant_of(target_acc);
    let source_uid = account::get_str(source_acc, "uid").unwrap_or_default();
    let target_uid = account::get_str(target_acc, "uid").unwrap_or_default();
    if source_uid.is_empty() || target_uid.is_empty() {
        return Err("源账号或目标账号缺少 uid".to_string());
    }
    if source_uid == target_uid {
        return Err("目标账号与源账号相同".to_string());
    }
    let source_paths = SessionPaths::for_variant(source_variant);
    let target_paths = SessionPaths::for_variant(target_variant);
    let plan = plan_handoff(&source_paths, session_prefix, turns)?;
    let brief = build_brief(&source_paths, session_prefix, turns)?;
    let conflict = precheck_target(&source_paths, &target_paths, &brief.session_id, &target_uid)?;
    if !execute {
        return Ok(json!({
            "executed": false,
            "plan": plan,
            "brief": brief,
            "conflict": conflict,
            "sourceUid": source_uid,
            "targetUid": target_uid,
        }));
    }
    if let Some(conflict) = &conflict {
        return Err(conflict.advice.clone());
    }
    let report = super::session::copy_sessions_cross(
        source_acc,
        target_acc,
        std::slice::from_ref(&brief.session_id),
    )?;
    let new_id = report
        .get("copied")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("newId"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            format!(
                "复制没有产生新会话（可能已存在等价副本）：{}",
                serde_json::to_string(&report).unwrap_or_default()
            )
        })?;
    let shape = shape_continuation(
        &target_paths,
        &new_id,
        TrimPolicy {
            turns: turns.max(1),
            max_lines: 0,
        },
        &brief,
    )?;
    Ok(json!({
        "executed": true,
        "plan": plan,
        "brief": brief,
        "conflict": conflict,
        "copyReport": report,
        "shape": shape,
        "sourceUid": source_uid,
        "targetUid": target_uid,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::session::LinkNamespace;
    use crate::modules::session_link::{LinkGroup, LinkMember, MemberState};
    use crate::modules::variant::WbVariant;
    use rusqlite::Connection;
    use std::path::PathBuf;

    fn sandbox() -> (PathBuf, SessionPaths) {
        let base =
            std::env::temp_dir().join(format!("wb-handoff-{}", uuid::Uuid::new_v4().simple()));
        let data_root = base.join("data");
        let store_root = base.join("store");
        std::fs::create_dir_all(store_root.join("locks")).unwrap();
        std::fs::create_dir_all(data_root.join("projects")).unwrap();
        let paths = SessionPaths {
            store_root,
            data_root,
            auth_file: base.join("auth.info"),
            link_namespace: LinkNamespace::WorkBuddy,
        };
        (base, paths)
    }

    fn write_body(paths: &SessionPaths, sid: &str, turns: usize, per_turn: usize) {
        let dir = paths.projects_dir().join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        let mut content = String::new();
        for t in 0..turns {
            content.push_str(&format!(
                "{{\"type\":\"message\",\"role\":\"user\",\"t\":{t}}}\n"
            ));
            for s in 0..per_turn {
                content.push_str(&format!(
                    "{{\"type\":\"function_call\",\"t\":{t},\"s\":{s}}}\n"
                ));
            }
        }
        std::fs::write(dir.join(format!("{sid}.jsonl")), content).unwrap();
    }

    /// 测算能给出「完整 vs 接续」的对比，且接续明显更小。
    #[test]
    fn plan_reports_full_and_tail_sizes() {
        let (base, paths) = sandbox();
        write_body(&paths, "alpha-sample-0000", 10, 20);
        let plan = plan_handoff(&paths, "alpha-sample", 2).unwrap();
        assert!(plan.full_bytes > plan.tail_bytes);
        assert!(plan.ratio > 0.0 && plan.ratio < 1.0, "{}", plan.ratio);
        assert_eq!(plan.turns, 2);
        assert!(plan.group_id.is_none(), "不在组里时不应报 groupId");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 前缀命中多个会话时必须报错，不能猜。
    #[test]
    fn ambiguous_prefix_is_rejected() {
        let (base, paths) = sandbox();
        write_body(&paths, "dup-0001", 3, 2);
        write_body(&paths, "dup-0002", 3, 2);
        let error = plan_handoff(&paths, "dup-", 2).unwrap_err();
        assert!(error.contains("命中"), "{error}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 简报必须只用文件事实，且三节填空要显式标注「需人工补充」。
    #[test]
    fn brief_contains_facts_and_explicit_blanks() {
        let (base, paths) = sandbox();
        write_body(&paths, "beta-sample-0000", 5, 2);
        let brief = build_brief(&paths, "beta-sample", 3).unwrap();
        assert!(brief.markdown.contains("硬约束"), "必须留出处约束的位置");
        assert!(brief.markdown.contains("已决策"));
        assert!(brief.markdown.contains("待办与现状"));
        assert!(
            brief.markdown.contains("未做自动总结"),
            "要明确说明没做总结"
        );
        assert!(brief.markdown.contains("5 条记录"), "{}", brief.markdown);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 注入块必须被剔除：否则简报里全是 system-reminder，等于没有信息。
    #[test]
    fn brief_strips_injected_blocks() {
        let (base, paths) = sandbox();
        let dir = paths.projects_dir().join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        let mut content = String::new();
        content.push_str(
            "{\"type\":\"message\",\"role\":\"user\",\"content\":\"<system-reminder data-role=\\\"user-context\\\">噪音</system-reminder>我要把复制改成接续副本\"}\n",
        );
        content.push_str(
            "{\"type\":\"message\",\"role\":\"user\",\"content\":\"第二步：验证会话能不能继续\"}\n",
        );
        std::fs::write(dir.join("brief-sample-0000.jsonl"), content).unwrap();

        let brief = build_brief(&paths, "brief-sample", 2).unwrap();
        assert!(
            !brief.markdown.contains("system-reminder"),
            "{}",
            brief.markdown
        );
        assert!(!brief.markdown.contains("噪音"), "{}", brief.markdown);
        assert!(brief.markdown.contains("接续副本"), "{}", brief.markdown);
        assert!(brief.markdown.contains("能不能继续"), "{}", brief.markdown);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 同组不冲突、异组冲突、缺任一侧都不判冲突。
    #[test]
    fn group_conflict_rules() {
        assert!(group_conflict(None, Some(("g-2", ""))).is_none());
        assert!(group_conflict(Some("g-1"), None).is_none());
        assert!(
            group_conflict(Some("g-1"), Some(("g-1", ""))).is_none(),
            "同组不算冲突"
        );
        assert_eq!(
            group_conflict(Some("g-1"), Some(("g-2", ""))).as_deref(),
            Some("g-2")
        );
    }

    fn seed_title_db(paths: &SessionPaths, uid: &str, session_id: &str, title: &str) {
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (\
             id TEXT PRIMARY KEY, user_id TEXT, title TEXT, custom_title TEXT, deleted_at INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, user_id, title, custom_title, deleted_at) VALUES (?1, ?2, ?3, NULL, NULL)",
            rusqlite::params![session_id, uid, title],
        )
        .unwrap();
    }

    fn seed_group(paths: &SessionPaths, group_id: &str, uid: &str, session_id: &str) {
        session_link::with_link_store_write(paths, |store| {
            store.groups.push(LinkGroup {
                id: group_id.to_string(),
                variant: WbVariant::Cn,
                created_at: 1,
                members: vec![LinkMember {
                    member_id: format!("m-{group_id}"),
                    account_id: None,
                    uid: uid.to_string(),
                    session_id: session_id.to_string(),
                    variant: None,
                    state: MemberState::Active,
                    linked_at: 1,
                    last_synced_at: None,
                }],
                pair_bases: Vec::new(),
            });
            Ok(())
        })
        .unwrap();
    }

    /// 源与目标在不同数据根时，源组必须从源库查；旧实现拿目标库查会漏掉冲突。
    #[test]
    fn precheck_target_uses_source_root_for_source_group() {
        let (source_base, source_paths) = sandbox();
        let (target_base, target_paths) = sandbox();
        write_body(&source_paths, "source-session", 1, 1);
        write_body(&target_paths, "target-session", 1, 1);
        seed_title_db(&source_paths, "uid-source", "source-session", "同名标题");
        seed_title_db(&target_paths, "uid-target", "target-session", "同名标题");
        seed_group(&source_paths, "g-source", "uid-source", "source-session");
        seed_group(&target_paths, "g-target", "uid-target", "target-session");

        let conflict =
            precheck_target(&source_paths, &target_paths, "source-session", "uid-target")
                .unwrap()
                .expect("跨数据根应检出同名冲突");
        assert_eq!(conflict.target_session_id, "target-session");
        assert_eq!(conflict.source_group, "g-source");
        assert_eq!(conflict.other_group, "g-target");

        let _ = std::fs::remove_dir_all(source_base);
        let _ = std::fs::remove_dir_all(target_base);
    }

    /// 工具回报（也被记成 role=user）必须剔除，否则简报全是命令日志。
    #[test]
    fn brief_skips_tool_echoes() {
        let (base, paths) = sandbox();
        let dir = paths.projects_dir().join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        let content = [
            "{\"type\":\"message\",\"role\":\"user\",\"content\":\"command &quot;ls&quot; completed with exit code 0\"}",
            "{\"type\":\"message\",\"role\":\"user\",\"content\":\"请把复制改成接续副本\"}",
        ]
        .join("\n");
        std::fs::write(dir.join("shape-sample-0000.jsonl"), content).unwrap();

        let brief = build_brief(&paths, "shape-sample", 3).unwrap();
        assert!(brief.markdown.contains("接续副本"), "{}", brief.markdown);
        assert!(
            !brief.markdown.contains("completed with exit code"),
            "{}",
            brief.markdown
        );
        assert!(
            !brief.markdown.contains("&quot;"),
            "HTML 实体要反转义：{}",
            brief.markdown
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 成形：正文只剩最近 N 轮，简报落到 handoff-briefs/，且不动源会话。
    #[test]
    fn shape_trims_copy_and_writes_brief() {
        let (base, paths) = sandbox();
        write_body(&paths, "copy-sample-0000", 6, 10);
        let brief = build_brief(&paths, "copy-sample", 2).unwrap();
        let shape = shape_continuation(
            &paths,
            "copy-sample-0000",
            TrimPolicy {
                turns: 2,
                max_lines: 0,
            },
            &brief,
        )
        .unwrap();
        assert!(
            shape.after_bytes < shape.before_bytes,
            "{}",
            shape.after_bytes
        );
        let body = super::find_body_by_prefix(&paths, "copy-sample").unwrap().1;
        let recs = read_jsonl(&body).unwrap();
        let users = recs
            .iter()
            .filter(|r| r.get("role").and_then(|v| v.as_str()) == Some("user"))
            .count();
        assert_eq!(users, 2, "应只剩 2 轮用户消息");
        assert!(std::path::Path::new(&shape.brief_path).is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 找不到正文时给人话，不是 panic。
    #[test]
    fn missing_body_is_reported() {
        let (base, paths) = sandbox();
        let error = plan_handoff(&paths, "nope", 2).unwrap_err();
        assert!(error.contains("没有找到"), "{error}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
