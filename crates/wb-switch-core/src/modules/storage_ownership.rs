//! 只读归属体检：磁盘上的会话正文，有多少份「云端还有」，有多少份「只在本地」。
//!
//! 为什么需要这一层：`audit-storage` 只回答「有多少体积疑似多份」，
//! `verify-duplicates` 只回答「疑似多份里哪些真的相同」。两者都不能回答
//! 一个更要紧的问题——**一旦清空本地，哪些内容会永久消失**。
//!
//! 判据只有两条，都来自客户端自己的数据：
//! - 正文 `projects/<编码cwd>/<id>.jsonl` 存在 → 这份内容在本地；
//! - 会话 id 出现在 `edge-sync-mapping*.db` 的 `edge_sync_mapping` 表里 → 云端有登记。
//!
//! 有映射 = 丢了能回来；无映射 = 丢了就没了。这条界线决定「保数据」还是「清空重来」。
//!
//! 三个容易做错的地方，这里都显式处理：
//! 1. **不能只看版本号最高的映射库**。客户端会演进文件名，本机实测 v2/v3/v4 并存，
//!    行可能落在旧库里；只看最新会把它误判成「只在本地」，从而把结论推向保守方向。
//!    所以这里把数据根下所有 `edge-sync-mapping*.db` 的 id 合并成一个集合。
//! 2. **正文存在但 `sessions` 表没有行**（孤儿正文）既不是云端有、也不是「在用」，
//!    单独归类，避免混进「只在本地」把数字放大。
//! 3. **已进客户端回收站**（`deleted_at` 非空）的本地正文，与当前可见的分开计，
//!    因为它们的「丢失代价」不同。
//!
//! 全程只读：数据库用 `SQLITE_OPEN_READ_ONLY` 打开，文件只读元数据，不改任何内容。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::modules::session::{
    column_exists, edge_sync_db_version, open_db, table_exists, SessionPaths,
};
use crate::modules::variant::WbVariant;

/// 一类体积统计。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnershipBucket {
    pub files: usize,
    pub bytes: u64,
}

impl OwnershipBucket {
    fn add(&mut self, size: u64) {
        self.files += 1;
        self.bytes = self.bytes.saturating_add(size);
    }
}

/// 单个映射库的读取情况（便于发现「库在、但读不出来」这种假阴性）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MappingDbStat {
    pub file: String,
    /// `edge_sync_mapping` 行数；读不出时为 0。
    pub rows: usize,
    /// 是否成功打开并读到表。
    pub readable: bool,
}

/// 侧边栏可见性五档（只读统计，不改任何会话状态）。
///
/// 客户端侧边栏与数据库行的关系实际有五种，混在一起会把「能看见但缺正文」
/// 和「回收站残留行」算成同一类：
/// 1. 未删除 + 正文在（正常可见）
/// 2. 未删除 + 正文缺失（客户端能看见、内容不在本地，真异常）
/// 3. 已删除 + 正文在（回收站里还有正文）
/// 4. 已删除 + 正文缺失（正常残留行）
/// 5. 正文在、`sessions` 表无行（表外孤儿，侧边栏不可见）
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarVisibility {
    pub live_with_body: usize,
    pub live_missing_body: usize,
    pub trashed_with_body: usize,
    pub trashed_missing_body: usize,
    pub orphan_body: usize,
}

/// 「只在本地」里最占空间的样本，便于人工核对。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalOnlySample {
    pub size_bytes: u64,
    /// 会话 id 前 8 位：够定位，又不至于把整串贴进 issue。
    pub id_prefix: String,
    /// 归属账号 uid 前 6 位。
    pub owner_prefix: String,
    pub title: String,
    pub updated_at: i64,
}

/// 归属体检结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageOwnershipReport {
    pub variant: String,
    /// 磁盘上扫到的正文文件数 / 总字节。
    pub scanned_files: usize,
    pub total_bytes: u64,
    /// 有云端映射：丢了能从云端找回。
    pub cloud_backed: OwnershipBucket,
    /// 无映射且未进回收站：**丢了就没了**。
    pub local_only: OwnershipBucket,
    /// 无映射但已进客户端回收站。
    pub local_trashed: OwnershipBucket,
    /// 正文在、`sessions` 表无对应行（客户端里已不可见）。
    pub orphan: OwnershipBucket,
    /// 侧边栏可见性五档：与「云端/本地」正交，单独统计。
    pub sidebar_visibility: SidebarVisibility,
    /// **未删除**但本地没有正文的会话数：客户端能看到、内容却不在本地，属真异常（0 字节）。
    pub db_only_live: usize,
    /// 已删除（在客户端回收站）且正文也已不在的会话数：正常残留，仅作对照。
    pub db_only_trashed: usize,
    /// 读到的映射库明细。
    pub mapping_dbs: Vec<MappingDbStat>,
    /// 「只在本地且未删除」里最大的若干份。
    pub local_only_top: Vec<LocalOnlySample>,
    /// 一句话结论，CLI 可直接打印。
    pub verdict: String,
}

/// 只读体检：按「云端有映射 / 只在本地」给会话正文分桶。
///
/// `keep_top` 控制 `local_only_top` 的条数。
pub fn audit_ownership(
    paths: &SessionPaths,
    variant: WbVariant,
    keep_top: usize,
) -> Result<StorageOwnershipReport, String> {
    let root = paths.projects_dir();
    if !root.is_dir() {
        return Err("会话正文目录不存在，无法体检".to_string());
    }
    // 必须用 paths 的数据根，不能用 variant.data_root()：单测会注入临时根，
    // 走全局根就会读到真实用户库（曾因此在本机实测时读到 3315 条真实会话）。
    let db_path = paths.data_root.join("workbuddy.db");
    if !db_path.is_file() {
        return Err("会话数据库不存在，无法判断归属".to_string());
    }

    let sessions = load_session_owners(&db_path)?;
    let (mapping_ids, mapping_dbs) = collect_mapping_ids(&paths.data_root);

    let mut report = StorageOwnershipReport {
        variant: variant.as_str().to_string(),
        scanned_files: 0,
        total_bytes: 0,
        cloud_backed: OwnershipBucket::default(),
        local_only: OwnershipBucket::default(),
        local_trashed: OwnershipBucket::default(),
        orphan: OwnershipBucket::default(),
        sidebar_visibility: SidebarVisibility::default(),
        db_only_live: 0,
        db_only_trashed: 0,
        mapping_dbs,
        local_only_top: Vec::new(),
        verdict: String::new(),
    };

    let mut files: Vec<(PathBuf, u64)> = Vec::new();
    walk_jsonl(&root, &mut files, 0)?;

    let mut seen: HashSet<String> = HashSet::new();
    let mut local_only_sizes: Vec<LocalOnlySample> = Vec::new();

    for (path, size) in &files {
        report.scanned_files += 1;
        report.total_bytes = report.total_bytes.saturating_add(*size);
        let id = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            report.orphan.add(*size);
            report.sidebar_visibility.orphan_body += 1;
            continue;
        }
        let Some(owner) = sessions.get(&id) else {
            report.orphan.add(*size);
            report.sidebar_visibility.orphan_body += 1;
            continue;
        };
        seen.insert(id.clone());
        if owner.deleted_at.is_some() {
            report.sidebar_visibility.trashed_with_body += 1;
        } else {
            report.sidebar_visibility.live_with_body += 1;
        }
        if mapping_ids.contains(&id) {
            report.cloud_backed.add(*size);
            continue;
        }
        if owner.deleted_at.is_some() {
            report.local_trashed.add(*size);
            continue;
        }
        report.local_only.add(*size);
        local_only_sizes.push(LocalOnlySample {
            size_bytes: *size,
            id_prefix: head_chars(&id, 8),
            owner_prefix: head_chars(&owner.user_id, 6),
            title: owner.title.clone(),
            updated_at: owner.updated_at,
        });
    }

    // 有行无正文要分开算：未删除的才算异常（客户端能看到却读不出内容），
    // 已删除的是回收站残留行，误把它们算成"客户端可在无正文状态工作"会得出相反结论
    // （2026-12-05 实测教训：1517 个全是已删除行，未删除的 1669 个全部有正文）。
    for (id, owner) in &sessions {
        if seen.contains(id) {
            continue;
        }
        if owner.deleted_at.is_some() {
            report.db_only_trashed += 1;
            report.sidebar_visibility.trashed_missing_body += 1;
        } else {
            report.db_only_live += 1;
            report.sidebar_visibility.live_missing_body += 1;
        }
    }

    local_only_sizes.sort_by_key(|sample| std::cmp::Reverse(sample.size_bytes));
    local_only_sizes.truncate(keep_top.max(1));
    report.local_only_top = local_only_sizes;
    report.verdict = verdict_of(&report);
    Ok(report)
}

/// `sessions` 表里的一行归属信息。
#[derive(Debug, Clone)]
pub(crate) struct SessionOwner {
    pub(crate) user_id: String,
    pub(crate) title: String,
    pub(crate) updated_at: i64,
    pub(crate) deleted_at: Option<i64>,
}

/// 读出全部会话的归属（包含已进回收站的；不筛账号）。
pub(crate) fn load_session_owners(db_path: &Path) -> Result<HashMap<String, SessionOwner>, String> {
    let conn = open_db(db_path, true).ok_or_else(|| "会话数据库打开失败".to_string())?;
    if !table_exists(&conn, "sessions") {
        return Err("会话数据库里没有 sessions 表".to_string());
    }
    let has_title = column_exists(&conn, "sessions", "title");
    let has_updated = column_exists(&conn, "sessions", "updated_at");
    let title_expr = if has_title { "title" } else { "NULL" };
    let updated_expr = if has_updated { "updated_at" } else { "0" };
    let sql = format!("SELECT id, user_id, {title_expr}, {updated_expr}, deleted_at FROM sessions");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|error| format!("查询会话失败：{error}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                SessionOwner {
                    user_id: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    title: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    updated_at: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    deleted_at: row.get::<_, Option<i64>>(4)?,
                },
            ))
        })
        .map_err(|error| format!("查询会话失败：{error}"))?;
    let mut map = HashMap::new();
    for row in rows.flatten() {
        map.insert(row.0, row.1);
    }
    Ok(map)
}

/// 合并数据根下**所有** `edge-sync-mapping*.db` 的会话 id。
///
/// 只看版本号最高的那个会漏：本机实测 v2/v3/v4 并存，行可能落在旧库。
pub(crate) fn collect_mapping_ids(data_root: &Path) -> (HashSet<String>, Vec<MappingDbStat>) {
    let mut ids: HashSet<String> = HashSet::new();
    let mut stats: Vec<MappingDbStat> = Vec::new();

    let mut candidates: Vec<(u64, PathBuf)> = std::fs::read_dir(data_root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let version = edge_sync_db_version(&path)?;
            path.is_file().then_some((version, path))
        })
        .collect();
    // 定序只为输出稳定；读取顺序不影响合并结果。
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    for (_, path) in candidates {
        let file = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_string();
        let Some(conn) = open_db(&path, true) else {
            stats.push(MappingDbStat {
                file,
                rows: 0,
                readable: false,
            });
            continue;
        };
        if !table_exists(&conn, "edge_sync_mapping") {
            stats.push(MappingDbStat {
                file,
                rows: 0,
                readable: false,
            });
            continue;
        }
        // 两个 id 列都可能承载会话 id（不同客户端版本用不同列），有哪列读哪列。
        for column in ["session_id", "conversation_id"] {
            if !column_exists(&conn, "edge_sync_mapping", column) {
                continue;
            }
            let sql = format!("SELECT {column} FROM edge_sync_mapping");
            let Ok(mut stmt) = conn.prepare(&sql) else {
                continue;
            };
            let Ok(iter) = stmt.query_map([], |row| row.get::<_, Option<String>>(0)) else {
                continue;
            };
            for value in iter.flatten().flatten() {
                let value = value.trim().to_string();
                if !value.is_empty() {
                    ids.insert(value);
                }
            }
        }
        let rows = conn
            .query_row("SELECT COUNT(*) FROM edge_sync_mapping", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap_or(0)
            .max(0) as usize;
        stats.push(MappingDbStat {
            file,
            rows,
            readable: true,
        });
    }
    (ids, stats)
}

/// 递归收集 `*.jsonl` 的路径与字节数（只读元数据，不读内容）。限制层数防异常目录。
pub(crate) fn walk_jsonl(
    dir: &Path,
    out: &mut Vec<(PathBuf, u64)>,
    depth: usize,
) -> Result<(), String> {
    if depth > 4 {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir).map_err(|error| format!("读取目录失败：{error}"))? {
        let entry = entry.map_err(|error| format!("读取目录项失败：{error}"))?;
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            walk_jsonl(&path, out, depth + 1)?;
            continue;
        }
        if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
            continue;
        }
        out.push((path, meta.len()));
    }
    Ok(())
}

fn head_chars(text: &str, count: usize) -> String {
    text.trim().chars().take(count).collect()
}

/// 一句话结论：直接决定「保数据」还是「清空重来」。
fn verdict_of(report: &StorageOwnershipReport) -> String {
    if report.total_bytes == 0 {
        return "磁盘上没有会话正文。".to_string();
    }
    if report.local_only.files == 0 {
        // 未删除却读不出正文，是比"有没有映射"更紧的问题：客户端里会点开成空会话。
        if report.db_only_live > 0 {
            return format!(
                "全部正文都有云端映射，但有 {} 个未删除会话在本地读不到正文；先查这些再谈清理。",
                report.db_only_live
            );
        }
        return format!(
            "全部正文（{} 个）都有云端映射，清空本地后可全量找回。",
            report.cloud_backed.files + report.local_trashed.files
        );
    }
    let gb = report.local_only.bytes as f64 / 1024.0 / 1024.0 / 1024.0;
    format!(
        "有 {} 份正文（{:.2} GB）无云端映射且未删除，清空即永久丢失；先备份这部分再谈清空。",
        report.local_only.files, gb
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn temp_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "wb-ownership-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ))
    }

    /// 建一个最小客户端数据根：projects/ + workbuddy.db + 指定版本的映射库。
    fn make_root(root: &Path) -> SessionPaths {
        std::fs::create_dir_all(root.join("projects").join("ws-a")).unwrap();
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
        paths.data_root = root.to_path_buf();
        paths
    }

    fn add_session(root: &Path, id: &str, uid: &str, title: &str, deleted: bool) {
        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        conn.execute(
            "INSERT INTO sessions (id, user_id, title, updated_at, deleted_at) VALUES (?1, ?2, ?3, 0, ?4)",
            rusqlite::params![id, uid, title, if deleted { Some(1i64) } else { None }],
        )
        .unwrap();
    }

    fn add_mapping(
        root: &Path,
        file: &str,
        session_id: Option<&str>,
        conversation_id: Option<&str>,
    ) {
        let conn = Connection::open(root.join(file)).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS edge_sync_mapping (
                    session_id TEXT,
                    conversation_id TEXT
                );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO edge_sync_mapping (session_id, conversation_id) VALUES (?1, ?2)",
            rusqlite::params![session_id, conversation_id],
        )
        .unwrap();
    }

    fn write_body(paths: &SessionPaths, id: &str, bytes: &[u8]) {
        std::fs::write(
            paths
                .projects_dir()
                .join("ws-a")
                .join(format!("{id}.jsonl")),
            bytes,
        )
        .unwrap();
    }

    /// 分桶必须按「有无云端映射」切，且映射要看**全部**映射库，不能只看最高版本。
    #[test]
    fn buckets_split_by_cloud_mapping_across_all_db_versions() {
        let root = temp_root("buckets");
        let paths = make_root(&root);
        // v2 是低版本库、v4 是最高版本库；把 cloud-a 的映射只放进 v2。
        add_mapping(&root, "edge-sync-mapping-v2.db", Some("cloud-a"), None);
        add_mapping(&root, "edge-sync-mapping-v4.db", None, Some("cloud-b"));
        add_session(&root, "cloud-a", "uid-1", "云端 A", false);
        add_session(&root, "cloud-b", "uid-1", "云端 B", false);
        add_session(&root, "local-a", "uid-2", "只在本地", false);
        add_session(&root, "trash-a", "uid-2", "回收站", true);
        write_body(&paths, "cloud-a", b"aaaa");
        write_body(&paths, "cloud-b", b"bbbb");
        write_body(&paths, "local-a", b"cccccc");
        write_body(&paths, "trash-a", b"dd");
        // 正文在、sessions 表无对应行
        write_body(&paths, "orphan-a", b"eeee");

        let report = audit_ownership(&paths, WbVariant::Cn, 10).unwrap();

        assert_eq!(report.scanned_files, 5);
        assert_eq!(report.total_bytes, 4 + 4 + 6 + 2 + 4);
        // 只读最高版本库会把 cloud-a 误判成「只在本地」，这里必须判成云端。
        assert_eq!(
            report.cloud_backed.files, 2,
            "会话 id 可来自 session_id 或 conversation_id 列"
        );
        assert_eq!(report.cloud_backed.bytes, 8);
        assert_eq!(report.local_only.files, 1);
        assert_eq!(report.local_only.bytes, 6);
        assert_eq!(report.local_trashed.files, 1);
        assert_eq!(report.orphan.files, 1);
        assert_eq!(report.db_only_live, 0);
        assert_eq!(report.db_only_trashed, 0);
        assert_eq!(report.sidebar_visibility.live_with_body, 3);
        assert_eq!(report.sidebar_visibility.live_missing_body, 0);
        assert_eq!(report.sidebar_visibility.trashed_with_body, 1);
        assert_eq!(report.sidebar_visibility.trashed_missing_body, 0);
        assert_eq!(report.sidebar_visibility.orphan_body, 1);
        assert_eq!(report.mapping_dbs.len(), 2);
        assert!(report.verdict.contains("永久丢失"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `sessions` 有行但没有正文：**未删除**的单独计（异常），已删除的只作对照。
    ///
    /// 这条区分是 2026-12-05 的实测教训：把两类混在一起会得出「客户端能在没有正文的
    /// 状态下正常工作，所以清空本地是安全的」这种反向结论。
    #[test]
    fn db_only_sessions_split_live_from_trashed() {
        let root = temp_root("dbonly");
        let paths = make_root(&root);
        add_mapping(&root, "edge-sync-mapping-v2.db", Some("cloud-a"), None);
        add_session(&root, "cloud-a", "uid-1", "云端 A", false);
        add_session(&root, "lost-live", "uid-1", "未删除但正文丢了", false);
        add_session(&root, "lost-trashed", "uid-1", "已删除且正文也没了", true);
        write_body(&paths, "cloud-a", b"aaaa");

        let report = audit_ownership(&paths, WbVariant::Cn, 10).unwrap();

        assert_eq!(report.db_only_live, 1, "未删除缺正文：异常");
        assert_eq!(report.db_only_trashed, 1, "已删除缺正文：回收站残留");
        assert_eq!(report.sidebar_visibility.live_with_body, 1);
        assert_eq!(report.sidebar_visibility.live_missing_body, 1);
        assert_eq!(report.sidebar_visibility.trashed_with_body, 0);
        assert_eq!(report.sidebar_visibility.trashed_missing_body, 1);
        assert_eq!(report.sidebar_visibility.orphan_body, 0);
        assert_eq!(report.local_only.files, 0);
        // 存在未删除却读不到正文的会话时，结论必须先提示这件事，不能只说「可全量找回」。
        assert!(report.verdict.contains("读不到正文"), "{}", report.verdict);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 样本按体积降序、id 与 uid 只留前缀（可定位但不整串落盘）。
    #[test]
    fn local_only_samples_are_truncated_and_sorted() {
        let root = temp_root("samples");
        let paths = make_root(&root);
        add_session(&root, "small-id-aaaa", "uid-1234567890", "小", false);
        add_session(&root, "big-id-sample", "uid-9999999999", "大", false);
        write_body(&paths, "small-id-aaaa", b"xx");
        write_body(&paths, "big-id-sample", b"xxxxxxxxxx");

        let report = audit_ownership(&paths, WbVariant::Cn, 10).unwrap();

        assert_eq!(report.local_only_top.len(), 2);
        assert_eq!(report.local_only_top[0].title, "大");
        assert_eq!(report.local_only_top[0].id_prefix, "big-id-s");
        assert_eq!(report.local_only_top[0].owner_prefix, "uid-99");

        let _ = std::fs::remove_dir_all(&root);
    }
}
