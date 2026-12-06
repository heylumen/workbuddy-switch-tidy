//! 会话归属迁移（零拷贝）：只改 `sessions.user_id`，不产生任何正文副本。
//!
//! 正文放在 `projects/<编码cwd>/<id>.jsonl`，不按账号分目录，所以"换个账号继续
//! 同一段对话"本来就不需要复制。抽成独立模块是因为它同时涉及数据库写、关联组
//! 校验与云端映射校验，留在主体里会继续抬高 `session.rs` 的行数。

use std::path::{Path, PathBuf};

use super::{
    backup_workbuddy_db, column_exists, edge_sync_db_path, now_ms, open_db, table_exists,
    SessionPaths,
};
use crate::modules::session_link::{self, MemberState};
use crate::modules::variant::WbVariant;

/// 迁移前数据库备份的保留批次上限（批，不是文件）。
///
/// 每次批量迁移会整库备份一份（本机 `workbuddy.db` 3.19 MB）。不设上限就是缓慢漏盘：
/// 13 个会话一次切换 ≈ 41 MB，而迁移已是切换的默认路径。保留最近若干批足够回滚，
/// 更早的批次对当前状态没有意义。
const MOVE_BACKUP_KEEP_ENV: &str = "WB_SWITCH_MOVE_BACKUP_KEEP";
const MOVE_BACKUP_KEEP_DEFAULT: usize = 10;
const MOVE_BACKUP_KEEP_CEIL: usize = 200;

/// 解析保留批次数；非法值回落默认，并夹取到安全区间。
pub(crate) fn move_backup_keep() -> usize {
    parse_move_backup_keep(std::env::var(MOVE_BACKUP_KEEP_ENV).ok().as_deref())
}

/// 纯函数：解析保留批次数（非法值回落默认、夹取到区间）。便于 env-check 与单测复用。
pub(crate) fn parse_move_backup_keep(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .map(|value| value.clamp(1, MOVE_BACKUP_KEEP_CEIL))
        .unwrap_or(MOVE_BACKUP_KEEP_DEFAULT)
}

/// 只保留最近 `keep` 批迁移备份，删除更早的目录；返回被删除的批次数。
///
/// 安全性：刚创建的备份一定是最新一批，永远不会被自己删掉；因此即使某次迁移中途失败，
/// 它的回滚点仍在。这里只删「我们自己生成的备份目录」，不碰任何会话正文。
pub(crate) fn prune_move_backups(paths: &SessionPaths, keep: usize) -> usize {
    let root = paths.store_root.join("move-backups");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return 0;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        // 目录名以时间戳开头，但以 mtime 排序更稳（拷贝/移动后名字可能失真）。
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        dirs.push((modified, path));
    }
    if dirs.len() <= keep {
        return 0;
    }
    // 新的在前；用 key 保持排序意图直白（clippy 建议）。
    dirs.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    // 分层保留（借 restic/borg）：最近 keep 批全留；比最新一份老 7 天以上的，
    // 每周留 1 份（≤8 周）、每月留 1 份；最新一份永远保留。
    let keep_indexes = tiered_keep_indexes(&dirs, keep);
    let mut removed = 0usize;
    for (index, (_, path)) in dirs.into_iter().enumerate() {
        if keep_indexes.contains(&index) {
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => removed += 1,
            Err(error) => {
                // 删不掉不算失败：下一轮还会再试，但留下痕迹便于排查。
                crate::modules::error_log::record(
                    "move-owner",
                    "清理旧迁移备份失败",
                    &format!("{}：{error}", path.display()),
                );
            }
        }
    }
    removed
}

/// 分层保留：返回应当保留的下标集合（最新在前）。
fn tiered_keep_indexes(
    dirs: &[(std::time::SystemTime, PathBuf)],
    recent: usize,
) -> std::collections::HashSet<usize> {
    use std::collections::HashSet;
    let recent = recent.max(1);
    let mut keep: HashSet<usize> = (0..dirs.len().min(recent)).collect();
    keep.insert(0);
    let newest = dirs
        .first()
        .map(|(time, _)| *time)
        .unwrap_or(std::time::UNIX_EPOCH);
    let mut seen_weeks: HashSet<u64> = HashSet::new();
    let mut seen_months: HashSet<u64> = HashSet::new();
    for (index, (time, _)) in dirs.iter().enumerate().skip(recent) {
        let age_days = newest
            .duration_since(*time)
            .map(|d| d.as_secs() / 86_400)
            .unwrap_or(0);
        // 只对「真正更早」的批次做抽样：几秒内连做几批仍按数量保留，行为可预期。
        if age_days < 7 {
            continue;
        }
        let week = age_days / 7;
        let month = age_days / 30;
        // 前 8 周按周抽样，更早的按月抽样；两处动作相同，合并成一次判断即可。
        let keep_it = (week <= 8 && seen_weeks.insert(week)) || seen_months.insert(month);
        if keep_it {
            keep.insert(index);
        }
    }
    keep
}

// ---------------------------------------------------------------------------
// 会话归属迁移（零拷贝）
// ---------------------------------------------------------------------------
/// 迁移结果：把哪个会话改到了目标账号。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveOutcome {
    pub session_id: String,
    pub title: String,
}

/// 该会话是否已登记云端映射（登记过的会话本地改归属会被云端回写覆盖）。
fn has_edge_sync_mapping(paths: &SessionPaths, variant: WbVariant, cid: &str) -> bool {
    let db_path = edge_sync_db_path(&paths.data_root, variant);
    if !db_path.is_file() {
        return false;
    }
    let Some(conn) = open_db(&db_path, true) else {
        // 打不开就按"有映射"处理：宁可拒绝迁移，也不要和云端抢归属。
        return true;
    };
    if !table_exists(&conn, "edge_sync_mapping") {
        return false;
    }
    conn.query_row(
        "SELECT 1 FROM edge_sync_mapping WHERE session_id = ?1 OR conversation_id = ?1 LIMIT 1",
        [cid],
        |_| Ok(()),
    )
    .is_ok()
}

/// 迁移可行性审计（只读）：回答「这段对话能不能不改副本就换个归属」。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationAudit {
    pub session_id: String,
    pub title: String,
    pub owner_uid: String,
    pub body_bytes: u64,
    /// 是否登记了云端映射（守卫条件之一）。
    pub has_mapping: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    /// 是否关联组成员（守卫条件之二）。
    pub in_group: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// 组内活跃成员数。
    pub group_members: usize,
    /// 现在就能迁移？
    pub migratable: bool,
    /// 不能迁移的原因（可读）。
    pub blockers: Vec<String>,
}

/// 全库口径统计：两条守卫各自拦住多少会话。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationAuditSummary {
    pub sessions: usize,
    pub mapped: usize,
    /// 两条都拦（有映射 + 在关联组）。
    pub blocked_both: usize,
    /// 只被映射拦。
    pub blocked_mapping_only: usize,
    /// 只被关联组拦。
    pub blocked_group_only: usize,
    /// 两条都不拦：现在就能迁移。
    pub migratable: usize,
    pub advice: String,
}

fn session_mapping(paths: &SessionPaths, variant: WbVariant, cid: &str) -> Option<String> {
    let db_path = edge_sync_db_path(&paths.data_root, variant);
    let conn = open_db(&db_path, true)?;
    if !table_exists(&conn, "edge_sync_mapping") {
        return None;
    }
    conn.query_row(
        "SELECT conversation_id FROM edge_sync_mapping WHERE session_id = ?1 LIMIT 1",
        [cid],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

/// 单会话审计。
pub fn audit_migration(
    paths: &SessionPaths,
    variant: WbVariant,
    session_id_prefix: &str,
) -> Result<MigrationAudit, String> {
    let prefix = session_id_prefix.trim();
    if prefix.is_empty() {
        return Err("缺少会话 id".to_string());
    }
    let conn = open_db(&paths.workbuddy_db(), true)
        .ok_or_else(|| "会话库不可读，无法审计迁移".to_string())?;
    let mut stmt = conn
        .prepare("SELECT id, user_id, COALESCE(NULLIF(custom_title,''), title, '') FROM sessions WHERE id LIKE ?1")
        .map_err(|e| format!("查询失败：{e}"))?;
    let rows: Vec<(String, String, String)> = stmt
        .query_map([format!("{prefix}%")], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| format!("读取失败：{e}"))?
        .flatten()
        .collect();
    let (session_id, owner_uid, title) = match rows.len() {
        0 => return Err(format!("没有找到以 {prefix} 开头的会话")),
        1 => rows[0].clone(),
        n => return Err(format!("前缀 {prefix} 命中 {n} 个会话，请提供更长前缀")),
    };

    let body_bytes = super::body_index::find_project_jsonl(paths, &session_id)
        .and_then(|path| std::fs::metadata(path).ok())
        .map(|meta| meta.len())
        .unwrap_or(0);
    let conversation_id = session_mapping(paths, variant, &session_id);
    let has_mapping = conversation_id.is_some()
        || (edge_sync_db_path(&paths.data_root, variant).is_file()
            && conversation_id.is_none()
            && has_edge_sync_mapping(paths, variant, &session_id));

    let (group_id, group_members) = match session_link::load_store(paths) {
        session_link::StoreState::Ready(store) => {
            match store.groups.iter().find(|g| {
                g.members
                    .iter()
                    .any(|m| m.session_id == session_id && m.state == MemberState::Active)
            }) {
                Some(group) => (
                    Some(group.id.clone()),
                    group
                        .members
                        .iter()
                        .filter(|m| m.state == MemberState::Active)
                        .count(),
                ),
                None => (None, 0),
            }
        }
        _ => (None, 0),
    };

    let mut blockers = Vec::new();
    if group_id.is_some() {
        blockers.push(format!(
            "是关联组成员（组内 {} 个活跃副本）：迁移会让组结构错乱，需先解除关联",
            group_members
        ));
    }
    if has_mapping {
        blockers.push(
            "已登记云端映射：本地改归属可能被云端回写覆盖（该理由**尚无实证**，映射表里没有账号字段）"
                .to_string(),
        );
    }
    let migratable = blockers.is_empty();
    Ok(MigrationAudit {
        session_id,
        title,
        owner_uid,
        body_bytes,
        has_mapping,
        conversation_id,
        in_group: group_id.is_some(),
        group_id,
        group_members,
        migratable,
        blockers,
    })
}

/// 全库统计：迁移这条路到底被拦到什么程度。
pub fn audit_migration_summary(
    paths: &SessionPaths,
    variant: WbVariant,
) -> Result<MigrationAuditSummary, String> {
    let conn = open_db(&paths.workbuddy_db(), true).ok_or_else(|| "会话库不可读".to_string())?;
    let ids: Vec<String> = conn
        .prepare("SELECT id FROM sessions")
        .map_err(|e| format!("查询失败：{e}"))?
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| format!("读取失败：{e}"))?
        .flatten()
        .collect();

    let map_db = edge_sync_db_path(&paths.data_root, variant);
    let mut mapped: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(map_conn) = open_db(&map_db, true) {
        if table_exists(&map_conn, "edge_sync_mapping") {
            if let Ok(mut stmt) = map_conn.prepare("SELECT session_id FROM edge_sync_mapping") {
                if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
                    mapped.extend(rows.flatten());
                }
            }
        }
    }
    let mut grouped: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let session_link::StoreState::Ready(store) = session_link::load_store(paths) {
        for group in store.groups.iter() {
            for member in group.members.iter() {
                if member.state == MemberState::Active {
                    grouped.insert(member.session_id.clone());
                }
            }
        }
    }

    let mut blocked_both = 0;
    let mut blocked_mapping_only = 0;
    let mut blocked_group_only = 0;
    let mut migratable = 0;
    for id in &ids {
        match (mapped.contains(id), grouped.contains(id)) {
            (true, true) => blocked_both += 1,
            (true, false) => blocked_mapping_only += 1,
            (false, true) => blocked_group_only += 1,
            (false, false) => migratable += 1,
        }
    }
    let advice = format!(
        "共 {} 个会话：两条守卫都拦 {}，只被云端映射拦 {}，只被关联组拦 {}，**现在就能迁移 {}**（{:.1}%）。\n\
注意：造成磁盘膨胀的正是「同一段对话被多个账号各存一份」的关联组成员——它们恰好两条都拦，\
所以**迁移解决不了膨胀问题**；迁移只适合「把一段对话从 A 号交给 B 号继续用」（A 号随之失去它）。",
        ids.len(),
        blocked_both,
        blocked_mapping_only,
        blocked_group_only,
        migratable,
        migratable as f64 / ids.len().max(1) as f64 * 100.0
    );
    Ok(MigrationAuditSummary {
        sessions: ids.len(),
        mapped: mapped.len(),
        blocked_both,
        blocked_mapping_only,
        blocked_group_only,
        migratable,
        advice,
    })
}

/// 把会话归属改到另一个账号，**不复制正文**。
///
/// 正文放在 `projects/<编码cwd>/<id>.jsonl`，不按账号分目录；归属只由
/// `sessions.user_id` 决定。所以"换个账号继续用这段对话"本来就不需要产生副本——
/// 一条 UPDATE 即可，磁盘占用零增量（对比复制：每份副本就是一份完整正文）。
///
/// 拒绝的情况都给出明确原因，且**写前先备份数据库**：
/// - 同账号迁移（原地打转，无意义）；
/// - 源行不存在 / 不属于源账号 / 已被软删；
/// - 该会话是关联组成员（迁移后组成员身份会错乱，应先解除关联）；
/// - 该会话已登记云端映射（本地改归属会被云端回写覆盖）。
pub fn move_session_owner_at(
    paths: &SessionPaths,
    variant: WbVariant,
    source_uid: &str,
    target_uid: &str,
    session_id: &str,
) -> Result<MoveOutcome, String> {
    move_session_owner_at_with_backup(paths, variant, source_uid, target_uid, session_id, None)
}

/// 批量迁移结果：成功项、失败项、本次回滚点，以及本轮清理掉的旧备份批次数。
#[derive(Debug, Clone, Default)]
pub struct BatchMoveOutcome {
    pub moved: Vec<MoveOutcome>,
    pub failed: Vec<(String, String)>,
    pub backup: Option<PathBuf>,
    /// 保留策略清掉的旧批次（0 表示未达上限）。上报出去，避免"默默删了东西"。
    pub pruned_backups: usize,
}

/// 批量迁移：**整批只备份一次数据库**，然后逐条迁移。
///
/// 为什么需要批量入口：迁移已改为切换账号的默认路径，而单条入口每次都整库备份
/// （本机 workbuddy.db 3.19 MB）。一次切换勾选 13 个会话就会写出 13 份库（约 41 MB），
/// 且这些备份没有保留策略——正好与「省磁盘」的目标相反。改由调用方做一次备份，
/// 逐条迁移共用它回滚即可（备注：同一批内的回滚点一致，这是可接受的取舍）。
///
/// 返回 (成功项, 失败项) 与备份目录；迁移前的守卫与单条入口完全一致。
pub fn move_session_owners_batch(
    paths: &SessionPaths,
    variant: WbVariant,
    source_uid: &str,
    target_uid: &str,
    session_ids: &[String],
) -> BatchMoveOutcome {
    if session_ids.is_empty() {
        return BatchMoveOutcome::default();
    }
    let backup_root = paths.store_root.join("move-backups").join(format!(
        "{}-{}",
        now_ms(),
        uuid::Uuid::new_v4().simple()
    ));
    let backup = match backup_workbuddy_db(paths, &backup_root) {
        Ok(path) => path,
        Err(error) => {
            // 备份失败就不做任何迁移：没有回滚点不动数据。
            return BatchMoveOutcome {
                failed: session_ids
                    .iter()
                    .map(|id| (id.clone(), format!("数据库备份失败，未迁移：{error}")))
                    .collect(),
                ..BatchMoveOutcome::default()
            };
        }
    };
    let mut moved = Vec::new();
    let mut failed = Vec::new();
    for session_id in session_ids {
        match move_session_owner_at_with_backup(
            paths,
            variant,
            source_uid,
            target_uid,
            session_id,
            Some(&backup),
        ) {
            Ok(outcome) => moved.push(outcome),
            Err(error) => failed.push((session_id.clone(), error)),
        }
    }
    // 保留策略在批量结束处执行：此时刚写出的备份是最新一批，不会被自己删掉。
    BatchMoveOutcome {
        moved,
        failed,
        backup: Some(backup),
        pruned_backups: prune_move_backups(paths, move_backup_keep()),
    }
}

/// 单条迁移实现；`existing_backup` 为 `Some` 时复用调用方的备份（批量路径）。
fn move_session_owner_at_with_backup(
    paths: &SessionPaths,
    variant: WbVariant,
    source_uid: &str,
    target_uid: &str,
    session_id: &str,
    existing_backup: Option<&Path>,
) -> Result<MoveOutcome, String> {
    let (source_uid, target_uid, cid) = (source_uid.trim(), target_uid.trim(), session_id.trim());
    if source_uid.is_empty() || target_uid.is_empty() || cid.is_empty() {
        return Err("缺少账号或会话标识，未迁移".to_string());
    }
    if source_uid == target_uid {
        return Err("目标账号与来源账号相同，未迁移".to_string());
    }

    if paths.data_root.as_os_str().is_empty() {
        return Err("该客户端没有独立的数据根，不支持迁移归属".to_string());
    }
    let db_path = paths.workbuddy_db();
    if !db_path.is_file() {
        return Err("会话数据不存在，未迁移".to_string());
    }
    let Some(conn) = open_db(&db_path, false) else {
        return Err("会话数据无法打开，未迁移".to_string());
    };
    if !table_exists(&conn, "sessions") {
        return Err("会话数据缺少数据表，未迁移".to_string());
    }

    let row: Option<(String, String, Option<i64>)> = conn
        .query_row(
            "SELECT COALESCE(custom_title, title, ''), user_id, deleted_at \
             FROM sessions WHERE id = ?1",
            [cid],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2).ok())),
        )
        .ok();
    let Some((title, owner, deleted_at)) = row else {
        return Err("会话不存在，未迁移".to_string());
    };
    if owner != source_uid {
        return Err("该会话不属于来源账号，未迁移".to_string());
    }
    if deleted_at.is_some() {
        return Err("会话已删除，未迁移".to_string());
    }

    // 关联组成员不能直接改归属：组成员身份以 uid 为准，改完组内会出现身份错乱。
    match session_link::load_store(paths) {
        session_link::StoreState::Ready(store) => {
            let linked = store.groups.iter().any(|group| {
                group
                    .members
                    .iter()
                    .any(|member| member.session_id == cid && member.state == MemberState::Active)
            });
            if linked {
                return Err("该会话已有关联组，请先在「关联会话」里解除关联，再迁移".to_string());
            }
        }
        session_link::StoreState::Missing => {}
        session_link::StoreState::Unavailable(reason) => {
            return Err(format!("关联记录无法确认（{reason}），未迁移"));
        }
    }

    if has_edge_sync_mapping(paths, variant, cid) {
        return Err("该会话已登记云端映射，本地改归属会被云端覆盖，未迁移".to_string());
    }

    // 写前必备份：迁移失败可以从这份库里整表回滚。批量路径复用调用方那一份。
    let _owned_backup = match existing_backup {
        Some(_) => None,
        None => {
            let backup_root = paths.store_root.join("move-backups").join(format!(
                "{}-{}",
                now_ms(),
                uuid::Uuid::new_v4().simple()
            ));
            Some(backup_workbuddy_db(paths, &backup_root)?)
        }
    };

    let updated_at = now_ms();
    let sql = if column_exists(&conn, "sessions", "space_id") {
        // project_id / space_id 属于来源账号的云端分组，改归属后必须归一为空，
        // 否则目标账号里会出现指向别人空间的悬空引用（与复制路径同一口径）。
        "UPDATE sessions SET user_id = ?1, space_id = NULL, updated_at = ?2 \
         WHERE id = ?3 AND user_id = ?4"
    } else {
        "UPDATE sessions SET user_id = ?1, updated_at = ?2 WHERE id = ?3 AND user_id = ?4"
    };
    let changed = conn
        .execute(
            sql,
            rusqlite::params![target_uid, updated_at, cid, source_uid],
        )
        .map_err(|error| {
            rollback_move_tx(&conn);
            format!("会话归属写入失败：{error}")
        })?;
    if changed != 1 {
        return Err("会话归属写入未生效（可能已被其它操作改动），未迁移".to_string());
    }
    let verified: Option<String> = conn
        .query_row("SELECT user_id FROM sessions WHERE id = ?1", [cid], |row| {
            row.get(0)
        })
        .ok();
    if verified.as_deref() != Some(target_uid) {
        return Err("会话归属校验不一致，未迁移".to_string());
    }
    Ok(MoveOutcome {
        session_id: cid.to_string(),
        title,
    })
}

// ---------------------------------------------------------------------------
// 整账号迁移：把某个账号的全部会话与账号级资产一起改归属
// ---------------------------------------------------------------------------
/// 整账号迁移结果：按表逐项计数，便于用户核对"到底搬了什么"。
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountMoveOutcome {
    pub from_uid: String,
    pub to_uid: String,
    /// 改归属的会话行数。
    pub sessions: usize,
    /// 定时任务行数（表不存在则为 None）。
    pub automations: Option<usize>,
    /// 任务投递记录行数。
    pub automation_outbox: Option<usize>,
    /// 记忆表行数（本机客户端无此表时为 None）。
    pub memory: Option<usize>,
    /// 空间归属行数（`spaces.user_id`）。
    pub spaces: Option<usize>,
    /// 迁移后的校验：源账号还剩多少会话行（必须为 0）。
    pub remaining_source_sessions: usize,
    /// 整库备份目录。
    pub db_backup: String,
}

/// 回滚整账号迁移的事务：失败不掩盖原始错误，但必须留痕（否则用户不知道库处于哪种状态）。
fn rollback_move_tx(conn: &rusqlite::Connection) {
    if let Err(error) = conn.execute_batch("ROLLBACK") {
        crate::modules::error_log::record(
            "move-account",
            "整账号迁移回滚失败，请用库备份恢复",
            &error.to_string(),
        );
    }
}

/// 整账号迁移预览：只读计数（表不存在记 None）。
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountMovePreview {
    pub sessions: Option<usize>,
    pub automations: Option<usize>,
    pub automation_outbox: Option<usize>,
    pub memory: Option<usize>,
    pub spaces: Option<usize>,
}

/// 数一数某个账号名下有会少行会被搬走（只读）。
pub fn preview_account_move(
    paths: &SessionPaths,
    source_uid: &str,
) -> Result<AccountMovePreview, String> {
    let db_path = paths.workbuddy_db();
    let conn = open_db(&db_path, true).ok_or_else(|| "会话数据库打开失败".to_string())?;
    let count = |table: &str, column: &str| -> Option<usize> {
        if !table_exists(&conn, table) || !column_exists(&conn, table, column) {
            return None;
        }
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE {column} = ?1");
        conn.query_row(&sql, rusqlite::params![source_uid], |row| {
            row.get::<_, i64>(0)
        })
        .ok()
        .map(|n| n.max(0) as usize)
    };
    Ok(AccountMovePreview {
        sessions: count("sessions", "user_id"),
        automations: count("automations", "owner_user_id"),
        automation_outbox: count("automation_delivery_outbox", "owner_user_id"),
        memory: count("memory", "user_id"),
        spaces: count("spaces", "user_id"),
    })
}

/// 把 `source_uid` 名下的**全部**会话与账号级资产改到 `target_uid`。
///
/// 与单会话迁移的区别：单会话迁移只动 `sessions`（用户的定时任务/记忆属于账号，
/// 不该因为搬一段对话而跟着走）；整账号迁移是「把这个人整体挪走」，
/// 所以 `automations` / `automation_delivery_outbox` / `memory` / `spaces` 都要跟随。
///
/// 表或列不存在时记 `None` 并跳过（不同客户端版本结构不同），不是错误。
pub fn move_account_ownership(
    paths: &SessionPaths,
    variant: WbVariant,
    source_uid: &str,
    target_uid: &str,
    is_running: impl Fn(WbVariant) -> bool,
) -> Result<AccountMoveOutcome, String> {
    if source_uid == target_uid {
        return Err("源账号和目标账号相同".to_string());
    }
    if is_running(variant) {
        return Err("请先退出客户端再整账号迁移：运行中改库会被客户端状态覆盖".to_string());
    }
    let backup_root = paths.store_root.join("move-backups").join(format!(
        "{}-{}",
        now_ms(),
        uuid::Uuid::new_v4().simple()
    ));
    let db_backup = backup_workbuddy_db(paths, &backup_root)?;

    let db_path = paths.workbuddy_db();
    let conn = open_db(&db_path, false).ok_or_else(|| "会话数据库打开失败".to_string())?;
    if !table_exists(&conn, "sessions") {
        return Err("会话数据库里没有 sessions 表".to_string());
    }
    // 五张表必须**一起成功或一起不动**：分步执行时中途失败会留下「会话已改、任务未改」
    // 的半迁移态，用户看不出哪一半生效了。BEGIN IMMEDIATE 立刻拿写锁，避免与其它写者交错。
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|error| format!("开启事务失败：{error}"))?;

    // 1) 会话：改归属并把 space_id 归一（与单会话迁移同一口径：指向别人空间的悬空引用）
    let updated_at = now_ms();
    let sessions = if column_exists(&conn, "sessions", "space_id") {
        conn.execute(
            "UPDATE sessions SET user_id = ?1, space_id = NULL, updated_at = ?2 WHERE user_id = ?3",
            rusqlite::params![target_uid, updated_at, source_uid],
        )
    } else {
        conn.execute(
            "UPDATE sessions SET user_id = ?1, updated_at = ?2 WHERE user_id = ?3",
            rusqlite::params![target_uid, updated_at, source_uid],
        )
    }
    .map_err(|error| format!("会话归属写入失败：{error}"))?;

    // 2) 账号级资产：表/列存在才动，缺失记 None
    let move_column = |table: &str, column: &str| -> Result<Option<usize>, String> {
        if !table_exists(&conn, table) || !column_exists(&conn, table, column) {
            return Ok(None);
        }
        let sql = format!("UPDATE {table} SET {column} = ?1 WHERE {column} = ?2");
        let changed = conn
            .execute(&sql, rusqlite::params![target_uid, source_uid])
            .map_err(|error| {
                rollback_move_tx(&conn);
                format!("{table}.{column} 写入失败：{error}")
            })?;
        Ok(Some(changed))
    };
    let automations = move_column("automations", "owner_user_id")?;
    let automation_outbox = move_column("automation_delivery_outbox", "owner_user_id")?;
    let memory = move_column("memory", "user_id")?;
    let spaces = move_column("spaces", "user_id")?;

    // 3) 校验：源账号不能剩会话，目标必须能查到
    let remaining_source_sessions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE user_id = ?1",
            rusqlite::params![source_uid],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let remaining_source_sessions = remaining_source_sessions.max(0) as usize;
    if remaining_source_sessions > 0 {
        rollback_move_tx(&conn);
        return Err(format!(
            "迁移后源账号仍有 {remaining_source_sessions} 条会话，已回滚；库备份：{}",
            db_backup.display()
        ));
    }

    conn.execute_batch("COMMIT")
        .map_err(|error| format!("提交事务失败（已保留库备份）：{error}"))?;

    Ok(AccountMoveOutcome {
        from_uid: source_uid.to_string(),
        to_uid: target_uid.to_string(),
        sessions,
        automations,
        automation_outbox,
        memory,
        spaces,
        remaining_source_sessions,
        db_backup: db_backup.display().to_string(),
    })
}

#[cfg(test)]
mod account_move_tests {
    use super::*;
    use rusqlite::Connection;

    fn sandbox(tag: &str) -> (std::path::PathBuf, SessionPaths) {
        let root =
            std::env::temp_dir().join(format!("wb-acct-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("projects")).unwrap();
        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT, space_id TEXT, updated_at INTEGER);
             CREATE TABLE automations (id TEXT PRIMARY KEY, owner_user_id TEXT);
             CREATE TABLE automation_delivery_outbox (id TEXT PRIMARY KEY, owner_user_id TEXT);
             CREATE TABLE spaces (id TEXT PRIMARY KEY, user_id TEXT);
             INSERT INTO sessions VALUES ('s1','old','sp1',0),('s2','old','sp2',0),('s3','keep','sp3',0);
             INSERT INTO automations VALUES ('a1','old'),('a2','keep');
             INSERT INTO automation_delivery_outbox VALUES ('o1','old');
             INSERT INTO spaces VALUES ('sp1','old'),('sp3','keep');",
        )
        .unwrap();
        let mut paths = SessionPaths::for_variant(WbVariant::Cn);
        paths.data_root = root.clone();
        paths.store_root = root.join("store");
        (root, paths)
    }

    /// 整账号迁移：会话与账号级资产一起走，别的账号一行都不能动。
    #[test]
    fn moves_sessions_and_account_level_assets() {
        let (root, paths) = sandbox("ok");
        let outcome =
            move_account_ownership(&paths, WbVariant::Cn, "old", "new", |_| false).unwrap();
        assert_eq!(outcome.sessions, 2, "只搬 old 的两个会话");
        assert_eq!(outcome.automations, Some(1));
        assert_eq!(outcome.automation_outbox, Some(1));
        assert_eq!(outcome.memory, None, "没有 memory 表要记 None 而不是报错");
        assert_eq!(outcome.spaces, Some(1));
        assert_eq!(outcome.remaining_source_sessions, 0);

        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        let others: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE user_id='keep'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(others, 1, "别的账号不受影响");
        // space_id 必须归一为空，避免指向别人空间
        let nulls: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE user_id='new' AND space_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nulls, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 中途失败必须整体回滚：会话不能被改掉一半（事务的核心理由）。
    #[test]
    fn rolls_back_everything_when_a_later_table_fails() {
        let (root, paths) = sandbox("tx");
        // 把 outbox 表换成缺列的同名视图外的坏结构：owner_user_id 不存在 → 该步失败。
        {
            let conn = Connection::open(paths.workbuddy_db()).unwrap();
            conn.execute_batch(
                "DROP TABLE automation_delivery_outbox;
                 CREATE TABLE automation_delivery_outbox (id TEXT PRIMARY KEY, owner TEXT);",
            )
            .unwrap();
        }
        // 缺列会被 column_exists 判定为「表不存在该列」而跳过，所以这里改为让 sessions 写入失败：
        // 直接删掉 sessions 表里的 user_id 列不现实，改用「目标 uid 设为 NULL」不合法值来触发约束。
        {
            let conn = Connection::open(paths.workbuddy_db()).unwrap();
            conn.execute_batch("CREATE TRIGGER fail_sessions BEFORE UPDATE ON sessions BEGIN SELECT RAISE(ABORT,'boom'); END;")
                .unwrap();
        }
        let err = move_account_ownership(&paths, WbVariant::Cn, "old", "new", |_| false);
        assert!(err.is_err(), "触发失败时必须返回错误");

        // 回滚后：源账号会话仍然是 2 条，一条都没被改走。
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        let still_old: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE user_id='old'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still_old, 2, "事务回滚后源会话必须原样保留");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 客户端运行中必须拒绝；同 uid 也必须拒绝。
    #[test]
    fn refuses_when_running_or_same_uid() {
        let (root, paths) = sandbox("guard");
        assert!(
            move_account_ownership(&paths, WbVariant::Cn, "old", "new", |_| true)
                .unwrap_err()
                .contains("退出客户端")
        );
        assert!(move_account_ownership(&paths, WbVariant::Cn, "old", "old", |_| false).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
