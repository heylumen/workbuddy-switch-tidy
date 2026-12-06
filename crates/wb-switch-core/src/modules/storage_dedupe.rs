//! 「同组只留一份」的**只读**测算：不删、不搬，只回答「如果每组保留 N 份，能省多少」。
//!
//! 背景：本机活跃正文 44.65 GB 里 88.4% 是关联组成员——同一段对话被逐个账号各存一份。
//! 「搬走成员正文等云端回填」这条路已被实测否证（客户端不会拉回缺失正文），
//! 于是唯一还能真正腾出空间的做法是**主动放弃副本**。这需要先做口径决策，
//! 而决策需要数字，所以这里只给数字，不动任何文件。

use serde::Serialize;

use super::session::SessionPaths;
use super::session_link::{self, MemberState};
use crate::modules::variant::WbVariant;

/// 组内一个成员的可测算信息。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupeMember {
    pub session_id: String,
    pub uid: String,
    pub bytes: u64,
    /// 正文最后修改时间（毫秒）；缺文件时为 None。
    pub modified_ms: Option<u64>,
    /// 建议保留：内容最新（同日按体积大者）。
    pub keep: bool,
}

/// 一个组的测算结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupeGroupPlan {
    pub group_id: String,
    pub title: String,
    pub members: usize,
    pub total_bytes: u64,
    /// 保留项合计。
    pub kept_bytes: u64,
    /// 放弃项合计 = 可释放空间。
    pub freed_bytes: u64,
    /// 缺正文的成员数（这些无法计入测算，需单独处理）。
    pub missing_bodies: usize,
    pub entries: Vec<DedupeMember>,
}

/// 整体测算。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupePlan {
    pub variant: String,
    /// 每组保留份数。
    pub keep_per_group: usize,
    pub groups: usize,
    pub total_bytes: u64,
    pub freed_bytes: u64,
    pub missing_bodies: usize,
    pub plans: Vec<DedupeGroupPlan>,
    pub advice: String,
}

/// 只读测算：每组按「最新内容优先、同时间取体积大者」建议保留 `keep` 份。
///
/// 不写任何文件，也不判断成员内容是否等价——分叉组需人工挑，
/// 输出末尾会提示这一点（等价性与分叉判定请用 `divergence` / `audit-duplicates`）。
pub fn plan_dedupe(
    paths: &SessionPaths,
    variant: WbVariant,
    keep_per_group: usize,
) -> Result<DedupePlan, String> {
    let keep = keep_per_group.max(1);
    let store = match session_link::load_store(paths) {
        session_link::StoreState::Ready(store) => store,
        session_link::StoreState::Missing => return Err("没有关联组记录，无需测算".to_string()),
        session_link::StoreState::Unavailable(reason) => {
            return Err(format!("关联记录暂不可用（{reason}），读不出组成员"))
        }
    };

    let mut plans = Vec::new();
    let mut total_all = 0u64;
    let mut total_freed = 0u64;
    let mut missing_all = 0usize;

    for group in &store.groups {
        let mut entries: Vec<DedupeMember> = Vec::new();
        let mut missing = 0usize;
        for member in &group.members {
            if member.state != MemberState::Active {
                continue;
            }
            // 成员档位优先（跨档组里成员各属不同档位）：用组档位会找不到正文，
            // 表现为「缺正文」而被静默跳过。
            let member_paths = member_paths(paths, session_link::member_variant(group, member));
            let Some(file) = super::session::find_project_jsonl(&member_paths, &member.session_id)
            else {
                missing += 1;
                continue;
            };
            let meta = std::fs::metadata(&file).ok();
            let bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified_ms = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64);
            entries.push(DedupeMember {
                session_id: member.session_id.clone(),
                uid: member.uid.clone(),
                bytes,
                modified_ms,
                keep: false,
            });
        }
        if entries.is_empty() {
            missing_all += missing;
            continue;
        }

        choose_keepers(&mut entries, keep);

        let group_total: u64 = entries.iter().map(|e| e.bytes).sum();
        let kept: u64 = entries.iter().filter(|e| e.keep).map(|e| e.bytes).sum();
        // 标题在数据库里（LinkMember 不存标题），读一次库即可；读不到就显示无标题。
        let title = entries
            .iter()
            .find_map(|e| lookup_title(paths, &e.session_id))
            .unwrap_or_else(|| "（无标题）".to_string());

        total_all = total_all.saturating_add(group_total);
        total_freed = total_freed.saturating_add(group_total.saturating_sub(kept));
        missing_all += missing;
        plans.push(DedupeGroupPlan {
            group_id: group.id.clone(),
            title,
            members: entries.len(),
            total_bytes: group_total,
            kept_bytes: kept,
            freed_bytes: group_total.saturating_sub(kept),
            missing_bodies: missing,
            entries,
        });
    }

    // 可释放最多的组排前面：先处理收益最大的一批。
    plans.sort_by_key(|plan| std::cmp::Reverse(plan.freed_bytes));
    let advice = if plans.is_empty() {
        "没有可测算的关联组。".to_string()
    } else {
        format!(
            "每组保留 {keep} 份：现有 {:.2} GB，保留 {:.2} GB，可释放 **{:.2} GB**。\
这是「主动放弃副本」，不是隔离——放弃的那些账号将不再有这段对话的本地正文。\
执行前请对每个组用`divergence`/`audit-duplicates` 确认成员内容是否等价：\
分叉组（内容不同）必须人工选保留项，不能按体积或时间自动挑。",
            gb(total_all),
            gb(total_all.saturating_sub(total_freed)),
            gb(total_freed)
        )
    };

    Ok(DedupePlan {
        variant: variant.as_str().to_string(),
        keep_per_group: keep,
        groups: plans.len(),
        total_bytes: total_all,
        freed_bytes: total_freed,
        missing_bodies: missing_all,
        plans,
        advice,
    })
}

/// 选保留项：内容最新优先（继续用过的对话更可能是「主用」那份），
/// 时间相同则取体积大的（通常内容更完整）。纯函数，便于单测。
pub(crate) fn choose_keepers(entries: &mut [DedupeMember], keep: usize) {
    let keep = keep.max(1);
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by(|&a, &b| {
        let left = (entries[a].modified_ms.unwrap_or(0), entries[a].bytes);
        let right = (entries[b].modified_ms.unwrap_or(0), entries[b].bytes);
        right.cmp(&left)
    });
    for entry in entries.iter_mut() {
        entry.keep = false;
    }
    for &index in order.iter().take(keep.min(order.len())) {
        entries[index].keep = true;
    }
}

/// 从 `workbuddy.db` 读标题（只读）；失败一律 None，不影响测算。
fn lookup_title(paths: &SessionPaths, session_id: &str) -> Option<String> {
    let conn = super::session::open_db(&paths.workbuddy_db(), true)?;
    let title: String = conn
        .query_row(
            "SELECT COALESCE(NULLIF(custom_title, ''), title, '') FROM sessions WHERE id = ?1",
            [session_id],
            |row| row.get(0),
        )
        .ok()?;
    let trimmed = title.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// 以基准路径为准，把「数据根」切到成员自己的档位（工具存储根与登录态文件不变）。
///
/// 为什么需要：跨档组里成员各属不同档位，用整组档位会找不到成员正文，
/// 表现成「缺正文」而被静默跳过。
///
/// 为什么不是无条件切换：`SessionPaths` 没有档位字段，单测会注入临时数据根。
/// 只有当基准数据根**确实等于某个档位的真实数据根**时才切换；注入的临时目录
/// 不属于任何档位，保持基准不变（否则单测会去读真实目录）。
pub(crate) fn member_paths(base: &SessionPaths, member: WbVariant) -> SessionPaths {
    let base_variant = WbVariant::ALL
        .iter()
        .copied()
        .find(|v| v.data_root() == base.data_root);
    match base_variant {
        Some(current) if current != member => SessionPaths {
            data_root: member.data_root(),
            ..base.clone()
        },
        _ => base.clone(),
    }
}

fn gb(bytes: u64) -> f64 {
    bytes as f64 / 1024.0 / 1024.0 / 1024.0
}

#[cfg(test)]
mod tests {
    use super::{choose_keepers, DedupeMember};

    fn member(id: &str, bytes: u64, modified: Option<u64>) -> DedupeMember {
        DedupeMember {
            session_id: id.to_string(),
            uid: format!("uid-{id}"),
            bytes,
            modified_ms: modified,
            keep: false,
        }
    }

    /// 保留 1 份时选「内容最新」那份：继续用过的对话更可能是主用副本。
    #[test]
    fn keeps_newest_and_frees_the_rest() {
        let mut entries = vec![
            member("old", 900, Some(1_000)),
            member("new", 100, Some(3_000)),
            member("mid", 500, Some(2_000)),
        ];
        choose_keepers(&mut entries, 1);
        let kept: Vec<&str> = entries
            .iter()
            .filter(|e| e.keep)
            .map(|e| e.session_id.as_str())
            .collect();
        assert_eq!(kept, vec!["new"]);
    }

    /// 时间相同则取体积大的：通常内容更完整。
    #[test]
    fn breaks_tie_by_size() {
        let mut entries = vec![
            member("small", 10, Some(5_000)),
            member("big", 90, Some(5_000)),
        ];
        choose_keepers(&mut entries, 1);
        assert!(entries[1].keep && !entries[0].keep, "{entries:?}");
    }

    /// 缺正文（无 mtime）的成员排在最后，不会被误选为保留项。
    #[test]
    fn missing_metadata_sorts_last() {
        let mut entries = vec![member("gone", 0, None), member("real", 7, Some(1))];
        choose_keepers(&mut entries, 1);
        assert!(entries[1].keep && !entries[0].keep, "{entries:?}");
    }

    /// keep 大于成员数时全保留（不越界、不 panic）；keep=0 按 1 处理。
    #[test]
    fn keep_is_clamped() {
        let mut entries = vec![member("a", 1, Some(1)), member("b", 2, Some(2))];
        choose_keepers(&mut entries, 99);
        assert!(entries.iter().all(|e| e.keep));
        choose_keepers(&mut entries, 0);
        assert_eq!(entries.iter().filter(|e| e.keep).count(), 1);
    }
}

#[cfg(test)]
mod member_paths_tests {
    use super::member_paths;
    use crate::modules::session::SessionPaths;
    use crate::modules::variant::WbVariant;
    use std::path::PathBuf;

    /// 注入的临时数据根不属于任何档位：不得被切走，否则单测会读到真实目录。
    #[test]
    fn injected_root_is_kept() {
        let base = SessionPaths {
            store_root: PathBuf::from("C:/tmp/store"),
            data_root: PathBuf::from("C:/tmp/data"),
            auth_file: PathBuf::from("C:/tmp/auth.info"),
            link_namespace: crate::modules::session::LinkNamespace::WorkBuddy,
        };
        let got = member_paths(&base, WbVariant::Ai);
        assert_eq!(got.data_root, PathBuf::from("C:/tmp/data"));
        assert_eq!(got.store_root, base.store_root, "工具存储根不应变");
    }

    /// 基准是真实档位数据根时，跨档成员要切到自己的数据根。
    #[test]
    fn real_root_switches_for_other_variant() {
        let base = SessionPaths::for_variant(WbVariant::Cn);
        let same = member_paths(&base, WbVariant::Cn);
        assert_eq!(same.data_root, base.data_root, "同档位不应切换");
        let other = member_paths(&base, WbVariant::Ai);
        assert_eq!(other.data_root, WbVariant::Ai.data_root());
        assert_eq!(other.store_root, base.store_root, "工具存储根不应变");
    }
}
