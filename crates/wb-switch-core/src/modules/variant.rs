//! WorkBuddy 档位（国内版 / 国际版）的单一事实来源。
//!
//! 档位差异（域名、登录态文件、应用身份、数据根、能力声明）只允许从这里取，
//! 其它模块不得再出现档位相关字面量。缺省档位为 `Cn`，历史数据零迁移。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

use crate::modules::config::{
    home_dir, CHECKIN_API_PREFIX, WORKBUDDY_API_ENDPOINT, WORKBUDDY_API_PREFIX, WORKBUDDY_PLATFORM,
};

/// 国际版 API 基址。
const AI_API_ENDPOINT: &str = "https://www.workbuddy.ai";
/// 国际版 OAuth `platform` 参数。
const AI_OAUTH_PLATFORM: &str = "workbuddy-ai";
/// 账号 / 响应 `domain` 判据：该后缀视为国际版。
const AI_DOMAIN_SUFFIX: &str = ".workbuddy.ai";
/// 国际版 billing 接口前缀（实测形态；国内版为 config 里的 `/v2/billing/meter`）。
const AI_BILLING_PREFIX: &str = "/billing/meter";

/// CodeBuddy 系产品域：国内版（客户端 `product.json` 的 internalDomain 成员）。
const CN_CODEBUDDY_DOMAIN: &str = "www.codebuddy.cn";
/// CodeBuddy 系产品域：国际版（客户端 `product.json` 的 externalDomain 成员）。
const AI_CODEBUDDY_DOMAIN: &str = "www.codebuddy.ai";

const CN_AUTH_FILE_NAME: &str = "workbuddy-desktop.info";
const AI_AUTH_FILE_NAME: &str = "workbuddy-desktop-ai.info";
const CN_DATA_ROOT: &str = ".workbuddy";
const AI_DATA_ROOT: &str = ".workbuddy-ai";

/// Windows 客户端进程名（可执行文件主名，不带 `.exe`）。
///
/// 必须覆盖**同一产品的不同打包名**：5.12.3 的桌面端主进程叫 `WorkBuddy-app.exe`
/// （安装路径 `<dir>/versions/<ver>/WorkBuddy-app.exe`），只认 `WorkBuddy` 会让
/// 「运行中保护」静默失效——本机实测 6 个 `WorkBuddy-app.exe` 在跑，`status` 却报「未运行」，
/// 于是在客户端活着的时候也允许搬正文/切账号。多列一个名字最坏只是多一次 tasklist 查询。
const CN_WINDOWS_IMAGES: [&str; 2] = ["WorkBuddy", "WorkBuddy-app"];
/// 国际版同理；`WorkBuddyAI-app` 是对称命名的预置项（本机未装国际版，未实测）。
const AI_WINDOWS_IMAGES: [&str; 2] = ["WorkBuddyAI", "WorkBuddyAI-app"];

const CN_MACOS_APPS: [&str; 1] = ["WorkBuddy.app"];
const AI_MACOS_APPS: [&str; 1] = ["WorkBuddy AI.app"];
const CN_MACOS_BUNDLE_ID: &str = "com.tencent.workbuddy.mac";
const AI_MACOS_BUNDLE_ID: &str = "com.workbuddy.workbuddy-ai";

const CN_LINUX_APP: &str = "/usr/bin/workbuddy";
const AI_LINUX_APP: &str = "/usr/bin/workbuddy-ai";

/// 目标平台。登录态文件目录按平台分支；显式取值便于单测覆盖三平台。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // 非当前平台的变体只在本模块单测中构造
pub(crate) enum HostOs {
    Macos,
    Windows,
    Linux,
}

impl HostOs {
    fn current() -> Self {
        #[cfg(target_os = "macos")]
        return Self::Macos;
        #[cfg(target_os = "windows")]
        return Self::Windows;
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        return Self::Linux;
    }
}

/// 注入 CodeBuddy 系目标（VS Code 扩展 / CN IDE / 国际版 IDE）前的产品域规范化。
///
/// WorkBuddy 客户端首次登录写下的 `www.workbuddy.{cn,ai}` 不在 CodeBuddy 客户端
/// `product.json` 的 internalDomain / externalDomain 列表里，扩展会把它归类为
/// `selfhosted`——该分支会读取「企业版端点」设置（`enterpriseEndpoint`），用户一旦配置
/// 就会把请求打到那个端点。这里只映射两个已知产品域；其它域（企业自建 / iOA /
/// cloudHosted / 已是 codebuddy 域）原样透传；空域按档位补产品默认域（避免国际版账号
/// 空域回落到国内默认端点）。WorkBuddy 桌面目标不经过这里，保持原域。
pub fn codebuddy_domain_for(domain: &str, variant: WbVariant) -> String {
    let trimmed = domain.trim();
    if trimmed.is_empty() {
        return variant.codebuddy_domain().to_string();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "www.workbuddy.cn" | "workbuddy.cn" => CN_CODEBUDDY_DOMAIN.to_string(),
        "www.workbuddy.ai" | "workbuddy.ai" => AI_CODEBUDDY_DOMAIN.to_string(),
        _ => trimmed.to_string(),
    }
}

/// 域名是否为国际版域（只认后缀，避免相似域名被误判）。
fn has_ai_domain_suffix(domain: &str) -> bool {
    domain
        .trim()
        .to_ascii_lowercase()
        .ends_with(AI_DOMAIN_SUFFIX)
}

/// WorkBuddy 档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WbVariant {
    /// 国内版。
    Cn,
    /// 国际版。
    Ai,
}

impl WbVariant {
    /// 全部档位（遍历入口，如按档位轮询/展示）。
    pub const ALL: [WbVariant; 2] = [WbVariant::Cn, WbVariant::Ai];

    /// 档位名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cn => "cn",
            Self::Ai => "ai",
        }
    }

    /// 解析档位字符串；未知/空/缺省一律回落国内版（向后兼容）。
    pub fn parse(raw: Option<&str>) -> Self {
        match raw
            .map(str::trim)
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "ai" | "intl" | "global" => Self::Ai,
            _ => Self::Cn,
        }
    }

    /// 从账号记录判定档位：显式 `variant` 字段优先，其次 `domain` 后缀兜底。
    pub fn from_account(acc: &Value) -> Self {
        if let Some(raw) = acc.get("variant").and_then(Value::as_str).map(str::trim) {
            if !raw.is_empty() {
                return Self::parse(Some(raw));
            }
        }
        if has_ai_domain_suffix(acc.get("domain").and_then(Value::as_str).unwrap_or("")) {
            Self::Ai
        } else {
            Self::Cn
        }
    }

    /// 域名是否与本档位相符。
    ///
    /// 国际版期望 `.workbuddy.ai` 后缀，国内版期望非该后缀；空域名无法判定，
    /// 视为相符（由调用方按各自的兼容策略决定是否放行）。
    pub fn matches_domain(self, domain: &str) -> bool {
        let domain = domain.trim();
        if domain.is_empty() {
            return true;
        }
        match self {
            Self::Ai => has_ai_domain_suffix(domain),
            Self::Cn => !has_ai_domain_suffix(domain),
        }
    }

    // -----------------------------------------------------------------------
    // 网络
    // -----------------------------------------------------------------------

    /// API 基址。
    pub fn api_endpoint(self) -> &'static str {
        match self {
            Self::Cn => WORKBUDDY_API_ENDPOINT,
            Self::Ai => AI_API_ENDPOINT,
        }
    }

    /// 设备码流程接口前缀（两档位相同）。
    pub fn api_prefix(self) -> &'static str {
        WORKBUDDY_API_PREFIX
    }

    /// CodeBuddy 系目标的规范产品域（注入会话时使用）。
    pub fn codebuddy_domain(self) -> &'static str {
        match self {
            Self::Cn => CN_CODEBUDDY_DOMAIN,
            Self::Ai => AI_CODEBUDDY_DOMAIN,
        }
    }

    /// OAuth `platform` 参数。
    pub fn oauth_platform(self) -> &'static str {
        match self {
            Self::Cn => WORKBUDDY_PLATFORM,
            Self::Ai => AI_OAUTH_PLATFORM,
        }
    }

    /// billing 接口路径候选（顺序即回落顺序）。
    ///
    /// 国内版只返回给定路径本身，与改造前逐字一致；国际版实测走
    /// `/billing/meter/...`，故先试去掉 `/v2` 的形态，再回落 `/v2/...`。
    /// **只有 HTTP 404 才允许换下一个候选**（401/10085/传输错误都不是路径问题）。
    pub fn billing_paths(self, path: &str) -> Vec<String> {
        match self {
            Self::Cn => vec![path.to_string()],
            Self::Ai => {
                let primary = path
                    .strip_prefix(CHECKIN_API_PREFIX)
                    .map(|rest| format!("{AI_BILLING_PREFIX}{rest}"))
                    .unwrap_or_else(|| path.to_string());
                let fallback = format!("/v2{primary}");
                if fallback == primary {
                    vec![primary]
                } else {
                    vec![primary, fallback]
                }
            }
        }
    }

    /// 签到接口路径候选（`suffix` 形如 `"/daily-checkin"`、`"/checkin-activity-status"`）。
    ///
    /// 与积分接口 `billing_paths` 分开：积分在国际版先走无前缀 `/billing/meter/...`，
    /// 但官方 5.12.5 签到抓包与 5.13.x 实测确认签到主路径是 **`/v2/billing/meter/...`**；
    /// 国际版把无前缀 `/billing/meter/...` 留作 **仅 404** 时的兜底候选。
    pub fn checkin_paths(self, suffix: &str) -> Vec<String> {
        match self {
            Self::Cn => vec![format!("{CHECKIN_API_PREFIX}{suffix}")],
            Self::Ai => vec![
                format!("{CHECKIN_API_PREFIX}{suffix}"),
                format!("{AI_BILLING_PREFIX}{suffix}"),
            ],
        }
    }

    /// 签到请求的 API 基址（按账号 `domain` 白名单映射，绝不直接拼接原始 domain）。
    ///
    /// 国际版存在 `workbuddy.ai` 与 `codebuddy.ai` 两个产品域：只有精确等于或为
    /// `codebuddy.ai` 子域时才用 `https://www.codebuddy.ai`，其余（含空域、
    /// `workbuddy.ai` 子域及任何伪装后缀如 `codebuddy.ai.evil.com`）一律回落
    /// `https://www.workbuddy.ai`，防止凭据被诱导发往攻击者主机。
    pub fn checkin_api_base(self, account: &Value) -> String {
        match self {
            Self::Cn => self.api_endpoint().to_string(),
            Self::Ai => {
                let raw = account
                    .get("domain")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let no_scheme = raw
                    .strip_prefix("https://")
                    .or_else(|| raw.strip_prefix("http://"))
                    .unwrap_or(&raw);
                let host = no_scheme
                    .split(['/', ':', '?', '#'])
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('.');
                if host == "codebuddy.ai" || host.ends_with(".codebuddy.ai") {
                    "https://www.codebuddy.ai".to_string()
                } else {
                    AI_API_ENDPOINT.to_string()
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // 本地
    // -----------------------------------------------------------------------
    /// 官方登录态文件路径（**解析后**的读写位置）。
    ///
    /// 5.13 起客户端把登录态从 `%LOCALAPPDATA%\CodeBuddyExtension\Data\Public\auth`
    /// 迁到 `<数据根>/auth`（`.migrated` 标记 + `$wbEncrypted` 加密信封）。
    /// 这里按「新文件存在 → 新；旧文件存在 → 旧；都没有 → 旧」解析，
    /// 让旧客户端与 5.13+ 同时可用；写入目标另由 `auth_file_write_path` 决定。
    pub fn auth_file_path(self) -> PathBuf {
        let modern = self.auth_file_path_modern();
        if modern.is_file() {
            return modern;
        }
        let legacy = self.auth_file_path_legacy();
        if legacy.is_file() {
            return legacy;
        }
        legacy
    }

    /// 5.13+ 的登录态文件：`<数据根>/auth/<name>`（与客户端 `resolveAuthStorageDirectory` 一致）。
    pub fn auth_file_path_modern(self) -> PathBuf {
        self.data_root().join("auth").join(self.auth_file_name())
    }

    /// 旧版登录态文件：`.../CodeBuddyExtension/Data/Public/auth/<name>`（现已标记为 legacy）。
    pub fn auth_file_path_legacy(self) -> PathBuf {
        self.auth_file_path_at(&home_dir(), HostOs::current())
    }

    fn auth_file_path_at(self, home: &Path, os: HostOs) -> PathBuf {
        let dir = match os {
            HostOs::Macos => "Library/Application Support/CodeBuddyExtension/Data/Public/auth",
            HostOs::Windows => "AppData/Local/CodeBuddyExtension/Data/Public/auth",
            HostOs::Linux => ".local/share/CodeBuddyExtension/Data/Public/auth",
        };
        home.join(dir).join(self.auth_file_name())
    }

    /// 登录态文件名。
    fn auth_file_name(self) -> &'static str {
        match self {
            Self::Cn => CN_AUTH_FILE_NAME,
            Self::Ai => AI_AUTH_FILE_NAME,
        }
    }

    /// 切换前备份文件名（两档位可区分，避免同名互相覆盖）。
    pub fn backup_file_name(self, ts: &str) -> String {
        let stem = self.auth_file_name().trim_end_matches(".info");
        format!("{stem}.{ts}.info")
    }

    /// 客户端数据根。
    pub fn data_root(self) -> PathBuf {
        home_dir().join(match self {
            Self::Cn => CN_DATA_ROOT,
            Self::Ai => AI_DATA_ROOT,
        })
    }

    /// exe 路径缓存的分键（与档位名同形，独立方法便于将来单独演进盘上格式）。
    pub fn exe_cache_key(self) -> &'static str {
        self.as_str()
    }

    // -----------------------------------------------------------------------
    // 应用身份
    // -----------------------------------------------------------------------

    /// Windows 映像名（精确等价匹配，忽略 `.exe` 与大小写）。
    pub fn windows_image_names(self) -> &'static [&'static str] {
        match self {
            Self::Cn => &CN_WINDOWS_IMAGES,
            Self::Ai => &AI_WINDOWS_IMAGES,
        }
    }

    /// macOS app 名（候选目录与进程模式的主名）。
    pub fn macos_app_names(self) -> &'static [&'static str] {
        match self {
            Self::Cn => &CN_MACOS_APPS,
            Self::Ai => &AI_MACOS_APPS,
        }
    }

    /// macOS 优雅退出用的 bundle id。
    pub fn macos_bundle_id(self) -> &'static str {
        match self {
            Self::Cn => CN_MACOS_BUNDLE_ID,
            Self::Ai => AI_MACOS_BUNDLE_ID,
        }
    }

    /// macOS app 路径探测全失败时的回落路径。
    pub fn macos_default_app_path(self) -> PathBuf {
        Path::new("/Applications").join(self.macos_app_names()[0])
    }

    /// Linux 默认可执行文件路径。
    pub fn linux_app_path(self) -> PathBuf {
        PathBuf::from(match self {
            Self::Cn => CN_LINUX_APP,
            Self::Ai => AI_LINUX_APP,
        })
    }

    /// Linux 进程查询模式。
    pub fn linux_process_pattern(self) -> &'static str {
        match self {
            Self::Cn => "workbuddy",
            Self::Ai => "workbuddy-ai",
        }
    }

    // -----------------------------------------------------------------------
    // 能力声明
    // -----------------------------------------------------------------------

    /// 成长中心（派猫猫旅行）仅国内版开放。
    pub fn supports_travel(self) -> bool {
        matches!(self, Self::Cn)
    }

    /// 该档位是否支持签到，**同时门控请求与待签到集合**。
    ///
    /// 国内版一直支持；国际版自官方 5.12.5（2026-12-15）起上线签到活动，走
    /// `/v2/billing/meter/daily-checkin`（每日积分以活动配置为准，实测 25 积分），
    /// 活动是否开启由 `checkin-activity-status` 的 `active` 与账号资格决定。
    /// 企业号、加密信封号等不具备个人签到条件的账号在 `checkin` 模块按账号粒度跳过，
    /// 不计入「今天是否全部已签到」的待签到集合（见 `checkin::allows_auto_checkin`）。
    pub fn supports_checkin(self) -> bool {
        matches!(self, Self::Cn | Self::Ai)
    }

    /// 是否支持切换时复制会话（能力探测，见 `session::session_copy_supported_at`）。
    ///
    /// 不能按档位写死：国际版数据根与国内版**不同构**（实测无 `projects/`），
    /// 必须探测数据根的实际能力（design D6）。
    pub fn supports_session_copy(self) -> bool {
        crate::modules::session::session_copy_supported_at(&self.data_root())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 进程名必须覆盖同一产品的不同打包名：5.12.3 桌面端主进程是 `WorkBuddy-app.exe`。
    /// 这条用例锁的是「只认 WorkBuddy.exe → 运行中保护静默失效」那次真实事故。
    #[test]
    fn windows_image_names_cover_packaged_variants() {
        let cn = WbVariant::Cn.windows_image_names();
        assert!(cn.contains(&"WorkBuddy"), "{cn:?}");
        assert!(
            cn.contains(&"WorkBuddy-app"),
            "缺少 5.12.3 的打包名，会让运行中探测返回「未运行」：{cn:?}"
        );
        let ai = WbVariant::Ai.windows_image_names();
        assert!(ai.contains(&"WorkBuddyAI"), "{ai:?}");
        assert!(ai.contains(&"WorkBuddyAI-app"), "{ai:?}");
    }

    #[test]
    fn parse_is_backward_compatible() {
        assert_eq!(WbVariant::parse(None), WbVariant::Cn);
        assert_eq!(WbVariant::parse(Some("")), WbVariant::Cn);
        assert_eq!(WbVariant::parse(Some("   ")), WbVariant::Cn);
        assert_eq!(WbVariant::parse(Some("cn")), WbVariant::Cn);
        assert_eq!(WbVariant::parse(Some(" CN ")), WbVariant::Cn);
        assert_eq!(WbVariant::parse(Some("unknown")), WbVariant::Cn);
        assert_eq!(WbVariant::parse(Some("ai")), WbVariant::Ai);
        assert_eq!(WbVariant::parse(Some("AI")), WbVariant::Ai);
        assert_eq!(WbVariant::parse(Some("intl")), WbVariant::Ai);
        assert_eq!(WbVariant::parse(Some("global")), WbVariant::Ai);
    }

    #[test]
    fn from_account_prefers_explicit_field_then_domain() {
        assert_eq!(WbVariant::from_account(&json!({})), WbVariant::Cn);
        assert_eq!(
            WbVariant::from_account(&json!({"domain": "www.codebuddy.cn"})),
            WbVariant::Cn
        );
        assert_eq!(
            WbVariant::from_account(&json!({"variant": "ai"})),
            WbVariant::Ai
        );
        assert_eq!(
            WbVariant::from_account(&json!({"variant": "cn", "domain": "www.workbuddy.ai"})),
            WbVariant::Cn,
            "显式字段优先于域名兜底"
        );
        assert_eq!(
            WbVariant::from_account(&json!({"variant": "  ", "domain": "www.workbuddy.ai"})),
            WbVariant::Ai,
            "字段为空时回落域名判定"
        );
        assert_eq!(
            WbVariant::from_account(&json!({"domain": "www.workbuddy.ai"})),
            WbVariant::Ai
        );
        assert_eq!(
            WbVariant::from_account(&json!({"domain": "www.workbuddy.ai.evil.com"})),
            WbVariant::Cn,
            "只认后缀，不允许相似域名误判"
        );
    }

    #[test]
    fn serde_round_trip_uses_lowercase_names() {
        assert_eq!(serde_json::to_string(&WbVariant::Cn).unwrap(), "\"cn\"");
        assert_eq!(serde_json::to_string(&WbVariant::Ai).unwrap(), "\"ai\"");
        assert_eq!(
            serde_json::from_str::<WbVariant>("\"ai\"").unwrap(),
            WbVariant::Ai
        );
        assert_eq!(WbVariant::ALL.map(|v| v.as_str()), ["cn", "ai"]);
    }

    #[test]
    fn auth_file_path_covers_three_platforms() {
        let home = Path::new("/home/tester");
        // 比较 Path 而非 to_string_lossy：Windows 的 Path::join 产出 `\` 分隔符，
        // 写死正斜杠的字符串断言会在 Windows 上失败——分隔符不是被测行为的一部分。
        let cn = WbVariant::Cn.auth_file_path_at(home, HostOs::Macos);
        assert_eq!(
            cn,
            home.join("Library/Application Support/CodeBuddyExtension/Data/Public/auth")
                .join("workbuddy-desktop.info")
        );
        let cn_win = WbVariant::Cn.auth_file_path_at(home, HostOs::Windows);
        assert_eq!(
            cn_win,
            home.join("AppData/Local/CodeBuddyExtension/Data/Public/auth")
                .join("workbuddy-desktop.info")
        );
        let cn_linux = WbVariant::Cn.auth_file_path_at(home, HostOs::Linux);
        assert_eq!(
            cn_linux,
            home.join(".local/share/CodeBuddyExtension/Data/Public/auth")
                .join("workbuddy-desktop.info")
        );

        for os in [HostOs::Macos, HostOs::Windows, HostOs::Linux] {
            let ai = WbVariant::Ai.auth_file_path_at(home, os);
            assert!(
                ai.to_string_lossy().ends_with("workbuddy-desktop-ai.info"),
                "国际版文件名: {ai:?}"
            );
            assert_eq!(
                ai.parent(),
                WbVariant::Cn.auth_file_path_at(home, os).parent(),
                "两档位同目录不同文件"
            );
        }
    }

    /// 回归：国内版路径与本模块改造前逐字一致。
    #[test]
    fn current_platform_auth_path_keeps_cn_default() {
        #[cfg(target_os = "macos")]
        let legacy = home_dir()
            .join("Library/Application Support/CodeBuddyExtension/Data/Public/auth/workbuddy-desktop.info");
        #[cfg(target_os = "windows")]
        let legacy = home_dir()
            .join("AppData/Local/CodeBuddyExtension/Data/Public/auth/workbuddy-desktop.info");
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let legacy = home_dir()
            .join(".local/share/CodeBuddyExtension/Data/Public/auth/workbuddy-desktop.info");

        // 5.13+ 起路径有两个候选（新 `<数据根>/auth`、旧 CodeBuddyExtension）；
        // 解析结果只能落在两者之一，且两档位必须仍可区分。
        let cn = WbVariant::Cn.auth_file_path();
        assert!(
            cn == WbVariant::Cn.auth_file_path_modern() || cn == legacy,
            "解析路径必须是新布局或旧布局之一: {cn:?}"
        );
        assert_ne!(cn, WbVariant::Ai.auth_file_path());
    }

    #[test]
    fn backup_file_names_are_distinguishable() {
        let cn = WbVariant::Cn.backup_file_name("2026-09-15T00-00-00Z");
        let ai = WbVariant::Ai.backup_file_name("2026-09-15T00-00-00Z");
        assert_eq!(cn, "workbuddy-desktop.2026-09-15T00-00-00Z.info");
        assert_eq!(ai, "workbuddy-desktop-ai.2026-09-15T00-00-00Z.info");
        assert_ne!(cn, ai);
    }

    #[test]
    fn data_root_and_cache_keys_are_distinguishable() {
        assert!(WbVariant::Cn.data_root().ends_with(CN_DATA_ROOT));
        assert!(WbVariant::Ai.data_root().ends_with(AI_DATA_ROOT));
        assert_ne!(WbVariant::Cn.data_root(), WbVariant::Ai.data_root());
        assert_eq!(WbVariant::Cn.exe_cache_key(), "cn");
        assert_eq!(WbVariant::Ai.exe_cache_key(), "ai");
    }

    #[test]
    fn network_and_identity_differ_by_variant() {
        assert_eq!(WbVariant::Cn.api_endpoint(), "https://www.codebuddy.cn");
        assert_eq!(WbVariant::Ai.api_endpoint(), "https://www.workbuddy.ai");
        assert_eq!(WbVariant::Cn.api_prefix(), "/v2/plugin");
        assert_eq!(WbVariant::Ai.api_prefix(), "/v2/plugin");
        assert_eq!(WbVariant::Cn.oauth_platform(), "workbuddy");
        assert_eq!(WbVariant::Ai.oauth_platform(), "workbuddy-ai");

        assert_eq!(
            WbVariant::Cn.windows_image_names(),
            ["WorkBuddy", "WorkBuddy-app"].as_slice()
        );
        assert_eq!(
            WbVariant::Ai.windows_image_names(),
            ["WorkBuddyAI", "WorkBuddyAI-app"].as_slice()
        );
        assert_eq!(
            WbVariant::Cn.macos_app_names(),
            ["WorkBuddy.app"].as_slice()
        );
        assert_eq!(
            WbVariant::Ai.macos_app_names(),
            ["WorkBuddy AI.app"].as_slice()
        );
        assert_eq!(WbVariant::Cn.macos_bundle_id(), "com.tencent.workbuddy.mac");
        assert_eq!(
            WbVariant::Ai.macos_bundle_id(),
            "com.workbuddy.workbuddy-ai"
        );
        // 断言父目录与文件名，而不是整串字符串：Windows 上 join 产出 `\`。
        let cn_app = WbVariant::Cn.macos_default_app_path();
        assert_eq!(cn_app.parent(), Some(Path::new("/Applications")));
        assert_eq!(cn_app.file_name().unwrap(), "WorkBuddy.app");
        let ai_app = WbVariant::Ai.macos_default_app_path();
        assert_eq!(ai_app.parent(), Some(Path::new("/Applications")));
        assert_eq!(ai_app.file_name().unwrap(), "WorkBuddy AI.app");
    }

    #[test]
    fn capability_declarations() {
        assert!(WbVariant::Cn.supports_travel());
        assert!(!WbVariant::Ai.supports_travel());
        // 国际版自 5.12.5 起有签到活动；旅行（成长中心）仍仅国内版。
        assert!(WbVariant::Cn.supports_checkin());
        assert!(WbVariant::Ai.supports_checkin());
    }

    #[test]
    fn checkin_paths_are_v2_first_and_base_url_uses_whitelist() {
        assert_eq!(
            WbVariant::Cn.checkin_paths("/daily-checkin"),
            vec!["/v2/billing/meter/daily-checkin"]
        );
        assert_eq!(
            WbVariant::Ai.checkin_paths("/daily-checkin"),
            vec![
                "/v2/billing/meter/daily-checkin",
                "/billing/meter/daily-checkin"
            ]
        );
        assert_eq!(
            WbVariant::Ai.checkin_paths("/checkin-activity-status"),
            vec![
                "/v2/billing/meter/checkin-activity-status",
                "/billing/meter/checkin-activity-status"
            ]
        );
        // 积分接口 billing_paths 不受签到路径影响：国际版仍先走无前缀。
        assert_eq!(
            WbVariant::Ai.billing_paths("/v2/billing/meter/daily-checkin"),
            vec![
                "/billing/meter/daily-checkin",
                "/v2/billing/meter/daily-checkin"
            ]
        );

        for (domain, expected) in [
            ("www.workbuddy.ai", "https://www.workbuddy.ai"),
            ("workbuddy.ai", "https://www.workbuddy.ai"),
            ("www.codebuddy.ai", "https://www.codebuddy.ai"),
            ("codebuddy.ai", "https://www.codebuddy.ai"),
            (" API.CODEBUDDY.AI ", "https://www.codebuddy.ai"),
            ("https://www.codebuddy.ai/", "https://www.codebuddy.ai"),
            ("", "https://www.workbuddy.ai"),
            ("codebuddy.ai.evil.com", "https://www.workbuddy.ai"),
            ("evilcodebuddy.ai", "https://www.workbuddy.ai"),
            ("evil.com/?x=codebuddy.ai", "https://www.workbuddy.ai"),
        ] {
            assert_eq!(
                WbVariant::Ai.checkin_api_base(&json!({"domain": domain})),
                expected,
                "domain={domain}"
            );
        }
        assert_eq!(
            WbVariant::Cn.checkin_api_base(&json!({"domain": "www.codebuddy.ai"})),
            WbVariant::Cn.api_endpoint()
        );
    }

    #[test]
    fn billing_paths_keep_cn_single_and_order_ai_fallback() {
        // 国内版：与改造前逐字一致，只有一个候选。
        assert_eq!(
            WbVariant::Cn.billing_paths("/v2/billing/meter/daily-checkin"),
            vec!["/v2/billing/meter/daily-checkin"]
        );
        assert_eq!(
            WbVariant::Cn.billing_paths("/billing/meter/get-user-resource-summary"),
            vec!["/billing/meter/get-user-resource-summary"]
        );

        // 国际版：先 /billing/meter/...，404 才回落 /v2/billing/meter/...
        assert_eq!(
            WbVariant::Ai.billing_paths("/v2/billing/meter/daily-checkin"),
            vec![
                "/billing/meter/daily-checkin",
                "/v2/billing/meter/daily-checkin"
            ]
        );
        assert_eq!(
            WbVariant::Ai.billing_paths("/billing/meter/get-user-resource-summary"),
            vec![
                "/billing/meter/get-user-resource-summary",
                "/v2/billing/meter/get-user-resource-summary"
            ]
        );
    }

    #[test]
    fn matches_domain_rejects_cross_variant_responses() {
        assert!(WbVariant::Ai.matches_domain("www.workbuddy.ai"));
        assert!(WbVariant::Ai.matches_domain(" WWW.WORKBUDDY.AI "));
        assert!(!WbVariant::Ai.matches_domain("www.codebuddy.cn"));
        assert!(!WbVariant::Ai.matches_domain("www.workbuddy.ai.evil.com"));

        assert!(WbVariant::Cn.matches_domain("www.codebuddy.cn"));
        assert!(WbVariant::Cn.matches_domain("www.workbuddy.cn"));
        assert!(!WbVariant::Cn.matches_domain("www.workbuddy.ai"));

        // 空域名无法判定：不阻断（由调用方决定兼容策略）。
        assert!(WbVariant::Cn.matches_domain(""));
        assert!(WbVariant::Ai.matches_domain("   "));
    }

    #[test]
    fn codebuddy_domain_normalizes_workbuddy_product_domains() {
        // WorkBuddy 产品域 → 对应 CodeBuddy 产品域（带不带 www 都映射）。
        assert_eq!(
            codebuddy_domain_for("www.workbuddy.cn", WbVariant::Cn),
            "www.codebuddy.cn"
        );
        assert_eq!(
            codebuddy_domain_for("workbuddy.cn", WbVariant::Cn),
            "www.codebuddy.cn"
        );
        assert_eq!(
            codebuddy_domain_for("WWW.WORKBUDDY.AI", WbVariant::Ai),
            "www.codebuddy.ai"
        );

        // 已是 CodeBuddy 域 / 企业自建域 / iOA 域 → 原样透传（不改客户私有部署）。
        assert_eq!(
            codebuddy_domain_for("www.codebuddy.cn", WbVariant::Cn),
            "www.codebuddy.cn"
        );
        assert_eq!(
            codebuddy_domain_for("corp.example.com", WbVariant::Cn),
            "corp.example.com"
        );
        assert_eq!(
            codebuddy_domain_for("tencent.sso.codebuddy.cn", WbVariant::Cn),
            "tencent.sso.codebuddy.cn"
        );

        // 空域 / 纯空白 → 按档位补产品默认域。
        assert_eq!(codebuddy_domain_for("", WbVariant::Cn), "www.codebuddy.cn");
        assert_eq!(
            codebuddy_domain_for("   ", WbVariant::Ai),
            "www.codebuddy.ai"
        );
    }
}
