//! 只读的「隔离计划」+ 可回滚的隔离执行与恢复。
//!
//! 为什么不直接给一个「清理」按钮：映射行只代表客户端把会话登记到了云端，**不代表
//! 内容已完整上传**，本机无法验证。所以正确顺序是：先隔离 1–2 个组 → 在客户端确认
//! 会话能正常打开、内容完整 → 再谈全量隔离。
//!
//! 三段式：
//! - [`plan_quarantine`]：**只读**，列出候选组与被拦下的组；
//! - [`execute_quarantine`]：把正文**移动**进隔离目录（不删除、不动数据库行与关联表），
//!   事前备份数据库、先写 manifest 再搬、搬完按 manifest 逐条校验；
//! - [`restore_quarantine`]：按 manifest 整条搬回原位并校验体积。
//!
//! 执行的三条硬约束：客户端必须已退出、必须持有档位操作锁、目标组必须**全部**有云端映射
//! （执行时重新校验，不复用计划结果——计划可能已过期）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::modules::session::{backup_workbuddy_db, SessionPaths};
use crate::modules::session_link;
use crate::modules::storage_ownership::{collect_mapping_ids, load_session_owners, walk_jsonl};
use crate::modules::variant::WbVariant;

/// 一个可考虑隔离的关联组。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuarantineCandidate {
    pub group_id: String,
    /// 组标题取首个有标题的活跃成员。
    pub title: String,
    /// 组内活跃成员数。
    pub members: usize,
    /// 这些成员的正文合计字节。
    pub bytes: u64,
    /// 是否每个成员都有云端映射。为 false 的组**不会**进入候选（见 `blocked`）。
    pub all_cloud_backed: bool,
    /// 成员会话 id 前缀，便于在客户端里逐个核对。
    pub member_prefixes: Vec<String>,
    /// 组内正文绝对路径；`--print-script` 用。
    pub body_paths: Vec<String>,
}

/// 因含「只在本地」的正文而不建议隔离的组。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockedGroup {
    pub group_id: String,
    pub title: String,
    pub bytes: u64,
    /// 组内没有云端映射、且未删除的正文份数。
    pub local_only_files: usize,
    pub reason: String,
}

/// 隔离计划。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuarantinePlan {
    pub variant: String,
    /// 参与的正文总量（只统计活跃成员）。
    pub total_bytes: u64,
    /// 候选组，按可释放体积降序。
    pub candidates: Vec<QuarantineCandidate>,
    pub candidate_total_bytes: u64,
    /// 被拦下的组（含只在本地内容）。
    pub blocked: Vec<BlockedGroup>,
    /// 一句话说明该怎么用它。
    pub advice: String,
}

/// 只读生成隔离计划。`limit` 限制返回的候选组数（按体积降序）。
pub fn plan_quarantine(
    paths: &SessionPaths,
    variant: WbVariant,
    limit: usize,
) -> Result<QuarantinePlan, String> {
    let db_path = paths.data_root.join("workbuddy.db");
    if !db_path.is_file() {
        return Err("会话数据库不存在，无法生成隔离计划".to_string());
    }
    let owners = load_session_owners(&db_path)?;
    let (mapped, _dbs) = collect_mapping_ids(&paths.data_root);
    let store = match session_link::load_store(paths) {
        session_link::StoreState::Ready(store) => store,
        session_link::StoreState::Missing => {
            return Err("没有关联组记录；先用「关联会话」把同一段对话关联起来".to_string())
        }
        session_link::StoreState::Unavailable(reason) => {
            return Err(format!("关联记录暂不可用：{reason}"))
        }
    };

    // 会话 id → 正文字节（一次遍历，避免逐组重复 stat）。
    let mut sizes: HashMap<String, (u64, std::path::PathBuf)> = HashMap::new();
    let mut files: Vec<(std::path::PathBuf, u64)> = Vec::new();
    walk_jsonl(&paths.projects_dir(), &mut files, 0)?;
    for (path, size) in files {
        if let Some(stem) = path.file_stem().and_then(|value| value.to_str()) {
            sizes.insert(stem.to_string(), (size, path));
        }
    }

    let mut candidates: Vec<QuarantineCandidate> = Vec::new();
    let mut blocked: Vec<BlockedGroup> = Vec::new();
    let mut counted_total = 0u64;

    for group in &store.groups {
        let active: Vec<&session_link::LinkMember> = group
            .members
            .iter()
            .filter(|member| member.state == session_link::MemberState::Active)
            .collect();
        if active.is_empty() {
            continue;
        }
        let mut bytes = 0u64;
        let mut local_only_files = 0usize;
        let mut prefixes: Vec<String> = Vec::new();
        let mut body_paths: Vec<String> = Vec::new();
        let mut title = String::new();
        for member in &active {
            let (size, body_path) = sizes
                .get(&member.session_id)
                .map(|(size, path)| (*size, path.clone()))
                .unwrap_or((0, std::path::PathBuf::new()));
            bytes = bytes.saturating_add(size);
            if size > 0 {
                body_paths.push(body_path.display().to_string());
            }
            // 没有正文不算「只在本地」：那是回收站/云端态，不参与判定。
            if size > 0 {
                counted_total = counted_total.saturating_add(size);
                if !mapped.contains(&member.session_id) {
                    // 未删除且无映射：真正的「丢了就没了」。
                    if owners
                        .get(&member.session_id)
                        .is_some_and(|owner| owner.deleted_at.is_none())
                    {
                        local_only_files += 1;
                    }
                }
            }
            if title.is_empty() {
                if let Some(owner) = owners.get(&member.session_id) {
                    if !owner.title.trim().is_empty() {
                        title = owner.title.clone();
                    }
                }
            }
            prefixes.push(member.session_id.chars().take(8).collect());
        }
        if bytes == 0 {
            continue;
        }
        if local_only_files > 0 {
            blocked.push(BlockedGroup {
                group_id: group.id.clone(),
                title: if title.is_empty() {
                    group.id.chars().take(8).collect()
                } else {
                    title
                },
                bytes,
                local_only_files,
                reason: format!(
                    "组内有 {local_only_files} 份正文没有云端映射，隔离后无法从云端找回"
                ),
            });
            continue;
        }
        candidates.push(QuarantineCandidate {
            group_id: group.id.clone(),
            title: if title.is_empty() {
                group.id.chars().take(8).collect()
            } else {
                title
            },
            members: active.len(),
            bytes,
            all_cloud_backed: true,
            member_prefixes: prefixes,
            body_paths,
        });
    }

    candidates.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    blocked.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    let candidate_total_bytes = candidates.iter().map(|item| item.bytes).sum();
    candidates.truncate(limit.max(1));

    let advice = if candidates.is_empty() {
        "没有可候选的组：要么没有关联组，要么所有组都含「只在本地」的正文。".to_string()
    } else {
        format!(
            "共 {} 个组可作为试点（合计 {:.2} GB）。建议先取体积最小的 1–2 个组，\
用执行入口隔离后在客户端打开这些会话，确认内容完整再谈全量。本计划只读，未改动任何文件。",
            candidates.len(),
            candidate_total_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
        )
    };

    Ok(QuarantinePlan {
        variant: variant.as_str().to_string(),
        total_bytes: counted_total,
        candidates,
        candidate_total_bytes,
        blocked,
        advice,
    })
}

// ---------------------------------------------------------------------------
// 隔离执行与恢复（可回滚）
// ---------------------------------------------------------------------------

/// 隔离目录里的 manifest 条目：搬走了什么、从哪来、多大。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuarantineEntry {
    pub session_id: String,
    pub group_id: String,
    /// 原路径（恢复时原样搬回）。
    pub from: String,
    /// 隔离目录内的文件名。
    pub file: String,
    pub bytes: u64,
    /// 正文内容哈希（可选）。`--verify-hash` 时才记录：读一遍 GB 级正文代价明确，
    /// 但试点验证「云端回填是否等价」时，这是唯一能证明「搬来搬去没被改坏」的证据。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// 隔离目录里的 manifest：执行与恢复唯一依据。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuarantineManifest {
    pub version: u32,
    pub created_at: i64,
    pub variant: String,
    pub entries: Vec<QuarantineEntry>,
}

/// 隔离执行结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuarantineOutcome {
    /// 隔离目录（恢复时把它交给 `restore_quarantine`）。
    pub dir: String,
    pub moved_files: usize,
    pub bytes: u64,
    pub groups: usize,
    /// 数据库备份路径（整库回滚用）。
    pub db_backup: String,
    /// 搬运结束后发现客户端已在运行：这批会话可能被读到半份内容，必须恢复。
    pub client_started_during_run: bool,
    pub advice: String,
}

/// 恢复结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreOutcome {
    pub restored_files: usize,
    pub bytes: u64,
    /// 因原位置已存在同名文件而跳过的数量（不覆盖，交人工判断）。
    pub skipped_existing: usize,
    /// 隔离目录里找不到对应文件的条数（不动，留给人工核对）。
    pub missing_files: usize,
    /// 内容哈希对不上、留在隔离目录的条数（只在 manifest 记过 sha256 时可能非零）。
    pub corrupt_files: usize,
}

const MANIFEST_NAME: &str = "manifest.json";

/// 把指定关联组的正文移入隔离目录。
///
/// `is_running` 由调用方注入（桌面/CLI 各自判定），返回 true 时直接拒绝：
/// 客户端运行中搬正文会让它读到半份内容。执行时会**重新校验**这三个条件，
/// 不信任调用方给的计划：组存在、组内每个活跃成员都有云端映射、正文都在位。
/// 执行隔离。`verify_hash` 为真时对每个正文算 sha256 并写进 manifest，
/// 恢复时据此校验内容未被改坏（试点验证推荐开启；纯省空间用法可以关）。
pub fn execute_quarantine(
    paths: &SessionPaths,
    variant: WbVariant,
    group_ids: &[String],
    is_running: impl Fn(WbVariant) -> bool,
    verify_hash: bool,
) -> Result<QuarantineOutcome, String> {
    if group_ids.is_empty() {
        return Err("没有指定要隔离的关联组".to_string());
    }
    if is_running(variant) {
        return Err("请先退出客户端再隔离：运行中搬正文会让它读到半份内容".to_string());
    }
    // 档位操作锁：与复制/同步共用，避免两个入口同时写同一批文件。
    let _lock = session_link::try_acquire_variant_ops_lock(paths, variant)?;

    let db_path = paths.data_root.join("workbuddy.db");
    if !db_path.is_file() {
        return Err("会话数据库不存在，未隔离".to_string());
    }
    let owners = load_session_owners(&db_path)?;
    let (mapped, _dbs) = collect_mapping_ids(&paths.data_root);
    let store = match session_link::load_store(paths) {
        session_link::StoreState::Ready(store) => store,
        session_link::StoreState::Missing => return Err("没有关联组记录，未隔离".to_string()),
        session_link::StoreState::Unavailable(reason) => {
            return Err(format!("关联记录暂不可用（{reason}），未隔离"))
        }
    };

    // 逐组校验，任一不满足就整批拒绝（不做"能搬几个搬几个"）。
    // 校验时就把「要搬的文件 + 体积」定下来：后面写 manifest 与搬运用同一份数据，
    // 不再重新 stat —— 二次读取若发现文件消失只能静默跳过，会变成"以为隔离了但少一个"。
    let mut planned: Vec<(String, Vec<QuarantineEntry>)> = Vec::new();
    let mut planned_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for group_id in group_ids {
        let Some(group) = store.groups.iter().find(|group| &group.id == group_id) else {
            return Err(format!("关联组 {group_id} 不存在，未隔离"));
        };
        let active: Vec<String> = group
            .members
            .iter()
            .filter(|member| member.state == session_link::MemberState::Active)
            .map(|member| member.session_id.clone())
            .collect();
        if active.is_empty() {
            return Err(format!("关联组 {group_id} 没有活跃成员，未隔离"));
        }
        let mut entries: Vec<QuarantineEntry> = Vec::new();
        for session_id in &active {
            // 回收站里的行不动：那些内容本来就不在客户端可见范围内。
            if owners
                .get(session_id)
                .is_some_and(|owner| owner.deleted_at.is_some())
            {
                continue;
            }
            if !mapped.contains(session_id) {
                return Err(format!(
                    "会话 {} 没有云端映射，隔离后无法找回，整批未执行",
                    head(session_id, 8)
                ));
            }
            let Some(path) = super::session::find_project_jsonl(paths, session_id) else {
                return Err(format!(
                    "会话 {} 的正文不存在，整批未执行",
                    head(session_id, 8)
                ));
            };
            let bytes = std::fs::metadata(&path)
                .map_err(|error| format!("读取正文体积失败：{error}"))?
                .len();
            if bytes == 0 {
                return Err(format!(
                    "会话 {} 的正文是空文件，整批未执行",
                    head(session_id, 8)
                ));
            }
            // 同一会话可能被多个组引用（历史数据里的重复关联）：去重，否则隔离目录里
            // 会出现同名文件并在中途报错（那会留下"搬了一半"的状态）。
            if !planned_ids.insert(session_id.clone()) {
                continue;
            }
            // 哈希在搬走前算：此时读的是原位文件，能证明「搬过去的那份就是这份」。
            let sha256 = if verify_hash {
                Some(sha256_file(&path).map_err(|error| format!("计算正文哈希失败：{error}"))?)
            } else {
                None
            };
            entries.push(QuarantineEntry {
                session_id: session_id.clone(),
                group_id: group_id.clone(),
                from: path.display().to_string(),
                file: format!("{session_id}.jsonl"),
                bytes,
                sha256,
            });
        }
        planned.push((group_id.clone(), entries));
    }

    let planned_files: usize = planned.iter().map(|(_, entries)| entries.len()).sum();
    if planned_files == 0 {
        return Err("点名到的组里没有可隔离的正文（都已在回收站？），未隔离".to_string());
    }

    // 隔离目录：每次执行一个独立子目录，恢复只需这一个参数。
    let dir = paths.store_root.join("quarantine").join(format!(
        "{}-{}",
        crate::modules::config::now_ms(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).map_err(|error| format!("隔离目录创建失败：{error}"))?;
    let backup_dir = dir.join("db-backup");
    let db_backup = match backup_workbuddy_db(paths, &backup_dir) {
        Ok(path) => path,
        Err(error) => {
            // 备份失败就别留一个空隔离目录，避免下次误以为是历史隔离。
            if let Err(cleanup) = std::fs::remove_dir_all(&dir) {
                crate::modules::error_log::record(
                    "quarantine",
                    "清理空隔离目录失败",
                    &format!("{dir:?}：{cleanup}"),
                );
            }
            return Err(error);
        }
    };

    // 先写 manifest 再搬：即使中途崩溃，也能按 manifest 逐条搬回。
    let manifest = QuarantineManifest {
        version: 1,
        created_at: crate::modules::config::now_ms(),
        variant: variant.as_str().to_string(),
        entries: planned
            .iter()
            .flat_map(|(_, entries)| entries.iter().cloned())
            .collect(),
    };
    if let Err(error) = write_manifest(&dir.join(MANIFEST_NAME), &manifest) {
        if let Err(cleanup) = std::fs::remove_dir_all(&dir) {
            crate::modules::error_log::record(
                "quarantine",
                "manifest 失败后清理隔离目录失败",
                &format!("{dir:?}：{cleanup}"),
            );
        }
        return Err(error);
    }

    // 搬文件：先 rename（同盘零拷贝），失败再 copy+校验+删源。
    let mut moved = 0usize;
    let mut moved_bytes = 0u64;
    for entry in &manifest.entries {
        let from = PathBuf::from(&entry.from);
        let to = dir.join(&entry.file);
        if to.exists() {
            return Err(format!(
                "隔离目录里已存在 {}，已中止（原文件未动）",
                entry.file
            ));
        }
        move_file(&from, &to)?;
        // 搬完立刻按 manifest 校验体积：不一致说明中途出错，不能再继续。
        let size = std::fs::metadata(&to)
            .map_err(|error| format!("校验隔离文件失败：{error}"))?
            .len();
        if size != entry.bytes {
            return Err(format!(
                "{} 搬运后体积不一致（{} != {}），请勿继续，用 restore-quarantine 搬回",
                head(&entry.session_id, 8),
                size,
                entry.bytes
            ));
        }
        moved += 1;
        moved_bytes = moved_bytes.saturating_add(size);
    }

    // 搬运期间用户可能手动启动了客户端：那样它会读到半份正文，必须立刻告知并建议恢复。
    // 只在开始前检查一次是不够的（搬 50 GB 要几分钟）。
    let client_started_during_run = is_running(variant);
    let advice = if client_started_during_run {
        format!(
            "⚠ 搬运结束后检测到客户端已在运行：这批会话可能被读到半份内容。\
请退出客户端后立即运行 restore-quarantine --dir {} 搬回，再重新评估隔离窗口。",
            dir.display()
        )
    } else {
        format!(
            "已隔离 {} 个文件（{:.2} GB）。现在打开客户端，逐条确认这些会话能正常显示、内容完整；\
确认后再清理隔离目录，有任何不对就运行 restore-quarantine 搬回。",
            moved,
            moved_bytes as f64 / 1024.0 / 1024.0 / 1024.0
        )
    };

    Ok(QuarantineOutcome {
        dir: dir.display().to_string(),
        moved_files: moved,
        bytes: moved_bytes,
        groups: planned.len(),
        db_backup: db_backup.display().to_string(),
        client_started_during_run,
        advice,
    })
}

/// 按 manifest 把隔离的正文搬回原位，并校验体积。
///
/// 不覆盖已存在的文件、不改数据库行：隔离期间数据库行一直保留，所以搬回后
/// 客户端立刻就能读到内容，不需要任何补偿动作。
///
/// `paths` 用来校验「这些文件本来就属于这个档位」：manifest 里记的原路径必须落在
/// 本档位 `projects/` 下，避免把一份隔离目录恢复进另一个客户端的数据根（会把正文
/// 放到错误的位置，而且客户端永远读不到）。
pub fn restore_quarantine(paths: &SessionPaths, dir: &Path) -> Result<RestoreOutcome, String> {
    let manifest_path = dir.join(MANIFEST_NAME);
    if !manifest_path.is_file() {
        return Err(format!(
            "{} 下没有 manifest.json，不是隔离目录",
            dir.display()
        ));
    }
    let raw = std::fs::read_to_string(&manifest_path)
        .map_err(|error| format!("读取 manifest 失败：{error}"))?;
    let manifest: QuarantineManifest =
        serde_json::from_str(&raw).map_err(|error| format!("manifest 解析失败：{error}"))?;

    // 档位校验放在最前面：一条都不动就拒绝，避免"恢复了一半才发现放错地方"。
    // 锁也必须按 manifest 里记录的真实档位来取（锁文件按档位区分），
    // 否则国际版的恢复会和国际版的写入并行。
    let projects = paths.projects_dir();
    let manifest_variant = WbVariant::parse(Some(&manifest.variant));
    let _lock = session_link::try_acquire_variant_ops_lock(paths, manifest_variant)?;
    for entry in &manifest.entries {
        let target = PathBuf::from(&entry.from);
        if !target.starts_with(&projects) {
            return Err(format!(
                "manifest 里的路径不属于当前档位的数据根（{}），拒绝恢复。\
请确认 --variant 是否正确，或手工把文件搬回原路径",
                head(&entry.session_id, 8)
            ));
        }
    }

    let mut restored = 0usize;
    let mut bytes = 0u64;
    let mut skipped_existing = 0usize;
    let mut missing = 0usize;
    let mut corrupt = 0usize;
    for entry in &manifest.entries {
        let from = PathBuf::from(&entry.file);
        let source = dir.join(&from);
        if !source.is_file() {
            missing += 1;
            continue;
        }
        let target = PathBuf::from(&entry.from);
        if target.exists() {
            // 原位已有文件：可能用户在客户端重建了会话，不覆盖。
            skipped_existing += 1;
            continue;
        }
        // 有哈希就先验隔离副本：内容被改过/截断的正文宁可留在隔离目录，也不放回原位。
        if let Some(expected) = entry.sha256.as_deref() {
            let actual =
                sha256_file(&source).map_err(|error| format!("计算隔离副本哈希失败：{error}"))?;
            if actual != expected {
                corrupt += 1;
                continue;
            }
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("恢复目录创建失败：{error}"))?;
        }
        move_file(&source, &target)?;
        let size = std::fs::metadata(&target)
            .map_err(|error| format!("校验恢复文件失败：{error}"))?
            .len();
        if size != entry.bytes {
            return Err(format!(
                "{} 恢复后体积不一致（{} != {}），请人工核对",
                head(&entry.session_id, 8),
                size,
                entry.bytes
            ));
        }
        restored += 1;
        bytes = bytes.saturating_add(size);
    }
    Ok(RestoreOutcome {
        restored_files: restored,
        bytes,
        corrupt_files: corrupt,
        skipped_existing,
        missing_files: missing,
    })
}

/// 同盘走 rename（原子、零拷贝），跨盘退化为 copy + 删源。
///
/// 跨盘 copy 中途失败会在目标留下**半个文件**，而源还在：这种情况必须清掉半个目标，
/// 否则隔离目录里会多出一份体积不符的残片，恢复时被当成"原位已存在"而跳过。
fn move_file(from: &Path, to: &Path) -> Result<(), String> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            if let Err(error) = std::fs::copy(from, to) {
                // 清残片：尽力而为，失败也不掩盖原始错误，但要留痕。
                if let Err(cleanup) = std::fs::remove_file(to) {
                    crate::modules::error_log::record(
                        "quarantine",
                        "清理半份隔离文件失败，需人工核对隔离目录",
                        &format!("{to:?}：{cleanup}"),
                    );
                }
                return Err(format!("复制失败：{error}"));
            }
            std::fs::remove_file(from).map_err(|error| format!("删除源文件失败：{error}"))?;
            Ok(())
        }
    }
}

/// 计算文件内容 sha256（十六进制小写）。读一遍全文，调用方自行决定是否值得。
fn sha256_file(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = std::io::Read::read(&mut file, &mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn write_manifest(path: &Path, manifest: &QuarantineManifest) -> Result<(), String> {
    let text = serde_json::to_string_pretty(manifest)
        .map_err(|error| format!("manifest 序列化失败：{error}"))?;
    std::fs::write(path, text).map_err(|error| format!("manifest 写入失败：{error}"))
}

fn head(text: &str, count: usize) -> String {
    text.trim().chars().take(count).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::session_link::{LinkGroup, LinkMember, MemberState};
    use rusqlite::Connection;
    use std::path::{Path, PathBuf};

    fn temp_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "wb-quarantine-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ))
    }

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
        paths.store_root = root.join("store");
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

    fn add_mapping(root: &Path, session_id: &str) {
        let conn = Connection::open(root.join("edge-sync-mapping-v4.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS edge_sync_mapping (
                    session_id TEXT,
                    conversation_id TEXT
                );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO edge_sync_mapping (session_id, conversation_id) VALUES (?1, ?2)",
            rusqlite::params![session_id, format!("conv-{session_id}")],
        )
        .unwrap();
    }

    fn write_body(paths: &SessionPaths, id: &str, bytes: usize) {
        std::fs::write(
            paths
                .projects_dir()
                .join("ws-a")
                .join(format!("{id}.jsonl")),
            vec![b'x'; bytes],
        )
        .unwrap();
    }

    fn member(uid: &str, session_id: &str) -> LinkMember {
        LinkMember {
            member_id: format!("m-{session_id}"),
            account_id: Some(format!("acc-{uid}")),
            uid: uid.to_string(),
            session_id: session_id.to_string(),
            variant: None,
            state: MemberState::Active,
            linked_at: 1,
            last_synced_at: None,
        }
    }

    fn add_group(paths: &SessionPaths, id: &str, members: Vec<LinkMember>) {
        session_link::with_link_store_write(paths, |store| {
            store.groups.push(LinkGroup {
                id: id.to_string(),
                variant: WbVariant::Cn,
                created_at: 1,
                members,
                pair_bases: vec![],
            });
            Ok(())
        })
        .unwrap();
    }

    /// 全云映射的组进候选、含「只在本地」的组被拦下并说明原因。
    #[test]
    fn plan_separates_cloud_backed_from_local_only() {
        let root = temp_root("plan");
        let paths = make_root(&root);
        add_session(&root, "cloud-a", "uid-1", "全云组", false);
        add_session(&root, "cloud-b", "uid-2", "全云组", false);
        add_mapping(&root, "cloud-a");
        add_mapping(&root, "cloud-b");
        add_session(&root, "local-a", "uid-1", "含本地组", false);
        add_mapping(&root, "local-a");
        add_session(&root, "local-b", "uid-2", "含本地组", false);
        // local-b 无映射：该组必须被拦下
        write_body(&paths, "cloud-a", 100);
        write_body(&paths, "cloud-b", 50);
        write_body(&paths, "local-a", 10);
        write_body(&paths, "local-b", 10);
        add_group(
            &paths,
            "g-cloud",
            vec![member("uid-1", "cloud-a"), member("uid-2", "cloud-b")],
        );
        add_group(
            &paths,
            "g-local",
            vec![member("uid-1", "local-a"), member("uid-2", "local-b")],
        );

        let plan = plan_quarantine(&paths, WbVariant::Cn, 10).unwrap();

        assert_eq!(plan.candidates.len(), 1);
        assert_eq!(plan.candidates[0].group_id, "g-cloud");
        assert_eq!(plan.candidates[0].bytes, 150);
        assert_eq!(plan.candidates[0].members, 2);
        assert!(plan.candidates[0].all_cloud_backed);
        assert_eq!(plan.blocked.len(), 1);
        assert_eq!(plan.blocked[0].group_id, "g-local");
        assert_eq!(plan.blocked[0].local_only_files, 1);
        assert!(plan.blocked[0].reason.contains("无法从云端找回"));
        // 候选按体积降序，且总体积统计覆盖所有活跃成员正文。
        assert_eq!(plan.total_bytes, 170);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 已进回收站的行缺映射不算「只在本地」：这些组仍可进候选。
    #[test]
    fn trashed_row_without_mapping_does_not_block_group() {
        let root = temp_root("plan-trashed");
        let paths = make_root(&root);
        add_session(&root, "s-1", "uid-1", "组", false);
        add_mapping(&root, "s-1");
        add_session(&root, "s-2", "uid-2", "组", true); // 已删除且无正文
        write_body(&paths, "s-1", 20);
        add_group(
            &paths,
            "g-1",
            vec![member("uid-1", "s-1"), member("uid-2", "s-2")],
        );

        let plan = plan_quarantine(&paths, WbVariant::Cn, 10).unwrap();
        assert_eq!(plan.candidates.len(), 1, "{:?}", plan.blocked);
        assert!(plan.blocked.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 成功路径：正文搬进隔离目录、数据库已备份、manifest 可读、原位已空；
    /// 恢复后正文回到原位且体积一致。
    #[test]
    fn execute_then_restore_round_trips() {
        let root = temp_root("exec");
        let paths = make_root(&root);
        add_session(&root, "s-1", "uid-1", "组", false);
        add_session(&root, "s-2", "uid-2", "组", false);
        add_mapping(&root, "s-1");
        add_mapping(&root, "s-2");
        write_body(&paths, "s-1", 30);
        write_body(&paths, "s-2", 12);
        add_group(
            &paths,
            "g-1",
            vec![member("uid-1", "s-1"), member("uid-2", "s-2")],
        );

        let outcome = execute_quarantine(
            &paths,
            WbVariant::Cn,
            &["g-1".to_string()],
            |_| false,
            false,
        )
        .expect("全云覆盖的组应可隔离");
        assert_eq!(outcome.moved_files, 2);
        assert_eq!(outcome.bytes, 42);
        assert_eq!(outcome.groups, 1);
        // 数据库备份必须存在：这是整库回滚的唯一依据。
        assert!(PathBuf::from(&outcome.db_backup).is_file(), "缺数据库备份");
        // 原位正文已搬走，但数据库行必须保留（恢复后立刻可读）。
        assert!(super::super::session::find_project_jsonl(&paths, "s-1").is_none());
        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 2, "隔离不得改动数据库行，否则恢复后客户端仍是空会话");
        drop(conn);
        let dir = PathBuf::from(&outcome.dir);
        assert!(dir.join("manifest.json").is_file());

        let restored = restore_quarantine(&paths, &dir).expect("按 manifest 必须能整条恢复");
        assert_eq!(restored.restored_files, 2);
        assert_eq!(restored.bytes, 42);
        assert_eq!(restored.skipped_existing, 0);
        assert_eq!(restored.missing_files, 0);
        let body = super::super::session::find_project_jsonl(&paths, "s-1").expect("正文应已回位");
        assert_eq!(std::fs::metadata(body).unwrap().len(), 30);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 客户端运行中一律拒绝：运行中搬正文会让它读到半份内容。
    #[test]
    fn execute_refuses_while_client_running() {
        let root = temp_root("exec-running");
        let paths = make_root(&root);
        add_session(&root, "s-1", "uid-1", "组", false);
        add_mapping(&root, "s-1");
        write_body(&paths, "s-1", 10);
        add_group(&paths, "g-1", vec![member("uid-1", "s-1")]);

        let error =
            execute_quarantine(&paths, WbVariant::Cn, &["g-1".to_string()], |_| true, false)
                .expect_err("运行中必须拒绝");
        assert!(error.contains("退出客户端"), "{error}");
        // 拒绝时不得动文件。
        assert!(super::super::session::find_project_jsonl(&paths, "s-1").is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 组里任一会话缺云端映射：整批拒绝（不做"能搬几个搬几个"）。
    #[test]
    fn execute_rejects_whole_batch_when_one_member_unmapped() {
        let root = temp_root("exec-unmapped");
        let paths = make_root(&root);
        add_session(&root, "s-1", "uid-1", "组", false);
        add_session(&root, "s-2", "uid-2", "组", false);
        add_mapping(&root, "s-1");
        // s-2 故意不登记映射
        write_body(&paths, "s-1", 10);
        write_body(&paths, "s-2", 10);
        add_group(
            &paths,
            "g-1",
            vec![member("uid-1", "s-1"), member("uid-2", "s-2")],
        );

        let error = execute_quarantine(
            &paths,
            WbVariant::Cn,
            &["g-1".to_string()],
            |_| false,
            false,
        )
        .expect_err("有成员缺映射必须整批拒绝");
        assert!(error.contains("没有云端映射"), "{error}");
        // 整批拒绝：两个正文都还在原位，且没有留半个隔离目录。
        assert!(super::super::session::find_project_jsonl(&paths, "s-1").is_some());
        assert!(super::super::session::find_project_jsonl(&paths, "s-2").is_some());
        assert!(
            !paths.store_root.join("quarantine").exists(),
            "不得留下空隔离目录"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 点名到的组里全是回收站行（没有可搬正文）：明确拒绝，而不是"成功隔离 0 个"。
    #[test]
    fn execute_rejects_when_nothing_is_movable() {
        let root = temp_root("exec-empty");
        let paths = make_root(&root);
        add_session(&root, "s-1", "uid-1", "组", true); // 已删除
        add_mapping(&root, "s-1");
        write_body(&paths, "s-1", 10);
        add_group(&paths, "g-1", vec![member("uid-1", "s-1")]);

        let error = execute_quarantine(
            &paths,
            WbVariant::Cn,
            &["g-1".to_string()],
            |_| false,
            false,
        )
        .expect_err("没有可搬正文必须拒绝");
        assert!(error.contains("没有可隔离的正文"), "{error}");
        assert!(
            !paths.store_root.join("quarantine").exists(),
            "不得留下目录"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 隔离目录里少了一个文件（被误删/拷贝中断）：恢复必须**如实计数**，不能假装全恢复。
    #[test]
    fn restore_reports_missing_file_instead_of_pretending_success() {
        let root = temp_root("restore-missing");
        let paths = make_root(&root);
        add_session(&root, "s-1", "uid-1", "组", false);
        add_session(&root, "s-2", "uid-2", "组", false);
        add_mapping(&root, "s-1");
        add_mapping(&root, "s-2");
        write_body(&paths, "s-1", 30);
        write_body(&paths, "s-2", 12);
        add_group(
            &paths,
            "g-1",
            vec![member("uid-1", "s-1"), member("uid-2", "s-2")],
        );
        let outcome = execute_quarantine(
            &paths,
            WbVariant::Cn,
            &["g-1".to_string()],
            |_| false,
            false,
        )
        .expect("隔离应成功");
        let dir = PathBuf::from(&outcome.dir);
        // 模拟隔离区丢了一个文件。
        std::fs::remove_file(dir.join("s-2.jsonl")).unwrap();

        let restored = restore_quarantine(&paths, &dir).expect("部分恢复也要给出结果");
        assert_eq!(restored.restored_files, 1);
        assert_eq!(restored.bytes, 30);
        assert_eq!(restored.missing_files, 1, "缺失必须如实报出");
        assert!(super::super::session::find_project_jsonl(&paths, "s-1").is_some());
        assert!(super::super::session::find_project_jsonl(&paths, "s-2").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 原位已有同名文件（用户在客户端重建过同一会话）：不覆盖，只报跳过。
    #[test]
    fn restore_skips_existing_target_without_overwriting() {
        let root = temp_root("restore-existing");
        let paths = make_root(&root);
        add_session(&root, "s-1", "uid-1", "组", false);
        add_mapping(&root, "s-1");
        write_body(&paths, "s-1", 30);
        add_group(&paths, "g-1", vec![member("uid-1", "s-1")]);
        let outcome = execute_quarantine(
            &paths,
            WbVariant::Cn,
            &["g-1".to_string()],
            |_| false,
            false,
        )
        .expect("隔离应成功");
        let dir = PathBuf::from(&outcome.dir);
        // 原位重新出现一个同名文件，内容不同。
        let target = paths.projects_dir().join("ws-a").join("s-1.jsonl");
        std::fs::write(&target, b"new-content").unwrap();

        let restored = restore_quarantine(&paths, &dir).expect("应给出跳过计数");
        assert_eq!(restored.restored_files, 0);
        assert_eq!(
            restored.skipped_existing, 1,
            "已有同名文件必须跳过，不得覆盖"
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"new-content".to_vec(),
            "原位内容不得被隔离副本覆盖"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// manifest 损坏：拒绝恢复且一个文件都不动（避免按残缺清单搬回一半）。
    #[test]
    fn restore_rejects_corrupted_manifest_without_moving_anything() {
        let root = temp_root("restore-corrupt");
        let paths = make_root(&root);
        let dir = root.join("quarantine-broken");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(MANIFEST_NAME), b"{\"entries\": [").unwrap();
        std::fs::write(dir.join("s-1.jsonl"), b"abc").unwrap();

        let error = restore_quarantine(&paths, &dir).expect_err("残缺 manifest 必须拒绝");
        assert!(error.contains("manifest"), "{error}");
        assert!(dir.join("s-1.jsonl").is_file(), "拒绝时不得移动任何文件");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 开 `verify_hash` 时 manifest 必须记 sha256；恢复时内容被改过则拒绝放回原位。
    #[test]
    fn verify_hash_records_digest_and_blocks_corrupted_restore() {
        let root = temp_root("hash");
        let paths = make_root(&root);
        add_session(&root, "s-1", "uid-1", "组", false);
        add_mapping(&root, "s-1");
        write_body(&paths, "s-1", 10);
        add_group(&paths, "g-1", vec![member("uid-1", "s-1")]);

        let outcome =
            execute_quarantine(&paths, WbVariant::Cn, &["g-1".to_string()], |_| false, true)
                .expect("隔离应成功");
        let dir = PathBuf::from(&outcome.dir);
        let manifest: QuarantineManifest =
            serde_json::from_str(&std::fs::read_to_string(dir.join(MANIFEST_NAME)).unwrap())
                .unwrap();
        let digest = manifest.entries[0].sha256.clone().expect("应记录 sha256");
        assert_eq!(digest.len(), 64, "应为 64 位十六进制：{digest}");

        // 篡改隔离副本（同长度，避免只是被体积检查挡下）。
        let quarantined = dir.join(&manifest.entries[0].file);
        let len = std::fs::metadata(&quarantined).unwrap().len() as usize;
        std::fs::write(&quarantined, vec![b'z'; len]).unwrap();

        let restored = restore_quarantine(&paths, &dir).expect("应给出统计而不是崩溃");
        assert_eq!(restored.restored_files, 0, "哈希不符不得放回原位");
        assert_eq!(restored.corrupt_files, 1);
        assert!(
            super::super::session::find_project_jsonl(&paths, "s-1").is_none(),
            "损坏的正文不能回到数据根"
        );
        assert!(quarantined.is_file(), "隔离副本应留在原地等人工处理");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 不开开关时不记录哈希（省掉读一遍 GB 级正文的代价）。
    #[test]
    fn default_run_does_not_record_digest() {
        let root = temp_root("nohash");
        let paths = make_root(&root);
        add_session(&root, "s-1", "uid-1", "组", false);
        add_mapping(&root, "s-1");
        write_body(&paths, "s-1", 10);
        add_group(&paths, "g-1", vec![member("uid-1", "s-1")]);

        let outcome = execute_quarantine(
            &paths,
            WbVariant::Cn,
            &["g-1".to_string()],
            |_| false,
            false,
        )
        .expect("隔离应成功");
        let dir = PathBuf::from(&outcome.dir);
        let text = std::fs::read_to_string(dir.join(MANIFEST_NAME)).unwrap();
        assert!(!text.contains("sha256"), "默认不记录哈希：{text}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 搬运期间客户端被启动：结果必须如实标记（这是唯一会让客户端读到半份正文的路径）。
    #[test]
    fn execute_flags_client_started_during_run() {
        let root = temp_root("exec-race");
        let paths = make_root(&root);
        add_session(&root, "s-1", "uid-1", "组", false);
        add_mapping(&root, "s-1");
        write_body(&paths, "s-1", 10);
        add_group(&paths, "g-1", vec![member("uid-1", "s-1")]);

        // 第一次问（开始前）返回 false，之后（搬运后）返回 true。
        let calls = std::cell::Cell::new(0usize);
        let probe = |_| {
            calls.set(calls.get() + 1);
            calls.get() > 1
        };
        let outcome = execute_quarantine(&paths, WbVariant::Cn, &["g-1".to_string()], probe, false)
            .expect("隔离应完成");
        assert!(
            outcome.client_started_during_run,
            "必须标记客户端期间被启动"
        );
        assert!(
            outcome.advice.contains("restore-quarantine"),
            "{}",
            outcome.advice
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 恢复时必须校验档位：manifest 里的原路径不属于本档位数据根就整批拒绝，
    /// 否则正文会被放进另一个客户端的数据根，而那个客户端永远读不到它。
    #[test]
    fn restore_rejects_manifest_from_another_variant() {
        let root = temp_root("restore-wrong-variant");
        let paths = make_root(&root);
        let dir = root.join("quarantine-x");
        std::fs::create_dir_all(&dir).unwrap();
        // 指向另一个数据根的路径
        let manifest = QuarantineManifest {
            version: 1,
            created_at: 0,
            variant: "cn".to_string(),
            entries: vec![QuarantineEntry {
                session_id: "s-1".to_string(),
                group_id: "g-1".to_string(),
                from: root
                    .join("other-root")
                    .join("projects")
                    .join("ws-a")
                    .join("s-1.jsonl")
                    .display()
                    .to_string(),
                file: "s-1.jsonl".to_string(),
                bytes: 3,
                sha256: None,
            }],
        };
        write_manifest(&dir.join(MANIFEST_NAME), &manifest).unwrap();
        std::fs::write(dir.join("s-1.jsonl"), b"abc").unwrap();

        let error = restore_quarantine(&paths, &dir).expect_err("跨档必须拒绝");
        assert!(error.contains("不属于当前档位"), "{error}");
        assert!(dir.join("s-1.jsonl").is_file(), "拒绝时不得移动文件");

        let _ = std::fs::remove_dir_all(&root);
    }
}
