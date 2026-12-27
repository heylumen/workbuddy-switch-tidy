//! 官方认证文件 `workbuddy-desktop.info` 的路径与读写（四段 JSON）。
//!
//! 对照 server.py `auth_file_path` / `workbuddy_app_path` / `read_auth_file` /
//! `import_from_auth_file`。切换写入（build_account_obj / build_auth_obj /
//! write_account_to_auth_file）在阶段 2 随 switch.rs 落地。

use std::collections::HashMap;

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

use crate::modules::account::{get_str, secret_value};
use crate::modules::config::{atomic_write, backup_dir, now_ms, utc_iso};
use crate::modules::variant::WbVariant;

/// WorkBuddy 官方认证文件路径（按档位，与 cockpit 一致）。
pub fn auth_file_path(variant: WbVariant) -> PathBuf {
    variant.auth_file_path()
}

/// WorkBuddy 应用路径（按档位）。
pub fn workbuddy_app_path(variant: WbVariant) -> PathBuf {
    #[cfg(target_os = "macos")]
    return crate::modules::process::macos_workbuddy_app_path(variant);

    #[cfg(target_os = "windows")]
    {
        // 探测顺序：运行进程 Path → 缓存 → 注册表 → 环境变量/盘符扫描。
        // 都找不到时返回 LOCALAPPDATA 默认路径，供启动失败文案写出尝试路径。
        if let Some(exe) = crate::modules::process::windows_workbuddy_exe_path(variant) {
            return exe;
        }
        crate::modules::process::windows_default_app_path(variant)
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    return variant.linux_app_path();
}

/// 读取认证文件 JSON；不存在或解析失败返回 None。
pub fn read_auth_file(variant: WbVariant) -> Option<Value> {
    read_auth_file_at(&auth_file_path(variant))
}

/// 读取指定路径的认证文件（单测注入临时登录态文件用）。
pub fn read_auth_file_at(path: &Path) -> Option<Value> {
    if !path.exists() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// 切换前备份当前认证文件，返回备份路径。对照 server.py `backup_auth_file`。
///
/// **失败即阻断**：认证文件存在但备份不出来时返回 `Err`，由切号流程终止本次切换。
/// 备份是「切错了还能切回去」的唯一保障（上游 issue #215：切号后账号登不上、
/// 无备份可回滚）。认证文件本来不存在（首次登录）不算失败，返回 `Ok(None)`。
pub fn backup_auth_file(variant: WbVariant) -> Result<Option<PathBuf>, String> {
    backup_auth_file_at(&auth_file_path(variant), &backup_dir(), variant)
}

/// [`backup_auth_file`] 的可注入路径版本：单测用它验证「备份失败必须阻断切号」，
/// 不必改动进程级的 home 目录。
fn backup_auth_file_at(
    path: &Path,
    dir: &Path,
    variant: WbVariant,
) -> Result<Option<PathBuf>, String> {
    if !path.exists() {
        return Ok(None);
    }
    std::fs::create_dir_all(dir).map_err(|error| backup_failure_hint(dir, error))?;
    let ts = utc_iso();
    let dest = dir.join(variant.backup_file_name(&ts));
    std::fs::copy(path, &dest).map_err(|error| {
        format!(
            "备份认证文件失败（{} → {}）：{error}。{}",
            path.display(),
            dest.display(),
            BACKUP_ABORT_HINT
        )
    })?;
    Ok(Some(dest))
}

/// 备份失败一律阻断切号的统一说明：告诉用户「发生了什么 + 怎么解决」，
/// 否则 fail-closed 会把用户卡在「切号没反应」的状态里。
const BACKUP_ABORT_HINT: &str = "为避免切坏后无法回滚，已取消本次切换；\
请检查磁盘剩余空间、备份目录（~/.wb-switch/backups）是否可写、\
以及是否被杀软拦截后再试。";

// ---------------------------------------------------------------------------
// 5.13+ 登录态：新路径、加密检测、整份快照
// ---------------------------------------------------------------------------

/// 写入目标路径。
///
/// 新目录（`<数据根>/auth`）存在或已出现 `.migrated` 标记，说明客户端已经是 5.13+，
/// 此时**只能**写新路径（旧路径它根本不读）；否则沿用 legacy 路径兼容旧客户端。
pub fn auth_file_write_path(variant: WbVariant) -> PathBuf {
    auth_file_write_path_at(
        &variant.auth_file_path_modern(),
        &variant.auth_file_path_legacy(),
    )
}

/// [`auth_file_write_path`] 的纯函数版本：单测注入临时路径，不碰真实 home。
pub(crate) fn auth_file_write_path_at(modern: &Path, legacy: &Path) -> PathBuf {
    let modern_dir_exists = modern.parent().is_some_and(|dir| dir.is_dir());
    let migrated = modern.with_extension("info.migrated");
    if modern.is_file() || modern_dir_exists || migrated.is_file() {
        return modern.to_path_buf();
    }
    legacy.to_path_buf()
}

/// 客户端是否已启用加密登录态（`auth.accessToken` 是 `$wbEncrypted` 信封）。
///
/// 这是 5.13 起的「at-rest 加密」：整份文件仍可搬运，但**不能**再按 token 改写，
/// 也读不到明文 token（保活/签到因此不可用）。
pub fn client_uses_encrypted_auth(variant: WbVariant) -> bool {
    read_auth_file(variant)
        .map(|value| auth_value_is_encrypted(&value))
        .unwrap_or(false)
}

/// 判定一份登录态 JSON 是否已加密（`auth.accessToken` 是 `$wbEncrypted` 信封）。
///
/// 单独抽出来是因为「加密与否」决定了整条切换/刷新策略，必须能脱离真实路径单测。
pub(crate) fn auth_value_is_encrypted(value: &Value) -> bool {
    value
        .get("auth")
        .map(|auth| crate::modules::account::is_envelope(auth, "accessToken"))
        .unwrap_or(false)
}

/// 从认证文件读当前登录账号的 uid（`account.uid` 仍是明文，5.13 亦然）。
///
/// 只取 uid，不碰任何凭据字段；拿不到就返回 None，由调用方回退。
pub fn current_account_uid(variant: WbVariant) -> Option<String> {
    let value = read_auth_file(variant)?;
    let account = value.get("account")?;
    account
        .get("uid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|uid| !uid.is_empty())
        .map(str::to_string)
}

/// 每个账号一份「整份登录态快照」的目录。
pub fn auth_snapshot_dir() -> PathBuf {
    crate::modules::config::store_dir().join("auth-snapshots")
}

/// 某账号的快照文件路径（按档位区分，避免国内版/国际版同名互相覆盖）。
pub fn auth_snapshot_path(variant: WbVariant, uid: &str) -> PathBuf {
    let safe: String = uid
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    auth_snapshot_dir().join(format!("{}-{safe}.info", variant.as_str()))
}

/// 采集当前登录态快照（整份文件字节级复制，不解密）。
///
/// 返回 `Ok(None)` 表示当前没有登录态文件（未登录），不算失败。
/// 这正是 5.13+ 唯一可行的切号基础：加密文件只能整份搬。
pub fn capture_auth_snapshot(variant: WbVariant) -> Result<Option<PathBuf>, String> {
    capture_auth_snapshot_at(
        &variant.auth_file_path(),
        &auth_snapshot_dir(),
        variant,
        current_account_uid(variant).as_deref(),
    )
}

/// [`capture_auth_snapshot`] 的可注入版本：单测注入源文件、目标目录与 uid。
pub(crate) fn capture_auth_snapshot_at(
    source: &Path,
    dir: &Path,
    variant: WbVariant,
    uid: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    if !source.is_file() {
        return Ok(None);
    }
    let Some(uid) = uid.map(str::trim).filter(|uid| !uid.is_empty()) else {
        return Err("登录态文件里没有可识别的账号标识（account.uid），无法采集快照".to_string());
    };
    let dest = snapshot_path_in(dir, variant, uid);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建快照目录失败（{}）：{error}", parent.display()))?;
    }
    // 先写临时文件再改名：避免采集中途被打断留下半份快照。
    let tmp = dest.with_extension("info.tmp");
    std::fs::copy(source, &tmp).map_err(|error| format!("采集登录态快照失败：{error}"))?;
    std::fs::rename(&tmp, &dest).map_err(|error| format!("保存登录态快照失败：{error}"))?;
    Ok(Some(dest))
}

fn snapshot_path_in(dir: &Path, variant: WbVariant, uid: &str) -> PathBuf {
    let safe: String = uid
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    dir.join(format!("{}-{safe}.info", variant.as_str()))
}

/// 一条快照的元信息（只读清单，供 `auth-audit` 与界面展示）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthSnapshotInfo {
    pub uid: String,
    pub path: String,
    pub bytes: u64,
    /// 快照文件的修改时间（毫秒）；太旧说明它已被客户端轮换作废。
    pub modified_at: i64,
    /// 是否是客户端此刻正在使用的那份。
    pub is_current: bool,
}

/// 列出某档位已有的快照（按修改时间新→旧）。
pub fn list_auth_snapshots(variant: WbVariant) -> Vec<AuthSnapshotInfo> {
    let dir = auth_snapshot_dir();
    let prefix = format!("{}-", variant.as_str());
    let current_uid = current_account_uid(variant);
    let mut out: Vec<AuthSnapshotInfo> = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if !name.starts_with(&prefix) || !name.ends_with(".info") {
            continue;
        }
        let Some(value) = read_auth_file_at(&path) else {
            continue;
        };
        let uid = value
            .get("account")
            .and_then(|account| account.get("uid"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if uid.is_empty() {
            continue;
        }
        let meta = std::fs::metadata(&path).ok();
        out.push(AuthSnapshotInfo {
            is_current: current_uid.as_deref() == Some(uid.as_str()),
            uid,
            path: path.display().to_string(),
            bytes: meta.as_ref().map(|m| m.len()).unwrap_or(0),
            modified_at: meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
        });
    }
    out.sort_by_key(|info| std::cmp::Reverse(info.modified_at));
    out
}

/// 让「当前账号」的快照跟上客户端的续期（抄 WorkBuddyOne 的做法）。
///
/// 为什么必须有这一步：客户端每次刷新都会轮换 refresh token 并把旧的作废，
/// 而它只写活动的那份文件。快照若一直是登录那一刻的副本，过几天切过去就是
/// 「登录态失效，请重新登录」。所以只要当前账号已有快照，就同步成最新字节。
///
/// `Ok(true)` 表示更新了；`Ok(false)` 表示无需更新（没快照或内容一致）。
pub fn refresh_current_snapshot() -> Result<bool, String> {
    // 两个档位都要处理：国内版与国际版同时登录时，只处理第一个会让另一档的快照永远不保鲜
    // （国际版尤其容易中招，因为国内版通常也在登录状态）。
    let dir = auth_snapshot_dir();
    let sources: Vec<(PathBuf, PathBuf, WbVariant)> = [WbVariant::Cn, WbVariant::Ai]
        .into_iter()
        .map(|variant| (variant.auth_file_path(), dir.clone(), variant))
        .collect();
    refresh_current_snapshots_for(&sources)
}

/// 逐档位保鲜（可注入路径）：每个「已登录且已有快照」的档位都同步成最新字节。
pub(crate) fn refresh_current_snapshots_for(
    sources: &[(PathBuf, PathBuf, WbVariant)],
) -> Result<bool, String> {
    let mut updated = false;
    for (live, dir, variant) in sources {
        let Some(uid) = auth_uid_from_path(live) else {
            continue;
        };
        let snapshot = snapshot_path_in(dir, *variant, &uid);
        updated |= refresh_snapshot_at(live, &snapshot)?;
    }
    Ok(updated)
}

/// 从指定登录态文件读当前账号 uid（读不到返回 None）。
fn auth_uid_from_path(live: &Path) -> Option<String> {
    read_auth_file_at(live)?
        .get("account")?
        .get("uid")?
        .as_str()
        .map(str::trim)
        .filter(|uid| !uid.is_empty())
        .map(str::to_string)
}

/// [`refresh_current_snapshot`] 的可注入版本：单测注入活动文件与快照路径。
pub(crate) fn refresh_snapshot_at(live: &Path, snapshot: &Path) -> Result<bool, String> {
    if !snapshot.is_file() || !live.is_file() {
        return Ok(false);
    }
    let live_bytes = std::fs::read(live).map_err(|error| format!("读取登录态失败：{error}"))?;
    let snap_bytes = std::fs::read(snapshot).map_err(|error| format!("读取快照失败：{error}"))?;
    if live_bytes == snap_bytes {
        return Ok(false);
    }
    // 与采集同口径的原子写：临时文件 + 改名，避免留下半份快照。
    let tmp = snapshot.with_extension("info.tmp");
    std::fs::write(&tmp, &live_bytes).map_err(|error| format!("更新快照失败：{error}"))?;
    std::fs::rename(&tmp, snapshot).map_err(|error| format!("替换快照失败：{error}"))?;
    Ok(true)
}

/// 当前账号还没有快照时自动采集一次。
///
/// 「补齐十几个账号的快照」不可能要求用户记命令：只要他在客户端里正常登录，
/// 后台循环发现「这个 uid 没有快照」就顺手存一份。已有快照时走
/// [`refresh_current_snapshot`] 保鲜，两者合起来快照始终可用。
pub fn capture_auth_snapshot_if_missing() -> Result<bool, String> {
    // 同上：逐档位检查，不能「找到一个就 return」——否则只登录国际版或两档同时登录时，
    // 总有一档的「缺快照自动采集」被跳过。
    let dir = auth_snapshot_dir();
    let sources: Vec<(PathBuf, PathBuf, WbVariant)> = [WbVariant::Cn, WbVariant::Ai]
        .into_iter()
        .map(|variant| (variant.auth_file_path(), dir.clone(), variant))
        .collect();
    capture_missing_snapshots_for(&sources)
}

/// 逐档位补齐缺失快照（可注入路径）：某档已登录且没有该 uid 的快照时采集一次。
pub(crate) fn capture_missing_snapshots_for(
    sources: &[(PathBuf, PathBuf, WbVariant)],
) -> Result<bool, String> {
    let mut captured = false;
    for (live, dir, variant) in sources {
        let Some(uid) = auth_uid_from_path(live) else {
            continue;
        };
        if snapshot_path_in(dir, *variant, &uid).is_file() {
            continue;
        }
        captured |= capture_auth_snapshot_at(live, dir, *variant, Some(&uid))?.is_some();
    }
    Ok(captured)
}

/// 快照总览：给界面用的一份完整状态（客户端是否加密、当前账号、哪些有快照）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthSnapshotReport {
    pub variant: String,
    /// 客户端是否已启用加密登录态（决定切号走快照还是按令牌写）。
    pub client_encrypted: bool,
    pub current_uid: Option<String>,
    pub current_nickname: Option<String>,
    /// 账号库条目数与该档位已有快照的条目数。
    pub accounts: usize,
    pub accounts_with_snapshot: usize,
    /// 仍缺快照、需要登录一次的账号（界面直接列出来，别只给个数）。
    pub missing: Vec<String>,
    pub snapshots: Vec<AuthSnapshotInfo>,
    /// 一句话指引（缺快照时告诉用户下一步做什么）。
    pub advice: String,
}

/// 从历史备份回填快照时，一个候选来源的结论。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotSeedItem {
    pub uid: String,
    /// 来源备份文件。
    pub from: String,
    pub bytes: u64,
    /// 该账号此前是否已有快照（有则跳过，不覆盖更新的那份）。
    pub skipped: bool,
    /// 说明（例如「明文格式，5.13 客户端无法识别，已跳过」）。
    pub note: String,
}

/// 快照回填报告。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotSeedReport {
    pub variant: String,
    /// 实际写入/可写入的快照数。
    pub seeded: usize,
    pub skipped_existing: usize,
    /// 因格式不可用（明文备份、解析失败）被跳过的备份数。
    pub unusable: usize,
    pub items: Vec<SnapshotSeedItem>,
    /// 仍缺快照的账号（这些才需要登录一次）。
    pub missing: Vec<String>,
}

/// 用历史备份回填快照：每个账号取**最新的一份可用备份**。
///
/// 为什么需要它：加密客户端上「每账号登录一次」是硬约束，但工具在历次切号前
/// 已经备份过登录态（`~/.wb-switch/backups/`）。能用的就先用起来，把需要人工登录的
/// 账号压到最少。只写本工具自己的快照目录，**不碰客户端任何文件**。
pub fn seed_snapshots_from_backups(
    variant: WbVariant,
    dir: &Path,
    execute: bool,
) -> SnapshotSeedReport {
    let prefix = match variant {
        WbVariant::Cn => "workbuddy-desktop.",
        WbVariant::Ai => "workbuddy-desktop-ai.",
    };
    // uid → (mtime, path, bytes)，保留最新一份信封格式的备份。
    let mut newest: HashMap<String, (u128, PathBuf, u64)> = HashMap::new();
    let mut unusable = 0usize;
    let mut unusable_items: Vec<SnapshotSeedItem> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if !name.starts_with(prefix) || !name.ends_with(".info") {
                continue;
            }
            let Some(value) = read_auth_file_at(&path) else {
                unusable += 1;
                continue;
            };
            let uid = value
                .get("account")
                .and_then(|account| account.get("uid"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if uid.is_empty() {
                unusable += 1;
                continue;
            }
            if !auth_value_is_encrypted(&value) {
                // 明文备份是旧客户端时代的形态；5.13 的登录态是信封，
                // 直接把明文塞回去等于制造一个客户端读不懂的文件。
                unusable += 1;
                unusable_items.push(SnapshotSeedItem {
                    uid,
                    from: path.display().to_string(),
                    bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
                    skipped: true,
                    note: "明文格式备份，5.13+ 无法识别，已跳过".to_string(),
                });
                continue;
            }
            let mtime = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let better = newest
                .get(&uid)
                .map(|(old, _, _)| mtime > *old)
                .unwrap_or(true);
            if better {
                newest.insert(uid, (mtime, path, bytes));
            }
        }
    }

    let mut items: Vec<SnapshotSeedItem> = Vec::new();
    let mut seeded = 0usize;
    let mut skipped_existing = 0usize;
    for (uid, (_, path, bytes)) in &newest {
        let dest = auth_snapshot_path(variant, uid);
        if dest.is_file() {
            skipped_existing += 1;
            items.push(SnapshotSeedItem {
                uid: uid.clone(),
                from: path.display().to_string(),
                bytes: *bytes,
                skipped: true,
                note: "已有快照，保留现有那份（可能更新）".to_string(),
            });
            continue;
        }
        if execute {
            if let Some(parent) = dest.parent() {
                if let Err(error) = std::fs::create_dir_all(parent) {
                    items.push(SnapshotSeedItem {
                        uid: uid.clone(),
                        from: path.display().to_string(),
                        bytes: *bytes,
                        skipped: true,
                        note: format!("创建目录失败：{error}"),
                    });
                    continue;
                }
            }
            let tmp = dest.with_extension("info.tmp");
            if let Err(error) = std::fs::copy(path, &tmp).and_then(|_| std::fs::rename(&tmp, &dest))
            {
                items.push(SnapshotSeedItem {
                    uid: uid.clone(),
                    from: path.display().to_string(),
                    bytes: *bytes,
                    skipped: true,
                    note: format!("写入快照失败：{error}"),
                });
                continue;
            }
        }
        seeded += 1;
        items.push(SnapshotSeedItem {
            uid: uid.clone(),
            from: path.display().to_string(),
            bytes: *bytes,
            skipped: false,
            note: if execute {
                "已回填".to_string()
            } else {
                "可回填（预览）".to_string()
            },
        });
    }
    items.extend(unusable_items);

    // 仍缺快照的账号：账号库里有、但既无现有快照也无可用备份。
    let snapshot_uids: Vec<String> = list_auth_snapshots(variant)
        .into_iter()
        .map(|snap| snap.uid)
        .chain(newest.keys().cloned())
        .collect();
    let missing: Vec<String> = crate::modules::account::load_accounts()
        .into_iter()
        .filter(|acc| crate::modules::account::variant_of(acc) == variant)
        .filter_map(|acc| crate::modules::account::get_str(&acc, "uid"))
        .filter(|uid| !snapshot_uids.contains(uid))
        .collect();

    SnapshotSeedReport {
        variant: variant.as_str().to_string(),
        seeded,
        skipped_existing,
        unusable,
        items,
        missing,
    }
}

/// 采集/保鲜 + 汇总，一次调用满足界面的全部展示需求。
pub fn auth_snapshot_report(variant: WbVariant) -> AuthSnapshotReport {
    // 先保鲜再汇总，避免刚续期的账号被显示成「快照过期」。
    if let Err(error) = refresh_current_snapshot() {
        eprintln!("[auth] 快照保鲜跳过：{error}");
    }
    let current_uid = current_account_uid(variant);
    let client_encrypted = client_uses_encrypted_auth(variant);
    let snapshots = list_auth_snapshots(variant);
    let accounts: Vec<serde_json::Value> = crate::modules::account::load_accounts()
        .into_iter()
        .filter(|acc| crate::modules::account::variant_of(acc) == variant)
        .collect();
    let with_snapshot = accounts
        .iter()
        .filter(|acc| {
            let uid = crate::modules::account::get_str(acc, "uid").unwrap_or_default();
            snapshots.iter().any(|snap| snap.uid == uid)
        })
        .count();
    let current_nickname = current_uid
        .as_deref()
        .and_then(|uid| nickname_from_skeleton(variant, uid));
    let advice = if !client_encrypted {
        "当前客户端仍用明文登录态：切号按令牌改写即可，快照只是备份。".to_string()
    } else if snapshots.is_empty() {
        "客户端已加密登录态：先在客户端登录一个账号，本工具会自动采集快照。".to_string()
    } else if with_snapshot < accounts.len() {
        format!(
            "还有 {} 个账号没有快照：在客户端依次登录它们，工具会自动采集；之后即可一键互切。",
            accounts.len() - with_snapshot
        )
    } else {
        "所有账号都已具备快照，可以一键互切。".to_string()
    };
    let missing: Vec<String> = accounts
        .iter()
        .filter_map(|acc| crate::modules::account::get_str(acc, "uid"))
        .filter(|uid| !snapshots.iter().any(|snap| &snap.uid == uid))
        .collect();
    AuthSnapshotReport {
        variant: variant.as_str().to_string(),
        client_encrypted,
        current_uid,
        current_nickname,
        accounts: accounts.len(),
        accounts_with_snapshot: with_snapshot,
        missing,
        snapshots,
        advice,
    }
}

/// 从客户端 skeleton 读当前账号昵称（明文）。
///
/// 5.13 起 `auth.account.nickname` 是加密信封，读出来不可用；而客户端把当前账号的
/// 昵称明文写在 `<数据根>/storage/skeleton/account-snapshot.json`。仅用于展示。
pub fn nickname_from_skeleton(variant: WbVariant, uid: &str) -> Option<String> {
    let path = variant
        .data_root()
        .join("storage")
        .join("skeleton")
        .join("account-snapshot.json");
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let primary = value.get("primary")?;
    if primary.get("uid").and_then(Value::as_str) != Some(uid) {
        return None;
    }
    primary
        .get("nickname")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// 用目标账号的快照覆盖写回当前登录态（客户端必须已关闭）。
pub fn restore_auth_snapshot(variant: WbVariant, uid: &str) -> Result<(), String> {
    restore_auth_snapshot_at(
        &auth_snapshot_path(variant, uid),
        &auth_file_write_path(variant),
        uid,
    )
}

/// 等待客户端启动后实际接受的账号变成 `uid`。
///
/// 文件写对不等于客户端接受：启动时客户端可能从 `allAccounts`/旧内存状态恢复。
/// 与 Koi 的 `verifyAccount` 同口径，但这里只做只读复核，失败由调用方报错。
pub fn wait_current_uid(variant: WbVariant, uid: &str, timeout_ms: u64) -> Result<(), String> {
    let interval = std::time::Duration::from_millis(500);
    let attempts = (timeout_ms / 500).max(1);
    for _ in 0..attempts {
        if current_account_uid(variant).as_deref() == Some(uid) {
            return Ok(());
        }
        std::thread::sleep(interval);
    }
    Err(format!(
        "客户端启动后登录态不是目标账号 {uid}（请关闭客户端后重试；切换前备份仍保留）"
    ))
}

/// 合并当前登录态与本机保存的目标快照。
///
/// 只替换身份相关的 `account` / `auth`，保留当前文件里的本机字段（设备、路由、
/// 窗口状态等）；`accounts` / `allAccounts` **保留本机已登录的多个账号**（客户端
/// 的多账号列表就读这两个数组），只把 `lastLogin` 重新标到目标账号上——这样客户端
/// 启动后当前身份仍是目标账号，而其它已登录账号不会从列表里消失。
///
/// 为什么不再「只保留目标账号」：1.0.20 曾把两个数组过滤成仅剩目标 uid，结果切换一次
/// 之后客户端的多账号列表就只剩当前账号（「已登录两个账号只显示第一个」）。真正的
/// 当前身份判据是 `account` 字段与 `lastLogin` 标记，不靠删列表。
///
/// 不解析、不改写 `$wbEncrypted` 信封：信封值原样从目标快照搬到结果里。
pub(crate) fn merge_auth_documents(
    current: &Value,
    target: &Value,
    uid: &str,
) -> Result<Value, String> {
    let target_object = target
        .as_object()
        .ok_or_else(|| "目标快照不是 JSON 对象".to_string())?;
    let account = target_object
        .get("account")
        .cloned()
        .ok_or_else(|| "目标快照缺少 account".to_string())?;
    let actual = account
        .get("uid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if actual != uid {
        return Err(format!(
            "目标快照账号不一致（期望 {uid}，实际 {actual}），已中止"
        ));
    }
    let auth = target_object
        .get("auth")
        .cloned()
        .ok_or_else(|| "目标快照缺少 auth".to_string())?;
    let mut root = current.as_object().cloned().unwrap_or_default();
    root.insert("account".to_string(), account.clone());
    root.insert("auth".to_string(), auth);
    // 账号列表合并：current（客户端此刻的列表，含全部已登录账号）∪ target 快照 ∪ target 自身。
    // 去重按 uid；同一 uid 优先用 current 里的条目（它最新），没有时用 target 快照的、
    // 再没有就用目标 account 对象补一份。最后把 lastLogin 只标在目标 uid 上。
    for field in ["accounts", "allAccounts"] {
        let current_items = current
            .get(field)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let target_items = target_object
            .get(field)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut merged: Vec<Value> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for item in current_items.iter().chain(target_items.iter()) {
            let Some(item_uid) = item.get("uid").and_then(Value::as_str) else {
                continue;
            };
            if item_uid.is_empty() || !seen.insert(item_uid.to_string()) {
                continue;
            }
            let mut normalized = item.clone();
            if let Some(obj) = normalized.as_object_mut() {
                obj.insert("lastLogin".to_string(), Value::Bool(item_uid == uid));
            }
            merged.push(normalized);
        }
        if !seen.contains(uid) {
            let mut self_entry = account.as_object().cloned().unwrap_or_default();
            self_entry.insert("lastLogin".to_string(), Value::Bool(true));
            merged.insert(0, Value::Object(self_entry));
        }
        // 目标排最前，其余保持原顺序：无论客户端按位置还是按 lastLogin 选，都先命中目标。
        if let Some(pos) = merged
            .iter()
            .position(|item| item.get("uid").and_then(Value::as_str) == Some(uid))
        {
            if pos > 0 {
                let target_entry = merged.remove(pos);
                merged.insert(0, target_entry);
            }
        }
        root.insert(field.to_string(), Value::Array(merged));
    }
    Ok(Value::Object(root))
}

/// [`restore_auth_snapshot`] 的可注入版本：单测注入快照与目标路径。
pub(crate) fn restore_auth_snapshot_at(
    snapshot: &Path,
    target: &Path,
    uid: &str,
) -> Result<(), String> {
    if !snapshot.is_file() {
        return Err(format!(
            "该客户端已启用加密登录态，切换只能整份还原快照；没有 {uid} 的快照。\
请先在客户端登录一次该账号（然后立刻切回），之后即可一键切换"
        ));
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建认证目录失败（{}）：{error}", parent.display()))?;
    }
    // 已有登录态时合并，而不是整份覆盖：保留当前客户端的本机字段，只换身份。
    // 没有目标文件（首次安装/目录被清空）时才回退为整份快照复制。
    let bytes = if target.is_file() {
        let current_raw = std::fs::read_to_string(target)
            .map_err(|error| format!("读取当前登录态失败：{error}"))?;
        let current: Value = serde_json::from_str(&current_raw)
            .map_err(|error| format!("当前登录态不是合法 JSON，未切换：{error}"))?;
        let target_raw = std::fs::read_to_string(snapshot)
            .map_err(|error| format!("读取目标快照失败：{error}"))?;
        let target_value: Value = serde_json::from_str(&target_raw)
            .map_err(|error| format!("目标快照不是合法 JSON：{error}"))?;
        serde_json::to_vec(&merge_auth_documents(&current, &target_value, uid)?)
            .map_err(|error| format!("生成合并登录态失败：{error}"))?
    } else {
        std::fs::read(snapshot).map_err(|error| format!("读取目标快照失败：{error}"))?
    };
    let tmp = target.with_extension("info.wbswitch-tmp");
    std::fs::write(&tmp, &bytes).map_err(|error| format!("写入登录态失败：{error}"))?;
    std::fs::rename(&tmp, target).map_err(|error| {
        // 清理残留的临时文件；失败也不影响主流程（下次会被覆盖）。
        std::fs::remove_file(&tmp).ok();
        format!("替换登录态失败：{error}")
    })?;
    let written =
        read_auth_file_at(target).ok_or_else(|| "写入后无法解析登录态文件".to_string())?;
    let actual = written
        .get("account")
        .and_then(|account| account.get("uid"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if actual != uid {
        return Err(format!(
            "快照写回后账号不一致（期望 {uid}，实际 {actual}），已中止；请用备份恢复"
        ));
    }
    Ok(())
}

fn backup_failure_hint(dir: &Path, error: std::io::Error) -> String {
    format!(
        "创建备份目录失败（{}）：{error}。{}",
        dir.display(),
        BACKUP_ABORT_HINT
    )
}

/// 从账号库记录构造官方 account 字段。对照 server.py `build_account_obj`。
pub fn build_account_obj(acc: &Value) -> Value {
    let mut obj: Map<String, Value> = match acc.get("profile_raw") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    obj.insert(
        "uid".to_string(),
        acc.get("uid").cloned().unwrap_or_else(|| json!("")),
    );
    obj.insert(
        "nickname".to_string(),
        acc.get("nickname").cloned().unwrap_or_else(|| json!("")),
    );
    setdefault(&mut obj, "type", json!("personal"));
    setdefault(&mut obj, "accountType", json!(""));
    setdefault(&mut obj, "idp", json!(""));
    setdefault(&mut obj, "oneidAccountId", json!(""));
    setdefault(&mut obj, "areaInfoComplete", json!(false));
    setdefault(&mut obj, "isCurrentOneIdEnterprise", json!(false));
    setdefault(&mut obj, "isCurrentOneIdPersonal", json!(false));
    setdefault(&mut obj, "isFirstLogin", json!(false));
    setdefault(&mut obj, "isCreator", json!(false));
    setdefault(&mut obj, "isAdmin", json!(false));
    setdefault(&mut obj, "uin", json!(""));
    setdefault(&mut obj, "phoneNumber", json!(""));
    setdefault(&mut obj, "lastLogin", json!(true));
    setdefault(&mut obj, "pluginEnabled", json!(true));
    setdefault(
        &mut obj,
        "deployStatus",
        json!({"statusCode": 0, "statusMsg": "", "detailMsg": ""}),
    );
    setdefault(
        &mut obj,
        "sso",
        json!({"domain": "", "domainModifiedTimes": 0}),
    );
    Value::Object(obj)
}

/// Export is not a refresh. Retain the newest recorded refresh time, allowing
/// both Switch refreshes and subsequently collected native refresh metadata.
/// Unknown/invalid times stay zero instead of starting a new native cooldown.
fn recorded_refresh_time(acc: &Value, auth: &Map<String, Value>, now: i64) -> i64 {
    let normalize = |value: &Value| -> Option<i64> {
        let timestamp = value
            .as_i64()
            .or_else(|| value.as_str()?.trim().parse::<i64>().ok())?;
        if timestamp <= 0 {
            return None;
        }
        let timestamp = if timestamp < 10_000_000_000 {
            timestamp.checked_mul(1000)?
        } else {
            timestamp
        };
        (timestamp <= now).then_some(timestamp)
    };
    [acc.get("refreshedAt"), auth.get("lastRefreshTime")]
        .into_iter()
        .flatten()
        .filter_map(normalize)
        .max()
        .unwrap_or(0)
}

/// 从账号库记录构造官方 auth 字段。对照 server.py `build_auth_obj`。
pub fn build_auth_obj(acc: &Value) -> Value {
    let mut obj: Map<String, Value> = Map::new();
    let raw = acc.get("auth_raw");
    if let Some(Value::Object(m)) = raw {
        let inner = match m.get("auth") {
            Some(Value::Object(im)) => im.clone(),
            _ => m.clone(),
        };
        obj.extend(inner);
    }
    let token_type = acc
        .get("token_type")
        .and_then(|v| v.as_str())
        .unwrap_or("Bearer")
        .to_string();
    let expires_at = acc.get("expiresAt").and_then(|v| v.as_i64());
    let now = now_ms();

    // token 可能是明文字符串或 WorkBuddy 5.6 加密信封：信封必须原样写回，
    // 由 WorkBuddy 读取时自行解密（同一 keyblob）。降级为空串会静默毁掉登录态。
    obj.insert(
        "accessToken".to_string(),
        secret_value(acc, "access_token").unwrap_or_else(|| json!("")),
    );
    obj.insert(
        "refreshToken".to_string(),
        secret_value(acc, "refresh_token").unwrap_or_else(|| json!("")),
    );
    obj.insert("tokenType".to_string(), token_type.into());
    obj.insert(
        "domain".to_string(),
        get_str(acc, "domain").unwrap_or_default().into(),
    );
    let last_refresh_time = recorded_refresh_time(acc, &obj, now);
    obj.insert("lastRefreshTime".to_string(), json!(last_refresh_time));
    setdefault(
        &mut obj,
        "scope",
        json!("openid profile offline_access email"),
    );

    if let Some(expires_at) = expires_at {
        obj.insert("expiresAt".to_string(), json!(expires_at));
        obj.insert(
            "expiresIn".to_string(),
            json!(((expires_at - now) / 1000).max(0)),
        );
        let refresh_exp = raw
            .and_then(|r| r.get("refreshExpiresAt"))
            .and_then(|v| v.as_i64())
            .unwrap_or(expires_at);
        if !obj.contains_key("refreshExpiresAt") {
            obj.insert("refreshExpiresAt".to_string(), json!(refresh_exp));
        }
        obj.insert(
            "refreshExpiresIn".to_string(),
            json!(((refresh_exp - now) / 1000).max(0)),
        );
    } else {
        setdefault(&mut obj, "expiresIn", json!(0));
        setdefault(&mut obj, "refreshExpiresIn", json!(0));
    }
    setdefault(&mut obj, "notBeforePolicy", json!(0));
    setdefault(&mut obj, "sessionState", json!(""));
    Value::Object(obj)
}

/// 把账号写入官方认证文件（原子写 + 写后校验）。对照 server.py `write_account_to_auth_file`。
pub fn write_account_to_auth_file(acc: &Value, variant: WbVariant) -> Result<(), String> {
    write_account_to_auth_file_at(acc, &auth_file_write_path(variant))
}

fn write_account_to_auth_file_at(acc: &Value, path: &Path) -> Result<(), String> {
    // 5.13+ 的认证文件是加密信封，token 无法本地重建：按 token 改写会把明文塞进
    // 客户端读不懂的文件（等于切号失效 + 破坏现有登录态）。此处**失败关闭**，
    // 由上层改走「整份快照还原」。
    if let Some(existing) = read_auth_file_at(path) {
        let encrypted = existing
            .get("auth")
            .map(|auth| crate::modules::account::is_envelope(auth, "accessToken"))
            .unwrap_or(false);
        if encrypted {
            return Err(format!(
                "客户端已启用加密登录态（{}），不能再按令牌改写：请先登录该账号一次以采集快照，\
之后切换会自动整份还原",
                path.file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default()
            ));
        }
    }
    // Safe Live Sync：客户端树根不存在时**一个目录都不建**。
    //
    // 旧布局落在 `<base>/CodeBuddyExtension/Data/Public/auth/<name>.info`，其锚点是
    // `CodeBuddyExtension` 这一级；5.13+ 落在 `<数据根>/auth/<name>`，锚点就是数据根本身。
    // 两种布局的父目录都叫 `auth`，**不能**用父目录名区分，必须看路径里有没有
    // `CodeBuddyExtension` 这一层。
    let is_legacy = path
        .components()
        .any(|component| component.as_os_str() == "CodeBuddyExtension");
    if is_legacy {
        if let Some(anchor) = path.ancestors().nth(4) {
            // 布局异常（层级不够）时不拦：宁可放行也不误伤未知结构。
            if !anchor.is_dir() {
                return Err(format!(
                    "未检测到该档位客户端的安装目录（{}），已停止写入以免凭空创建目录；\
请先安装并启动一次该档位客户端后重试",
                    anchor.display()
                ));
            }
        }
    } else if let Some(root) = path.parent().and_then(|auth| auth.parent()) {
        if !root.is_dir() {
            return Err(format!(
                "未检测到客户端数据根（{}），已停止写入以免凭空创建目录；\
请先安装并启动一次该档位客户端后重试",
                root.display()
            ));
        }
    }
    if let Some(parent) = path.parent() {
        // 锚点存在：下层目录由客户端懒创建，这里补齐是安全的。
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let existing = read_auth_file_at(path).unwrap_or_else(|| json!({}));
    let all_accounts = existing
        .get("allAccounts")
        .cloned()
        .or_else(|| existing.get("accounts").cloned())
        .filter(|v| v.is_array())
        .unwrap_or_else(|| json!([]));
    let account_obj = build_account_obj(acc);
    let auth_obj = build_auth_obj(acc);

    // 把目标账号并入 allAccounts（去重：按 uid 或 id）
    let target_uid = get_str(acc, "uid").unwrap_or_default();
    let mut all: Vec<Value> = all_accounts.as_array().cloned().unwrap_or_default();
    all.retain(|a| {
        let primary = a
            .get("uid")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                a.get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");
        primary != target_uid
    });
    all.push(account_obj.clone());
    // 调试输出必须显式开启：这行曾在台账里记为「已移除」（ac70515）却残留下来，
    // 每次切号都往 stderr 打一条，UI 与 CLI 的日志都会被它污染。
    if std::env::var_os("WB_SWITCH_DEBUG").is_some() {
        eprintln!("[auth] write_account: merged allAccounts len={}", all.len());
    }

    let session = json!({
        "account": &account_obj,
        "auth": &auth_obj,
        "accounts": &all,
        "allAccounts": &all,
    });
    let content = serde_json::to_string_pretty(&session).map_err(|e| e.to_string())?;
    if let Err(e) = atomic_write(path, &content) {
        eprintln!("[auth] atomic_write FAILED: {e}");
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            return Err(
                "无权限写入认证文件：请打开 系统设置→隐私与安全性→App 管理，允许本 App 控制 WorkBuddy 的数据（或为其开启『完全磁盘访问』后重试）"
                    .to_string(),
            );
        }
        return Err(e.to_string());
    }

    // 写后校验：按值比较（token 可能是明文字符串，也可能是 WorkBuddy 5.6 加密信封对象）
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let written_token = written
        .get("auth")
        .and_then(|a| a.get("accessToken"))
        .cloned()
        .unwrap_or(Value::Null);
    let expect_token = auth_obj.get("accessToken").cloned().unwrap_or(Value::Null);
    if written_token != expect_token {
        return Err("认证文件写后校验失败，未写入目标账号".to_string());
    }

    // WorkBuddy 优先读取退出标记：即使认证文件已有凭据，标记仍存在时也视为未登录。
    // 必须在写入及校验成功后清理；失败时保留退出状态，并阻止调用方报告切换成功。
    let marker = logout_marker_path(path);
    match std::fs::remove_file(&marker) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "清理 WorkBuddy 退出标记失败（{}）：{error}",
                marker.display()
            ));
        }
    }
    Ok(())
}

/// 官方退出标记是在完整认证文件名后追加后缀，不能替换 `.info` 扩展名。
fn logout_marker_path(auth_path: &Path) -> PathBuf {
    let mut marker = auth_path.as_os_str().to_os_string();
    marker.push(".logged-out");
    PathBuf::from(marker)
}

fn setdefault(map: &mut Map<String, Value>, key: &str, value: Value) {
    if !map.contains_key(key) {
        map.insert(key.to_string(), value);
    }
}

/// 从当前 WorkBuddy 登录态导入账号。对照 server.py `import_from_auth_file`。
pub fn import_from_auth_file(variant: WbVariant) -> Option<Value> {
    imported_account_from_root(read_auth_file(variant)?, variant)
}

fn imported_account_from_root(root: Value, variant: WbVariant) -> Option<Value> {
    let account_obj = root
        .get("account")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let auth_obj = root
        .get("auth")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));

    let uid = get_str(&root, "uid").or_else(|| get_str(&account_obj, "uid"));
    let uid = uid.or_else(|| get_str(&account_obj, "id"));
    // WorkBuddy 5.6 起 nickname/accessToken/refreshToken 可能是 `{$wbEncrypted, envelope}`
    // 加密信封：这里必须原样保留（secret_value），不能 get_str 强转字符串——
    // 否则 accessToken 取不到导致导入恒 400，切换写回时也会把信封覆盖成空串。
    let nickname = secret_value(&root, "nickname")
        .or_else(|| secret_value(&root, "name"))
        .or_else(|| secret_value(&account_obj, "nickname"))
        .or_else(|| secret_value(&account_obj, "label"));
    let email = get_str(&root, "email")
        .or_else(|| get_str(&account_obj, "email"))
        .or_else(|| get_str(&auth_obj, "email"));
    let access_token = secret_value(&auth_obj, "accessToken")
        .or_else(|| secret_value(&auth_obj, "access_token"))
        .or_else(|| secret_value(&root, "accessToken"))
        .or_else(|| secret_value(&root, "access_token"));
    let refresh_token = secret_value(&auth_obj, "refreshToken")
        .or_else(|| secret_value(&auth_obj, "refresh_token"))
        .or_else(|| secret_value(&root, "refreshToken"))
        .or_else(|| secret_value(&root, "refresh_token"));
    let token_type = get_str(&auth_obj, "tokenType")
        .or_else(|| get_str(&auth_obj, "token_type"))
        .unwrap_or_else(|| "Bearer".to_string());
    let domain = get_str(&root, "domain").or_else(|| get_str(&auth_obj, "domain"));
    let expires_at = parse_ts(root.get("expiresAt").or_else(|| auth_obj.get("expiresAt")));
    let refresh_expires_at = parse_ts(
        root.get("refreshExpiresAt")
            .or_else(|| auth_obj.get("refreshExpiresAt")),
    );

    access_token.as_ref()?;

    Some(json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "uid": uid,
        "nickname": nickname,
        "email": email,
        "variant": variant.as_str(),
        "enterpriseName": get_str(&root, "enterpriseName")
            .or_else(|| get_str(&root, "enterprise_name"))
            .or_else(|| get_str(&account_obj, "enterpriseName"))
            .or_else(|| get_str(&account_obj, "enterprise_name")),
        "enterpriseId": get_str(&root, "enterpriseId")
            .or_else(|| get_str(&root, "enterprise_id"))
            .or_else(|| get_str(&account_obj, "enterpriseId"))
            .or_else(|| get_str(&account_obj, "enterprise_id")),
        "access_token": access_token,
        "refresh_token": refresh_token,
        "token_type": token_type,
        "domain": domain,
        "expiresAt": expires_at,
        "refreshExpiresAt": refresh_expires_at,
        "auth_raw": root,
        "profile_raw": account_obj,
        "createdAt": now_ms(),
    }))
}

/// 字符串时间戳转 i64（数字原样保留，不做秒/毫秒换算）。
/// 对照 server.py `import_from_auth_file` 的 str→int 逻辑。
fn parse_ts(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().map(|f| f as i64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 5.13+ 布局判定：新目录存在 / 已迁移标记 → 写新路径；否则写 legacy。
    ///
    /// 这条决定「切号写到哪里」。写错地方的后果是切换看起来成功、客户端毫无变化
    /// （2026-12-11 的失效事故就是这么发生的）。
    #[test]
    fn write_path_prefers_modern_when_client_migrated() {
        let dir = TempAuthDir::new();
        let modern = dir
            .0
            .join("data")
            .join("auth")
            .join("workbuddy-desktop.info");
        let legacy = dir
            .0
            .join("CodeBuddyExtension/Data/Public/auth")
            .join("workbuddy-desktop.info");

        // 新目录都不存在 → 回落 legacy（兼容 5.12 及更早）。
        assert_eq!(
            auth_file_write_path_at(&modern, &legacy),
            legacy,
            "没有新布局时必须写旧路径"
        );

        // 只有 .migrated 标记 → 也判为新客户端（迁移已发生但尚未写入文件）。
        std::fs::create_dir_all(modern.parent().unwrap()).unwrap();
        std::fs::write(modern.with_extension("info.migrated"), b"{}").unwrap();
        assert_eq!(
            auth_file_write_path_at(&modern, &legacy),
            modern,
            "迁移标记存在时必须写新路径"
        );
    }

    /// 已加密的登录态不能被明文改写：必须失败关闭，交给快照路径。
    #[test]
    fn write_refuses_to_overwrite_encrypted_auth() {
        let dir = TempAuthDir::new();
        // 新布局：<root>/auth/<file>（锚点是 root 本身）
        let root = dir.0.join("data");
        let auth = root.join("auth").join("workbuddy-desktop.info");
        std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
        std::fs::write(
            &auth,
            json!({
                "account": {"uid": "uid-a"},
                "auth": {"accessToken": {"$wbEncrypted": 1, "envelope": "xxx"}}
            })
            .to_string(),
        )
        .unwrap();

        let error = write_account_to_auth_file_at(&json!({"uid": "uid-b"}), &auth)
            .expect_err("加密文件必须拒绝明文改写");
        assert!(error.contains("加密登录态"), "{error}");
        // 原文件不得被破坏。
        let kept = read_auth_file_at(&auth).unwrap();
        assert_eq!(kept["account"]["uid"], "uid-a");
    }

    /// 快照恢复：保留本机字段、只换目标身份、过滤旧账号列表，并校验 uid 串号。
    #[test]
    fn snapshot_round_trip_merges_local_state_and_verifies_uid() {
        let dir = TempAuthDir::new();
        let source = dir.0.join("auth").join("workbuddy-desktop.info");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        let payload = json!({
            "account": {"uid": "uid-a", "nickname": {"$wbEncrypted": 1, "envelope": "n"}},
            "auth": {"accessToken": {"$wbEncrypted": 1, "envelope": "a"}},
            "accounts": [{"uid": "uid-a"}, {"uid": "uid-old"}],
            "allAccounts": [{"uid": "uid-a"}, {"uid": "uid-old"}]
        })
        .to_string();
        std::fs::write(&source, &payload).unwrap();

        let snap_dir = dir.0.join("snapshots");
        let snapshot = capture_auth_snapshot_at(&source, &snap_dir, WbVariant::Cn, Some("uid-a"))
            .unwrap()
            .expect("应生成快照");
        assert_eq!(
            std::fs::read(&snapshot).unwrap(),
            std::fs::read(&source).unwrap(),
            "快照必须字节保真（不能经过文本编解码）"
        );

        // 目标位置放一份“当前本机”登录态，再用快照写回。
        let target = dir.0.join("data/auth/workbuddy-desktop.info");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(
            &target,
            json!({
                "machineId": "local-machine",
                "window": {"width": 1200},
                "account": {"uid": "uid-old"},
                "auth": {"accessToken": "old"},
                "accounts": [{"uid": "uid-old"}, {"uid": "uid-a"}],
                "allAccounts": [{"uid": "uid-old"}, {"uid": "uid-a"}]
            })
            .to_string(),
        )
        .unwrap();
        restore_auth_snapshot_at(&snapshot, &target, "uid-a").unwrap();
        let written = read_auth_file_at(&target).unwrap();
        assert_eq!(written["account"]["uid"], "uid-a");
        assert_eq!(
            written["auth"]["accessToken"],
            json!({"$wbEncrypted": 1, "envelope": "a"}),
            "目标信封必须原样保留"
        );
        assert_eq!(written["machineId"], "local-machine", "本机字段必须保留");
        assert_eq!(written["window"]["width"], 1200);
        // 多账号列表必须保留：客户端的多账号显示就读这两个数组，过滤成只剩一个会让
        // 「已登录两个账号」变成只显示一个。目标账号排第一且只它 lastLogin=true。
        for field in ["accounts", "allAccounts"] {
            let list = written[field].as_array().unwrap();
            let uids: Vec<&str> = list
                .iter()
                .map(|item| item["uid"].as_str().unwrap())
                .collect();
            assert_eq!(uids, vec!["uid-a", "uid-old"], "{field}: {uids:?}");
            assert_eq!(
                list[0]["lastLogin"],
                json!(true),
                "{field} 目标必须是 lastLogin"
            );
            assert_eq!(
                list[1]["lastLogin"],
                json!(false),
                "{field} 其它账号不能是 lastLogin"
            );
        }

        // uid 对不上必须拒绝（防止把 A 的快照当成 B 写进去）。
        let error =
            restore_auth_snapshot_at(&snapshot, &target, "uid-b").expect_err("uid 不一致必须中止");
        assert!(error.contains("账号不一致"), "{error}");
    }

    /// 加密判定：明文 JWT / 缺字段都不算加密；只有信封对象才算。
    #[test]
    fn encrypted_auth_detection_matches_envelope_only() {
        assert!(auth_value_is_encrypted(&json!({
            "auth": {"accessToken": {"$wbEncrypted": 1, "envelope": "x"}}
        })));
        assert!(!auth_value_is_encrypted(&json!({
            "auth": {"accessToken": "eyJhbGciOi..."}
        })));
        assert!(!auth_value_is_encrypted(&json!({"auth": {}})));
        assert!(!auth_value_is_encrypted(&json!({})));
    }

    /// 连续切换多个账号：每次只移动 lastLogin，已登录的账号列表不能丢。
    #[test]
    fn merge_preserves_multi_account_list_across_switches() {
        let current = json!({
            "account": {"uid": "uid-b", "lastLogin": true},
            "auth": {"accessToken": "b"},
            "accounts": [
                {"uid": "uid-b", "lastLogin": true},
                {"uid": "uid-c", "lastLogin": false},
                {"uid": "uid-a", "lastLogin": false}
            ],
            "allAccounts": [
                {"uid": "uid-b", "lastLogin": true},
                {"uid": "uid-c", "lastLogin": false},
                {"uid": "uid-a", "lastLogin": false}
            ]
        });
        let target = json!({
            "account": {"uid": "uid-a", "lastLogin": true},
            "auth": {"accessToken": {"$wbEncrypted": 1, "envelope": "a"}},
            "accounts": [{"uid": "uid-a", "lastLogin": true}],
            "allAccounts": [{"uid": "uid-a", "lastLogin": true}]
        });
        let merged = merge_auth_documents(&current, &target, "uid-a").unwrap();
        for field in ["accounts", "allAccounts"] {
            let list = merged[field].as_array().unwrap();
            let uids: Vec<&str> = list.iter().map(|x| x["uid"].as_str().unwrap()).collect();
            assert_eq!(uids.len(), 3, "{field} 不能丢账号：{uids:?}");
            assert_eq!(uids[0], "uid-a", "{field} 目标排第一");
            assert_eq!(list[0]["lastLogin"], json!(true));
            for item in &list[1..] {
                assert_eq!(
                    item["lastLogin"],
                    json!(false),
                    "{field} 其它账号不能标 lastLogin"
                );
            }
        }
        assert_eq!(merged["account"]["uid"], "uid-a");
        assert_eq!(merged["auth"]["accessToken"]["$wbEncrypted"], json!(1));

        // 再切回 uid-b：列表仍是 3 个，lastLogin 只跟着当前身份走。
        let target_b = json!({
            "account": {"uid": "uid-b", "lastLogin": true},
            "auth": {"accessToken": {"$wbEncrypted": 1, "envelope": "b"}},
            "accounts": [{"uid": "uid-b", "lastLogin": true}],
            "allAccounts": [{"uid": "uid-b", "lastLogin": true}]
        });
        let back = merge_auth_documents(&merged, &target_b, "uid-b").unwrap();
        let uids: Vec<&str> = back["allAccounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["uid"].as_str().unwrap())
            .collect();
        assert_eq!(uids.len(), 3, "切回后仍保留全部账号：{uids:?}");
        assert_eq!(uids[0], "uid-b");
        let last_logins: Vec<&str> = back["allAccounts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|x| x["lastLogin"] == json!(true))
            .map(|x| x["uid"].as_str().unwrap())
            .collect();
        assert_eq!(last_logins, vec!["uid-b"], "只有当前身份 lastLogin=true");
    }

    /// 国内版与国际版同时登录：两档都快照采集 / 保鲜（不能只处理第一个档位）。
    #[test]
    fn snapshot_loops_cover_both_variants() {
        let dir = TempAuthDir::new();
        let snap_dir = dir.0.join("snapshots");
        let cn_live = dir.auth_path(WbVariant::Cn);
        let ai_live = dir.auth_path(WbVariant::Ai);
        std::fs::write(
            &cn_live,
            r#"{"account":{"uid":"uid-cn"},"auth":{"accessToken":"cn-1"}}"#,
        )
        .unwrap();
        std::fs::write(
            &ai_live,
            r#"{"account":{"uid":"uid-ai"},"auth":{"accessToken":"ai-1"}}"#,
        )
        .unwrap();
        let sources = vec![
            (cn_live.clone(), snap_dir.clone(), WbVariant::Cn),
            (ai_live.clone(), snap_dir.clone(), WbVariant::Ai),
        ];

        // 采集：两档的快照都要生成。
        assert!(capture_missing_snapshots_for(&sources).unwrap());
        assert!(snap_dir.join("cn-uid-cn.info").is_file(), "国内版快照");
        assert!(snap_dir.join("ai-uid-ai.info").is_file(), "国际版快照");

        // 保鲜：两档的 live 都变了 → 两份快照都要同步；再跑一次应无事可做。
        std::fs::write(
            &cn_live,
            r#"{"account":{"uid":"uid-cn"},"auth":{"accessToken":"cn-2"}}"#,
        )
        .unwrap();
        std::fs::write(
            &ai_live,
            r#"{"account":{"uid":"uid-ai"},"auth":{"accessToken":"ai-2"}}"#,
        )
        .unwrap();
        assert!(refresh_current_snapshots_for(&sources).unwrap());
        assert_eq!(
            std::fs::read(snap_dir.join("ai-uid-ai.info")).unwrap(),
            std::fs::read(&ai_live).unwrap(),
            "国际版快照必须跟上最新字节"
        );
        assert!(
            !refresh_current_snapshots_for(&sources).unwrap(),
            "已一致时不再写"
        );
    }

    /// 快照保鲜：客户端续期后，活动文件与快照必须收敛到同一份字节。
    ///
    /// 这条是「快照会过期」的直接对策——没有它，几天后切回旧账号会提示重新登录。
    #[test]
    fn snapshot_freshness_follows_live_file() {
        let dir = TempAuthDir::new();
        let live = dir.0.join("auth").join("workbuddy-desktop.info");
        let snapshot = dir.0.join("snapshots").join("cn-uid-a.info");
        std::fs::create_dir_all(live.parent().unwrap()).unwrap();
        std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
        std::fs::write(
            &live,
            br#"{"account":{"uid":"uid-a"},"auth":{"accessToken":"old"}}"#,
        )
        .unwrap();
        std::fs::write(&snapshot, std::fs::read(&live).unwrap()).unwrap();

        // 内容一致 → 不写。
        assert!(!refresh_snapshot_at(&live, &snapshot).unwrap());

        // 客户端续期（活动文件变了）→ 快照跟上。
        std::fs::write(
            &live,
            br#"{"account":{"uid":"uid-a"},"auth":{"accessToken":"new"}}"#,
        )
        .unwrap();
        assert!(refresh_snapshot_at(&live, &snapshot).unwrap());
        assert_eq!(
            std::fs::read(&snapshot).unwrap(),
            std::fs::read(&live).unwrap(),
            "保鲜后必须逐字节一致"
        );

        // 没有快照时不凭空创建（用户还没采集，不能偷偷存凭据）。
        let missing = dir.0.join("snapshots").join("cn-uid-b.info");
        assert!(!refresh_snapshot_at(&live, &missing).unwrap());
        assert!(!missing.exists());
    }

    /// 没有快照时必须给出可执行的原因，而不是静默写明文。
    #[test]
    fn restore_without_snapshot_explains_how_to_fix() {
        let dir = TempAuthDir::new();
        let snapshot = dir.0.join("snapshots/cn-missing.info");
        let target = dir.0.join("data/auth/workbuddy-desktop.info");
        let error =
            restore_auth_snapshot_at(&snapshot, &target, "uid-x").expect_err("无快照应报错");
        assert!(error.contains("先在客户端登录一次该账号"), "{error}");
    }

    /// Safe Live Sync：客户端树根不存在时一个目录都不建；已装但未登录过则允许补建下层。
    ///
    /// 这两种情形必须区分——集成测试曾因「父目录不存在就拒绝」而失败：
    /// `Data/Public/auth` 本来就是客户端懒创建的。
    #[test]
    fn write_requires_client_tree_but_fills_lazy_subdirs() {
        let dir = TempAuthDir::new();
        // 手工搭出真实层级：<root>/CodeBuddyExtension/Data/Public/auth/<file>
        let client_tree = dir.0.join("CodeBuddyExtension");
        let auth = client_tree
            .join("Data/Public/auth")
            .join(auth_file_path(WbVariant::Cn).file_name().unwrap());

        // 1) 客户端树根不存在 → 拒绝，且不留下任何目录。
        let error = write_account_to_auth_file_at(&json!({ "account": { "uid": "u-1" } }), &auth)
            .expect_err("没有客户端树时必须拒绝");
        assert!(error.contains("安装目录"), "{error}");
        assert!(!client_tree.exists(), "拒绝时不得创建任何目录");

        // 2) 客户端树根已存在（等价于「装了但还没登录过」）→ 允许补建 Data/Public/auth。
        std::fs::create_dir_all(&client_tree).unwrap();
        write_account_to_auth_file_at(&json!({ "account": { "uid": "u-1" } }), &auth)
            .expect("已安装客户端时补建下层目录是安全的");
        assert!(auth.is_file(), "认证文件应已写入");
    }

    struct TempAuthDir(PathBuf);

    impl TempAuthDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "wb-switch-auth-file-{}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn auth_path(&self, variant: WbVariant) -> PathBuf {
            self.0.join(auth_file_path(variant).file_name().unwrap())
        }

        fn marker_path(&self, variant: WbVariant) -> PathBuf {
            // 独立指定官方文件名，避免测试与生产实现共享错误的后缀拼接规则。
            self.0.join(match variant {
                WbVariant::Cn => "workbuddy-desktop.info.logged-out",
                WbVariant::Ai => "workbuddy-desktop-ai.info.logged-out",
            })
        }
    }

    impl Drop for TempAuthDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn backup_failure_returns_error_with_actionable_hint() {
        // 备份目录的父级是个普通文件 → create_dir_all 必然失败，模拟磁盘/权限异常。
        let root = std::env::temp_dir().join(format!("wb-backup-fail-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let auth = root.join("auth.json");
        std::fs::write(&auth, "{\"auth\":{}}").unwrap();
        let blocker = root.join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let backup_dir = blocker.join("backups");

        let error = backup_auth_file_at(&auth, &backup_dir, WbVariant::Cn).unwrap_err();
        assert!(error.contains("已取消本次切换"), "{error}");
        assert!(
            error.contains("磁盘剩余空间"),
            "文案要给出排查方向：{error}"
        );
        // 原认证文件不能被改动
        assert_eq!(std::fs::read_to_string(&auth).unwrap(), "{\"auth\":{}}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn missing_auth_file_is_not_an_error() {
        let root = std::env::temp_dir().join(format!("wb-backup-none-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let backup_dir = root.join("backups");
        let outcome = backup_auth_file_at(&root.join("absent.json"), &backup_dir, WbVariant::Cn);
        assert!(matches!(outcome, Ok(None)));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn successful_auth_write_clears_only_target_logout_marker() {
        for variant in [WbVariant::Cn, WbVariant::Ai] {
            for token in [
                json!("test-access-token"),
                json!({"$wbEncrypted": 1, "envelope": {"v": 1, "wrapped": "test"}}),
            ] {
                let dir = TempAuthDir::new();
                let path = dir.auth_path(variant);
                let marker = dir.marker_path(variant);
                let other_variant = match variant {
                    WbVariant::Cn => WbVariant::Ai,
                    WbVariant::Ai => WbVariant::Cn,
                };
                let other_path = dir.auth_path(other_variant);
                let other_marker = dir.marker_path(other_variant);
                std::fs::write(&marker, "logged-out").unwrap();
                std::fs::write(&other_marker, "other-logout").unwrap();
                std::fs::write(&other_path, "other-session").unwrap();
                let account = json!({"uid": "target", "access_token": token});

                write_account_to_auth_file_at(&account, &path).unwrap();

                assert!(
                    !marker.exists(),
                    "WorkBuddy 会忽略带退出标记的认证文件，切换成功必须清理标记"
                );
                let written = read_auth_file_at(&path).unwrap();
                assert_eq!(written["auth"]["accessToken"], token);
                assert_eq!(written["account"]["uid"], "target");
                assert_eq!(
                    std::fs::read_to_string(other_marker).unwrap(),
                    "other-logout"
                );
                assert_eq!(
                    std::fs::read_to_string(other_path).unwrap(),
                    "other-session"
                );
            }
        }
    }

    #[test]
    fn auth_write_without_logout_marker_remains_idempotent() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let account = json!({"uid": "target", "access_token": "test-access-token"});

        write_account_to_auth_file_at(&account, &path).unwrap();
        write_account_to_auth_file_at(&account, &path).unwrap();

        assert!(!dir.marker_path(WbVariant::Cn).exists());
        let written = read_auth_file_at(&path).unwrap();
        assert_eq!(written["auth"]["accessToken"], "test-access-token");
        assert_eq!(written["allAccounts"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn failed_auth_write_preserves_logout_marker() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let marker = dir.marker_path(WbVariant::Cn);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep"), "existing-data").unwrap();
        std::fs::write(&marker, "logged-out").unwrap();
        let account = json!({"uid": "target", "access_token": "test-access-token"});

        assert!(write_account_to_auth_file_at(&account, &path).is_err());

        assert_eq!(std::fs::read_to_string(marker).unwrap(), "logged-out");
        assert_eq!(
            std::fs::read_to_string(path.join("keep")).unwrap(),
            "existing-data"
        );
    }

    #[test]
    fn failed_logout_marker_removal_is_not_reported_as_success() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let marker = dir.marker_path(WbVariant::Cn);
        // 用同名非空目录模拟无法 remove_file 的标记，不依赖平台权限行为。
        std::fs::create_dir(&marker).unwrap();
        std::fs::write(marker.join("keep"), "existing-data").unwrap();
        let account = json!({"uid": "target", "access_token": "test-access-token"});

        let error = write_account_to_auth_file_at(&account, &path).unwrap_err();

        assert!(
            error.contains("退出标记"),
            "错误应说明未清理退出标记：{error}"
        );
        assert!(marker.exists());
        assert_eq!(
            read_auth_file_at(&path).unwrap()["account"]["uid"],
            "target"
        );
    }

    #[test]
    fn auth_file_path_is_expected_location() {
        let p = auth_file_path(WbVariant::Cn);
        let s = p.to_string_lossy();
        // 5.13+ 起有两个合法落点：新 `<数据根>/auth` 或旧 `CodeBuddyExtension/...`。
        assert!(
            s.contains("CodeBuddyExtension") || p == WbVariant::Cn.auth_file_path_modern(),
            "路径应为新布局或旧布局: {s}"
        );
        assert!(
            s.ends_with("workbuddy-desktop.info"),
            "文件名应为 workbuddy-desktop.info: {s}"
        );

        // 国际版：同目录、不同文件。用 legacy 布局比较——5.13+ 下两档位的新目录
        // 分别是 `.workbuddy/auth` 与 `.workbuddy-ai/auth`，父目录本就不同。
        let ai_legacy = WbVariant::Ai.auth_file_path_legacy();
        assert_eq!(
            ai_legacy.parent(),
            WbVariant::Cn.auth_file_path_legacy().parent()
        );
        assert!(ai_legacy
            .to_string_lossy()
            .ends_with("workbuddy-desktop-ai.info"));
    }

    #[test]
    fn auth_export_keeps_latest_known_refresh_time() {
        let old = 1_700_000_000_000_i64;
        let recent = old + 3_600_000;
        for raw in [
            json!({"lastRefreshTime":old}),
            json!({"auth":{"lastRefreshTime":old}}),
        ] {
            let account = json!({"access_token":"FAKE-AT","refresh_token":"FAKE-RT",
                "refreshedAt":recent,"auth_raw":raw});
            let original = account.clone();
            for _ in 0..2 {
                assert_eq!(build_auth_obj(&account)["lastRefreshTime"], recent);
            }
            assert_eq!(
                account, original,
                "Export must not rewrite account metadata"
            );
        }
        // A native refresh collected after a Switch refresh can be newer than
        // the top-level timestamp; keep that known time instead of moving back.
        let account = json!({"refreshedAt":old,"auth_raw":{"auth":{"lastRefreshTime":recent}}});
        assert_eq!(build_auth_obj(&account)["lastRefreshTime"], recent);
    }

    #[test]
    fn auth_export_normalizes_existing_refresh_metadata() {
        let expected = 1_700_000_000_000_i64;
        for value in [
            json!(expected),
            json!(expected.to_string()),
            json!(expected / 1000),
            json!(format!(" {} ", expected / 1000)),
        ] {
            for account in [
                json!({"refreshedAt":value}),
                json!({"auth_raw":{"lastRefreshTime":value}}),
                json!({"auth_raw":{"auth":{"lastRefreshTime":value}}}),
            ] {
                assert_eq!(build_auth_obj(&account)["lastRefreshTime"], expected);
            }
        }
    }

    #[test]
    fn auth_export_unknown_or_invalid_refresh_time_is_not_export_time() {
        for invalid in [
            Value::Null,
            json!(true),
            json!("bad"),
            json!(""),
            json!(-1),
            json!(0),
            json!(i64::MIN),
            json!(i64::MAX),
            json!(now_ms() + 86_400_000),
            json!("1844674407370955161600000"),
            json!({"value":123}),
        ] {
            let account = json!({"createdAt":now_ms(),"refreshedAt":invalid,
                "auth_raw":{"lastRefreshTime":invalid}});
            assert_eq!(build_auth_obj(&account)["lastRefreshTime"], 0);
        }
        assert_eq!(
            build_auth_obj(&json!({"createdAt":now_ms()}))["lastRefreshTime"],
            0
        );
        let account = json!({"refreshedAt":now_ms()+86_400_000,
            "auth_raw":{"lastRefreshTime":1_700_000_000_000_i64}});
        assert_eq!(
            build_auth_obj(&account)["lastRefreshTime"],
            1_700_000_000_000_i64
        );
    }

    #[test]
    fn auth_export_preserves_envelopes_without_fabricating_refresh_time() {
        let access = json!({"$wbEncrypted":1,"envelope":"FAKE-ENCRYPTED-AT"});
        let refresh = json!({"$wbEncrypted":1,"envelope":"FAKE-ENCRYPTED-RT"});
        let account = json!({"access_token":access,"refresh_token":refresh,
            "auth_raw":{"auth":{"lastRefreshTime":"1700000000"}}});
        let auth = build_auth_obj(&account);
        assert_eq!(auth["accessToken"], access);
        assert_eq!(auth["refreshToken"], refresh);
        assert_eq!(auth["lastRefreshTime"], 1_700_000_000_000_i64);
    }

    #[test]
    fn auth_write_does_not_make_expired_credentials_look_just_refreshed() {
        let dir = TempAuthDir::new();
        let current = now_ms();
        let refreshed = current - 6 * 3_600_000;
        let account = json!({"uid":"FAKE-LOCAL-ONLY", "access_token":"FAKE-AT", "refresh_token":"FAKE-RT",
            "refreshedAt":refreshed,"expiresAt":current-60_000});
        for variant in [WbVariant::Cn, WbVariant::Ai] {
            let path = dir.auth_path(variant);
            for _ in 0..2 {
                write_account_to_auth_file_at(&account, &path).unwrap();
                let written = read_auth_file_at(&path).unwrap();
                let auth = &written["auth"];
                assert_eq!(auth["lastRefreshTime"], refreshed);
                assert!(
                    current - auth["lastRefreshTime"].as_i64().unwrap() >= 30_000,
                    "Export must not create a new native success-cooldown window"
                );
                assert_eq!(auth["expiresAt"], current - 60_000);
                assert_eq!(auth["expiresIn"], 0);
                assert_eq!(auth["accessToken"], "FAKE-AT");
                assert_eq!(auth["refreshToken"], "FAKE-RT");
            }
        }
    }

    #[test]
    fn backup_file_name_is_distinguishable_per_variant() {
        let ts = "2026-09-15T00-00-00Z";
        assert_eq!(
            WbVariant::Cn.backup_file_name(ts),
            "workbuddy-desktop.2026-09-15T00-00-00Z.info"
        );
        assert_eq!(
            WbVariant::Ai.backup_file_name(ts),
            "workbuddy-desktop-ai.2026-09-15T00-00-00Z.info"
        );
    }

    #[test]
    fn import_from_auth_file_extracts_fields() {
        let root = json!({
            "account": {"uid": "u-1", "nickname": "小明", "email": "a@b.c"},
            "auth": {
                "accessToken": "AT-1",
                "refreshToken": "RT-1",
                "tokenType": "Bearer",
                "domain": "www.codebuddy.cn",
                "expiresAt": "1791912333558",
            },
            "domain": "www.codebuddy.cn",
        });
        // import_from_auth_file 从真实认证文件读取，此处直接测 parse_ts 与字段提取逻辑
        assert_eq!(parse_ts(root["auth"].get("expiresAt")), Some(1791912333558));
        assert_eq!(parse_ts(root["auth"].get("refreshToken")), None);
        assert_eq!(parse_ts(Some(&json!("1786728333"))), Some(1786728333));
    }

    #[test]
    fn import_without_email_does_not_synthesize_one() {
        let account = imported_account_from_root(
            json!({
                "account": {"uid": "u-1", "nickname": "同名用户"},
                "auth": {"accessToken": "test-token"}
            }),
            WbVariant::Cn,
        )
        .expect("auth payload should import");

        assert_eq!(account["uid"], "u-1");
        assert_eq!(account["nickname"], "同名用户");
        assert!(account["email"].is_null());
        assert_eq!(account["variant"], "cn");
    }

    /// 回归：`"accessToken": ""`（含纯空白）的登录态必须判为「没有 token」。
    /// 修复前 `secret_value` 对空串返回 `Some("")`，`imported_account_from_root` 里
    /// `access_token.is_none()` 的检查拦不住，导入会落库一条空凭据账号；
    /// `/api/import-local` 也因此不再返回 400「未读取到本地 WorkBuddy 登录信息」。
    #[test]
    fn blank_access_token_is_not_imported() {
        for blank in ["", "   ", "\t\n"] {
            let imported = imported_account_from_root(
                json!({
                    "account": {"uid": "u-1", "nickname": "小明"},
                    "auth": {"accessToken": blank, "refreshToken": "RT-1"}
                }),
                WbVariant::Cn,
            );
            assert!(imported.is_none(), "空 accessToken（{blank:?}）不得被导入");
        }

        // 加密信封不受影响：仍原样保留，切换写回依赖它。
        let envelope = json!({"$wbEncrypted": 1, "envelope": "enc"});
        let imported = imported_account_from_root(
            json!({
                "account": {"uid": "u-1"},
                "auth": {"accessToken": envelope.clone()}
            }),
            WbVariant::Cn,
        )
        .expect("加密信封 accessToken 必须可导入");
        assert_eq!(imported["access_token"], envelope);
    }

    #[test]
    fn imported_account_records_source_variant() {
        let account = imported_account_from_root(
            json!({
                "account": {"uid": "u-ai"},
                "auth": {"accessToken": "at-ai", "domain": "www.workbuddy.ai"}
            }),
            WbVariant::Ai,
        )
        .expect("auth payload should import");

        assert_eq!(account["variant"], "ai");
        assert_eq!(
            crate::modules::account::variant_of(&account),
            WbVariant::Ai,
            "导入账号自带档位，无需依赖域名兜底"
        );
    }
}
