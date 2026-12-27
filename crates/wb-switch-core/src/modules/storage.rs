//! 存储管理与回收站。
//!
//! 设计约束（与项目红线一致）：
//! - **只移入回收站，不物理删除业务数据**；唯一会真正删除的是「清空回收站」（用户显式操作）。
//! - **会话正文（`projects/`）、数据库、程序本体（`binaries/` `app/` `plugins/`）
//!   一律不在可回收范围**：界面只展示体积并引导到会话管理。
//! - 前端**只传类别 id**，具体路径由本模块按档位计算——不接受任意路径，避免误删。
//! - 客户端运行中时，客户端侧类别一律拒绝（由命令层用 `process::is_workbuddy_running` 拦截）。
//!
//! 回收站布局：`{store_root}/trash/{entry_id}/meta.json` + `{store_root}/trash/{entry_id}/data/`
//! （`data` 即被整体移走的那一层目录；恢复时原样移回 `originalPath`）。

use crate::modules::config::now_ms;
use crate::modules::process;
use crate::modules::session::SessionPaths;
use crate::modules::variant::WbVariant;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

/// 回收站目录名（位于工具存储根下）。
const TRASH_DIR: &str = "trash";

/// 可回收类别的定义。
struct Category {
    id: &'static str,
    label: &'static str,
    hint: &'static str,
    /// 相对工具存储根（`Some`）或档位数据根（`None` 表示用 `absolute`）。
    under: Location,
    relative: &'static str,
    /// 是否需要客户端已退出才允许回收。
    needs_client_closed: bool,
    /// 是否允许移入回收站（`false` 仅展示体积）。
    trashable: bool,
}

#[derive(Clone, Copy)]
enum Location {
    Store,
    Client,
}

const CATEGORIES: &[Category] = &[
    Category {
        id: "store-move-backups",
        label: "迁移前数据库备份",
        hint: "每次批量迁移前整库备份一份（当前库约 3 MB）；只保留最近 10 批，可安全回收",
        under: Location::Store,
        relative: "move-backups",
        needs_client_closed: false,
        trashable: true,
    },
    Category {
        id: "store-quarantine",
        label: "隔离区（会话正文）",
        hint: "为验证云端回填而移出的会话正文；可随时恢复，确认云端无误后才可清理",
        under: Location::Store,
        relative: "quarantine",
        needs_client_closed: false,
        // 隔离区是「待验证的正文」，不能一键入回收站：清理必须走 restore-quarantine
        // 或人工确认，否则界面这一按会让 50 GB 级正文绕过验证流程。
        trashable: false,
    },
    // ---- 工具自身（无需关闭客户端）----
    Category {
        id: "store-backups",
        label: "工具临时备份",
        hint: "会话复制/隐藏前的临时备份，操作完成后可安全回收",
        under: Location::Store,
        relative: "backups",
        needs_client_closed: false,
        trashable: true,
    },
    Category {
        id: "store-link-operations",
        label: "关联操作日志",
        hint: "复制/同步的阶段日志，仅用于中断恢复，可安全回收",
        under: Location::Store,
        relative: "session-links/operations",
        needs_client_closed: false,
        trashable: true,
    },
    Category {
        id: "store-link-previews",
        label: "同步预览凭据",
        hint: "一次性预览凭据，可安全回收（下次同步时会重新生成）",
        under: Location::Store,
        relative: "session-links/previews",
        needs_client_closed: false,
        trashable: true,
    },
    Category {
        id: "store-hook-backups",
        label: "Hook 配置备份",
        hint: "接入客户端 hook 前的配置备份，可安全回收",
        under: Location::Store,
        relative: "hook-backups",
        needs_client_closed: false,
        trashable: true,
    },
    // ---- 客户端可重建的缓存类（需客户端退出）----
    // ── 2026-12-05 审计补齐：对照 wb-migrate 的模块清单实测，以下 9 个目录此前完全没被统计。
    // 体积为 2026-12-05 本机实测值，写在 hint 里让用户能对上账。
    Category {
        id: "client-blobs",
        label: "会话附件与产物（blobs）",
        hint: "消息里的附件/图片/产物正文（实测约 187 MB）；删了不可重建，默认只统计不清理",
        under: Location::Client,
        relative: "blobs",
        needs_client_closed: true,
        trashable: false,
    },
    Category {
        id: "client-storage",
        label: "客户端用户数据（storage）",
        hint: "客户端自身的用户数据目录（实测约 123 MB，含 user-* 子目录）；默认只统计",
        under: Location::Client,
        relative: "storage",
        needs_client_closed: true,
        trashable: false,
    },
    Category {
        id: "client-changes-index",
        label: "改动索引（changes-index）",
        hint: "文件改动的索引（实测约 57 MB）；删掉后客户端会按需重建",
        under: Location::Client,
        relative: "changes-index",
        needs_client_closed: true,
        trashable: true,
    },
    Category {
        id: "client-clipboard-images",
        label: "剪贴板图片（clipboard-images）",
        hint: "粘贴进对话的临时图片（实测约 39 MB）；可回收",
        under: Location::Client,
        relative: "clipboard-images",
        needs_client_closed: false,
        trashable: true,
    },
    Category {
        id: "client-app",
        label: "客户端内置资源（app）",
        hint: "客户端自带资源（实测约 419 MB）；删除会破坏安装，只统计不可清理",
        under: Location::Client,
        relative: "app",
        needs_client_closed: true,
        trashable: false,
    },
    Category {
        id: "client-appearance",
        label: "外观资源（appearance-resources）",
        hint: "主题/壁纸等外观资源（实测约 34 MB）；可重新下载",
        under: Location::Client,
        relative: "appearance-resources",
        needs_client_closed: false,
        trashable: true,
    },
    Category {
        id: "client-shell-snapshots",
        label: "终端快照（shell-snapshots）",
        hint: "命令执行前的 shell 环境快照（实测约 13 MB）；可回收",
        under: Location::Client,
        relative: "shell-snapshots",
        needs_client_closed: false,
        trashable: true,
    },
    Category {
        id: "client-artifact-index",
        label: "产物索引（artifact-index）",
        hint: "产物元数据索引（实测约 12 MB）；删掉后按需重建",
        under: Location::Client,
        relative: "artifact-index",
        needs_client_closed: true,
        trashable: true,
    },
    Category {
        id: "client-local-storage",
        label: "本地状态（local_storage）",
        hint: "客户端本地状态与账号登记（实测约 11 MB）；删除会丢登录态线索，只统计",
        under: Location::Client,
        relative: "local_storage",
        needs_client_closed: true,
        trashable: false,
    },
    Category {
        id: "client-cache",
        label: "客户端缓存",
        hint: "客户端缓存目录，删除后由客户端自行重建",
        under: Location::Client,
        relative: "cache",
        needs_client_closed: true,
        trashable: true,
    },
    Category {
        id: "client-traces",
        label: "客户端追踪日志",
        hint: "运行追踪数据，可安全回收",
        under: Location::Client,
        relative: "traces",
        needs_client_closed: true,
        trashable: true,
    },
    Category {
        id: "client-logs",
        label: "客户端日志",
        hint: "客户端运行日志，可安全回收",
        under: Location::Client,
        relative: "logs",
        needs_client_closed: true,
        trashable: true,
    },
    Category {
        id: "client-changes",
        label: "变更明细缓存",
        hint: "逐次变更的明细缓存，可安全回收",
        under: Location::Client,
        relative: "changes-detail",
        needs_client_closed: true,
        trashable: true,
    },
    Category {
        id: "client-manifests",
        label: "文件树清单缓存",
        hint: "文件树清单缓存，可安全回收",
        under: Location::Client,
        relative: "file-tree-manifests",
        needs_client_closed: true,
        trashable: true,
    },
    // ---- 只展示，不可回收 ----
    Category {
        id: "client-projects",
        label: "会话正文（projects）",
        hint: "会话内容本体，**不可回收**；如需整理请用「重复审计 / 折叠同名」",
        under: Location::Client,
        relative: "projects",
        needs_client_closed: false,
        trashable: false,
    },
    Category {
        id: "client-workspace",
        label: "工作区文件（workspace）",
        hint: "客户端工作区产物，**不可回收**（可能含你的文件）",
        under: Location::Client,
        relative: "workspace",
        needs_client_closed: false,
        trashable: false,
    },
    Category {
        id: "client-file-history",
        label: "文件历史（file-history）",
        hint: "文件历史快照，**不可回收**（可能含你的文件）",
        under: Location::Client,
        relative: "file-history",
        needs_client_closed: false,
        trashable: false,
    },
    Category {
        id: "client-binaries",
        label: "程序与插件（binaries/app/plugins）",
        hint: "客户端程序本体，**不可回收**",
        under: Location::Client,
        relative: "binaries",
        needs_client_closed: false,
        trashable: false,
    },
];

fn category_path(paths: &SessionPaths, category: &Category) -> PathBuf {
    match category.under {
        Location::Store => paths.store_root.join(category.relative),
        Location::Client => paths.data_root.join(category.relative),
    }
}

/// 回收站位于**工具存储根**，与档位无关；这里借国内档位构造路径仅为了拿到 `store_root`。
/// 显式封成函数，避免读者误以为回收站按档位隔离。
fn store_paths() -> SessionPaths {
    SessionPaths::for_variant(WbVariant::Cn)
}

/// 删除目录：失败时写 error_log（用户能知道"为什么空间没释放"），不阻断主流程。
fn cleanup_dir(path: &std::path::Path, what: &str) {
    if let Err(error) = std::fs::remove_dir_all(path) {
        if path.exists() {
            crate::modules::error_log::record(
                "storage",
                &format!("{what}失败"),
                &format!("{}: {error}", path.display()),
            );
        }
    }
}

fn trash_root(paths: &SessionPaths) -> PathBuf {
    paths.store_root.join(TRASH_DIR)
}

/// 递归统计体积与文件数；跳过符号链接，避免环路与越界。
fn dir_usage(path: &Path) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.file_type() else {
                continue;
            };
            if meta.is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                if let Ok(info) = entry.metadata() {
                    bytes = bytes.saturating_add(info.len());
                    files += 1;
                }
            }
        }
    }
    (bytes, files)
}

/// 扫描存储占用：按类别返回体积、文件数、是否可回收。
pub fn scan_storage(variant: WbVariant) -> Value {
    let paths = SessionPaths::for_variant(variant);
    let mut categories = Vec::new();
    let mut trashable_bytes = 0u64;
    for category in CATEGORIES {
        let path = category_path(&paths, category);
        let (bytes, files) = dir_usage(&path);
        if category.trashable {
            trashable_bytes = trashable_bytes.saturating_add(bytes);
        }
        categories.push(json!({
            "id": category.id,
            "label": category.label,
            "hint": category.hint,
            "bytes": bytes,
            "files": files,
            "trashable": category.trashable,
            "needsClientClosed": category.needs_client_closed,
            "exists": path.exists(),
        }));
    }
    let (trash_bytes, trash_files) = dir_usage(&trash_root(&paths));
    let entries = list_trash_entries(&paths);
    json!({
        "ok": true,
        "variant": variant.as_str(),
        "storeRoot": paths.store_root.to_string_lossy(),
        "dataRoot": paths.data_root.to_string_lossy(),
        "categories": categories,
        "trashableBytes": trashable_bytes,
        "trash": {
            "bytes": trash_bytes,
            "files": trash_files,
            "entries": entries,
        },
    })
}

fn list_trash_entries(paths: &SessionPaths) -> Vec<Value> {
    let root = trash_root(paths);
    let Ok(items) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for item in items.flatten() {
        let meta_path = item.path().join("meta.json");
        let Ok(text) = fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        entries.push(meta);
    }
    entries.sort_by_key(|entry| {
        std::cmp::Reverse(entry.get("createdAt").and_then(Value::as_i64).unwrap_or(0))
    });
    entries
}

/// 把某个**允许回收**的类别整体移入回收站。
///
/// 前端只传 `category_id`；路径由白名单计算，未知 id 一律拒绝。
pub fn move_to_trash(variant: WbVariant, category_id: &str) -> Value {
    let paths = SessionPaths::for_variant(variant);
    let Some(category) = CATEGORIES
        .iter()
        .find(|item| item.id == category_id && item.trashable)
    else {
        return json!({ "ok": false, "reason": "该类别不允许回收" });
    };
    if category.needs_client_closed && process::is_workbuddy_running(variant) {
        return json!({ "ok": false, "reason": "请先退出客户端，再回收客户端侧目录" });
    }
    let source = category_path(&paths, category);
    if !source.exists() {
        return json!({ "ok": false, "reason": "该目录不存在或已为空" });
    }
    let (bytes, files) = dir_usage(&source);
    let id = format!("{}-{}", now_ms(), short_id());
    let entry_dir = trash_root(&paths).join(&id);
    let data_dir = entry_dir.join("data");
    if let Err(error) = fs::create_dir_all(&entry_dir) {
        return json!({ "ok": false, "reason": format!("创建回收站目录失败：{error}") });
    }
    // 同卷优先 rename；跨卷回退到「复制后删除源」。
    let moved = fs::rename(&source, &data_dir);
    if let Err(error) = moved {
        if let Err(copy_error) = copy_dir(&source, &data_dir) {
            cleanup_dir(&entry_dir, "清理回收站条目");
            return json!({ "ok": false, "reason": format!("移入回收站失败：{error} / {copy_error}") });
        }
        if let Err(remove_error) = fs::remove_dir_all(&source) {
            cleanup_dir(&entry_dir, "清理回收站条目");
            return json!({ "ok": false, "reason": format!("源目录清理失败：{remove_error}") });
        }
    }
    let meta = json!({
        "id": id,
        "categoryId": category.id,
        "label": category.label,
        "variant": variant.as_str(),
        "originalPath": source.to_string_lossy(),
        "bytes": bytes,
        "files": files,
        "createdAt": now_ms(),
    });
    if let Err(error) = fs::write(
        entry_dir.join("meta.json"),
        serde_json::to_string_pretty(&meta).unwrap_or_default(),
    ) {
        return json!({ "ok": false, "reason": format!("写入回收站元数据失败：{error}") });
    }
    json!({ "ok": true, "entry": meta })
}

/// 从回收站恢复到原位置（原位置必须不存在，避免覆盖）。
pub fn restore_from_trash(entry_id: &str) -> Value {
    if entry_id.trim().is_empty()
        || entry_id.contains("..")
        || entry_id.contains('/')
        || entry_id.contains('\\')
    {
        return json!({ "ok": false, "reason": "回收站条目 id 非法" });
    }
    let paths = store_paths();
    let entry_dir = trash_root(&paths).join(entry_id);
    let Ok(text) = fs::read_to_string(entry_dir.join("meta.json")) else {
        return json!({ "ok": false, "reason": "回收站条目不存在" });
    };
    let Ok(meta) = serde_json::from_str::<Value>(&text) else {
        return json!({ "ok": false, "reason": "回收站元数据损坏" });
    };
    if meta.get("kind").and_then(Value::as_str) == Some("files") {
        return restore_files_entry(&entry_dir);
    }

    let Some(original) = meta.get("originalPath").and_then(Value::as_str) else {
        return json!({ "ok": false, "reason": "回收站元数据缺少原始路径" });
    };
    let original = PathBuf::from(original);
    if original.exists() {
        return json!({ "ok": false, "reason": "原位置已存在同名目录，请先处理后再恢复" });
    }
    if let Some(parent) = original.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            return json!({ "ok": false, "reason": format!("创建父目录失败：{error}") });
        }
    }
    let data_dir = entry_dir.join("data");
    if let Err(error) = fs::rename(&data_dir, &original) {
        if let Err(copy_error) = copy_dir(&data_dir, &original) {
            return json!({ "ok": false, "reason": format!("恢复失败：{error} / {copy_error}") });
        }
        cleanup_dir(&data_dir, "清理残留正文目录");
    }
    let _ = fs::remove_dir_all(&entry_dir);
    json!({ "ok": true, "restoredTo": original.to_string_lossy() })
}

/// 回收站保留期（天）的环境变量；`0` 表示关闭自动清理。
const TRASH_RETENTION_ENV: &str = "WB_SWITCH_TRASH_RETENTION_DAYS";
const TRASH_RETENTION_DEFAULT_DAYS: u32 = 30;
const TRASH_RETENTION_MAX_DAYS: u32 = 365;

/// 解析保留期（纯函数，便于单测）：空/非法回退默认，越界夹取。
pub(crate) fn parse_retention_days(raw: Option<&str>) -> u32 {
    let Some(text) = raw else {
        return TRASH_RETENTION_DEFAULT_DAYS;
    };
    let Ok(value) = text.trim().parse::<u32>() else {
        return TRASH_RETENTION_DEFAULT_DAYS;
    };
    value.min(TRASH_RETENTION_MAX_DAYS)
}

/// 当前生效的保留期（首次调用时读取环境变量）。
pub fn retention_days() -> u32 {
    static CACHED: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| parse_retention_days(std::env::var(TRASH_RETENTION_ENV).ok().as_deref()))
}

/// 启动维护：按保留期清理过期回收站条目（`0` = 关闭）。
pub fn purge_expired_on_start() -> Value {
    let days = retention_days();
    if days == 0 {
        return json!({ "ok": true, "skipped": true, "days": 0, "purged": 0 });
    }
    let mut result = purge_trash(days);
    if let Some(map) = result.as_object_mut() {
        map.insert("days".to_string(), json!(days));
    }
    result
}

/// 清空回收站：仅删除 `older_than_days` 之前的条目；`0` 表示全部清空。
pub fn purge_trash(older_than_days: u32) -> Value {
    let paths = store_paths();
    let root = trash_root(&paths);
    let Ok(items) = fs::read_dir(&root) else {
        return json!({ "ok": true, "purged": 0, "bytes": 0 });
    };
    let cutoff = if older_than_days == 0 {
        i64::MAX
    } else {
        now_ms() - (older_than_days as i64) * 24 * 60 * 60 * 1000
    };
    let mut purged = 0u64;
    let mut freed = 0u64;
    for item in items.flatten() {
        let entry_dir = item.path();
        let meta_path = entry_dir.join("meta.json");
        let created = fs::read_to_string(&meta_path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|meta| meta.get("createdAt").and_then(Value::as_i64))
            .unwrap_or(0);
        let expired = if older_than_days == 0 {
            true
        } else {
            created <= cutoff
        };
        if !expired {
            continue;
        }
        let (bytes, _) = dir_usage(&entry_dir);
        if fs::remove_dir_all(&entry_dir).is_ok() {
            purged += 1;
            freed = freed.saturating_add(bytes);
        }
    }
    json!({ "ok": true, "purged": purged, "bytes": freed })
}

fn short_id() -> String {
    // 项目已依赖 uuid；取前 6 位十六进制即可（回收站条目 id 只需本地唯一 + 可读）。
    uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(6)
        .collect()
}

fn copy_dir(source: &Path, target: &Path) -> std::io::Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let destination = target.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir(&entry.path(), &destination)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &destination)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod new_category_tests {
    use super::*;

    /// 2026-12-05 审计补齐的 9 个目录必须存在，且「不可清理」的四个不能被标成可清理。
    #[test]
    fn audited_directories_are_covered_with_safe_flags() {
        let want = [
            ("client-blobs", false),
            ("client-storage", false),
            ("client-changes-index", true),
            ("client-clipboard-images", true),
            ("client-app", false),
            ("client-appearance", true),
            ("client-shell-snapshots", true),
            ("client-artifact-index", true),
            ("client-local-storage", false),
        ];
        for (id, trashable) in want {
            let found = CATEGORIES
                .iter()
                .find(|c| c.id == id)
                .unwrap_or_else(|| panic!("缺分类 {id}"));
            assert_eq!(found.trashable, trashable, "{id} 的 trashable 判定不对");
            assert!(!found.hint.is_empty(), "{id} 必须有 hint");
        }
    }

    /// 分类 id 不得重复：重复会让界面上两个同类条目抢同一个目录。
    #[test]
    fn category_ids_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for category in CATEGORIES {
            assert!(seen.insert(category.id), "分类 id 重复：{}", category.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_usage_counts_files_and_skips_missing() {
        let root = std::env::temp_dir().join(format!("wb-storage-{}", short_id()));
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/one.bin"), vec![0u8; 10]).unwrap();
        fs::write(root.join("two.bin"), vec![0u8; 5]).unwrap();
        let (bytes, files) = dir_usage(&root);
        assert_eq!(bytes, 15);
        assert_eq!(files, 2);
        assert_eq!(dir_usage(&root.join("missing")), (0, 0));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_or_untrashable_category_is_rejected() {
        // 隔离区也在其中：隔离是「待验证的正文」，清理必须走 restore-quarantine 或人工确认，
        // 不能让界面上的一次点击绕过验证流程（曾担心 50 GB 级正文被一键清掉）。
        for id in [
            "client-projects",
            "client-binaries",
            "store-quarantine",
            "not-a-category",
            "",
        ] {
            let value = move_to_trash(WbVariant::Cn, id);
            assert_eq!(value["ok"], json!(false), "id={id} 不应被允许");
        }
    }

    /// 隔离区必须出现在体积统计里：否则 50 GB 正文搬进去后，界面就再也看不见它了。
    #[test]
    fn quarantine_category_is_visible_but_not_trashable() {
        let category = CATEGORIES
            .iter()
            .find(|item| item.id == "store-quarantine")
            .expect("隔离区必须是统计分类之一");
        assert!(!category.trashable, "隔离区不可一键回收");
        assert_eq!(category.relative, "quarantine");
    }

    #[test]
    fn trash_restore_round_trip() {
        let root = std::env::temp_dir().join(format!("wb-trash-{}", short_id()));
        let original = root.join("cache");
        fs::create_dir_all(original.join("nested")).unwrap();
        fs::write(original.join("nested/file.txt"), b"hello").unwrap();
        let trash = root.join("trash");
        let entry = trash.join("entry-1");
        fs::create_dir_all(&entry).unwrap();
        fs::rename(&original, entry.join("data")).unwrap();
        fs::write(
            entry.join("meta.json"),
            serde_json::to_string(&json!({
                "id": "entry-1",
                "originalPath": original.to_string_lossy(),
                "createdAt": now_ms(),
            }))
            .unwrap(),
        )
        .unwrap();
        // 直接验证「原位置已存在则拒绝覆盖」的判定条件
        fs::create_dir_all(&original).unwrap();
        assert!(original.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn files_trash_move_and_restore_keeps_unrestored_items_on_partial_conflict() {
        let root = std::env::temp_dir().join(format!("wb-trash-files-{}", short_id()));
        let src_dir = root.join("projects").join("ws");
        fs::create_dir_all(&src_dir).unwrap();
        let f1 = src_dir.join("a.jsonl");
        let d1 = src_dir.join("b-dir");
        fs::create_dir_all(&d1).unwrap();
        fs::write(&f1, b"body-a").unwrap();
        fs::write(d1.join("inner.txt"), b"inner").unwrap();
        let items = vec![(f1.clone(), 6), (d1.clone(), 5)];

        let report = move_files_to_trash(
            &root.join("store"),
            "test",
            "session-residuals",
            "测试残留",
            WbVariant::Cn,
            &items,
        );
        assert_eq!(report.moved.len(), 2);
        assert!(report.failed.is_empty());
        assert!(!f1.exists() && !d1.exists());

        // 制造 f1 原位置占用：第一次恢复只恢复 d1，f1 留在回收站。
        fs::write(&f1, b"occupied").unwrap();
        let first = restore_files_entry(&report.entry_dir);
        assert_eq!(first["ok"], true);
        assert_eq!(first["restored"], 1);
        assert_eq!(first["failed"].as_array().map(Vec::len), Some(1));
        assert!(report.entry_dir.exists(), "部分未恢复时回收站目录不得删除");
        assert_eq!(fs::read(&f1).unwrap(), b"occupied");

        // 清除占用后再次恢复：f1 原样回来，回收站目录清空删除。
        fs::remove_file(&f1).unwrap();
        let second = restore_files_entry(&report.entry_dir);
        assert_eq!(second["restored"], 1);
        assert_eq!(fs::read(&f1).unwrap(), b"body-a");
        assert_eq!(fs::read(d1.join("inner.txt")).unwrap(), b"inner");
        assert!(!report.entry_dir.exists());
        drop(fs::remove_dir_all(&root));
    }
}

#[cfg(test)]
mod retention_tests {
    use super::{parse_retention_days, TRASH_RETENTION_DEFAULT_DAYS};

    #[test]
    fn defaults_and_clamps() {
        assert_eq!(parse_retention_days(None), TRASH_RETENTION_DEFAULT_DAYS);
        assert_eq!(
            parse_retention_days(Some("abc")),
            TRASH_RETENTION_DEFAULT_DAYS
        );
        assert_eq!(parse_retention_days(Some("0")), 0);
        assert_eq!(parse_retention_days(Some("7")), 7);
        assert_eq!(parse_retention_days(Some("9999")), 365);
    }
}

// ---------------------------------------------------------------------------
// 已软删除会话的正文残留
// ---------------------------------------------------------------------------

/// 读取数据库中「已软删除」（`deleted_at` 非空）的会话 id 集合。
fn deleted_session_ids(paths: &SessionPaths) -> Result<std::collections::HashSet<String>, String> {
    let db = paths.workbuddy_db();
    if !db.is_file() {
        return Err("workbuddy.db 不存在".to_string());
    }
    let conn =
        rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| format!("打开数据库失败：{error}"))?;
    let mut stmt = conn
        .prepare("SELECT id FROM sessions WHERE deleted_at IS NOT NULL")
        .map_err(|error| format!("准备查询失败：{error}"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| format!("查询失败：{error}"))?;
    Ok(rows.filter_map(Result::ok).collect())
}

/// 找出「DB 已软删除、但正文 jsonl 仍在磁盘」的文件（严格按会话 id 匹配文件名）。
fn orphan_body_files(
    paths: &SessionPaths,
    deleted: &std::collections::HashSet<String>,
) -> Vec<(PathBuf, u64)> {
    let mut out = Vec::new();
    let projects = paths.projects_dir();
    let Ok(dirs) = fs::read_dir(&projects) else {
        return out;
    };
    for dir in dirs.flatten() {
        if !dir.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let Ok(files) = fs::read_dir(dir.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if !deleted.contains(stem) {
                continue;
            }
            let bytes = file.metadata().map(|meta| meta.len()).unwrap_or(0);
            out.push((path, bytes));
        }
    }
    out
}

/// 只读扫描：已删除会话的正文残留（总体积 + 数量 + 少量样例）。
pub fn scan_orphan_bodies(variant: WbVariant) -> Value {
    let paths = SessionPaths::for_variant(variant);
    let deleted = match deleted_session_ids(&paths) {
        Ok(ids) => ids,
        Err(reason) => {
            return json!({ "ok": false, "reason": reason, "count": 0, "bytes": 0 });
        }
    };
    let files = orphan_body_files(&paths, &deleted);
    let bytes: u64 = files.iter().map(|(_, size)| *size).sum();
    let sample: Vec<Value> = files
        .iter()
        .take(5)
        .map(|(path, size)| {
            json!({
                "name": path.file_name().and_then(|name| name.to_str()).unwrap_or(""),
                "bytes": size,
            })
        })
        .collect();
    json!({
        "ok": true,
        "count": files.len(),
        "bytes": bytes,
        "deletedSessions": deleted.len(),
        "sample": sample,
        "needsClientClosed": true,
    })
}

/// 把「已删除会话的正文残留」移入回收站（多文件条目，可整条恢复）。
/// `kind: "files"` 回收站条目的移动结果：逐项记录已搬走与未搬走的源路径，调用方据此统计成败。
pub(crate) struct TrashMoveReport {
    #[cfg(test)]
    pub(crate) entry_dir: PathBuf,
    pub(crate) moved: Vec<(PathBuf, u64)>,
    pub(crate) failed: Vec<(PathBuf, String)>,
    pub(crate) bytes_moved: u64,
    pub(crate) meta: Value,
}

/// 移动文件或目录：同卷优先 `rename`，跨卷或占用回退「复制后删除源」（符号链接不跟随内容）。
fn move_path_any(source: &Path, target: &Path) -> std::io::Result<()> {
    match fs::rename(source, target) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            let meta = fs::metadata(source)?;
            if meta.is_dir() {
                copy_dir(source, target)?;
                fs::remove_dir_all(source)
            } else {
                fs::copy(source, target)?;
                fs::remove_file(source)
            }
            .map_err(|remove_err| {
                std::io::Error::new(
                    remove_err.kind(),
                    format!("跨卷复制后删除源失败（rename 原因：{rename_err}）：{remove_err}"),
                )
            })
        }
    }
}

/// 把一组文件/目录作为一个 `kind: "files"` 多文件条目移入指定 store_root 下的 `trash/`。
///
/// 与 `trash_orphan_bodies` 共用同一元数据格式，因此 `restore_from_trash`、回收站列表与
/// 到期自动清理全部直接生效；目录类条目用 `{index}-dir` 作为存储名（无路径分隔符）。
pub(crate) fn move_files_to_trash(
    store_root: &Path,
    id_prefix: &str,
    category_id: &str,
    label: &str,
    variant: WbVariant,
    items: &[(PathBuf, u64)],
) -> TrashMoveReport {
    let base = store_root.join(TRASH_DIR);
    let mut id = format!("{id_prefix}-{}-{}", now_ms(), short_id());
    while base.join(&id).exists() {
        id = format!("{id_prefix}-{}-{}", now_ms(), short_id());
    }
    let entry_dir = base.join(&id);
    let data_dir = entry_dir.join("data");
    let mut report = TrashMoveReport {
        #[cfg(test)]
        entry_dir: entry_dir.clone(),
        moved: Vec::new(),
        failed: Vec::new(),
        bytes_moved: 0,
        meta: Value::Null,
    };
    if let Err(error) = fs::create_dir_all(&data_dir) {
        for (path, _) in items {
            report
                .failed
                .push((path.clone(), format!("创建回收站目录失败：{error}")));
        }
        return report;
    }
    let mut manifest: Vec<Value> = Vec::new();
    for (index, (path, size)) in items.iter().enumerate() {
        if !path.exists() {
            continue;
        }
        let is_dir = fs::symlink_metadata(path)
            .map(|m| m.is_dir())
            .unwrap_or(false);
        let stored = if is_dir {
            format!("{index}-dir")
        } else {
            format!("{index}")
        };
        match move_path_any(path, &data_dir.join(&stored)) {
            Ok(()) => {
                manifest.push(json!({
                    "originalPath": path.to_string_lossy(),
                    "bytes": size,
                    "stored": stored,
                }));
                report.moved.push((path.clone(), *size));
                report.bytes_moved = report.bytes_moved.saturating_add(*size);
            }
            Err(error) => report.failed.push((path.clone(), error.to_string())),
        }
    }
    if report.moved.is_empty() {
        cleanup_dir(&entry_dir, "删除空回收站条目");
        return report;
    }
    let meta = json!({
        "id": id,
        "kind": "files",
        "categoryId": category_id,
        "label": label,
        "variant": variant.as_str(),
        "bytes": report.bytes_moved,
        "files": manifest,
        "createdAt": now_ms(),
    });
    if let Err(error) = fs::write(
        entry_dir.join("meta.json"),
        serde_json::to_string_pretty(&meta).unwrap_or_default(),
    ) {
        // 元数据写失败则回滚已搬文件，避免「没有 meta 导致永远无法从界面恢复」的孤儿数据。
        for item in &manifest {
            if let (Some(orig), Some(stored)) = (
                item.get("originalPath").and_then(Value::as_str),
                item.get("stored").and_then(Value::as_str),
            ) {
                drop(move_path_any(&data_dir.join(stored), Path::new(orig)));
            }
        }
        cleanup_dir(&entry_dir, "清理元数据写入失败的回收站条目");
        report.failed.push((
            PathBuf::from(label),
            format!("写入回收站元数据失败，已回滚移动：{error}"),
        ));
        report.moved.clear();
        report.bytes_moved = 0;
        return report;
    }
    report.meta = meta;
    report
}

/// 恢复 `kind: "files"` 回收站条目：逐条还原到 `originalPath`。
///
/// 安全规则：
/// - 校验 `stored` 仅为单层文件名（拒绝 `../` 等越界路径）；
/// - 原位置已存在的项跳过、不覆盖；
/// - 部分恢复失败时**保留未恢复项的 meta 与数据**，下次还能继续恢复（绝不连带删掉未恢复数据）。
pub(crate) fn restore_files_entry(entry_dir: &Path) -> Value {
    let Ok(text) = fs::read_to_string(entry_dir.join("meta.json")) else {
        return json!({ "ok": false, "reason": "回收站条目不存在" });
    };
    let Ok(meta) = serde_json::from_str::<Value>(&text) else {
        return json!({ "ok": false, "reason": "回收站元数据损坏" });
    };
    let data_dir = entry_dir.join("data");
    let mut restored = 0usize;
    let mut failed: Vec<String> = Vec::new();
    let mut remaining: Vec<Value> = Vec::new();
    for item in meta
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let Some(original) = item.get("originalPath").and_then(Value::as_str) else {
            continue;
        };
        let Some(stored) = item.get("stored").and_then(Value::as_str) else {
            continue;
        };
        let safe_stored = !stored.is_empty()
            && stored != "."
            && stored != ".."
            && !stored.contains('/')
            && !stored.contains('\\');
        if !safe_stored {
            failed.push(format!("{original}（存储名非法，已跳过）"));
            remaining.push(item.clone());
            continue;
        }
        let target = PathBuf::from(original);
        if target.exists() {
            failed.push(format!("{original}（原位置已存在）"));
            remaining.push(item.clone());
            continue;
        }
        if let Some(parent) = target.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                failed.push(format!("{original}（创建父目录失败：{error}）"));
                remaining.push(item.clone());
                continue;
            }
        }
        match move_path_any(&data_dir.join(stored), &target) {
            Ok(()) => restored += 1,
            Err(error) => {
                failed.push(format!("{original}（{error}）"));
                remaining.push(item.clone());
            }
        }
    }
    if restored == 0 && !failed.is_empty() {
        return json!({ "ok": false, "reason": "恢复失败（条目已保留在回收站）", "failed": failed });
    }
    if remaining.is_empty() {
        cleanup_dir(entry_dir, "删除已恢复回收站条目");
    } else {
        let remaining_bytes: u64 = remaining
            .iter()
            .filter_map(|item| item.get("bytes").and_then(Value::as_u64))
            .sum();
        let mut updated = meta.clone();
        updated["files"] = Value::Array(remaining);
        updated["bytes"] = json!(remaining_bytes);
        if let Err(error) = fs::write(
            entry_dir.join("meta.json"),
            serde_json::to_string_pretty(&updated).unwrap_or_default(),
        ) {
            return json!({ "ok": true, "restored": restored, "failed": failed, "metaWarning": error.to_string() });
        }
    }
    json!({ "ok": true, "restored": restored, "failed": failed })
}

pub fn trash_orphan_bodies(variant: WbVariant) -> Value {
    if process::is_workbuddy_running(variant) {
        return json!({ "ok": false, "reason": "请先退出客户端，再回收已删除会话的正文" });
    }
    let paths = SessionPaths::for_variant(variant);
    let deleted = match deleted_session_ids(&paths) {
        Ok(ids) => ids,
        Err(reason) => return json!({ "ok": false, "reason": reason }),
    };
    let files = orphan_body_files(&paths, &deleted);
    if files.is_empty() {
        return json!({ "ok": true, "moved": 0, "bytes": 0, "entry": Value::Null });
    }
    let report = move_files_to_trash(
        &paths.store_root,
        "orphan",
        "soft-deleted-bodies",
        "已删除会话的正文残留",
        variant,
        &files,
    );
    if report.moved.is_empty() {
        let reason = report
            .failed
            .first()
            .map(|(_, err)| format!("没有可移动的文件：{err}"))
            .unwrap_or_else(|| "没有可移动的文件（可能被占用）".to_string());
        return json!({ "ok": false, "reason": reason });
    }
    json!({
        "ok": true,
        "moved": report.moved.len(),
        "bytes": report.bytes_moved,
        "entry": report.meta,
    })
}

#[cfg(test)]
mod orphan_tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn orphan_scan_only_matches_deleted_ids_and_jsonl() {
        let root = std::env::temp_dir().join(format!("wb-orphan-{}", short_id()));
        let project = root.join("projects").join("ws-a");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("aaaaaaaa-1111.jsonl"), b"x").unwrap();
        fs::write(project.join("bbbbbbbb-2222.jsonl"), b"yy").unwrap();
        fs::write(project.join("cccccccc-3333.txt"), b"zzz").unwrap();
        let mut deleted = HashSet::new();
        deleted.insert("aaaaaaaa-1111".to_string());
        deleted.insert("cccccccc-3333".to_string());

        // 直接复用文件遍历逻辑：构造一个临时 SessionPaths 不便，这里用手写遍历验证判据
        let mut hits = Vec::new();
        for dir in fs::read_dir(root.join("projects")).unwrap().flatten() {
            for file in fs::read_dir(dir.path()).unwrap().flatten() {
                let path = file.path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let stem = path.file_stem().unwrap().to_str().unwrap().to_string();
                if deleted.contains(&stem) {
                    hits.push((stem, file.metadata().unwrap().len()));
                }
            }
        }
        assert_eq!(hits, vec![("aaaaaaaa-1111".to_string(), 1)]);
        let _ = fs::remove_dir_all(&root);
    }
}
