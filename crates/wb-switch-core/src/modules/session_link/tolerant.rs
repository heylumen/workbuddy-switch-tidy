//! 正文容错读取：只用于用户明确确认后的复制，默认读取仍走严格口径。
//!
//! 从 `session_link.rs` 拆出（B-04 触发行数棘轮，纯搬移）。

use std::path::Path;

use serde::Serialize;

use super::{
    full_digest_of, line_digest_of, total_digest_of, ContentSnapshot, NormalizedContent,
    NOISE_RECORD_TYPES, SESSION_ID_MARKER,
};

/// 容错读取时被跳过的坏行（行号从 1 开始，字节偏移为行首在文件内的位置）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BadRecord {
    pub line: usize,
    pub byte_offset: u64,
    pub error: String,
}

/// 容错读取结果：摘要只覆盖可解析记录，坏行原样保留在正文里。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TolerantSnapshot {
    pub snapshot: ContentSnapshot,
    pub bad_lines: Vec<BadRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TolerantContentState {
    Missing,
    Ready(TolerantSnapshot),
    Unavailable(String),
}

/// v2 容错归一：跳过空行/非法 JSON，逐行记录坏行；摘要只覆盖可解析记录。
pub fn normalize_jsonl_v2_tolerant(
    text: &str,
    own_session_id: &str,
) -> Result<(NormalizedContent, Vec<BadRecord>), String> {
    let own_session_id = own_session_id.trim();
    if own_session_id.is_empty() {
        return Err("缺少会话 id，无法读取内容".to_string());
    }
    if text.trim().is_empty() {
        return Err("内容为空".to_string());
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let mut line_digests = Vec::with_capacity(lines.len());
    let mut bad_lines = Vec::new();
    let mut offset = 0u64;
    for (index, raw) in lines.iter().enumerate() {
        let line_offset = offset;
        offset = offset.saturating_add(raw.len() as u64);
        if index + 1 < lines.len() {
            offset = offset.saturating_add(1);
        }
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.trim().is_empty() {
            bad_lines.push(BadRecord {
                line: index + 1,
                byte_offset: line_offset,
                error: "空行".to_string(),
            });
            continue;
        }
        let mut value: serde_json::Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(error) => {
                bad_lines.push(BadRecord {
                    line: index + 1,
                    byte_offset: line_offset,
                    error: format!("JSON 解析失败：{error}"),
                });
                continue;
            }
        };
        if let Some(object) = value.as_object_mut() {
            let kind = object
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if NOISE_RECORD_TYPES.contains(&kind) {
                continue;
            }
            if object.get("sessionId").and_then(serde_json::Value::as_str) == Some(own_session_id) {
                object.insert(
                    "sessionId".to_string(),
                    serde_json::Value::String(SESSION_ID_MARKER.to_string()),
                );
            }
        }
        let canonical = match serde_json::to_string(&value) {
            Ok(canonical) => canonical,
            Err(error) => {
                bad_lines.push(BadRecord {
                    line: index + 1,
                    byte_offset: line_offset,
                    error: format!("无法规范化：{error}"),
                });
                continue;
            }
        };
        line_digests.push(line_digest_of(&canonical));
    }
    if line_digests.is_empty() {
        return Err("内容没有可解析记录".to_string());
    }
    let total_digest = total_digest_of(&line_digests);
    Ok((
        NormalizedContent {
            record_count: line_digests.len(),
            line_digests,
            total_digest,
        },
        bad_lines,
    ))
}

/// 容错读取 v2 快照：坏行跳过但保留在 `text` 中，供复制原样写出。
pub fn read_content_snapshot_v2_tolerant(
    path: &Path,
    own_session_id: &str,
) -> TolerantContentState {
    let before = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return TolerantContentState::Missing
        }
        Err(error) => {
            return TolerantContentState::Unavailable(format!("内容无法读取：{error}"));
        }
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return TolerantContentState::Missing
        }
        Err(error) => {
            return TolerantContentState::Unavailable(format!("内容读取失败：{error}"));
        }
    };
    let after = std::fs::metadata(path);
    let changed = match after {
        Ok(meta) => meta.len() != before.len() || meta.modified().ok() != before.modified().ok(),
        Err(_) => true,
    };
    if changed {
        return TolerantContentState::Unavailable(
            "内容在读取过程中发生变化，无法确认完整".to_string(),
        );
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => return TolerantContentState::Unavailable("内容格式异常，无法读取".to_string()),
    };
    let full_digest = full_digest_of(text.as_bytes());
    match normalize_jsonl_v2_tolerant(&text, own_session_id) {
        Ok((normalized, bad_lines)) => TolerantContentState::Ready(TolerantSnapshot {
            snapshot: ContentSnapshot {
                text,
                full_digest,
                normalized,
            },
            bad_lines,
        }),
        Err(reason) => TolerantContentState::Unavailable(reason),
    }
}
