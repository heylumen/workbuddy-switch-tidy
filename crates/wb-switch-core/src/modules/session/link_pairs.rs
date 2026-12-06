//! 关联组内的既有配对：复制前先知道"源账号这段对话在目标账号是否已有成员"。
//!
//! 有配对就走上层判定，不重复创建副本；这也让复制总量闸能豁免这些条目。

use crate::modules::session_link::{LinkStore, MemberState};

/// 从关联组提取 (源 uid → 目标 uid) 的 session_id 映射；跨档按成员 variant 不参与。
pub(crate) fn pinned_pairs_from_store(
    store: &LinkStore,
    source_uid: &str,
    target_uid: &str,
) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for group in &store.groups {
        let sources: Vec<&str> = group
            .members
            .iter()
            .filter(|m| m.uid == source_uid && m.state == MemberState::Active)
            .map(|m| m.session_id.as_str())
            .collect();
        let targets: Vec<&str> = group
            .members
            .iter()
            .filter(|m| m.uid == target_uid && m.state == MemberState::Active)
            .map(|m| m.session_id.as_str())
            .collect();
        for source in &sources {
            for target in &targets {
                if source != target {
                    let pair = (source.to_string(), target.to_string());
                    if !pairs.contains(&pair) {
                        pairs.push(pair);
                    }
                }
            }
        }
    }
    pairs
}
