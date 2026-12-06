//! 只读的存储体检：找出「同尺寸的会话正文」，估算可回收空间。
//!
//! 为什么只做到「同尺寸」为止：915MB 是客户端日志滚动切分阈值，两个不同会话会撞到
//! 同一个尺寸，所以**同尺寸只能算候选，不能算重复**。这一步不读正文、不改任何文件，
//! 只回答一个问题：磁盘上到底有多少体积处在「疑似多份」状态。
//!
//! 真正的等价判定（逐行内容哈希）留给用户对具体候选组显式触发，避免一上来就
//! 全盘扫几百 GB。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::modules::session::SessionPaths;

/// 一个「同尺寸候选组」。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateSizeGroup {
    /// 单个文件字节数。
    pub size_bytes: u64,
    /// 同尺寸文件个数。
    pub copies: usize,
    /// 若只保留一份可回收的字节数（size × (copies - 1)）。
    pub wasted_bytes: u64,
    /// 样例路径（最多 5 条，便于人工定位）。
    pub sample: Vec<String>,
    /// 这组里**物理上不同**的文件数（硬链接/同 inode 会小于 `copies`）。
    pub distinct_files: usize,
    /// 其中有几条其实是同一个物理文件的另一个名字（硬链接）。
    pub hardlinked_copies: usize,
}

/// 存储体检结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageAuditReport {
    /// 扫到的 .jsonl 文件总数。
    pub scanned_files: usize,
    /// 这些文件的总字节数。
    pub total_bytes: u64,
    /// 同尺寸候选组数。
    pub candidate_groups: usize,
    /// 处在这类组里的文件总数。
    pub candidate_files: usize,
    /// 若每组只保留一份，可回收的总字节数。
    pub wasted_bytes: u64,
    /// 按可回收体积降序的前若干组。
    pub top_groups: Vec<DuplicateSizeGroup>,
    /// 全部候选组里「其实是同一物理文件」的条数（硬链接）。
    /// 这些**删不掉空间**：删一个名字，另一份数据还在。
    pub hardlinked_copies: usize,
}

/// 只读扫描 `projects/` 下的会话正文，按尺寸分组给出候选。
///
/// 不读文件内容、不修改任何文件、不加锁；可随时中断。
pub fn audit_storage(paths: &SessionPaths, keep_top: usize) -> Result<StorageAuditReport, String> {
    let root = paths.projects_dir();
    if !root.is_dir() {
        return Err("会话正文目录不存在，无法体检".to_string());
    }
    let mut sizes: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    let mut scanned_files = 0usize;
    let mut total_bytes = 0u64;

    for entry in std::fs::read_dir(&root).map_err(|error| format!("读取目录失败：{error}"))?
    {
        let entry = entry.map_err(|error| format!("读取目录项失败：{error}"))?;
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        collect_jsonl(&dir, &mut sizes, &mut scanned_files, &mut total_bytes, 0)?;
    }

    let mut groups: Vec<DuplicateSizeGroup> = sizes
        .into_iter()
        .filter(|(_, files)| files.len() > 1)
        .map(|(size, files)| {
            let copies = files.len();
            let wasted_bytes = size.saturating_mul((copies - 1) as u64);
            // 硬链接/同 inode：`copies` 看着是两份，物理上只有一份。
            // 不识别就会把「删不掉空间的文件」算进可回收量里。
            let mut seen: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();
            let mut identified = 0usize;
            for path in &files {
                if let Some(id) = physical_identity(path) {
                    identified += 1;
                    seen.insert(id);
                }
            }
            let distinct_files = if identified == copies {
                seen.len()
            } else {
                // 有文件拿不到物理标识（权限/特殊文件系统）：保守按「都不同」算。
                copies
            };
            let hardlinked_copies = copies.saturating_sub(distinct_files);
            let mut sample: Vec<String> = files
                .iter()
                .take(5)
                .map(|path| path.display().to_string())
                .collect();
            sample.sort();
            DuplicateSizeGroup {
                size_bytes: size,
                copies,
                wasted_bytes,
                sample,
                distinct_files,
                hardlinked_copies,
            }
        })
        .collect();
    groups.sort_by_key(|group| std::cmp::Reverse(group.wasted_bytes));

    let candidate_groups = groups.len();
    let candidate_files: usize = groups.iter().map(|group| group.copies).sum();
    let wasted_bytes: u64 = groups.iter().map(|group| group.wasted_bytes).sum();
    let hardlinked_copies: usize = groups.iter().map(|group| group.hardlinked_copies).sum();
    let keep_top = keep_top.max(1);
    groups.truncate(keep_top);

    Ok(StorageAuditReport {
        scanned_files,
        total_bytes,
        candidate_groups,
        candidate_files,
        wasted_bytes,
        top_groups: groups,
        hardlinked_copies,
    })
}

/// 物理文件标识：同一份数据被多个路径指向时，这里会返回相同值。
///
/// Windows 用「卷序列号 + 文件索引」（这是官方等价物，比 dupe-krill 那种
/// 「size+mtime 哈希」的降级做法可靠）；Unix 用 dev+ino；其它平台返回 None
/// （调用方会保守地当成「都不同」）。
#[cfg(windows)]
fn physical_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: 句柄在同一个函数内关闭；`info` 是栈上零初始化的 out 结构，
    // 只在 API 返回非 0 时读取。不需要读写权限（dwDesiredAccess = 0），只要元数据。
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        return None;
    }
    let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
    Some((info.dwVolumeSerialNumber as u64, index))
}

#[cfg(unix)]
fn physical_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(any(windows, unix)))]
fn physical_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// 递归收集 `*.jsonl`（只统计大小，不读内容）。限制层数防止异常目录结构。
fn collect_jsonl(
    dir: &Path,
    sizes: &mut HashMap<u64, Vec<PathBuf>>,
    scanned_files: &mut usize,
    total_bytes: &mut u64,
    depth: usize,
) -> Result<(), String> {
    if depth > 4 {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir).map_err(|error| format!("读取目录失败：{error}"))? {
        let entry = entry.map_err(|error| format!("读取目录项失败：{error}"))?;
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_jsonl(&path, sizes, scanned_files, total_bytes, depth + 1)?;
            continue;
        }
        if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
            continue;
        }
        *scanned_files += 1;
        *total_bytes = total_bytes.saturating_add(meta.len());
        sizes.entry(meta.len()).or_default().push(path);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 只读内容校验：判断同尺寸候选里哪些是「真的完全相同」
// ---------------------------------------------------------------------------

use sha2::{Digest, Sha256};

use crate::modules::session_link::{NOISE_RECORD_TYPES, SESSION_ID_MARKER};

/// 单个文件的内容指纹（流式计算，不把整份正文读进内存）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentFingerprint {
    /// 参与哈希的对话记录条数（不含快照/队列记录）。
    pub records: u64,
    pub digest: String,
}

/// 一组「内容完全相同」的文件。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdenticalCluster {
    pub size_bytes: u64,
    pub copies: usize,
    pub records: u64,
    pub digest: String,
    pub wasted_bytes: u64,
    pub sample: Vec<String>,
}

/// 校验结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageVerifyReport {
    /// 参与校验的候选组数。
    pub verified_groups: usize,
    /// 校验过的文件数。
    pub verified_files: usize,
    /// 读取失败/无法解析而跳过的文件数（不影响其它文件）。
    pub unreadable_files: usize,
    /// 内容完全相同的簇数。
    pub identical_clusters: usize,
    /// 这些簇里多出来的文件数（= 可回收文件数）。
    pub redundant_files: usize,
    /// 每组保留一份后可回收字节数（实测，不是估算）。
    pub reclaimable_bytes: u64,
    pub top_clusters: Vec<IdenticalCluster>,
}

/// 计算单个文件的内容指纹。
///
/// 归一规则（与摘要 v2 同口径）：
/// - 跳过 `file-history-snapshot` / `queue-operation`（副本里已被剥离，原件里也有）；
/// - `sessionId` 字段统一替换成标记（副本 id 不同，但仍是同一段对话）；
/// - 对象键序规范化，客户端重排键序/改空白不会误判成不同；
/// - 坏行原样参与哈希（不静默丢弃，避免把"损坏"当成"相同"）。
pub fn stream_content_digest(path: &Path) -> Result<ContentFingerprint, String> {
    use std::io::{BufRead, BufReader};

    let file = std::fs::File::open(path).map_err(|error| format!("打开失败：{error}"))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut hasher = Sha256::new();
    let mut buffer = String::new();
    let mut records = 0u64;
    loop {
        buffer.clear();
        if reader
            .read_line(&mut buffer)
            .map_err(|error| format!("读取失败：{error}"))?
            == 0
        {
            break;
        }
        let line = buffer.trim_end_matches(['\n', '\r']);
        if line.trim().is_empty() {
            continue;
        }
        let Some(canonical) = canonical_record(line) else {
            continue;
        };
        records += 1;
        hasher.update(canonical.as_bytes());
        hasher.update(b"\n");
    }
    Ok(ContentFingerprint {
        records,
        digest: hex_digest(&hasher.finalize()),
    })
}

/// 把一行规范化；返回 `None` 表示这行不参与判定（噪声记录）。
fn canonical_record(line: &str) -> Option<String> {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
        // 坏行原样参与哈希：宁可判成"不同"，也不要把损坏当成相同。
        return Some(format!("RAW:{line}"));
    };
    let kind = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if NOISE_RECORD_TYPES.contains(&kind) {
        return None;
    }
    if let Some(object) = value.as_object_mut() {
        if object.contains_key("sessionId") {
            object.insert(
                "sessionId".to_string(),
                serde_json::Value::String(SESSION_ID_MARKER.to_string()),
            );
        }
    }
    Some(serde_json::to_string(&value).unwrap_or_else(|_| format!("RAW:{line}")))
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// 对同尺寸候选组做逐行校验，找出「内容确实相同」的簇。
///
/// `min_size_bytes` 用来跳过小文件（默认由调用方给 50MB），`max_groups` 限制校验组数，
/// 避免一次扫完 40GB。全程只读：不修改、不移动、不加锁。
pub fn verify_storage(
    paths: &SessionPaths,
    min_size_bytes: u64,
    max_groups: usize,
) -> Result<StorageVerifyReport, String> {
    let root = paths.projects_dir();
    if !root.is_dir() {
        return Err("会话正文目录不存在，无法校验".to_string());
    }
    let mut sizes: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    let mut scanned_files = 0usize;
    let mut total_bytes = 0u64;
    for entry in std::fs::read_dir(&root).map_err(|error| format!("读取目录失败：{error}"))?
    {
        let entry = entry.map_err(|error| format!("读取目录项失败：{error}"))?;
        let dir = entry.path();
        if dir.is_dir() {
            collect_jsonl(&dir, &mut sizes, &mut scanned_files, &mut total_bytes, 0)?;
        }
    }

    let mut groups: Vec<(u64, Vec<PathBuf>)> = sizes
        .into_iter()
        .filter(|(size, files)| files.len() > 1 && *size >= min_size_bytes)
        .collect();
    // 先校验最占空间的组。
    groups.sort_by_key(|(size, files)| std::cmp::Reverse(size.saturating_mul(files.len() as u64)));
    groups.truncate(max_groups.max(1));

    let mut clusters: Vec<IdenticalCluster> = Vec::new();
    let mut verified_files = 0usize;
    let mut unreadable_files = 0usize;

    for (size, files) in &groups {
        let mut by_digest: HashMap<String, (u64, Vec<PathBuf>)> = HashMap::new();
        for path in files {
            match stream_content_digest(path) {
                Ok(fingerprint) => {
                    verified_files += 1;
                    by_digest
                        .entry(fingerprint.digest)
                        .or_insert_with(|| (fingerprint.records, Vec::new()))
                        .1
                        .push(path.clone());
                }
                Err(_) => unreadable_files += 1,
            }
        }
        for (digest, (records, paths_in_cluster)) in by_digest {
            if paths_in_cluster.len() < 2 {
                continue;
            }
            let copies = paths_in_cluster.len();
            let mut sample: Vec<String> = paths_in_cluster
                .iter()
                .take(5)
                .map(|path| path.display().to_string())
                .collect();
            sample.sort();
            clusters.push(IdenticalCluster {
                size_bytes: *size,
                copies,
                records,
                digest,
                wasted_bytes: size.saturating_mul((copies - 1) as u64),
                sample,
            });
        }
    }
    clusters.sort_by_key(|cluster| std::cmp::Reverse(cluster.wasted_bytes));

    let redundant_files: usize = clusters.iter().map(|cluster| cluster.copies - 1).sum();
    let reclaimable_bytes: u64 = clusters.iter().map(|cluster| cluster.wasted_bytes).sum();
    let identical_clusters = clusters.len();
    clusters.truncate(30);

    Ok(StorageVerifyReport {
        verified_groups: groups.len(),
        verified_files,
        unreadable_files,
        identical_clusters,
        redundant_files,
        reclaimable_bytes,
        top_clusters: clusters,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::variant::WbVariant;

    /// 硬链接必须被识别成「一份物理文件」：否则会把删不掉的空间算进可回收量。
    #[test]
    fn audit_detects_hardlinked_copies() {
        let root =
            std::env::temp_dir().join(format!("wb-audit-link-{}", uuid::Uuid::new_v4().simple()));
        let dir = root.join("projects").join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = SessionPaths::for_variant(crate::modules::variant::WbVariant::Cn);
        paths.data_root = root.clone();
        paths.store_root = root.join("store");

        let body = dir.join("a.jsonl");
        std::fs::write(&body, vec![b'x'; 4096]).unwrap();
        // 同名内容、不同名字：Windows 上 hard_link 会指向同一物理文件。
        let linked = dir.join("b.jsonl");
        if std::fs::hard_link(&body, &linked).is_err() {
            // 文件系统不支持硬链接（少数环境）：跳过而不是误报失败。
            let _ = std::fs::remove_dir_all(&root);
            return;
        }

        let report = audit_storage(&paths, 10).unwrap();
        assert_eq!(report.candidate_groups, 1, "同尺寸应成一组");
        let group = &report.top_groups[0];
        assert_eq!(group.copies, 2);
        assert_eq!(group.distinct_files, 1, "硬链接应只算一份物理文件");
        assert_eq!(group.hardlinked_copies, 1);
        assert_eq!(report.hardlinked_copies, 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 内容相同但 sessionId 不同（+一方带快照记录）必须判成同一份；
    /// 正文有实质差异必须判成不同。
    #[test]
    fn verify_matches_copies_with_different_ids() {
        let root = std::env::temp_dir().join(format!(
            "wb-storage-verify-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let ws = root.join("projects").join("ws-a");
        std::fs::create_dir_all(&ws).unwrap();
        let line = |cid: &str, text: &str| {
            serde_json::json!({"type": "user", "sessionId": cid, "text": text}).to_string()
        };
        let noise =
            serde_json::json!({"type": "file-history-snapshot", "sessionId": "id-a"}).to_string();
        std::fs::write(
            ws.join("a.jsonl"),
            format!(
                "{}
",
                line("id-a", "hi")
            ),
        )
        .unwrap();
        // 同一段对话的副本：id 不同、多一条快照记录
        std::fs::write(
            ws.join("b.jsonl"),
            format!(
                "{noise}
{}
",
                line("id-b", "hi")
            ),
        )
        .unwrap();
        // 正文不同
        std::fs::write(
            ws.join("c.jsonl"),
            format!(
                "{}
",
                line("id-c", "bye")
            ),
        )
        .unwrap();

        let a = stream_content_digest(&ws.join("a.jsonl")).unwrap();
        let b = stream_content_digest(&ws.join("b.jsonl")).unwrap();
        let c = stream_content_digest(&ws.join("c.jsonl")).unwrap();
        assert_eq!(a.digest, b.digest, "id 不同 + 快照记录不影响内容判定");
        assert_eq!(b.records, 1, "快照记录不计入条数");
        assert_ne!(a.digest, c.digest, "正文有差异必须判成不同");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 同尺寸算候选、独一份不算；可回收字节 = size × (份数 - 1)。
    #[test]
    fn audit_reports_same_size_candidates_only() {
        let root = std::env::temp_dir().join(format!(
            "wb-storage-audit-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let ws_a = root.join("projects").join("ws-a");
        let ws_b = root.join("projects").join("ws-b");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();
        std::fs::write(ws_a.join("a.jsonl"), b"0123456789").unwrap();
        // 同尺寸但内容不同：仍然只算候选（内容是否相同要另行校验）。
        std::fs::write(ws_b.join("b.jsonl"), b"abcdefghij").unwrap();
        std::fs::write(ws_a.join("c.jsonl"), b"xyz").unwrap();

        let mut paths = SessionPaths::for_variant(WbVariant::Cn);
        paths.data_root = root.clone();
        let report = audit_storage(&paths, 10).unwrap();

        assert_eq!(report.scanned_files, 3);
        assert_eq!(report.candidate_groups, 1);
        assert_eq!(report.candidate_files, 2);
        assert_eq!(report.wasted_bytes, 10);
        assert_eq!(report.top_groups[0].copies, 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
