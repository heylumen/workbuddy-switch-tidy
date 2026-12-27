//! 会话工作目录重绑定：检测并修复 `sessions.cwd` 与其所属空间目录不一致的问题。
//!
//! 背景：WorkBuddy 界面可改空间的 `primary_folder_path`（spaces 表），但无法改单个
//! 会话的 `cwd`。用户把工作区从旧目录搬到新目录、在界面把空间目录改好后，会话仍
//! 挂在旧目录：`sessions.cwd` 是旧路径，`projects/{workspace}/{cid}.jsonl` 正文也
//! 还在旧工作区子目录下，侧边栏快照 `space.name` 同样是旧路径。
//!
//! 本模块分两阶段，与 [`crate::modules::session`] 的复制/同步链路同构：
//!   1. [`detect_issues`] 只读扫描，产出「旧 → 新」映射报告，不写任何文件；
//!   2. [`apply_repair`] 先做数据库一致性快照备份，再按「db → 正文 → 快照」写入；
//!      正文迁移或快照写入失败时补偿回滚数据库与已迁移正文，并如实报告回滚结果。
//!
//! 新目录来源优先级（高到低）：调用方显式指定 > `space.primary_folder_path` >
//! `space_folders.path` > 最近打开的 `workspaces.path`。用户若已在界面修好空间目录，
//! 第一条自动命中，无需手工输入。
//!
//! 一致性判定按「空间目录集合」：`primary_folder_path`、`create_folder_path` 与
//! `space_folders` 中的全部路径（显式目录全空时用空间名匹配的最近 workspace 兜底）。
//! 会话 `cwd` 命中集合中任一目录即视为一致，兼容一个空间包含多个文件夹的情况；
//! 只有 `cwd` 不在集合内、且集合中至少有一个磁盘上存在的目录时，才判为「目录不匹配」
//! 并自动建议其中优先级最高的可用目录。空间目录全部失效（陈旧配置）时不产生不匹配告警，
//! 避免会话本身可用却被反复提示修复。

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;
use unicode_normalization::UnicodeNormalization;

use crate::modules::config::{now_ms, store_dir};
use crate::modules::process;
use crate::modules::session_backup::{durable_write_str, sync_file};
use crate::modules::variant::WbVariant;

/// 新目录的来源，写入报告便于前端展示「这个建议凭什么」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CwdSource {
    /// 调用方在面板里手工指定的映射。
    UserSpecified,
    /// 用户在界面改好的空间主目录（最可信）。
    SpacePrimaryFolder,
    /// 空间文件夹表里的路径。
    SpaceFolder,
    /// 最近打开的工作区路径（兜底，可信度最低）。
    RecentWorkspace,
    /// 没有可靠的自动来源，必须由用户指定。
    Unknown,
}

impl CwdSource {
    fn confidence(self) -> &'static str {
        match self {
            Self::SpacePrimaryFolder => "high",
            Self::SpaceFolder => "medium",
            Self::RecentWorkspace => "low",
            Self::UserSpecified => "high",
            Self::Unknown => "none",
        }
    }
}

/// 一条目录不一致记录（检测报告的最小单元）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CwdIssue {
    pub session_id: String,
    pub title: String,
    /// 会话当前 cwd（原样，保留盘符大小写与分隔符形态）。
    pub old_cwd: String,
    /// 建议的新目录；`None` 表示没有可靠来源，需用户指定。
    pub new_cwd: Option<String>,
    pub source: CwdSource,
    /// 置信度：`high` / `medium` / `low` / `none`，与 source 一一对应。
    pub confidence: String,
    pub space_id: Option<String>,
    pub space_name: Option<String>,
    /// 会话正文是否找得到（提示迁移是否可行）。
    pub body_found: bool,
}

/// 检测报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectReport {
    pub variant: String,
    pub db_path: String,
    /// 不一致会话数。
    pub issue_count: usize,
    pub issues: Vec<CwdIssue>,
    /// 检测到的空间目录（用于前端下拉框）。
    pub known_folders: Vec<String>,
}

/// 修复时用户可覆盖某条会话的目标目录。
///
/// 覆盖项独立于自动检测生效：即使自动检测没有标记该会话（例如用户连 spaces 目录都没改，
/// `cwd` 与空间目录同为旧路径），仍可据此把它重绑定到指定目录。
///
/// `new_cwd` 去除首尾空白后为空表示**显式跳过**：不修复该会话，且即使自动检测给出了建议
/// 也不采纳（后端据此把它排除在自动检测基线之外）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CwdOverride {
    pub session_id: String,
    pub new_cwd: String,
}

/// 按旧目录检索到的会话（用于「自动找不到时用户指定」的手动映射入口）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CwdCandidate {
    pub session_id: String,
    pub title: String,
    pub old_cwd: String,
    pub space_name: Option<String>,
    pub body_found: bool,
    /// 该会话所属空间当前解析出的目标目录（仅目录真实存在时给出，供手动映射面板预填）。
    pub suggested_cwd: Option<String>,
    /// `suggested_cwd` 的来源；没有建议时为 `None`。
    pub suggested_source: Option<CwdSource>,
}

/// 修复结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairResult {
    pub variant: String,
    pub db_backup: String,
    pub sessions_updated: usize,
    pub bodies_moved: usize,
    /// 因目标目录已存在同名正文而跳过的数量（会话 cwd 已更新，正文未迁移）。
    pub bodies_skipped: usize,
    /// 一并迁移的会话关联数据项数（`<sid>/` 子代理目录、rollback/acp 等附属文件）。
    pub sidecars_moved: usize,
    /// 因目标已存在同名项而跳过的关联数据项数（详见 restore_notes）。
    pub sidecars_skipped: usize,
    pub snapshots_updated: usize,
    pub snapshot_files_updated: Vec<String>,
    /// 恢复清单：备份路径 + 每条会话的旧 cwd，便于人工回退。
    pub restore_notes: Vec<String>,
}

/// 带客户端生命周期守护的修复结果。修复明细扁平展开，额外带重启状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairWithRestartResult {
    #[serde(flatten)]
    pub repair: RepairResult,
    /// 修复前该档位 WorkBuddy 是否在运行。
    pub was_running: bool,
    /// 是否实际关闭过客户端。
    pub closed: bool,
    /// 修复后是否已重新启动客户端；仅在 closed 时才有意义。
    pub restarted: bool,
    /// 重新启动失败的错误（成功则为 None）。
    pub restart_error: Option<String>,
}

/// 内部：一条空间目录记录。
#[derive(Debug, Clone)]
struct SpaceInfo {
    id: String,
    name: String,
    primary_folder: Option<String>,
    create_folder: Option<String>,
}

/// 内部：一次待写入的修复。
#[derive(Debug, Clone)]
struct RepairItem {
    session_id: String,
    old_cwd: String,
    new_cwd: String,
}

/// 规范化路径用于比较：统一分隔符为 `/`、盘符小写、去尾部分隔符。
/// 只用于比较与匹配，**不用于写回**——写回保留用户指定/检测到的原样字符串。
pub fn normalize_path(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    // Windows 盘符：仅当形如 `X:/...` 且 X 是 ASCII 字母时小写化。
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        s.replace_range(0..1, &s[0..1].to_ascii_lowercase());
    }
    s
}

/// 路径是否形如 Windows 盘符路径（`X:/...` / `X:\...`）。
fn looks_like_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// 目录名（或路径）是否等价：先按需做 Unicode NFC 归一化，再按大小写语义比较。
///
/// macOS 的 APFS 可能把文件名存为 NFD（如 `e` + 组合重音），而数据库中的
/// `cwd` 与界面输入常为 NFC（预组合字符）；两者语义上是同一路径，需视为相等。
fn dir_name_matches(
    name: &str,
    slug: &str,
    case_insensitive: bool,
    unicode_insensitive: bool,
) -> bool {
    if name == slug {
        return true;
    }
    if case_insensitive && name.eq_ignore_ascii_case(slug) {
        return true;
    }
    if !unicode_insensitive {
        return false;
    }
    let name_nfc: String = name.nfc().collect();
    let slug_nfc: String = slug.nfc().collect();
    if name_nfc == slug_nfc {
        return true;
    }
    case_insensitive && name_nfc.eq_ignore_ascii_case(&slug_nfc)
}

/// 两个路径是否指向同一目录。
/// Windows / macOS 默认大小写不敏感；Linux 等大小写敏感文件系统按原样比较。
/// macOS 额外按 Unicode NFC 归一化比较，兼容 APFS 上的 NFD 文件名。
/// 盘符路径（如跨平台库里的 Windows 路径）无论宿主都按大小写不敏感比较。
fn same_dir(a: &str, b: &str) -> bool {
    let (a, b) = (normalize_path(a), normalize_path(b));
    let case_insensitive = cfg!(any(windows, target_os = "macos"))
        || looks_like_windows_path(&a)
        || looks_like_windows_path(&b);
    if case_insensitive {
        dir_name_matches(&a, &b, true, cfg!(target_os = "macos"))
    } else {
        a == b
    }
}

/// 把 cwd 编码为 `projects/` 下的工作区目录名，与 WorkBuddy 客户端的
/// `compressWorkspacePathName` 保持一致：
/// - `/`、`\`、`:` 全部替换为 `-`；
/// - 去掉开头与结尾的 `-`，连续 `-` 合并为一个；
/// - 保留大小写、空格与 Unicode；
/// - UTF-8 超过 255 字节时，截取完整码点边界上的 180 字节前缀，追加 `-` 与
///   32 位 DJB2-XOR 的 base36 后缀。
fn workspace_slug(cwd: &str) -> String {
    let mut base = String::with_capacity(cwd.len());
    for ch in cwd.chars() {
        if matches!(ch, '/' | '\\' | ':' | '-') {
            if base.is_empty() || base.ends_with('-') {
                continue;
            }
            base.push('-');
        } else {
            base.push(ch);
        }
    }
    while base.ends_with('-') {
        base.pop();
    }
    if base.len() <= 255 {
        return base;
    }
    let prefix = truncate_to_char_byte_limit(&base, 180);
    format!("{prefix}-{}", djb2_base36(&base))
}

/// 按码点边界截断到不超过 `limit` 字节。
fn truncate_to_char_byte_limit(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if next > limit {
            break;
        }
        end = next;
    }
    &text[..end]
}

/// 32 位 DJB2-XOR 的 base36 表示（与 WorkBuddy 长路径后缀算法一致）。
fn djb2_base36(text: &str) -> String {
    let mut hash: i32 = 5381;
    for byte in text.as_bytes() {
        hash = hash.wrapping_mul(33) ^ i32::from(*byte);
    }
    let mut value = hash as u32;
    if value == 0 {
        return "0".to_string();
    }
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut buf = Vec::new();
    while value > 0 {
        buf.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_default()
}

/// 与 Node `fs.realpathSync` 对齐的规范路径：解析符号链接，去掉 Windows
/// canonicalize 追加的 `\\?\` / `\\?\UNC\` 前缀。
fn canonicalize_plain(path: &str) -> Option<String> {
    let canonical = std::fs::canonicalize(path).ok()?;
    let text = canonical.to_string_lossy().into_owned();
    if cfg!(windows) {
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return Some(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return Some(rest.to_string());
        }
    }
    Some(text)
}

/// 与 WorkBuddy `resolveWorkspaceProjectKeyCandidates` 一致的候选目录名：
/// 优先 `realpath` 规范化后的路径，另保留原始字符串作为 legacy 候选。
fn workspace_slug_candidates(cwd: &str) -> Vec<String> {
    let raw = cwd.trim();
    if raw.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(canonical) = canonicalize_plain(raw) {
        let slug = workspace_slug(&canonical);
        if !slug.is_empty() {
            out.push(slug);
        }
    }
    let raw_slug = workspace_slug(raw);
    if !raw_slug.is_empty() && !out.contains(&raw_slug) {
        out.push(raw_slug);
    }
    out
}

/// 某个路径对应的首选工作区目录名（存在时取 realpath 结果）。
fn canonical_workspace_slug(cwd: &str) -> String {
    workspace_slug_candidates(cwd)
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// 给连接设置 5 秒 busy_timeout：残留进程短暂持锁时等待而非立即报错。
/// 与 session.rs 的 open_db 口径一致。
fn with_busy_timeout(conn: Connection) -> Connection {
    conn.busy_timeout(Duration::from_secs(5)).ok();
    conn
}

/// 打开数据库；只读检测用只读连接，写入用可读写连接。
fn open_db(path: &Path, read_only: bool) -> Option<Connection> {
    let flags = if read_only {
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    Connection::open_with_flags(path, flags)
        .ok()
        .map(with_busy_timeout)
}

/// 加载空间信息：只取未删除的空间。
fn load_spaces(conn: &Connection) -> Result<Vec<SpaceInfo>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, name, primary_folder_path, create_folder_path \
             FROM spaces WHERE deleted_at IS NULL OR deleted_at = -1",
        )
        .map_err(|e| format!("读取 spaces 表失败：{e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(SpaceInfo {
                id: row.get(0)?,
                name: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                primary_folder: row.get(2)?,
                create_folder: row.get(3)?,
            })
        })
        .map_err(|e| format!("查询 spaces 失败：{e}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("解析 space 行失败：{e}"))?);
    }
    Ok(out)
}

/// 加载 space_folders：space_id -> 路径列表。
fn load_space_folders(conn: &Connection) -> Result<BTreeMap<String, Vec<String>>, String> {
    let mut stmt = conn
        .prepare("SELECT space_id, path FROM space_folders WHERE path IS NOT NULL")
        .map_err(|e| format!("读取 space_folders 表失败：{e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| format!("查询 space_folders 失败：{e}"))?;
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows {
        let (sid, path) = row.map_err(|e| format!("解析 space_folder 行失败：{e}"))?;
        out.entry(sid).or_default().push(path);
    }
    Ok(out)
}

/// 加载最近打开的 workspaces 路径（按 last_opened_at 降序）。
fn load_recent_workspaces(conn: &Connection) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare("SELECT path FROM workspaces WHERE path IS NOT NULL ORDER BY last_opened_at DESC")
        .map_err(|e| format!("读取 workspaces 表失败：{e}"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| format!("查询 workspaces 失败：{e}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("解析 workspace 行失败：{e}"))?);
    }
    Ok(out)
}

/// 向候选列表追加一个非空且尚未出现的路径（按平台大小写语义去重）。
fn push_space_candidate<'a>(out: &mut Vec<(&'a str, CwdSource)>, path: &'a str, source: CwdSource) {
    if path.trim().is_empty() || out.iter().any(|(existing, _)| same_dir(existing, path)) {
        return;
    }
    out.push((path, source));
}

/// 收集一个空间的全部候选目录（按优先级排序、去重）：
/// `primary_folder` > `create_folder` > 全部 `space_folders`；仅当这些显式目录全为空时，
/// 才用空间名匹配最近打开的 `workspaces` 兜底。
fn space_target_candidates<'a>(
    space: &'a SpaceInfo,
    space_folders: &'a BTreeMap<String, Vec<String>>,
    recent: &'a [String],
) -> Vec<(&'a str, CwdSource)> {
    let mut out: Vec<(&'a str, CwdSource)> = Vec::new();
    let has_explicit = [
        space.primary_folder.as_deref(),
        space.create_folder.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|p| !p.trim().is_empty())
        || space_folders
            .get(&space.id)
            .is_some_and(|paths| paths.iter().any(|p| !p.trim().is_empty()));
    if has_explicit {
        if let Some(p) = space.primary_folder.as_deref() {
            push_space_candidate(&mut out, p, CwdSource::SpacePrimaryFolder);
        }
        if let Some(p) = space.create_folder.as_deref() {
            // create_folder_path 在 WorkBuddy 里也常是实际工作区目录（如某空间的主目录），
            // 但它的语义弱于 primary；仅当 primary 为空时作为首选建议。
            push_space_candidate(&mut out, p, CwdSource::SpacePrimaryFolder);
        }
        if let Some(paths) = space_folders.get(&space.id) {
            for p in paths {
                push_space_candidate(&mut out, p.as_str(), CwdSource::SpaceFolder);
            }
        }
        return out;
    }
    // 最近 workspace 兜底：仅当空间名与路径末段一致时采纳，避免张冠李戴。
    let leaf = space.name.trim();
    if !leaf.is_empty() {
        for p in recent {
            let normalized = normalize_path(p);
            let p_leaf = normalized.rsplit('/').next().unwrap_or("");
            if p_leaf.eq_ignore_ascii_case(leaf) {
                push_space_candidate(&mut out, p.as_str(), CwdSource::RecentWorkspace);
            }
        }
    }
    out
}

/// 某空间的首选目标目录及来源（用于「建议目标」展示），按候选集合的优先级取第一个。
#[cfg(test)]
fn target_for_space<'a>(
    space: &'a SpaceInfo,
    space_folders: &'a BTreeMap<String, Vec<String>>,
    recent: &'a [String],
) -> Option<(&'a str, CwdSource)> {
    space_target_candidates(space, space_folders, recent)
        .into_iter()
        .next()
}

/// 会话 `cwd` 与空间目录集合的一致性检查结果。
struct SpaceDirMatch {
    /// `cwd` 是否命中空间任一候选目录（集合内命中即视为一致）。
    matched: bool,
    /// 候选目录中磁盘上确实存在的目录（按优先级排序）；仅在未命中时填充。
    existing: Vec<(String, CwdSource)>,
}

impl SpaceDirMatch {
    /// 是否应判为「目录不匹配」：`cwd` 不在空间目录集合内，且空间至少有一个存在的可用目录。
    /// 空间目录全部失效（配置陈旧）或不匹配信息缺失时不告警。
    fn is_mismatch(&self) -> bool {
        !self.matched && !self.existing.is_empty()
    }

    /// 自动建议的新目录：集合中优先级最高的可用目录。
    fn suggested(&self) -> Option<(&str, CwdSource)> {
        self.existing
            .first()
            .map(|(path, source)| (path.as_str(), *source))
    }
}

/// 按空间目录集合判定 `cwd` 是否一致。`dir_exists` 由调用方注入（分类器可传缓存版本）。
fn check_space_dirs(
    cwd: &str,
    candidates: &[(&str, CwdSource)],
    mut dir_exists: impl FnMut(&str) -> bool,
) -> SpaceDirMatch {
    let matched = candidates.iter().any(|(path, _)| same_dir(cwd, path));
    let existing = if matched {
        Vec::new()
    } else {
        candidates
            .iter()
            .filter(|(path, _)| dir_exists(path.trim()))
            .map(|(path, source)| ((*path).to_string(), *source))
            .collect()
    };
    SpaceDirMatch { matched, existing }
}

/// 在 `projects/` 下定位某 cwd 对应的工作区目录。
///
/// 依次按 WorkBuddy 的候选目录名（realpath 规范路径、原始路径）精确匹配；
/// 精确匹配不到时，Windows / macOS 按大小写不敏感回退，macOS 同时按 Unicode
/// NFC 归一化回退（APFS 的 NFD 文件名与数据库中的 NFC 路径等价）。
fn find_body_dir(projects: &Path, cwd: &str) -> Option<PathBuf> {
    let slugs = workspace_slug_candidates(cwd);
    find_dir_by_slugs(
        projects,
        &slugs,
        cfg!(any(windows, target_os = "macos")),
        cfg!(target_os = "macos"),
    )
}

/// 按候选目录名在 `projects/` 下查找目录；精确匹配优先，再按给定语义回退。
fn find_dir_by_slugs(
    projects: &Path,
    slugs: &[String],
    case_insensitive: bool,
    unicode_insensitive: bool,
) -> Option<PathBuf> {
    if slugs.is_empty() {
        return None;
    }
    let entries = std::fs::read_dir(projects).ok()?;
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        dirs.push((
            entry.file_name().to_string_lossy().into_owned(),
            entry.path(),
        ));
    }
    for slug in slugs {
        if let Some((_, path)) = dirs.iter().find(|(name, _)| name == slug) {
            return Some(path.clone());
        }
    }
    if case_insensitive || unicode_insensitive {
        for slug in slugs {
            if let Some((_, path)) = dirs.iter().find(|(name, _)| {
                dir_name_matches(name, slug, case_insensitive, unicode_insensitive)
            }) {
                return Some(path.clone());
            }
        }
    }
    None
}

/// 逐条判定是否需要修复，以及可自动推断的新目录。
///
/// 口径与 [`status_for`]（会话管理页目录失效筛选）一致：以下三类都算失效——
/// 1. 缺目录：`cwd` 为空，尚未绑定目录；
/// 2. 目录失效：`cwd` 指向的目录在磁盘上已不存在（含空间目录与 cwd 同为旧路径的情况）；
/// 3. 目录不匹配：`cwd` 不在空间目录集合内，且集合中存在磁盘上可用的目录
///    （用户已在界面改好空间目录或空间包含多个文件夹，会话没跟上/用了集合外目录）。
///
/// 任务会话（playground）无目录语义，一律跳过。
/// 返回 `(new_cwd, source, confidence, space)`：`new_cwd` 为 `None` 时表示没有可靠的自动来源，
/// 交给用户在面板里手工指定新目录；`None` 整体表示这条会话正常、无需修复。
fn issue_for_session<'a>(
    cwd: &str,
    space_id: Option<&str>,
    is_playground: bool,
    spaces_by_id: &BTreeMap<&'a str, &'a SpaceInfo>,
    space_folders: &BTreeMap<String, Vec<String>>,
    recent: &[String],
) -> Option<(
    Option<String>,
    CwdSource,
    &'static str,
    Option<&'a SpaceInfo>,
)> {
    if is_playground {
        return None;
    }
    // 没有 space_id 或空间已删除时没有可靠的自动来源：保持 Unknown。
    // 不能用「最近打开的 workspace」兜底——那会把无空间归属的历史会话误判为需要迁移。
    let space = space_id.and_then(|sid| spaces_by_id.get(sid).copied());
    let candidates = space
        .map(|s| space_target_candidates(s, space_folders, recent))
        .unwrap_or_default();

    let cwd_trim = cwd.trim();
    let no_cwd = cwd_trim.is_empty();
    let dir_missing = !no_cwd && !Path::new(cwd_trim).is_dir();
    let check = check_space_dirs(cwd_trim, &candidates, |p| Path::new(p).is_dir());
    let mismatch = check.is_mismatch();
    if !no_cwd && !dir_missing && !mismatch {
        return None; // 目录存在且 cwd 命中空间目录集合（或空间无可用目录可比较） → 正常
    }

    // 只有集合中存在磁盘上真实的目录、且与 cwd 不同时，才自动采用优先级最高的可用目录。
    // 缺目录/目录失效时若无可用候选（典型是空间目标与 cwd 同为失效旧路径），
    // 不能当新目标用——一律置 None 让用户手工指定。
    let (new_cwd, source, confidence) = match check.suggested().filter(|_| mismatch) {
        Some((target, source)) => (
            Some(target.to_string()),
            source,
            target_source_confidence(source, space.is_some()),
        ),
        None => (None, CwdSource::Unknown, "none"),
    };
    Some((new_cwd, source, confidence, space))
}

/// 只读检测：扫描目录不一致，产出报告。不写任何文件。
pub fn detect_issues(variant: WbVariant) -> Result<DetectReport, String> {
    detect_issues_for_user(variant, None)
}

/// 按账号检测：传 uid 时只扫描该账号的会话；None 保持旧行为（全库）。
pub fn detect_issues_for_user(
    variant: WbVariant,
    uid: Option<&str>,
) -> Result<DetectReport, String> {
    detect_issues_in(&variant.data_root(), variant, uid)
}

/// 可注入数据根的检测实现：生产传 `variant.data_root()`，测试传临时目录。
fn detect_issues_in(
    data_root: &Path,
    variant: WbVariant,
    uid: Option<&str>,
) -> Result<DetectReport, String> {
    let db = data_root.join("workbuddy.db");
    if !db.is_file() {
        return Err(format!("未找到会话数据库：{}", db.display()));
    }
    let conn = open_db(&db, true).ok_or_else(|| format!("无法打开会话数据库：{}", db.display()))?;

    let spaces = load_spaces(&conn)?;
    let space_folders = load_space_folders(&conn)?;
    let recent = load_recent_workspaces(&conn)?;
    let spaces_by_id: BTreeMap<&str, &SpaceInfo> =
        spaces.iter().map(|s| (s.id.as_str(), s)).collect();

    let mut known_folders: BTreeSet<String> = BTreeSet::new();
    for s in &spaces {
        for p in [s.primary_folder.as_deref(), s.create_folder.as_deref()]
            .into_iter()
            .flatten()
        {
            if !p.trim().is_empty() {
                known_folders.insert(p.to_string());
            }
        }
    }
    for paths in space_folders.values() {
        for p in paths {
            if !p.trim().is_empty() {
                known_folders.insert(p.clone());
            }
        }
    }

    // 检测需覆盖「缺目录」：cwd 为空的会话也要能被用户指定新目录修复，
    // 因此不再用 `cwd IS NOT NULL` 过滤；读行时把空值兜底为 ""。
    // 任务会话（playground）由 issue_for_session 统一跳过，与会话管理页口径一致。
    let has_playground = {
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info('sessions') WHERE name = 'is_playground'")
            .map_err(|e| format!("读取 sessions 列失败：{e}"))?;
        stmt.exists([]).unwrap_or(false)
    };
    // 老库可能没有 is_playground 列：按列是否存在选择第 5 列的取值表达式。
    let playground_expr = if has_playground {
        "COALESCE(is_playground, 0)"
    } else {
        "0"
    };
    let uid = uid.map(str::trim).filter(|u| !u.is_empty());
    let (sql, params): (String, Vec<&str>) = if let Some(uid) = uid {
        (
            format!(
                "SELECT id, title, COALESCE(cwd, '') AS cwd, space_id, {playground_expr} \
                 FROM sessions WHERE deleted_at IS NULL AND user_id = ?1"
            ),
            vec![uid],
        )
    } else {
        (
            format!(
                "SELECT id, title, COALESCE(cwd, '') AS cwd, space_id, {playground_expr} \
                 FROM sessions WHERE deleted_at IS NULL"
            ),
            vec![],
        )
    };
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("读取 sessions 表失败：{e}"))?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)? != 0,
            ))
        })
        .map_err(|e| format!("查询 sessions 失败：{e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("解析 session 行失败：{e}"))?;

    let projects = data_root.join("projects");
    let mut issues = Vec::new();
    for (id, title, cwd, space_id, is_playground) in rows {
        let Some((new_cwd, source, confidence, space)) = issue_for_session(
            &cwd,
            space_id.as_deref(),
            is_playground,
            &spaces_by_id,
            &space_folders,
            &recent,
        ) else {
            continue;
        };
        let body_found = !cwd.trim().is_empty()
            && find_body_dir(&projects, &cwd)
                .map(|d| d.join(format!("{id}.jsonl")).is_file())
                .unwrap_or(false);
        issues.push(CwdIssue {
            session_id: id,
            title,
            old_cwd: cwd,
            new_cwd,
            source,
            confidence: confidence.to_string(),
            space_id,
            space_name: space.map(|s| s.name.clone()),
            body_found,
        });
    }
    issues.sort_by(|a, b| a.session_id.cmp(&b.session_id));

    Ok(DetectReport {
        variant: variant.as_str().to_string(),
        db_path: db.to_string_lossy().into_owned(),
        issue_count: issues.len(),
        issues,
        known_folders: known_folders.into_iter().collect(),
    })
}

/// 单条会话的目录状态（会话管理页筛选用）：
/// - `normal`：目录存在且命中空间目录集合（或空间无可用目录，不做不匹配判定）；任务会话无目录，也归此类。
/// - `missing`：`sessions.cwd` 为空（尚未绑定目录）。
/// - `abnormal`：`cwd` 不在空间目录集合内且空间存在可用目录，或 `cwd` 指向的目录在磁盘上已不存在。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CwdStatus {
    Normal,
    Missing,
    Abnormal,
}

impl CwdStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Missing => "missing",
            Self::Abnormal => "abnormal",
        }
    }
}

/// 会话目录状态分类器：复用同一数据库连接与空间缓存，并缓存 cwd 的磁盘存在性结果。
/// 供会话列表在同一连接内批量标注 `cwdStatus`，避免重复打开连接和重复 `Path::is_dir()`。
pub(crate) struct CwdClassifier {
    spaces: Vec<SpaceInfo>,
    space_folders: BTreeMap<String, Vec<String>>,
    recent: Vec<String>,
    dir_cache: HashMap<String, bool>,
}

impl CwdClassifier {
    pub(crate) fn load(conn: &Connection) -> Self {
        Self {
            spaces: load_spaces(conn).unwrap_or_default(),
            space_folders: load_space_folders(conn).unwrap_or_default(),
            recent: load_recent_workspaces(conn).unwrap_or_default(),
            dir_cache: HashMap::new(),
        }
    }

    pub(crate) fn status_for(
        &mut self,
        cwd: &str,
        space_id: Option<&str>,
        is_playground: bool,
    ) -> CwdStatus {
        if is_playground {
            return CwdStatus::Normal;
        }
        let trimmed = cwd.trim();
        if trimmed.is_empty() {
            return CwdStatus::Missing;
        }
        // 空间目录集合可能是多路径，先收集为 owned 列表，再复用带缓存的存在性判断。
        let candidates: Vec<(String, CwdSource)> = space_id
            .and_then(|sid| self.spaces.iter().find(|s| s.id == sid))
            .map(|space| {
                space_target_candidates(space, &self.space_folders, &self.recent)
                    .into_iter()
                    .map(|(path, source)| (path.to_string(), source))
                    .collect()
            })
            .unwrap_or_default();
        let candidate_refs: Vec<(&str, CwdSource)> = candidates
            .iter()
            .map(|(path, source)| (path.as_str(), *source))
            .collect();
        let check = check_space_dirs(trimmed, &candidate_refs, |path| self.dir_exists(path));
        let dir_missing = !self.dir_exists(trimmed);
        if check.is_mismatch() || dir_missing {
            CwdStatus::Abnormal
        } else {
            CwdStatus::Normal
        }
    }

    fn dir_exists(&mut self, path: &str) -> bool {
        if let Some(hit) = self.dir_cache.get(path) {
            return *hit;
        }
        let exists = Path::new(path).is_dir();
        self.dir_cache.insert(path.to_string(), exists);
        exists
    }
}

/// 按账号 uid 给每条会话标注目录状态，供会话管理页筛选。
///
/// 与 [`detect_issues`] 复用同一套空间目录判定（spaces / space_folders / 最近 workspace），
/// 但保留无空间归属的会话：它们没有可靠的"目标目录"，只要 cwd 存在就算正常，避免误判。
/// 目录存在性用 `Path::is_dir()`；任务会话（无目录语义）一律 normal。
pub fn classify_cwd_status(
    variant: WbVariant,
    uid: &str,
) -> Result<BTreeMap<String, CwdStatus>, String> {
    let mut out = BTreeMap::new();
    let db = variant.data_root().join("workbuddy.db");
    if !db.is_file() {
        return Ok(out);
    }
    let conn = open_db(&db, true).ok_or_else(|| format!("无法打开会话数据库：{}", db.display()))?;

    let has_playground = {
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info('sessions') WHERE name = 'is_playground'")
            .map_err(|e| format!("读取 sessions 列失败：{e}"))?;
        stmt.exists([]).unwrap_or(false)
    };

    let sql = if has_playground {
        "SELECT id, cwd, space_id, is_playground FROM sessions \
         WHERE user_id = ?1 AND deleted_at IS NULL"
    } else {
        "SELECT id, cwd, space_id, 0 FROM sessions \
         WHERE user_id = ?1 AND deleted_at IS NULL"
    };
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("读取 sessions 表失败：{e}"))?;
    let rows = stmt
        .query_map([uid], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?.unwrap_or(0) != 0,
            ))
        })
        .map_err(|e| format!("查询 sessions 失败：{e}"))?;

    let mut classifier = CwdClassifier::load(&conn);
    for row in rows {
        let (id, cwd, space_id, is_playground) = match row {
            Ok(r) => r,
            Err(_) => continue,
        };
        out.insert(
            id,
            classifier.status_for(&cwd, space_id.as_deref(), is_playground),
        );
    }
    Ok(out)
}

/// 逐条目录判定（纯函数，便于测试）：与检测共用同一套空间目录集合规则。
#[cfg(test)]
fn status_for(
    cwd: &str,
    space_id: Option<&str>,
    is_playground: bool,
    spaces_by_id: &BTreeMap<&str, &SpaceInfo>,
    space_folders: &BTreeMap<String, Vec<String>>,
    recent: &[String],
) -> CwdStatus {
    if is_playground {
        return CwdStatus::Normal;
    }
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return CwdStatus::Missing;
    }
    // 有空间归属且 cwd 不在空间目录集合内、集合存在可用目录 → 异常；无空间归属不做一致性判定。
    let candidates = space_id
        .and_then(|sid| spaces_by_id.get(sid).copied())
        .map(|s| space_target_candidates(s, space_folders, recent))
        .unwrap_or_default();
    let check = check_space_dirs(trimmed, &candidates, |path| Path::new(path).is_dir());
    let dir_missing = !Path::new(trimmed).is_dir();
    if check.is_mismatch() || dir_missing {
        CwdStatus::Abnormal
    } else {
        CwdStatus::Normal
    }
}

/// 根据来源与是否有空间信息给出置信度标签。
fn target_source_confidence(source: CwdSource, has_space: bool) -> &'static str {
    if source == CwdSource::Unknown {
        return "none";
    }
    if source == CwdSource::RecentWorkspace && !has_space {
        return "low";
    }
    source.confidence()
}

/// 按旧目录检索会话：用于自动检测无结果、但用户明确知道「从哪个目录搬到哪个目录」的场景。
///
/// 只读，不做一致性推断：只要 `cwd` 规范化后等于给定旧目录就列出，由用户决定是否重绑定。
pub fn find_by_old_cwd(variant: WbVariant, old_cwd: &str) -> Result<Vec<CwdCandidate>, String> {
    find_by_old_cwd_for_user(variant, old_cwd, None)
}

/// 按账号检索：传 uid 时只列该账号的会话；None 保持旧行为（全库）。
pub fn find_by_old_cwd_for_user(
    variant: WbVariant,
    old_cwd: &str,
    uid: Option<&str>,
) -> Result<Vec<CwdCandidate>, String> {
    find_by_old_cwd_in(&variant.data_root(), old_cwd, uid)
}

fn find_by_old_cwd_in(
    data_root: &Path,
    old_cwd: &str,
    uid: Option<&str>,
) -> Result<Vec<CwdCandidate>, String> {
    if old_cwd.trim().is_empty() {
        return Err("旧目录不能为空".to_string());
    }
    let db = data_root.join("workbuddy.db");
    if !db.is_file() {
        return Err(format!("未找到会话数据库：{}", db.display()));
    }
    let conn = open_db(&db, true).ok_or_else(|| "无法打开会话数据库".to_string())?;
    let spaces = load_spaces(&conn)?;
    let space_folders = load_space_folders(&conn)?;
    let recent = load_recent_workspaces(&conn)?;
    let spaces_by_id: BTreeMap<&str, &SpaceInfo> =
        spaces.iter().map(|s| (s.id.as_str(), s)).collect();

    let uid = uid.map(str::trim).filter(|u| !u.is_empty());
    let (sql, params): (&str, Vec<&str>) = if let Some(uid) = uid {
        (
            "SELECT id, title, cwd, space_id FROM sessions \
             WHERE deleted_at IS NULL AND cwd IS NOT NULL AND user_id = ?1",
            vec![uid],
        )
    } else {
        (
            "SELECT id, title, cwd, space_id FROM sessions \
             WHERE deleted_at IS NULL AND cwd IS NOT NULL",
            vec![],
        )
    };
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("读取 sessions 失败：{e}"))?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|e| format!("查询 sessions 失败：{e}"))?;

    let projects = data_root.join("projects");
    let target_norm = normalize_path(old_cwd);
    let mut out = Vec::new();
    for row in rows {
        let (id, title, cwd, space_id) = row.map_err(|e| format!("解析 session 行失败：{e}"))?;
        if !normalize_path(&cwd).eq_ignore_ascii_case(&target_norm) {
            continue;
        }
        let body_found = find_body_dir(&projects, &cwd)
            .map(|d| d.join(format!("{id}.jsonl")).is_file())
            .unwrap_or(false);
        let space = space_id
            .as_deref()
            .and_then(|sid| spaces_by_id.get(sid).copied());
        // 建议目录由后端按空间目录集合解析（取优先级最高且真实存在的目录），前端不再用空间名猜测。
        let suggested = space.and_then(|s| {
            space_target_candidates(s, &space_folders, &recent)
                .into_iter()
                .find(|(path, _)| Path::new(path.trim()).is_dir())
                .map(|(path, source)| (path.to_string(), source))
        });
        out.push(CwdCandidate {
            session_id: id,
            title,
            old_cwd: cwd,
            space_name: space.map(|s| s.name.clone()),
            body_found,
            suggested_cwd: suggested.as_ref().map(|(path, _)| path.clone()),
            suggested_source: suggested.map(|(_, source)| source),
        });
    }
    out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    Ok(out)
}

/// 一致性快照备份：用 SQLite 在线备份 API 生成主库快照，避免直接复制活动库的不一致。
fn backup_db(paths_dir: &Path, db: &Path) -> Result<PathBuf, String> {
    let backup_root = paths_dir.join("backups").join("cwd-repair");
    let stamp = now_ms();
    let dir = backup_root.join(format!("{stamp}"));
    std::fs::create_dir_all(&dir).map_err(|e| format!("备份目录创建失败：{e}"))?;
    let dest = dir.join("workbuddy.db");
    if !db.is_file() {
        return Err("会话数据库不存在，未备份".to_string());
    }
    let src = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map(with_busy_timeout)
        .map_err(|e| format!("打开源库失败：{e}"))?;
    let mut dst = Connection::open(&dest)
        .map(with_busy_timeout)
        .map_err(|e| format!("创建备份库失败：{e}"))?;
    let backup = rusqlite::backup::Backup::new(&src, &mut dst)
        .map_err(|e| format!("初始化数据库备份失败：{e}"))?;
    loop {
        match backup.step(1000) {
            Ok(rusqlite::backup::StepResult::Done) => break,
            Ok(_) => continue,
            Err(e) => return Err(format!("数据库备份失败：{e}")),
        }
    }
    sync_file(&dest).map_err(|e| format!("备份落盘失败：{e}"))?;
    Ok(dest)
}

/// 执行修复。
///
/// 安全约束：
/// - 至少有一条有效映射（new_cwd 非空且与 old_cwd 不同）才动手；
/// - 显式覆盖的目标目录必须已存在且是目录（自动目标在检测阶段已校验），否则零写入报错；
/// - 先备份数据库，备份失败零写入；
/// - 数据库更新在单事务内完成；正文迁移或快照写入失败时，撤销已迁移正文并把数据库
///   恢复为原 cwd，错误信息如实区分「已回滚」与「回滚未完全成功」。
pub fn apply_repair(variant: WbVariant, overrides: &[CwdOverride]) -> Result<RepairResult, String> {
    apply_repair_for_user(variant, overrides, None)
}

/// 按账号执行修复：传 uid 时，显式覆盖项与自动基线都限定在该账号，防止跨账号误改。
pub fn apply_repair_for_user(
    variant: WbVariant,
    overrides: &[CwdOverride],
    uid: Option<&str>,
) -> Result<RepairResult, String> {
    apply_repair_in(&variant.data_root(), &store_dir(), variant, overrides, uid)
}

/// 跨卷安全移动文件或目录：优先 `rename`，失败时退化为「复制 → 落盘 → 删源」。
/// 复制或落盘失败会清理半成品目标，避免源与目标同时残缺。
fn move_path(src: &Path, dest: &Path) -> Result<(), String> {
    match std::fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            if src.is_dir() {
                if let Err(copy_err) = copy_dir_recursive(src, dest) {
                    drop(std::fs::remove_dir_all(dest));
                    return Err(format!(
                        "重命名失败（{rename_err}），目录复制回退也失败：{copy_err}"
                    ));
                }
                if let Err(e) = std::fs::remove_dir_all(src) {
                    // 源仍在时保留目标会产生重复目录，回滚刚复制的目标以保持单一来源。
                    drop(std::fs::remove_dir_all(dest));
                    return Err(format!("复制成功但无法删除源目录：{e}"));
                }
                return Ok(());
            }
            if let Err(copy_err) = std::fs::copy(src, dest) {
                return Err(format!(
                    "重命名失败（{rename_err}），复制回退也失败：{copy_err}"
                ));
            }
            if let Err(e) = sync_file(dest) {
                drop(std::fs::remove_file(dest));
                return Err(format!("复制后落盘失败：{e}"));
            }
            if let Err(e) = std::fs::remove_file(src) {
                // 源仍在时保留目标会产生重复文件，回滚刚复制的目标以保持单一来源。
                drop(std::fs::remove_file(dest));
                return Err(format!("复制成功但无法删除源文件：{e}"));
            }
            Ok(())
        }
    }
}

/// 递归复制目录（`move_path` 跨卷回退用）。
fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let entries = std::fs::read_dir(src).map_err(|e| e.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let file_type = entry.file_type().map_err(|e| e.to_string())?;
        let target = dest.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &target).map_err(|e| e.to_string())?;
            sync_file(&target).map_err(|e| e.to_string())?;
        } else {
            return Err(format!("不支持的文件类型：{}", entry.path().display()));
        }
    }
    Ok(())
}

/// 确保目标工作区正文目录存在。
fn ensure_dir(dir: &Path) -> Result<(), String> {
    if !dir.exists() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建正文目录失败：{e}"))?;
    }
    Ok(())
}

/// 收集会话的关联数据项：`<sid>/` 目录（子代理记录等）与 `<sid>.*` 附属文件
/// （`file-rollback.ndjson`、`acp-session.json` 等），不包含主正文 `<sid>.jsonl`。
fn session_sidecars(old_dir: &Path, session_id: &str) -> Vec<(String, PathBuf)> {
    let body_name = format!("{session_id}.jsonl");
    let prefix = format!("{session_id}.");
    let Ok(entries) = std::fs::read_dir(old_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let matches_session =
            name == session_id || (name.starts_with(&prefix) && name != body_name);
        if !matches_session {
            continue;
        }
        let path = entry.path();
        if !path.is_file() && !path.is_dir() {
            continue;
        }
        out.push((name, path));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// 数据库补偿回滚：把所有已更新会话的 cwd 恢复为修改前的值。
fn revert_db_cwds(db: &Path, items: &[RepairItem]) -> Result<(), String> {
    let mut conn = Connection::open(db)
        .map(with_busy_timeout)
        .map_err(|e| format!("打开数据库失败：{e}"))?;
    let tx = conn
        .transaction()
        .map_err(|e| format!("开启回滚事务失败：{e}"))?;
    {
        let mut stmt = tx
            .prepare("UPDATE sessions SET cwd = ?1 WHERE id = ?2 AND deleted_at IS NULL")
            .map_err(|e| format!("准备回滚语句失败：{e}"))?;
        for item in items {
            stmt.execute(rusqlite::params![item.old_cwd, item.session_id])
                .map_err(|e| format!("回滚会话 {} 失败：{e}", item.session_id))?;
        }
    }
    tx.commit().map_err(|e| format!("提交回滚事务失败：{e}"))
}

/// 修复中途失败后的补偿：回移正文 + 回滚数据库，返回带准确结果的错误文案。
fn rollback_after_failure(
    db: &Path,
    items: &[RepairItem],
    moved: &[(PathBuf, PathBuf)],
    err: String,
    backup: &Path,
) -> String {
    let mut problems: Vec<String> = Vec::new();
    for (from, to) in moved.iter().rev() {
        if let Err(e) = move_path(to, from) {
            problems.push(format!(
                "回移正文失败 {} -> {}：{e}",
                to.display(),
                from.display()
            ));
        }
    }
    if let Err(e) = revert_db_cwds(db, items) {
        problems.push(format!("数据库回滚失败：{e}"));
    }
    if problems.is_empty() {
        format!(
            "{err}；已回滚：数据库恢复原 cwd，已迁移正文已移回原目录。备份保留于 {}",
            backup.display()
        )
    } else {
        format!(
            "{err}；回滚未完全成功：{}；备份位于 {}",
            problems.join("；"),
            backup.display()
        )
    }
}

/// 可注入数据根与备份目录的修复实现：生产传 `variant.data_root()` / `store_dir()`，测试传临时目录。
fn apply_repair_in(
    data_root: &Path,
    backup_base: &Path,
    variant: WbVariant,
    overrides: &[CwdOverride],
    uid: Option<&str>,
) -> Result<RepairResult, String> {
    let db = data_root.join("workbuddy.db");
    if !db.is_file() {
        return Err(format!("未找到会话数据库：{}", db.display()));
    }
    let uid = uid.map(str::trim).filter(|u| !u.is_empty());

    // 自动检测结果作为基线；显式 overrides 优先，且**独立于检测结果生效**——
    // 这样即使用户连 spaces 都没改（自动检测认为一致），手动映射依然可以执行。
    // 覆盖表中 `new_cwd` 为空的条目在显式阶段被跳过，同时因命中 `override_map`
    // 而不再进入自动检测基线，即「显式跳过该会话」。
    let report = detect_issues_in(data_root, variant, uid)?;
    let override_map: BTreeMap<&str, &str> = overrides
        .iter()
        .map(|o| (o.session_id.as_str(), o.new_cwd.as_str()))
        .collect();

    let mut items: Vec<RepairItem> = Vec::new();
    {
        // 复用同一只读连接读取所有覆盖项的实时 cwd；传 uid 时额外校验归属，
        // 避免手工输入别人的 sessionId 造成跨账号误改。
        let conn =
            open_db(&db, true).ok_or_else(|| format!("无法打开会话数据库：{}", db.display()))?;
        // 1) 显式覆盖项：无论自动检测是否命中都执行。
        for o in overrides {
            let target = o.new_cwd.trim();
            if target.is_empty() {
                continue;
            }
            let found = if let Some(uid) = uid {
                conn.query_row(
                    "SELECT cwd FROM sessions WHERE id = ?1 AND user_id = ?2 AND deleted_at IS NULL",
                    rusqlite::params![o.session_id, uid],
                    |row| row.get::<_, Option<String>>(0),
                )
            } else {
                conn.query_row(
                    "SELECT cwd FROM sessions WHERE id = ?1 AND deleted_at IS NULL",
                    [&o.session_id],
                    |row| row.get::<_, Option<String>>(0),
                )
            };
            if let Some(old) = found.ok().flatten() {
                if same_dir(&old, target) {
                    continue;
                }
                items.push(RepairItem {
                    session_id: o.session_id.clone(),
                    old_cwd: old,
                    new_cwd: target.to_string(),
                });
            }
        }
    }
    // 2) 自动检测命中且未被覆盖的条目。
    for issue in report.issues {
        if override_map.contains_key(issue.session_id.as_str()) {
            continue;
        }
        let Some(target) = issue.new_cwd.as_deref() else {
            continue;
        };
        if target.trim().is_empty() || same_dir(&issue.old_cwd, target) {
            continue;
        }
        items.push(RepairItem {
            session_id: issue.session_id,
            old_cwd: issue.old_cwd,
            new_cwd: target.to_string(),
        });
    }
    items.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    items.dedup_by(|a, b| a.session_id == b.session_id);
    if items.is_empty() {
        return Err("没有需要修复的会话（目标目录为空或与当前相同）".to_string());
    }

    // 目标目录校验：不存在或不是目录直接拒绝，确保后续循环与迁移前提成立。
    let invalid_targets: Vec<String> = items
        .iter()
        .filter(|item| !Path::new(item.new_cwd.trim()).is_dir())
        .map(|item| format!("{} -> {}", item.session_id, item.new_cwd))
        .collect();
    if !invalid_targets.is_empty() {
        return Err(format!(
            "目标目录不存在或不是目录：{}",
            invalid_targets.join("；")
        ));
    }

    // 1) 备份：失败则零写入。
    let backup = backup_db(backup_base, &db)?;

    // 2) 数据库事务更新。
    {
        let mut conn = Connection::open(&db)
            .map(with_busy_timeout)
            .map_err(|e| format!("打开数据库失败：{e}"))?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("开启事务失败：{e}"))?;
        {
            let mut stmt = tx
                .prepare("UPDATE sessions SET cwd = ?1 WHERE id = ?2 AND deleted_at IS NULL")
                .map_err(|e| format!("准备更新语句失败：{e}"))?;
            for item in &items {
                stmt.execute(rusqlite::params![item.new_cwd, item.session_id])
                    .map_err(|e| format!("更新会话 {} 失败：{e}", item.session_id))?;
            }
        }
        tx.commit().map_err(|e| format!("提交事务失败：{e}"))?;
    }

    // 3) 正文与关联数据迁移：记录已迁移项，失败时回移并补偿回滚数据库。
    let projects = data_root.join("projects");
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut bodies_moved = 0usize;
    let mut bodies_skipped = 0usize;
    let mut sidecars_moved = 0usize;
    let mut sidecars_skipped = 0usize;
    let mut skipped_notes: Vec<String> = Vec::new();
    let move_result = (|| -> Result<(), String> {
        for item in &items {
            let Some(old_dir) = find_body_dir(&projects, &item.old_cwd) else {
                continue;
            };
            let new_dir = projects.join(canonical_workspace_slug(&item.new_cwd));

            // 主正文 <sid>.jsonl
            let body = old_dir.join(format!("{}.jsonl", item.session_id));
            if body.is_file() {
                ensure_dir(&new_dir)?;
                let dest = new_dir.join(format!("{}.jsonl", item.session_id));
                if dest.exists() {
                    // 目标已有同名正文：不覆盖，避免丢失数据；记入恢复清单交由人工处理。
                    bodies_skipped += 1;
                    skipped_notes.push(format!(
                        "{}: 正文未迁移（目标已存在同名文件）：{}",
                        item.session_id,
                        dest.display()
                    ));
                } else {
                    move_path(&body, &dest)
                        .map_err(|e| format!("迁移会话 {} 正文失败：{e}", item.session_id))?;
                    moved.push((body, dest));
                    bodies_moved += 1;
                }
            }

            // 关联数据：<sid>/ 子代理目录与 <sid>.* 附属文件（rollback / acp 等）。
            for (name, src) in session_sidecars(&old_dir, &item.session_id) {
                ensure_dir(&new_dir)?;
                let dest = new_dir.join(&name);
                if dest.exists() {
                    sidecars_skipped += 1;
                    skipped_notes.push(format!(
                        "{}: 关联数据未迁移（目标已存在同名项）：{}",
                        item.session_id,
                        dest.display()
                    ));
                    continue;
                }
                move_path(&src, &dest)
                    .map_err(|e| format!("迁移会话 {} 关联数据失败：{e}", item.session_id))?;
                moved.push((src, dest));
                sidecars_moved += 1;
            }
        }
        Ok(())
    })();
    if let Err(err) = move_result {
        return Err(rollback_after_failure(&db, &items, &moved, err, &backup));
    }

    // 4) 侧边栏快照：跨所有 uid 目录，只改命中会话的 space.name。
    // 写入失败时函数内部已恢复此前写入的快照文件。
    let (snapshots_updated, snapshot_files_updated) = match update_snapshots(data_root, &items) {
        Ok(v) => v,
        Err(err) => return Err(rollback_after_failure(&db, &items, &moved, err, &backup)),
    };

    let mut restore_notes = vec![
        format!("数据库备份：{}", backup.display()),
        "如需回退：关闭 WorkBuddy 后用备份覆盖 workbuddy.db，并把正文与关联数据移回原工作区目录"
            .to_string(),
    ];
    restore_notes.extend(skipped_notes);
    for item in &items {
        restore_notes.push(format!(
            "{}: {} -> {}",
            item.session_id, item.old_cwd, item.new_cwd
        ));
    }

    Ok(RepairResult {
        variant: variant.as_str().to_string(),
        db_backup: backup.to_string_lossy().into_owned(),
        sessions_updated: items.len(),
        bodies_moved,
        bodies_skipped,
        sidecars_moved,
        sidecars_skipped,
        snapshots_updated,
        snapshot_files_updated,
        restore_notes,
    })
}

/// 带客户端生命周期守护的修复：确认后关闭 WorkBuddy → 修复 → 重新启动。
///
/// - 修复前客户端未运行：直接修复，不做关闭/启动，closed/restarted 均为 false。
/// - 修复前客户端在运行：先优雅关闭（超时强杀）并确认进程消失，再修复，最后重启。
/// - 修复失败时仍尝试把已关闭的客户端开回去，避免用户环境停留在关闭状态。
/// - 重启失败不吞掉修复结果：修复本身成功则正常返回并带 restart_error，交由界面提示手工启动。
pub fn apply_repair_with_restart(
    variant: WbVariant,
    overrides: &[CwdOverride],
    uid: Option<&str>,
) -> Result<RepairWithRestartResult, String> {
    let was_running = process::is_workbuddy_running(variant);
    let mut closed = false;
    if was_running {
        process::close_workbuddy(variant, 20)?;
        closed = true;
    }

    let repair = apply_repair_for_user(variant, overrides, uid);

    // 无论修复成功与否，只要关过客户端就尝试恢复现场。
    let (restarted, restart_error) = if closed {
        match process::launch_workbuddy(variant, None) {
            Ok(()) => (true, None),
            Err(err) => (false, Some(err)),
        }
    } else {
        (false, None)
    };

    let repair = match repair {
        Ok(repair) => repair,
        Err(err) => {
            let suffix = if closed {
                if restarted {
                    "；WorkBuddy 已重新启动"
                } else {
                    "；WorkBuddy 重新启动失败，请手动打开"
                }
            } else {
                ""
            };
            return Err(format!("{err}{suffix}"));
        }
    };

    Ok(RepairWithRestartResult {
        repair,
        was_running,
        closed,
        restarted,
        restart_error,
    })
}

/// 待写入的快照文件：写前暂存原文，写阶段失败时用于回滚已写入文件。
struct PendingSnapshot {
    path: PathBuf,
    original: String,
    new_text: String,
}

/// 更新所有 uid 目录下的 sidebar-list-snapshot.json，只改命中会话的 space.name。
/// 返回（更新条目数，更新的文件数）。
///
/// 两阶段执行：先只读解析全部目标文件并生成新文本（任一读取/解析失败零写入），
/// 再逐个落盘；落盘失败时把此前已写入的文件恢复为原文。
fn update_snapshots(
    data_root: &Path,
    items: &[RepairItem],
) -> Result<(usize, Vec<String>), String> {
    let targets: BTreeMap<&str, &str> = items
        .iter()
        .map(|i| (i.session_id.as_str(), i.new_cwd.as_str()))
        .collect();
    let mut entries_updated = 0usize;
    let mut pending: Vec<PendingSnapshot> = Vec::new();

    let dirs = std::fs::read_dir(data_root).map_err(|e| format!("读取数据根失败：{e}"))?;
    for dir in dirs.flatten() {
        if !dir.path().is_dir() {
            continue;
        }
        let snapshot = dir.path().join("sidebar-list-snapshot.json");
        if !snapshot.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&snapshot).map_err(|e| format!("读取快照失败：{e}"))?;
        let mut json: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("解析快照失败：{e}"))?;
        let mut changed = false;
        let mut file_entries = 0usize;
        if let Some(list) = json.get_mut("items").and_then(|v| v.as_array_mut()) {
            for entry in list.iter_mut() {
                let Some(id) = entry.get("id").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(new_cwd) = targets.get(id) else {
                    continue;
                };
                if let Some(space) = entry.get_mut("space") {
                    if space.get("type").and_then(|v| v.as_str()) != Some("local") {
                        continue;
                    }
                    if space.get("name").and_then(|v| v.as_str()) == Some(*new_cwd) {
                        continue;
                    }
                    space["name"] = serde_json::Value::String((*new_cwd).to_string());
                    changed = true;
                    file_entries += 1;
                }
            }
        }
        if changed {
            let new_text =
                serde_json::to_string(&json).map_err(|e| format!("序列化快照失败：{e}"))?;
            entries_updated += file_entries;
            pending.push(PendingSnapshot {
                path: snapshot,
                original: text,
                new_text,
            });
        }
    }

    let mut files_updated: Vec<String> = Vec::with_capacity(pending.len());
    for (idx, item) in pending.iter().enumerate() {
        if let Err(e) = durable_write_str(&item.path, &item.new_text) {
            let mut restore_errors: Vec<String> = Vec::new();
            for done in pending[..idx].iter().rev() {
                if let Err(re) = durable_write_str(&done.path, &done.original) {
                    restore_errors.push(format!("{}：{re}", done.path.display()));
                }
            }
            let suffix = if restore_errors.is_empty() {
                "已恢复此前写入的快照文件".to_string()
            } else {
                format!("恢复已写入快照失败：{}", restore_errors.join("；"))
            };
            return Err(format!(
                "写入快照失败（{}）：{e}；{suffix}",
                item.path.display()
            ));
        }
        files_updated.push(item.path.to_string_lossy().into_owned());
    }
    Ok((entries_updated, files_updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("wb-cwd-repair-{}-{label}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn create_db(root: &Path) -> Connection {
        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE spaces (id TEXT PRIMARY KEY, name TEXT, primary_folder_path TEXT, create_folder_path TEXT, deleted_at INTEGER);
             CREATE TABLE space_folders (space_id TEXT, path TEXT);
             CREATE TABLE workspaces (path TEXT, last_opened_at INTEGER);
             CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT, cwd TEXT, space_id TEXT, is_playground INTEGER DEFAULT 0, user_id TEXT, deleted_at INTEGER);",
        )
        .unwrap();
        conn
    }

    fn dir_str(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    /// 构造与生产一致的正文目录：`{root}/projects/{工作区目录名(cwd)}`。
    fn body_dir(root: &Path, cwd: &str) -> PathBuf {
        root.join("projects").join(canonical_workspace_slug(cwd))
    }

    fn store_root(root: &Path) -> PathBuf {
        root.join("store")
    }

    #[test]
    fn cwd_status_for_classifies_missing_abnormal_and_normal() {
        let root = temp_root("cwd-status");
        let existing = root.join("exists");
        std::fs::create_dir_all(&existing).unwrap();
        let gone = root.join("gone"); // 不创建：模拟目录已搬走

        let space = SpaceInfo {
            id: "s1".to_string(),
            name: "DemoApp".to_string(),
            primary_folder: Some(dir_str(&existing)),
            create_folder: None,
        };
        let spaces: Vec<SpaceInfo> = vec![space];
        let spaces_by_id: BTreeMap<&str, &SpaceInfo> =
            spaces.iter().map(|s| (s.id.as_str(), s)).collect();
        let folders = BTreeMap::new();
        let recent: Vec<String> = Vec::new();

        // 任务无目录语义 → normal；cwd 空 → missing。
        assert_eq!(
            status_for("", Some("s1"), true, &spaces_by_id, &folders, &recent),
            CwdStatus::Normal
        );
        assert_eq!(
            status_for("", Some("s1"), false, &spaces_by_id, &folders, &recent),
            CwdStatus::Missing
        );
        // cwd 与空间目录一致且存在 → normal。
        assert_eq!(
            status_for(
                &dir_str(&existing),
                Some("s1"),
                false,
                &spaces_by_id,
                &folders,
                &recent
            ),
            CwdStatus::Normal
        );
        // cwd 与空间目录不一致 → abnormal。
        assert_eq!(
            status_for(
                &dir_str(&gone),
                Some("s1"),
                false,
                &spaces_by_id,
                &folders,
                &recent
            ),
            CwdStatus::Abnormal
        );
        // 无空间归属：目录存在即 normal（不误判为需迁移）。
        assert_eq!(
            status_for(
                &dir_str(&existing),
                None,
                false,
                &spaces_by_id,
                &folders,
                &recent
            ),
            CwdStatus::Normal
        );
        // 无空间归属但目录已不存在 → abnormal。
        assert_eq!(
            status_for(
                &dir_str(&gone),
                None,
                false,
                &spaces_by_id,
                &folders,
                &recent
            ),
            CwdStatus::Abnormal
        );
    }

    #[test]
    fn issue_for_session_covers_missing_gone_and_mismatch() {
        let root = temp_root("issue-for-session");
        let exists = root.join("exists");
        std::fs::create_dir_all(&exists).unwrap();
        let gone = root.join("gone"); // 不存在：模拟目录已搬走/删除
        let exists_str = dir_str(&exists);
        let gone_str = dir_str(&gone);

        // 空间目标目录仍指向那个已不存在的旧路径（模拟空间目录迁移场景）。
        let space = SpaceInfo {
            id: "s1".to_string(),
            name: "DemoSpace".to_string(),
            primary_folder: Some(gone_str.clone()),
            create_folder: None,
        };
        let spaces: Vec<SpaceInfo> = vec![space];
        let spaces_by_id: BTreeMap<&str, &SpaceInfo> =
            spaces.iter().map(|s| (s.id.as_str(), s)).collect();
        let folders = BTreeMap::new();
        let recent: Vec<String> = Vec::new();

        // 1) 目录失效：cwd 与空间目录一致，但都在磁盘上不存在 → 仍要报，且无自动目标。
        let issue = issue_for_session(
            &gone_str,
            Some("s1"),
            false,
            &spaces_by_id,
            &folders,
            &recent,
        )
        .expect("目录已不存在应判为待修复");
        assert_eq!(issue.0, None, "失效但无可靠新目录时让用户手工指定");
        assert_eq!(issue.1, CwdSource::Unknown);
        assert_eq!(issue.2, "none");

        // 2) 缺目录：cwd 为空 → 要报，交给用户指定。
        let issue = issue_for_session("", Some("s1"), false, &spaces_by_id, &folders, &recent)
            .expect("缺目录应判为待修复");
        assert_eq!(issue.0, None);

        // 3) 目录不匹配：空间目录已改到存在的目录，cwd 仍挂旧路径 → 报，自动采用空间目录。
        let space_moved = SpaceInfo {
            id: "s2".to_string(),
            name: "Moved".to_string(),
            primary_folder: Some(exists_str.clone()),
            create_folder: None,
        };
        let spaces2: Vec<SpaceInfo> = vec![space_moved];
        let by2: BTreeMap<&str, &SpaceInfo> = spaces2.iter().map(|s| (s.id.as_str(), s)).collect();
        let issue = issue_for_session(&gone_str, Some("s2"), false, &by2, &folders, &recent)
            .expect("目录不匹配应判为待修复");
        assert_eq!(issue.0, Some(exists_str.clone()));
        assert_eq!(issue.1, CwdSource::SpacePrimaryFolder);

        // 4) 正常：cwd 存在且与空间目录一致 → 不报。
        assert!(
            issue_for_session(&exists_str, Some("s2"), false, &by2, &folders, &recent).is_none()
        );

        // 5) 任务会话无目录语义：即使目录不存在也跳过。
        assert!(issue_for_session(
            &gone_str,
            Some("s1"),
            true,
            &spaces_by_id,
            &folders,
            &recent
        )
        .is_none());
    }

    #[test]
    fn repair_with_restart_result_serializes_flat() {
        let result = RepairWithRestartResult {
            repair: RepairResult {
                variant: "cn".into(),
                db_backup: "/tmp/db".into(),
                sessions_updated: 2,
                bodies_moved: 1,
                bodies_skipped: 0,
                sidecars_moved: 0,
                sidecars_skipped: 0,
                snapshots_updated: 3,
                snapshot_files_updated: vec![],
                restore_notes: vec![],
            },
            was_running: true,
            closed: true,
            restarted: true,
            restart_error: None,
        };
        let json = serde_json::to_value(&result).unwrap();
        // 修复明细扁平展开，前端可直接读 top-level sessionsUpdated 等字段。
        assert_eq!(json["sessionsUpdated"], 2);
        assert_eq!(json["dbBackup"], "/tmp/db");
        assert_eq!(json["bodiesSkipped"], 0);
        assert!(json.get("repair").is_none());
        assert_eq!(json["wasRunning"], true);
        assert_eq!(json["closed"], true);
        assert_eq!(json["restarted"], true);
        assert!(json["restartError"].is_null());
    }

    #[test]
    fn normalize_path_unifies_separators_and_drive_case() {
        assert_eq!(normalize_path("D:\\projects\\A\\"), "d:/projects/A");
        assert_eq!(normalize_path("D:/projects/A"), "d:/projects/A");
        assert_eq!(normalize_path("C:/Users/x"), "c:/Users/x");
        assert_eq!(normalize_path("/home/user/"), "/home/user");
    }

    #[test]
    fn workspace_slug_matches_client_encoding() {
        // 与客户端 compressWorkspacePathName 一致：保留大小写、空格与 Unicode，
        // `/`、`\`、`:` 转 `-`，折叠连续 `-` 并去除两端 `-`。
        assert_eq!(
            workspace_slug("D:/projects/DemoSpace"),
            "D-projects-DemoSpace"
        );
        assert_eq!(workspace_slug(r"D:\projects\DemoApp"), "D-projects-DemoApp");
        assert_eq!(
            workspace_slug("/Users/alice/DemoApp"),
            "Users-alice-DemoApp"
        );
        assert_eq!(
            workspace_slug("/Users/alice/My Project/"),
            "Users-alice-My Project"
        );
        assert_eq!(
            workspace_slug("/Users/alice/我的项目"),
            "Users-alice-我的项目"
        );
        assert_eq!(
            workspace_slug("/Users/alice/--foo--/bar"),
            "Users-alice-foo-bar"
        );
        assert_eq!(
            workspace_slug("/Users/alice/.config/app"),
            "Users-alice-.config-app"
        );
        assert_eq!(workspace_slug(""), "");
    }

    #[test]
    fn workspace_slug_truncates_long_paths_with_djb2_suffix() {
        let long_ascii = format!("/Users/alice/{}/", "a".repeat(260));
        assert_eq!(
            workspace_slug(&long_ascii),
            format!("Users-alice-{}-18bfcth", "a".repeat(168))
        );

        // 多字节字符必须按完整码点截断：180 字节 = "Users-alice-" + 56 个「项」。
        let long_cjk = format!("/Users/alice/{}", "项".repeat(90));
        assert_eq!(
            workspace_slug(&long_cjk),
            format!("Users-alice-{}-1ysfrr9", "项".repeat(56))
        );
    }

    #[test]
    fn workspace_slug_candidates_prefer_realpath_without_windows_prefix() {
        let root = temp_root("slug-candidates");
        let dir = root.join("Demo App");
        std::fs::create_dir_all(&dir).unwrap();
        let raw = dir_str(&dir);
        let canonical = canonicalize_plain(&raw).expect("临时目录应可解析规范路径");
        let canonical_slug = workspace_slug(&canonical);
        let raw_slug = workspace_slug(&raw);
        let slugs = workspace_slug_candidates(&raw);
        assert!(!slugs.is_empty(), "候选目录名不应为空: {slugs:?}");
        assert_eq!(
            slugs[0], canonical_slug,
            "首选候选应来自 realpath 规范路径: {slugs:?}"
        );
        assert!(slugs[0].ends_with("-Demo App"), "{slugs:?}");
        if raw_slug == canonical_slug {
            assert_eq!(
                slugs,
                vec![canonical_slug],
                "原始路径与规范路径编码相同时不应重复: {slugs:?}"
            );
        } else {
            // Windows 8.3 短路径或 macOS `/var` 符号链接会让原始路径与规范路径不同；
            // 此时两者都保留为候选，规范路径优先。
            assert_eq!(
                slugs,
                vec![canonical_slug, raw_slug],
                "原始路径应作为 legacy 候选保留: {slugs:?}"
            );
        }
        assert!(
            slugs.iter().all(|slug| !slug.contains('?')),
            "不得夹带 Windows \\\\?\\ 前缀: {slugs:?}"
        );
    }

    #[test]
    fn find_body_dir_uses_client_encoding_for_unix_paths() {
        let root = temp_root("find-body-unix");
        let projects = root.join("projects");
        let expected = projects.join("Users-alice-DemoApp");
        std::fs::create_dir_all(&expected).unwrap();
        std::fs::write(expected.join("s.jsonl"), b"{}").unwrap();
        // 路径在本机不存在时按原始字符串编码，不得生成带前导 `-` 的目录名。
        assert_eq!(
            find_body_dir(&projects, "/Users/alice/DemoApp"),
            Some(expected)
        );
    }

    #[test]
    fn dir_name_matches_handles_nfc_nfd_equivalence() {
        let nfc = "Users-alice-caf\u{00e9}";
        let nfd = "Users-alice-cafe\u{0301}";
        assert!(dir_name_matches(nfc, nfd, false, true));
        assert!(dir_name_matches(nfc, nfd, true, true));
        assert!(!dir_name_matches(nfc, nfd, false, false));
        assert!(!dir_name_matches(nfc, nfd, true, false));
        assert!(dir_name_matches(
            "Users-alice-Cafe\u{0301}",
            nfc,
            true,
            true
        ));
        assert!(!dir_name_matches(
            "Users-alice-Cafe\u{0301}",
            nfc,
            false,
            true
        ));
    }

    #[test]
    fn find_dir_by_slugs_handles_decomposed_directory_name() {
        let root = temp_root("find-body-nfc");
        let projects = root.join("projects");
        let expected = projects.join("Users-alice-cafe\u{0301}");
        std::fs::create_dir_all(&expected).unwrap();
        let nfc_slug = vec!["Users-alice-caf\u{00e9}".to_string()];
        // macOS 上 APFS 目录名可能为 NFD，而数据库 cwd 为 NFC；启用归一化回退后才能命中。
        assert_eq!(
            find_dir_by_slugs(&projects, &nfc_slug, true, true),
            Some(expected)
        );
        assert_eq!(find_dir_by_slugs(&projects, &nfc_slug, false, false), None);
    }

    #[test]
    fn same_dir_handles_nfc_nfd_equivalence_on_macos() {
        let nfc = "/Users/alice/caf\u{00e9}";
        let nfd = "/Users/alice/cafe\u{0301}";
        assert_eq!(same_dir(nfc, nfd), cfg!(target_os = "macos"));
        assert!(same_dir(nfc, nfc));
    }

    #[test]
    fn same_dir_matches_platform_case_semantics() {
        // Windows 盘符路径始终按大小写不敏感比较（兼容历史数据与跨平台库）。
        assert!(same_dir("D:/projects/Alpha", "d:\\projects\\alpha"));
        assert!(!same_dir("D:/projects/A", "d:/projects/B"));
        if cfg!(any(windows, target_os = "macos")) {
            assert!(same_dir("/Users/Demo/Repo", "/users/demo/repo"));
        } else {
            // 大小写敏感的 Linux：不同大小写视为不同目录。
            assert!(!same_dir("/home/Demo", "/home/demo"));
            assert!(same_dir("/home/demo", "/home/demo/"));
        }
    }

    #[test]
    fn target_for_space_prefers_primary_then_folder() {
        let space = SpaceInfo {
            id: "s1".to_string(),
            name: "DemoApp".to_string(),
            primary_folder: Some("E:/new".to_string()),
            create_folder: None,
        };
        let folders = BTreeMap::new();
        let recent = vec!["E:/other".to_string()];
        assert_eq!(
            target_for_space(&space, &folders, &recent),
            Some(("E:/new", CwdSource::SpacePrimaryFolder))
        );

        let space2 = SpaceInfo {
            primary_folder: None,
            ..space.clone()
        };
        let mut folders2 = BTreeMap::new();
        folders2.insert("s1".to_string(), vec!["E:/folder".to_string()]);
        assert_eq!(
            target_for_space(&space2, &folders2, &recent),
            Some(("E:/folder", CwdSource::SpaceFolder))
        );
    }

    #[test]
    fn space_target_candidates_collects_all_folders_and_dedups() {
        let space = SpaceInfo {
            id: "s1".to_string(),
            name: "DemoApp".to_string(),
            primary_folder: Some("E:/primary".to_string()),
            create_folder: Some("E:/create".to_string()),
        };
        let mut folders = BTreeMap::new();
        folders.insert(
            "s1".to_string(),
            vec![
                "E:/folder-a".to_string(),
                "e:\\primary\\".to_string(), // 与 primary 同一目录（大小写/分隔符差异）→ 去重
                "E:/folder-b".to_string(),
            ],
        );
        let recent = vec!["E:/recent/DemoApp".to_string()];
        assert_eq!(
            space_target_candidates(&space, &folders, &recent),
            vec![
                ("E:/primary", CwdSource::SpacePrimaryFolder),
                ("E:/create", CwdSource::SpacePrimaryFolder),
                ("E:/folder-a", CwdSource::SpaceFolder),
                ("E:/folder-b", CwdSource::SpaceFolder),
            ],
            "显式目录按 primary > create > space_folders 全部纳入并去重，recent 不参与"
        );

        // 显式目录全空时，才用空间名匹配的最近 workspace 兜底。
        let bare = SpaceInfo {
            id: "s2".to_string(),
            name: "DemoApp".to_string(),
            primary_folder: Some("  ".to_string()),
            create_folder: None,
        };
        assert_eq!(
            space_target_candidates(&bare, &folders, &recent),
            vec![("E:/recent/DemoApp", CwdSource::RecentWorkspace)]
        );
    }

    #[test]
    fn issue_for_session_uses_space_directory_set() {
        let root = temp_root("issue-set");
        let primary = root.join("primary");
        let folder = root.join("folder");
        let outside = root.join("outside");
        let gone = root.join("gone");
        for d in [&primary, &folder, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let primary_str = dir_str(&primary);
        let folder_str = dir_str(&folder);
        let outside_str = dir_str(&outside);
        let gone_str = dir_str(&gone);

        let spaces = [SpaceInfo {
            id: "s1".to_string(),
            name: "DemoApp".to_string(),
            primary_folder: Some(primary_str.clone()),
            create_folder: None,
        }];
        let by_id: BTreeMap<&str, &SpaceInfo> = spaces.iter().map(|s| (s.id.as_str(), s)).collect();
        let mut folders = BTreeMap::new();
        folders.insert("s1".to_string(), vec![folder_str.clone()]);
        let recent: Vec<String> = Vec::new();

        // cwd 命中空间第二个文件夹（非 primary）：属于集合内 → 正常。
        assert!(
            issue_for_session(&folder_str, Some("s1"), false, &by_id, &folders, &recent).is_none()
        );

        // cwd 不在集合内且存在 → 不匹配，建议优先级最高的可用目录（primary）。
        let issue = issue_for_session(&outside_str, Some("s1"), false, &by_id, &folders, &recent)
            .expect("集合外目录应判为不匹配");
        assert_eq!(issue.0, Some(primary_str.clone()));
        assert_eq!(issue.1, CwdSource::SpacePrimaryFolder);

        // 空间目录全部失效（陈旧配置），cwd 本身可用 → 不误报。
        let stale_spaces = [SpaceInfo {
            id: "s2".to_string(),
            name: "Stale".to_string(),
            primary_folder: Some(gone_str.clone()),
            create_folder: None,
        }];
        let stale_by_id: BTreeMap<&str, &SpaceInfo> =
            stale_spaces.iter().map(|s| (s.id.as_str(), s)).collect();
        assert!(issue_for_session(
            &outside_str,
            Some("s2"),
            false,
            &stale_by_id,
            &folders,
            &recent
        )
        .is_none());

        // primary 失效但 create 目录可用 → 仍发现不匹配，并建议可用的 create 目录。
        let create_spaces = [SpaceInfo {
            id: "s3".to_string(),
            name: "CreateOk".to_string(),
            primary_folder: Some(gone_str.clone()),
            create_folder: Some(folder_str.clone()),
        }];
        let create_by_id: BTreeMap<&str, &SpaceInfo> =
            create_spaces.iter().map(|s| (s.id.as_str(), s)).collect();
        let issue = issue_for_session(
            &outside_str,
            Some("s3"),
            false,
            &create_by_id,
            &folders,
            &recent,
        )
        .expect("存在可用空间目录时应报不匹配");
        assert_eq!(issue.0, Some(folder_str.clone()));
        assert_eq!(issue.1, CwdSource::SpacePrimaryFolder);
    }

    #[test]
    fn cwd_status_for_uses_space_directory_set() {
        let root = temp_root("cwd-status-set");
        let primary = root.join("primary");
        let folder = root.join("folder");
        let outside = root.join("outside");
        let gone = root.join("gone");
        for d in [&primary, &folder, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let primary_str = dir_str(&primary);
        let folder_str = dir_str(&folder);
        let outside_str = dir_str(&outside);
        let gone_str = dir_str(&gone);

        let spaces = [
            SpaceInfo {
                id: "s1".to_string(),
                name: "DemoApp".to_string(),
                primary_folder: Some(primary_str.clone()),
                create_folder: None,
            },
            SpaceInfo {
                id: "s2".to_string(),
                name: "Stale".to_string(),
                primary_folder: Some(gone_str.clone()),
                create_folder: None,
            },
        ];
        let by_id: BTreeMap<&str, &SpaceInfo> = spaces.iter().map(|s| (s.id.as_str(), s)).collect();
        let mut folders = BTreeMap::new();
        folders.insert("s1".to_string(), vec![folder_str.clone()]);
        let recent: Vec<String> = Vec::new();

        // 命中空间目录集合中的任一目录 → normal；集合外且集合有可用目录 → abnormal。
        assert_eq!(
            status_for(&folder_str, Some("s1"), false, &by_id, &folders, &recent),
            CwdStatus::Normal
        );
        assert_eq!(
            status_for(&outside_str, Some("s1"), false, &by_id, &folders, &recent),
            CwdStatus::Abnormal
        );
        // 空间目录陈旧且全部失效，但会话目录可用 → normal（不误报）。
        assert_eq!(
            status_for(&outside_str, Some("s2"), false, &by_id, &folders, &recent),
            CwdStatus::Normal
        );
    }

    #[test]
    fn cwd_classifier_uses_space_directory_set() {
        let root = temp_root("classifier-set");
        let primary = root.join("primary");
        let folder = root.join("folder");
        let outside = root.join("outside");
        let gone = root.join("gone");
        for d in [&primary, &folder, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let primary_str = dir_str(&primary);
        let folder_str = dir_str(&folder);
        let outside_str = dir_str(&outside);
        let gone_str = dir_str(&gone);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![primary_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO space_folders VALUES ('s1', ?1)",
            rusqlite::params![folder_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO spaces VALUES ('s2','Stale',?1,'',-1)",
            rusqlite::params![gone_str],
        )
        .unwrap();

        let mut classifier = CwdClassifier::load(&conn);
        assert_eq!(
            classifier.status_for(&folder_str, Some("s1"), false),
            CwdStatus::Normal
        );
        assert_eq!(
            classifier.status_for(&outside_str, Some("s1"), false),
            CwdStatus::Abnormal
        );
        assert_eq!(
            classifier.status_for(&outside_str, Some("s2"), false),
            CwdStatus::Normal
        );
    }

    #[test]
    fn find_by_old_cwd_falls_back_to_existing_space_folder() {
        let root = temp_root("find-folder");
        let old_dir = root.join("old");
        let folder = root.join("folder");
        let stale = root.join("stale-not-created");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let old_str = dir_str(&old_dir);
        let folder_str = dir_str(&folder);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','Moved',?1,'',-1)",
            rusqlite::params![dir_str(&stale)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO space_folders VALUES ('s1', ?1)",
            rusqlite::params![folder_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('s','旧会话',?1,'s1',NULL)",
            rusqlite::params![old_str],
        )
        .unwrap();
        drop(conn);

        let candidates = find_by_old_cwd_in(&root, &old_str, None).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].suggested_cwd.as_deref(),
            Some(folder_str.as_str())
        );
        assert_eq!(candidates[0].suggested_source, Some(CwdSource::SpaceFolder));
    }

    #[test]
    fn detect_issues_skips_consistent_sessions_and_reads_real_logic() {
        let root = temp_root("detect");
        let new_dir = root.join("new");
        std::fs::create_dir_all(&new_dir).unwrap();
        let new_str = dir_str(&new_dir);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![new_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('bad','旧会话','E:/old','s1',NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('ok','正常会话',?1,'s1',NULL)",
            rusqlite::params![new_str],
        )
        .unwrap();
        drop(conn);

        let report = detect_issues_in(&root, WbVariant::Cn, None).unwrap();
        assert_eq!(report.issue_count, 1);
        let issue = &report.issues[0];
        assert_eq!(issue.session_id, "bad");
        assert_eq!(issue.new_cwd.as_deref(), Some(new_str.as_str()));
        assert_eq!(issue.source, CwdSource::SpacePrimaryFolder);
        assert!(!issue.body_found);
        assert!(report.known_folders.contains(&new_str));
    }

    #[test]
    fn detect_issues_filters_by_uid_and_skips_playground() {
        let root = temp_root("uid-playground");
        let new_dir = root.join("new");
        std::fs::create_dir_all(&new_dir).unwrap();
        let new_str = dir_str(&new_dir);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![new_str],
        )
        .unwrap();
        // 该账号下目录不匹配的空间会话 → 命中。
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, is_playground, user_id, deleted_at) \
             VALUES ('a1','空间会话','E:/old','s1',0,'uid-a',NULL)",
            [],
        )
        .unwrap();
        // 任务会话无目录语义 → 跳过。
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, is_playground, user_id, deleted_at) \
             VALUES ('a2','任务会话','E:/old','s1',1,'uid-a',NULL)",
            [],
        )
        .unwrap();
        // 其他账号 → 不返回。
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, is_playground, user_id, deleted_at) \
             VALUES ('b1','他人会话','E:/old','s1',0,'uid-b',NULL)",
            [],
        )
        .unwrap();
        drop(conn);

        let report = detect_issues_in(&root, WbVariant::Cn, Some("uid-a")).unwrap();
        let ids: Vec<&str> = report
            .issues
            .iter()
            .map(|issue| issue.session_id.as_str())
            .collect();
        assert_eq!(ids, vec!["a1"]);
    }

    #[test]
    fn sessions_without_space_are_not_auto_bound() {
        let root = temp_root("nospace");
        let existing = root.join("legacy-existing");
        std::fs::create_dir_all(&existing).unwrap();
        let missing = root.join("legacy-missing"); // 不创建：模拟失效目录
        let conn = create_db(&root);
        conn.execute("INSERT INTO workspaces VALUES ('E:/recent', 999)", [])
            .unwrap();
        // 无 space_id 的历史会话：失效目录仍会提示修复，但绝不自动绑定到最近 workspace。
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('legacy','历史会话',?1,NULL,NULL)",
            rusqlite::params![dir_str(&missing)],
        )
        .unwrap();
        // 无 space_id 且目录存在 → 正常，不误报。
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('legacy-ok','历史会话2',?1,NULL,NULL)",
            rusqlite::params![dir_str(&existing)],
        )
        .unwrap();
        drop(conn);

        let report = detect_issues_in(&root, WbVariant::Cn, None).unwrap();
        assert_eq!(report.issue_count, 1, "仅失效目录被标记，存在的目录不误报");
        assert_eq!(report.issues[0].session_id, "legacy");
        assert_eq!(report.issues[0].new_cwd, None, "不能自动绑定最近 workspace");
        assert_eq!(report.issues[0].source, CwdSource::Unknown);
        assert_eq!(report.issues[0].confidence, "none");
    }

    #[test]
    fn find_by_old_cwd_suggests_existing_space_target() {
        let root = temp_root("find-suggest");
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        let stale_dir = root.join("stale-not-created");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        let old_str = dir_str(&old_dir);
        let new_str = dir_str(&new_dir);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','Moved',?1,'',-1)",
            rusqlite::params![new_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO spaces VALUES ('s2','Stale',?1,'',-1)",
            rusqlite::params![dir_str(&stale_dir)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('live','有建议',?1,'s1',NULL)",
            rusqlite::params![old_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('stale','目录不存在不预填',?1,'s2',NULL)",
            rusqlite::params![old_str],
        )
        .unwrap();
        drop(conn);

        let candidates = find_by_old_cwd_in(&root, &old_str, None).unwrap();
        assert_eq!(candidates.len(), 2);
        let live = candidates.iter().find(|c| c.session_id == "live").unwrap();
        assert_eq!(live.suggested_cwd.as_deref(), Some(new_str.as_str()));
        assert_eq!(live.suggested_source, Some(CwdSource::SpacePrimaryFolder));
        let stale = candidates.iter().find(|c| c.session_id == "stale").unwrap();
        assert_eq!(stale.suggested_cwd, None);
        assert_eq!(stale.suggested_source, None);
    }

    #[test]
    fn apply_repair_updates_db_and_creates_backup() {
        let root = temp_root("apply");
        let new_dir = root.join("new");
        std::fs::create_dir_all(&new_dir).unwrap();
        let new_str = dir_str(&new_dir);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![new_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('bad','旧会话','E:/old','s1',NULL)",
            [],
        )
        .unwrap();
        drop(conn);

        let result = apply_repair_in(&root, &store_root(&root), WbVariant::Cn, &[], None).unwrap();
        assert_eq!(result.sessions_updated, 1);
        assert_eq!(result.bodies_moved, 0);
        assert_eq!(result.bodies_skipped, 0);
        assert!(Path::new(&result.db_backup).is_file());

        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        let cwd: String = conn
            .query_row("SELECT cwd FROM sessions WHERE id='bad'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cwd, new_str);
    }

    #[test]
    fn override_applies_when_spaces_not_fixed() {
        let root = temp_root("manual");
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        let old_str = dir_str(&old_dir);
        let new_str = dir_str(&new_dir);
        let conn = create_db(&root);
        // 用户连 spaces 都没改：space 目录与 cwd 同为旧路径，自动检测认为一致。
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoSpace',?1,'',-1)",
            rusqlite::params![old_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('s','旧会话',?1,'s1',NULL)",
            rusqlite::params![old_str],
        )
        .unwrap();
        drop(conn);

        assert_eq!(
            detect_issues_in(&root, WbVariant::Cn, None)
                .unwrap()
                .issue_count,
            0
        );
        let overrides = vec![CwdOverride {
            session_id: "s".to_string(),
            new_cwd: new_str.clone(),
        }];
        let result =
            apply_repair_in(&root, &store_root(&root), WbVariant::Cn, &overrides, None).unwrap();
        assert_eq!(result.sessions_updated, 1);
        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        let cwd: String = conn
            .query_row("SELECT cwd FROM sessions WHERE id='s'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cwd, new_str);
    }

    #[test]
    fn apply_repair_moves_body_and_updates_snapshot() {
        let root = temp_root("full");
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        let old_str = dir_str(&old_dir);
        let new_str = dir_str(&new_dir);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![new_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('bad','旧会话',?1,'s1',NULL)",
            rusqlite::params![old_str],
        )
        .unwrap();
        drop(conn);

        let old_body_dir = body_dir(&root, &old_str);
        std::fs::create_dir_all(&old_body_dir).unwrap();
        std::fs::write(old_body_dir.join("bad.jsonl"), b"{}").unwrap();

        let uid_dir = root.join("uid-1");
        std::fs::create_dir_all(&uid_dir).unwrap();
        let snapshot = serde_json::json!({
            "version": 3,
            "items": [{"id": "bad", "space": {"type": "local", "name": old_str}}]
        });
        std::fs::write(
            uid_dir.join("sidebar-list-snapshot.json"),
            serde_json::to_string(&snapshot).unwrap(),
        )
        .unwrap();

        let result = apply_repair_in(&root, &store_root(&root), WbVariant::Cn, &[], None).unwrap();
        assert_eq!(result.bodies_moved, 1);
        assert_eq!(result.bodies_skipped, 0);
        assert_eq!(result.snapshots_updated, 1);
        assert!(body_dir(&root, &new_str).join("bad.jsonl").is_file());

        let snapshot: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(uid_dir.join("sidebar-list-snapshot.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            snapshot["items"][0]["space"]["name"].as_str(),
            Some(new_str.as_str())
        );
    }

    #[test]
    fn empty_override_excludes_detected_session_from_repair() {
        let root = temp_root("skip-explicit");
        let new_dir = root.join("new");
        std::fs::create_dir_all(&new_dir).unwrap();
        let new_str = dir_str(&new_dir);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![new_str],
        )
        .unwrap();
        for id in ["skip", "fix"] {
            conn.execute(
                "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
                 VALUES (?1, ?2, 'E:/old', 's1', NULL)",
                rusqlite::params![id, format!("会话-{id}")],
            )
            .unwrap();
        }
        drop(conn);

        // 自动检测应同时命中两条（cwd 与空间目录不一致且目录不存在）。
        let report = detect_issues_in(&root, WbVariant::Cn, None).unwrap();
        assert_eq!(report.issues.len(), 2);

        // 前端对「清空输入框」的行提交空目标：该会话被显式跳过，另一条仍按自动建议修复。
        let overrides = vec![CwdOverride {
            session_id: "skip".to_string(),
            new_cwd: "  ".to_string(),
        }];
        let result =
            apply_repair_in(&root, &store_root(&root), WbVariant::Cn, &overrides, None).unwrap();
        assert_eq!(result.sessions_updated, 1);

        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        let skipped: String = conn
            .query_row("SELECT cwd FROM sessions WHERE id='skip'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            skipped, "E:/old",
            "空目标覆盖项应跳过该会话，不得采纳自动建议"
        );
        let fixed: String = conn
            .query_row("SELECT cwd FROM sessions WHERE id='fix'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fixed, new_str);
    }

    #[test]
    fn all_overrides_empty_reports_nothing_to_repair_without_backup() {
        let root = temp_root("skip-all");
        let new_dir = root.join("new");
        std::fs::create_dir_all(&new_dir).unwrap();
        let new_str = dir_str(&new_dir);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![new_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('s','旧会话','E:/old','s1',NULL)",
            [],
        )
        .unwrap();
        drop(conn);

        let overrides = vec![CwdOverride {
            session_id: "s".to_string(),
            new_cwd: String::new(),
        }];
        let err = apply_repair_in(&root, &store_root(&root), WbVariant::Cn, &overrides, None)
            .unwrap_err();
        assert!(err.contains("没有需要修复的会话"), "err={err}");
        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        let cwd: String = conn
            .query_row("SELECT cwd FROM sessions WHERE id='s'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cwd, "E:/old");
        assert!(!store_root(&root).exists(), "全部跳过时不得产生备份");
    }

    #[test]
    fn user_override_wins_over_detected_target() {
        let root = temp_root("override");
        let new_dir = root.join("new");
        let chosen_dir = root.join("chosen");
        std::fs::create_dir_all(&new_dir).unwrap();
        std::fs::create_dir_all(&chosen_dir).unwrap();
        let new_str = dir_str(&new_dir);
        let chosen_str = dir_str(&chosen_dir);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![new_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('bad','旧会话','E:/old','s1',NULL)",
            [],
        )
        .unwrap();
        drop(conn);

        let overrides = vec![CwdOverride {
            session_id: "bad".to_string(),
            new_cwd: chosen_str.clone(),
        }];
        let result =
            apply_repair_in(&root, &store_root(&root), WbVariant::Cn, &overrides, None).unwrap();
        assert_eq!(result.sessions_updated, 1);
        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        let cwd: String = conn
            .query_row("SELECT cwd FROM sessions WHERE id='bad'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cwd, chosen_str);
    }

    #[test]
    fn override_missing_target_is_rejected_before_write() {
        let root = temp_root("missing-target");
        let old_dir = root.join("old");
        std::fs::create_dir_all(&old_dir).unwrap();
        let old_str = dir_str(&old_dir);
        let missing_str = dir_str(&root.join("not-created"));
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![old_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('s','旧会话',?1,'s1',NULL)",
            rusqlite::params![old_str],
        )
        .unwrap();
        drop(conn);

        let overrides = vec![CwdOverride {
            session_id: "s".to_string(),
            new_cwd: missing_str,
        }];
        let err = apply_repair_in(&root, &store_root(&root), WbVariant::Cn, &overrides, None)
            .unwrap_err();
        assert!(err.contains("目标目录不存在或不是目录"), "err={err}");
        // 校验发生在备份与写入之前：cwd 未变，且没有产出备份目录。
        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        let cwd: String = conn
            .query_row("SELECT cwd FROM sessions WHERE id='s'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cwd, old_str);
        assert!(!store_root(&root).exists());
    }

    #[test]
    fn apply_repair_skips_existing_destination_body_and_records_note() {
        let root = temp_root("skip-body");
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        let old_str = dir_str(&old_dir);
        let new_str = dir_str(&new_dir);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![new_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('a','旧会话',?1,'s1',NULL)",
            rusqlite::params![old_str],
        )
        .unwrap();
        drop(conn);

        let old_body_dir = body_dir(&root, &old_str);
        let new_body_dir = body_dir(&root, &new_str);
        std::fs::create_dir_all(&old_body_dir).unwrap();
        std::fs::create_dir_all(&new_body_dir).unwrap();
        std::fs::write(old_body_dir.join("a.jsonl"), b"old-body").unwrap();
        std::fs::write(new_body_dir.join("a.jsonl"), b"existing-body").unwrap();

        let result = apply_repair_in(&root, &store_root(&root), WbVariant::Cn, &[], None).unwrap();
        assert_eq!(result.sessions_updated, 1);
        assert_eq!(result.bodies_moved, 0);
        assert_eq!(result.bodies_skipped, 1);
        assert!(
            old_body_dir.join("a.jsonl").is_file(),
            "源正文不得被覆盖/删除"
        );
        assert_eq!(
            std::fs::read(new_body_dir.join("a.jsonl")).unwrap(),
            b"existing-body"
        );
        assert!(
            result
                .restore_notes
                .iter()
                .any(|note| note.contains("正文未迁移")),
            "跳过的正文需记录在恢复清单中"
        );
    }

    #[test]
    fn apply_repair_moves_session_sidecars_with_body() {
        let root = temp_root("sidecars");
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        let old_str = dir_str(&old_dir);
        let new_str = dir_str(&new_dir);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![new_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('bad','旧会话',?1,'s1',NULL)",
            rusqlite::params![old_str],
        )
        .unwrap();
        drop(conn);

        let old_body_dir = body_dir(&root, &old_str);
        let new_body_dir = body_dir(&root, &new_str);
        std::fs::create_dir_all(old_body_dir.join("bad").join("subagents")).unwrap();
        std::fs::write(old_body_dir.join("bad.jsonl"), b"{}").unwrap();
        std::fs::write(
            old_body_dir
                .join("bad")
                .join("subagents")
                .join("agent.jsonl"),
            b"sub",
        )
        .unwrap();
        std::fs::write(old_body_dir.join("bad.file-rollback.ndjson"), b"rb").unwrap();
        std::fs::write(old_body_dir.join("bad.acp-session.json"), b"acp").unwrap();
        // 其它会话（前缀相似或无关）的数据不得被带走。
        std::fs::create_dir_all(old_body_dir.join("bad-other")).unwrap();
        std::fs::write(old_body_dir.join("other.jsonl"), b"other").unwrap();

        let result = apply_repair_in(&root, &store_root(&root), WbVariant::Cn, &[], None).unwrap();
        assert_eq!(result.bodies_moved, 1);
        assert_eq!(result.sidecars_moved, 3);
        assert_eq!(result.sidecars_skipped, 0);
        assert!(new_body_dir.join("bad.jsonl").is_file());
        assert!(new_body_dir
            .join("bad")
            .join("subagents")
            .join("agent.jsonl")
            .is_file());
        assert!(new_body_dir.join("bad.file-rollback.ndjson").is_file());
        assert!(new_body_dir.join("bad.acp-session.json").is_file());
        assert!(!old_body_dir.join("bad.jsonl").exists());
        assert!(!old_body_dir.join("bad").exists());
        assert!(!old_body_dir.join("bad.file-rollback.ndjson").exists());
        assert!(
            old_body_dir.join("bad-other").is_dir(),
            "相似前缀的其它目录不得误移"
        );
        assert!(old_body_dir.join("other.jsonl").is_file());
    }

    #[test]
    fn apply_repair_skips_existing_sidecar_and_records_note() {
        let root = temp_root("sidecar-skip");
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        let old_str = dir_str(&old_dir);
        let new_str = dir_str(&new_dir);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![new_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('bad','旧会话',?1,'s1',NULL)",
            rusqlite::params![old_str],
        )
        .unwrap();
        drop(conn);

        let old_body_dir = body_dir(&root, &old_str);
        let new_body_dir = body_dir(&root, &new_str);
        std::fs::create_dir_all(old_body_dir.join("bad")).unwrap();
        std::fs::write(old_body_dir.join("bad.jsonl"), b"{}").unwrap();
        std::fs::write(old_body_dir.join("bad").join("old-sub.jsonl"), b"old").unwrap();
        // 目标工作区已存在同名关联目录：跳过且不覆盖，记入恢复清单。
        std::fs::create_dir_all(new_body_dir.join("bad")).unwrap();
        std::fs::write(new_body_dir.join("bad").join("keep.txt"), b"keep").unwrap();

        let result = apply_repair_in(&root, &store_root(&root), WbVariant::Cn, &[], None).unwrap();
        assert_eq!(result.bodies_moved, 1);
        assert_eq!(result.sidecars_moved, 0);
        assert_eq!(result.sidecars_skipped, 1);
        assert!(old_body_dir.join("bad").join("old-sub.jsonl").is_file());
        assert_eq!(
            std::fs::read(new_body_dir.join("bad").join("keep.txt")).unwrap(),
            b"keep"
        );
        assert!(
            result
                .restore_notes
                .iter()
                .any(|note| note.contains("关联数据未迁移")),
            "跳过的关联数据需记录在恢复清单中"
        );
    }

    #[test]
    fn apply_repair_rolls_back_db_and_bodies_on_body_move_failure() {
        let root = temp_root("rollback");
        let old_dir = root.join("old");
        let ok_dir = root.join("ok");
        let blocked_dir = root.join("blocked");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&ok_dir).unwrap();
        std::fs::create_dir_all(&blocked_dir).unwrap();
        let old_str = dir_str(&old_dir);
        let ok_str = dir_str(&ok_dir);
        let blocked_str = dir_str(&blocked_dir);

        let conn = create_db(&root);
        // 两个会话都挂在同一旧目录，使用显式覆盖分别迁往两个目标。
        for id in ["a", "z"] {
            conn.execute(
                "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
                 VALUES (?1, ?2, ?3, NULL, NULL)",
                rusqlite::params![id, format!("会话-{id}"), old_str],
            )
            .unwrap();
        }
        drop(conn);

        let old_body_dir = body_dir(&root, &old_str);
        std::fs::create_dir_all(&old_body_dir).unwrap();
        std::fs::write(old_body_dir.join("a.jsonl"), b"body-a").unwrap();
        std::fs::write(old_body_dir.join("z.jsonl"), b"body-z").unwrap();
        // 会话 a 还有关联数据：失败回滚时目录与附属文件也必须移回原位。
        std::fs::create_dir_all(old_body_dir.join("a")).unwrap();
        std::fs::write(old_body_dir.join("a").join("sub.jsonl"), b"sub-a").unwrap();
        std::fs::write(old_body_dir.join("a.file-rollback.ndjson"), b"rb-a").unwrap();

        // 让第二个目标对应的正文目录位置被一个普通文件占用，rename/create 必然失败。
        let blocked_project_dir = body_dir(&root, &blocked_str);
        std::fs::write(&blocked_project_dir, b"blocker").unwrap();

        let overrides = vec![
            CwdOverride {
                session_id: "a".to_string(),
                new_cwd: ok_str.clone(),
            },
            CwdOverride {
                session_id: "z".to_string(),
                new_cwd: blocked_str,
            },
        ];
        let err = apply_repair_in(&root, &store_root(&root), WbVariant::Cn, &overrides, None)
            .unwrap_err();
        assert!(err.contains("已回滚"), "err={err}");

        // 数据库必须恢复为旧 cwd。
        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        for id in ["a", "z"] {
            let cwd: String = conn
                .query_row("SELECT cwd FROM sessions WHERE id=?1", [id], |r| r.get(0))
                .unwrap();
            assert_eq!(cwd, old_str, "会话 {id} 的 cwd 应已回滚");
        }
        // 已迁移的正文必须移回原位，目标目录不得残留。
        assert_eq!(
            std::fs::read(old_body_dir.join("a.jsonl")).unwrap(),
            b"body-a"
        );
        assert_eq!(
            std::fs::read(old_body_dir.join("z.jsonl")).unwrap(),
            b"body-z"
        );
        assert_eq!(
            std::fs::read(old_body_dir.join("a").join("sub.jsonl")).unwrap(),
            b"sub-a"
        );
        assert_eq!(
            std::fs::read(old_body_dir.join("a.file-rollback.ndjson")).unwrap(),
            b"rb-a"
        );
        let ok_body_dir = body_dir(&root, &ok_str);
        assert!(!ok_body_dir.join("a.jsonl").exists());
        assert!(!ok_body_dir.join("a").exists());
        assert!(!ok_body_dir.join("a.file-rollback.ndjson").exists());
    }

    #[test]
    fn apply_repair_rolls_back_when_snapshot_parse_fails() {
        let root = temp_root("snap-rollback");
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        let old_str = dir_str(&old_dir);
        let new_str = dir_str(&new_dir);
        let conn = create_db(&root);
        conn.execute(
            "INSERT INTO spaces VALUES ('s1','DemoApp',?1,'',-1)",
            rusqlite::params![new_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, cwd, space_id, deleted_at) \
             VALUES ('a','旧会话',?1,'s1',NULL)",
            rusqlite::params![old_str],
        )
        .unwrap();
        drop(conn);

        let old_body_dir = body_dir(&root, &old_str);
        std::fs::create_dir_all(&old_body_dir).unwrap();
        std::fs::write(old_body_dir.join("a.jsonl"), b"body-a").unwrap();

        // 一个损坏的快照会让快照阶段整体失败，从而触发正文与数据库的回滚。
        let bad_dir = root.join("uid-bad");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("sidebar-list-snapshot.json"), "{not-json").unwrap();

        let err = apply_repair_in(&root, &store_root(&root), WbVariant::Cn, &[], None).unwrap_err();
        assert!(err.contains("解析快照失败"), "err={err}");
        assert!(err.contains("已回滚"), "err={err}");

        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        let cwd: String = conn
            .query_row("SELECT cwd FROM sessions WHERE id='a'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cwd, old_str);
        assert_eq!(
            std::fs::read(old_body_dir.join("a.jsonl")).unwrap(),
            b"body-a"
        );
        assert!(!body_dir(&root, &new_str).join("a.jsonl").exists());
    }

    #[test]
    fn snapshot_parse_failure_leaves_other_snapshots_untouched() {
        let root = temp_root("snap-parse");
        let old_str = dir_str(&root.join("old"));
        let new_str = dir_str(&root.join("new"));
        let items = vec![RepairItem {
            session_id: "s".to_string(),
            old_cwd: old_str.clone(),
            new_cwd: new_str.clone(),
        }];

        let good_dir = root.join("uid-1");
        let bad_dir = root.join("uid-2");
        std::fs::create_dir_all(&good_dir).unwrap();
        std::fs::create_dir_all(&bad_dir).unwrap();
        let good_text = serde_json::json!({
            "version": 3,
            "items": [{"id": "s", "space": {"type": "local", "name": old_str}}]
        })
        .to_string();
        std::fs::write(good_dir.join("sidebar-list-snapshot.json"), &good_text).unwrap();
        std::fs::write(bad_dir.join("sidebar-list-snapshot.json"), "{not-json").unwrap();

        // 解析阶段任一文件失败即中止，此前解析成功的快照不允许被改写。
        let err = update_snapshots(&root, &items).unwrap_err();
        assert!(err.contains("解析快照失败"), "err={err}");
        assert_eq!(
            std::fs::read_to_string(good_dir.join("sidebar-list-snapshot.json")).unwrap(),
            good_text
        );
    }
}
