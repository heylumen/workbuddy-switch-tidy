//! 正文摘要缓存与扫描上限（2026-12-11 从 `session_link.rs` 拆出）。
//!
//! 拆出的原因很具体：`session_link.rs` 已涨到 4490 行，超过债务棘轮的 4385 基线，
//! 而这一块（缓存结构 + 上限解析）是自洽的、只被 `read_content_summary*` 使用的子域。
//!
//! 缓存设计约束（不要放宽）：
//! - key = (路径, 文件长度, mtime nanos, 会话 id)：文件一变就失效，避免读旧摘要；
//! - 只存摘要与行摘要，**不存正文**；命中后 `text` 为空，写入/预览路径必须改用快照读；
//! - 内存有硬边界：条目数 + 单文件大小/记录数，防止长会话把进程内存撑大。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use super::NormalizedContent;

/// 摘要缓存的内存边界：条目数 + 单文件大小/记录数，避免长会话把进程内存撑大。
pub(super) const SUMMARY_CACHE_MAX_ENTRIES: usize = 32;
pub(super) const SUMMARY_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
pub(super) const SUMMARY_CACHE_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub(super) const SUMMARY_CACHE_MAX_RECORDS: usize = 10_000;

/// 详情页自动校验的默认硬上限：真实数据中存在数百 MB 的副本，逐行扫描会让界面失去响应。
/// 超过该值只保留尾部预览，并明确显示“文件过大、未自动校验”，不静默假装一致。
///
/// 2026-11-22：默认由 32 MiB → 128 MiB → **512 MiB**（实测本地 P99=338MB、50 个会话 >128MB），并允许用环境变量
/// `WB_SWITCH_SESSION_SUMMARY_MAX_MB`（8–2048）覆盖——超过默认值的会话只会
/// 「不能参与同步判定」，复制路径不受影响；需要同步超大会话时可临时调高。
pub(crate) const DEFAULT_SUMMARY_SCAN_MAX_BYTES: u64 = 512 * 1024 * 1024;

pub(super) const SUMMARY_MAX_MB_ENV: &str = "WB_SWITCH_SESSION_SUMMARY_MAX_MB";
pub(super) const SUMMARY_MAX_RECORDS_ENV: &str = "WB_SWITCH_SESSION_SUMMARY_MAX_RECORDS";
pub(super) const SUMMARY_MAX_RECORDS_DEFAULT: usize = 300_000;
const SUMMARY_MAX_RECORDS_FLOOR: usize = 10_000;
const SUMMARY_MAX_RECORDS_CEIL: usize = 5_000_000;
/// 审计专用上限：审计是显式触发的「慢但彻底」操作，允许读到 2 GB。
pub(super) const AUDIT_SUMMARY_MAX_BYTES: u64 = 2048 * 1024 * 1024;

const SUMMARY_MAX_MB_MIN: u64 = 8;
const SUMMARY_MAX_MB_MAX: u64 = 2048;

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
pub(super) fn summary_scan_max_records() -> usize {
    static CACHED: OnceLock<usize> = OnceLock::new();
    *CACHED.get_or_init(|| {
        parse_summary_max_records(std::env::var(SUMMARY_MAX_RECORDS_ENV).ok().as_deref())
    })
}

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
    static CACHED: OnceLock<u64> = OnceLock::new();
    *CACHED.get_or_init(|| parse_summary_max_mb(std::env::var(SUMMARY_MAX_MB_ENV).ok().as_deref()))
}

pub(super) type SummaryKey = (PathBuf, u64, u128, String);
pub(super) type SummaryValue = (String, NormalizedContent);

pub(super) struct SummaryCacheState {
    pub(super) entries: HashMap<SummaryKey, (SummaryValue, usize)>,
    order: VecDeque<SummaryKey>,
    bytes: usize,
}

impl SummaryCacheState {
    pub(super) fn touch(&mut self, key: &SummaryKey) {
        if let Some(position) = self.order.iter().position(|item| item == key) {
            self.order.remove(position);
        }
        self.order.push_back(key.clone());
    }

    pub(super) fn insert(&mut self, key: SummaryKey, value: SummaryValue, size: usize) {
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

pub(super) type SummaryCache = Mutex<SummaryCacheState>;

pub(super) static SUMMARY_CACHE: OnceLock<SummaryCache> = OnceLock::new();

pub(super) fn summary_cache_key(path: &Path, own_session_id: &str) -> Option<SummaryKey> {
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
