//! 配对基线快照的清理：只保留仍被关联组引用的文件。
//!
//! 为什么单独成模块：基线文件的唯一消费者是关联组的 `pairBases`，组删除/成员替换后
//! 旧文件会永久留在磁盘上（实测 2395 个里 1239 个无人引用 / 198.7 MB），而存储页
//! 看不到这部分体积。逻辑独立于同步判定，适合和主文件分开维护。

use std::collections::HashSet;

use super::{load_store, session_backup, SessionPaths, StoreState};

/// 孤立基线的清理结果。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselinePruneOutcome {
    /// 磁盘上的基线文件总数。
    pub total_files: usize,
    pub total_bytes: u64,
    /// 仍被关联组引用的文件数。
    pub referenced_files: usize,
    /// 未被任何组引用、可清理的文件数。
    pub orphan_files: usize,
    pub orphan_bytes: u64,
    /// 孤立文件路径（`apply=false` 时供 `--print-script` 审查）。
    pub orphan_paths: Vec<String>,
    /// 本次实际搬走的文件数（`apply=false` 时为 0）。
    pub moved_files: usize,
    /// 搬到哪里（可整批搬回）；未执行时为 None。
    pub pruned_dir: Option<String>,
    /// 提示语：说明为什么这些文件是安全的。
    pub advice: String,
}

/// 清理由关联组「不再引用」的配对基线文件。
///
/// 安全性依据：基线文件的唯一消费者是关联组的 `pairBases`。组被删除/成员被替换后，
/// 旧基线文件会永久留在磁盘上（本机实测 2395 个文件里 1240 个无人引用，约 199 MB）。
///
/// 两条防误删措施：
/// 1. **保守扫描**：除了组引用，还会在 `session-links/operations` 与 `previews` 的
///    原始文本里搜一遍每个候选 ref，命中就不动它（宁可留下，也不猜）。
/// 2. **搬走而不是删除**：`apply=true` 时移到 `baselines-pruned/<ts>/` 并写 manifest，
///    搬回即可完整还原。关联库不可读时直接拒绝（读不出引用关系就不能判断谁孤立）。
pub fn prune_orphan_baselines(
    paths: &SessionPaths,
    apply: bool,
) -> Result<BaselinePruneOutcome, String> {
    let store = match load_store(paths) {
        StoreState::Ready(store) => store,
        StoreState::Missing => return Err("没有关联组记录，无需清理".to_string()),
        StoreState::Unavailable(reason) => {
            return Err(format!(
                "关联记录暂不可用（{reason}），读不出引用关系，未清理"
            ))
        }
    };
    let mut referenced: HashSet<String> = HashSet::new();
    for group in &store.groups {
        for pair in &group.pair_bases {
            referenced.insert(pair.baseline_ref.clone());
        }
    }

    let dir = paths.baselines_dir();
    if !dir.is_dir() {
        return Err("基线目录不存在，无需清理".to_string());
    }
    let mut files: Vec<(String, std::path::PathBuf, u64)> = Vec::new();
    let mut total_bytes = 0u64;
    for entry in std::fs::read_dir(&dir).map_err(|error| format!("读取基线目录失败：{error}"))?
    {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        total_bytes = total_bytes.saturating_add(size);
        files.push((stem.to_string(), path.clone(), size));
    }

    // 保守扫描：操作日志/预览里提到过的 ref 一律保留。
    let mut mentioned = String::new();
    for sub in ["operations", "previews"] {
        let scan = paths.session_links_dir().join(sub);
        if !scan.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&scan) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Ok(text) = std::fs::read_to_string(entry.path()) {
                mentioned.push_str(&text);
            }
        }
    }

    let mut orphans: Vec<(String, std::path::PathBuf, u64)> = Vec::new();
    let mut orphan_bytes = 0u64;
    let mut referenced_files = 0usize;
    for (stem, path, size) in files {
        if referenced.contains(&stem) || (!mentioned.is_empty() && mentioned.contains(&stem)) {
            referenced_files += 1;
            continue;
        }
        orphan_bytes = orphan_bytes.saturating_add(size);
        orphans.push((stem, path, size));
    }

    let advice = if orphans.is_empty() {
        "没有孤立基线；全部文件都仍被关联组或操作日志引用。".to_string()
    } else if apply {
        "已把孤立基线搬到 baselines-pruned/；需要还原时把文件搬回 baselines/ 即可。".to_string()
    } else {
        format!(
            "{} 个文件（{:.1} MB）没有任何关联组或日志引用，可安全清理；加 --execute 才会真的搬走。",
            orphans.len(),
            orphan_bytes as f64 / 1024.0 / 1024.0
        )
    };

    let mut moved_files = 0usize;
    let mut pruned_dir: Option<String> = None;
    if apply && !orphans.is_empty() {
        let target = paths
            .session_links_dir()
            .join("baselines-pruned")
            .join(crate::modules::config::now_ms().to_string());
        std::fs::create_dir_all(&target).map_err(|error| format!("创建清理目录失败：{error}"))?;
        // 先写 manifest 再搬：与隔离区同一顺序，中途失败也能对账。
        let manifest = serde_json::json!({
            "version": 1,
            "createdAt": crate::modules::config::now_ms(),
            "files": orphans.iter().map(|(stem, _, size)| serde_json::json!({
                "ref": stem,
                "file": format!("{stem}.json"),
                "bytes": size,
            })).collect::<Vec<_>>(),
        });
        session_backup::durable_write_str(
            &target.join("manifest.json"),
            &serde_json::to_string_pretty(&manifest).unwrap_or_default(),
        )
        .map_err(|error| format!("manifest 写入失败：{error}"))?;
        for (stem, path, _size) in &orphans {
            let dest = target.join(format!("{stem}.json"));
            std::fs::rename(path, &dest).map_err(|error| format!("搬移 {stem} 失败：{error}"))?;
            moved_files += 1;
        }
        pruned_dir = Some(target.display().to_string());
    }

    Ok(BaselinePruneOutcome {
        total_files: referenced_files + orphans.len(),
        total_bytes,
        referenced_files,
        orphan_files: orphans.len(),
        orphan_bytes,
        orphan_paths: orphans
            .iter()
            .map(|(_, path, _)| path.display().to_string())
            .collect(),
        moved_files,
        pruned_dir,
        advice,
    })
}
