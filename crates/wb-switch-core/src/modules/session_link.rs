//! 会话复制关联组、配对基线与操作日志（design §2 / §3.1 / §4 的存储与内容层）。
//!
//! 落点（全部位于工具存储根 `~/.wb-switch` 下，路径由 [`SessionPaths`] 注入）：
//!   - `session_links.json`                  关联组主表（version + revision + groups）
//!   - `session-links/baselines/{ref}.json`  配对基线（有序行摘要 + 总摘要 + 记录数）
//!   - `session-links/operations/{id}.json`  复制操作日志（阶段 + 预分配目标 UUID）
//!   - `session-links/previews/{id}.json`    预览凭据（服务端保存的版本绑定，一次性的）
//!   - `locks/session-ops-{variant}.lock`    档位操作锁（跨进程，覆盖整个会话操作）
//!   - `locks/session-links.lock`            关联存储短时全局锁（读改写在锁内进行）
//!
//! 锁顺序固定为「档位操作锁 → 关联存储锁」，任何调用方不得反向获取，避免死锁。
//! `atomic_write` 只防半写，不能代替互斥；关联的读改写必须在存储锁内完成。
//!
//! 读取语义区分 Missing / Ready / Unavailable：只有「首次使用且没有任何未完成痕迹」
//! 才按 Missing 初始化；损坏、权限失败、未知版本、主文件缺失但残留未完成操作或基线
//! 一律 Unavailable——保留现场并禁止写入，不得降级成空表后保存。预览凭据不算痕迹
//! （一次性、可随时重发），主文件缺失时不得据此拒绝初始化。
//!
//! 判定（design §3.2）由 [`decide_sync`] 承担：给定双方内容状态与配对共同基线即可确定
//! 结果，不做任何 IO；差集多重集只用于解释记录数，不参与自动勾选。
//! 目标内容被来源内容完整包含时（目标为来源的严格有序前缀）直接判快进，不依赖配对
//! 基线——对齐 git fast-forward 的 ancestor 语义，追加同步零覆盖。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::modules::config::{atomic_write, now_ms};
use crate::modules::session::SessionPaths;
use crate::modules::session_backup;
use crate::modules::variant::WbVariant;

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// 关联组主表格式版本；读到其它版本一律禁写（保留现场）。
pub const LINK_STORE_VERSION: u32 = 1;
/// 正文归一化规则版本；规则变化必须递增（design §3.1）。
/// 新写基线 / 新写 operation 使用的归一版本。
///
/// 2026-12-04 升到 v2：读取侧已按「记录里的版本」读取
/// （见 SUPPORTED_NORMALIZATION_VERSIONS），因此存量 v1 基线继续按 v1 比对，
/// 该组下次成功同步时自然升级到 v2。
pub const NORMALIZATION_VERSION: u32 = DIGEST_VERSION_V2;
/// 配对基线记录格式版本。
pub const BASELINE_VERSION: u32 = 1;
/// 操作日志格式版本。
pub const OPERATION_VERSION: u32 = 1;
/// 归一化时替代「本副本 sessionId」的固定标记。其余 sessionId 一律保留原文。
pub const SESSION_ID_MARKER: &str = "__wb_switch_session_id__";
/// 每档位保留的已完成操作日志条数（未完成的一律保留）。
pub const KEEP_COMPLETED_OPERATIONS: usize = 20;
/// 操作日志扫描不完整时的上报前缀（扫描失败不等于「没有」）。
pub const OP_SCAN_PROBLEM_PREFIX: &str = "操作记录扫描不完整：";
/// 存储锁的最长等待（存储锁只用于短时读改写）。
const STORE_LOCK_RETRY: usize = 25;
const STORE_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(20);

// ---------------------------------------------------------------------------
// 内容版本（design §3.1）
// ---------------------------------------------------------------------------

/// 归一化后的有序内容身份：逐行摘要 + 总摘要 + 记录数。
///
/// 行摘要对「长度编码 + 归一化行字节」取 SHA-256，记录分隔无歧义；行顺序、重复次数、
/// 键序都参与摘要，因此重排、去重、重写都会产生不同的内容身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedContent {
    pub record_count: usize,
    pub line_digests: Vec<String>,
    pub total_digest: String,
}

/// 一次成功读取的正文快照。
///
/// `text` 与摘要来自同一次读取：复制时直接写这一份，避免二次读取产生的 TOCTOU；
/// `full_digest` 覆盖原始字节（含空白），供之后的预览版本校验使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentSnapshot {
    pub text: String,
    pub full_digest: String,
    pub normalized: NormalizedContent,
}

/// 正文读取结果。`Unavailable` 表示内容不可验证（空/非法/读取期间变化），
/// 调用方不得据此快进或覆盖。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentState {
    Missing,
    Ready(ContentSnapshot),
    Unavailable(String),
}

/// 原始字节摘要（含空白与换行）。
pub fn full_digest_of(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    to_hex(&hasher.finalize())
}

/// 由有序行摘要推导总摘要（前缀可自洽重算，便于校验基线未被篡改）。
pub fn total_digest_of(line_digests: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"wb-switch-lines-v1\0");
    hasher.update((line_digests.len() as u64).to_be_bytes());
    for digest in line_digests {
        hasher.update(digest.as_bytes());
        hasher.update([0u8]);
    }
    to_hex(&hasher.finalize())
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 单行摘要在长度编码后计算：记录分隔无歧义（design §3.1）。
///
/// VS Code 侧把「一条消息」当作一行来复用同一套摘要口径（`vscode_session_link`）。
pub(crate) fn line_digest_of(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut hasher = Sha256::new();
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
    to_hex(&hasher.finalize())
}

/// 逐行校验 JSONL 完整性并按本副本 sessionId 归一。
///
/// - 空正文、空行、非法 JSON 一律返回 Err（design：未知一律 Unknown，不快进）；
/// - 保留记录顺序与重复次数，不按记录 id 去重，不忽略未知字段；
/// - 仅把本副本自己的 sessionId 文本替换为固定标记，其它 sessionId 原样保留
///   （沿用既有复制的引用替换语义）；键序与格式差异因此会成为保守差异。
pub fn normalize_jsonl(text: &str, own_session_id: &str) -> Result<NormalizedContent, String> {
    let own_session_id = own_session_id.trim();
    if own_session_id.is_empty() {
        return Err("缺少会话 id，无法读取内容".to_string());
    }
    if text.trim().is_empty() {
        return Err("内容为空".to_string());
    }

    let mut lines: Vec<&str> = split_jsonl_lines(text);
    // 末尾换行（含多个）不算记录；中间空行仍视为异常。
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }

    let line_digests = line_digests_parallel(&lines, own_session_id, false)?;
    let total_digest = total_digest_of(&line_digests);
    Ok(NormalizedContent {
        record_count: line_digests.len(),
        line_digests,
        total_digest,
    })
}

/// 用 memchr 找换行并切片：与 `text.split('\n')` 结果一致，但避免逐字符扫描。
fn split_jsonl_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    for position in memchr::memchr_iter(b'\n', bytes) {
        lines.push(&text[start..position]);
        start = position + 1;
    }
    lines.push(&text[start..]);
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

/// 并行逐行归一：按行分块，块内保持行序，块间按原顺序拼接。
///
/// 大正文（数百 MB）单线程 serde 解析会占满整组校验时间；这里只并行 CPU 解析，
/// 不改变 v1/v2 口径、不改变错误行号，也不把整份正文再复制一份。
fn line_digests_parallel(
    lines: &[&str],
    own_session_id: &str,
    v2: bool,
) -> Result<Vec<String>, String> {
    const PARALLEL_MIN_LINES: usize = 2048;
    if lines.len() < PARALLEL_MIN_LINES {
        return line_digests_serial(lines, own_session_id, v2);
    }
    let threads = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(1)
        .clamp(1, 8);
    if threads == 1 {
        return line_digests_serial(lines, own_session_id, v2);
    }
    let chunk_size = lines.len().div_ceil(threads);
    let results: Vec<Result<Vec<String>, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = lines
            .chunks(chunk_size)
            .enumerate()
            .map(|(chunk_index, chunk)| {
                let base = chunk_index * chunk_size;
                scope.spawn(move || line_digest_chunk(chunk, base, own_session_id, v2))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err("内容校验线程异常，未完成".to_string()))
            })
            .collect()
    });
    let mut out = Vec::with_capacity(lines.len());
    for result in results {
        out.extend(result?);
    }
    Ok(out)
}

fn line_digests_serial(
    lines: &[&str],
    own_session_id: &str,
    v2: bool,
) -> Result<Vec<String>, String> {
    line_digest_chunk(lines, 0, own_session_id, v2)
}

fn line_digest_chunk(
    lines: &[&str],
    base: usize,
    own_session_id: &str,
    v2: bool,
) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(lines.len());
    for (offset, raw) in lines.iter().enumerate() {
        let index = base + offset;
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.trim().is_empty() {
            return Err(format!("第 {} 行为空，内容可能不完整", index + 1));
        }
        if v2 {
            let mut value: serde_json::Value = serde_json::from_str(line)
                .map_err(|_| format!("第 {} 行的格式无法识别，内容可能不完整", index + 1))?;
            if let Some(object) = value.as_object_mut() {
                let kind = object
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                if NOISE_RECORD_TYPES.contains(&kind) {
                    continue;
                }
                if object.get("sessionId").and_then(serde_json::Value::as_str)
                    == Some(own_session_id)
                {
                    object.insert(
                        "sessionId".to_string(),
                        serde_json::Value::String(SESSION_ID_MARKER.to_string()),
                    );
                }
            }
            let canonical = serde_json::to_string(&value)
                .map_err(|_| format!("第 {} 行无法规范化", index + 1))?;
            out.push(line_digest_of(&canonical));
        } else {
            serde_json::from_str::<serde::de::IgnoredAny>(line)
                .map_err(|_| format!("第 {} 行的格式无法识别，内容可能不完整", index + 1))?;
            out.push(line_digest_of(
                &line.replace(own_session_id, SESSION_ID_MARKER),
            ));
        }
    }
    Ok(out)
}

/// 不参与内容判定的记录类型。
///
/// - `file-history-snapshot`：客户端用于「回滚到某次文件修改」的追踪记录。副本的
///   `project_id` 已归一为空，这条链在目标端本就不可用；实测单个 922MB 会话里它
///   占 69.2% 体积，且随副本数量等比放大。
/// - `queue-operation`：客户端内部编排记录，恢复会话时没有价值。
pub const NOISE_RECORD_TYPES: [&str; 2] = ["file-history-snapshot", "queue-operation"];

/// 摘要算法 v1：按「全文替换会话 id」归一，且不区分记录类型。
pub const DIGEST_VERSION_V1: u32 = 1;
/// 摘要算法 v2：按「每条记录的 sessionId 字段」归一，并忽略 [`NOISE_RECORD_TYPES`]。
///
/// 与 v1 的差别（也是为什么需要它）：
/// 1. v1 的全文替换会把**消息正文里出现的同一串 id** 一起归一，于是「正文里提到
///    会话 id」与「没提到」的两份内容会算出同一个摘要——真实文本差异被抹平；
/// 2. v1 把快照/队列记录计入行摘要，导致剥离这些记录的副本被判成内容不同。
pub const DIGEST_VERSION_V2: u32 = 2;

/// 按指定版本归一正文。默认调用方仍用 v1，保证既有基线与操作日志语义不变。
pub fn normalize_jsonl_versioned(
    text: &str,
    own_session_id: &str,
    version: u32,
) -> Result<NormalizedContent, String> {
    if version <= DIGEST_VERSION_V1 {
        return normalize_jsonl(text, own_session_id);
    }
    normalize_jsonl_v2(text, own_session_id)
}

/// v2 归一：字段级 id 归一 + 跳过非对话记录。
///
/// 行摘要基于**规范化序列化**（对象键序固定），因此客户端重排键序或改动空白
/// 不会被误判成「内容不同」；而消息正文的任何真实差异都会体现出来。
pub fn normalize_jsonl_v2(text: &str, own_session_id: &str) -> Result<NormalizedContent, String> {
    let own_session_id = own_session_id.trim();
    if own_session_id.is_empty() {
        return Err("缺少会话 id，无法读取内容".to_string());
    }
    if text.trim().is_empty() {
        return Err("内容为空".to_string());
    }

    let mut lines: Vec<&str> = split_jsonl_lines(text);
    // 末尾换行（含多个）不算记录；中间空行仍视为异常（与 v1 口径一致）。
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }

    let line_digests = line_digests_parallel(&lines, own_session_id, true)?;
    let total_digest = total_digest_of(&line_digests);
    Ok(NormalizedContent {
        record_count: line_digests.len(),
        line_digests,
        total_digest,
    })
}

/// 正文摘要缓存：列表页反复进入时避免重复整文件解析。
///
/// key = (路径, 文件长度, mtime nanos)；只缓存可解析结果的摘要与行摘要，
/// 不保存正文文本。命中后返回的 text 为空，仅可用于判定/统计，
/// 需要正文的写入或预览路径必须改用 read_content_snapshot。
/// 摘要缓存的内存边界：条目数 + 单文件大小/记录数，避免长会话把进程内存撑大。
const SUMMARY_CACHE_MAX_ENTRIES: usize = 32;
const SUMMARY_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
const SUMMARY_CACHE_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const SUMMARY_CACHE_MAX_RECORDS: usize = 10_000;
/// 详情页自动校验的默认硬上限：真实数据中存在数百 MB 的副本，逐行扫描会让界面失去响应。
/// 超过该值只保留尾部预览，并明确显示“文件过大、未自动校验”，不静默假装一致。
///
/// 2026-11-22：默认由 32 MiB → 128 MiB → **512 MiB**（实测本地 P99=338MB、50 个会话 >128MB），并允许用环境变量
/// `WB_SWITCH_SESSION_SUMMARY_MAX_MB`（8–2048）覆盖——超过默认值的会话只会
/// 「不能参与同步判定」，复制路径不受影响；需要同步超大会话时可临时调高。
pub(crate) const DEFAULT_SUMMARY_SCAN_MAX_BYTES: u64 = 512 * 1024 * 1024;

const SUMMARY_MAX_MB_ENV: &str = "WB_SWITCH_SESSION_SUMMARY_MAX_MB";
const SUMMARY_MAX_RECORDS_ENV: &str = "WB_SWITCH_SESSION_SUMMARY_MAX_RECORDS";
const SUMMARY_MAX_RECORDS_DEFAULT: usize = 300_000;
const SUMMARY_MAX_RECORDS_FLOOR: usize = 10_000;
const SUMMARY_MAX_RECORDS_CEIL: usize = 5_000_000;
/// 审计专用上限：审计是显式触发的「慢但彻底」操作，允许读到 2 GB。
const AUDIT_SUMMARY_MAX_BYTES: u64 = 2048 * 1024 * 1024;

/// 解析并夹取记录数上限。纯函数，便于单测。
pub(crate) fn parse_summary_max_records(raw: Option<&str>) -> usize {
    let Some(text) = raw else {
        return SUMMARY_MAX_RECORDS_DEFAULT;
    };
    let Ok(value) = text.trim().parse::<usize>() else {
        return SUMMARY_MAX_RECORDS_DEFAULT;
    };
    value.clamp(SUMMARY_MAX_RECORDS_FLOOR, SUMMARY_MAX_RECORDS_CEIL)
}

/// 当前生效的记录数上限（环境变量仅在首次调用时读取）。
fn summary_scan_max_records() -> usize {
    static CACHED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        parse_summary_max_records(std::env::var(SUMMARY_MAX_RECORDS_ENV).ok().as_deref())
    })
}
const SUMMARY_MAX_MB_MIN: u64 = 8;
const SUMMARY_MAX_MB_MAX: u64 = 2048;

/// 解析并夹取上限（MB → 字节）。纯函数，便于单测；空/非法值回退默认。
pub(crate) fn parse_summary_max_mb(raw: Option<&str>) -> u64 {
    let Some(text) = raw else {
        return DEFAULT_SUMMARY_SCAN_MAX_BYTES;
    };
    let Ok(value) = text.trim().parse::<u64>() else {
        return DEFAULT_SUMMARY_SCAN_MAX_BYTES;
    };
    let clamped = value.clamp(SUMMARY_MAX_MB_MIN, SUMMARY_MAX_MB_MAX);
    clamped * 1024 * 1024
}

/// 当前生效的扫描上限（环境变量仅在进程启动后首次调用时读取）。
pub(crate) fn summary_scan_max_bytes() -> u64 {
    static CACHED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| parse_summary_max_mb(std::env::var(SUMMARY_MAX_MB_ENV).ok().as_deref()))
}

type SummaryKey = (PathBuf, u64, u128, String);
type SummaryValue = (String, NormalizedContent);

struct SummaryCacheState {
    entries: std::collections::HashMap<SummaryKey, (SummaryValue, usize)>,
    order: VecDeque<SummaryKey>,
    bytes: usize,
}

impl SummaryCacheState {
    fn touch(&mut self, key: &SummaryKey) {
        if let Some(position) = self.order.iter().position(|item| item == key) {
            self.order.remove(position);
        }
        self.order.push_back(key.clone());
    }

    fn insert(&mut self, key: SummaryKey, value: SummaryValue, size: usize) {
        if size > SUMMARY_CACHE_MAX_BYTES / 4 {
            return;
        }
        if let Some((_, old_size)) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old_size);
        }
        while (self.bytes.saturating_add(size) > SUMMARY_CACHE_MAX_BYTES
            || self.entries.len() >= SUMMARY_CACHE_MAX_ENTRIES)
            && !self.order.is_empty()
        {
            if let Some(oldest) = self.order.pop_front() {
                if let Some((_, old_size)) = self.entries.remove(&oldest) {
                    self.bytes = self.bytes.saturating_sub(old_size);
                }
            }
        }
        self.bytes = self.bytes.saturating_add(size);
        self.order.push_back(key.clone());
        self.entries.insert(key, (value, size));
    }
}

type SummaryCache = Mutex<SummaryCacheState>;

static SUMMARY_CACHE: OnceLock<SummaryCache> = OnceLock::new();

fn summary_cache_key(path: &Path, own_session_id: &str) -> Option<SummaryKey> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    Some((
        path.to_path_buf(),
        meta.len(),
        mtime,
        own_session_id.to_string(),
    ))
}

/// 读取只用于判定/统计的正文摘要；命中缓存时不读文件，未命中则读一次并缓存。
pub fn read_content_summary(path: &Path, own_session_id: &str) -> ContentState {
    read_content_summary_capped(path, own_session_id, summary_scan_max_bytes())
}

/// 审计专用：显式放宽到 [`AUDIT_SUMMARY_MAX_BYTES`]（但不超过环境变量给的上限）。
pub fn read_content_summary_for_audit(path: &Path, own_session_id: &str) -> ContentState {
    let env_max = summary_scan_max_bytes();
    read_content_summary_capped(path, own_session_id, env_max.max(AUDIT_SUMMARY_MAX_BYTES))
}

fn read_content_summary_capped(path: &Path, own_session_id: &str, scan_max: u64) -> ContentState {
    let Some(key) = summary_cache_key(path, own_session_id) else {
        return match std::fs::metadata(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => ContentState::Missing,
            Err(error) => ContentState::Unavailable(format!("内容无法读取：{error}")),
            Ok(_) => ContentState::Unavailable("内容元数据无法读取".to_string()),
        };
    };
    // 超大文件只保留尾部预览，禁止在详情页逐行扫描数百 MB 副本。
    if key.1 > scan_max {
        return ContentState::Unavailable(format!(
            "会话文件过大（{:.1} MB，超过校验上限 {:.0} MB），已跳过内容校验：\
这类会话仍可「复制」到其它账号，但不会参与增量同步；如需同步，可调高 {SUMMARY_MAX_MB_ENV}（8–2048）后重启",
            key.1 as f64 / 1024.0 / 1024.0,
            scan_max as f64 / 1024.0 / 1024.0
        ));
    }
    // 2MB–32MB 不进缓存，但仍流式计算摘要，避免整文件读入造成峰值。
    if key.1 > SUMMARY_CACHE_MAX_FILE_BYTES {
        return read_content_summary_streaming(path, own_session_id);
    }
    if let Some(cache) = SUMMARY_CACHE.get() {
        if let Ok(mut guard) = cache.lock() {
            let cached = guard.entries.get(&key).map(|(value, _)| value.clone());
            if let Some((full_digest, normalized)) = cached {
                guard.touch(&key);
                return ContentState::Ready(ContentSnapshot {
                    text: String::new(),
                    full_digest,
                    normalized,
                });
            }
        }
    }
    match read_content_summary_streaming(path, own_session_id) {
        ContentState::Ready(snapshot) => {
            let cacheable = snapshot.normalized.record_count <= SUMMARY_CACHE_MAX_RECORDS;
            if cacheable {
                if let Some(cache) = SUMMARY_CACHE.get() {
                    let size = snapshot.full_digest.len()
                        + snapshot
                            .normalized
                            .line_digests
                            .iter()
                            .map(|digest| digest.len() + 24)
                            .sum::<usize>()
                        + snapshot.normalized.total_digest.len()
                        + 128;
                    if let Ok(mut guard) = cache.lock() {
                        guard.insert(
                            key,
                            (snapshot.full_digest.clone(), snapshot.normalized.clone()),
                            size,
                        );
                    }
                }
            }
            ContentState::Ready(ContentSnapshot {
                text: String::new(),
                full_digest: snapshot.full_digest,
                normalized: snapshot.normalized,
            })
        }
        other => other,
    }
}

/// 流式读取正文摘要：逐行读取、边读边 hash，不把整份正文读进内存。
///
/// 与 read_content_snapshot 的判定口径一致：空正文/中间空行/非法 JSON/读取期间
/// 文件变化都返回 Unavailable；返回的 text 恒为空，只用于判定与统计。
fn read_content_summary_streaming(path: &Path, own_session_id: &str) -> ContentState {
    let before = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return ContentState::Missing,
        Err(error) => return ContentState::Unavailable(format!("内容无法读取：{error}")),
    };
    let Ok(file) = File::open(path) else {
        return ContentState::Unavailable("内容读取失败".to_string());
    };
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let max_records = summary_scan_max_records();
    let mut line_digests: Vec<String> = Vec::new();
    let mut pending_empty = 0usize;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => return ContentState::Unavailable(format!("内容读取失败：{error}")),
        }
        hasher.update(&buf);
        let mut line = &buf[..];
        if line.ends_with(b"\n") {
            line = &line[..line.len() - 1];
        }
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() {
            pending_empty += 1;
            continue;
        }
        if pending_empty > 0 {
            return ContentState::Unavailable(format!(
                "第 {} 行为空，内容可能不完整",
                line_digests.len() + 1
            ));
        }
        let Ok(text) = std::str::from_utf8(line) else {
            return ContentState::Unavailable("内容格式异常，无法读取".to_string());
        };
        if serde_json::from_str::<serde::de::IgnoredAny>(text).is_err() {
            return ContentState::Unavailable(format!(
                "第 {} 行的格式无法识别，内容可能不完整",
                line_digests.len() + 1
            ));
        }
        if line_digests.len() >= max_records {
            return ContentState::Unavailable(format!(
                "会话记录条数过多（超过 {max_records} 条），已跳过内容校验：\
这类会话仍可「复制」，但不会参与增量同步；如需同步，可调高 {SUMMARY_MAX_RECORDS_ENV} 后重启"
            ));
        }
        line_digests.push(line_digest_of(
            &text.replace(own_session_id, SESSION_ID_MARKER),
        ));
    }
    let after = std::fs::metadata(path);
    let changed = match after {
        Ok(meta) => meta.len() != before.len() || meta.modified().ok() != before.modified().ok(),
        Err(_) => true,
    };
    if changed {
        return ContentState::Unavailable("内容在读取过程中发生变化，无法确认完整".to_string());
    }
    if line_digests.is_empty() {
        return ContentState::Unavailable("内容为空".to_string());
    }
    ContentState::Ready(ContentSnapshot {
        text: String::new(),
        full_digest: to_hex(&hasher.finalize()),
        normalized: NormalizedContent {
            record_count: line_digests.len(),
            total_digest: total_digest_of(&line_digests),
            line_digests,
        },
    })
}

/// 读取正文快照并做完整性校验；读取期间文件被改动时判定为不可验证。
pub fn read_content_snapshot(path: &Path, own_session_id: &str) -> ContentState {
    // 默认按 v1 归一：存量基线与操作日志都是 v1 口径，不能默默改变判定结果。
    read_content_snapshot_with_version(path, own_session_id, DIGEST_VERSION_V1)
}

/// 按指定归一版本读取快照。比对方应传入**基线记录里的版本**，否则新基线（v2）
/// 会与按 v1 算出的内容永不相等。
pub fn read_content_snapshot_with_version(
    path: &Path,
    own_session_id: &str,
    version: u32,
) -> ContentState {
    let before = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return ContentState::Missing,
        Err(error) => return ContentState::Unavailable(format!("内容无法读取：{error}")),
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return ContentState::Missing,
        Err(error) => return ContentState::Unavailable(format!("内容读取失败：{error}")),
    };
    let after = std::fs::metadata(path);
    let changed = match after {
        Ok(meta) => meta.len() != before.len() || meta.modified().ok() != before.modified().ok(),
        Err(_) => true,
    };
    if changed {
        return ContentState::Unavailable("内容在读取过程中发生变化，无法确认完整".to_string());
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => return ContentState::Unavailable("内容格式异常，无法读取".to_string()),
    };
    let full_digest = full_digest_of(text.as_bytes());
    match normalize_jsonl_versioned(&text, own_session_id, version) {
        Ok(normalized) => ContentState::Ready(ContentSnapshot {
            text,
            full_digest,
            normalized,
        }),
        Err(reason) => ContentState::Unavailable(reason),
    }
}

/// `prefix` 是否为 `full` 的有序前缀（用于基线继承校验）。
pub fn is_ordered_prefix(prefix: &[String], full: &[String]) -> bool {
    prefix.len() <= full.len() && full[..prefix.len()] == *prefix
}

/// 严格有序追加：前缀成立且确实更长（design §3.2 的 fastForward 前提之一）。
pub fn is_strict_ordered_extension(prefix: &[String], full: &[String]) -> bool {
    prefix.len() < full.len() && is_ordered_prefix(prefix, full)
}

// ---------------------------------------------------------------------------
// 存储数据模型（design §2）
// ---------------------------------------------------------------------------

/// 关联组主表。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkStore {
    pub version: u32,
    pub revision: u64,
    #[serde(default)]
    pub groups: Vec<LinkGroup>,
}

impl LinkStore {
    pub fn empty() -> Self {
        Self {
            version: LINK_STORE_VERSION,
            revision: 0,
            groups: Vec::new(),
        }
    }
}

/// 一个逻辑会话的接力组：同一逻辑会话的各账号副本归入同一组。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkGroup {
    pub id: String,
    pub variant: WbVariant,
    pub created_at: i64,
    #[serde(default)]
    pub members: Vec<LinkMember>,
    #[serde(default)]
    pub pair_bases: Vec<PairBase>,
}

/// 组内成员状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemberState {
    /// 该账号当前的接力成员。
    Active,
    /// 已判定失效（正文/行缺失）但尚未被替换，保留记录不自动复活。
    Stale,
    /// 已被同账号的更新成员替换，保留记录不自动复活。
    Superseded,
}

impl MemberState {
    /// 稳定字符串（组指纹与上报用；与 serde 输出保持一致，有单测守住）。
    pub fn as_str(self) -> &'static str {
        match self {
            MemberState::Active => "active",
            MemberState::Stale => "stale",
            MemberState::Superseded => "superseded",
        }
    }
}

/// 组内成员：某个账号上的某一个会话副本。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkMember {
    pub member_id: String,
    /// 工具内账号 id（可空：独立入口只有 uid）。身份判定以 uid 为准。
    #[serde(default)]
    pub account_id: Option<String>,
    pub uid: String,
    pub session_id: String,
    /// 该副本所属档位（跨档组成员各自不同）。旧存储没有此字段：
    /// 载入时用组级 `variant` 回填，见 `backfill_member_variants`。
    #[serde(default)]
    pub variant: Option<WbVariant>,
    pub state: MemberState,
    pub linked_at: i64,
    #[serde(default)]
    pub last_synced_at: Option<i64>,
}

/// 成员所属档位：显式保存优先；旧存储（尚未回填）回退组级 `variant`。
pub fn member_variant(group: &LinkGroup, member: &LinkMember) -> WbVariant {
    member.variant.unwrap_or(group.variant)
}

/// 旧存储兼容：成员缺 `variant` 时用组级 `variant` 回填。
///
/// 新建成员一律写入显式档位（跨档组必须如此）；仅在 `load_store` 内调用，
/// 使读取后的存储在身份判定与一致性校验前就具备完整档位信息。
fn backfill_member_variants(store: &mut LinkStore) {
    for group in store.groups.iter_mut() {
        for member in group.members.iter_mut() {
            if member.variant.is_none() {
                member.variant = Some(group.variant);
            }
        }
    }
}

/// 配对基线引用（成员对无序存储，避免同一对出现两条记录）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairBase {
    pub member_ids: [String; 2],
    pub baseline_ref: String,
    pub normalization_version: u32,
}

/// 基线记录本体：有序归一化行摘要 + 总摘要 + 记录数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineRecord {
    pub version: u32,
    pub baseline_ref: String,
    pub normalization_version: u32,
    pub created_at: i64,
    pub record_count: usize,
    pub total_digest: String,
    pub line_digests: Vec<String>,
}

impl BaselineRecord {
    /// 记录自洽性：版本、记录数、总摘要都能从行摘要重算出来。
    pub fn is_self_consistent(&self) -> bool {
        self.version == BASELINE_VERSION
            && self.record_count == self.line_digests.len()
            && self.total_digest == total_digest_of(&self.line_digests)
    }
}

// ---------------------------------------------------------------------------
// 同步判定（design §3.2）
// ---------------------------------------------------------------------------

/// 配对共同基线的可用状态。
///
/// 这是判定输入的一部分（不含 IO），调用方负责先读文件再传进来，
/// [`decide_sync`] 因此是纯函数：同样的输入必然得到同样的判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaselineState {
    /// 可验证的共同基线：文件自洽且归一化版本一致。
    Ready(BaselineRecord),
    /// 该成员对从未建立过基线。
    Missing,
    /// 有基线引用但内容不可验证（文件缺失/损坏/归一化版本不符）。
    Unverifiable(String),
}

impl BaselineState {
    /// 该基线使用的归一版本；无可用基线时按 v1（与既有内容读取口径一致）。
    ///
    /// 比对时必须用这个版本去读正文：新基线按 v2 写入，若仍用 v1 读内容，
    /// 摘要永不相等，组会被误判成「无法确认」。
    pub fn normalization_version(&self) -> u32 {
        match self {
            BaselineState::Ready(record) => record.normalization_version,
            _ => DIGEST_VERSION_V1,
        }
    }

    pub fn ready(&self) -> Option<&BaselineRecord> {
        match self {
            BaselineState::Ready(record) => Some(record),
            _ => None,
        }
    }

    /// 不可验证时的说明；[`BaselineState::Ready`] 返回 None。
    pub fn unusable_reason(&self) -> Option<String> {
        match self {
            BaselineState::Ready(_) => None,
            BaselineState::Missing => Some("找不到双方上次一致的内容，暂时无法同步".to_string()),
            BaselineState::Unverifiable(reason) => {
                Some(format!("上次一致的内容不可用（{reason}），暂时无法同步"))
            }
        }
    }
}

/// 同步判定结果（design §3.2 优先级表的取值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SyncVerdict {
    /// 双方有序内容一致：不写正文。
    Identical,
    /// 目标内容被来源完整包含（目标为来源的严格有序前缀）：默认勾选快进。
    FastForward,
    /// 仅目标变化（来源等于共同基线），或来源是目标的严格有序前缀：
    /// 普通同步不写目标；组级统一可显式覆盖。
    Ahead,
    /// 双方都有变化，或来源重写/重排/压缩：默认不勾，可显式覆盖。
    Diverge,
    /// 成员/文件无效、内容不可验证，或双方互不为严格有序前缀且缺可验证基线：禁止同步。
    Unknown,
}

impl SyncVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncVerdict::Identical => "identical",
            SyncVerdict::FastForward => "fastForward",
            SyncVerdict::Ahead => "ahead",
            SyncVerdict::Diverge => "diverge",
            SyncVerdict::Unknown => "unknown",
        }
    }

    /// 普通同步是否允许勾选；组级统一的显式覆盖独立于此。
    pub fn is_actionable(self) -> bool {
        matches!(self, SyncVerdict::FastForward | SyncVerdict::Diverge)
    }

    /// 该判定允许的写入模式。unknown 不匹配任何模式——覆盖不能绕过未知。
    ///
    /// `StatusOnly` 恒为 false：它不属于任何正文判定，只能由「来源已归档 + 目标处于
    /// 终态」这一独立资格授权，走 `plan_sync_selection` 的单独分支，不得混进正文门禁。
    pub fn allows(self, mode: SyncMode) -> bool {
        match mode {
            SyncMode::FastForward => self == SyncVerdict::FastForward,
            SyncMode::Overwrite => self == SyncVerdict::Diverge,
            SyncMode::UnifyOverwrite => self == SyncVerdict::Ahead,
            SyncMode::StatusOnly => false,
        }
    }

    /// 前端可选的写入模式（空表示不可勾选）。
    ///
    /// 只描述**正文写入**模式；仅同步归档不进这个数组，由预览项的 `archiveAction`
    /// 单独表达，避免把状态动作误认成正文覆盖权限。
    pub fn available_modes(self) -> Vec<SyncMode> {
        match self {
            SyncVerdict::FastForward => vec![SyncMode::FastForward],
            SyncVerdict::Diverge => vec![SyncMode::Overwrite],
            _ => Vec::new(),
        }
    }
}

/// 同步写入模式（design §6 的 `mode`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SyncMode {
    /// 目标未偏离基线时，把来源的新增记录追加到目标（默认勾选）。
    FastForward,
    /// 用户显式选择的覆盖：必须仍为有效可比较的冲突。
    Overwrite,
    /// 用户选择整组保留来源副本时，明确覆盖仅目标有改动的副本。
    UnifyOverwrite,
    /// 仅同步会话生命周期状态（把目标对齐为已归档），正文零写入。
    ///
    /// 不进 `available_modes`：它的资格来自双方会话行的归档状态，与正文判定无关。
    StatusOnly,
}

impl SyncMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncMode::FastForward => "fastForward",
            SyncMode::Overwrite => "overwrite",
            SyncMode::UnifyOverwrite => "unifyOverwrite",
            SyncMode::StatusOnly => "statusOnly",
        }
    }

    /// 解析前端传入的模式；未知值直接拒绝，不回落默认值。
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "fastForward" => Ok(SyncMode::FastForward),
            "overwrite" => Ok(SyncMode::Overwrite),
            "unifyOverwrite" => Ok(SyncMode::UnifyOverwrite),
            "statusOnly" => Ok(SyncMode::StatusOnly),
            other => Err(format!("未知的同步模式：{other}")),
        }
    }
}

/// 判定结果：verdict、默认勾选与解释性记录数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncDecision {
    pub verdict: SyncVerdict,
    /// 来源独有记录数（多重集差集）。只用于向用户解释，不参与判定。
    pub extra_a: usize,
    /// 目标独有记录数（多重集差集）。只用于向用户解释，不参与判定。
    pub extra_b: usize,
    /// 双方共有记录数（多重集交集）。只用于向用户解释，不参与判定。
    pub common: usize,
    /// 是否默认勾选：只有 fastForward 为 true。
    pub default_checked: bool,
    pub reason: String,
}

impl SyncDecision {
    /// 禁止同步：任何模式都不得写入。
    pub fn unknown(reason: impl Into<String>) -> Self {
        Self {
            verdict: SyncVerdict::Unknown,
            extra_a: 0,
            extra_b: 0,
            common: 0,
            default_checked: false,
            reason: reason.into(),
        }
    }

    fn decide(verdict: SyncVerdict, counts: (usize, usize, usize), reason: String) -> Self {
        Self {
            verdict,
            extra_a: counts.0,
            extra_b: counts.1,
            common: counts.2,
            default_checked: verdict == SyncVerdict::FastForward,
            reason,
        }
    }
}

/// 逐行摘要的多重集差集：`extra_a` 来源独有、`extra_b` 目标独有、`common` 双方共有。
///
/// 只用于向用户解释记录数（design §3.2）：即使 `extra_b == 0` 也不代表顺序与语义无损，
/// 因此本函数的结果不得参与自动勾选——没有「共同占比」之类的阈值判定。
fn multiset_counts(source: &[String], target: &[String]) -> (usize, usize, usize) {
    let mut remaining: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for digest in target {
        *remaining.entry(digest.as_str()).or_insert(0) += 1;
    }
    let mut common = 0usize;
    for digest in source {
        if let Some(count) = remaining.get_mut(digest.as_str()) {
            if *count > 0 {
                *count -= 1;
                common += 1;
            }
        }
    }
    (source.len() - common, target.len() - common, common)
}

/// 镜像前缀（目标已完整包含来源）的 ahead 文案：本次没有可写内容，并给出目标多出的条数。
fn mirror_ahead_reason(counts: (usize, usize, usize)) -> String {
    format!(
        "目标账号已包含当前账号的全部内容，另多出 {} 条，本次不会同步过去",
        counts.1
    )
}

/// 判定来源 A 与目标 B 能否同步（design §3.2，顺序不可调换）。
///
/// 1. 成员/文件无效或内容不可验证 → [`SyncVerdict::Unknown`]；
/// 2. A 与 B 有序一致 → [`SyncVerdict::Identical`]；
/// 3. B 是 A 的严格有序前缀 → [`SyncVerdict::FastForward`]（不依赖基线，
///    对齐 git fast-forward 的 ancestor 语义：目标内容被来源完整包含，追加同步零覆盖）；
/// 4. 无可验证共同基线：A 是 B 的严格有序前缀 → [`SyncVerdict::Ahead`]（目标已完整包含来源，
///    普通同步没有可写内容；同样不依赖基线、不授权任何写入），其余 → [`SyncVerdict::Unknown`]；
/// 5. A 等于基线、B 已变化 → [`SyncVerdict::Ahead`]；
/// 6. A 是 B 的严格有序前缀、B 已偏离基线 → [`SyncVerdict::Ahead`]（镜像规则；B 恰好停在
///    基线属于来源侧被删减/回滚，保持下一条的显式覆盖入口）；
/// 7. 其余（双方变化、来源重写/重排/压缩）→ [`SyncVerdict::Diverge`]。
///
/// 纯函数：不读文件、不写文件、无时间依赖。
pub fn decide_sync(
    source: &ContentState,
    target: &ContentState,
    baseline: &BaselineState,
) -> SyncDecision {
    let (source, target) = match (source, target) {
        (ContentState::Ready(source), ContentState::Ready(target)) => (source, target),
        (ContentState::Missing, _) => {
            return SyncDecision::unknown("当前账号的内容不存在，无法确认")
        }
        (ContentState::Unavailable(reason), _) => {
            return SyncDecision::unknown(format!("当前账号的内容无法确认：{reason}"))
        }
        (_, ContentState::Missing) => {
            return SyncDecision::unknown("目标账号的内容不存在，无法确认")
        }
        (_, ContentState::Unavailable(reason)) => {
            return SyncDecision::unknown(format!("目标账号的内容无法确认：{reason}"))
        }
    };
    let counts = multiset_counts(
        &source.normalized.line_digests,
        &target.normalized.line_digests,
    );

    if source.normalized.line_digests == target.normalized.line_digests {
        return SyncDecision::decide(
            SyncVerdict::Identical,
            counts,
            format!(
                "两边的内容一致（各 {} 条），不需要同步",
                source.normalized.record_count
            ),
        );
    }
    // 目标内容全部包含在来源里（B 是 A 的严格有序前缀）：追加同步零覆盖，
    // 不依赖基线即可判定（对齐 git fast-forward 的 ancestor 语义）。
    if is_strict_ordered_extension(
        &target.normalized.line_digests,
        &source.normalized.line_digests,
    ) {
        let added = source.normalized.record_count - target.normalized.record_count;
        return SyncDecision::decide(
            SyncVerdict::FastForward,
            counts,
            format!("目标账号没有独有改动，来源账号新增 {added} 条，可以直接同步"),
        );
    }
    let Some(record) = baseline.ready() else {
        // 目标已完整包含来源（A ⊊ B 的镜像）：普通同步没有可写内容，
        // 与祖先快进同一原则，不依赖基线即可判定，且不授权任何写入。
        if is_strict_ordered_extension(
            &source.normalized.line_digests,
            &target.normalized.line_digests,
        ) {
            return SyncDecision::decide(SyncVerdict::Ahead, counts, mirror_ahead_reason(counts));
        }
        return SyncDecision::unknown(
            baseline
                .unusable_reason()
                .unwrap_or_else(|| "找不到上次同步的记录，无法确认两边内容".to_string()),
        );
    };
    if source.normalized.line_digests == record.line_digests {
        return SyncDecision::decide(
            SyncVerdict::Ahead,
            counts,
            format!("只有目标账号新增 {} 条，这次不会同步过去", counts.1),
        );
    }
    // A 是 B 的严格有序前缀（目标已完整包含来源）：本次没有可写内容 → ahead。
    // B 恰好停在基线 → 是来源侧被删减/回滚，维持 diverge 的显式覆盖入口。
    if is_strict_ordered_extension(
        &source.normalized.line_digests,
        &target.normalized.line_digests,
    ) && target.normalized.line_digests != record.line_digests
    {
        return SyncDecision::decide(SyncVerdict::Ahead, counts, mirror_ahead_reason(counts));
    }
    SyncDecision::decide(
        SyncVerdict::Diverge,
        counts,
        format!(
            "两边都有改动（目标账号独有的 {} 条会被替换）；覆盖会替换目标账号的完整内容",
            counts.1
        ),
    )
}

/// 操作日志（design §2 Operation / §4）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub version: u32,
    pub operation_id: String,
    /// `copy`（第一步）／`sync`（第二步预留）。
    pub kind: String,
    pub variant: WbVariant,
    /// 源档位：跨档复制时与 [`Self::variant`]（目标档）不同；同档与旧记录缺省为 `None`。
    ///
    /// 恢复时据此解析源档数据根（正文与源行读取），旧记录一律按同档处理。
    #[serde(default)]
    pub source_variant: Option<WbVariant>,
    /// 目标组 id：新建组时在写入前预分配，恢复时复用同一个组。
    pub group_id: String,
    pub source: OperationMember,
    pub target: OperationMember,
    /// 本次写入的正文归一化总摘要（快照），恢复时据此判断中间产物是否被改动。
    pub expected_content_digest: String,
    pub expected_record_count: usize,
    pub phase: OpPhase,
    #[serde(default)]
    pub backup: Option<String>,
    /// 本版生命周期标记；只有带标记的可靠终态才授权回收备份（design §3）。
    #[serde(default)]
    pub lifecycle_version: Option<u32>,
    /// `cleaned`（备份已回收）| `safeTerminated`（已验证安全终止，允许回收）。
    #[serde(default)]
    pub cleanup_state: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 操作涉及的账号/会话身份。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationMember {
    #[serde(default)]
    pub account_id: Option<String>,
    pub uid: String,
    pub session_id: String,
}

/// 操作阶段：只有走到 `Completed` 才算完整成功。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpPhase {
    /// 已预分配目标 UUID，尚未写入任何副本。
    Prepared,
    BodyWritten,
    DbWritten,
    MappingWritten,
    LinksCommitted,
    Completed,
    /// 未写入任何内容即放弃（例如源会话已被删除），不是成功。
    Abandoned,
}

impl OpPhase {
    pub fn is_unfinished(self) -> bool {
        !matches!(self, OpPhase::Completed | OpPhase::Abandoned)
    }
}

/// 存储读取结果。
#[derive(Debug, Clone)]
pub enum StoreState {
    /// 首次使用：无主文件且无未完成痕迹。
    Missing,
    Ready(LinkStore),
    /// 保留现场并禁止写入。
    Unavailable(String),
}

/// 操作日志扫描结果：解析失败的文件必须显式上报，不能当成没有。
///
/// `complete` 为 false 表示目录不可读或存在枚举失败：此时调用方不得把扫描结果
/// 当作「不存在对应操作」来授权删除（design §5）。
#[derive(Debug, Default, Clone)]
pub struct OperationScan {
    pub operations: Vec<Operation>,
    pub problems: Vec<String>,
    pub complete: bool,
}

/// 恢复/异常项上报。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryIssue {
    pub operation_id: String,
    pub reason: String,
    /// 重试可能成功（例如映射库暂不可用）；false 表示需要人工处理，不得盲目重放。
    pub retryable: bool,
}

/// 临时备份残留的只读上报项（复制/同步/恢复报告共用同一结构）。
///
/// `state` 为 `cleanupPending`（待清理，下次维护入口重试）或 `needsRecovery`
/// （待恢复/状态不可验证，需人工确认）。待清理不是错误，不设置报告级 needsRecovery。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemporaryFileIssue {
    pub operation_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub state: String,
    pub reason: String,
}

impl TemporaryFileIssue {
    /// 待清理：业务已确认完成，只是本轮没清理成功。
    pub fn cleanup_pending(
        operation_id: String,
        session_id: Option<String>,
        title: Option<String>,
        reason: String,
    ) -> Self {
        Self {
            operation_id,
            session_id,
            title,
            state: "cleanupPending".to_string(),
            reason,
        }
    }

    /// 待恢复：材料必须保留，需要用户/恢复流程处理。
    pub fn needs_recovery(
        operation_id: String,
        session_id: Option<String>,
        title: Option<String>,
        reason: String,
    ) -> Self {
        Self {
            operation_id,
            session_id,
            title,
            state: "needsRecovery".to_string(),
            reason,
        }
    }
}

/// 恢复报告。
#[derive(Debug, Default, Clone)]
pub struct RecoveryReport {
    /// 本次补齐并标记完成的操作 id。
    pub recovered: Vec<String>,
    /// 未写入任何内容即放弃的操作 id。
    pub abandoned: Vec<String>,
    /// 需要人工处理（中间产物被改动/丢失），不得盲目重放。
    pub needs_recovery: Vec<RecoveryIssue>,
    /// 临时备份残留：待清理与待恢复（不改变 `is_clean`/启动阻断口径）。
    pub temporary_files: Vec<TemporaryFileIssue>,
}

impl RecoveryReport {
    pub fn is_clean(&self) -> bool {
        self.needs_recovery.is_empty()
    }

    /// 本次恢复是否什么都没做（宿主据此决定是否回报详情）。
    pub fn is_empty(&self) -> bool {
        self.recovered.is_empty()
            && self.abandoned.is_empty()
            && self.needs_recovery.is_empty()
            && self.temporary_files.is_empty()
    }
}

// ---------------------------------------------------------------------------
// 锁定（design §2 / §4.1）
// ---------------------------------------------------------------------------

/// 持锁的锁文件句柄；Drop 时释放。
pub struct FileLock {
    file: File,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// 锁失败原因：Busy = 已被其它进程持有；Unavailable = 无法建立互斥。
#[derive(Debug)]
pub enum LockError {
    Busy,
    Unavailable(String),
}

/// 档位操作锁的名字（[`LockError::message`] 的 `what`）：失败文案以它开头。
pub const VARIANT_OPS_LOCK_NAME: &str = "会话操作";
/// 档位操作锁被其它进程占用时的失败文案前缀。
///
/// 宿主（switch.rs）用它与 [`LOCK_UNAVAILABLE_MESSAGE_PREFIX`] 判断「拿不到档位锁」，
/// 不再嗅探整句错误文案；单测 `lock_failure_prefixes_match_error_messages` 保证常量
/// 与 [`LockError::message`] 的输出不漂移。
pub const LOCK_BUSY_MESSAGE_PREFIX: &str = "会话操作正被其它进程占用";
/// 档位操作锁无法建立互斥（不可用）时的失败文案前缀。
pub const LOCK_UNAVAILABLE_MESSAGE_PREFIX: &str = "会话操作不可用";

impl LockError {
    /// 锁失败文案。`what` 是被锁对象名；档位操作锁传 [`VARIANT_OPS_LOCK_NAME`]，
    /// 得到的文案分别以 [`LOCK_BUSY_MESSAGE_PREFIX`] / [`LOCK_UNAVAILABLE_MESSAGE_PREFIX`]
    /// 开头。
    pub fn message(&self, what: &str) -> String {
        match self {
            LockError::Busy => format!("{what}正被其它进程占用，请稍后重试"),
            LockError::Unavailable(reason) => format!("{what}不可用：{reason}"),
        }
    }
}

/// 以排他方式尝试锁定文件（`std::fs::File::try_lock`，1.89+ 稳定）。
///
/// 明确被占用才返回 Busy；其余失败一律 Unavailable——无互斥保证时不得继续写。
pub fn try_lock_file(path: &Path) -> Result<FileLock, LockError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|error| LockError::Unavailable(error.to_string()))?;
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|error| LockError::Unavailable(error.to_string()))?;
    match file.try_lock() {
        Ok(()) => Ok(FileLock { file }),
        Err(TryLockError::WouldBlock) => Err(LockError::Busy),
        Err(TryLockError::Error(error)) => Err(LockError::Unavailable(error.to_string())),
    }
}

/// 档位操作锁：覆盖一次完整的会话操作（查询关联 → 写副本 → 提交关联）。
///
/// 并发请求与中断重试靠它串行化；被占用时直接拒绝，不排队、不绕过。
pub fn try_acquire_variant_ops_lock(
    paths: &SessionPaths,
    variant: WbVariant,
) -> Result<FileLock, String> {
    try_lock_file(&paths.variant_ops_lock_file(variant))
        .map_err(|error| error.message(VARIANT_OPS_LOCK_NAME))
}

/// Namespace-wide operation lock for IDE/extension stores shared across WorkBuddy variants.
/// The caller holds it across duplicate checks, copy/sync, and link registration.
pub fn try_acquire_client_ops_lock(paths: &SessionPaths) -> Result<FileLock, String> {
    try_lock_file(&paths.client_ops_lock_file()).map_err(|error| match error {
        LockError::Busy => "该客户端正在执行其它会话操作，请稍后重试".to_string(),
        LockError::Unavailable(reason) => format!("无法建立客户端会话操作锁：{reason}"),
    })
}

fn acquire_link_store_lock(paths: &SessionPaths) -> Result<FileLock, String> {
    let path = paths.link_store_lock_file();
    for _ in 0..STORE_LOCK_RETRY {
        match try_lock_file(&path) {
            Ok(lock) => return Ok(lock),
            Err(LockError::Busy) => std::thread::sleep(STORE_LOCK_RETRY_INTERVAL),
            Err(LockError::Unavailable(reason)) => {
                return Err(format!("同步记录暂时不可用：{reason}"));
            }
        }
    }
    Err("同步记录正被其它操作占用，请稍后重试".to_string())
}

// ---------------------------------------------------------------------------
// 关联存储读写
// ---------------------------------------------------------------------------

/// 目录下是否存在任意 `*.json` 条目（目录读不了时按「没有」处理）。
fn has_json_entries(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
}

/// 是否存在未完成的残留痕迹（主文件缺失时据此拒绝初始化）。
///
/// 基线文件同样算痕迹：基线代表既有的关联关系，主文件缺失只能是异常现场，
/// 不能当成首次使用重建空表（design §2）。
fn has_unfinished_traces(paths: &SessionPaths) -> bool {
    if has_json_entries(&paths.baselines_dir()) {
        return true;
    }
    let dir = paths.operations_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            // 读不了的残片同样算痕迹：不能当成空表覆盖。
            return true;
        };
        match serde_json::from_str::<Operation>(&text) {
            Ok(operation) => {
                if operation.phase.is_unfinished() {
                    return true;
                }
            }
            Err(_) => return true,
        }
    }
    false
}

/// 读取关联主表；区分首次缺失与不可用。
pub fn load_store(paths: &SessionPaths) -> StoreState {
    let file = paths.session_links_file();
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if has_unfinished_traces(paths) {
                return StoreState::Unavailable(
                    "同步记录主文件缺失但存在未完成的痕迹（操作记录或上次同步的文件），已保留现场"
                        .to_string(),
                );
            }
            return StoreState::Missing;
        }
        Err(error) => return StoreState::Unavailable(format!("同步记录无法读取：{error}")),
    };
    let mut store = match serde_json::from_str::<LinkStore>(&text) {
        Ok(store) => store,
        Err(_) => {
            return StoreState::Unavailable("同步记录已损坏，原文件已保留".to_string());
        }
    };
    if store.version != LINK_STORE_VERSION {
        return StoreState::Unavailable(format!(
            "同步记录版本 {} 不受支持（当前支持 {}），原文件已保留",
            store.version, LINK_STORE_VERSION
        ));
    }
    // 旧存储兼容：成员缺 `variant` 时用组级 `variant` 回填（跨档组成员显式保存）。
    backfill_member_variants(&mut store);
    // 历史手工清理可能留下“基线引用已删成员/空组”的可恢复脏元数据：
    // 只丢弃不可用的同步基线，不碰会话正文；其余结构错误仍按 Unavailable 保留现场。
    sanitize_store(&mut store);
    if let Err(reason) = validate_store(&store) {
        return StoreState::Unavailable(format!("同步记录内容不一致：{reason}"));
    }
    StoreState::Ready(store)
}

/// 丢弃无法再解析的同步基线/空组（旧版本手工清理遗留）。
///
/// 只处理可安全丢弃的元数据：pairBases 成员不存在/长度不是 2/重复，以及没有任何成员的组。
/// 不修组 ID、重复成员身份等无法安全推断的结构错误。
fn sanitize_store(store: &mut LinkStore) {
    store.groups.retain(|group| !group.members.is_empty());
    for group in &mut store.groups {
        let member_ids = group
            .members
            .iter()
            .map(|member| member.member_id.as_str())
            .collect::<std::collections::HashSet<_>>();
        let mut seen_pairs = std::collections::HashSet::new();
        group.pair_bases.retain(|pair| {
            pair.member_ids.len() == 2
                && pair
                    .member_ids
                    .iter()
                    .all(|member_id| member_ids.contains(member_id.as_str()))
                && seen_pairs.insert(pair_key(&pair.member_ids[0], &pair.member_ids[1]))
        });
    }
}

/// 对关联主表做一次可回滚的维护：丢弃无效基线/空组并原子写回。
///
/// 只处理可安全丢弃的元数据，不碰 `.jsonl` 会话正文。原文件先复制到备份目录，
/// 备份校验大小后才写回；无变化时不产生备份、不推进 revision。
pub fn repair_store(paths: &SessionPaths) -> Result<serde_json::Value, String> {
    let _guard = acquire_link_store_lock(paths)?;
    let file = paths.session_links_file();
    let text =
        std::fs::read_to_string(&file).map_err(|error| format!("同步记录无法读取：{error}"))?;
    let mut store = serde_json::from_str::<LinkStore>(&text)
        .map_err(|_| "同步记录已损坏，未执行修复".to_string())?;
    if store.version != LINK_STORE_VERSION {
        return Err(format!(
            "同步记录版本 {} 不受支持（当前支持 {}），未执行修复",
            store.version, LINK_STORE_VERSION
        ));
    }
    backfill_member_variants(&mut store);
    let before_groups = store.groups.len();
    let before_pairs = store
        .groups
        .iter()
        .map(|group| group.pair_bases.len())
        .sum::<usize>();
    sanitize_store(&mut store);
    let after_groups = store.groups.len();
    let after_pairs = store
        .groups
        .iter()
        .map(|group| group.pair_bases.len())
        .sum::<usize>();
    validate_store(&store).map_err(|reason| format!("修复后仍不一致：{reason}"))?;
    if before_groups == after_groups && before_pairs == after_pairs {
        return Ok(serde_json::json!({
            "changed": false,
            "groups": after_groups,
            "pairBases": after_pairs,
        }));
    }

    let backup = paths
        .backup_root()
        .join(format!("session_links-before-repair-{}.json", now_ms()));
    std::fs::create_dir_all(paths.backup_root())
        .map_err(|error| format!("备份目录创建失败：{error}"))?;
    std::fs::copy(&file, &backup).map_err(|error| format!("同步记录备份失败：{error}"))?;
    let (source_len, backup_len) = (
        std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0),
        std::fs::metadata(&backup).map(|m| m.len()).unwrap_or(0),
    );
    if source_len != backup_len {
        return Err("同步记录备份校验失败，未写回".to_string());
    }

    store.version = LINK_STORE_VERSION;
    store.revision = store.revision.saturating_add(1);
    let content = serde_json::to_string_pretty(&store).map_err(|error| error.to_string())?;
    session_backup::durable_write_str(&file, &content)
        .map_err(|error| format!("同步记录写回失败：{error}"))?;
    Ok(serde_json::json!({
        "changed": true,
        "groupsBefore": before_groups,
        "groupsAfter": after_groups,
        "pairBasesBefore": before_pairs,
        "pairBasesAfter": after_pairs,
        "backup": backup.to_string_lossy(),
        "revision": store.revision,
    }))
}

/// 不变量校验（写入前与读取后都执行）：
/// - 组 id 唯一；
/// - 同一 (variant, uid, sessionId) 只属于一个组（成员档位取 `member_variant`）；
/// - 每组每个账号至多一个 active 成员；
/// - 配对基线双方都在组内且不重复。
pub fn validate_store(store: &LinkStore) -> Result<(), String> {
    let mut group_ids = std::collections::HashSet::new();
    let mut identities = std::collections::HashSet::new();
    for group in &store.groups {
        if !group_ids.insert(group.id.as_str()) {
            return Err(format!("组记录重复：{}", group.id));
        }
        let mut member_ids = std::collections::HashSet::new();
        let mut active_by_uid = std::collections::HashSet::new();
        for member in &group.members {
            if !member_ids.insert(member.member_id.as_str()) {
                return Err(format!("成员记录重复：{}", member.member_id));
            }
            let identity = (
                member_variant(group, member).as_str(),
                member.uid.as_str(),
                member.session_id.as_str(),
            );
            if !identities.insert(identity) {
                return Err(format!("会话 {} 同时属于多个同步组", member.session_id));
            }
            if member.state == MemberState::Active && !active_by_uid.insert(member.uid.as_str()) {
                return Err(format!(
                    "账号 {} 在同一组内出现多条有效成员记录",
                    member.uid
                ));
            }
        }
        let mut pairs = std::collections::HashSet::new();
        for pair in &group.pair_bases {
            if !pairs.insert(pair_key(&pair.member_ids[0], &pair.member_ids[1])) {
                return Err(format!(
                    "同一对成员重复保存了同步记录：{}",
                    pair.baseline_ref
                ));
            }
            for member_id in pair.member_ids.iter() {
                if !member_ids.contains(member_id.as_str()) {
                    return Err(format!("同步记录引用了不存在的成员：{member_id}"));
                }
            }
        }
    }
    Ok(())
}

/// 规范化的成员对 key（无序成员对唯一）。
pub fn pair_key(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

fn pair_matches(pair: &PairBase, key: &(String, String)) -> bool {
    pair.member_ids[0] == key.0 && pair.member_ids[1] == key.1
}

/// 关联存储读改写：在存储锁内重读、修改、校验、原子写回并递增 revision。
///
/// 存储不可用（损坏/未知版本/权限失败）时直接失败：不得降级成空表覆盖。
#[cfg(test)]
mod bench;
mod prune;
mod tolerant;

pub use tolerant::{
    normalize_jsonl_v2_tolerant, read_content_snapshot_v2_tolerant, BadRecord,
    TolerantContentState, TolerantSnapshot,
};

pub use prune::{prune_orphan_baselines, BaselinePruneOutcome};

pub fn with_link_store_write<T>(
    paths: &SessionPaths,
    mutate: impl FnOnce(&mut LinkStore) -> Result<T, String>,
) -> Result<T, String> {
    let _guard = acquire_link_store_lock(paths)?;
    let (mut store, existed) = match load_store(paths) {
        StoreState::Missing => (LinkStore::empty(), false),
        StoreState::Ready(store) => (store, true),
        StoreState::Unavailable(reason) => return Err(reason),
    };
    let outcome = mutate(&mut store)?;
    validate_store(&store).map_err(|reason| format!("拒绝保存不一致的同步记录：{reason}"))?;
    store.version = LINK_STORE_VERSION;
    store.revision = store.revision.saturating_add(1);
    let content = serde_json::to_string_pretty(&store).map_err(|error| error.to_string())?;
    if let Some(parent) = paths.session_links_file().parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    // 共享关联表属于业务完成门禁：走会话专用持久化写（design §4）。
    session_backup::durable_write_str(&paths.session_links_file(), &content).map_err(|error| {
        if !existed {
            format!("同步记录首次保存失败：{error}")
        } else {
            format!("同步记录保存失败：{error}")
        }
    })?;
    Ok(outcome)
}

/// 取某个逻辑会话（组）的成员快照，供分叉预览使用。
pub fn group_members_of(
    paths: &SessionPaths,
    group_id: &str,
) -> Option<Vec<(String, String, MemberState, WbVariant)>> {
    match load_store(paths) {
        StoreState::Ready(store) => {
            store
                .groups
                .iter()
                .find(|group| group.id == group_id)
                .map(|group| {
                    group
                        .members
                        .iter()
                        .map(|member| {
                            (
                                member.uid.clone(),
                                member.session_id.clone(),
                                member.state,
                                member_variant(group, member),
                            )
                        })
                        .collect()
                })
        }
        _ => None,
    }
}

/// 解析别名：任意 (uid, sessionId) → 其逻辑会话（canonical）与同族副本。
///
/// canonical/alias 模型的入口：`LinkGroup.id` 充当 canonical id，成员的 `sessionId`
/// 是各账号下的 alias。未登记进任何组的会话返回 `covered: false`——
/// 这类会话要靠「逻辑身份发现」才能与其它账号的副本关联起来。
pub fn resolve_canonical(
    paths: &SessionPaths,
    variant: WbVariant,
    uid: &str,
    session_id: &str,
) -> Value {
    match load_store(paths) {
        StoreState::Ready(store) => {
            let Some(group) = find_group_for_identity(&store, variant, uid, session_id) else {
                return json!({ "ok": true, "covered": false, "canonicalId": Value::Null });
            };
            let members: Vec<Value> = group
                .members
                .iter()
                .map(|member| {
                    json!({
                        "uid": member.uid,
                        "sessionId": member.session_id,
                        "state": member.state.as_str(),
                        "variant": member_variant(group, member).as_str(),
                    })
                })
                .collect();
            json!({
                "ok": true,
                "covered": true,
                "canonicalId": group.id,
                "variant": group.variant.as_str(),
                "createdAt": group.created_at,
                "memberCount": members.len(),
                "accountCount": group
                    .members
                    .iter()
                    .map(|member| member.uid.as_str())
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                "members": members,
            })
        }
        StoreState::Missing => json!({
            "ok": true,
            "covered": false,
            "canonicalId": Value::Null,
            "reason": "没有关联记录",
        }),
        StoreState::Unavailable(reason) => json!({ "ok": false, "reason": reason }),
    }
}

/// 按 (variant, uid, sessionId) 查找所属组（身份唯一归组；成员档位取 `member_variant`）。
pub fn find_group_for_identity<'a>(
    store: &'a LinkStore,
    variant: WbVariant,
    uid: &str,
    session_id: &str,
) -> Option<&'a LinkGroup> {
    store.groups.iter().find(|group| {
        group.members.iter().any(|member| {
            member_variant(group, member) == variant
                && member.uid == uid
                && member.session_id == session_id
        })
    })
}

/// 组内某账号的 active 成员。
pub fn active_member_for<'a>(group: &'a LinkGroup, uid: &str) -> Option<&'a LinkMember> {
    group
        .members
        .iter()
        .find(|member| member.uid == uid && member.state == MemberState::Active)
}

/// 所有仍被 active 关联成员引用的会话 id（跨档位共享同一关联存储）。
///
/// 供会话折叠/去重前做保护：这些会话一旦被软删或删正文，关联组会立刻变成
/// 「会话记录缺失」而无法同步。存储不可用时返回空集合（由调用方保持原行为）。
pub fn active_session_ids(paths: &SessionPaths) -> std::collections::HashSet<String> {
    match load_store(paths) {
        StoreState::Ready(store) => store
            .groups
            .iter()
            .flat_map(|group| group.members.iter())
            .filter(|member| member.state == MemberState::Active)
            .map(|member| member.session_id.clone())
            .collect(),
        _ => std::collections::HashSet::new(),
    }
}

/// 删除前置保护：关联存储**存在但不可用**时必须报错而不是当成空集合，
/// 否则折叠/去重会误删仍被关联引用的会话（数据不可恢复）。
pub fn protected_session_ids(
    paths: &SessionPaths,
) -> Result<std::collections::HashSet<String>, String> {
    match load_store(paths) {
        StoreState::Ready(store) => Ok(store
            .groups
            .iter()
            .flat_map(|group| group.members.iter())
            .filter(|member| member.state == MemberState::Active)
            .map(|member| member.session_id.clone())
            .collect()),
        StoreState::Missing => Ok(std::collections::HashSet::new()),
        StoreState::Unavailable(reason) => Err(format!(
            "关联存储不可用（{reason}），为避免误删关联会话已中止"
        )),
    }
}

/// 组内按 (uid, sessionId) 定位成员（任意状态）。
pub fn find_member<'a>(
    group: &'a LinkGroup,
    uid: &str,
    session_id: &str,
) -> Option<&'a LinkMember> {
    group
        .members
        .iter()
        .find(|member| member.uid == uid && member.session_id == session_id)
}

/// 加入一个 active 成员：同账号已有的 active 成员显式转 superseded。
///
/// 旧成员保留记录且不再有效；正文之后被恢复也不会自动复活（design §2）。
pub fn add_active_member(group: &mut LinkGroup, member: LinkMember) {
    for existing in group.members.iter_mut() {
        if existing.uid == member.uid && existing.state == MemberState::Active {
            existing.state = MemberState::Superseded;
        }
    }
    group.members.push(member);
}

/// 显式改变成员状态（失效标记/恢复记录用；不做自动复活）。
pub fn set_member_state(group: &mut LinkGroup, member_id: &str, state: MemberState) -> bool {
    match group
        .members
        .iter_mut()
        .find(|member| member.member_id == member_id)
    {
        Some(member) => {
            member.state = state;
            true
        }
        None => false,
    }
}

/// 定位成员对的基线引用（无序）。
pub fn find_pair_base<'a>(
    group: &'a LinkGroup,
    member_a: &str,
    member_b: &str,
) -> Option<&'a PairBase> {
    let key = pair_key(member_a, member_b);
    group
        .pair_bases
        .iter()
        .find(|pair| pair_matches(pair, &key))
}

/// 定向写入成员对的基线：只影响这一对，不触碰同组成员的其它配对。
pub fn set_pair_base(
    group: &mut LinkGroup,
    member_a: &str,
    member_b: &str,
    baseline_ref: &str,
    normalization_version: u32,
) {
    let key = pair_key(member_a, member_b);
    let entry = PairBase {
        member_ids: [key.0.clone(), key.1.clone()],
        baseline_ref: baseline_ref.to_string(),
        normalization_version,
    };
    match group
        .pair_bases
        .iter_mut()
        .find(|pair| pair_matches(pair, &key))
    {
        Some(existing) => *existing = entry,
        None => group.pair_bases.push(entry),
    }
}

// ---------------------------------------------------------------------------
// 基线文件
// ---------------------------------------------------------------------------

fn baseline_file(paths: &SessionPaths, baseline_ref: &str) -> PathBuf {
    paths.baselines_dir().join(format!("{baseline_ref}.json"))
}

/// 写入配对基线文件（内容自洽；同一 ref 覆盖写等价）。
pub fn save_baseline(
    paths: &SessionPaths,
    baseline_ref: &str,
    normalized: &NormalizedContent,
) -> Result<BaselineRecord, String> {
    let record = BaselineRecord {
        version: BASELINE_VERSION,
        baseline_ref: baseline_ref.to_string(),
        normalization_version: NORMALIZATION_VERSION,
        created_at: now_ms(),
        record_count: normalized.record_count,
        total_digest: normalized.total_digest.clone(),
        line_digests: normalized.line_digests.clone(),
    };
    if !record.is_self_consistent() {
        return Err("上次同步的记录内容不一致，无法保存".to_string());
    }
    std::fs::create_dir_all(paths.baselines_dir()).map_err(|error| error.to_string())?;
    let content = serde_json::to_string_pretty(&record).map_err(|error| error.to_string())?;
    // 基线属于业务完成门禁：必须走会话专用持久化写（design §4）。
    session_backup::durable_write_str(&baseline_file(paths, baseline_ref), &content)
        .map_err(|error| error.to_string())?;
    Ok(record)
}

/// 读取时**接受**的归一版本（存量基线与新基线并存）。
///
/// 过渡策略（2026-12-04 定）：旧基线按记录里的版本比对，不清空、不误判分叉；
/// 该组下次成功同步时写入的新基线自然升到 v2。因此读取侧必须同时接受两版。
pub const SUPPORTED_NORMALIZATION_VERSIONS: [u32; 2] = [DIGEST_VERSION_V1, DIGEST_VERSION_V2];

/// 该归一版本是否仍在支持范围内。
pub fn is_supported_normalization_version(version: u32) -> bool {
    SUPPORTED_NORMALIZATION_VERSIONS.contains(&version)
}

/// 读取配对基线；缺失/损坏/版本不符/归一化版本不符一律视为不可验证（None）。
pub fn load_baseline(paths: &SessionPaths, baseline_ref: &str) -> Option<BaselineRecord> {
    let text = std::fs::read_to_string(baseline_file(paths, baseline_ref)).ok()?;
    let record: BaselineRecord = serde_json::from_str(&text).ok()?;
    if !record.is_self_consistent()
        || !is_supported_normalization_version(record.normalization_version)
    {
        return None;
    }
    Some(record)
}

/// 由来源内容向新成员继承配对基线：要求来源内容有序前缀包含该基线，否则不推断。
///
/// 例：A/B 已有基线 X，来源 A 的当前内容以 X 为前缀，则新成员 C 可建立 B/C = X 的
/// 共同基线（C 的内容 = A 的当前内容）。无法证明包含关系时不建立。
pub fn inheritable_baseline(
    paths: &SessionPaths,
    pair: &PairBase,
    source_line_digests: &[String],
) -> Option<BaselineRecord> {
    // 升到 v2 后存量配对记录仍是 v1：只要在支持集合内就继续可用，
    // 否则整机所有关联组会在升级瞬间变成不可用。
    if !is_supported_normalization_version(pair.normalization_version) {
        return None;
    }
    let record = load_baseline(paths, &pair.baseline_ref)?;
    if !is_ordered_prefix(&record.line_digests, source_line_digests) {
        return None;
    }
    Some(record)
}

/// 读取某个成员对的共同基线状态（供判定使用，见 [`BaselineState`]）。
///
/// 归一化版本不符、文件缺失或损坏都返回 [`BaselineState::Unverifiable`]——
/// 不能与「从未建立过基线」混为一谈，两者都不允许快进。
pub fn load_pair_baseline(
    paths: &SessionPaths,
    group: &LinkGroup,
    member_a: &str,
    member_b: &str,
) -> BaselineState {
    let Some(pair) = find_pair_base(group, member_a, member_b) else {
        return BaselineState::Missing;
    };
    if !is_supported_normalization_version(pair.normalization_version) {
        return BaselineState::Unverifiable(format!(
            "记录格式版本 {} 不受支持（当前 {}）",
            pair.normalization_version, NORMALIZATION_VERSION
        ));
    }
    match load_baseline(paths, &pair.baseline_ref) {
        Some(record) => BaselineState::Ready(record),
        None => BaselineState::Unverifiable("上次同步的记录缺失或已损坏".to_string()),
    }
}

// ---------------------------------------------------------------------------
// 预览凭据（design §6）
// ---------------------------------------------------------------------------

/// 预览凭据格式版本；读到其它版本一律视为过期。
///
/// v2：新增双方会话行的 `status` 与本次归档动作，执行前重新读取并逐项比对。
pub const PREVIEW_TOKEN_VERSION: u32 = 2;
/// 每档位保留的历史预览凭据条数（凭据是一次性的，不做长期保留）。
pub const KEEP_PREVIEW_TOKENS: usize = 200;

/// 预览时记录的单个成员绑定：执行前逐项核对，任何一项变化都算预览过期。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewMemberBinding {
    pub member_id: String,
    #[serde(default)]
    pub account_id: Option<String>,
    pub uid: String,
    pub session_id: String,
    /// 原始正文摘要（含空白）：预览之后正文有任何改动都会失配。
    pub raw_digest: String,
    /// 归一化总摘要：判定的依据。
    pub normalized_digest: String,
    /// 记录数（不称消息数）。
    pub record_count: usize,
}

/// 成员在预览时刻的内容绑定（不可验证时摘要留空，判定必然为 unknown）。
///
/// WorkBuddy 与 VS Code/CN IDE 共用同一装配口径，避免两侧的预览门禁字段漂移。
pub fn preview_member_binding(member: &LinkMember, content: &ContentState) -> PreviewMemberBinding {
    let (raw_digest, normalized_digest, record_count) = match content {
        ContentState::Ready(snapshot) => (
            snapshot.full_digest.clone(),
            snapshot.normalized.total_digest.clone(),
            snapshot.normalized.record_count,
        ),
        _ => (String::new(), String::new(), 0),
    };
    PreviewMemberBinding {
        member_id: member.member_id.clone(),
        account_id: member.account_id.clone(),
        uid: member.uid.clone(),
        session_id: member.session_id.clone(),
        raw_digest,
        normalized_digest,
        record_count,
    }
}

/// 预览凭据绑定的全部版本信息：身份、组与基线版本、双方原始正文摘要、判定结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewBinding {
    pub variant: WbVariant,
    pub group_id: String,
    /// 组结构指纹（成员身份/状态 + 配对基线引用）。
    pub group_fingerprint: String,
    pub source: PreviewMemberBinding,
    pub target: PreviewMemberBinding,
    #[serde(default)]
    pub baseline_ref: Option<String>,
    #[serde(default)]
    pub baseline_total_digest: Option<String>,
    #[serde(default)]
    pub baseline_record_count: Option<usize>,
    pub verdict: SyncVerdict,
    /// 来源会话行的 `status`（表缺列时为 None，表示不支持状态同步）。
    #[serde(default)]
    pub source_status: Option<String>,
    /// 目标会话行的 `status`（表缺列时为 None，表示不支持状态同步）。
    #[serde(default)]
    pub target_status: Option<String>,
    /// 本次是否授权「仅同步归档」：`"statusOnly"` 或 None。
    ///
    /// 预览生成时即固定，不随用户后来是否勾选变化；执行时以绑定为准。
    #[serde(default)]
    pub archive_action: Option<String>,
}

/// 服务端保存的预览凭据。
///
/// 前端只拿得到 `preview_id`，绑定内容保存在服务端：伪造或篡改前端参数都不能扩大权限。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewToken {
    pub version: u32,
    pub preview_id: String,
    pub created_at: i64,
    pub binding: PreviewBinding,
}

/// 组结构指纹：成员（id/身份/状态）与配对基线引用，顺序无关。
///
/// 组内任何成员替换或基线变化都会改变指纹，因此可用作预览凭据的「组版本」。
/// 其它组的变化不会影响本指纹，避免同一次切换里的复制误伤无关组的预览。
pub fn group_fingerprint(group: &LinkGroup) -> String {
    let mut members: Vec<String> = group
        .members
        .iter()
        .map(|member| {
            format!(
                "{}|{}|{}|{}",
                member.member_id,
                member.uid,
                member.session_id,
                member.state.as_str()
            )
        })
        .collect();
    members.sort();
    let mut pairs: Vec<String> = group
        .pair_bases
        .iter()
        .map(|pair| {
            format!(
                "{}|{}|{}|{}",
                pair.member_ids[0],
                pair.member_ids[1],
                pair.baseline_ref,
                pair.normalization_version
            )
        })
        .collect();
    pairs.sort();

    let mut hasher = Sha256::new();
    hasher.update(b"wb-switch-group-v1\0");
    hasher.update(group.variant.as_str().as_bytes());
    hasher.update([0u8]);
    hasher.update(group.id.as_bytes());
    hasher.update([0u8]);
    for entry in members {
        hasher.update(entry.as_bytes());
        hasher.update([0u8]);
    }
    for entry in pairs {
        hasher.update(entry.as_bytes());
        hasher.update([0u8]);
    }
    to_hex(&hasher.finalize())
}

/// 凭据 id 必须是本模块生成的 UUID：拒绝路径穿越等构造值。
pub fn valid_preview_id(preview_id: &str) -> bool {
    uuid::Uuid::parse_str(preview_id.trim()).is_ok()
}

fn preview_file(paths: &SessionPaths, preview_id: &str) -> PathBuf {
    paths
        .preview_tokens_dir()
        .join(format!("{preview_id}.json"))
}

/// 保存一份预览绑定并返回凭据 id。
pub fn save_preview_token(paths: &SessionPaths, binding: PreviewBinding) -> Result<String, String> {
    let preview_id = uuid::Uuid::new_v4().to_string();
    let token = PreviewToken {
        version: PREVIEW_TOKEN_VERSION,
        preview_id: preview_id.clone(),
        created_at: now_ms(),
        binding,
    };
    std::fs::create_dir_all(paths.preview_tokens_dir()).map_err(|error| error.to_string())?;
    // 先清理再写入：清理按时间排序，刚保存的凭据不会被自己的清理删掉
    // （不受文件系统时间戳精度影响）。
    prune_preview_tokens(paths, KEEP_PREVIEW_TOKENS.saturating_sub(1));
    let content = serde_json::to_string_pretty(&token).map_err(|error| error.to_string())?;
    atomic_write(&preview_file(paths, &preview_id), &content)
        .map_err(|error| format!("预览凭据写入失败：{error}"))?;
    Ok(preview_id)
}

/// 读取预览凭据；id 非法、文件缺失/损坏、版本不符一律返回 None（视为过期）。
pub fn load_preview_token(paths: &SessionPaths, preview_id: &str) -> Option<PreviewToken> {
    if !valid_preview_id(preview_id) {
        return None;
    }
    let text = std::fs::read_to_string(preview_file(paths, preview_id.trim())).ok()?;
    let token: PreviewToken = serde_json::from_str(&text).ok()?;
    (token.version == PREVIEW_TOKEN_VERSION && token.preview_id == preview_id.trim())
        .then_some(token)
}

/// 清理历史预览凭据，保留最近 `keep` 条。
pub fn prune_preview_tokens(paths: &SessionPaths, keep: usize) -> usize {
    let Ok(entries) = std::fs::read_dir(paths.preview_tokens_dir()) else {
        return 0;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| {
            let stamp = entry.metadata().ok()?.modified().ok()?;
            Some((stamp, entry.path()))
        })
        .collect();
    if files.len() <= keep {
        return 0;
    }
    files.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let mut removed = 0usize;
    for (_, path) in files.into_iter().skip(keep) {
        if std::fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 核对预览凭据与实时状态，返回不一致项的说明（空表示一致，可以继续）。
///
/// 逐字段比较而不是整体比较，是为了给用户「哪一项变了」的可读原因。任何不一致都必须
/// 跳过该项，不得沿用用户旧选择（design §5.2）。
pub fn verify_preview(preview: &PreviewToken, live: &PreviewBinding) -> Vec<String> {
    let mut stale: Vec<String> = Vec::new();
    if preview.version != PREVIEW_TOKEN_VERSION {
        stale.push("检查结果已过期，请重新检查".to_string());
    }
    let expected = &preview.binding;
    if expected.variant != live.variant {
        stale.push("当前应用已变化".to_string());
    }
    if expected.group_id != live.group_id {
        stale.push("会话的关联关系已变化".to_string());
    }
    if expected.group_fingerprint != live.group_fingerprint {
        stale.push("会话的关联关系或同步记录已变化".to_string());
    }
    if expected.source != live.source {
        stale.push("来源账号的内容已变化".to_string());
    }
    if expected.target != live.target {
        stale.push("目标账号的内容已变化".to_string());
    }
    if expected.baseline_ref != live.baseline_ref {
        stale.push("上次同步的记录已变化".to_string());
    } else if expected.baseline_total_digest != live.baseline_total_digest
        || expected.baseline_record_count != live.baseline_record_count
    {
        stale.push("上次同步的内容已变化".to_string());
    }
    if expected.verdict != live.verdict {
        stale.push("检查结果已变化，请重新检查".to_string());
    }
    if expected.source_status != live.source_status || expected.target_status != live.target_status
    {
        stale.push("会话的归档状态已变化，请重新检查".to_string());
    }
    if expected.archive_action != live.archive_action {
        stale.push("可执行的归档同步已变化，请重新检查".to_string());
    }
    stale
}

// ---------------------------------------------------------------------------
// 操作日志
// ---------------------------------------------------------------------------

fn operation_file(paths: &SessionPaths, operation_id: &str) -> PathBuf {
    paths.operations_dir().join(format!("{operation_id}.json"))
}

/// 原子写入操作日志（临时文件 + 持久化屏障 + rename + 父目录持久化）。
pub fn save_operation(paths: &SessionPaths, operation: &Operation) -> Result<(), String> {
    std::fs::create_dir_all(paths.operations_dir()).map_err(|error| error.to_string())?;
    let content = serde_json::to_string_pretty(operation).map_err(|error| error.to_string())?;
    session_backup::durable_write_str(&operation_file(paths, &operation.operation_id), &content)
        .map_err(|error| format!("操作记录写入失败：{error}"))
}

/// 扫描全部操作日志（不区分档位）；解析失败的文件作为问题上报。
pub fn scan_operations(paths: &SessionPaths) -> OperationScan {
    let mut scan = OperationScan {
        operations: Vec::new(),
        problems: Vec::new(),
        complete: true,
    };
    let entries = match std::fs::read_dir(paths.operations_dir()) {
        Ok(entries) => entries,
        // 尚无任何操作日志：空结果且完整（首次使用）。
        Err(error) if error.kind() == ErrorKind::NotFound => return scan,
        Err(error) => {
            scan.complete = false;
            scan.problems.push(format!("操作日志目录不可读：{error}"));
            return scan;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                scan.complete = false;
                scan.problems.push(format!("操作日志目录枚举失败：{error}"));
                continue;
            }
        };
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        match std::fs::read_to_string(&path)
            .map_err(|error| error.to_string())
            .and_then(|text| {
                serde_json::from_str::<Operation>(&text).map_err(|error| error.to_string())
            }) {
            Ok(operation) => scan.operations.push(operation),
            Err(reason) => scan.problems.push(format!("{name}: {reason}")),
        }
    }
    scan.operations
        .sort_by_key(|operation| operation.created_at);
    scan
}

/// 收集某档位未完成的操作。
pub fn pending_operations(paths: &SessionPaths, variant: WbVariant) -> Vec<Operation> {
    scan_operations(paths)
        .operations
        .into_iter()
        .filter(|operation| operation.variant == variant && operation.phase.is_unfinished())
        .collect()
}

/// 查找与本次请求同一（来源会话 → 目标账号）的未完成操作，避免重复副本。
pub fn find_pending_operation<'a>(
    operations: &'a [Operation],
    source_uid: &str,
    source_session_id: &str,
    target_uid: &str,
) -> Option<&'a Operation> {
    operations.iter().find(|operation| {
        operation.phase.is_unfinished()
            && operation.source.uid == source_uid
            && operation.source.session_id == source_session_id
            && operation.target.uid == target_uid
    })
}

/// 清理已完成/已放弃的历史操作日志，每档位保留最近 `keep` 条。
///
/// 仍被维护记录引用的日志一律不裁剪：它们是补清理/补转的唯一依据（design §6）。
pub fn prune_operations(paths: &SessionPaths, variant: WbVariant, keep: usize) -> usize {
    let scan = scan_operations(paths);
    if !scan.complete {
        return 0;
    }
    // 维护记录扫描不完整（损坏/未知版本/归属不一致）时状态不明：一律不裁剪。
    let referenced = match session_backup::referenced_operation_ids(paths) {
        Ok(referenced) => referenced,
        Err(_) => return 0,
    };
    let mut finished: Vec<&Operation> = scan
        .operations
        .iter()
        .filter(|operation| {
            operation.variant == variant
                && !operation.phase.is_unfinished()
                && !referenced.contains(&operation.operation_id)
        })
        .collect();
    if finished.len() <= keep {
        return 0;
    }
    finished.sort_by_key(|operation| std::cmp::Reverse(operation.updated_at));
    let mut removed = 0usize;
    for operation in finished.into_iter().skip(keep) {
        if std::fs::remove_file(operation_file(paths, &operation.operation_id)).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    #[test]
    fn parallel_line_digests_match_serial_for_v1_and_v2() {
        let lines: Vec<String> = (0..3000)
            .map(|index| {
                if index % 7 == 0 {
                    serde_json::json!({"type":"file-history-snapshot","seq":index}).to_string()
                } else {
                    serde_json::json!({"type":"message","sessionId":"own","text":format!("m{index}")})
                        .to_string()
                }
            })
            .collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        for v2 in [false, true] {
            let serial = line_digests_serial(&refs, "own", v2).unwrap();
            let parallel = line_digests_parallel(&refs, "own", v2).unwrap();
            assert_eq!(serial, parallel, "v2={v2}");
        }
    }

    #[test]
    fn memchr_line_split_matches_string_split() {
        for text in ["a\nb\n", "a\r\nb\r\n", "a\n\nb\n\n", "a", "\n\n"] {
            let mut expected: Vec<&str> = text.split('\n').collect();
            while expected.last().is_some_and(|line| line.is_empty()) {
                expected.pop();
            }
            assert_eq!(split_jsonl_lines(text), expected, "{text:?}");
        }
    }

    #[test]
    fn streaming_summary_matches_full_snapshot_and_invalidates() {
        let dir = TempDir::new("stream_summary");
        let path = dir.path().join("session.jsonl");
        std::fs::write(
            &path,
            b"{\"sessionId\":\"own\",\"text\":\"a\"}\r\n{\"text\":\"b\"}\r\n",
        )
        .unwrap();
        let (summary, full) = (
            read_content_summary(&path, "own"),
            read_content_snapshot(&path, "own"),
        );
        let (ContentState::Ready(summary), ContentState::Ready(full)) = (summary, full) else {
            panic!("fixture 必须可验证");
        };
        assert_eq!(summary.full_digest, full.full_digest);
        assert_eq!(summary.normalized, full.normalized);
        assert!(summary.text.is_empty(), "摘要不得保留正文");

        // 追加一行后，元数据签名变化，缓存必须失效并重新计算。
        std::fs::write(
            &path,
            b"{\"sessionId\":\"own\",\"text\":\"a\"}\r\n{\"text\":\"b\"}\r\n{\"text\":\"c\"}\r\n",
        )
        .unwrap();
        let ContentState::Ready(updated) = read_content_summary(&path, "own") else {
            panic!("更新后的 fixture 必须可验证");
        };
        assert_eq!(updated.normalized.record_count, 3);
        assert_ne!(updated.full_digest, summary.full_digest);
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "wb_switch_link_{}_{name}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_paths(dir: &TempDir) -> SessionPaths {
        SessionPaths {
            store_root: dir.path().join("store"),
            data_root: dir.path().join("data"),
            link_namespace: crate::modules::session::LinkNamespace::WorkBuddy,
            auth_file: dir.path().join("auth.info"),
        }
    }

    fn member(uid: &str, session_id: &str, state: MemberState) -> LinkMember {
        LinkMember {
            member_id: format!("m-{uid}-{session_id}"),
            account_id: None,
            uid: uid.to_string(),
            session_id: session_id.to_string(),
            variant: None,
            state,
            linked_at: 1,
            last_synced_at: None,
        }
    }

    fn group_with_members(id: &str, members: Vec<LinkMember>) -> LinkGroup {
        LinkGroup {
            id: id.to_string(),
            variant: WbVariant::Cn,
            created_at: 1,
            members,
            pair_bases: Vec::new(),
        }
    }

    fn operation(id: &str, phase: OpPhase, target_uid: &str, target_session: &str) -> Operation {
        Operation {
            version: OPERATION_VERSION,
            operation_id: id.to_string(),
            kind: "copy".to_string(),
            variant: WbVariant::Cn,
            source_variant: None,
            group_id: "g-1".to_string(),
            source: OperationMember {
                account_id: None,
                uid: "uid-a".to_string(),
                session_id: "sess-1".to_string(),
            },
            target: OperationMember {
                account_id: None,
                uid: target_uid.to_string(),
                session_id: target_session.to_string(),
            },
            expected_content_digest: "digest".to_string(),
            expected_record_count: 1,
            phase,
            backup: None,
            lifecycle_version: None,
            cleanup_state: None,
            last_error: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn sample_body(cid: &str) -> String {
        format!(
            "{}\n{}\n",
            r#"{"type":"user","sessionId":"CID","text":"你好"}"#.replace("CID", cid),
            r#"{"type":"assistant","sessionId":"CID","text":"hi"}"#.replace("CID", cid)
        )
    }

    #[test]
    fn read_snapshot_with_version_uses_the_requested_normalization() {
        let dir = std::env::temp_dir().join(format!(
            "wb-switch-versioned-read-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cid = "sess-versioned";
        let path = dir.join(format!("{cid}.jsonl"));
        let noise = serde_json::json!({
            "type": "file-history-snapshot",
            "sessionId": cid,
            "snapshot": {"trackedFileBackups": {}},
        })
        .to_string();
        let body = format!(
            "{noise}
{}",
            sample_body(cid)
        );
        std::fs::write(&path, body.as_bytes()).unwrap();

        let v1 = read_content_snapshot_with_version(&path, cid, DIGEST_VERSION_V1);
        let v2 = read_content_snapshot_with_version(&path, cid, DIGEST_VERSION_V2);
        let (ContentState::Ready(v1), ContentState::Ready(v2)) = (v1, v2) else {
            panic!("两种版本都应读出 Ready");
        };
        assert_eq!(v1.normalized.record_count, 3, "v1 把快照记录也算作内容");
        assert_eq!(v2.normalized.record_count, 2, "v2 应跳过快照记录");
        assert_ne!(
            v1.normalized.total_digest, v2.normalized.total_digest,
            "不同归一版本必须给出不同摘要（否则版本机制形同虚设）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn supported_normalization_versions_accept_legacy_and_new() {
        // 过渡期：v1（存量基线）与 v2（新基线）都必须能读出来，否则存量组会集体失效。
        assert!(is_supported_normalization_version(DIGEST_VERSION_V1));
        assert!(is_supported_normalization_version(DIGEST_VERSION_V2));
        assert!(!is_supported_normalization_version(0));
        assert!(!is_supported_normalization_version(3));
    }

    #[test]
    fn digest_v2_ignores_snapshot_and_queue_records() {
        let cid = "sess-v2-noise";
        let base = sample_body(cid);
        let noise_head = serde_json::json!({
            "type": "file-history-snapshot",
            "sessionId": cid,
            "snapshot": {"trackedFileBackups": {}},
        })
        .to_string();
        let noise_tail =
            serde_json::json!({"type": "queue-operation", "sessionId": cid, "op": "x"}).to_string();
        let with_noise = format!("{noise_head}\n{}\n{noise_tail}\n", base.trim_end());

        let v1 = normalize_jsonl(&with_noise, cid).unwrap();
        let v2 = normalize_jsonl_v2(&with_noise, cid).unwrap();
        let plain = normalize_jsonl_v2(&base, cid).unwrap();
        assert_eq!(v1.record_count, 4, "v1 把噪声记录也算作内容");
        assert_eq!(v2.record_count, 2, "v2 应跳过快照与队列记录");
        assert_eq!(
            v2.total_digest, plain.total_digest,
            "剥离噪声后的摘要应与不含噪声的正文一致"
        );
    }

    #[test]
    fn digest_v2_exposes_that_copy_rewrites_message_text() {
        let src_id = "sess-v2-src";
        let dst_id = "sess-v2-dst";
        // 源：正文里提到了自己的会话 id（真实场景：用户把 id 粘进对话）
        let src_line = serde_json::json!({
            "type": "user",
            "sessionId": src_id,
            "text": format!("我的会话 id 是 {src_id}"),
        })
        .to_string();
        // 当前复制实现按行整体替换，正文里的 id 也会被换成目标 id
        let dst_line = src_line.replace(src_id, dst_id);

        // v1：两边都把各自的 id 归一成标记，于是判定为"一致"——差异被抹平
        assert_eq!(
            normalize_jsonl(&src_line, src_id).unwrap().total_digest,
            normalize_jsonl(&dst_line, dst_id).unwrap().total_digest,
            "v1 看不出副本改写了正文"
        );
        // v2：字段级归一，正文里的差异如实暴露
        assert_ne!(
            normalize_jsonl_v2(&src_line, src_id).unwrap().total_digest,
            normalize_jsonl_v2(&dst_line, dst_id).unwrap().total_digest,
            "v2 必须暴露正文被改写这件事"
        );
    }

    #[test]
    fn digest_v2_matches_copy_after_id_rewrite() {
        let src_id = "sess-v2-src";
        let dst_id = "sess-v2-dst";
        assert_eq!(
            normalize_jsonl_v2(&sample_body(src_id), src_id)
                .unwrap()
                .total_digest,
            normalize_jsonl_v2(&sample_body(dst_id), dst_id)
                .unwrap()
                .total_digest,
            "仅会话 id 不同时，v2 摘要应一致——这是副本与原件比较的基础"
        );
    }

    // -----------------------------------------------------------------------
    // 内容版本
    // -----------------------------------------------------------------------

    /// 归一化只替换本副本自己的 sessionId；其它 sessionId 保留 → 产生保守差异。
    #[test]
    fn normalize_replaces_only_own_session_id() {
        let other = "not-a-preview-token";
        let own = "session-test-id";

        let left = format!(
            "{}\n",
            format_args!(r#"{{"sessionId":"{own}","parentSessionId":"{other}"}}"#)
        );
        let right = format!(
            "{}\n",
            format_args!(r#"{{"sessionId":"{own}","parentSessionId":"other-test-session"}}"#)
        );
        let left = normalize_jsonl(&left, own).unwrap();
        let right = normalize_jsonl(&right, own).unwrap();
        assert_ne!(
            left.total_digest, right.total_digest,
            "第二个 sessionId 必须保留并参与摘要"
        );

        // 只有本副本 id 不同 → 归一化后完全一致。
        let copy = format!(
            "{}\n",
            format_args!(r#"{{"sessionId":"{other}","text":"x"}}"#)
        );
        let original = format!(
            "{}\n",
            format_args!(r#"{{"sessionId":"{own}","text":"x"}}"#)
        );
        let copy = normalize_jsonl(&copy, other).unwrap();
        let original = normalize_jsonl(&original, own).unwrap();
        assert_eq!(copy.total_digest, original.total_digest);
        assert_eq!(copy.line_digests, original.line_digests);
    }

    /// 顺序与重复次数参与摘要，不能按 id 去重。
    #[test]
    fn normalize_keeps_order_and_duplicates() {
        let own = "session-test-id";
        let line_a = r#"{"sessionId":"session-test-id","text":"a"}"#;
        let line_b = r#"{"sessionId":"session-test-id","text":"b"}"#;

        let ab = normalize_jsonl(&format!("{line_a}\n{line_b}\n"), own).unwrap();
        let ba = normalize_jsonl(&format!("{line_b}\n{line_a}\n"), own).unwrap();
        assert_ne!(ab.total_digest, ba.total_digest, "重排必须产生不同摘要");

        let duplicated = normalize_jsonl(&format!("{line_a}\n{line_a}\n{line_b}\n"), own).unwrap();
        assert_eq!(duplicated.record_count, 3);
        assert_ne!(ab.total_digest, duplicated.total_digest);
        // 重复行不去重：逐行摘要允许出现重复项。
        assert_eq!(duplicated.line_digests[0], duplicated.line_digests[1]);
    }

    /// 键序变化是保守差异（本工具不重排用户内容）。
    #[test]
    fn normalize_treats_key_order_change_as_difference() {
        let own = "session-test-id";
        let a = normalize_jsonl(&format!(r#"{{"sessionId":"{own}","text":"x"}}"#), own).unwrap();
        let b = normalize_jsonl(&format!(r#"{{"text":"x","sessionId":"{own}"}}"#), own).unwrap();
        assert_ne!(a.total_digest, b.total_digest, "键序变化应保守视为差异");
    }

    /// 空 / 非法 / 截断一律 Unavailable；文件缺失才是 Missing。
    #[test]
    fn content_state_rejects_empty_invalid_and_truncated() {
        let dir = TempDir::new("content");
        let own = "session-test-id";

        let missing = dir.path().join("missing.jsonl");
        assert_eq!(read_content_snapshot(&missing, own), ContentState::Missing);

        for (name, text) in [
            ("empty", ""),
            ("blank", "   \n"),
            ("not-json", "hello\n"),
            ("truncated", "{\"sessionId\":\"x\"\n"),
            ("blank-line", "{\"a\":1}\n\n{\"b\":2}\n"),
        ] {
            let path = dir.path().join(format!("{name}.jsonl"));
            std::fs::write(&path, text).unwrap();
            assert!(
                matches!(
                    read_content_snapshot(&path, own),
                    ContentState::Unavailable(_)
                ),
                "{name} 必须判为不可验证"
            );
        }

        let ok = dir.path().join("ok.jsonl");
        std::fs::write(&ok, sample_body(own)).unwrap();
        assert!(matches!(
            read_content_snapshot(&ok, own),
            ContentState::Ready(_)
        ));

        // 末尾多几个换行不算截断；中间空行仍算异常。
        let trailing = dir.path().join("trailing.jsonl");
        std::fs::write(&trailing, format!("{}\n\n", sample_body(own).trim_end())).unwrap();
        match read_content_snapshot(&trailing, own) {
            ContentState::Ready(snapshot) => assert_eq!(snapshot.normalized.record_count, 2),
            other => panic!("末尾换行应容忍，实际 {other:?}"),
        }
    }

    /// 全文摘要覆盖空白变化；归一化摘要不受空白影响。
    #[test]
    fn full_digest_covers_raw_bytes_while_normalized_ignores_spacing() {
        let own = "session-test-id";
        let base = format!(r#"{{"sessionId":"{own}","text":"x"}}"#);
        let padded = format!("{{ \"sessionId\":\"{own}\", \"text\":\"x\" }}");
        let a = normalize_jsonl(&format!("{base}\n"), own).unwrap();
        let b = normalize_jsonl(&format!("{padded}\n"), own).unwrap();
        assert_ne!(a.total_digest, b.total_digest);
        assert_ne!(
            full_digest_of(base.as_bytes()),
            full_digest_of(padded.as_bytes())
        );
        assert_eq!(
            full_digest_of(base.as_bytes()),
            full_digest_of(base.as_bytes())
        );
    }

    /// v1 摘要算法的输出必须永久稳定：新增版本只能加 v2/v3，不能改 v1 的既有结果，
    /// 否则机器上所有存量基线会在升级瞬间失效。
    #[test]
    fn digest_is_stable_for_fixed_content() {
        let normalized =
            normalize_jsonl_versioned("{\"a\":1}\n", "sess", DIGEST_VERSION_V1).unwrap();
        assert_eq!(normalized.record_count, 1);
        // 当前**写入**版本已升到 v2；存量数据仍按记录里的 v1 比对。
        assert_eq!(NORMALIZATION_VERSION, DIGEST_VERSION_V2);
        assert_eq!(
            normalized.line_digests[0],
            "37b3e6066c98ad57f90d4c840524b677383e4bc21f1e562e1426b753eb1e08f8"
        );
        assert_eq!(
            normalized.total_digest,
            "3e1fed6dd7560c99d45e5561fb26f645ef539a8fe7ce11b2df67c5b0ed9487d6"
        );
        // 总摘要可由行摘要重算，篡改后的基线因此自曝不一致。
        assert_eq!(
            total_digest_of(&normalized.line_digests),
            normalized.total_digest
        );
        assert_ne!(
            total_digest_of(&["00".to_string()]),
            normalized.total_digest
        );
        assert_eq!(
            full_digest_of(b"{\"a\":1}\n"),
            "e346432021b04179518d9614f3560ccd71354a4ee101ddcb893d6959a9d6301c"
        );
    }

    #[test]
    fn ordered_prefix_helpers() {
        let base = vec!["a".to_string(), "b".to_string()];
        let extended = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let reordered = vec!["b".to_string(), "a".to_string()];
        assert!(is_ordered_prefix(&base, &extended));
        assert!(is_ordered_prefix(&base, &base));
        assert!(!is_ordered_prefix(&extended, &base));
        assert!(!is_ordered_prefix(&reordered, &extended));
        assert!(is_strict_ordered_extension(&base, &extended));
        assert!(!is_strict_ordered_extension(&base, &base));
    }

    // -----------------------------------------------------------------------
    // 关联存储
    // -----------------------------------------------------------------------

    /// 基线清理：被组引用的保留，没人引用的搬走（可还原），dry-run 不动文件。
    #[test]
    fn prune_orphan_baselines_keeps_referenced_and_moves_the_rest() {
        let dir = TempDir::new("prune-baselines");
        let paths = temp_paths(&dir);
        // 先建关联库：库里没有主文件却已有 session-links/ 内容时，load_store 会把
        // 这些文件当成「未完成写入的痕迹」而拒绝——这是有意的保护，不是 bug。
        // pairBases 必须指向组内真实存在的成员，否则存储层会拒绝保存（有校验）。
        let mut group = group_with_members(
            "g-1",
            vec![
                member("uid-a", "sess-1", MemberState::Active),
                member("uid-b", "sess-2", MemberState::Active),
            ],
        );
        group.pair_bases.push(PairBase {
            member_ids: ["m-uid-a-sess-1".to_string(), "m-uid-b-sess-2".to_string()],
            baseline_ref: "keep-me".to_string(),
            normalization_version: DIGEST_VERSION_V2,
        });
        with_link_store_write(&paths, |store| {
            store.groups.push(group.clone());
            Ok(())
        })
        .unwrap();

        let baselines = paths.baselines_dir();
        std::fs::create_dir_all(&baselines).unwrap();
        std::fs::write(baselines.join("keep-me.json"), br#"{"version":1}"#).unwrap();
        std::fs::write(baselines.join("orphan-1.json"), vec![b'x'; 32]).unwrap();
        std::fs::write(baselines.join("orphan-2.json"), vec![b'x'; 16]).unwrap();
        std::fs::write(baselines.join("notes.txt"), b"not json").unwrap();

        // dry-run：只统计，文件一个不动。
        let preview = prune_orphan_baselines(&paths, false).unwrap();
        assert_eq!(preview.orphan_files, 2);
        assert_eq!(preview.orphan_bytes, 48);
        assert_eq!(preview.referenced_files, 1);
        assert_eq!(preview.moved_files, 0);
        assert!(preview.pruned_dir.is_none());
        assert!(baselines.join("orphan-1.json").is_file());

        // 执行：孤立文件搬进 baselines-pruned/<ts>/，被引用的留下。
        let applied = prune_orphan_baselines(&paths, true).unwrap();
        assert_eq!(applied.moved_files, 2);
        assert!(baselines.join("keep-me.json").is_file());
        assert!(!baselines.join("orphan-1.json").exists());
        assert!(!baselines.join("orphan-2.json").exists());
        // 非 json 文件不参与清理。
        assert!(baselines.join("notes.txt").is_file());
        let pruned = PathBuf::from(applied.pruned_dir.expect("执行后必须给出目录"));
        assert!(pruned.join("manifest.json").is_file());
        assert!(pruned.join("orphan-1.json").is_file());
    }

    /// 被操作日志文本提及的 ref 也必须保留：日志是中断恢复的依据，不能只认组引用。
    #[test]
    fn prune_keeps_baselines_mentioned_in_operation_logs() {
        let dir = TempDir::new("prune-baselines-ops");
        let paths = temp_paths(&dir);
        with_link_store_write(&paths, |store| {
            store.groups.push(group_with_members(
                "g-1",
                vec![member("uid-a", "sess-1", MemberState::Active)],
            ));
            Ok(())
        })
        .unwrap();
        let baselines = paths.baselines_dir();
        std::fs::create_dir_all(&baselines).unwrap();
        std::fs::write(baselines.join("in-log.json"), b"{}").unwrap();
        let ops = paths.session_links_dir().join("operations");
        std::fs::create_dir_all(&ops).unwrap();
        std::fs::write(
            ops.join("op-1.json"),
            br#"{"baselineRef":"in-log","phase":"pending"}"#,
        )
        .unwrap();

        let outcome = prune_orphan_baselines(&paths, false).unwrap();
        assert_eq!(outcome.orphan_files, 0, "日志里提到过就必须保留");
        assert!(baselines.join("in-log.json").is_file());
    }

    #[test]
    fn store_initializes_missing_then_round_trips_with_revision() {
        let dir = TempDir::new("store-round-trip");
        let paths = temp_paths(&dir);
        assert!(matches!(load_store(&paths), StoreState::Missing));

        let revision = with_link_store_write(&paths, |store| {
            store.groups.push(group_with_members(
                "g-1",
                vec![member("uid-a", "sess-1", MemberState::Active)],
            ));
            Ok(store.revision)
        })
        .unwrap();
        assert_eq!(revision, 0, "首次写入前 revision 为 0");

        match load_store(&paths) {
            StoreState::Ready(store) => {
                assert_eq!(store.version, LINK_STORE_VERSION);
                assert_eq!(store.revision, 1);
                assert_eq!(store.groups.len(), 1);
            }
            other => panic!("期望 Ready，实际 {other:?}"),
        }
    }

    #[test]
    fn store_corrupt_or_unknown_version_is_unavailable_and_preserved() {
        let dir = TempDir::new("store-corrupt");
        let paths = temp_paths(&dir);
        std::fs::create_dir_all(&paths.store_root).unwrap();

        for (name, content) in [
            ("corrupt", "not-json".to_string()),
            (
                "unknown-version",
                r#"{"version":99,"revision":1,"groups":[]}"#.to_string(),
            ),
        ] {
            std::fs::write(paths.session_links_file(), &content).unwrap();
            assert!(
                matches!(load_store(&paths), StoreState::Unavailable(_)),
                "{name} 必须判为不可用"
            );
            let write = with_link_store_write(&paths, |store| {
                store.groups.push(group_with_members("g-x", vec![]));
                Ok(())
            });
            assert!(write.is_err(), "{name} 时必须禁写");
            assert_eq!(
                std::fs::read_to_string(paths.session_links_file()).unwrap(),
                content,
                "{name}：必须保留现场，不得覆盖"
            );
        }
    }

    /// 权限错误（读不了主文件）→ 不可用且禁写。
    #[cfg(unix)]
    #[test]
    fn store_permission_denied_is_unavailable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("store-perm");
        let paths = temp_paths(&dir);
        std::fs::create_dir_all(&paths.store_root).unwrap();
        std::fs::write(paths.session_links_file(), json_store(vec![])).unwrap();
        std::fs::set_permissions(
            paths.session_links_file(),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        if std::fs::read_to_string(paths.session_links_file()).is_ok() {
            // root / 特殊 ACL 环境读得到，跳过（不误报）。
            std::fs::set_permissions(
                paths.session_links_file(),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            return;
        }
        assert!(matches!(load_store(&paths), StoreState::Unavailable(_)));
        assert!(with_link_store_write(&paths, |_| Ok(())).is_err());
        std::fs::set_permissions(
            paths.session_links_file(),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
    }

    /// 主文件缺失但残留未完成操作 → 不可用（不得当成空表初始化）。
    #[test]
    fn store_missing_file_with_unfinished_operation_is_unavailable() {
        let dir = TempDir::new("store-residual");
        let paths = temp_paths(&dir);
        save_operation(
            &paths,
            &operation("op-1", OpPhase::BodyWritten, "uid-b", "sess-b"),
        )
        .unwrap();
        assert!(matches!(load_store(&paths), StoreState::Unavailable(_)));

        // 已完成的痕迹不算残留：可以按首次初始化。
        save_operation(
            &paths,
            &operation("op-2", OpPhase::Completed, "uid-b", "sess-b"),
        )
        .unwrap();
        std::fs::remove_file(paths.operations_dir().join("op-1.json")).unwrap();
        assert!(matches!(load_store(&paths), StoreState::Missing));
    }

    /// 主文件缺失但残留基线文件 → 不可用（不得当成空表初始化并覆盖现场）。
    #[test]
    fn store_missing_file_with_orphan_baseline_is_unavailable() {
        let dir = TempDir::new("store-baseline-residual");
        let paths = temp_paths(&dir);
        let normalized = normalize_jsonl("{\"a\":1}\n", "sess").unwrap();
        save_baseline(&paths, "base-orphan", &normalized).unwrap();

        assert!(matches!(load_store(&paths), StoreState::Unavailable(_)));
        assert!(with_link_store_write(&paths, |_| Ok(())).is_err());
        assert!(!paths.session_links_file().exists(), "不得重建空表覆盖现场");
        assert!(
            paths.baselines_dir().join("base-orphan.json").exists(),
            "必须保留基线现场"
        );
    }

    #[test]
    fn store_rejects_invariant_violations() {
        let dir = TempDir::new("store-invariant");
        let paths = temp_paths(&dir);
        std::fs::create_dir_all(&paths.store_root).unwrap();

        // 同账号两个 active 成员。
        let two_active = json_store(vec![group_with_members(
            "g-1",
            vec![
                member("uid-b", "sess-b1", MemberState::Active),
                member("uid-b", "sess-b2", MemberState::Active),
            ],
        )]);
        std::fs::write(paths.session_links_file(), two_active).unwrap();
        assert!(matches!(load_store(&paths), StoreState::Unavailable(_)));

        // 同一会话身份出现在两个组。
        let duplicated = json_store(vec![
            group_with_members("g-1", vec![member("uid-a", "sess-1", MemberState::Active)]),
            group_with_members("g-2", vec![member("uid-a", "sess-1", MemberState::Active)]),
        ]);
        std::fs::write(paths.session_links_file(), duplicated).unwrap();
        assert!(matches!(load_store(&paths), StoreState::Unavailable(_)));
    }

    fn json_store(groups: Vec<LinkGroup>) -> String {
        let store = LinkStore {
            version: LINK_STORE_VERSION,
            revision: 1,
            groups,
        };
        serde_json::to_string_pretty(&store).unwrap()
    }

    /// 旧存储（成员没有 `variant` 字段）载入时用组级档位回填，行为与改造前一致。
    #[test]
    fn sanitize_drops_invalid_pair_bases_and_empty_groups() {
        let mut group = group_with_members(
            "g-valid",
            vec![member("uid-a", "sess-1", MemberState::Active)],
        );
        group.pair_bases.push(PairBase {
            member_ids: ["m-a".to_string(), "m-missing".to_string()],
            baseline_ref: "base-missing".to_string(),
            normalization_version: 1,
        });
        let mut store = LinkStore {
            version: LINK_STORE_VERSION,
            revision: 1,
            groups: vec![group, group_with_members("g-empty", Vec::new())],
        };

        sanitize_store(&mut store);

        assert_eq!(store.groups.len(), 1);
        assert_eq!(store.groups[0].id, "g-valid");
        assert!(store.groups[0].pair_bases.is_empty());
        validate_store(&store).expect("清理后的存储应通过不变量校验");
    }

    #[test]
    fn repair_store_backs_up_and_prunes_invalid_metadata() {
        let dir = TempDir::new("repair-store");
        let paths = temp_paths(&dir);
        std::fs::create_dir_all(&paths.store_root).unwrap();
        let mut group = group_with_members(
            "g-valid",
            vec![member("uid-a", "sess-1", MemberState::Active)],
        );
        group.pair_bases.push(PairBase {
            member_ids: ["m-a".to_string(), "m-missing".to_string()],
            baseline_ref: "base-missing".to_string(),
            normalization_version: 1,
        });
        std::fs::write(paths.session_links_file(), json_store(vec![group])).unwrap();

        let report = repair_store(&paths).unwrap();
        assert_eq!(report["changed"], true);
        assert_eq!(report["pairBasesAfter"], 0);
        assert!(std::path::Path::new(report["backup"].as_str().unwrap()).is_file());

        let StoreState::Ready(store) = load_store(&paths) else {
            panic!("修复后的存储应可读");
        };
        assert_eq!(store.revision, 2);
        assert!(store.groups[0].pair_bases.is_empty());
    }

    #[test]
    fn load_backfills_member_variant_from_group() {
        let dir = TempDir::new("member-variant-backfill");
        let paths = temp_paths(&dir);
        std::fs::create_dir_all(&paths.store_root).unwrap();

        // 手工写入"旧版"存储：AI 档位的组，成员没有 variant 字段。
        let legacy = serde_json::json!({
            "version": LINK_STORE_VERSION,
            "revision": 3,
            "groups": [{
                "id": "g-legacy",
                "variant": "ai",
                "createdAt": 1,
                "members": [{
                    "memberId": "m-1",
                    "uid": "uid-a",
                    "sessionId": "sess-1",
                    "state": "active",
                    "linkedAt": 1
                }],
                "pairBases": []
            }]
        });
        std::fs::write(paths.session_links_file(), legacy.to_string()).unwrap();

        let StoreState::Ready(store) = load_store(&paths) else {
            panic!("旧存储应当可读（成员档位由组级回填）");
        };
        let group = &store.groups[0];
        assert_eq!(group.members[0].variant, Some(WbVariant::Ai));
        assert_eq!(member_variant(group, &group.members[0]), WbVariant::Ai);
    }

    /// 跨档组：成员各自保存档位；身份查找与一致性校验按成员档位匹配。
    #[test]
    fn cross_variant_group_members_keep_own_variant() {
        let mut cn = member("uid-cn", "sess-cn", MemberState::Active);
        cn.variant = Some(WbVariant::Cn);
        let mut ai = member("uid-ai", "sess-ai", MemberState::Active);
        ai.variant = Some(WbVariant::Ai);
        let store = LinkStore {
            version: LINK_STORE_VERSION,
            revision: 1,
            groups: vec![group_with_members("g-cross", vec![cn, ai])],
        };

        validate_store(&store).expect("跨档组应通过一致性校验");
        assert!(find_group_for_identity(&store, WbVariant::Ai, "uid-ai", "sess-ai").is_some());
        assert!(find_group_for_identity(&store, WbVariant::Cn, "uid-cn", "sess-cn").is_some());
        // 身份必须带档位：拿另一档身份查同一成员不命中。
        assert!(find_group_for_identity(&store, WbVariant::Cn, "uid-ai", "sess-ai").is_none());
        assert!(find_group_for_identity(&store, WbVariant::Ai, "uid-cn", "sess-cn").is_none());
    }

    /// 显式档位随存储往返保留（写回后重新载入仍是成员自己的档位）。
    /// 旧版操作记录（没有 `sourceVariant` 字段）可正常载入：一律按同档处理。
    #[test]
    fn legacy_operation_without_source_variant_deserializes() {
        let legacy = serde_json::json!({
            "version": OPERATION_VERSION,
            "operationId": "op-legacy",
            "kind": "copy",
            "variant": "cn",
            "groupId": "g-1",
            "source": {"uid": "uid-a", "sessionId": "sess-1"},
            "target": {"uid": "uid-b", "sessionId": "sess-b"},
            "expectedContentDigest": "d",
            "expectedRecordCount": 1,
            "phase": "prepared",
            "backup": null,
            "createdAt": 1,
            "updatedAt": 1
        });
        let operation: Operation = serde_json::from_value(legacy).unwrap();
        assert_eq!(operation.source_variant, None);
        assert_eq!(operation.variant, WbVariant::Cn);
    }

    #[test]
    fn explicit_member_variant_round_trips() {
        let dir = TempDir::new("member-variant-roundtrip");
        let paths = temp_paths(&dir);
        let mut ai = member("uid-ai", "sess-ai", MemberState::Active);
        ai.variant = Some(WbVariant::Ai);
        let mut cn = member("uid-cn", "sess-cn", MemberState::Active);
        cn.variant = Some(WbVariant::Cn);
        with_link_store_write(&paths, |store| {
            store
                .groups
                .push(group_with_members("g-cross", vec![ai, cn]));
            Ok(())
        })
        .unwrap();

        let StoreState::Ready(store) = load_store(&paths) else {
            panic!("写回后应可重新载入");
        };
        let members = &store.groups[0].members;
        assert_eq!(members[0].variant, Some(WbVariant::Ai));
        assert_eq!(members[1].variant, Some(WbVariant::Cn));
    }

    #[test]
    fn add_active_member_supersedes_previous_active_only() {
        let mut group =
            group_with_members("g-1", vec![member("uid-b", "sess-b1", MemberState::Active)]);
        add_active_member(&mut group, member("uid-b", "sess-b2", MemberState::Active));
        assert_eq!(
            group
                .members
                .iter()
                .filter(|m| m.uid == "uid-b" && m.state == MemberState::Active)
                .count(),
            1
        );
        assert_eq!(
            group
                .members
                .iter()
                .find(|m| m.session_id == "sess-b1")
                .unwrap()
                .state,
            MemberState::Superseded
        );

        // 不自动复活：显式置回 active 才恢复。
        assert!(set_member_state(
            &mut group,
            "m-uid-b-sess-b1",
            MemberState::Active
        ));
        assert_eq!(
            group
                .members
                .iter()
                .filter(|m| m.state == MemberState::Active)
                .count(),
            2
        );
    }

    #[test]
    fn active_session_ids_only_returns_active_members_across_groups() {
        let dir = TempDir::new("active-sessions");
        let paths = temp_paths(&dir);
        with_link_store_write(&paths, |store| {
            store.groups.push(group_with_members(
                "g-1",
                vec![
                    member("uid-a", "sess-active", MemberState::Active),
                    member("uid-a", "sess-superseded", MemberState::Superseded),
                    member("uid-b", "sess-stale", MemberState::Stale),
                ],
            ));
            store.groups.push(group_with_members(
                "g-2",
                vec![member("uid-c", "sess-active-2", MemberState::Active)],
            ));
            Ok(())
        })
        .unwrap();

        let ids = active_session_ids(&paths);
        assert_eq!(ids.len(), 2);
        assert!(ids.contains("sess-active"));
        assert!(ids.contains("sess-active-2"));
        assert!(!ids.contains("sess-superseded"), "已替换成员不参与保护");
        assert!(!ids.contains("sess-stale"), "失效成员不参与保护");

        // 存储不存在 = 从未建立关联：允许删除，保护集合为空。
        let missing = temp_paths(&TempDir::new("active-sessions-missing"));
        assert!(active_session_ids(&missing).is_empty());
        assert!(protected_session_ids(&missing).unwrap().is_empty());

        // 主表缺失但残留基线 = 关联存储不可用：必须报错，不能当成「没有关联」继续删会话。
        let broken = temp_paths(&TempDir::new("active-sessions-broken"));
        let normalized = normalize_jsonl("{\"a\":1}\n", "sess").unwrap();
        save_baseline(&broken, "orphan-baseline", &normalized).unwrap();
        assert!(protected_session_ids(&broken).is_err());
    }

    #[test]
    fn pair_bases_are_per_member_pair_and_updates_are_directed() {
        let mut group = group_with_members(
            "g-1",
            vec![
                member("uid-a", "sess-1", MemberState::Active),
                member("uid-b", "sess-b", MemberState::Active),
                member("uid-c", "sess-c", MemberState::Active),
            ],
        );
        set_pair_base(&mut group, "m-uid-a-sess-1", "m-uid-b-sess-b", "base-ab", 1);
        set_pair_base(&mut group, "m-uid-a-sess-1", "m-uid-c-sess-c", "base-ac", 1);
        assert_eq!(group.pair_bases.len(), 2);

        // 无序查找：任一方向都能定位同一对。
        assert_eq!(
            find_pair_base(&group, "m-uid-b-sess-b", "m-uid-a-sess-1")
                .unwrap()
                .baseline_ref,
            "base-ab"
        );

        // 定向更新 A/B 不触碰 A/C。
        set_pair_base(
            &mut group,
            "m-uid-a-sess-1",
            "m-uid-b-sess-b",
            "base-ab2",
            1,
        );
        assert_eq!(
            find_pair_base(&group, "m-uid-a-sess-1", "m-uid-b-sess-b")
                .unwrap()
                .baseline_ref,
            "base-ab2"
        );
        assert_eq!(
            find_pair_base(&group, "m-uid-a-sess-1", "m-uid-c-sess-c")
                .unwrap()
                .baseline_ref,
            "base-ac"
        );
        assert_eq!(group.pair_bases.len(), 2);
    }

    #[test]
    fn baseline_inheritance_requires_verified_prefix() {
        let dir = TempDir::new("baseline-inherit");
        let paths = temp_paths(&dir);
        let own = "session-test-id";
        let body = sample_body(own);
        let full = normalize_jsonl(&body, own).unwrap();

        let record = save_baseline(&paths, "base-ab", &full).unwrap();
        assert!(record.is_self_consistent());
        assert_eq!(
            load_baseline(&paths, "base-ab").unwrap().record_count,
            full.record_count
        );

        let pair = PairBase {
            member_ids: ["m-a".to_string(), "m-b".to_string()],
            baseline_ref: "base-ab".to_string(),
            normalization_version: NORMALIZATION_VERSION,
        };
        // 来源内容包含该基线（等价）→ 可继承。
        assert!(inheritable_baseline(&paths, &pair, &full.line_digests).is_some());

        // 来源内容以该基线为前缀（有序追加）→ 可继承。
        let mut extended = full.line_digests.clone();
        extended.push("later".to_string());
        assert!(inheritable_baseline(&paths, &pair, &extended).is_some());

        // 来源内容短于基线 / 顺序不同 → 不可证明，不继承。
        assert!(inheritable_baseline(&paths, &pair, &full.line_digests[..1]).is_none());
        let mut reordered = full.line_digests.clone();
        reordered.reverse();
        if reordered != full.line_digests {
            assert!(inheritable_baseline(&paths, &pair, &reordered).is_none());
        }

        // 基线文件不存在 → 不可验证（Unknown），不继承。
        let missing_pair = PairBase {
            member_ids: ["m-a".to_string(), "m-c".to_string()],
            baseline_ref: "base-missing".to_string(),
            normalization_version: NORMALIZATION_VERSION,
        };
        assert!(inheritable_baseline(&paths, &missing_pair, &full.line_digests).is_none());

        // 基线文件损坏 / 版本不符 → 不可验证。
        std::fs::write(paths.baselines_dir().join("base-ab.json"), "not-json").unwrap();
        assert!(inheritable_baseline(&paths, &pair, &full.line_digests).is_none());
    }

    // -----------------------------------------------------------------------
    // 操作日志与锁
    // -----------------------------------------------------------------------

    #[test]
    fn operations_round_trip_filter_by_variant_and_prune() {
        let dir = TempDir::new("ops");
        let paths = temp_paths(&dir);
        save_operation(
            &paths,
            &operation("op-cn", OpPhase::Prepared, "uid-b", "s1"),
        )
        .unwrap();
        let mut ai = operation("op-ai", OpPhase::Prepared, "uid-b", "s2");
        ai.variant = WbVariant::Ai;
        save_operation(&paths, &ai).unwrap();
        save_operation(
            &paths,
            &operation("op-done", OpPhase::Completed, "uid-b", "s3"),
        )
        .unwrap();

        let pending = pending_operations(&paths, WbVariant::Cn);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].operation_id, "op-cn");
        assert_eq!(pending_operations(&paths, WbVariant::Ai).len(), 1);

        assert!(find_pending_operation(&pending, "uid-a", "sess-1", "uid-b").is_some());
        assert!(find_pending_operation(&pending, "uid-a", "sess-1", "uid-c").is_none());

        // 损坏的操作文件必须显式上报，不能当成没有。
        std::fs::write(paths.operations_dir().join("broken.json"), "not-json").unwrap();
        assert_eq!(scan_operations(&paths).problems.len(), 1);

        // 清理只删已完成的历史，保留未完成。
        for index in 0..5 {
            let mut done = operation(&format!("done-{index}"), OpPhase::Completed, "uid-b", "s9");
            done.updated_at = 100 + index;
            save_operation(&paths, &done).unwrap();
        }
        assert!(prune_operations(&paths, WbVariant::Cn, 2) >= 4);
        assert!(paths.operations_dir().join("op-cn.json").exists());
    }

    /// 仍被维护记录引用的操作日志不得被数量裁剪丢弃：补清理的唯一依据必须保留。
    #[test]
    fn prune_operations_keeps_logs_referenced_by_lifecycle_records() {
        let dir = TempDir::new("prune-lifecycle");
        let paths = temp_paths(&dir);
        let kept_id = uuid::Uuid::new_v4().to_string();
        let drop_id = uuid::Uuid::new_v4().to_string();
        save_operation(
            &paths,
            &operation(&kept_id, OpPhase::Completed, "uid-b", "s1"),
        )
        .unwrap();
        save_operation(
            &paths,
            &operation(&drop_id, OpPhase::Completed, "uid-b", "s2"),
        )
        .unwrap();
        session_backup::save_lifecycle(
            &paths,
            &session_backup::BackupLifecycle {
                version: session_backup::LIFECYCLE_VERSION,
                operation_id: kept_id.clone(),
                variant: WbVariant::Cn,
                kind: "copy".to_string(),
                state: session_backup::BackupState::CleanupPending,
                created_at: 1,
                updated_at: 1,
                last_error: Some("临时目录删除失败：权限不足".to_string()),
                session_id: None,
                title: None,
            },
        )
        .unwrap();

        // keep = 0：普通已完成日志被裁剪，带维护记录的那条必须留下。
        let removed = prune_operations(&paths, WbVariant::Cn, 0);
        assert_eq!(removed, 1);
        let ids: Vec<String> = scan_operations(&paths)
            .operations
            .into_iter()
            .map(|operation| operation.operation_id)
            .collect();
        assert_eq!(ids, vec![kept_id]);
    }

    /// 维护记录损坏时状态不明：不得把「解析失败的记录」当成未引用而去裁剪日志。
    #[test]
    fn prune_operations_skips_when_lifecycle_scan_is_incomplete() {
        let dir = TempDir::new("prune-damaged");
        let paths = temp_paths(&dir);
        let drop_id = uuid::Uuid::new_v4().to_string();
        save_operation(
            &paths,
            &operation(&drop_id, OpPhase::Completed, "uid-b", "s1"),
        )
        .unwrap();
        let lifecycle_dir = session_backup::lifecycle_root(&paths, WbVariant::Cn);
        std::fs::create_dir_all(&lifecycle_dir).unwrap();
        std::fs::write(lifecycle_dir.join("broken.json"), b"{not json").unwrap();

        let removed = prune_operations(&paths, WbVariant::Cn, 0);
        assert_eq!(removed, 0, "扫描不完整时不得裁剪任何操作日志");
        assert!(paths
            .operations_dir()
            .join(format!("{drop_id}.json"))
            .exists());
    }

    /// 锁失败文案前缀常量与 [`LockError::message`] 的输出一致：宿主据此判断锁失败，
    /// 不再嗅探整句错误文案。
    #[test]
    fn lock_failure_prefixes_match_error_messages() {
        let busy = LockError::Busy.message(VARIANT_OPS_LOCK_NAME);
        assert!(busy.starts_with(LOCK_BUSY_MESSAGE_PREFIX), "{busy}");
        let unavailable =
            LockError::Unavailable("磁盘异常".to_string()).message(VARIANT_OPS_LOCK_NAME);
        assert!(
            unavailable.starts_with(LOCK_UNAVAILABLE_MESSAGE_PREFIX),
            "{unavailable}"
        );
        // 其它锁对象的文案不得被误判成档位锁失败。
        assert!(!LockError::Busy
            .message("关联存储")
            .starts_with(LOCK_BUSY_MESSAGE_PREFIX));
    }

    #[test]
    fn second_lock_handle_is_busy_until_first_releases() {
        let dir = TempDir::new("lock-fd");
        let path = dir.path().join("a.lock");
        let held = try_lock_file(&path).unwrap();
        match try_lock_file(&path) {
            Err(LockError::Busy) => {}
            Err(LockError::Unavailable(reason)) => panic!("期望 Busy，实际 Unavailable: {reason}"),
            Ok(_) => panic!("第二个句柄不应拿到同一把锁"),
        }
        drop(held);
        assert!(try_lock_file(&path).is_ok());
    }

    /// 子进程助手：设置 WB_SWITCH_TEST_HOLD_LOCK_MS 时持锁并写就绪文件。
    #[test]
    fn lock_holder_child_process() {
        let Ok(hold_ms) = std::env::var("WB_SWITCH_TEST_HOLD_LOCK_MS") else {
            return;
        };
        let lock_path = std::env::var("WB_SWITCH_TEST_LOCK_PATH").expect("lock path");
        let ready_path = std::env::var("WB_SWITCH_TEST_READY_PATH").expect("ready path");
        let _lock = try_lock_file(Path::new(&lock_path)).expect("child must acquire lock");
        std::fs::write(&ready_path, b"ready").unwrap();
        let hold_ms: u64 = hold_ms.parse().unwrap_or(2000);
        std::thread::sleep(Duration::from_millis(hold_ms));
    }

    /// 跨进程互斥：另一个进程持锁时本进程只能得到 Busy。
    #[test]
    fn cross_process_lock_is_busy() {
        let dir = TempDir::new("lock-proc");
        let lock_path = dir.path().join("cross.lock");
        let ready_path = dir.path().join("ready");
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let Ok(mut child) = std::process::Command::new(exe)
            .args([
                "--exact",
                "modules::session_link::tests::lock_holder_child_process",
                "--nocapture",
            ])
            .env("WB_SWITCH_TEST_HOLD_LOCK_MS", "2000")
            .env("WB_SWITCH_TEST_LOCK_PATH", &lock_path)
            .env("WB_SWITCH_TEST_READY_PATH", &ready_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return;
        };

        let mut waited_ms = 0u64;
        while !ready_path.exists() && waited_ms < 5000 {
            std::thread::sleep(Duration::from_millis(20));
            waited_ms += 20;
        }
        if !ready_path.exists() {
            // 子进程没起来（受限环境）：不误报，跳过。
            let _ = child.kill();
            let _ = child.wait();
            return;
        }

        match try_lock_file(&lock_path) {
            Err(LockError::Busy) => {}
            Err(LockError::Unavailable(reason)) => panic!("期望 Busy，实际 Unavailable: {reason}"),
            Ok(_) => panic!("跨进程必须互斥：另一个进程持锁时不应拿到锁"),
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    // -----------------------------------------------------------------------
    // 同步判定（design §3.2）
    // -----------------------------------------------------------------------

    /// `count` 条有序记录（index 递增，便于构造严格有序追加）。
    fn records(count: usize, from: usize) -> String {
        (from..from + count)
            .map(|index| format!("{{\"type\":\"assistant\",\"index\":{index}}}\n"))
            .collect()
    }

    /// 按给定 index 顺序构造正文（制造重排用）。
    fn records_in_order(order: &[usize]) -> String {
        order
            .iter()
            .map(|index| format!("{{\"type\":\"assistant\",\"index\":{index}}}\n"))
            .collect()
    }

    fn normalized_from(text: &str) -> NormalizedContent {
        normalize_jsonl(text, "sess").expect("测试正文必须可归一化")
    }

    fn content_from(text: &str) -> ContentState {
        ContentState::Ready(ContentSnapshot {
            text: text.to_string(),
            full_digest: full_digest_of(text.as_bytes()),
            normalized: normalized_from(text),
        })
    }

    fn baseline_from(text: &str) -> BaselineRecord {
        let normalized = normalized_from(text);
        BaselineRecord {
            version: BASELINE_VERSION,
            baseline_ref: "base-x".to_string(),
            normalization_version: NORMALIZATION_VERSION,
            created_at: 1,
            record_count: normalized.record_count,
            total_digest: normalized.total_digest,
            line_digests: normalized.line_digests,
        }
    }

    /// A 与 B 有序内容一致 → identical（无需基线；有基线也一样）。
    #[test]
    fn verdict_identical_does_not_write_body() {
        let body = records(4, 0);
        for baseline in [
            BaselineState::Missing,
            BaselineState::Ready(baseline_from(&body)),
        ] {
            let decision = decide_sync(&content_from(&body), &content_from(&body), &baseline);
            assert_eq!(decision.verdict, SyncVerdict::Identical);
            assert!(!decision.default_checked);
            assert!(decision.verdict.available_modes().is_empty());
            assert!(
                decision.reason.contains("不需要同步"),
                "{}",
                decision.reason
            );
        }
    }

    /// 快进样例：共同基线 X、B = X、A = X + 3 条有序记录 → 默认勾选，extraB = 0。
    /// 该场景由「B 是 A 的严格有序前缀」直接命中（不依赖基线，对齐 git fast-forward）。
    #[test]
    fn verdict_fast_forward_when_target_keeps_baseline_and_source_appends() {
        let base = records(5, 0);
        let source = records(8, 0);
        let decision = decide_sync(
            &content_from(&source),
            &content_from(&base),
            &BaselineState::Ready(baseline_from(&base)),
        );
        assert_eq!(decision.verdict, SyncVerdict::FastForward);
        assert!(decision.default_checked, "只有快进默认勾选");
        assert_eq!(decision.extra_a, 3);
        assert_eq!(decision.extra_b, 0);
        assert_eq!(decision.common, 5);
        assert_eq!(
            decision.verdict.available_modes(),
            vec![SyncMode::FastForward]
        );
        assert!(decision.reason.contains("新增 3 条"), "{}", decision.reason);
    }

    /// 祖先快进不依赖基线：无基线 / 基线不可验证时，B 是 A 的严格有序前缀照样可快进。
    ///
    /// 对齐 git fast-forward 的 ancestor 语义：B 的每条记录（含顺序）都被 A 完整包含，
    /// 同步只是把 A 多出的尾部追加给 B，**零覆盖**，因此无需历史记录佐证。
    #[test]
    fn fast_forward_without_baseline_when_target_is_ordered_prefix() {
        let target = records(5, 0);
        let source = records(8, 0);
        for baseline in [
            BaselineState::Missing,
            BaselineState::Unverifiable("上次同步的记录缺失或已损坏".to_string()),
        ] {
            let decision = decide_sync(&content_from(&source), &content_from(&target), &baseline);
            assert_eq!(decision.verdict, SyncVerdict::FastForward, "{baseline:?}");
            assert!(decision.default_checked, "只有快进默认勾选");
            assert_eq!(
                decision.verdict.available_modes(),
                vec![SyncMode::FastForward]
            );
            assert_eq!(decision.extra_a, 3);
            assert_eq!(decision.extra_b, 0);
            assert_eq!(decision.common, 5);
            assert!(decision.reason.contains("新增 3 条"), "{}", decision.reason);
        }
    }

    /// 第二轮轮换：基线 X = 4 条、B = 6 条（停在中间状态）、A = 9 条且以 B 为前缀
    /// → 快进（改造前 B ≠ X 会判 diverge）。
    #[test]
    fn fast_forward_with_baseline_when_target_is_mid_chain_prefix() {
        let baseline = records(4, 0);
        let target = records(6, 0);
        let source = records(9, 0);
        let decision = decide_sync(
            &content_from(&source),
            &content_from(&target),
            &BaselineState::Ready(baseline_from(&baseline)),
        );
        assert_eq!(decision.verdict, SyncVerdict::FastForward);
        assert!(decision.default_checked);
        assert_eq!(decision.extra_a, 3, "来源比目标多的 3 条才是本次要追加的");
        assert_eq!(decision.extra_b, 0);
        assert_eq!(decision.common, 6);
        assert!(decision.reason.contains("新增 3 条"), "{}", decision.reason);
    }

    /// 目标变化样例：A = X、B = X + 5 条 → ahead，仅目标变化，不写目标。
    #[test]
    fn verdict_ahead_when_only_target_changed() {
        let base = records(5, 0);
        let target = records(10, 0);
        let decision = decide_sync(
            &content_from(&base),
            &content_from(&target),
            &BaselineState::Ready(baseline_from(&base)),
        );
        assert_eq!(decision.verdict, SyncVerdict::Ahead);
        assert!(!decision.default_checked);
        assert_eq!(decision.extra_a, 0);
        assert_eq!(decision.extra_b, 5);
        assert!(
            decision.verdict.available_modes().is_empty(),
            "ahead 不可勾选"
        );
        assert!(
            decision.reason.contains("只有目标账号新增"),
            "{}",
            decision.reason
        );
    }

    /// 反向前缀不得判快进（回归保护）：A 是 B 的严格前缀（目标领先）时前缀规则不适用。
    /// 来源等于基线 → 原有文案的 ahead；无基线时镜像规则同样判 ahead（口径 A：
    /// 镜像关系不依赖基线，改造前无基线回落 unknown），两种情形都不授权任何写入。
    #[test]
    fn ahead_stays_when_target_extends_source() {
        let source = records(5, 0);
        let target = records(9, 0);
        let decision = decide_sync(
            &content_from(&source),
            &content_from(&target),
            &BaselineState::Ready(baseline_from(&source)),
        );
        assert_eq!(decision.verdict, SyncVerdict::Ahead);
        assert!(!decision.default_checked);
        assert!(decision.verdict.available_modes().is_empty());
        assert_eq!(decision.extra_a, 0);
        assert_eq!(decision.extra_b, 4);

        let decision = decide_sync(
            &content_from(&source),
            &content_from(&target),
            &BaselineState::Missing,
        );
        assert_eq!(
            decision.verdict,
            SyncVerdict::Ahead,
            "镜像前缀不依赖基线，无基线时同样判 ahead 且不得写入"
        );
        assert!(!decision.default_checked);
        assert!(decision.verdict.available_modes().is_empty());
        assert_eq!(decision.extra_a, 0);
        assert_eq!(decision.extra_b, 4);
    }

    /// 镜像前缀 + 有基线 + 目标已偏离基线（本机复现态：来源 7 条 ⊊ 目标 9 条、配对基线 4 条）
    /// → ahead，本次没有可写内容（改造前落入兜底 diverge，会给出把目标新记录回滚掉的覆盖入口）。
    #[test]
    fn ahead_when_source_is_ordered_prefix_of_target_with_baseline() {
        let baseline = records(4, 0);
        let source = records(7, 0);
        let target = records(9, 0);
        let decision = decide_sync(
            &content_from(&source),
            &content_from(&target),
            &BaselineState::Ready(baseline_from(&baseline)),
        );
        assert_eq!(decision.verdict, SyncVerdict::Ahead);
        assert!(!decision.default_checked);
        assert!(decision.verdict.available_modes().is_empty());
        assert_eq!(decision.extra_a, 0);
        assert_eq!(decision.extra_b, 2);
        assert_eq!(decision.common, 7);
        assert!(
            decision.reason.contains("已包含") && decision.reason.contains("2 条"),
            "{}",
            decision.reason
        );
    }

    /// 镜像前缀不依赖基线：无基线 / 基线不可验证时，A 是 B 的严格有序前缀同样判 ahead
    /// （改造前为 unknown；两者都不授权任何写入，只是提示更准确）。
    #[test]
    fn ahead_without_baseline_when_source_is_ordered_prefix_of_target() {
        let source = records(5, 0);
        let target = records(9, 0);
        for baseline in [
            BaselineState::Missing,
            BaselineState::Unverifiable("上次同步的记录缺失或已损坏".to_string()),
        ] {
            let decision = decide_sync(&content_from(&source), &content_from(&target), &baseline);
            assert_eq!(decision.verdict, SyncVerdict::Ahead, "{baseline:?}");
            assert!(!decision.default_checked);
            assert!(decision.verdict.available_modes().is_empty());
            assert_eq!(decision.extra_a, 0);
            assert_eq!(decision.extra_b, 4);
            assert!(
                decision.reason.contains("已包含") && decision.reason.contains("4 条"),
                "{}",
                decision.reason
            );
        }
    }

    /// 双方都变化、且互不为前缀（真分叉）→ diverge：默认不勾，但可显式覆盖。
    #[test]
    fn verdict_diverge_when_both_sides_changed() {
        let base = records(5, 0);
        // 目标写的是另一批新增记录：与来源的尾部互不相同，任一侧都不是对方的前缀。
        let target = format!("{}{}", records(5, 0), records(5, 100));
        let decision = decide_sync(
            &content_from(&records(7, 0)),
            &content_from(&target),
            &BaselineState::Ready(baseline_from(&base)),
        );
        assert_eq!(decision.verdict, SyncVerdict::Diverge);
        assert!(!decision.default_checked);
        assert_eq!(
            decision.extra_a, 2,
            "真分叉：来源尾部独有，不得被镜像前缀吞掉"
        );
        assert_eq!(decision.extra_b, 5, "真分叉：目标尾部独有");
        assert_eq!(
            decision.verdict.available_modes(),
            vec![SyncMode::Overwrite]
        );
        assert!(
            decision.verdict.allows(SyncMode::Overwrite),
            "有效可比较的冲突才允许显式覆盖"
        );
        assert!(!decision.verdict.allows(SyncMode::FastForward));
        assert!(
            decision.reason.contains("替换目标账号的完整内容"),
            "{}",
            decision.reason
        );
    }

    /// 来源重写/压缩 → diverge，不得当成快进。
    #[test]
    fn verdict_diverge_when_source_rewritten_or_compacted() {
        let base = records(5, 0);
        let ready = BaselineState::Ready(baseline_from(&base));

        // 压缩：来源比基线还短。
        let compacted = decide_sync(&content_from(&records(3, 0)), &content_from(&base), &ready);
        assert_eq!(compacted.verdict, SyncVerdict::Diverge);

        // 重写：同样条数但内容不同。
        let rewritten_text = records(5, 100);
        let rewritten = decide_sync(&content_from(&rewritten_text), &content_from(&base), &ready);
        assert_eq!(rewritten.verdict, SyncVerdict::Diverge);

        // 目标侧被重写、来源等于基线 → ahead（只报目标变化，不写目标）。
        let target_rewritten =
            decide_sync(&content_from(&base), &content_from(&rewritten_text), &ready);
        assert_eq!(target_rewritten.verdict, SyncVerdict::Ahead);
    }

    /// 相同多重集、顺序不同 → 不得判快进 / ahead（extraB 为 0 也不代表安全）。
    #[test]
    fn verdict_diverge_for_same_multiset_in_different_order() {
        let base_order = vec![0usize, 1, 2, 3];
        let base = records_in_order(&base_order);
        let source = records_in_order(&[0, 1, 3, 2]);
        let decision = decide_sync(
            &content_from(&source),
            &content_from(&base),
            &BaselineState::Ready(baseline_from(&base)),
        );
        assert_eq!(decision.verdict, SyncVerdict::Diverge);
        assert!(!decision.default_checked);
        assert_ne!(
            decision.verdict,
            SyncVerdict::Ahead,
            "重排后的等价多重集不得判 ahead"
        );
        assert_eq!(decision.extra_a, 0, "多重集相同：差集为 0 只是解释信息");
        assert_eq!(decision.extra_b, 0);
        assert_eq!(decision.common, 4);

        // 目标另有新增（多重集包含来源，但顺序被重排、目标已偏离基线）：镜像分支只认有序前缀，
        // 不得按多重集包含判 ahead。
        let target = records_in_order(&[0, 1, 2, 3, 100]);
        let decision = decide_sync(
            &content_from(&source),
            &content_from(&target),
            &BaselineState::Ready(baseline_from(&base)),
        );
        assert_eq!(decision.verdict, SyncVerdict::Diverge);
        assert_ne!(decision.verdict, SyncVerdict::Ahead);
        assert!(!decision.verdict.allows(SyncMode::FastForward));
        assert_eq!(decision.extra_a, 0);
        assert_eq!(decision.extra_b, 1);
        assert_eq!(decision.common, 4);
    }

    /// 有共同前缀但尾部各自分叉（真分叉）→ 不得判快进：无基线时 unknown、不可勾选。
    #[test]
    fn unknown_without_baseline_when_sides_share_no_prefix() {
        let target = records_in_order(&[0, 1, 2, 3, 100, 101]);
        let source = records_in_order(&[0, 1, 2, 3, 200, 201, 202]);
        let decision = decide_sync(
            &content_from(&source),
            &content_from(&target),
            &BaselineState::Missing,
        );
        assert_eq!(decision.verdict, SyncVerdict::Unknown);
        assert!(!decision.default_checked);
        assert!(decision.verdict.available_modes().is_empty());
        assert!(!decision.verdict.allows(SyncMode::FastForward));
        assert!(
            !decision.verdict.allows(SyncMode::Overwrite),
            "unknown 不得被覆盖绕过"
        );
        assert!(
            decision.reason.contains("找不到双方上次一致的内容"),
            "{}",
            decision.reason
        );
    }

    /// 缺少可验证基线 / 内容不可验证 → unknown，禁止任何模式（含显式覆盖）。
    #[test]
    fn verdict_unknown_without_verifiable_baseline_or_content() {
        // 双方互不为前缀（来源重写了前段）：无法用内容关系判定，无基线时只能 unknown。
        let base = records(5, 0);
        let source = records(5, 100);

        for (name, baseline) in [
            ("缺少基线引用", BaselineState::Missing),
            (
                "基线不可验证",
                BaselineState::Unverifiable("上次同步的记录缺失或已损坏".to_string()),
            ),
        ] {
            let decision = decide_sync(&content_from(&source), &content_from(&base), &baseline);
            assert_eq!(decision.verdict, SyncVerdict::Unknown, "{name}");
            assert!(!decision.default_checked, "{name}");
            assert!(decision.verdict.available_modes().is_empty(), "{name}");
            assert!(
                !decision.verdict.allows(SyncMode::Overwrite),
                "{name}：unknown 不得被覆盖"
            );
            assert!(!decision.reason.is_empty(), "{name}");
        }
        assert_eq!(
            BaselineState::Ready(baseline_from(&base)).unusable_reason(),
            None
        );
        assert!(BaselineState::Missing
            .unusable_reason()
            .unwrap()
            .contains("找不到双方上次一致的内容"));

        // 正文不可验证：缺失/截断/非法一律不得默认快进。
        let ready = BaselineState::Ready(baseline_from(&base));
        for (name, source, target) in [
            ("来源缺失", ContentState::Missing, content_from(&base)),
            (
                "来源不可验证",
                ContentState::Unavailable("第 3 行的格式无法识别".to_string()),
                content_from(&base),
            ),
            (
                "目标不可验证",
                content_from(&source),
                ContentState::Unavailable("内容读取失败".to_string()),
            ),
        ] {
            let decision = decide_sync(&source, &target, &ready);
            assert_eq!(decision.verdict, SyncVerdict::Unknown, "{name}");
            assert!(!decision.default_checked, "{name}");
            assert!(decision.verdict.available_modes().is_empty(), "{name}");
            assert!(
                !decision.verdict.allows(SyncMode::Overwrite),
                "{name}：内容不可验证时禁止覆盖"
            );
        }
    }

    /// 长时间正常追加（远超 50%）不得因「共同占比低」被误判。
    #[test]
    fn verdict_fast_forward_survives_large_ordered_append() {
        let base = records(5, 0);
        let decision = decide_sync(
            &content_from(&records(205, 0)),
            &content_from(&base),
            &BaselineState::Ready(baseline_from(&base)),
        );
        assert_eq!(decision.verdict, SyncVerdict::FastForward);
        assert!(decision.default_checked);
        assert_eq!(decision.extra_a, 200);
        assert_eq!(decision.extra_b, 0);
        assert_eq!(decision.common, 5, "共同记录只占 2%，仍应判快进");
    }

    /// 判定/模式的字符串契约与 serde 输出一致，且 unknown 不接受任何模式。
    #[test]
    fn verdict_and_mode_string_contract() {
        for verdict in [
            SyncVerdict::Identical,
            SyncVerdict::FastForward,
            SyncVerdict::Ahead,
            SyncVerdict::Diverge,
            SyncVerdict::Unknown,
        ] {
            assert_eq!(
                serde_json::to_value(verdict).unwrap().as_str().unwrap(),
                verdict.as_str()
            );
            assert_eq!(
                verdict.allows(SyncMode::FastForward) || verdict.allows(SyncMode::Overwrite),
                verdict.is_actionable()
            );
        }
        for mode in [SyncMode::FastForward, SyncMode::Overwrite] {
            assert_eq!(
                serde_json::to_value(mode).unwrap().as_str().unwrap(),
                mode.as_str()
            );
            assert_eq!(SyncMode::parse(mode.as_str()).unwrap(), mode);
        }
        assert!(SyncMode::parse(" overwrite ").is_ok());
        assert!(SyncMode::parse("force").unwrap_err().contains("force"));

        assert!(SyncVerdict::FastForward.allows(SyncMode::FastForward));
        assert!(!SyncVerdict::FastForward.allows(SyncMode::Overwrite));
        assert!(SyncVerdict::Diverge.allows(SyncMode::Overwrite));
        assert!(SyncVerdict::Ahead.allows(SyncMode::UnifyOverwrite));
        assert!(!SyncVerdict::Diverge.allows(SyncMode::UnifyOverwrite));
        assert!(!SyncVerdict::Unknown.allows(SyncMode::UnifyOverwrite));
        for verdict in [
            SyncVerdict::Unknown,
            SyncVerdict::Ahead,
            SyncVerdict::Identical,
        ] {
            assert!(!verdict.allows(SyncMode::FastForward), "{verdict:?}");
            assert!(!verdict.allows(SyncMode::Overwrite), "{verdict:?}");
        }
    }

    /// 文案用「条」，不得把 JSONL 行数叫「消息数」。
    #[test]
    fn verdict_reasons_use_record_wording() {
        let base = records(5, 0);
        let ready = BaselineState::Ready(baseline_from(&base));
        let decisions = [
            decide_sync(&content_from(&base), &content_from(&base), &ready),
            decide_sync(&content_from(&records(8, 0)), &content_from(&base), &ready),
            decide_sync(&content_from(&base), &content_from(&records(9, 0)), &ready),
            decide_sync(
                &content_from(&records(7, 0)),
                &content_from(&records(9, 0)),
                &ready,
            ),
            decide_sync(
                &content_from(&records(7, 0)),
                &content_from(&format!("{}{}", records(5, 0), records(5, 100))),
                &ready,
            ),
            decide_sync(
                &content_from(&base),
                &content_from(&base),
                &BaselineState::Missing,
            ),
        ];
        for decision in &decisions {
            assert!(
                !decision.reason.contains("消息"),
                "不得把条数叫消息数：{}",
                decision.reason
            );
        }
        for decision in &decisions[..5] {
            assert!(decision.reason.contains("条"), "{}", decision.reason);
        }
    }

    /// 成员状态字符串契约与 serde 输出一致。
    #[test]
    fn member_state_string_contract() {
        for state in [
            MemberState::Active,
            MemberState::Stale,
            MemberState::Superseded,
        ] {
            assert_eq!(
                serde_json::to_value(state).unwrap().as_str().unwrap(),
                state.as_str()
            );
        }
    }

    /// 组指纹：成员身份/状态与配对基线引用参与，组内顺序无关；其它组的成员不影响它。
    #[test]
    fn group_fingerprint_tracks_members_and_pair_bases() {
        let mut group = group_with_members(
            "g-1",
            vec![
                member("uid-a", "sess-1", MemberState::Active),
                member("uid-b", "sess-b", MemberState::Active),
            ],
        );
        set_pair_base(&mut group, "m-uid-a-sess-1", "m-uid-b-sess-b", "base-ab", 1);
        let baseline = group_fingerprint(&group);

        // 顺序无关：同一集合换个书写顺序指纹不变。
        group.members.reverse();
        assert_eq!(group_fingerprint(&group), baseline);
        group.members.reverse();

        // 状态变化 / 新增成员 / 基线变化都会改变指纹。
        set_member_state(&mut group, "m-uid-b-sess-b", MemberState::Stale);
        let stale = group_fingerprint(&group);
        assert_ne!(stale, baseline);
        set_member_state(&mut group, "m-uid-b-sess-b", MemberState::Active);
        assert_eq!(group_fingerprint(&group), baseline);

        let mut added = group.clone();
        add_active_member(&mut added, member("uid-c", "sess-c", MemberState::Active));
        assert_ne!(group_fingerprint(&added), baseline, "新增成员必须改变指纹");

        let mut rebased = group.clone();
        set_pair_base(
            &mut rebased,
            "m-uid-a-sess-1",
            "m-uid-b-sess-b",
            "base-ab2",
            1,
        );
        assert_ne!(
            group_fingerprint(&rebased),
            baseline,
            "基线引用变化必须改变指纹"
        );

        let mut other_variant = group.clone();
        other_variant.variant = WbVariant::Ai;
        assert_ne!(group_fingerprint(&other_variant), baseline);
    }

    // -----------------------------------------------------------------------
    // 预览凭据（design §6）
    // -----------------------------------------------------------------------

    fn sample_binding(group: &LinkGroup) -> PreviewBinding {
        PreviewBinding {
            variant: group.variant,
            group_id: group.id.clone(),
            group_fingerprint: group_fingerprint(group),
            source: PreviewMemberBinding {
                member_id: "m-a".to_string(),
                account_id: None,
                uid: "uid-a".to_string(),
                session_id: "sess-1".to_string(),
                raw_digest: "raw-a".to_string(),
                normalized_digest: "norm-a".to_string(),
                record_count: 3,
            },
            target: PreviewMemberBinding {
                member_id: "m-b".to_string(),
                account_id: None,
                uid: "uid-b".to_string(),
                session_id: "sess-b".to_string(),
                raw_digest: "raw-b".to_string(),
                normalized_digest: "norm-b".to_string(),
                record_count: 2,
            },
            baseline_ref: Some("base-ab".to_string()),
            baseline_total_digest: Some("base-digest".to_string()),
            baseline_record_count: Some(2),
            verdict: SyncVerdict::FastForward,
            source_status: None,
            target_status: None,
            archive_action: None,
        }
    }

    /// 凭据读写：只有本模块生成的 UUID 能命中，伪造/穿越形状的 id 一律读不到。
    #[test]
    fn preview_token_round_trips_and_rejects_foreign_ids() {
        let dir = TempDir::new("preview-token");
        let paths = temp_paths(&dir);
        let group = group_with_members("g-1", vec![]);
        let binding = sample_binding(&group);

        let id = save_preview_token(&paths, binding.clone()).unwrap();
        let loaded = load_preview_token(&paths, &id).expect("刚保存的凭据必须能读回");
        assert_eq!(loaded.binding, binding);
        assert_eq!(loaded.version, PREVIEW_TOKEN_VERSION);

        // 未知 id / 路径穿越形状 / 空值一律视为过期，且不读取任何文件。
        for bad in [
            "not-a-preview-token",
            "../../../../etc/passwd",
            "sess-1.json",
            "",
            "   ",
        ] {
            assert!(load_preview_token(&paths, bad).is_none(), "非法 id：{bad}");
        }
        assert!(!valid_preview_id("../../etc/passwd"));

        // 版本不符视为过期。
        let mut version_bumped = loaded.clone();
        version_bumped.version = PREVIEW_TOKEN_VERSION + 1;
        std::fs::write(
            paths.preview_tokens_dir().join(format!("{id}.json")),
            serde_json::to_string(&version_bumped).unwrap(),
        )
        .unwrap();
        assert!(load_preview_token(&paths, &id).is_none());

        // 清理保留最近 N 条，且不影响其它文件；保存流程自身不会删掉刚写的凭据。
        std::fs::write(paths.preview_tokens_dir().join("keep.txt"), "x").unwrap();
        for _ in 0..4 {
            let saved = save_preview_token(&paths, binding.clone()).unwrap();
            assert!(
                load_preview_token(&paths, &saved).is_some(),
                "刚保存的凭据必须立即可用"
            );
        }
        assert!(prune_preview_tokens(&paths, 2) >= 3);
        assert!(paths.preview_tokens_dir().join("keep.txt").exists());
    }

    /// 逐项核对：任一绑定字段变化都必须报出可读原因。
    #[test]
    fn verify_preview_reports_every_binding_mismatch() {
        let group = group_with_members("g-1", vec![]);
        let binding = sample_binding(&group);
        let token = PreviewToken {
            version: PREVIEW_TOKEN_VERSION,
            preview_id: "p-1".to_string(),
            created_at: 1,
            binding: binding.clone(),
        };
        assert!(verify_preview(&token, &binding).is_empty());

        let cases: [(&str, PreviewBinding); 7] = [
            (
                "当前应用",
                PreviewBinding {
                    variant: WbVariant::Ai,
                    ..binding.clone()
                },
            ),
            (
                "关联关系",
                PreviewBinding {
                    group_id: "g-2".to_string(),
                    ..binding.clone()
                },
            ),
            (
                "关联关系或同步记录",
                PreviewBinding {
                    group_fingerprint: "changed".to_string(),
                    ..binding.clone()
                },
            ),
            (
                "来源账号",
                PreviewBinding {
                    source: PreviewMemberBinding {
                        raw_digest: "changed".to_string(),
                        ..binding.source.clone()
                    },
                    ..binding.clone()
                },
            ),
            (
                "目标账号",
                PreviewBinding {
                    target: PreviewMemberBinding {
                        session_id: "sess-b2".to_string(),
                        ..binding.target.clone()
                    },
                    ..binding.clone()
                },
            ),
            (
                "上次同步的记录",
                PreviewBinding {
                    baseline_ref: Some("base-other".to_string()),
                    ..binding.clone()
                },
            ),
            (
                "检查结果",
                PreviewBinding {
                    verdict: SyncVerdict::Diverge,
                    ..binding.clone()
                },
            ),
        ];
        for (name, mutated) in cases {
            let stale = verify_preview(&token, &mutated);
            assert!(!stale.is_empty(), "{name} 不一致必须报过期");
            assert!(
                stale.iter().any(|reason| reason.contains(name)),
                "{name} 的原因文案缺失：{stale:?}"
            );
        }

        // 基线内容变化（引用不变）同样必须被报出。
        let drifted = PreviewBinding {
            baseline_total_digest: Some("other".to_string()),
            ..binding.clone()
        };
        let stale = verify_preview(&token, &drifted);
        assert!(
            stale.iter().any(|reason| reason.contains("上次同步的内容")),
            "{stale:?}"
        );

        // 凭据版本不符直接报过期。
        let mut old = token.clone();
        old.version = PREVIEW_TOKEN_VERSION + 1;
        assert!(!verify_preview(&old, &binding).is_empty());
    }

    /// 配对基线状态解析：无引用 → Missing，引用读不出来 → Unverifiable。
    #[test]
    fn pair_baseline_state_distinguishes_missing_from_unverifiable() {
        let dir = TempDir::new("pair-baseline-state");
        let paths = temp_paths(&dir);
        let text = sample_body("session-id-for-test");
        let normalized = normalized_from(&text);

        let mut group = group_with_members(
            "g-1",
            vec![
                member("uid-a", "sess-1", MemberState::Active),
                member("uid-b", "sess-b", MemberState::Active),
            ],
        );
        assert_eq!(
            load_pair_baseline(&paths, &group, "m-uid-a-sess-1", "m-uid-b-sess-b"),
            BaselineState::Missing
        );

        save_baseline(&paths, "base-ab", &normalized).unwrap();
        set_pair_base(&mut group, "m-uid-a-sess-1", "m-uid-b-sess-b", "base-ab", 1);
        let ready = load_pair_baseline(&paths, &group, "m-uid-b-sess-b", "m-uid-a-sess-1");
        assert_eq!(ready.ready().unwrap().record_count, normalized.record_count);

        // 归一化版本不符 → 不可验证，不得当成没有基线而「重新建立」。
        set_pair_base(
            &mut group,
            "m-uid-a-sess-1",
            "m-uid-b-sess-b",
            "base-ab",
            NORMALIZATION_VERSION + 1,
        );
        match load_pair_baseline(&paths, &group, "m-uid-a-sess-1", "m-uid-b-sess-b") {
            BaselineState::Unverifiable(reason) => {
                assert!(reason.contains("记录格式版本"), "{reason}")
            }
            other => panic!("期望 Unverifiable，实际 {other:?}"),
        }

        // 引用在但文件损坏 → 不可验证。
        set_pair_base(&mut group, "m-uid-a-sess-1", "m-uid-b-sess-b", "base-ab", 1);
        std::fs::write(paths.baselines_dir().join("base-ab.json"), "not-json").unwrap();
        assert!(matches!(
            load_pair_baseline(&paths, &group, "m-uid-a-sess-1", "m-uid-b-sess-b"),
            BaselineState::Unverifiable(_)
        ));
    }
}

#[cfg(test)]
mod summary_limit_tests {
    use super::{parse_summary_max_mb, DEFAULT_SUMMARY_SCAN_MAX_BYTES};

    #[test]
    fn default_when_missing_or_invalid() {
        assert_eq!(parse_summary_max_mb(None), DEFAULT_SUMMARY_SCAN_MAX_BYTES);
        assert_eq!(
            parse_summary_max_mb(Some("  ")),
            DEFAULT_SUMMARY_SCAN_MAX_BYTES
        );
        assert_eq!(
            parse_summary_max_mb(Some("abc")),
            DEFAULT_SUMMARY_SCAN_MAX_BYTES
        );
    }

    #[test]
    fn clamps_to_safe_range() {
        assert_eq!(parse_summary_max_mb(Some("1")), 8 * 1024 * 1024);
        assert_eq!(parse_summary_max_mb(Some("99999")), 2048 * 1024 * 1024);
        assert_eq!(parse_summary_max_mb(Some("256")), 256 * 1024 * 1024);
    }
}

#[cfg(test)]
mod summary_records_limit_tests {
    use super::{parse_summary_max_records, SUMMARY_MAX_RECORDS_DEFAULT};

    #[test]
    fn records_clamp_and_default() {
        assert_eq!(parse_summary_max_records(None), SUMMARY_MAX_RECORDS_DEFAULT);
        assert_eq!(
            parse_summary_max_records(Some("abc")),
            SUMMARY_MAX_RECORDS_DEFAULT
        );
        assert_eq!(parse_summary_max_records(Some("1")), 10_000);
        assert_eq!(parse_summary_max_records(Some("99999999")), 5_000_000);
        assert_eq!(parse_summary_max_records(Some("500000")), 500_000);
    }
}
