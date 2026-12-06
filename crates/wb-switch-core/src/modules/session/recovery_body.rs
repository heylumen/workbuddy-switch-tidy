//! 恢复第一步：判定目标正文现状（只读）。
//!
//! 从 `session.rs` 拆出（坏行恢复使主文件触发行数棘轮，纯搬移）。

use super::{find_project_jsonl, OpPhase, Operation, SessionPaths};
use crate::modules::session_link::{self, ContentState, NormalizedContent, TolerantContentState};

/// 目标正文现状判定（恢复的第一步）。
pub(crate) enum BodyCheck {
    /// 正文与操作记录一致。
    Verified(NormalizedContent),
    /// 尚未写入（操作停在 Prepared 阶段）。
    Absent,
    /// 中间产物被改动/丢失：停止恢复。
    NeedsRecovery(String),
}

pub(crate) fn check_target_body(paths: &SessionPaths, operation: &Operation) -> BodyCheck {
    let Some(path) = find_project_jsonl(paths, &operation.target.session_id) else {
        return if operation.phase >= OpPhase::BodyWritten {
            BodyCheck::NeedsRecovery("目标内容丢失，已停止恢复".to_string())
        } else {
            BodyCheck::Absent
        };
    };
    let state = session_link::read_content_snapshot_with_version(
        &path,
        &operation.target.session_id,
        session_link::DIGEST_VERSION_V2,
    );
    match state {
        ContentState::Ready(content) => {
            if content.normalized.total_digest == operation.expected_content_digest {
                BodyCheck::Verified(content.normalized)
            } else {
                BodyCheck::NeedsRecovery(
                    "目标内容与操作记录不一致（可能被其它程序改动），已停止恢复".to_string(),
                )
            }
        }
        ContentState::Unavailable(reason) => {
            // 用户确认过坏行容错时，目标正文也可能含坏行；严格失败后再按同一容错口径核验，
            // 仍要求摘要与操作记录一致，不放松“内容是否被改动”的判断。
            match session_link::read_content_snapshot_v2_tolerant(
                &path,
                &operation.target.session_id,
            ) {
                TolerantContentState::Ready(tolerant)
                    if tolerant.snapshot.normalized.total_digest
                        == operation.expected_content_digest =>
                {
                    BodyCheck::Verified(tolerant.snapshot.normalized)
                }
                TolerantContentState::Ready(_) => BodyCheck::NeedsRecovery(
                    "目标内容与操作记录不一致（可能被其它程序改动），已停止恢复".to_string(),
                ),
                TolerantContentState::Missing => {
                    BodyCheck::NeedsRecovery("目标内容丢失，已停止恢复".to_string())
                }
                TolerantContentState::Unavailable(_) => {
                    BodyCheck::NeedsRecovery(format!("目标内容不可验证（{reason}），已停止恢复"))
                }
            }
        }
        ContentState::Missing => {
            if operation.phase >= OpPhase::BodyWritten {
                BodyCheck::NeedsRecovery("目标内容丢失，已停止恢复".to_string())
            } else {
                BodyCheck::Absent
            }
        }
    }
}
