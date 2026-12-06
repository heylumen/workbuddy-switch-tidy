//! 环境变量体检：把「用户设了但没生效」的配置摆到明面上。
//!
//! 为什么需要：本项目有 6 个数值型环境变量，解析函数对**非法值一律静默回落默认**。
//! 于是最常见的排障场景是「我明明设了上限，为什么还是被拒」——没有任何地方能看见
//! 设进去的值被夹取或回落到什么。这个模块只做**只读汇总**，不改变任何行为。
//!
//! 每条判定分四档：
//! - `default`：未设置，用默认值；
//! - `applied`：设置的值就是生效值；
//! - `clamped`：设置的值被夹取到安全区间（例如上限超过硬顶）；
//! - `invalid`：设置的值无法解析，已回落默认——**这类最需要用户注意**。

use serde::Serialize;

/// 单条环境变量的体检结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvEntry {
    pub name: String,
    /// 原始值（未设置时为 None）。
    pub raw: Option<String>,
    /// 实际生效值（已夹取/回落后的值）。
    pub effective: String,
    /// `default` / `applied` / `clamped` / `invalid`
    pub status: &'static str,
    /// 人话说明：生效区间或为什么不生效。
    pub note: String,
}

/// 体检报告。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvCheckReport {
    pub entries: Vec<EnvEntry>,
    /// 需要用户处理的问题（目前只收 invalid）。
    pub warnings: Vec<String>,
}

fn raw_of(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 比对「原始值」与「生效值」得到状态；`parse_ok` 为原始值本身能否解析。
fn judge(raw: &Option<String>, effective: u64, parsed: bool) -> &'static str {
    match raw {
        None => "default",
        Some(_) if !parsed => "invalid",
        Some(value) => match value.parse::<u64>() {
            Ok(number) if number == effective => "applied",
            _ => "clamped",
        },
    }
}

/// 只读体检：读取 6 个数值型配置并给出「是否真的生效」。
pub fn check() -> EnvCheckReport {
    check_with(raw_of)
}

/// 可注入取值器的实现：单测直接喂假值，**不动进程环境变量**。
///
/// 为什么这点很重要：`std::env::set_var` 是进程级的，并行测试之间会互相污染
/// （实测过「单跑通过、全量跑失败」的假失败）。把取值器做成参数就从根上消除这类抖动。
pub(crate) fn check_with(lookup: impl Fn(&str) -> Option<String>) -> EnvCheckReport {
    use crate::modules::session_link;
    use crate::modules::storage;

    let mut entries: Vec<EnvEntry> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // 1) 复制：单会话上限（MB）
    {
        let name = crate::modules::session::COPY_MAX_MB_ENV;
        let raw = lookup(name);
        let effective = crate::modules::session::parse_copy_max_mb(raw.as_deref());
        let parsed = raw
            .as_deref()
            .map(|value| value.parse::<u64>().is_ok())
            .unwrap_or(false);
        let status = judge(&raw, effective, parsed);
        entries.push(EnvEntry {
            name: name.to_string(),
            raw: raw.clone(),
            effective: format!("{effective} MB"),
            status,
            note: "单会话复制上限，区间 64–4096".to_string(),
        });
        if status == "invalid" {
            warnings.push(format!("{name} 的值无法解析，已回落默认 512 MB"));
        }
    }

    // 2) 复制：单次总量上限（GB）
    {
        let name = crate::modules::session::COPY_TOTAL_MAX_GB_ENV;
        let raw = lookup(name);
        let effective = crate::modules::session::parse_copy_total_max_gb(raw.as_deref());
        let parsed = raw
            .as_deref()
            .map(|value| value.parse::<u64>().is_ok())
            .unwrap_or(false);
        let status = judge(&raw, effective, parsed);
        entries.push(EnvEntry {
            name: name.to_string(),
            raw: raw.clone(),
            effective: format!("{effective} GB"),
            status,
            note: "单次复制总量上限，区间 1–512".to_string(),
        });
        if status == "invalid" {
            warnings.push(format!("{name} 的值无法解析，已回落默认 20 GB"));
        }
    }

    // 3) 会话摘要：单文件扫描上限（MB）
    {
        let name = "WB_SWITCH_SESSION_SUMMARY_MAX_MB";
        let raw = lookup(name);
        // 该解析函数返回**字节**（MB → 字节已换算），展示时换回 MB。
        let effective = session_link::parse_summary_max_mb(raw.as_deref()) / 1024 / 1024;
        let parsed = raw
            .as_deref()
            .map(|value| value.parse::<u64>().is_ok())
            .unwrap_or(false);
        let status = judge(&raw, effective, parsed);
        entries.push(EnvEntry {
            name: name.to_string(),
            raw: raw.clone(),
            effective: format!("{effective} MB"),
            status,
            note: "详情页自动校验的正文上限，区间 8–2048；超过则跳过内容校验".to_string(),
        });
        if status == "invalid" {
            warnings.push(format!("{name} 的值无法解析，已回落默认 512 MB"));
        }
    }

    // 4) 会话摘要：记录数上限
    {
        let name = "WB_SWITCH_SESSION_SUMMARY_MAX_RECORDS";
        let raw = lookup(name);
        let effective = session_link::parse_summary_max_records(raw.as_deref());
        let parsed = raw
            .as_deref()
            .map(|value| value.parse::<u64>().is_ok())
            .unwrap_or(false);
        let status = judge(&raw, effective as u64, parsed);
        entries.push(EnvEntry {
            name: name.to_string(),
            raw: raw.clone(),
            effective: format!("{effective} 条"),
            status,
            note: "参与摘要比对的记录数上限，区间 1 万–500 万".to_string(),
        });
        if status == "invalid" {
            warnings.push(format!("{name} 的值无法解析，已回落默认 30 万条"));
        }
    }

    // 5) 回收站保留天数
    {
        let name = "WB_SWITCH_TRASH_RETENTION_DAYS";
        let raw = lookup(name);
        let effective = storage::parse_retention_days(raw.as_deref());
        let parsed = raw
            .as_deref()
            .map(|value| value.parse::<u32>().is_ok())
            .unwrap_or(false);
        let status = judge(&raw, effective as u64, parsed);
        entries.push(EnvEntry {
            name: name.to_string(),
            raw: raw.clone(),
            effective: format!("{effective} 天"),
            status,
            note: "回收站保留天数，区间 0–365（0 = 关闭自动清理）".to_string(),
        });
        if status == "invalid" {
            warnings.push(format!("{name} 的值无法解析，已回落默认 30 天"));
        }
    }

    // 6) 迁移备份保留批次
    {
        let name = "WB_SWITCH_MOVE_BACKUP_KEEP";
        let raw = lookup(name);
        let effective = crate::modules::session::parse_move_backup_keep(raw.as_deref());
        let parsed = raw
            .as_deref()
            .map(|value| value.parse::<u64>().is_ok())
            .unwrap_or(false);
        let status = judge(&raw, effective as u64, parsed);
        entries.push(EnvEntry {
            name: name.to_string(),
            raw: raw.clone(),
            effective: format!("{effective} 批"),
            status,
            note: "迁移前数据库备份保留批次，区间 1–200".to_string(),
        });
        if status == "invalid" {
            warnings.push(format!("{name} 的值无法解析，已回落默认 10 批"));
        }
    }

    // 7) 切号频率（只报生效值，不做夹取判定：它按分钟窗口计算，语义不同）
    {
        let min_interval = crate::modules::switch::switch_min_interval_ms();
        entries.push(EnvEntry {
            name: "WB_SWITCH_MIN_INTERVAL_MS".to_string(),
            raw: lookup("WB_SWITCH_MIN_INTERVAL_MS"),
            effective: format!("{min_interval} ms"),
            status: if lookup("WB_SWITCH_MIN_INTERVAL_MS").is_some() {
                "applied"
            } else {
                "default"
            },
            note: "两次切换的最小间隔（防误连点与风控）".to_string(),
        });
        entries.push(EnvEntry {
            name: "WB_SWITCH_MAX_PER_WINDOW".to_string(),
            raw: lookup("WB_SWITCH_MAX_PER_WINDOW"),
            effective: crate::modules::switch::switch_max_per_window().to_string(),
            status: if lookup("WB_SWITCH_MAX_PER_WINDOW").is_some() {
                "applied"
            } else {
                "default"
            },
            note: "窗口内允许的切换次数".to_string(),
        });
    }

    EnvCheckReport { entries, warnings }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 不设任何变量：全部 default、无告警。
    #[test]
    fn unset_values_report_defaults_without_warnings() {
        let report = check_with(|_| None);
        assert!(report.entries.len() >= 8, "{}", report.entries.len());
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert!(
            report.entries.iter().all(|entry| entry.status == "default"),
            "{:?}",
            report
                .entries
                .iter()
                .map(|entry| (&entry.name, entry.status))
                .collect::<Vec<_>>()
        );
    }

    /// 非法值必须标成 invalid 并进入 warnings：这是「我设了为什么不生效」的唯一线索。
    #[test]
    fn invalid_value_is_flagged_and_explained() {
        let report = check_with(|name| {
            (name == "WB_SWITCH_COPY_MAX_MB").then(|| "not-a-number".to_string())
        });
        let entry = report
            .entries
            .iter()
            .find(|entry| entry.name == "WB_SWITCH_COPY_MAX_MB")
            .expect("必须包含该变量");
        assert_eq!(entry.status, "invalid");
        assert_eq!(entry.effective, "512 MB", "应显示回落后的实际值");
        assert!(report.warnings.iter().any(|line| line.contains("512 MB")));
    }

    /// 越界值标成 clamped，生效值显示夹取后的结果。
    #[test]
    fn out_of_range_value_is_reported_as_clamped() {
        let report =
            check_with(|name| (name == "WB_SWITCH_COPY_TOTAL_MAX_GB").then(|| "9999".to_string()));
        let entry = report
            .entries
            .iter()
            .find(|entry| entry.name == "WB_SWITCH_COPY_TOTAL_MAX_GB")
            .expect("必须包含该变量");
        assert_eq!(entry.status, "clamped");
        assert_eq!(entry.effective, "512 GB");
    }

    /// 正常值标成 applied。
    #[test]
    fn valid_value_is_applied() {
        let report =
            check_with(|name| (name == "WB_SWITCH_MOVE_BACKUP_KEEP").then(|| "5".to_string()));
        let entry = report
            .entries
            .iter()
            .find(|entry| entry.name == "WB_SWITCH_MOVE_BACKUP_KEEP")
            .expect("必须包含该变量");
        assert_eq!(entry.status, "applied");
        assert_eq!(entry.effective, "5 批");
    }
}
