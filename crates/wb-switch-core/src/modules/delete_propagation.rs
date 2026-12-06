//! 同步删除状态（B-16 第二阶段）：把「某账号已软删除」显式传播给同组其他账号。
//!
//! 边界：
//! - **不自动后台执行**：必须 preview → token → execute，token 绑定当前成员/删除状态；
//! - **只写 `sessions.deleted_at`**，不删 JSONL、不改 edge mapping；
//! - 执行前写 manifest，记录每个目标原来的 `deleted_at`；restore 只在当前值仍等于
//!   本次写入值时恢复，避免覆盖用户后来重新删除的状态；
//! - 受 `sync_delete_config.json` 开关约束，默认关闭。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::session::SessionPaths;
use super::session_link::{self, LinkGroup, MemberState, StoreState};
use super::variant::WbVariant;

const MANIFEST_NAME: &str = "manifest.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemberStateRow {
    member_id: String,
    uid: String,
    session_id: String,
    /// 当前 `deleted_at`；None 表示未删除。
    deleted_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    version: u32,
    group_id: String,
    variant: String,
    created_ms: i64,
    /// 被传播的目标及本次写入的 deleted_at。
    targets: Vec<(MemberStateRow, i64)>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn deleted_at(paths: &SessionPaths, uid: &str, session_id: &str) -> Result<Option<i64>, String> {
    let db = paths.workbuddy_db();
    if !db.is_file() {
        return Ok(None);
    }
    let conn =
        rusqlite::Connection::open(&db).map_err(|error| format!("打开会话库失败：{error}"))?;
    let value = conn
        .query_row(
            "SELECT deleted_at FROM sessions WHERE id = ?1 AND user_id = ?2",
            rusqlite::params![session_id, uid],
            |row| row.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten();
    Ok(value)
}

fn load_group(paths: &SessionPaths, group_id: &str) -> Result<LinkGroup, String> {
    match session_link::load_store(paths) {
        StoreState::Ready(store) => store
            .groups
            .into_iter()
            .find(|group| group.id == group_id)
            .ok_or_else(|| format!("找不到关联组 {group_id}")),
        StoreState::Missing => Err("关联记录不存在".to_string()),
        StoreState::Unavailable(reason) => Err(reason),
    }
}

fn active_rows(paths: &SessionPaths, group: &LinkGroup) -> Result<Vec<MemberStateRow>, String> {
    group
        .members
        .iter()
        .filter(|member| member.state == MemberState::Active)
        .map(|member| {
            Ok(MemberStateRow {
                member_id: member.member_id.clone(),
                uid: member.uid.clone(),
                session_id: member.session_id.clone(),
                deleted_at: deleted_at(paths, &member.uid, &member.session_id)?,
            })
        })
        .collect()
}

/// 预览：只读。返回已删除来源、待传播目标和绑定当前状态的 token。
pub fn preview_delete_propagation(variant: WbVariant, group_id: &str) -> Result<Value, String> {
    preview_delete_propagation_at(&SessionPaths::for_variant(variant), variant, group_id)
}

fn preview_delete_propagation_at(
    paths: &SessionPaths,
    variant: WbVariant,
    group_id: &str,
) -> Result<Value, String> {
    let group = load_group(paths, group_id)?;
    let rows = active_rows(paths, &group)?;
    let deleted: Vec<&MemberStateRow> =
        rows.iter().filter(|row| row.deleted_at.is_some()).collect();
    if deleted.is_empty() {
        return Err("该组没有已软删除的成员；请先在客户端删除一个副本".to_string());
    }
    let targets: Vec<&MemberStateRow> =
        rows.iter().filter(|row| row.deleted_at.is_none()).collect();
    if targets.is_empty() {
        return Err("该组所有活跃成员都已删除，没有可传播目标".to_string());
    }
    let mut hasher = Sha256::new();
    hasher.update(variant.as_str().as_bytes());
    hasher.update(group_id.as_bytes());
    for row in &rows {
        hasher.update(row.member_id.as_bytes());
        hasher.update(row.session_id.as_bytes());
        hasher.update(row.deleted_at.unwrap_or(-1).to_le_bytes());
    }
    let token = format!("{:x}", hasher.finalize());
    Ok(json!({
        "groupId": group_id,
        "variant": variant.as_str(),
        "deleted": deleted,
        "targets": targets,
        "token": token,
        "advice": "确认后带 token 执行；只写 sessions.deleted_at，不删正文。",
    }))
}

/// 执行传播：必须带 preview 返回的 token，防止预览后成员/删除状态变化。
pub fn execute_delete_propagation(
    variant: WbVariant,
    group_id: &str,
    token: &str,
) -> Result<Value, String> {
    execute_delete_propagation_at(
        &SessionPaths::for_variant(variant),
        variant,
        group_id,
        token,
    )
}

fn execute_delete_propagation_at(
    paths: &SessionPaths,
    variant: WbVariant,
    group_id: &str,
    token: &str,
) -> Result<Value, String> {
    if !super::config::sync_delete_enabled() {
        return Err("同步删除状态未开启；请先在设置页开启并二次确认".to_string());
    }
    let preview = preview_delete_propagation_at(paths, variant, group_id)?;
    if preview["token"].as_str() != Some(token) {
        return Err("预览已过期：成员或删除状态已变化，请重新预览".to_string());
    }
    let targets: Vec<MemberStateRow> = preview["targets"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| serde_json::from_value(row.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    if targets.is_empty() {
        return Err("没有可传播目标".to_string());
    }

    let dir = paths.store_root.join("delete-propagation").join(format!(
        "{}-{}",
        now_ms(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).map_err(|error| format!("创建备份目录失败：{error}"))?;
    let stamp = now_ms();
    let manifest = Manifest {
        version: 1,
        group_id: group_id.to_string(),
        variant: variant.as_str().to_string(),
        created_ms: stamp,
        targets: targets.iter().map(|row| (row.clone(), stamp)).collect(),
    };
    // 先落清单再改库：中途失败也能按清单恢复。
    std::fs::write(
        dir.join(MANIFEST_NAME),
        serde_json::to_string_pretty(&manifest).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("写入备份清单失败：{error}"))?;

    let db = paths.workbuddy_db();
    let mut conn =
        rusqlite::Connection::open(&db).map_err(|error| format!("打开会话库失败：{error}"))?;
    let tx = conn
        .transaction()
        .map_err(|error| format!("事务启动失败：{error}"))?;
    for (row, deleted_at) in &manifest.targets {
        let changed = tx
            .execute(
                "UPDATE sessions SET deleted_at = ?1 WHERE id = ?2 AND user_id = ?3 AND deleted_at IS NULL",
                rusqlite::params![deleted_at, row.session_id, row.uid],
            )
            .map_err(|error| format!("软删除失败：{error}"))?;
        if changed != 1 {
            return Err(format!(
                "目标 {} 状态已变化（影响 {} 行），已停止；未提交任何删除",
                row.session_id, changed
            ));
        }
    }
    tx.commit().map_err(|error| format!("提交失败：{error}"))?;

    Ok(json!({
        "groupId": group_id,
        "deleted": manifest.targets.iter().map(|(row, _)| row.session_id.clone()).collect::<Vec<_>>(),
        "backupDir": dir.display().to_string(),
        "advice": "如需恢复，运行 restore-delete-propagation --dir <backupDir>；正文未删除。",
    }))
}

/// 按清单恢复：只恢复当前 deleted_at 仍等于本次写入值的行，避免覆盖用户后来重新删除的状态。
pub fn restore_delete_propagation(dir: &Path) -> Result<Value, String> {
    let variant = WbVariant::parse(Some(
        &std::fs::read_to_string(dir.join(MANIFEST_NAME))
            .ok()
            .and_then(|text| serde_json::from_str::<Manifest>(&text).ok())
            .map(|manifest| manifest.variant)
            .unwrap_or_default(),
    ));
    restore_delete_propagation_at(&SessionPaths::for_variant(variant), dir)
}

fn restore_delete_propagation_at(paths: &SessionPaths, dir: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(dir.join(MANIFEST_NAME))
        .map_err(|error| format!("读取清单失败：{error}"))?;
    let manifest: Manifest =
        serde_json::from_str(&text).map_err(|error| format!("解析清单失败：{error}"))?;
    let mut conn = rusqlite::Connection::open(paths.workbuddy_db())
        .map_err(|error| format!("打开会话库失败：{error}"))?;
    let tx = conn
        .transaction()
        .map_err(|error| format!("事务启动失败：{error}"))?;
    let mut restored = 0usize;
    let mut skipped = 0usize;
    for (row, written_at) in &manifest.targets {
        let changed = tx
            .execute(
                "UPDATE sessions SET deleted_at = NULL WHERE id = ?1 AND user_id = ?2 AND deleted_at = ?3",
                rusqlite::params![row.session_id, row.uid, written_at],
            )
            .map_err(|error| format!("恢复失败：{error}"))?;
        if changed == 1 {
            restored += 1;
        } else {
            skipped += 1;
        }
    }
    tx.commit().map_err(|error| format!("提交失败：{error}"))?;
    Ok(json!({ "restored": restored, "skipped": skipped }))
}

/// 列出备份目录，供 CLI/诊断。
pub fn list_delete_propagation_backups(paths: &SessionPaths) -> Vec<PathBuf> {
    let root = paths.store_root.join("delete-propagation");
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.join(MANIFEST_NAME).is_file())
        .collect();
    dirs.sort();
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::session_link::{with_link_store_write, LinkMember};
    use rusqlite::Connection;

    fn sandbox(name: &str) -> (PathBuf, SessionPaths) {
        let base = std::env::temp_dir().join(format!(
            "wb-delete-propagation-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let store_root = base.join("store");
        let data_root = base.join("data");
        std::fs::create_dir_all(&store_root).unwrap();
        std::fs::create_dir_all(&data_root).unwrap();
        let paths = SessionPaths {
            store_root,
            data_root,
            auth_file: base.join("auth.info"),
            link_namespace: crate::modules::session::LinkNamespace::WorkBuddy,
        };
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT, deleted_at INTEGER);",
        )
        .unwrap();
        (base, paths)
    }

    fn seed(paths: &SessionPaths, deleted: &str) {
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        for (session, uid) in [("s-a", "u-a"), ("s-b", "u-b"), ("s-c", "u-c")] {
            conn.execute(
                "INSERT INTO sessions (id, user_id, deleted_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    session,
                    uid,
                    if session == deleted { Some(1) } else { None }
                ],
            )
            .unwrap();
        }
        drop(conn);
        with_link_store_write(paths, |store| {
            store.groups.push(LinkGroup {
                id: "g-1".to_string(),
                variant: WbVariant::Cn,
                created_at: 1,
                members: ["s-a", "s-b", "s-c"]
                    .iter()
                    .map(|session| LinkMember {
                        member_id: format!("m-{session}"),
                        account_id: None,
                        uid: format!("u-{}", &session[2..]),
                        session_id: session.to_string(),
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

    #[test]
    fn preview_and_execute_only_touch_targets_then_restore() {
        let (root, paths) = sandbox("roundtrip");
        seed(&paths, "s-a");
        let preview = preview_delete_propagation_at(&paths, WbVariant::Cn, "g-1").unwrap();
        assert_eq!(preview["deleted"].as_array().unwrap().len(), 1);
        assert_eq!(preview["targets"].as_array().unwrap().len(), 2);
        let token = preview["token"].as_str().unwrap();

        let old = super::super::config::sync_delete_enabled();
        super::super::config::set_test_sync_delete(Some(true));
        let outcome = execute_delete_propagation_at(&paths, WbVariant::Cn, "g-1", token).unwrap();
        assert_eq!(outcome["deleted"].as_array().unwrap().len(), 2);
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        let deleted: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE deleted_at IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(deleted, 3);
        drop(conn);

        let restored = restore_delete_propagation_at(
            &paths,
            Path::new(outcome["backupDir"].as_str().unwrap()),
        )
        .unwrap();
        assert_eq!(restored["restored"], 2);
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE deleted_at IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 1, "来源的删除状态应保留");
        drop(conn);
        super::super::config::set_test_sync_delete(Some(old));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn execute_rejects_stale_token() {
        let (root, paths) = sandbox("stale");
        seed(&paths, "s-a");
        super::super::config::set_test_sync_delete(Some(true));
        let error =
            execute_delete_propagation_at(&paths, WbVariant::Cn, "g-1", "stale").unwrap_err();
        assert!(error.contains("预览已过期"), "{error}");
        super::super::config::set_test_sync_delete(None);
        let _ = std::fs::remove_dir_all(root);
    }
}
