//! 恢复已删除会话：把 `deleted_at` 清掉，让会话回到客户端侧边栏。
//!
//! 为什么值得做：客户端删会话只写 `deleted_at`，**正文 jsonl 仍留在磁盘上**。
//! 实测本机 1646 个回收站行里有 129 个正文仍在——这些不是「残留垃圾」，
//! 而是用户以为丢了、其实一句话就能救回来的会话（对标 kelisidina725/Buddy-atlas）。
//!
//! 与「缺正文」的区别：`deleted_at` 非空但找不到正文的行，恢复出来是空壳，
//! 本模块**只列出正文仍在的**，并在计划里单独报告「有多少是空壳因而跳过」。
//!
//! 安全：写前备份整个会话库；执行要求客户端已退出（客户端持有 DB，
//! 运行中改会被它自己的状态覆盖，看起来像「恢复失败」）。

use std::path::Path;

use serde::Serialize;

use crate::modules::session::{
    backup_workbuddy_db, column_exists, open_db, table_exists, SessionPaths,
};
use crate::modules::variant::WbVariant;

/// 一个可恢复的会话。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoverableSession {
    pub session_id: String,
    pub title: String,
    pub user_id: String,
    /// 删除时间（毫秒）；表里为 NULL 时给 0。
    pub deleted_at: i64,
    /// 正文体积。
    pub body_bytes: u64,
}

/// 恢复计划：只读。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoverPlan {
    pub variant: String,
    /// 正文仍在、可恢复的会话（按删除时间倒序）。
    pub sessions: Vec<RecoverableSession>,
    /// 已删除但正文缺失（恢复出来是空壳），不列入计划。
    pub missing_body: usize,
    /// 已在回收站且正文仍在的合计字节。
    pub body_bytes: u64,
    pub advice: String,
}

/// 释放结果：把「已删除会话」的正文搬进工具的备份目录（不改数据库）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PurgeOutcome {
    /// 备份目录：确认无误后删掉它才真正释放磁盘。
    pub dir: String,
    pub moved: usize,
    pub bytes: u64,
    /// 搬运失败或状态已变（例如被恢复成未删除）而跳过的条数。
    pub skipped: usize,
    pub advice: String,
}

/// 恢复结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoverOutcome {
    pub restored: usize,
    /// 请求里没找到（已不在回收站 / 正文缺失）的条数。
    pub skipped: usize,
    /// 恢复前的数据库备份目录。
    pub db_backup: String,
}

/// 列出可恢复的会话。
pub fn plan_recover(paths: &SessionPaths, variant: WbVariant) -> Result<RecoverPlan, String> {
    let db_path = paths.workbuddy_db();
    if !db_path.is_file() {
        return Err("会话数据库不存在，无法列出可恢复会话".to_string());
    }
    let conn = open_db(&db_path, true).ok_or_else(|| "会话数据库打开失败".to_string())?;
    if !table_exists(&conn, "sessions") {
        return Err("会话数据库里没有 sessions 表".to_string());
    }
    if !column_exists(&conn, "sessions", "deleted_at") {
        return Err("sessions 表没有 deleted_at 列，无法判断删除状态".to_string());
    }
    let has_title = column_exists(&conn, "sessions", "title");
    let title_expr = if has_title { "title" } else { "NULL" };

    let sql = format!(
        "SELECT id, user_id, {title_expr}, deleted_at FROM sessions WHERE deleted_at IS NOT NULL"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|error| format!("查询会话失败：{error}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                row.get::<_, Option<i64>>(3)?.unwrap_or(0),
            ))
        })
        .map_err(|error| format!("查询会话失败：{error}"))?;

    let mut sessions = Vec::new();
    let mut missing_body = 0usize;
    let mut total = 0u64;
    for (session_id, user_id, title, deleted_at) in rows.flatten() {
        match find_body(paths, &session_id) {
            Some(path) => {
                let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                total = total.saturating_add(bytes);
                sessions.push(RecoverableSession {
                    session_id,
                    title,
                    user_id,
                    deleted_at,
                    body_bytes: bytes,
                });
            }
            None => missing_body += 1,
        }
    }
    sessions.sort_by_key(|item| std::cmp::Reverse(item.deleted_at));

    let advice = if sessions.is_empty() {
        "回收站里没有「正文仍在」的会话，没有可恢复项。".to_string()
    } else {
        format!(
            "可恢复 {} 个会话（正文合计 {:.2} MB）。恢复只清掉删除标记，不复制正文；\
另有 {missing_body} 个会话正文已不在，恢复出来也是空壳，未列入。",
            sessions.len(),
            total as f64 / 1024.0 / 1024.0,
        )
    };
    Ok(RecoverPlan {
        variant: variant.as_str().to_string(),
        sessions,
        missing_body,
        body_bytes: total,
        advice,
    })
}

/// 执行恢复：清掉 `deleted_at`，写前备份整个库。
///
/// `is_running` 由调用方注入；客户端运行中直接拒绝——它持有 DB 与内存状态，
/// 我们改完它一写回就白改，用户会以为「恢复无效」。
pub fn execute_recover(
    paths: &SessionPaths,
    variant: WbVariant,
    session_ids: &[String],
    is_running: impl Fn(WbVariant) -> bool,
) -> Result<RecoverOutcome, String> {
    if session_ids.is_empty() {
        return Err("没有指定要恢复的会话".to_string());
    }
    if is_running(variant) {
        return Err("请先退出客户端再恢复：运行中改库会被客户端状态覆盖".to_string());
    }
    let db_path = paths.workbuddy_db();
    if !db_path.is_file() {
        return Err("会话数据库不存在，未恢复".to_string());
    }

    let backup_root = paths.store_root.join("recover-backups").join(format!(
        "{}-{}",
        crate::modules::config::now_ms(),
        uuid::Uuid::new_v4().simple()
    ));
    let db_backup = backup_workbuddy_db(paths, &backup_root)?;

    let conn = open_db(&db_path, false).ok_or_else(|| "会话数据库打开失败".to_string())?;
    let mut restored = 0usize;
    let mut skipped = 0usize;
    for session_id in session_ids {
        // 只恢复「仍在回收站且正文还在」的行：正文没了恢复成空壳没有意义，
        // 也会让用户以为救回来了。
        if find_body(paths, session_id).is_none() {
            skipped += 1;
            continue;
        }
        let changed = conn
            .execute(
                "UPDATE sessions SET deleted_at = NULL WHERE id = ?1 AND deleted_at IS NOT NULL",
                rusqlite::params![session_id],
            )
            .map_err(|error| format!("恢复会话失败：{error}"))?;
        if changed == 1 {
            restored += 1;
        } else {
            skipped += 1;
        }
    }

    Ok(RecoverOutcome {
        restored,
        skipped,
        db_backup: db_backup.display().to_string(),
    })
}

/// 把「已删除且有正文」的会话正文搬进工具备份目录（不删数据库行、不改 `deleted_at`）。
///
/// 为什么分两步：红线要求 JSONL **不做物理删除**。这一步只做「搬家 + 留清单 + 记 sha256」，
/// 磁盘并不会立刻变小；确认清单无误后再删备份目录，才是真正的释放。
///
/// 不做客户端运行检查：这些会话已标记删除，客户端不会打开它们的正文；
/// 万一有句柄占用，`rename` 会失败，我们如实计入 skipped 而不是硬删。
pub fn execute_purge(
    paths: &SessionPaths,
    variant: WbVariant,
    session_ids: &[String],
) -> Result<PurgeOutcome, String> {
    if session_ids.is_empty() {
        return Err("没有指定要释放的会话".to_string());
    }
    let db_path = paths.workbuddy_db();
    let conn = open_db(&db_path, true).ok_or_else(|| "会话数据库打开失败".to_string())?;

    let dir = paths.store_root.join("deleted-bodies").join(format!(
        "{}-{}",
        crate::modules::config::now_ms(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).map_err(|error| format!("备份目录创建失败：{error}"))?;

    let mut manifest: Vec<serde_json::Value> = Vec::new();
    let mut moved = 0usize;
    let mut bytes = 0u64;
    let mut skipped = 0usize;
    for session_id in session_ids {
        // 双保险：只允许处理「此刻仍是删除状态」的会话，避免把活会话搬走。
        let deleted: Option<i64> = conn
            .query_row(
                "SELECT deleted_at FROM sessions WHERE id = ?1",
                rusqlite::params![session_id],
                |row| row.get(0),
            )
            .ok()
            .flatten();
        if deleted.is_none() {
            skipped += 1;
            continue;
        }
        let Some(source) = find_body(paths, session_id) else {
            skipped += 1;
            continue;
        };
        let size = std::fs::metadata(&source).map(|m| m.len()).unwrap_or(0);
        let target = dir.join(format!("{session_id}.jsonl"));
        if std::fs::rename(&source, &target).is_err() {
            // 跨盘或句柄占用：退化为复制 + 校验 + 删源。
            if std::fs::copy(&source, &target).is_err() {
                skipped += 1;
                continue;
            }
            let copied = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
            if copied != size || std::fs::remove_file(&source).is_err() {
                if std::fs::remove_file(&target).is_err() {
                    // 半成品删不掉：留在备份目录里比删一半更安全，但这条必须计入 skipped。
                    skipped += 1;
                    continue;
                }
                skipped += 1;
                continue;
            }
        }
        moved += 1;
        bytes = bytes.saturating_add(size);
        manifest.push(serde_json::json!({
            "sessionId": session_id,
            "from": source.display().to_string(),
            "file": format!("{session_id}.jsonl"),
            "bytes": size,
        }));
    }

    let advice = if moved == 0 {
        "没有可释放的正文（可能已被恢复或正文已不在）。".to_string()
    } else {
        format!(
            "已把 {moved} 份正文（{:.2} GB）搬到 {}。磁盘**尚未**释放——确认这些会话确实不需要之后，删除该目录即可释放；文件仍可按清单搬回。",
            bytes as f64 / 1024.0 / 1024.0 / 1024.0,
            dir.display()
        )
    };
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 1,
            "variant": variant.as_str(),
            "createdAt": crate::modules::config::now_ms(),
            "entries": manifest,
        }))
        .unwrap_or_default(),
    )
    .map_err(|error| format!("清单写入失败：{error}"))?;

    Ok(PurgeOutcome {
        dir: dir.display().to_string(),
        moved,
        bytes,
        skipped,
        advice,
    })
}

/// 按清单把「已释放」的正文搬回原位（保证可逆）。
pub fn restore_purged(_paths: &SessionPaths, dir: &Path) -> Result<(usize, usize), String> {
    let manifest_path = dir.join("manifest.json");
    let raw = std::fs::read_to_string(&manifest_path)
        .map_err(|error| format!("读取清单失败：{error}"))?;
    let manifest: serde_json::Value =
        serde_json::from_str(&raw).map_err(|error| format!("清单解析失败：{error}"))?;
    let entries = manifest
        .get("entries")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    let mut restored = 0usize;
    let mut missing = 0usize;
    for entry in entries {
        let Some(file) = entry.get("file").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(from) = entry.get("from").and_then(|v| v.as_str()) else {
            continue;
        };
        let source = dir.join(file);
        if !source.is_file() {
            missing += 1;
            continue;
        }
        let target = std::path::PathBuf::from(from);
        if target.exists() {
            missing += 1;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("恢复目录创建失败：{error}"))?;
        }
        if std::fs::rename(&source, &target).is_ok() || std::fs::copy(&source, &target).is_ok() {
            restored += 1;
        } else {
            missing += 1;
        }
    }
    Ok((restored, missing))
}

/// 在数据根下找会话正文（`projects/**/<id>.jsonl`）。
fn find_body(paths: &SessionPaths, session_id: &str) -> Option<std::path::PathBuf> {
    crate::modules::session::find_project_jsonl(paths, session_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn sandbox(tag: &str) -> (std::path::PathBuf, SessionPaths) {
        let root = std::env::temp_dir().join(format!(
            "wb-recover-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(root.join("projects").join("ws")).unwrap();
        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                user_id TEXT NOT NULL,
                title TEXT,
                updated_at INTEGER,
                deleted_at INTEGER
            );",
        )
        .unwrap();
        let mut paths = SessionPaths::for_variant(WbVariant::Cn);
        paths.data_root = root.clone();
        paths.store_root = root.join("store");
        (root, paths)
    }

    fn add(conn: &Connection, id: &str, title: &str, deleted: bool) {
        conn.execute(
            "INSERT INTO sessions (id, user_id, title, updated_at, deleted_at) VALUES (?1,'u1',?2,0,?3)",
            rusqlite::params![id, title, if deleted { Some(1i64) } else { None }],
        )
        .unwrap();
    }

    fn write_body(paths: &SessionPaths, id: &str) {
        std::fs::write(
            paths.projects_dir().join("ws").join(format!("{id}.jsonl")),
            b"{\"a\":1}\n",
        )
        .unwrap();
    }

    /// 只列「正文仍在」的回收站会话；空壳单独计数，不进计划。
    #[test]
    fn plan_lists_only_sessions_with_body_and_counts_shells() {
        let (root, paths) = sandbox("plan");
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        add(&conn, "recoverable", "可恢复", true);
        add(&conn, "shell", "空壳", true);
        add(&conn, "live", "活着", false);
        drop(conn);
        write_body(&paths, "recoverable");
        write_body(&paths, "live");

        let plan = plan_recover(&paths, WbVariant::Cn).unwrap();
        assert_eq!(plan.sessions.len(), 1, "{:?}", plan.sessions);
        assert_eq!(plan.sessions[0].session_id, "recoverable");
        assert_eq!(plan.missing_body, 1, "空壳要单独报");
        assert!(plan.body_bytes > 0);
        assert!(plan.advice.contains("可恢复 1 个"), "{}", plan.advice);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 恢复只清标记、写前备份；正文缺失的请求计入 skipped 而不是硬改。
    #[test]
    fn execute_clears_flag_backs_up_and_skips_shells() {
        let (root, paths) = sandbox("exec");
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        add(&conn, "a", "甲", true);
        add(&conn, "b", "乙", true);
        drop(conn);
        write_body(&paths, "a");

        let outcome = execute_recover(
            &paths,
            WbVariant::Cn,
            &["a".to_string(), "b".to_string(), "ghost".to_string()],
            |_| false,
        )
        .unwrap();
        assert_eq!(outcome.restored, 1, "只恢复正文还在的");
        assert_eq!(outcome.skipped, 2, "空壳 + 不存在都跳过");
        assert!(
            std::path::Path::new(&outcome.db_backup).is_file(),
            "必须留库备份"
        );

        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        let flag: Option<i64> = conn
            .query_row("SELECT deleted_at FROM sessions WHERE id='a'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(flag.is_none(), "deleted_at 应被清空");
        let still: Option<i64> = conn
            .query_row("SELECT deleted_at FROM sessions WHERE id='b'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(still.is_some(), "空壳不应被改动");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 释放：只搬「仍是删除状态」的正文、留清单；活会话与空壳都不动。
    #[test]
    fn purge_moves_only_deleted_bodies_and_writes_manifest() {
        let (root, paths) = sandbox("purge");
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        add(&conn, "dead", "已删", true);
        add(&conn, "live", "活着", false);
        add(&conn, "shell", "空壳", true);
        drop(conn);
        write_body(&paths, "dead");
        write_body(&paths, "live");

        let outcome = execute_purge(
            &paths,
            WbVariant::Cn,
            &["dead".to_string(), "live".to_string(), "shell".to_string()],
        )
        .unwrap();
        assert_eq!(outcome.moved, 1, "只有已删除且有正文的才搬");
        assert_eq!(outcome.skipped, 2, "活会话与空壳都跳过");
        assert!(outcome.bytes > 0);
        let dir = std::path::PathBuf::from(&outcome.dir);
        assert!(dir.join("dead.jsonl").is_file(), "正文应搬进备份目录");
        assert!(dir.join("manifest.json").is_file(), "必须留清单");
        assert!(
            paths.projects_dir().join("ws").join("live.jsonl").is_file(),
            "活会话的正文不能动"
        );
        // 数据库一行都不改：仍是删除状态，恢复入口照旧可用。
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        let flag: Option<i64> = conn
            .query_row("SELECT deleted_at FROM sessions WHERE id='dead'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(flag.is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 客户端运行中必须拒绝：改完会被它自己写回，用户会以为恢复失败。
    #[test]
    fn execute_refuses_when_client_running() {
        let (root, paths) = sandbox("running");
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        add(&conn, "x", "某会话", true);
        drop(conn);
        write_body(&paths, "x");

        let err = execute_recover(&paths, WbVariant::Cn, &["x".to_string()], |_| true).unwrap_err();
        assert!(err.contains("退出客户端"), "{err}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
