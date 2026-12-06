//! 账号失败熔断：连续失败 3 次后暂停自动探测 30 分钟。
//!
//! 背景：账号失效或网关持续 5xx 时，保活、惰性刷新、额度查询会一轮轮重试，
//! 既放大风控特征，也让界面一直显示「刷新中」。这里把失败次数与暂停截止时间
//! 落到 `~/.wb-switch/account_state.json`，自动路径先看熔断状态再决定是否发请求。
//!
//! 口径：
//! - 只影响**自动**刷新（`ensure_fresh_token` / 保活）；用户手动刷新直接调用
//!   `refresh_account_token`，不受暂停限制。
//! - 成功一次即清零；暂停到期后重新计数。
//! - 鉴权失败与临时失败都计数；鉴权失败另有 `needs_relogin` 标记，自动路径本来就会跳过。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::modules::config::{atomic_write, now_ms, store_dir};

pub const FAILURE_THRESHOLD: u32 = 3;
pub const PAUSE_MS: i64 = 30 * 60 * 1000;
const STATE_FILE: &str = "account_state.json";
const LAST_ERROR_MAX_CHARS: usize = 240;

static STATE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountState {
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub paused_until: i64,
    #[serde(default)]
    pub last_failure_at: i64,
    #[serde(default)]
    pub last_error: String,
}

pub fn state_file() -> PathBuf {
    store_dir().join(STATE_FILE)
}

/// 账号键：优先本地 id，其次 uid，最后 email；不把 token 写进状态文件。
pub fn account_key(account: &Value) -> String {
    for key in ["id", "uid", "email"] {
        if let Some(value) = account.get(key).and_then(Value::as_str) {
            if !value.trim().is_empty() {
                return format!("{key}:{}", value.trim());
            }
        }
    }
    "anonymous".to_string()
}

fn load_at(path: &Path) -> BTreeMap<String, AccountState> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_at(path: &Path, states: &BTreeMap<String, AccountState>) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err("账号熔断状态路径没有父目录".to_string());
    };
    std::fs::create_dir_all(parent).map_err(|error| format!("创建熔断状态目录失败：{error}"))?;
    if states.is_empty() {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("清理熔断状态文件失败：{error}")),
        }
    }
    let content = serde_json::to_string_pretty(states)
        .map_err(|error| format!("序列化熔断状态失败：{error}"))?;
    atomic_write(path, &content).map_err(|error| format!("写入熔断状态失败：{error}"))
}

fn sanitize_reason(reason: &str) -> String {
    let trimmed = reason.trim();
    if trimmed.chars().count() <= LAST_ERROR_MAX_CHARS {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(LAST_ERROR_MAX_CHARS).collect();
    out.push('…');
    out
}

/// 该账号是否处于暂停期；返回剩余毫秒。
pub fn pause_remaining_ms(account: &Value, now: i64) -> Option<i64> {
    let _guard = STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let states = load_at(&state_file());
    states
        .get(&account_key(account))
        .map(|state| state.paused_until.saturating_sub(now))
        .filter(|remaining| *remaining > 0)
}

/// 记录一次失败；返回本次是否触发熔断及暂停截止时间。
pub fn record_failure(account: &Value, reason: &str) -> Result<Option<i64>, String> {
    record_failure_at(account, reason, now_ms(), FAILURE_THRESHOLD, PAUSE_MS)
}

fn record_failure_at(
    account: &Value,
    reason: &str,
    now: i64,
    threshold: u32,
    pause_ms: i64,
) -> Result<Option<i64>, String> {
    let _guard = STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = state_file();
    let mut states = load_at(&path);
    let key = account_key(account);
    let state = states.entry(key).or_default();
    state.last_failure_at = now;
    state.last_error = sanitize_reason(reason);

    // 暂停期内再次失败不延长暂停，也不累加计数：手动重试不应把窗口越推越远。
    if state.paused_until > now {
        let until = state.paused_until;
        save_at(&path, &states)?;
        return Ok(Some(until));
    }

    state.consecutive_failures = state.consecutive_failures.saturating_add(1);
    if state.consecutive_failures >= threshold.max(1) {
        state.consecutive_failures = 0;
        state.paused_until = now.saturating_add(pause_ms.max(0));
        let until = state.paused_until;
        save_at(&path, &states)?;
        return Ok(Some(until));
    }
    save_at(&path, &states)?;
    Ok(None)
}

/// 成功一次即清零；不保留历史错误，避免状态文件长期膨胀。
pub fn record_success(account: &Value) -> Result<(), String> {
    let _guard = STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = state_file();
    let mut states = load_at(&path);
    let key = account_key(account);
    if states.remove(&key).is_none() {
        return Ok(());
    }
    save_at(&path, &states)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wb-circuit-{name}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        crate::modules::config::set_test_home(Some(dir.clone()));
        dir
    }

    fn clear_test_home(dir: &Path) {
        crate::modules::config::set_test_home(None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn three_consecutive_failures_pause_for_thirty_minutes() {
        let dir = test_home("pause");
        let account = json!({"id": "a", "uid": "u"});
        let now = 1_700_000_000_000i64;
        assert_eq!(
            record_failure_at(&account, "network", now, 3, 30 * 60 * 1000).unwrap(),
            None
        );
        assert_eq!(
            record_failure_at(&account, "network", now + 1, 3, 30 * 60 * 1000).unwrap(),
            None
        );
        let until = record_failure_at(&account, "network", now + 2, 3, 30 * 60 * 1000).unwrap();
        assert_eq!(until, Some(now + 2 + 30 * 60 * 1000));
        assert_eq!(
            pause_remaining_ms(&account, now + 3),
            Some(30 * 60 * 1000 - 1)
        );
        clear_test_home(&dir);
    }

    #[test]
    fn success_clears_failure_streak() {
        let dir = test_home("success");
        let account = json!({"id": "a"});
        let now = 1_700_000_000_000i64;
        record_failure_at(&account, "network", now, 3, 1000).unwrap();
        record_failure_at(&account, "network", now + 1, 3, 1000).unwrap();
        record_success(&account).unwrap();
        assert_eq!(
            record_failure_at(&account, "network", now + 2, 3, 1000).unwrap(),
            None
        );
        assert_eq!(pause_remaining_ms(&account, now + 3), None);
        clear_test_home(&dir);
    }

    #[test]
    fn pause_expires_and_does_not_extend_inside_window() {
        let dir = test_home("expire");
        let account = json!({"id": "a"});
        let now = 1_700_000_000_000i64;
        for offset in 0..3 {
            record_failure_at(&account, "network", now + offset, 3, 1000).unwrap();
        }
        assert_eq!(pause_remaining_ms(&account, now + 3), Some(999));
        // 暂停期内手动重试失败：截止时间不变
        let inside = record_failure_at(&account, "network", now + 10, 3, 1000).unwrap();
        assert_eq!(inside, Some(now + 2 + 1000));
        assert_eq!(pause_remaining_ms(&account, now + 1002), None);
        clear_test_home(&dir);
    }

    #[test]
    fn accounts_are_isolated() {
        let dir = test_home("isolated");
        let a = json!({"id": "a"});
        let b = json!({"id": "b"});
        let now = 1_700_000_000_000i64;
        for offset in 0..3 {
            record_failure_at(&a, "network", now + offset, 3, 1000).unwrap();
        }
        assert!(pause_remaining_ms(&a, now + 3).is_some());
        assert_eq!(pause_remaining_ms(&b, now + 3), None);
        clear_test_home(&dir);
    }

    #[test]
    fn state_is_persisted_and_keyed_without_token() {
        let dir = test_home("persist");
        let account = json!({"id": "a", "refresh_token": "secret-token"});
        record_failure_at(&account, "network", 1_700_000_000_000i64, 3, 1000).unwrap();
        let raw = std::fs::read_to_string(state_file()).unwrap();
        assert!(raw.contains("id:a"));
        assert!(!raw.contains("secret-token"));
        clear_test_home(&dir);
    }
}
