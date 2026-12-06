//! 复制入口：同档 / 跨档，以及用户确认后的坏行容错开关。
//!
//! 从 `session.rs` 拆出（B-04 触发行数棘轮，纯搬移）。

use serde_json::Value;

use super::*;
use crate::modules::account;

/// 把勾选的会话复制到目标账号（路径 B）。返回复制报告。
///
/// 档位以**目标账号**自身为准：数据根、数据库、备份目录、认证文件都取该档位。
/// 国际版能力不满足时直接返回明确错误，绝不写半成品（design D6）。
/// App 正在运行时拒绝写入：独立复制 API 与桌面端共用同一条生命周期保护。
pub fn copy_sessions_for_switch(
    target_acc: &Value,
    session_ids: &[String],
) -> Result<Value, String> {
    copy_sessions_for_switch_with_bad_lines(target_acc, session_ids, false)
}

/// 同档复制；`allow_bad_lines=true` 仅应由用户明确确认后的入口传入。
pub fn copy_sessions_for_switch_with_bad_lines(
    target_acc: &Value,
    session_ids: &[String],
    allow_bad_lines: bool,
) -> Result<Value, String> {
    let variant = account::variant_of(target_acc);
    let paths = SessionPaths::for_variant(variant);
    copy_sessions_for_switch_at_with_options(
        &paths,
        variant,
        target_acc,
        session_ids,
        process::is_workbuddy_running,
        allow_bad_lines,
    )
}

/// 把勾选的会话从**显式源账号**复制到**显式目标账号**（跨档复制入口，design §2.1）。
///
/// 与 [`copy_sessions_for_switch`] 的差异只在来源判定：源 uid 取自 `source_acc`，
/// 不再从目标档登录态读取；源档与目标档可为不同档位。写入侧仍以目标账号为准
/// （数据根、数据库、映射库、备份目录），源档只读。
pub fn copy_sessions_cross(
    source_acc: &Value,
    target_acc: &Value,
    session_ids: &[String],
) -> Result<Value, String> {
    copy_sessions_cross_with_bad_lines(source_acc, target_acc, session_ids, false)
}

/// 跨档复制；`allow_bad_lines=true` 仅应由用户明确确认后的入口传入。
pub fn copy_sessions_cross_with_bad_lines(
    source_acc: &Value,
    target_acc: &Value,
    session_ids: &[String],
    allow_bad_lines: bool,
) -> Result<Value, String> {
    let source_variant = account::variant_of(source_acc);
    let target_variant = account::variant_of(target_acc);
    let source_paths = SessionPaths::for_variant(source_variant);
    let target_paths = SessionPaths::for_variant(target_variant);
    let source_uid = account_uid(source_acc);
    if source_uid.is_empty() {
        return Err("源账号缺少 uid，无法复制会话".to_string());
    }
    let target_uid = account_uid(target_acc);
    if target_uid.is_empty() {
        return Err("目标账号缺少 uid，无法复制会话".to_string());
    }
    let source = CopySide {
        paths: &source_paths,
        variant: source_variant,
        uid: source_uid,
        account_id: nonempty_text(
            source_acc
                .get("id")
                .and_then(|v| v.as_str())
                .map(String::from),
        ),
    };
    let target = CopySide {
        paths: &target_paths,
        variant: target_variant,
        uid: target_uid,
        account_id: nonempty_text(
            target_acc
                .get("id")
                .and_then(|v| v.as_str())
                .map(String::from),
        ),
    };
    copy_sessions_cross_at_with_options(
        source,
        target,
        session_ids,
        process::is_workbuddy_running,
        SessionPaths::for_variant,
        allow_bad_lines,
    )
}
