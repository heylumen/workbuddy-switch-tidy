//! 复制目标解析：组内目标账号是否已有可复用副本、隐藏别名或已删除别名。
//!
//! 从 `session.rs` 拆出（B-16 触发行数棘轮，纯搬移 + 新增「已删别名」识别）。

use super::*;
use crate::modules::session_link::{self, ContentState, LinkMember, StoreState};

/// 目标解析：组内目标账号是否已有可复用的有效副本。
pub(crate) struct TargetResolution {
    pub(crate) group_id: Option<String>,
    pub(crate) existing_link: Option<String>,
    /// 目标账号在同组内被软隐藏的关联副本；复制时必须先恢复，不能新建。
    pub(crate) hidden_aliases: Vec<String>,
    /// 目标账号已软删除的关联副本；同步删除开启时跳过复制，不再复活。
    pub(crate) deleted_aliases: Vec<String>,
}

/// 目标账号在关联组内的 active 成员是否真实有效：正文可验证 + 会话行归属正确。
fn member_is_valid(paths: &SessionPaths, member: &LinkMember) -> bool {
    let Some(body) = find_project_jsonl(paths, &member.session_id) else {
        return false;
    };
    match session_link::read_content_snapshot(&body, &member.session_id) {
        ContentState::Ready(_) => {}
        ContentState::Missing | ContentState::Unavailable(_) => return false,
    }
    session_row_owner(paths, &member.session_id).is_some_and(|owner| owner == member.uid)
}

/// 解析（variant, 来源会话）所属组，以及目标账号是否已有有效副本。
pub(crate) fn resolve_target(context: &CopyContext, cid: &str) -> Result<TargetResolution, String> {
    let store = match session_link::load_store(context.paths) {
        StoreState::Missing => {
            return Ok(TargetResolution {
                group_id: None,
                existing_link: None,
                hidden_aliases: Vec::new(),
                deleted_aliases: Vec::new(),
            })
        }
        StoreState::Ready(store) => store,
        StoreState::Unavailable(reason) => {
            return Err(format!("{reason}；已阻止复制"));
        }
    };
    // 身份查找按**源档**（跨档组的源成员记源档位，组级 variant 不参与判定）。
    let Some(group) = session_link::find_group_for_identity(
        &store,
        context.source_variant,
        context.source_uid,
        cid,
    ) else {
        return Ok(TargetResolution {
            group_id: None,
            existing_link: None,
            hidden_aliases: Vec::new(),
            deleted_aliases: Vec::new(),
        });
    };
    let group_id = Some(group.id.clone());
    let target_members: Vec<&LinkMember> = group
        .members
        .iter()
        .filter(|member| {
            member.uid == context.target_uid
                && member.variant.unwrap_or(group.variant) == context.variant
        })
        .collect();
    let hidden_aliases: Vec<String> = target_members
        .iter()
        .filter(|member| member.state == session_link::MemberState::Stale)
        .map(|member| member.session_id.clone())
        .collect();
    let deleted_aliases: Vec<String> = target_members
        .iter()
        .filter(|member| session_row_deleted(context.paths, &member.session_id, context.target_uid))
        .map(|member| member.session_id.clone())
        .collect();
    let Some(member) = session_link::active_member_for(group, context.target_uid) else {
        return Ok(TargetResolution {
            group_id,
            existing_link: None,
            hidden_aliases,
            deleted_aliases,
        });
    };
    if member_is_valid(context.paths, member) {
        return Ok(TargetResolution {
            group_id,
            existing_link: Some(member.session_id.clone()),
            hidden_aliases: Vec::new(),
            deleted_aliases,
        });
    }
    // 失效成员保留记录、不自动复活；存在隐藏别名时由调用方阻止新建。
    Ok(TargetResolution {
        group_id,
        existing_link: None,
        hidden_aliases,
        deleted_aliases,
    })
}
