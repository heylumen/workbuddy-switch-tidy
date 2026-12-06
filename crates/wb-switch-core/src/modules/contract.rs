//! 结构契约自检：断言「我们的代码依赖的库结构」还在，而不是断言客户端版本号。
//!
//! 为什么不用版本号：客户端的版本号对本地数据结构没有承诺，而我们的所有写入
//! （迁移改 `sessions.user_id`、恢复清 `deleted_at`、切号读 `allAccounts`）
//! 都依赖具体表与列。一旦官方改结构，我们宁可在体检里**明确报错**，
//! 也不要在某次迁移里写坏数据——这是 account-hub 的 `contract_check` 思路。
//!
//! 只读：不动任何文件，不建表、不写库。

use std::path::Path;

use serde::Serialize;

use crate::modules::session::{column_exists, open_db, table_exists, SessionPaths};
use crate::modules::variant::WbVariant;

/// 一条契约检查。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContractItem {
    pub name: String,
    /// `ok` / `missing` / `skip`（结构不存在但我们的功能不依赖它时）
    pub status: &'static str,
    pub detail: String,
}

/// 自检报告。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContractReport {
    pub variant: String,
    pub items: Vec<ContractItem>,
    /// 会让写入路径出错的问题（missing 项）。
    pub blocking: Vec<String>,
}

/// 检查本项目依赖的库结构。
pub fn check_contract(paths: &SessionPaths, variant: WbVariant) -> ContractReport {
    let mut items = Vec::new();
    let mut blocking = Vec::new();
    let db_path = paths.workbuddy_db();

    let mut push = |name: &str, status: &'static str, detail: String| {
        if status == "missing" {
            blocking.push(format!("{name}：{detail}"));
        }
        items.push(ContractItem {
            name: name.to_string(),
            status,
            detail,
        });
    };

    if !db_path.is_file() {
        push(
            "会话数据库",
            "missing",
            format!("{} 不存在；请先启动一次客户端", db_path.display()),
        );
        return ContractReport {
            variant: variant.as_str().to_string(),
            items,
            blocking,
        };
    }
    push("会话数据库", "ok", db_path.display().to_string());

    let Some(conn) = open_db(&db_path, true) else {
        // 打不开≠结构缺失：客户端持锁/占用时也会失败。归为 skip，
        // 否则一次占用就会让 `contract-check` 报「阻断」并退出码 2，属于误报。
        push(
            "打开数据库",
            "skip",
            "只读打开失败（可能被客户端占用）；请退出客户端后重试".to_string(),
        );
        return ContractReport {
            variant: variant.as_str().to_string(),
            items,
            blocking,
        };
    };

    // sessions：迁移、恢复、截断、审计全都依赖它
    if table_exists(&conn, "sessions") {
        push("表 sessions", "ok", "存在".to_string());
        for (column, why) in [
            ("id", "所有会话操作的定位键"),
            ("user_id", "归属迁移与审计"),
            ("deleted_at", "恢复已删除 / 筛选回收站"),
        ] {
            if column_exists(&conn, "sessions", column) {
                push(&format!("列 sessions.{column}"), "ok", why.to_string());
            } else {
                push(
                    &format!("列 sessions.{column}"),
                    "missing",
                    format!("缺失（{why} 会失效）"),
                );
            }
        }
        // 下列列缺失只降级不阻断：我们已有「列存在才写」的分支
        for column in ["space_id", "title", "updated_at"] {
            if column_exists(&conn, "sessions", column) {
                push(
                    &format!("列 sessions.{column}"),
                    "ok",
                    "可选列存在".to_string(),
                );
            } else {
                push(
                    &format!("列 sessions.{column}"),
                    "skip",
                    "可选列缺失，相关分支会自动降级".to_string(),
                );
            }
        }
    } else {
        push(
            "表 sessions",
            "missing",
            "缺失，几乎所有功能不可用".to_string(),
        );
    }

    // spaces / automations：整账号迁移（未来能力）与空间归属会用到
    for (table, column, note) in [
        ("spaces", "user_id", "空间归属"),
        ("automations", "owner_user_id", "定时任务归属"),
        (
            "automation_delivery_outbox",
            "owner_user_id",
            "任务投递归属",
        ),
    ] {
        if table_exists(&conn, table) {
            if column_exists(&conn, table, column) {
                push(&format!("列 {table}.{column}"), "ok", format!("{note}可用"));
            } else {
                push(
                    &format!("列 {table}.{column}"),
                    "skip",
                    format!("{note}列缺失：相关能力会跳过这张表"),
                );
            }
        } else {
            push(
                &format!("表 {table}"),
                "skip",
                format!("表不存在（本客户端版本无此结构，{note}跳过）"),
            );
        }
    }

    // 正文目录：没有它，恢复/截断都无从下手
    let projects = paths.projects_dir();
    if Path::new(&projects).is_dir() {
        push("正文目录", "ok", projects.display().to_string());
    } else {
        push(
            "正文目录",
            "missing",
            format!("{} 不存在", projects.display()),
        );
    }

    ContractReport {
        variant: variant.as_str().to_string(),
        items,
        blocking,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn sandbox(tag: &str) -> (std::path::PathBuf, SessionPaths) {
        let root = std::env::temp_dir().join(format!(
            "wb-contract-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(root.join("projects")).unwrap();
        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT, deleted_at INTEGER);",
        )
        .unwrap();
        let mut paths = SessionPaths::for_variant(WbVariant::Cn);
        paths.data_root = root.clone();
        paths.store_root = root.join("store");
        (root, paths)
    }

    /// 必需的列齐了就不能报 blocking；可选表缺失只算 skip。
    #[test]
    fn contract_passes_with_minimal_schema() {
        let (root, paths) = sandbox("ok");
        let report = check_contract(&paths, WbVariant::Cn);
        assert!(report.blocking.is_empty(), "{:?}", report.blocking);
        assert!(report
            .items
            .iter()
            .any(|item| item.name == "列 sessions.deleted_at" && item.status == "ok"));
        assert!(report
            .items
            .iter()
            .any(|item| item.name == "表 spaces" && item.status == "skip"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 少了 `deleted_at` 必须明确报 blocking（恢复功能会坏）。
    #[test]
    fn missing_deleted_at_blocks() {
        let (root, paths) = sandbox("missing");
        let conn = Connection::open(paths.workbuddy_db()).unwrap();
        conn.execute_batch("ALTER TABLE sessions DROP COLUMN deleted_at;")
            .unwrap();
        drop(conn);
        let report = check_contract(&paths, WbVariant::Cn);
        assert!(
            report
                .blocking
                .iter()
                .any(|line| line.contains("deleted_at")),
            "{:?}",
            report.blocking
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
