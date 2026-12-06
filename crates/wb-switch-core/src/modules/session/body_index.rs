//! 会话正文定位：`projects/<编码cwd>/<id>.jsonl` 的查找与索引缓存。
//!
//! 从 `session.rs` 抽出的原因只有体积：主体模块已过 4k 行，定位逻辑与复制/同步/
//! 迁移的业务无关，适合独立成块。行为与抽取前逐字一致（含目录 mtime 失效策略）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use super::SessionPaths;

/// 在 `{档位数据根}/projects/{workspace}/{cid}.jsonl` 定位会话正文。
struct ProjectJsonlIndex {
    modified: Option<SystemTime>,
    files: HashMap<String, PathBuf>,
}

static PROJECT_JSONL_INDEX: OnceLock<Mutex<HashMap<PathBuf, ProjectJsonlIndex>>> = OnceLock::new();

fn project_jsonl_for(paths: &SessionPaths, cid: &str) -> Option<PathBuf> {
    let projects = paths.projects_dir();
    if !projects.is_dir() {
        return None;
    }
    let direct = projects.join(format!("{cid}.jsonl"));
    if direct.is_file() {
        return Some(direct);
    }
    let modified = std::fs::metadata(&projects)
        .and_then(|meta| meta.modified())
        .ok();
    let cache = PROJECT_JSONL_INDEX.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(index) = guard.get(&projects) {
        if index.modified == modified {
            if let Some(found) = index.files.get(cid) {
                if found.is_file() {
                    return Some(found.clone());
                }
            }
            // 目录时间戳精度可能不足以反映刚创建/删除的文件：miss 或文件已删时重建一次。
        }
    }
    let mut files = HashMap::new();
    if let Ok(entries) = std::fs::read_dir(&projects) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            if let Ok(children) = std::fs::read_dir(&dir) {
                for child in children.flatten() {
                    let path = child.path();
                    if path.extension().is_some_and(|ext| ext == "jsonl") {
                        if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
                            files.insert(stem.to_string(), path);
                        }
                    }
                }
            }
        }
    }
    let result = files.get(cid).cloned();
    guard.insert(projects, ProjectJsonlIndex { modified, files });
    // 避免长期运行/多工作区测试把索引无限累积；容量很小，清空后按需重建即可。
    if guard.len() > 32 {
        guard.clear();
    }
    result
}

/// 按会话 id 找正文文件（只读；用于诊断命令按体积决定是否深入比对）。
///
/// 对外暴露的原因：CLI 需要在不读整份正文的前提下判断「这一份多大」，
/// 否则大组诊断要花几十秒到几分钟。
pub fn find_project_jsonl(paths: &SessionPaths, cid: &str) -> Option<PathBuf> {
    project_jsonl_for(paths, cid)
}
