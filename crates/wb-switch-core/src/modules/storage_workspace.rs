//! 客户端 `workspace/sessions/` 的**只读**占用审计。
//!
//! 为什么需要：`projects/` 不是唯一的大户。客户端会为每个会话维护
//! `workspace/sessions/<会话id>/modify_backup_v2/commits/<n>/snapshots/`——
//! 「修改前自动备份」的逐提交文件快照。实测一次长会话就能攒到 **13 GB**，
//! 而统计脚本普遍只盯 `projects/`，于是「省了多少」永远对不上账。
//!
//! 本模块**只读**：不删、不搬、不改客户端数据。清理策略见后续 `plan_prune_workspace`。

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::session::SessionPaths;

/// 一个会话的工作目录占用。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSessionUsage {
    pub session_id: String,
    /// 整个会话工作目录的字节数。
    pub bytes: u64,
    pub files: u64,
    /// `modify_backup_v2/commits` 下的提交数；没有该结构时为 0。
    pub commits: u64,
    /// 该目录里最新的文件修改时间（毫秒）；读不到时为 0。
    pub newest_ms: u64,
    /// 距今小时数（便于直接判断「是不是当前会话」）。
    pub idle_hours: u64,
}

/// 整体审计结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceAudit {
    pub root: String,
    pub sessions: usize,
    pub total_bytes: u64,
    pub total_files: u64,
    /// 近 1 小时内有写入的会话占用（通常就是当前正在跑的那一个）。
    pub active_bytes: u64,
    pub active_sessions: usize,
    pub top: Vec<WorkspaceSessionUsage>,
    pub advice: String,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 递归累加字节与文件数；符号链接不跟随（避免把 `projects` 重复计入）。
fn dir_usage(dir: &Path) -> (u64, u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut newest = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            // 不跟随符号链接：客户端可能把大目录链进来，跟随会重复计数。
            if meta.file_type().is_symlink() {
                continue;
            }
            bytes = bytes.saturating_add(meta.len());
            files = files.saturating_add(1);
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            newest = newest.max(modified);
        }
    }
    (bytes, files, newest)
}

/// 统计 `modify_backup_v2/commits` 下的提交目录数。
fn commit_count(session_dir: &Path) -> u64 {
    let commits = session_dir.join("modify_backup_v2").join("commits");
    let Ok(entries) = std::fs::read_dir(commits) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .count() as u64
}

/// 只读审计：按会话汇总 `workspace/sessions/` 的占用。
pub fn audit_workspace(paths: &SessionPaths) -> WorkspaceAudit {
    let root: PathBuf = paths.data_root.join("workspace").join("sessions");
    let mut usages: Vec<WorkspaceSessionUsage> = Vec::new();
    let now = now_ms();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let (bytes, files, newest) = dir_usage(&path);
            if bytes == 0 && files == 0 {
                continue;
            }
            let idle_hours = newest
                .checked_sub(0)
                .map(|_| now.saturating_sub(newest) / 3_600_000)
                .unwrap_or(u64::MAX);
            usages.push(WorkspaceSessionUsage {
                session_id: name.to_string(),
                bytes,
                files,
                commits: commit_count(&path),
                newest_ms: newest,
                idle_hours,
            });
        }
    }
    usages.sort_by_key(|u| std::cmp::Reverse(u.bytes));
    let total_bytes: u64 = usages.iter().map(|u| u.bytes).sum();
    let total_files: u64 = usages.iter().map(|u| u.files).sum();
    // 「近 1 小时有写入」≈ 当前正在跑的会话。
    let active: Vec<&WorkspaceSessionUsage> = usages.iter().filter(|u| u.idle_hours <= 1).collect();
    let active_bytes: u64 = active.iter().map(|u| u.bytes).sum();
    let active_sessions = active.len();

    let advice = if usages.is_empty() {
        "没有找到 workspace/sessions 目录（该客户端版本可能不用这种布局）".to_string()
    } else {
        format!(
            "{} 个会话工作目录共 {:.2} GB / {} 个文件；其中近 1 小时内仍在写的 {} 个占 {:.2} GB。\
大于 1 GB 的会话通常是**长对话的逐提交文件快照**（客户端「修改前自动备份」），\
会话结束后可以清理；正在跑的会话不要动（客户端可能依赖它做撤销/对比）。",
            usages.len(),
            total_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
            total_files,
            active_sessions,
            active_bytes as f64 / 1024.0 / 1024.0 / 1024.0
        )
    };

    WorkspaceAudit {
        root: root.display().to_string(),
        sessions: usages.len(),
        total_bytes,
        total_files,
        active_bytes,
        active_sessions,
        top: usages.into_iter().take(10).collect(),
        advice,
    }
}

// ---------------------------------------------------------------------------
// 清理（可回滚）：把「旧提交」的快照目录移入工具回收站，而不是直接删。
// ---------------------------------------------------------------------------

/// 计划里的一条：某个会话要移除哪些旧提交。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacePruneItem {
    pub session_id: String,
    /// 要移除的提交目录名（升序）。
    pub commits: Vec<String>,
    /// 这些目录的字节数。
    pub bytes: u64,
}

/// 暂存目录名：与存储模块的 `trash/` 严格分开，避免被「过期回收站清理」误删。
const WORKSPACE_PRUNE_DIR: &str = "workspace-prune";

/// 清理计划（只读产物）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacePrunePlan {
    pub keep_last: usize,
    pub min_idle_hours: u64,
    pub items: Vec<WorkspacePruneItem>,
    pub total_bytes: u64,
    pub skipped_active: usize,
    pub advice: String,
}

/// 执行结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacePruneOutcome {
    pub trash_dir: String,
    pub sessions: usize,
    pub commits: usize,
    pub moved_bytes: u64,
    pub advice: String,
}

fn commits_root(session_dir: &Path) -> PathBuf {
    session_dir.join("modify_backup_v2").join("commits")
}

/// 提交目录按名升序（客户端用递增数字命名）。
fn sorted_commits(session_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut list: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(commits_root(session_dir)) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                list.push((name.to_string(), path));
            }
        }
    }
    // 数字前缀按数值排，其余按字典序，保证「留最近 N 个」判断稳定。
    list.sort_by(|a, b| {
        let parse = |s: &str| s.parse::<u64>().ok();
        match (parse(&a.0), parse(&b.0)) {
            (Some(x), Some(y)) => x.cmp(&y),
            _ => a.0.cmp(&b.0),
        }
    });
    list
}

/// 只读：算出每个会话可以清掉哪些旧提交。
///
/// - 每会话保留最近 `keep_last` 个提交；
/// - 跳过「闲置时间小于 `min_idle_hours`」的会话（通常是当前正在跑的，客户端可能仍依赖）；
/// - `include_active` 可强制包含（仅供用户明确要求时使用）。
pub fn plan_prune_workspace(
    paths: &SessionPaths,
    keep_last: usize,
    min_idle_hours: u64,
    include_active: bool,
) -> WorkspacePrunePlan {
    let root: PathBuf = paths.data_root.join("workspace").join("sessions");
    let now = now_ms();
    let mut items = Vec::new();
    let mut skipped_active = 0usize;
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let session_dir = entry.path();
            if !session_dir.is_dir() {
                continue;
            }
            let Some(session_id) = session_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let commits = sorted_commits(&session_dir);
            if commits.len() <= keep_last {
                continue;
            }
            if !include_active {
                let (_, _, newest) = dir_usage(&session_dir);
                let idle_hours = now.saturating_sub(newest) / 3_600_000;
                if idle_hours < min_idle_hours {
                    skipped_active += 1;
                    continue;
                }
            }
            let remove_count = commits.len() - keep_last;
            let mut bytes = 0u64;
            let mut names = Vec::new();
            for (name, path) in commits.iter().take(remove_count) {
                bytes = bytes.saturating_add(dir_usage(path).0);
                names.push(name.clone());
            }
            items.push(WorkspacePruneItem {
                session_id: session_id.to_string(),
                commits: names,
                bytes,
            });
        }
    }
    items.sort_by_key(|i| std::cmp::Reverse(i.bytes));
    let total_bytes: u64 = items.iter().map(|i| i.bytes).sum();
    let advice = if items.is_empty() {
        "没有可清理的旧提交快照（都在保留范围内，或只剩当前会话）".to_string()
    } else {
        format!(
            "{} 个会话可清理 {} 个旧提交，约 {:.2} GB；跳过 {} 个「仍在活动」的会话。清理是**移入暂存目录**（{}），不是物理删除；需要时把目录搬回原处即可。",
            items.len(),
            items.iter().map(|i| i.commits.len()).sum::<usize>(),
            total_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
            skipped_active,
            paths.store_root.join(WORKSPACE_PRUNE_DIR).display()
        )
    };
    WorkspacePrunePlan {
        keep_last,
        min_idle_hours,
        items,
        total_bytes,
        skipped_active,
        advice,
    }
}

/// 执行清理：把旧提交目录整体移入 `{store_root}/workspace-prune/<ts>/<会话>/<提交>/`，
/// 并写 `manifest.json` 记录来源，便于原样搬回。
///
/// **不能放进 `trash/`**：那个目录由存储模块的「过期回收站清理」接管，
/// 它按 `trash/<id>/meta.json` 判断条目，遇到不认识的布局会在下次启动时**直接删掉**
/// （本机实测：刚移入的 11 GB 在随后的启动维护里被静默清除，等于没留回滚余地）。
pub fn execute_prune_workspace(
    paths: &SessionPaths,
    plan: &WorkspacePrunePlan,
) -> Result<WorkspacePruneOutcome, String> {
    if plan.items.is_empty() {
        return Err("没有可清理的项".to_string());
    }
    let session_root = paths.data_root.join("workspace").join("sessions");
    let trash = paths.store_root.join(WORKSPACE_PRUNE_DIR).join(format!(
        "{}-{}",
        now_ms(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&trash).map_err(|e| format!("创建回收站目录失败：{e}"))?;

    #[derive(serde::Serialize)]
    struct Moved {
        from: String,
        to: String,
        bytes: u64,
    }
    let mut moved: Vec<Moved> = Vec::new();
    let mut sessions = 0usize;
    for item in &plan.items {
        let session_dir = session_root.join(&item.session_id);
        let mut any = false;
        for commit in &item.commits {
            let source = commits_root(&session_dir).join(commit);
            if !source.is_dir() {
                continue;
            }
            let bytes = dir_usage(&source).0;
            let target = trash.join(&item.session_id).join(commit);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
            }
            std::fs::rename(&source, &target).map_err(|e| format!("移动快照失败：{e}"))?;
            moved.push(Moved {
                from: source.display().to_string(),
                to: target.display().to_string(),
                bytes,
            });
            any = true;
        }
        if any {
            sessions += 1;
        }
    }
    let manifest = serde_json::json!({ "version": 1, "createdMs": now_ms(), "moved": moved });
    std::fs::write(
        trash.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap_or_default(),
    )
    .map_err(|e| format!("写清单失败：{e}"))?;

    let moved_bytes: u64 = moved.iter().map(|m| m.bytes).sum();
    Ok(WorkspacePruneOutcome {
        trash_dir: trash.display().to_string(),
        sessions,
        commits: moved.len(),
        moved_bytes,
        advice: format!(
            "已移入回收站 {} 个提交快照，约 {:.2} GB。清单在同目录的 manifest.json；需要恢复时把 `to` 里的目录搬回 `from` 即可。",
            moved.len(),
            moved_bytes as f64 / 1024.0 / 1024.0 / 1024.0
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox() -> (PathBuf, SessionPaths) {
        let base =
            std::env::temp_dir().join(format!("wb-ws-audit-{}", uuid::Uuid::new_v4().simple()));
        let data_root = base.join("data");
        let store_root = base.join("store");
        std::fs::create_dir_all(&store_root).unwrap();
        let paths = SessionPaths {
            store_root,
            data_root,
            auth_file: base.join("auth.info"),
            link_namespace: crate::modules::session::LinkNamespace::WorkBuddy,
        };
        (base, paths)
    }

    fn write(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    /// 按会话汇总字节与提交数；大的排前面。
    #[test]
    fn audit_sums_per_session_and_sorts() {
        let (base, paths) = sandbox();
        let root = paths.data_root.join("workspace").join("sessions");
        write(
            &root.join("s-big/modify_backup_v2/commits/18/snapshots/a.bin"),
            3000,
        );
        write(
            &root.join("s-big/modify_backup_v2/commits/19/snapshots/b.bin"),
            3000,
        );
        write(&root.join("s-small/snapfile/x.json"), 100);

        let audit = audit_workspace(&paths);
        assert_eq!(audit.sessions, 2);
        assert_eq!(audit.total_bytes, 6100);
        assert_eq!(audit.top[0].session_id, "s-big");
        assert_eq!(audit.top[0].commits, 2, "应数出两个提交目录");
        assert_eq!(audit.top[1].session_id, "s-small");
        assert_eq!(audit.top[1].commits, 0);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 刚写过的会话算「活跃」，提示里要能区分出来。
    #[test]
    fn recently_written_session_is_marked_active() {
        let (base, paths) = sandbox();
        let root = paths.data_root.join("workspace").join("sessions");
        write(&root.join("s-now/snapfile/now.json"), 50);
        let audit = audit_workspace(&paths);
        assert_eq!(audit.active_sessions, 1);
        assert_eq!(audit.active_bytes, 50);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 计划：每会话保留最近 N 个提交，其余进候选；活动会话默认跳过。
    #[test]
    fn plan_keeps_last_commits_and_skips_active() {
        let (base, paths) = sandbox();
        let root = paths.data_root.join("workspace").join("sessions");
        for n in ["17", "18", "19", "20"] {
            write(
                &root.join(format!("s-old/modify_backup_v2/commits/{n}/snap/x.bin")),
                100,
            );
        }
        write(
            &root.join("s-now/modify_backup_v2/commits/1/snap/x.bin"),
            100,
        );
        write(
            &root.join("s-now/modify_backup_v2/commits/2/snap/x.bin"),
            100,
        );

        // 阈值 0：所有会话都参与（沙箱里文件是刚写的，闲置时间必然是 0）。
        let plan = plan_prune_workspace(&paths, 1, 0, false);
        let old = plan.items.iter().find(|i| i.session_id == "s-old").unwrap();
        assert_eq!(old.commits, vec!["17", "18", "19"], "应留最新一个 20");
        assert_eq!(old.bytes, 300);

        // 阈值 1 小时：刚写过的一律当作「仍在活动」而跳过。
        let guarded = plan_prune_workspace(&paths, 1, 1, false);
        assert!(guarded.items.is_empty(), "活动会话默认不清理");
        assert_eq!(guarded.skipped_active, 2);

        // 显式 include_active 才连活动会话一起清。
        let forced = plan_prune_workspace(&paths, 1, 1, true);
        assert_eq!(forced.items.len(), 2);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 执行：目录确实被移入回收站、原处消失、清单可读。
    #[test]
    fn execute_moves_commits_to_trash_with_manifest() {
        let (base, paths) = sandbox();
        let root = paths.data_root.join("workspace").join("sessions");
        for n in ["1", "2", "3"] {
            write(
                &root.join(format!("s-x/modify_backup_v2/commits/{n}/snap/x.bin")),
                200,
            );
        }
        let plan = plan_prune_workspace(&paths, 1, 0, true);
        assert_eq!(plan.items.len(), 1);

        let outcome = execute_prune_workspace(&paths, &plan).unwrap();
        assert_eq!(outcome.commits, 2);
        assert_eq!(outcome.moved_bytes, 400);
        assert!(
            root.join("s-x/modify_backup_v2/commits/3").is_dir(),
            "保留的提交必须还在"
        );
        assert!(!root.join("s-x/modify_backup_v2/commits/1").exists());
        let manifest = std::path::PathBuf::from(&outcome.trash_dir).join("manifest.json");
        let text = std::fs::read_to_string(manifest).unwrap();
        assert!(
            text.contains("commits") && text.contains("s-x"),
            "清单要记录来源：{text}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 目录不存在时不能 panic，要给一句人话。
    #[test]
    fn missing_root_is_reported() {
        let (base, paths) = sandbox();
        let audit = audit_workspace(&paths);
        assert_eq!(audit.sessions, 0);
        assert!(audit.advice.contains("没有找到"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
