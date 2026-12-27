//! 空间残留清理：列出 WorkBuddy 中已删除但磁盘仍保留的会话产物，并移入工具回收站（可恢复）。
//!
//! WorkBuddy 5.x 的「永久删除会话 / 移除分组」只更新 `workbuddy.db` 状态位（软删），
//! 不会清理 `{数据根}/projects/{workspace}/` 下的正文、回滚日志与子代理目录；删除会话
//! 的永久清理也不含 `.file-rollback.ndjson`。日积月累会在磁盘留下可观的残留文件。
//!
//! 识别口径（只读扫描，不修改数据库）：
//! - `deletedSession`：`sessions` 表存在且 `deleted_at` 为正的软删会话，磁盘仍有产物；
//! - `orphanFiles`：`sessions` 表完全查不到该 id 的孤立产物（硬删 / 异常中断遗留）。
//!
//! 活跃会话（`deleted_at` 为空或非正）的产物一律忽略，即使同名文件出现在多个工作区，
//! 避免把正在使用的会话误判为残留。清理动作把重新扫描确认过的残留产物**移入工具回收站**
//! （`~/.wb-switch/trash`，可在「存储管理」恢复，默认保留 30 天），回收变空的工作区目录；
//! 数据库里的软删行留给 WorkBuddy 自身处理，不做物理删除。
//!
//! 账号筛选：`uid` 非空时仅保留归属该账号的软删会话。孤立产物在数据库中没有归属记录，
//! 无法判断属于哪个账号，因此始终保留并标注无归属，避免按账号筛选后彻底看不到。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::modules::process;
use crate::modules::session;
use crate::modules::variant::WbVariant;

const SESSION_ID_LEN: usize = 36;
const REASON_DELETED: &str = "deletedSession";
const REASON_ORPHAN: &str = "orphanFiles";

/// 单个会话产物（正文 / 回滚日志 / 关联文件 / 子代理目录）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidualArtifact {
    /// 磁盘绝对路径。
    pub path: String,
    /// 相对 `projects/` 的路径，统一使用 `/` 分隔（`{workspace}/{name}` 或 `{name}`）。
    pub relative_path: String,
    /// `body` | `rollback` | `dir` | `sidecar`。
    pub kind: String,
    /// 文件字节数或目录内可读文件总字节数（近似值，用于展示与释放量统计）。
    pub bytes: u64,
    pub is_dir: bool,
    pub modified_at: Option<i64>,
}

/// 一条可清理的残留会话。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidualSession {
    pub session_id: String,
    /// `deletedSession`（客户端已删除但磁盘有产物）或 `orphanFiles`（数据库无记录）。
    pub reason: String,
    pub title: Option<String>,
    pub uid: Option<String>,
    pub space_id: Option<String>,
    /// 所属空间名（包含已软删空间，便于用户辨认）。
    pub space_name: Option<String>,
    pub space_deleted: bool,
    pub cwd: Option<String>,
    pub deleted_at: Option<i64>,
    /// 出现该会话产物的 `projects/` 工作区目录名（去重）。
    pub workspaces: Vec<String>,
    pub total_bytes: u64,
    pub modified_at: Option<i64>,
    pub artifacts: Vec<ResidualArtifact>,
}

/// 残留扫描报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidualScanReport {
    pub variant: String,
    pub data_root: String,
    pub projects_dir: String,
    /// 扫描时 WorkBuddy 是否正在运行：仅作非阻断提醒（运行中部分残留文件可能被占用）。
    pub workbuddy_running: bool,
    pub items: Vec<ResidualSession>,
    pub total_bytes: u64,
}

/// 清理时的逐会话错误。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidualCleanError {
    pub session_id: String,
    pub message: String,
}

/// 清理结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidualCleanResult {
    pub variant: String,
    /// 完整清理成功（无错误）的会话数。
    pub removed_sessions: usize,
    pub removed_artifacts: usize,
    pub freed_bytes: u64,
    /// 因清理变空而被回收的工作区目录（相对 `projects/`）。
    pub removed_empty_dirs: Vec<String>,
    pub errors: Vec<ResidualCleanError>,
}

/// 扫描指定档位的残留会话产物（只读，不写任何文件）。
///
/// `uid` 非空时只返回归属该账号的软删会话；数据库无记录的孤立产物无法归属账号，
/// 仍会返回（界面标注「无归属记录」）。
pub fn scan_residuals(variant: WbVariant, uid: Option<&str>) -> Result<ResidualScanReport, String> {
    let mut report = scan_residuals_at(&variant.data_root(), variant, uid)?;
    report.workbuddy_running = process::is_workbuddy_running(variant);
    Ok(report)
}

fn scan_residuals_at(
    data_root: &Path,
    variant: WbVariant,
    uid: Option<&str>,
) -> Result<ResidualScanReport, String> {
    let db = data_root.join("workbuddy.db");
    if !db.is_file() {
        return Err(format!("未找到 WorkBuddy 会话数据库：{}", db.display()));
    }
    let Some(conn) = session::open_db(&db, true) else {
        return Err(format!("无法读取 WorkBuddy 会话数据库：{}", db.display()));
    };
    if !session::table_exists(&conn, "sessions") {
        return Err("会话数据库缺少 sessions 表，无法判断残留会话".to_string());
    }
    let indexed = load_db_index(&conn)?;
    let projects = data_root.join("projects");
    let found = collect_disk_artifacts(&projects)?;

    let uid_filter = uid.map(str::trim).filter(|value| !value.is_empty());
    let mut items: Vec<ResidualSession> = Vec::new();
    for (session_id, acc) in found {
        if indexed.active_ids.contains(&session_id) {
            continue;
        }
        let db_row = indexed.deleted_rows.get(&session_id);
        if let (Some(filter), Some(row)) = (uid_filter, db_row) {
            let owned = row
                .uid
                .as_deref()
                .map(str::trim)
                .is_some_and(|owner| owner.eq_ignore_ascii_case(filter));
            if !owned {
                continue;
            }
        }
        let (reason, row) = match db_row {
            Some(row) => (REASON_DELETED, Some(row)),
            None => (REASON_ORPHAN, None),
        };
        let mut artifacts = acc.artifacts;
        artifacts.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        let total_bytes = artifacts.iter().map(|a| a.bytes).sum();
        let modified_at = artifacts.iter().filter_map(|a| a.modified_at).max();
        let space_id = row.and_then(|r| nonempty_text(r.space_id.clone()));
        let (space_name, space_deleted) = space_id
            .as_deref()
            .and_then(|id| indexed.spaces.get(id))
            .map(|space| (space.name.clone(), space.deleted))
            .unwrap_or((None, false));
        items.push(ResidualSession {
            session_id,
            reason: reason.to_string(),
            title: row.and_then(|r| display_title(r.title.clone(), r.custom_title.clone())),
            uid: row.and_then(|r| nonempty_text(r.uid.clone())),
            space_id,
            space_name,
            space_deleted,
            cwd: row.and_then(|r| nonempty_text(r.cwd.clone())),
            deleted_at: row.and_then(|r| r.deleted_at.filter(|v| *v > 0)),
            workspaces: acc.workspaces,
            total_bytes,
            modified_at,
            artifacts,
        });
    }
    items.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    let total_bytes = items.iter().map(|item| item.total_bytes).sum();
    Ok(ResidualScanReport {
        variant: variant.as_str().to_string(),
        data_root: data_root.to_string_lossy().into_owned(),
        projects_dir: projects.to_string_lossy().into_owned(),
        workbuddy_running: false,
        items,
        total_bytes,
    })
}

/// 孤立产物宽限期：24 小时内仍有写入的孤立文件可能是客户端尚未提交数据库行的新会话。
const ORPHAN_GRACE_MS: i64 = 24 * 60 * 60 * 1000;

/// 纯函数：公开清理入口的额外安全闸（与底层执行层解耦，便于单测且不改变底层契约）。
fn check_residual_clean_preconditions(
    workbuddy_running: bool,
    report: &ResidualScanReport,
    requested_ids: &BTreeSet<String>,
    now_ms: i64,
) -> Result<(), String> {
    if workbuddy_running {
        return Err(
            "WorkBuddy 客户端正在运行，请先关闭客户端后再清理残留（运行中新建会话可能尚未写入数据库）"
                .to_string(),
        );
    }
    let recent_orphans: Vec<&str> = report
        .items
        .iter()
        .filter(|item| item.reason == REASON_ORPHAN && requested_ids.contains(&item.session_id))
        .filter(|item| {
            item.modified_at
                .is_some_and(|m| now_ms.saturating_sub(m) < ORPHAN_GRACE_MS)
        })
        .map(|item| item.session_id.as_str())
        .collect();
    if !recent_orphans.is_empty() {
        return Err(format!(
            "以下孤立产物 24 小时内仍有写入，可能属于正在创建或同步的会话，已拒绝清理：{}",
            recent_orphans.join("、")
        ));
    }
    Ok(())
}

/// 清理选中的残留会话产物：移入工具回收站（可恢复，默认保留 30 天），不做物理删除。
///
/// 安全约束：
/// - 仅客户端已退出且不含 24 小时内新写入的孤立产物时才执行；
/// - 只接受按同一账号口径扫描得到的残留 id；任何一项不再属于残留就整体拒绝、零移动；
/// - 移动前重新扫描并校验父目录仍位于 `projects/` 内，不碰符号链接与活跃会话；
/// - 不改数据库；移动后回收因此变空的工作区目录。
pub fn clean_residuals(
    variant: WbVariant,
    uid: Option<&str>,
    session_ids: &[String],
) -> Result<ResidualCleanResult, String> {
    if session_ids.is_empty() {
        return Err("请选择要清理的残留会话".to_string());
    }
    let mut requested: BTreeSet<String> = BTreeSet::new();
    for raw in session_ids {
        let sid = raw.trim();
        if !is_uuid_like(sid) {
            return Err(format!("无效的会话 id：{raw}"));
        }
        requested.insert(sid.to_string());
    }
    let root = variant.data_root();
    let running = process::is_workbuddy_running(variant);
    let report = scan_residuals_at(&root, variant, uid)?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default();
    check_residual_clean_preconditions(running, &report, &requested, now_ms)?;
    let paths = crate::modules::session::SessionPaths::for_variant(variant);
    clean_residuals_at_in(&root, &paths.store_root, variant, uid, session_ids)
}

/// 单测兼容入口：回收站也放在该测试数据根的临时目录下，绝不写真实 `~/.wb-switch`。
#[cfg(test)]
fn clean_residuals_at(
    data_root: &Path,
    variant: WbVariant,
    uid: Option<&str>,
    session_ids: &[String],
) -> Result<ResidualCleanResult, String> {
    clean_residuals_at_in(
        data_root,
        &data_root.join(".test-trash-store"),
        variant,
        uid,
        session_ids,
    )
}

/// 把选中的残留产物逐个会话移入 `store_root/trash`（多文件回收站条目），并回收变空的工作区目录。
fn clean_residuals_at_in(
    data_root: &Path,
    store_root: &Path,
    variant: WbVariant,
    uid: Option<&str>,
    session_ids: &[String],
) -> Result<ResidualCleanResult, String> {
    if session_ids.is_empty() {
        return Err("请选择要清理的残留会话".to_string());
    }
    let mut requested: BTreeSet<String> = BTreeSet::new();
    for raw in session_ids {
        let sid = raw.trim();
        if !is_uuid_like(sid) {
            return Err(format!("无效的会话 id：{raw}"));
        }
        requested.insert(sid.to_string());
    }
    // 执行前按同一账号口径重新扫描：任何一项不再是残留即整体拒绝、零移动。
    let report = scan_residuals_at(data_root, variant, uid)?;
    let residual: HashMap<&str, &ResidualSession> = report
        .items
        .iter()
        .map(|item| (item.session_id.as_str(), item))
        .collect();
    let missing: Vec<&str> = requested
        .iter()
        .map(String::as_str)
        .filter(|id| !residual.contains_key(id))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "以下会话已不再是残留项（可能已清理或重新变为活跃会话），已拒绝本次清理：{}",
            missing.join("、")
        ));
    }
    let projects_root = data_root.join("projects");
    let Ok(projects_canon) = std::fs::canonicalize(&projects_root) else {
        return Err(format!("无法解析工作区目录：{}", projects_root.display()));
    };

    let mut result = ResidualCleanResult {
        variant: variant.as_str().to_string(),
        removed_sessions: 0,
        removed_artifacts: 0,
        freed_bytes: 0,
        removed_empty_dirs: Vec::new(),
        errors: Vec::new(),
    };
    let mut touched_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for sid in &requested {
        let item = residual[sid.as_str()];
        let mut problems: Vec<String> = Vec::new();
        let mut verified: Vec<(PathBuf, u64)> = Vec::new();
        let mut vanished = 0usize;
        for artifact in &item.artifacts {
            let path = Path::new(&artifact.path);
            let Ok(meta) = std::fs::symlink_metadata(path) else {
                // 扫描后被客户端/其他程序清走的文件视为已不在残留位置，不算失败也不计入搬运量。
                vanished += 1;
                continue;
            };
            if meta.file_type().is_symlink() {
                problems.push(format!("符号链接不搬动，已跳过：{}", path.display()));
                continue;
            }
            let Some(parent) = path.parent() else {
                problems.push(format!("路径缺少父目录：{}", path.display()));
                continue;
            };
            let parent_canon = match std::fs::canonicalize(parent) {
                Ok(dir) => dir,
                Err(e) => {
                    problems.push(format!("无法确认目录 {}：{e}", parent.display()));
                    continue;
                }
            };
            if !parent_canon.starts_with(&projects_canon) {
                problems.push(format!("路径不在工作区目录内，已跳过：{}", path.display()));
                continue;
            }
            verified.push((path.to_path_buf(), artifact.bytes));
        }
        if verified.is_empty() {
            if problems.is_empty() {
                // 产物已全部消失：归入已处理并尝试回收空目录。
                result.removed_sessions += 1;
                result.removed_artifacts += vanished;
            } else {
                result.errors.push(ResidualCleanError {
                    session_id: sid.clone(),
                    message: problems.join("；"),
                });
            }
            continue;
        }
        let short = sid.get(..8).unwrap_or(sid.as_str());
        let label = match item
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            Some(title) => format!("残留会话：{title}（{}…）", short),
            None => format!("残留会话产物（{}…）", short),
        };
        let move_report = crate::modules::storage::move_files_to_trash(
            store_root,
            "residual",
            "session-residuals",
            &label,
            variant,
            &verified,
        );
        for (moved_path, _) in &move_report.moved {
            result.removed_artifacts += 1;
            if let Some(parent) = moved_path.parent() {
                if let Ok(canon) = std::fs::canonicalize(parent) {
                    if canon.starts_with(&projects_canon) {
                        touched_dirs.insert(canon);
                    }
                }
            }
        }
        result.freed_bytes = result.freed_bytes.saturating_add(move_report.bytes_moved);
        for (failed_path, reason) in &move_report.failed {
            problems.push(format!("{}：{}", failed_path.display(), reason));
        }
        if problems.is_empty() {
            result.removed_sessions += 1;
        } else {
            result.errors.push(ResidualCleanError {
                session_id: sid.clone(),
                message: problems.join("；"),
            });
        }
    }

    // 仅回收确实变空且位于 projects 下的工作区目录；remove_dir 对非空目录本身就不会删除。
    for dir in touched_dirs {
        if dir == projects_canon || !dir.starts_with(&projects_canon) {
            continue;
        }
        let is_empty = std::fs::read_dir(&dir)
            .ok()
            .and_then(|mut entries| entries.next())
            .is_none();
        if !is_empty {
            continue;
        }
        if std::fs::remove_dir(&dir).is_ok() {
            let relative = dir
                .strip_prefix(&projects_canon)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if !relative.is_empty() {
                result.removed_empty_dirs.push(relative);
            }
        }
    }
    Ok(result)
}

/// 从项目目录项名解析会话 UUID：接受 `{sid}` 与 `{sid}.*`，不匹配其它前缀。
fn session_id_from_name(name: &str) -> Option<&str> {
    if name.len() < SESSION_ID_LEN {
        return None;
    }
    let head = name.get(..SESSION_ID_LEN)?;
    if !is_uuid_like(head) {
        return None;
    }
    match name.as_bytes().get(SESSION_ID_LEN) {
        None | Some(b'.') => Some(head),
        Some(_) => None,
    }
}

fn is_uuid_like(value: &str) -> bool {
    if value.len() != SESSION_ID_LEN {
        return false;
    }
    value.bytes().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) {
            byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    })
}

fn artifact_kind(name: &str, session_id: &str, is_dir: bool) -> &'static str {
    if is_dir {
        "dir"
    } else if name == format!("{session_id}.jsonl") {
        "body"
    } else if name == format!("{session_id}.file-rollback.ndjson") {
        "rollback"
    } else {
        "sidecar"
    }
}

/// 返回 `(字节数, 最近修改毫秒时间戳)`；不跟随符号链接，无法读取的条目直接忽略。
fn path_stats(path: &Path) -> (u64, Option<i64>) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (0, None);
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64);
    if meta.file_type().is_symlink() {
        return (0, modified);
    }
    if meta.is_file() {
        return (meta.len(), modified);
    }
    if !meta.is_dir() {
        return (0, modified);
    }
    let mut bytes = 0u64;
    let mut latest = modified;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let (child_bytes, child_modified) = path_stats(&entry.path());
            bytes = bytes.saturating_add(child_bytes);
            latest = max_time(latest, child_modified);
        }
    }
    (bytes, latest)
}

fn max_time(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, b) => b,
    }
}

#[derive(Default)]
struct FoundSession {
    workspaces: Vec<String>,
    artifacts: Vec<ResidualArtifact>,
}

fn collect_disk_artifacts(projects: &Path) -> Result<BTreeMap<String, FoundSession>, String> {
    let mut found: BTreeMap<String, FoundSession> = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(projects) else {
        return Ok(found);
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if file_type.is_dir() {
            let Ok(children) = std::fs::read_dir(entry.path()) else {
                continue;
            };
            for child in children.flatten() {
                let Ok(child_type) = child.file_type() else {
                    continue;
                };
                if child_type.is_symlink() {
                    continue;
                }
                let child_name = child.file_name().to_string_lossy().into_owned();
                let Some(session_id) = session_id_from_name(&child_name) else {
                    continue;
                };
                push_artifact(
                    &mut found,
                    session_id,
                    &name,
                    &child_name,
                    &child.path(),
                    child_type.is_dir(),
                );
            }
        } else if file_type.is_file() {
            let Some(session_id) = session_id_from_name(&name) else {
                continue;
            };
            push_artifact(&mut found, session_id, "", &name, &entry.path(), false);
        }
    }
    Ok(found)
}

fn push_artifact(
    found: &mut BTreeMap<String, FoundSession>,
    session_id: &str,
    workspace: &str,
    name: &str,
    path: &Path,
    is_dir: bool,
) {
    let (bytes, modified_at) = path_stats(path);
    let entry = found.entry(session_id.to_string()).or_default();
    if !workspace.is_empty() && !entry.workspaces.iter().any(|w| w == workspace) {
        entry.workspaces.push(workspace.to_string());
    }
    let relative_path = if workspace.is_empty() {
        name.to_string()
    } else {
        format!("{workspace}/{name}")
    };
    entry.artifacts.push(ResidualArtifact {
        path: path.to_string_lossy().into_owned(),
        relative_path,
        kind: artifact_kind(name, session_id, is_dir).to_string(),
        bytes,
        is_dir,
        modified_at,
    });
}

struct SessionDbRow {
    title: Option<String>,
    custom_title: Option<String>,
    cwd: Option<String>,
    space_id: Option<String>,
    uid: Option<String>,
    deleted_at: Option<i64>,
}

struct SpaceLabel {
    name: Option<String>,
    deleted: bool,
}

struct DbIndex {
    active_ids: HashSet<String>,
    deleted_rows: HashMap<String, SessionDbRow>,
    spaces: HashMap<String, SpaceLabel>,
}

fn load_db_index(conn: &rusqlite::Connection) -> Result<DbIndex, String> {
    let title_expr = column_or_null(conn, "sessions", "title");
    let custom_expr = column_or_null(conn, "sessions", "custom_title");
    let cwd_expr = column_or_null(conn, "sessions", "cwd");
    let space_expr = column_or_null(conn, "sessions", "space_id");
    let uid_expr = column_or_null(conn, "sessions", "user_id");
    let deleted_expr = column_or_null(conn, "sessions", "deleted_at");
    let sql = format!(
        "SELECT id, {title_expr}, {custom_expr}, {cwd_expr}, {space_expr}, {uid_expr}, {deleted_expr} FROM sessions"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("读取会话表失败：{e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
            ))
        })
        .map_err(|e| format!("查询会话表失败：{e}"))?;
    let spaces = load_space_labels(conn);
    let mut index = DbIndex {
        active_ids: HashSet::new(),
        deleted_rows: HashMap::new(),
        spaces,
    };
    for row in rows.flatten() {
        let Some(id) = row.0 else {
            continue;
        };
        let id = id.trim().to_string();
        if id.is_empty() {
            continue;
        }
        let deleted_at = row.6;
        let is_deleted = deleted_at.is_some_and(|value| value > 0);
        if !is_deleted {
            index.active_ids.insert(id);
            continue;
        }
        index.deleted_rows.insert(
            id,
            SessionDbRow {
                title: row.1,
                custom_title: row.2,
                cwd: row.3,
                space_id: row.4,
                uid: row.5,
                deleted_at,
            },
        );
    }
    Ok(index)
}

fn load_space_labels(conn: &rusqlite::Connection) -> HashMap<String, SpaceLabel> {
    let mut labels = HashMap::new();
    if !session::table_exists(conn, "spaces") {
        return labels;
    }
    let name_expr = column_or_null(conn, "spaces", "name");
    let deleted_expr = column_or_null(conn, "spaces", "deleted_at");
    let sql = format!("SELECT id, {name_expr}, {deleted_expr} FROM spaces");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return labels;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<i64>>(2)?,
        ))
    }) else {
        return labels;
    };
    for (id, name, deleted_at) in rows.flatten() {
        let Some(id) = nonempty_text(id) else {
            continue;
        };
        labels.insert(
            id,
            SpaceLabel {
                name: nonempty_text(name),
                deleted: deleted_at.is_some_and(|value| value > 0),
            },
        );
    }
    labels
}

fn column_or_null(conn: &rusqlite::Connection, table: &str, column: &str) -> String {
    if column_exists(conn, table, column) {
        column.to_string()
    } else {
        "NULL".to_string()
    }
}

fn column_exists(conn: &rusqlite::Connection, table: &str, column: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    let names: Vec<String> = rows.flatten().collect();
    names.iter().any(|name| name == column)
}

fn nonempty_text(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn display_title(title: Option<String>, custom_title: Option<String>) -> Option<String> {
    nonempty_text(custom_title).or_else(|| nonempty_text(title))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    const ACTIVE_ID: &str = "11111111-1111-4111-8111-111111111111";
    const DELETED_ID: &str = "22222222-2222-4222-8222-222222222222";
    const DELETED_OTHER_UID: &str = "33333333-3333-4333-8333-333333333333";
    const ORPHAN_ID: &str = "44444444-4444-4444-8444-444444444444";
    const DELETED_NO_FILES: &str = "55555555-5555-4555-8555-555555555555";
    const UID_A: &str = "uid-a";
    const UID_B: &str = "uid-b";

    struct Fixture {
        root: PathBuf,
        projects: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn fixture(label: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "wb-switch-residual-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let projects = root.join("projects");
        create_db(&root);
        Fixture { root, projects }
    }

    fn create_db(root: &Path) {
        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT,
                custom_title TEXT,
                cwd TEXT,
                space_id TEXT,
                user_id TEXT,
                deleted_at INTEGER
            );
            CREATE TABLE spaces (
                id TEXT PRIMARY KEY,
                name TEXT,
                deleted_at INTEGER
            );
            INSERT INTO spaces (id, name, deleted_at) VALUES
                ('space-deleted', '示例空间', 1797472618683),
                ('space-active', '另一空间', -1);
            INSERT INTO sessions (id, title, custom_title, cwd, space_id, user_id, deleted_at) VALUES
                ('11111111-1111-4111-8111-111111111111', '活跃会话', NULL, 'E:/ws/a', 'space-active', 'uid-a', NULL),
                ('22222222-2222-4222-8222-222222222222', '普通标题', '自定义标题', 'E:/ws/a', 'space-deleted', 'uid-a', 1797472571033),
                ('33333333-3333-4333-8333-333333333333', '别人的已删会话', NULL, 'E:/ws/a', NULL, 'uid-b', 1797472571034),
                ('55555555-5555-4555-8555-555555555555', '只删了数据库', NULL, 'E:/ws/a', NULL, 'uid-a', 1797472571035);",
        )
        .unwrap();
    }

    fn write_file(projects: &Path, workspace: &str, name: &str, bytes: usize) -> PathBuf {
        let dir = projects.join(workspace);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, vec![b'x'; bytes]).unwrap();
        path
    }

    fn seed_artifacts(projects: &Path) {
        // 活跃会话：即使有正文/回滚日志也不能被判为残留。
        write_file(projects, "ws-a", &format!("{ACTIVE_ID}.jsonl"), 500);
        write_file(
            projects,
            "ws-a",
            &format!("{ACTIVE_ID}.file-rollback.ndjson"),
            50,
        );

        // 已删会话：正文 + 回滚日志 + 子代理目录 + 其他关联文件。
        write_file(projects, "ws-a", &format!("{DELETED_ID}.jsonl"), 100);
        write_file(
            projects,
            "ws-a",
            &format!("{DELETED_ID}.file-rollback.ndjson"),
            20,
        );
        write_file(projects, "ws-a", &format!("{DELETED_OTHER_UID}.jsonl"), 7);
        let sub = projects.join("ws-a").join(DELETED_ID).join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("out.txt"), vec![b'y'; 30]).unwrap();

        // 数据库无记录的孤立产物（另一个工作区）。
        write_file(projects, "ws-b", &format!("{ORPHAN_ID}.jsonl"), 5);
        write_file(projects, "ws-b", &format!("{ORPHAN_ID}.meta.json"), 7);

        // 非会话文件不参与识别。
        write_file(projects, "ws-b", "notes.txt", 3);
    }

    fn item<'a>(report: &'a ResidualScanReport, id: &str) -> &'a ResidualSession {
        report
            .items
            .iter()
            .find(|item| item.session_id == id)
            .unwrap_or_else(|| panic!("缺少残留项 {id}"))
    }

    #[test]
    fn scan_lists_deleted_and_orphan_artifacts_only() {
        let fx = fixture("scan");
        seed_artifacts(&fx.projects);
        let report = scan_residuals_at(&fx.root, WbVariant::Cn, None).unwrap();

        assert_eq!(report.items.len(), 3);
        assert!(
            report.items.iter().all(|i| i.session_id != ACTIVE_ID),
            "活跃会话不应列为残留"
        );
        assert!(
            report
                .items
                .iter()
                .all(|i| i.session_id != DELETED_NO_FILES),
            "无磁盘产物的软删会话不占空间，不列入清理列表"
        );

        let deleted = item(&report, DELETED_ID);
        assert_eq!(deleted.reason, REASON_DELETED);
        assert_eq!(deleted.title.as_deref(), Some("自定义标题"));
        assert_eq!(deleted.uid.as_deref(), Some(UID_A));
        assert_eq!(deleted.space_name.as_deref(), Some("示例空间"));
        assert!(deleted.space_deleted);
        assert_eq!(deleted.total_bytes, 150);
        assert_eq!(deleted.workspaces, vec!["ws-a".to_string()]);
        let kinds: Vec<&str> = deleted.artifacts.iter().map(|a| a.kind.as_str()).collect();
        assert_eq!(kinds, vec!["dir", "rollback", "body"]);
        assert!(deleted
            .artifacts
            .iter()
            .all(|artifact| artifact.relative_path.starts_with("ws-a/")));

        let other = item(&report, DELETED_OTHER_UID);
        assert_eq!(other.reason, REASON_DELETED);
        assert_eq!(other.uid.as_deref(), Some(UID_B));
        assert_eq!(other.title.as_deref(), Some("别人的已删会话"));
        assert_eq!(other.total_bytes, 7);

        assert!(!report.workbuddy_running);
        let orphan = item(&report, ORPHAN_ID);
        assert_eq!(orphan.reason, REASON_ORPHAN);
        assert!(orphan.title.is_none());
        assert!(orphan.uid.is_none());
        assert!(!orphan.space_deleted);
        assert_eq!(orphan.total_bytes, 12);
        assert_eq!(orphan.workspaces, vec!["ws-b".to_string()]);
        let kinds: Vec<&str> = orphan.artifacts.iter().map(|a| a.kind.as_str()).collect();
        assert_eq!(kinds, vec!["body", "sidecar"]);
        assert_eq!(report.total_bytes, 169);
    }

    #[test]
    fn scan_errors_when_database_or_sessions_table_missing() {
        let root = std::env::temp_dir().join(format!(
            "wb-switch-residual-missing-{}",
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let err = scan_residuals_at(&root, WbVariant::Cn, None).unwrap_err();
        assert!(err.contains("未找到 WorkBuddy 会话数据库"), "{err}");

        Connection::open(root.join("workbuddy.db")).unwrap();
        let err = scan_residuals_at(&root, WbVariant::Cn, None).unwrap_err();
        assert!(err.contains("缺少 sessions 表"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clean_removes_only_selected_residuals_and_empty_workspace() {
        let fx = fixture("clean");
        seed_artifacts(&fx.projects);
        let result =
            clean_residuals_at(&fx.root, WbVariant::Cn, None, &[DELETED_ID.to_string()]).unwrap();
        assert_eq!(result.removed_sessions, 1);
        assert_eq!(result.removed_artifacts, 3);
        assert_eq!(result.freed_bytes, 150);
        assert!(result.removed_empty_dirs.is_empty());
        assert!(result.errors.is_empty());

        assert!(!fx
            .projects
            .join("ws-a")
            .join(format!("{DELETED_ID}.jsonl"))
            .exists());
        assert!(!fx
            .projects
            .join("ws-a")
            .join(format!("{DELETED_ID}.file-rollback.ndjson"))
            .exists());
        assert!(!fx.projects.join("ws-a").join(DELETED_ID).exists());
        // 同工作区其他产物仍在：工作区不会整体误删（结果里 ws-a 其实仍存在）
        assert!(fx.projects.join("ws-a").exists());
        assert!(fx
            .projects
            .join("ws-a")
            .join(format!("{ACTIVE_ID}.jsonl"))
            .exists());
        assert!(fx
            .projects
            .join("ws-b")
            .join(format!("{ORPHAN_ID}.jsonl"))
            .exists());
        assert!(fx.projects.join("ws-b").join("notes.txt").exists());
    }

    #[test]
    fn clean_reclaims_workspace_dir_only_when_it_becomes_empty() {
        let fx = fixture("empty-dir");
        write_file(&fx.projects, "ws-orphan", &format!("{ORPHAN_ID}.jsonl"), 9);
        let result =
            clean_residuals_at(&fx.root, WbVariant::Cn, None, &[ORPHAN_ID.to_string()]).unwrap();
        assert_eq!(result.removed_sessions, 1);
        assert_eq!(result.freed_bytes, 9);
        assert_eq!(result.removed_empty_dirs, vec!["ws-orphan".to_string()]);
        assert!(!fx.projects.join("ws-orphan").exists());
        assert!(fx.projects.exists());
    }

    #[test]
    fn clean_rejects_active_or_already_cleaned_ids_without_deleting() {
        let fx = fixture("reject");
        seed_artifacts(&fx.projects);
        // 混入活跃会话：整体拒绝，一条也不删。
        let err = clean_residuals_at(
            &fx.root,
            WbVariant::Cn,
            None,
            &[DELETED_ID.to_string(), ACTIVE_ID.to_string()],
        )
        .unwrap_err();
        assert!(err.contains("已拒绝本次清理"), "{err}");
        assert!(err.contains(ACTIVE_ID), "{err}");
        assert!(fx
            .projects
            .join("ws-a")
            .join(format!("{DELETED_ID}.jsonl"))
            .exists());

        // 无效 id 直接拒绝。
        let err = clean_residuals_at(
            &fx.root,
            WbVariant::Cn,
            None,
            &["not-a-session".to_string()],
        )
        .unwrap_err();
        assert!(err.contains("无效的会话 id"), "{err}");

        // 清理成功后再次提交同一 id：不再是残留项。
        clean_residuals_at(&fx.root, WbVariant::Cn, None, &[DELETED_ID.to_string()]).unwrap();
        let err = clean_residuals_at(&fx.root, WbVariant::Cn, None, &[DELETED_ID.to_string()])
            .unwrap_err();
        assert!(err.contains("已不再是残留项"), "{err}");
    }

    #[test]
    fn clean_empty_selection_is_rejected() {
        let fx = fixture("empty-selection");
        let err = clean_residuals_at(&fx.root, WbVariant::Cn, None, &[]).unwrap_err();
        assert!(err.contains("请选择要清理的残留会话"), "{err}");
    }

    #[test]
    fn session_id_parsing_matches_uuid_prefixed_names_only() {
        assert_eq!(session_id_from_name(DELETED_ID), Some(DELETED_ID));
        assert_eq!(
            session_id_from_name(&format!("{DELETED_ID}.jsonl")),
            Some(DELETED_ID)
        );
        assert_eq!(
            session_id_from_name(&format!("{DELETED_ID}.file-rollback.ndjson")),
            Some(DELETED_ID)
        );
        assert_eq!(
            session_id_from_name(&format!("{DELETED_ID}.acp-session.json")),
            Some(DELETED_ID)
        );
        assert_eq!(session_id_from_name(&format!("{DELETED_ID}x.jsonl")), None);
        assert_eq!(session_id_from_name("notes.txt"), None);
        assert_eq!(
            session_id_from_name("zzzzzzzz-zzzz-zzzz-zzzz-zzzzzzzzzzzz"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_ignores_symlinks() {
        use std::os::unix::fs::symlink;
        let fx = fixture("symlink");
        let target = write_file(&fx.projects, "ws-a", &format!("{DELETED_ID}.jsonl"), 40);
        let link_dir = fx.projects.join("ws-b");
        std::fs::create_dir_all(&link_dir).unwrap();
        symlink(&target, link_dir.join(format!("{ORPHAN_ID}.jsonl"))).unwrap();
        let report = scan_residuals_at(&fx.root, WbVariant::Cn, None).unwrap();
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].session_id, DELETED_ID);
        assert_eq!(report.items[0].total_bytes, 40);
    }
    #[test]
    fn scan_filters_deleted_sessions_by_uid_and_keeps_unowned_orphans() {
        let fx = fixture("scan-uid");
        seed_artifacts(&fx.projects);
        let report = scan_residuals_at(&fx.root, WbVariant::Cn, Some(UID_A)).unwrap();
        let ids: Vec<&str> = report.items.iter().map(|i| i.session_id.as_str()).collect();
        assert!(ids.contains(&DELETED_ID), "应包含本账号的已删会话");
        assert!(ids.contains(&ORPHAN_ID), "无归属记录的孤立产物应保留");
        assert!(
            !ids.contains(&DELETED_OTHER_UID),
            "不应包含其他账号的已删会话"
        );
        assert!(!ids.contains(&ACTIVE_ID), "活跃会话始终忽略");
        assert_eq!(report.total_bytes, 150 + 12);

        // 空白筛选值等价于全库。
        let all = scan_residuals_at(&fx.root, WbVariant::Cn, Some("  ")).unwrap();
        assert_eq!(all.items.len(), 3);
    }

    #[test]
    fn clean_rejects_session_owned_by_another_uid() {
        let fx = fixture("clean-uid");
        seed_artifacts(&fx.projects);
        let err = clean_residuals_at(
            &fx.root,
            WbVariant::Cn,
            Some(UID_A),
            &[DELETED_OTHER_UID.to_string()],
        )
        .unwrap_err();
        assert!(err.contains("已拒绝本次清理"), "{err}");
        assert!(fx
            .projects
            .join("ws-a")
            .join(format!("{DELETED_OTHER_UID}.jsonl"))
            .exists());

        // 该 id 归属 UID_B：用正确账号口径可正常清理。
        let ok = clean_residuals_at(
            &fx.root,
            WbVariant::Cn,
            Some(UID_B),
            &[DELETED_OTHER_UID.to_string()],
        )
        .unwrap();
        assert_eq!(ok.removed_sessions, 1);
    }

    fn residual_report_item(reason: &str, modified_at: i64) -> ResidualSession {
        ResidualSession {
            session_id: "11111111-2222-3333-4444-555555555555".to_string(),
            reason: reason.to_string(),
            title: None,
            uid: None,
            space_id: None,
            space_name: None,
            space_deleted: false,
            cwd: None,
            deleted_at: None,
            workspaces: vec!["ws".to_string()],
            total_bytes: 1,
            modified_at: Some(modified_at),
            artifacts: Vec::new(),
        }
    }

    fn empty_report_for(item: ResidualSession) -> ResidualScanReport {
        ResidualScanReport {
            variant: "cn".to_string(),
            data_root: String::new(),
            projects_dir: String::new(),
            workbuddy_running: false,
            items: vec![item],
            total_bytes: 0,
        }
    }

    #[test]
    fn public_clean_guard_refuses_running_client_and_fresh_orphans() {
        let now = 1_800_000_000_000i64;
        let requested: BTreeSet<String> = ["11111111-2222-3333-4444-555555555555".to_string()]
            .into_iter()
            .collect();
        let orphan_fresh = empty_report_for(residual_report_item(REASON_ORPHAN, now - 60_000));
        assert!(check_residual_clean_preconditions(true, &orphan_fresh, &requested, now).is_err());
        assert!(check_residual_clean_preconditions(false, &orphan_fresh, &requested, now).is_err());

        let orphan_old = empty_report_for(residual_report_item(
            REASON_ORPHAN,
            now - 2 * 24 * 3600 * 1000,
        ));
        assert!(check_residual_clean_preconditions(false, &orphan_old, &requested, now).is_ok());

        // 数据库已软删的会话不受孤立宽限期限制，但客户端运行中仍拒绝。
        let deleted_fresh = empty_report_for(residual_report_item(REASON_DELETED, now - 1000));
        assert!(check_residual_clean_preconditions(false, &deleted_fresh, &requested, now).is_ok());
        assert!(check_residual_clean_preconditions(true, &deleted_fresh, &requested, now).is_err());
    }

    #[test]
    fn clean_moves_residuals_to_trash_and_restores_back() {
        let fx = fixture("trash-round-trip");
        seed_artifacts(&fx.projects);
        let store = fx.root.join("store");
        let result = clean_residuals_at_in(
            &fx.root,
            &store,
            WbVariant::Cn,
            None,
            &[DELETED_ID.to_string()],
        )
        .unwrap();
        assert_eq!(result.removed_sessions, 1);
        assert_eq!(result.removed_artifacts, 3);
        assert!(result.errors.is_empty());
        let body = fx.projects.join("ws-a").join(format!("{DELETED_ID}.jsonl"));
        let dir = fx.projects.join("ws-a").join(DELETED_ID);
        assert!(!body.exists() && !dir.exists());

        // 回收站里生成 1 个 kind="files" 条目，并可完整还原回 projects。
        let trash_dir = store.join("trash");
        let entries: Vec<_> = std::fs::read_dir(&trash_dir).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1);
        let restored = crate::modules::storage::restore_files_entry(&entries[0].path());
        assert_eq!(restored["ok"], true, "恢复失败：{restored}");
        assert_eq!(restored["restored"], 3);
        assert!(body.exists() && dir.exists());
        drop(std::fs::remove_dir_all(&fx.root));
    }
}
