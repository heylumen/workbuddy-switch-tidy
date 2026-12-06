//! 复制路径的守卫与落地：体积闸、正文写入、关联库就绪。
//!
//! 为什么需要总量闸：单文件上限挡不住"把同一个对话复制到十几个账号"——每份都
//! 在法律与体积上合规，叠加起来就是几十 GB（本机实测一组 13 个成员共 11.6 GB）。
//!
//! 两个上限都可用环境变量调整，解析后一律夹取到安全区间，非法输入回落到默认值。

use std::path::{Path, PathBuf};

use super::{find_project_jsonl, rewrite_body_session_id, target_body_path, SessionPaths};
use crate::modules::session_link::{
    self, BadRecord, ContentSnapshot, ContentState, StoreState, TolerantContentState,
};
use crate::modules::variant::WbVariant;

// ---------------------------------------------------------------------------
/// 复制体积上限的环境变量（MB）。复制会把整份正文读进内存，超大会话容易卡死。
pub(crate) const COPY_MAX_MB_ENV: &str = "WB_SWITCH_COPY_MAX_MB";
const COPY_MAX_MB_DEFAULT: u64 = 512;
const COPY_MAX_MB_FLOOR: u64 = 64;
const COPY_MAX_MB_CEIL: u64 = 4096;

/// 单次复制**总量**上限的环境变量（GB）。
///
/// 单文件上限挡不住"把同一个对话复制到十几个账号"：每份都合法，叠加起来就是
/// 几十 GB（本机实测一组 13 个成员共 11.6 GB）。所以再加一道总量闸。
pub(crate) const COPY_TOTAL_MAX_GB_ENV: &str = "WB_SWITCH_COPY_TOTAL_MAX_GB";
const COPY_TOTAL_MAX_GB_DEFAULT: u64 = 20;
const COPY_TOTAL_MAX_GB_FLOOR: u64 = 1;
const COPY_TOTAL_MAX_GB_CEIL: u64 = 512;

/// 解析并夹取复制总量上限（GB）。纯函数，便于单测。
pub(crate) fn parse_copy_total_max_gb(raw: Option<&str>) -> u64 {
    let Some(text) = raw else {
        return COPY_TOTAL_MAX_GB_DEFAULT;
    };
    let Ok(value) = text.trim().parse::<u64>() else {
        return COPY_TOTAL_MAX_GB_DEFAULT;
    };
    value.clamp(COPY_TOTAL_MAX_GB_FLOOR, COPY_TOTAL_MAX_GB_CEIL)
}

pub fn copy_total_max_bytes() -> u64 {
    static CACHED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        parse_copy_total_max_gb(std::env::var(COPY_TOTAL_MAX_GB_ENV).ok().as_deref())
            * 1024
            * 1024
            * 1024
    })
}

/// 解析并夹取复制体积上限（MB）。纯函数，便于单测。
pub(crate) fn parse_copy_max_mb(raw: Option<&str>) -> u64 {
    let Some(text) = raw else {
        return COPY_MAX_MB_DEFAULT;
    };
    let Ok(value) = text.trim().parse::<u64>() else {
        return COPY_MAX_MB_DEFAULT;
    };
    value.clamp(COPY_MAX_MB_FLOOR, COPY_MAX_MB_CEIL)
}

pub fn copy_max_bytes() -> u64 {
    static CACHED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        parse_copy_max_mb(std::env::var(COPY_MAX_MB_ENV).ok().as_deref()) * 1024 * 1024
    })
}

/// 复制前的体积守卫：超过上限直接拒绝，并指路「迁移」。
///
/// 复制要把源正文整份读进内存（摘要也要逐行解析），900MB 的会话峰值接近 1GB；
/// 而「迁移归属」是零拷贝，同样的诉求不需要读内容。所以这里宁可拒绝，也不让
/// 前端看起来"卡住"。
pub(crate) fn ensure_copy_size_within_limit(source_path: &Path) -> Result<(), String> {
    let Ok(meta) = std::fs::metadata(source_path) else {
        return Ok(());
    };
    let limit = copy_max_bytes();
    if meta.len() <= limit {
        return Ok(());
    }
    Err(format!(
        "会话文件过大（{:.0} MB，超过复制上限 {:.0} MB）：复制需要把整份正文读进内存，容易卡死。\
建议改用「迁移到本账号」（零拷贝、不读内容）；确需复制可调高 {COPY_MAX_MB_ENV}（64–4096）后重启",
        meta.len() as f64 / 1024.0 / 1024.0,
        limit as f64 / 1024.0 / 1024.0,
    ))
}

/// 单次复制的**总量**守卫：估算本次会新增的正文体积，超上限直接拒绝。
///
/// 只统计真正会新增副本的会话：已有目标成员的（alreadyLinked）不计入，
/// 避免"只勾了已关联会话"被误拦。体积取源正文文件大小，不读内容。
pub(crate) fn ensure_copy_total_within_limit(
    source_paths: &SessionPaths,
    source_variant: WbVariant,
    source_uid: &str,
    target_uid: &str,
    session_ids: &[String],
) -> Result<(), String> {
    let limit = copy_total_max_bytes();
    // 关联库读不出来时不做"已关联"豁免：宁可多算体积，也不放过没有上限的批量复制。
    let store = match session_link::load_store(source_paths) {
        session_link::StoreState::Ready(store) => Some(store),
        _ => None,
    };
    let mut total = 0u64;
    let mut counted = 0usize;
    for cid in session_ids {
        if let Some(store) = store.as_ref() {
            if let Some(group) =
                session_link::find_group_for_identity(store, source_variant, source_uid, cid)
            {
                let linked = group.members.iter().any(|member| {
                    member.uid == target_uid && member.state == session_link::MemberState::Active
                });
                if linked {
                    continue;
                }
            }
        }
        let Some(path) = find_project_jsonl(source_paths, cid) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        total = total.saturating_add(meta.len());
        counted += 1;
    }
    if total <= limit {
        return Ok(());
    }
    Err(copy_total_error(total, counted, limit).unwrap_or_default())
}

/// 超限文案（纯函数，便于单测）：不超限返回 `None`。
pub(crate) fn copy_total_error(total: u64, counted: usize, limit: u64) -> Option<String> {
    if total <= limit {
        return None;
    }
    Some(format!(
        "本次将新增 {counted} 个会话副本、合计 {:.1} GB，超过单次复制总量上限 {:.0} GB。\
复制是整份正文的物理副本，叠加后会持续占用磁盘；同一段对话要在多个账号继续用，\
建议改用「迁移到本账号」（零拷贝）或「关联会话」同步。\
确需一次复制更多，可调高 {COPY_TOTAL_MAX_GB_ENV}（1–512）后重启",
        total as f64 / 1024.0 / 1024.0 / 1024.0,
        limit as f64 / 1024.0 / 1024.0 / 1024.0,
    ))
}

/// 写入副本正文并做写后校验（复用同一次源快照，避免 TOCTOU）。
pub(crate) fn write_copy_body(
    snapshot: &ContentSnapshot,
    source_path: &Path,
    source_paths: &SessionPaths,
    target_paths: &SessionPaths,
    cid: &str,
    new_cid: &str,
) -> Result<PathBuf, String> {
    write_copy_body_with_bad(
        snapshot,
        source_path,
        source_paths,
        target_paths,
        cid,
        new_cid,
        None,
    )
    .map(|(path, _)| path)
}

/// 容错写入：源快照含坏行时，写后也用同一容错口径校验，并返回副本里的坏行明细。
pub(crate) fn write_copy_body_tolerant(
    snapshot: &ContentSnapshot,
    source_path: &Path,
    source_paths: &SessionPaths,
    target_paths: &SessionPaths,
    cid: &str,
    new_cid: &str,
    expected_bad_lines: &[BadRecord],
) -> Result<(PathBuf, Vec<BadRecord>), String> {
    write_copy_body_with_bad(
        snapshot,
        source_path,
        source_paths,
        target_paths,
        cid,
        new_cid,
        Some(expected_bad_lines),
    )
}

fn write_copy_body_with_bad(
    snapshot: &ContentSnapshot,
    source_path: &Path,
    source_paths: &SessionPaths,
    target_paths: &SessionPaths,
    cid: &str,
    new_cid: &str,
    expected_bad_lines: Option<&[BadRecord]>,
) -> Result<(PathBuf, Vec<BadRecord>), String> {
    let dest = target_body_path(source_path, source_paths, target_paths, new_cid);
    if dest.exists() {
        return Err("目标内容已存在同名文件，已停止复制".to_string());
    }
    // 跨档时目标档可能没有该工作区目录（源目录名跨档一致，见 `target_body_path`）。
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("目标工作区目录创建失败：{error}"))?;
    }
    // 逐行改写：只动每条记录的 sessionId 字段。
    //
    // 旧实现是 `snapshot.text.replace(cid, new_cid)` 的全文替换，有两个问题：
    // ① 消息正文里恰好出现同一串字符时会被一起改掉 —— 内容被静默篡改；
    // ② 原文与替换结果同时在内存，峰值约 2 倍文件大小（922MB 会话 ≈ 1.8GB）。
    // 现在改为流式逐行处理：内存与单行等长，写临时文件后原子替换。
    let stats = rewrite_body_session_id(source_path, &dest, cid, new_cid)
        .map_err(|error| format!("复制后的内容保存失败：{error}"))?;
    if stats.rewritten == 0 && stats.total > 0 {
        // 有记录却一条都没改写，说明源正文与会话 id 对不上，宁可停下也不写坏副本。
        return Err("源正文里没有可改写的会话 id，已停止复制".to_string());
    }
    // 校验与源读取都按 v2：副本已剥离非对话记录，用 v1（计入噪声）会比不一致。
    if let Some(expected_bad_lines) = expected_bad_lines {
        match session_link::read_content_snapshot_v2_tolerant(&dest, new_cid) {
            TolerantContentState::Ready(read_back)
                if read_back.snapshot.normalized.total_digest
                    == snapshot.normalized.total_digest
                    && read_back.bad_lines.len() == expected_bad_lines.len()
                    && read_back
                        .bad_lines
                        .iter()
                        .zip(expected_bad_lines)
                        .all(|(left, right)| left.line == right.line) =>
            {
                // 字节偏移会随新 sessionId 长度变化，不能拿目标偏移去对源偏移；
                // 行号与坏行数量一致即可确认「原样保留、未增删行」。
                Ok((dest, read_back.bad_lines))
            }
            TolerantContentState::Ready(read_back) => Err(format!(
                "复制后的内容保存后校验不一致（源摘要 {} / 目标摘要 {}；源坏行 {} / 目标坏行 {}）",
                snapshot.normalized.total_digest,
                read_back.snapshot.normalized.total_digest,
                expected_bad_lines.len(),
                read_back.bad_lines.len()
            ) + &format!(
                "；源首条 {:?} / 目标首条 {:?}",
                expected_bad_lines
                    .first()
                    .map(|line| (line.line, line.byte_offset)),
                read_back
                    .bad_lines
                    .first()
                    .map(|line| (line.line, line.byte_offset))
            )),
            TolerantContentState::Missing => {
                Err("复制后的内容保存后不存在，未按成功处理".to_string())
            }
            TolerantContentState::Unavailable(reason) => {
                Err(format!("复制后的内容保存后无法确认：{reason}"))
            }
        }
    } else {
        match session_link::read_content_snapshot_with_version(
            &dest,
            new_cid,
            session_link::DIGEST_VERSION_V2,
        ) {
            ContentState::Ready(read_back)
                if read_back.normalized.total_digest == snapshot.normalized.total_digest =>
            {
                Ok((dest, Vec::new()))
            }
            ContentState::Ready(_) => Err("复制后的内容保存后校验不一致，未按成功处理".to_string()),
            ContentState::Missing => Err("复制后的内容保存后不存在，未按成功处理".to_string()),
            ContentState::Unavailable(reason) => {
                Err(format!("复制后的内容保存后无法确认：{reason}"))
            }
        }
    }
}

/// 首次使用时先落地空的关联存储。
///
/// 保证「操作日志出现」一定晚于「主文件存在」，否则刚预分配的操作日志会被
/// `load_store` 的残留痕迹规则误判成「主文件缺失但残留未完成操作」而自锁。
/// 存储损坏/未知版本/权限失败时同样在这里拒绝，绝不降级成空表。
pub(crate) fn ensure_link_store_ready(paths: &SessionPaths) -> Result<(), String> {
    match session_link::load_store(paths) {
        StoreState::Missing => {
            session_link::with_link_store_write(paths, |_| Ok(()))?;
            Ok(())
        }
        StoreState::Ready(_) => Ok(()),
        StoreState::Unavailable(reason) => Err(format!("{reason}；已阻止复制")),
    }
}
