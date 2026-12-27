//! HTTP API 层：把 wb-switch-core 暴露为本地 REST 接口，供 webui（浏览器）调用。
//!
//! 路由设计对应 Python 版 server.py 与桌面端 commands.rs。仅绑定 127.0.0.1，
//! token 不出本机。

use std::collections::HashMap;
use std::sync::Mutex;
#[cfg(target_os = "windows")]
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Extension, Query, RawQuery, Request};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_embed::RustEmbed;
use serde_json::{json, Value};

use wb_switch_core::modules::{
    account, account_memory, account_merge, auth_file, checkin, codebuddy_cli, codebuddy_cn_ide,
    codebuddy_ide, codebuddy_ide_session, codebuddy_ide_session_sync, config, credit_usage,
    credits, delete_propagation, env_check, export_import, jetbrains, limits, notifications, oauth,
    process, rate_limit_events, rate_limit_hook, refresh, rotate, session, session_groups,
    session_handoff, session_link, session_recover, storage, storage_ownership, storage_trim,
    switch, token_stats, travel, update, variant::WbVariant, vscode_ext, vscode_session,
    vscode_session_sync,
};

/// WorkBuddy 运行状态缓存：Windows 上检测要跑 tasklist（慢），缓存几秒避免
/// 前端切 tab 频繁触发命令行导致卡顿/闪窗。按档位分别缓存。
#[cfg(target_os = "windows")]
static RUNNING_CACHE: Mutex<Option<(Instant, bool, WbVariant)>> = Mutex::new(None);

fn cached_workbuddy_running(variant: WbVariant) -> bool {
    #[cfg(target_os = "windows")]
    {
        let mut cache = config::lock_unpoison(&RUNNING_CACHE);
        if let Some((t, v, cached_variant)) = cache.as_ref() {
            if *cached_variant == variant && t.elapsed() < Duration::from_secs(3) {
                return *v;
            }
        }
        let v = process::is_workbuddy_running(variant);
        *cache = Some((Instant::now(), v, variant));
        v
    }
    #[cfg(not(target_os = "windows"))]
    {
        process::is_workbuddy_running(variant)
    }
}

#[derive(RustEmbed)]
#[folder = "../../dist/"]
struct Assets;

/// 切换进度缓存：webui 通过 GET /api/switch/progress 轮询。
static SWITCH_PROGRESS: Mutex<Option<String>> = Mutex::new(None);
static SWITCH_RUNNING: Mutex<bool> = Mutex::new(false);

/// 无认证路由：仅供单元测试/嵌入式调用；生产 `serve` 使用 `router_with_token`。
#[allow(dead_code)] // 单测/嵌入式调用入口；生产走 router_with_token
pub fn router() -> Router {
    routes().layer(middleware::from_fn(local_only))
}

/// WebUI 生产路由：API 必须携带一次性启动 token（HttpOnly cookie 或 header）。
pub fn router_with_token(token: String) -> Router {
    let auth_token = token.clone();
    routes()
        .layer(Extension(WebUiToken(token)))
        .layer(middleware::from_fn(move |req, next| {
            require_webui_token(auth_token.clone(), req, next)
        }))
        .layer(middleware::from_fn(local_only))
}

#[derive(Clone)]
struct WebUiToken(String);

fn routes() -> Router {
    Router::new()
        .route("/api/status", get(api_status))
        .route("/api/accounts", get(api_accounts))
        .route("/api/accounts/copy-memory", post(api_copy_account_memory))
        .route("/api/codebuddy-cli/status", get(api_codebuddy_cli_status))
        .route(
            "/api/codebuddy-cli/install-helper",
            post(api_codebuddy_cli_install_helper),
        )
        .route("/api/codebuddy-cli/switch", post(api_codebuddy_cli_switch))
        .route(
            "/api/codebuddy-cn-ide/status",
            get(api_codebuddy_cn_ide_status),
        )
        .route(
            "/api/codebuddy-cn-ide/switch",
            post(api_codebuddy_cn_ide_switch),
        )
        .route(
            "/api/codebuddy-cn-ide/detect",
            post(api_codebuddy_cn_ide_detect),
        )
        .route(
            "/api/codebuddy-cn-ide/sessions",
            get(api_codebuddy_cn_ide_sessions),
        )
        .route(
            "/api/codebuddy-cn-ide/session-links",
            post(api_codebuddy_cn_ide_session_links_preview),
        )
        .route("/api/codebuddy-ide/status", get(api_codebuddy_ide_status))
        .route("/api/codebuddy-ide/switch", post(api_codebuddy_ide_switch))
        .route("/api/codebuddy-ide/detect", post(api_codebuddy_ide_detect))
        .route(
            "/api/codebuddy-ide/sessions",
            get(api_codebuddy_intl_ide_sessions),
        )
        .route(
            "/api/codebuddy-ide/session-links",
            post(api_codebuddy_intl_ide_session_links_preview),
        )
        .route("/api/jetbrains/status", get(api_jetbrains_status))
        .route("/api/jetbrains/switch", post(api_jetbrains_switch))
        .route("/api/jetbrains/detect", post(api_jetbrains_detect))
        .route("/api/vscode-ext/status", get(api_vscode_ext_status))
        .route("/api/vscode-ext/sessions", get(api_vscode_ext_sessions))
        .route("/api/vscode-ext/switch", post(api_vscode_ext_switch))
        .route("/api/vscode-ext/detect", post(api_vscode_ext_detect))
        .route(
            "/api/vscode-ext/restart-precheck",
            post(api_vscode_restart_precheck),
        )
        .route(
            "/api/vscode-ext/session-links",
            post(api_vscode_ext_session_links_preview),
        )
        .route("/api/delete", post(api_delete))
        .route(
            "/api/update-account-display",
            post(api_update_account_display),
        )
        .route("/api/oauth/start", post(api_oauth_start))
        .route("/api/oauth/status", post(api_oauth_status))
        .route("/api/import-local", post(api_import_local))
        .route("/api/export-accounts", post(api_export_accounts))
        .route(
            "/api/export-accounts-to-path",
            post(api_export_accounts_to_path),
        )
        .route("/api/import/preview", post(api_preview_import))
        .route("/api/import", post(api_import))
        .route("/api/switch", post(api_switch))
        .route("/api/switch/progress", get(api_switch_progress))
        .route("/api/sessions", get(api_sessions))
        .route("/api/sessions/account", get(api_account_sessions))
        .route("/api/sessions/copy", post(api_copy_sessions))
        .route("/api/sessions/copy-cross", post(api_copy_sessions_cross))
        .route(
            "/api/sessions/audit-duplicates",
            post(api_audit_session_duplicates),
        )
        .route(
            "/api/sessions/hide-duplicate-group",
            post(api_hide_duplicate_group),
        )
        .route(
            "/api/sessions/hide-exact-subgroup",
            post(api_hide_exact_subgroup),
        )
        .route(
            "/api/accounts/import-preview-file",
            post(api_import_preview_file),
        )
        .route("/api/accounts/import-file", post(api_import_accounts_file))
        .route(
            "/api/session-groups/divergence-preview",
            post(api_divergence_preview),
        )
        .route("/api/sessions/canonical-audit", post(api_canonical_audit))
        .route("/api/sessions/canonical", post(api_resolve_canonical))
        .route("/api/sessions/search", post(api_search_sessions))
        .route(
            "/api/sessions/export-markdown",
            post(api_export_session_markdown),
        )
        .route("/api/accounts/merge-scan", post(api_account_merge_scan))
        .route("/api/accounts/merge-apply", post(api_account_merge_apply))
        .route("/api/env-check", get(api_env_check))
        .route("/api/storage/scan", post(api_storage_scan))
        .route(
            "/api/storage/ownership-audit",
            post(api_storage_ownership_audit),
        )
        .route("/api/auth/snapshot-status", post(api_auth_snapshot_status))
        .route(
            "/api/auth/snapshot-capture",
            post(api_auth_snapshot_capture),
        )
        .route("/api/auth/snapshot-seed", post(api_auth_snapshot_seed))
        .route(
            "/api/sessions/cwd-repair/detect",
            post(api_detect_session_cwd_issues),
        )
        .route(
            "/api/sessions/cwd-repair/find-by-old-cwd",
            post(api_find_sessions_by_old_cwd),
        )
        .route(
            "/api/sessions/cwd-repair/apply",
            post(api_apply_session_cwd_repair_with_restart),
        )
        .route(
            "/api/sessions/residual-scan",
            post(api_scan_session_residuals),
        )
        .route("/api/sessions/transcript", post(api_get_session_transcript))
        .route(
            "/api/sessions/residual-clean",
            post(api_clean_session_residuals),
        )
        .route("/api/storage/orphan-scan", post(api_storage_orphan_scan))
        .route("/api/storage/orphan-trash", post(api_storage_orphan_trash))
        .route("/api/session/recover-plan", post(api_session_recover_plan))
        .route(
            "/api/session/recover-execute",
            post(api_session_recover_execute),
        )
        .route(
            "/api/session/purge-execute",
            post(api_session_purge_execute),
        )
        .route("/api/session/handoff", post(api_session_handoff))
        .route(
            "/api/storage/move-to-trash",
            post(api_storage_move_to_trash),
        )
        .route(
            "/api/storage/restore-trash",
            post(api_storage_restore_trash),
        )
        .route("/api/storage/purge-trash", post(api_storage_purge_trash))
        .route("/api/storage/trim-plan", post(api_storage_trim_plan))
        .route("/api/storage/trim-batch", post(api_storage_trim_batch))
        .route("/api/storage/restore-trim", post(api_storage_restore_trim))
        .route(
            "/api/sessions/duplicate-hides",
            post(api_list_duplicate_hides),
        )
        .route(
            "/api/sessions/restore-duplicate-hide",
            post(api_restore_duplicate_hide),
        )
        .route(
            "/api/session-links/preview",
            post(api_session_links_preview),
        )
        .route(
            "/api/session-links/preview-cross",
            post(api_session_links_preview_cross),
        )
        .route("/api/session-sync/cross", post(api_session_sync_cross))
        .route("/api/session-groups/list", post(api_list_session_groups))
        .route("/api/session-groups/detail", post(api_get_session_group))
        .route(
            "/api/session-groups/preview",
            post(api_preview_session_group_pair),
        )
        .route(
            "/api/session-groups/sync",
            post(api_sync_session_group_pair),
        )
        .route(
            "/api/session-groups/unify",
            post(api_sync_session_group_unify),
        )
        .route(
            "/api/session-groups/sync-safe",
            post(api_sync_session_group_safe_batch),
        )
        .route(
            "/api/session-groups/add",
            post(api_add_session_group_member),
        )
        .route(
            "/api/session-groups/unlink",
            post(api_unlink_session_group_member),
        )
        .route("/api/session-groups/delete", post(api_delete_session_group))
        .route(
            "/api/session-groups/move-owner",
            post(api_move_session_owner),
        )
        .route(
            "/api/session-groups/copy-linked",
            post(api_copy_linked_sessions),
        )
        .route("/api/checkin/status", get(api_checkin_status))
        .route("/api/credits", post(api_credits))
        .route("/api/credits/stats", get(api_credit_statistics))
        .route("/api/token-stats", get(api_token_statistics))
        .route("/api/token-stats/requests", get(api_token_requests))
        .route("/api/rate-limits", get(api_rate_limits))
        .route(
            "/api/rate-limits/hook-status",
            get(api_rate_limit_hook_status),
        )
        .route(
            "/api/rate-limits/install-hook",
            post(api_install_rate_limit_hook),
        )
        .route(
            "/api/rate-limits/uninstall-hook",
            post(api_uninstall_rate_limit_hook),
        )
        .route(
            "/api/rate-limits/config",
            get(api_rate_limit_config).post(api_save_rate_limit_config),
        )
        .route(
            "/api/session/sync-delete/config",
            get(api_sync_delete_config).post(api_save_sync_delete_config),
        )
        .route(
            "/api/session-groups/delete-propagation/preview",
            post(api_preview_delete_propagation),
        )
        .route(
            "/api/session-groups/delete-propagation/execute",
            post(api_execute_delete_propagation),
        )
        .route("/api/checkin", post(api_checkin))
        .route("/api/checkin/all", post(api_checkin_all))
        .route(
            "/api/checkin/config",
            get(api_checkin_config).post(api_save_checkin_config),
        )
        .route("/api/checkin/logs", get(api_checkin_logs))
        .route("/api/notifications", get(api_notifications))
        .route("/api/notifications/record", post(api_record_notification))
        .route("/api/notifications/clear", post(api_clear_notifications))
        .route("/api/travel/status", get(api_travel_status))
        .route(
            "/api/travel/config",
            get(api_travel_config).post(api_save_travel_config),
        )
        .route(
            "/api/rotate/config",
            get(api_rotate_config).post(api_save_rotate_config),
        )
        .route("/api/rotate/status", get(api_rotate_status))
        .route("/api/rotate/run", post(api_rotate_run))
        .route("/api/rotate/logs", get(api_rotate_logs))
        .route("/api/refresh-token", post(api_refresh_token))
        .route("/api/update/check", get(api_update_check))
        .route(
            "/api/update/config",
            get(api_update_config).post(api_save_update_config),
        )
        .fallback(static_handler_with_auth)
}

/// 只保护 `/api/*`；静态资源由页面 token cookie 放行，避免每个 chunk 都带 query。
async fn require_webui_token(token: String, req: Request, next: Next) -> Response {
    if req.uri().path().starts_with("/api/") && !request_has_token(&req, &token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(
                json!({ "ok": false, "error": "WebUI 认证失败，请使用启动日志中的带 token 链接" }),
            ),
        )
            .into_response();
    }
    next.run(req).await
}

fn request_has_token(req: &Request, token: &str) -> bool {
    if header_text(req.headers(), header::COOKIE).is_some_and(|value| {
        value
            .split(';')
            .any(|part| part.trim() == format!("wb_webui_token={token}"))
    }) {
        return true;
    }
    req.headers()
        .get("x-wb-webui-token")
        .and_then(|value| value.to_str().ok())
        == Some(token)
}

/// 仅允许本机回环访问的中间件。
///
/// 绑定 127.0.0.1 并不能防 DNS rebinding：恶意页面可把自己的域名解析到回环地址，
/// 浏览器会视为同源并带上攻击者 Origin。这里同时校验 `Host` 与 `Origin`：
/// - 缺少 Host（非浏览器客户端）放行，避免破坏 CLI/测试；
/// - 出现非回环 Host/Origin 一律 403。
async fn local_only(req: Request, next: Next) -> Response {
    if !request_is_loopback(&req) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "ok": false, "error": "仅允许本机回环访问" })),
        )
            .into_response();
    }
    next.run(req).await
}

fn request_is_loopback(req: &Request) -> bool {
    // 用布尔表达式而不是「if … return false」两段式：clippy 对后者会报
    // “this `if` guard returns a bool literal”（CI 以 -D warnings 运行会直接红）。
    let host_ok = header_text(req.headers(), header::HOST).is_none_or(is_loopback_authority);
    let origin_ok = header_text(req.headers(), header::ORIGIN).is_none_or(is_loopback_origin);
    host_ok && origin_ok
}

fn header_text(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// `host[:port]` 或 `[ipv6][:port]` 是否为回环地址。
fn is_loopback_authority(authority: &str) -> bool {
    let authority = authority.trim();
    if authority.is_empty() {
        return false;
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once(']') else {
            return false;
        };
        // 右括号后只能是空或 `:纯数字端口`，防止 `[::1]evil.com` 这类伪造通过。
        if !after.is_empty()
            && !after
                .strip_prefix(':')
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        inside
    } else {
        authority
            .rsplit_once(':')
            .map_or(authority, |(host, port)| {
                // 只有「冒号后全是数字」才当端口，避免把裸 IPv6 误切。
                if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
                    host
                } else {
                    authority
                }
            })
    };
    matches!(
        host.trim_end_matches('.').to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

/// `scheme://host[:port]` 是否为本机回环来源；`Origin: null` 一律拒绝。
fn is_loopback_origin(origin: &str) -> bool {
    let origin = origin.trim();
    if origin.is_empty() || origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or_default();
    is_loopback_authority(authority)
}

fn json_ok(v: Value) -> Response {
    Json(v).into_response()
}

fn json_ok_result(value: serde_json::Result<Value>) -> Response {
    match value {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error.to_string(), StatusCode::BAD_REQUEST),
    }
}

fn json_err(e: String, code: StatusCode) -> Response {
    (code, Json(json!({ "ok": false, "error": e }))).into_response()
}

/// 从 query string 解析档位（缺省国内版）。与 Tauri 命令的可选 `variant` 参数同义。
fn query_variant(query: Option<&str>) -> WbVariant {
    let raw = query.unwrap_or("").split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == "variant").then_some(value)
    });
    WbVariant::parse(raw)
}

/// 从请求体解析档位（缺省国内版）。与 Tauri 命令的可选 `variant` 参数同义。
fn body_variant(body: &Value) -> WbVariant {
    WbVariant::parse(body.get("variant").and_then(Value::as_str))
}

/// 从 query string 取指定键的原值（键值均为账号 id 这类 ASCII 串；
/// 与 `query_variant` 同一解析口径，不做百分号解码）。
fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    query.unwrap_or("").split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        (name == key).then_some(value.to_string())
    })
}

// ---------------------------------------------------------------------------
// 状态 / 账号
// ---------------------------------------------------------------------------

async fn api_status(RawQuery(query): RawQuery) -> Response {
    let variant = query_variant(query.as_deref());
    let auth = auth_file::read_auth_file(variant);
    let current = auth.as_ref().map(|a| {
        let acct = a.get("account").cloned().unwrap_or_else(|| json!({}));
        json!({
            "uid": account::display_value(&acct, "uid"),
            "nickname": account::display_value(&acct, "nickname"),
            "email": account::display_value(&acct, "email"),
        })
    });
    json_ok(json!({
        "running": cached_workbuddy_running(variant),
        "authFile": auth_file::auth_file_path(variant).to_string_lossy(),
        "current": current,
        "appPath": auth_file::workbuddy_app_path(variant).to_string_lossy(),
        "version": update::APP_VERSION,
        "variant": variant.as_str(),
    }))
}

/// GET /api/accounts —— 返回全部档位的账号，`current` 取请求档位的登录态。
async fn api_accounts(RawQuery(query): RawQuery) -> Response {
    let variant = query_variant(query.as_deref());
    json_ok(json!({
        "accounts": account::load_accounts()
            .iter()
            .map(account::account_meta)
            .collect::<Vec<_>>(),
        "current": auth_file::read_auth_file(variant)
            .and_then(|a| a.get("account").and_then(|x| x.get("uid")).and_then(|x| x.as_str()).map(String::from)),
        "variant": variant.as_str(),
    }))
}

async fn api_copy_account_memory(Json(body): Json<Value>) -> Response {
    let source = body
        .get("sourceAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let target = body
        .get("targetAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match account_memory::copy_memory(source, target) {
        Ok(result) => json_ok(result),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_codebuddy_cli_status() -> Response {
    json_ok(codebuddy_cli::status())
}

async fn api_codebuddy_cli_install_helper() -> Response {
    match codebuddy_cli::install_helper() {
        Ok(result) => json_ok(result),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_codebuddy_cli_switch(Json(body): Json<Value>) -> Response {
    let id = body.get("accountId").and_then(|v| v.as_str()).unwrap_or("");
    // 入参 `closeRunningCli` 已废弃：后端一律先关闭正在运行的 CLI 再写状态，忽略该值。
    // 无头模式不投递系统通知，切号结果（含关闭数量）照常返回给调用方。
    match codebuddy_cli::switch_active_account(id) {
        Ok(result) => json_ok(result),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_codebuddy_cn_ide_status() -> Response {
    json_ok(codebuddy_cn_ide::status())
}

async fn api_codebuddy_cn_ide_switch(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .or_else(|| body.get("account_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let restart = body
        .get("restart")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    // 可选：切换前把勾选会话复制到目标账号（与 /api/vscode-ext/switch 同形）。
    // 任一条目非法即整包拒绝（与 Tauri 侧 `Option<Vec<CopyItem>>` 的 serde 整包报错同形），
    // 避免「部分成功 + 静默丢弃」让用户误以为全部复制成功。
    let copy_items: Vec<vscode_session::CopyItem> = match body
        .get("copySessions")
        .and_then(|v| v.as_array())
        .map(|array| {
            array
                .iter()
                .map(|item| serde_json::from_value::<vscode_session::CopyItem>(item.clone()))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()
    {
        Ok(items) => items.unwrap_or_default(),
        Err(error) => {
            return json_err(
                format!("copySessions 条目非法：{error}"),
                StatusCode::BAD_REQUEST,
            )
        }
    };
    // 同步选择与桌面端同形（[{groupId, previewToken, mode}]），形状由 core 校验。
    let sync_selections = match session::parse_sync_selections(body.get("syncSelections")) {
        Ok(selections) => selections,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    let result = if copy_items.is_empty() && sync_selections.is_empty() {
        codebuddy_cn_ide::switch_account(account_id, restart)
    } else {
        codebuddy_ide_session::switch_codebuddy_cn_ide_with_copy(
            account_id,
            restart,
            &copy_items,
            &sync_selections,
        )
    };
    match result {
        Ok(v) => json_ok(v),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

/// GET /api/codebuddy-cn-ide/sessions —— 当前 IDE 账号可复制的会话（未登录返回空列表）。
async fn api_codebuddy_cn_ide_sessions() -> Response {
    let result =
        tokio::task::spawn_blocking(codebuddy_ide_session::list_current_codebuddy_ide_sessions)
            .await;
    match result {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// POST /api/codebuddy-cn-ide/session-links —— 预览当前 IDE 账号 → 目标账号的关联会话同步项。
///
/// 与桌面端 `codebuddy_ide_session_links_preview` 同形：直接返回 core 的只读预览。
async fn api_codebuddy_cn_ide_session_links_preview(Json(body): Json<Value>) -> Response {
    let target_account_id = body
        .get("targetAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if target_account_id.trim().is_empty() {
        return json_err("缺少 targetAccountId".to_string(), StatusCode::BAD_REQUEST);
    }
    let result = tokio::task::spawn_blocking(move || {
        let target = account::find_account(&target_account_id).ok_or("目标账号不存在")?;
        codebuddy_ide_session_sync::links_preview(&target)
    })
    .await;
    match result {
        Ok(Ok(value)) => json_ok(value),
        Ok(Err(error)) => json_err(error, StatusCode::BAD_REQUEST),
        Err(error) => json_err(error.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn api_codebuddy_cn_ide_detect() -> Response {
    match codebuddy_cn_ide::detect_current_account() {
        Ok(v) => json_ok(v),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

async fn api_vscode_ext_status() -> Response {
    json_ok(vscode_ext::status())
}

/// GET /api/vscode-ext/sessions —— 当前 VS Code 扩展账号可复制的会话（未登录返回空列表）。
async fn api_vscode_ext_sessions() -> Response {
    let result = tokio::task::spawn_blocking(|| match vscode_ext::active_ext_uid() {
        Some(uid) => vscode_session::list_vscode_sessions(&uid),
        None => json!({ "sourceUid": null, "sessions": [], "skipped": 0 }),
    })
    .await;
    match result {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn api_vscode_ext_switch(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .or_else(|| body.get("account_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // 默认重启（= 自动关闭并重开）：VS Code 运行时由后端先优雅退出再写入。
    // 显式传 restart=false 时退回「请先完全退出 VS Code」的手动模式。
    let restart = body
        .get("restart")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    // 可选：切换前把勾选会话复制到目标账号（与 /api/vscode-ext/* 命名风格一致）。
    // 任一条目非法即整包拒绝（与 Tauri 侧 `Option<Vec<CopyItem>>` 的 serde 整包报错同形），
    // 避免「部分成功 + 静默丢弃」让用户误以为全部复制成功。
    let copy_items: Vec<vscode_session::CopyItem> = match body
        .get("copySessions")
        .and_then(|v| v.as_array())
        .map(|array| {
            array
                .iter()
                .map(|item| serde_json::from_value::<vscode_session::CopyItem>(item.clone()))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()
    {
        Ok(items) => items.unwrap_or_default(),
        Err(error) => {
            return json_err(
                format!("copySessions 条目非法：{error}"),
                StatusCode::BAD_REQUEST,
            )
        }
    };

    // 同步选择与桌面端同形（[{groupId, previewToken, mode}]），形状由 core 校验。
    let sync_selections = match session::parse_sync_selections(body.get("syncSelections")) {
        Ok(selections) => selections,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };

    let result = if copy_items.is_empty() && sync_selections.is_empty() {
        vscode_ext::switch_account(account_id, restart)
    } else {
        vscode_session::switch_vscode_ext_with_copy(
            account_id,
            restart,
            &copy_items,
            &sync_selections,
        )
    };
    match result {
        Ok(v) => json_ok(v),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/vscode-ext/session-links —— 预览当前插件账号 → 目标账号的关联会话同步项。
///
/// 与桌面端 `vscode_session_links_preview` 同形：直接返回 core 的只读预览
/// （`supported` / `storeStatus` / `groups`），每组的 `defaultChecked` 与 `availableModes`
/// 是前端的勾选权限来源。
async fn api_vscode_ext_session_links_preview(Json(body): Json<Value>) -> Response {
    let target_account_id = body
        .get("targetAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if target_account_id.trim().is_empty() {
        return json_err("缺少 targetAccountId".to_string(), StatusCode::BAD_REQUEST);
    }
    let result = tokio::task::spawn_blocking(move || {
        let target = account::find_account(&target_account_id).ok_or("目标账号不存在")?;
        vscode_session_sync::links_preview(&target)
    })
    .await;
    match result {
        Ok(Ok(value)) => json_ok(value),
        Ok(Err(error)) => json_err(error, StatusCode::BAD_REQUEST),
        Err(error) => json_err(error.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn api_codebuddy_ide_status() -> Response {
    json_ok(codebuddy_ide::status())
}

/// POST /api/codebuddy-ide/switch —— 注入凭证到 CodeBuddy IDE（国际版），可选复制 / 同步会话。
///
/// `copySessions` / `syncSelections` 与国内版（`/api/codebuddy-cn-ide/switch`）同形：
/// 任一条目非法即整包拒绝，两者都为空时行为与纯切换逐字一致。
async fn api_codebuddy_ide_switch(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .or_else(|| body.get("account_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let restart = body
        .get("restart")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let copy_items: Vec<vscode_session::CopyItem> = match body
        .get("copySessions")
        .and_then(|v| v.as_array())
        .map(|array| {
            array
                .iter()
                .map(|item| serde_json::from_value::<vscode_session::CopyItem>(item.clone()))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()
    {
        Ok(items) => items.unwrap_or_default(),
        Err(error) => {
            return json_err(
                format!("copySessions 条目非法：{error}"),
                StatusCode::BAD_REQUEST,
            )
        }
    };
    // 同步选择与桌面端同形（[{groupId, previewToken, mode}]），形状由 core 校验。
    let sync_selections = match session::parse_sync_selections(body.get("syncSelections")) {
        Ok(selections) => selections,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    let result = if copy_items.is_empty() && sync_selections.is_empty() {
        codebuddy_ide::switch_account(account_id, restart)
    } else {
        codebuddy_ide_session::switch_codebuddy_intl_ide_with_copy(
            account_id,
            restart,
            &copy_items,
            &sync_selections,
        )
    };
    match result {
        Ok(v) => json_ok(v),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

/// GET /api/codebuddy-ide/sessions —— 当前国际版 IDE 账号可复制的会话（未登录返回空列表）。
async fn api_codebuddy_intl_ide_sessions() -> Response {
    let result =
        tokio::task::spawn_blocking(codebuddy_ide_session::list_current_intl_ide_sessions).await;
    match result {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// POST /api/codebuddy-ide/session-links —— 预览当前国际版 IDE 账号 → 目标账号的关联会话同步项。
///
/// 与桌面端 `codebuddy_intl_ide_session_links_preview` 同形：直接返回 core 的只读预览。
async fn api_codebuddy_intl_ide_session_links_preview(Json(body): Json<Value>) -> Response {
    let target_account_id = body
        .get("targetAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if target_account_id.trim().is_empty() {
        return json_err("缺少 targetAccountId".to_string(), StatusCode::BAD_REQUEST);
    }
    let result = tokio::task::spawn_blocking(move || {
        let target = account::find_account(&target_account_id).ok_or("目标账号不存在")?;
        codebuddy_ide_session_sync::links_preview_intl(&target)
    })
    .await;
    match result {
        Ok(Ok(value)) => json_ok(value),
        Ok(Err(error)) => json_err(error, StatusCode::BAD_REQUEST),
        Err(error) => json_err(error.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn api_vscode_ext_detect() -> Response {
    match vscode_ext::detect_current_account() {
        Ok(v) => json_ok(v),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

async fn api_codebuddy_ide_detect() -> Response {
    match codebuddy_ide::detect_current_account() {
        Ok(v) => json_ok(v),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

async fn api_jetbrains_status() -> Response {
    json_ok(jetbrains::status())
}

async fn api_jetbrains_switch(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .or_else(|| body.get("account_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let restart = body
        .get("restart")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    // 可选：目标配置目录名列表（如 ["PyCharm2026.2"]）。缺省 / 空数组 = 全部装了插件的 IDE。
    let config_dirs: Option<Vec<String>> = body
        .get("configDirs")
        .and_then(|v| v.as_array())
        .map(|array| {
            array
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .filter(|list| !list.is_empty());
    match jetbrains::switch_account(account_id, restart, config_dirs.as_deref()) {
        Ok(v) => json_ok(v),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

async fn api_jetbrains_detect() -> Response {
    match jetbrains::detect_current_account() {
        Ok(v) => json_ok(v),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

async fn api_delete(Json(body): Json<Value>) -> Response {
    let id = body.get("accountId").and_then(|v| v.as_str()).unwrap_or("");
    match account::delete_account(id) {
        Ok(()) => json_ok(json!({ "ok": true })),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/update-account-display —— 更新账号本地展示字段（备注 / 显示选择）。
///
/// body：`{ accountId, patch }`，patch 可含 `note`（字符串或 null）与 `displayField`。
async fn api_update_account_display(Json(body): Json<Value>) -> Response {
    let id = body.get("accountId").and_then(|v| v.as_str()).unwrap_or("");
    let patch = body.get("patch").cloned().unwrap_or_else(|| json!({}));
    match account::update_account_display(id, &patch) {
        Ok(meta) => json_ok(json!({ "ok": true, "account": meta })),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/import-local —— 导入本机当前账号（body 可选 `variant`，缺省国内版）。
///
/// body 允许缺失，保持改造前的调用方式可用。
async fn api_import_local(body: Option<Json<Value>>) -> Response {
    let variant = body
        .as_ref()
        .map(|Json(value)| body_variant(value))
        .unwrap_or_else(|| WbVariant::parse(None));
    match account::import_local(variant) {
        Ok(acc) => json_ok(json!({ "ok": true, "account": acc })),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

// ---------------------------------------------------------------------------
// 导出 / 导入账号
// ---------------------------------------------------------------------------

/// WebUI 不提供账号导出：响应含完整 token，不能暴露给同机其它进程。
fn webui_export_disabled() -> Response {
    json_err(
        "WebUI 不提供账号导出，请在桌面端使用导出功能".to_string(),
        StatusCode::FORBIDDEN,
    )
}

async fn api_export_accounts(Json(_body): Json<Value>) -> Response {
    webui_export_disabled()
}

async fn api_export_accounts_to_path(Json(_body): Json<Value>) -> Response {
    webui_export_disabled()
}

async fn api_preview_import(Json(body): Json<Value>) -> Response {
    let text = body
        .get("fileText")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    match export_import::preview_accounts(&text) {
        Ok(v) => json_ok(v),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

async fn api_import(Json(body): Json<Value>) -> Response {
    let text = body
        .get("fileText")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let indexes: Vec<usize> = body
        .get("indexes")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_u64().map(|n| n as usize))
                .collect()
        })
        .unwrap_or_default();
    match export_import::import_accounts(&text, &indexes) {
        Ok(result) => json_ok(json!({
            "ok": true,
            "imported": result.imported,
            "skipped": result.skipped,
            "overwritten": result.overwritten,
        })),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

// ---------------------------------------------------------------------------
// OAuth 登录
// ---------------------------------------------------------------------------

/// POST /api/oauth/start —— 发起扫码登录（body 可选 `variant`，缺省国内版）。
async fn api_oauth_start(body: Option<Json<Value>>) -> Response {
    let variant = body
        .as_ref()
        .map(|Json(value)| body_variant(value))
        .unwrap_or_else(|| WbVariant::parse(None));
    match oauth::oauth_start(variant).await {
        Ok(v) => json_ok(v),
        Err(e) => json_err(e, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/oauth/status —— 轮询采集结果（档位取发起时记录，无需传参）。
async fn api_oauth_status(Json(body): Json<Value>) -> Response {
    let login_id = body
        .get("loginId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    json_ok(oauth::oauth_poll(&login_id).await)
}

// ---------------------------------------------------------------------------
// 切换
// ---------------------------------------------------------------------------

async fn api_switch(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if account_id.trim().is_empty() {
        return json_err("缺少 accountId".to_string(), StatusCode::BAD_REQUEST);
    }
    let restart = body
        .get("restart")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    // 归属迁移（零拷贝）优先于复制：界面默认用迁移，复制是显式选项。
    let move_ids: Vec<String> = body
        .get("moveOwnerSessionIds")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let copy_ids: Vec<String> = body
        .get("copySessionIds")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    // 同步选择与桌面端同形（[{groupId, previewToken, mode}]），形状由 core 校验。
    let sync_selections = match session::parse_sync_selections(body.get("syncSelections")) {
        Ok(selections) => selections,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };

    {
        let mut running = config::lock_unpoison(&SWITCH_RUNNING);
        if *running {
            return json_err("已有切换任务进行中".to_string(), StatusCode::CONFLICT);
        }
        *running = true;
        *config::lock_unpoison(&SWITCH_PROGRESS) = Some("开始切换账号…".to_string());
    }

    let progress: switch::ProgressFn = Box::new(|msg| {
        *config::lock_unpoison(&SWITCH_PROGRESS) = Some(msg.to_string());
    });

    let result = tokio::task::spawn_blocking(move || {
        switch::switch_account(
            Some(&progress),
            &account_id,
            restart,
            &move_ids,
            &copy_ids,
            &sync_selections,
        )
    })
    .await;

    *config::lock_unpoison(&SWITCH_RUNNING) = false;

    match result {
        Ok(Ok(v)) => json_ok(v),
        Ok(Err(e)) => json_err(e, StatusCode::BAD_REQUEST),
        Err(e) => json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn api_switch_progress() -> Response {
    let p = config::lock_unpoison(&SWITCH_PROGRESS).clone();
    let running = *config::lock_unpoison(&SWITCH_RUNNING);
    json_ok(json!({ "running": running, "progress": p }))
}

// ---------------------------------------------------------------------------
// 会话
// ---------------------------------------------------------------------------

/// GET /api/sessions —— 当前账号的会话列表（query 可选 `variant`，缺省国内版）。
async fn api_sessions(RawQuery(query): RawQuery) -> Response {
    let variant = query_variant(query.as_deref());
    match session::current_user_uid(variant) {
        Some(uid) => json_ok(json!({
            "sessions": session::list_sessions_for_user(variant, &uid),
            "current": uid,
            "variant": variant.as_str(),
            // 生效的复制限额：界面不要自己写死常量，后端改默认值时提示才不会失真。
            "copyLimitBytes": session::copy_max_bytes(),
            "copyTotalLimitBytes": session::copy_total_max_bytes(),
        })),
        None => json_ok(json!({
            "sessions": [],
            "current": null,
            "variant": variant.as_str(),
            "copyLimitBytes": session::copy_max_bytes(),
            "copyTotalLimitBytes": session::copy_total_max_bytes(),
        })),
    }
}

/// GET /api/sessions/account —— 指定账号名下的会话列表（会话管理页的源账号视角）。
///
/// 与 `GET /api/sessions` 同形，但来源是显式账号（`accountId` query）：账号不存在
/// 返回 400；账号缺 uid 时返回空列表 + `current: null`（与现有容错一致）。
async fn api_account_sessions(RawQuery(query): RawQuery) -> Response {
    let account_id = query_param(query.as_deref(), "accountId").unwrap_or_default();
    let client = query_param(query.as_deref(), "client").unwrap_or_else(|| "workbuddy".to_string());
    let Some(account) = account::find_account(&account_id) else {
        return json_err("账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let client = match session_groups::SessionClient::parse(&client) {
        Ok(client) => client,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    match client {
        session_groups::SessionClient::VscodeExt => {
            let Some(uid) = account::get_str(&account, "uid")
                .map(|uid| uid.trim().to_string())
                .filter(|uid| !uid.is_empty())
            else {
                return json_err("账号缺少 uid".to_string(), StatusCode::BAD_REQUEST);
            };
            json_ok(vscode_session::list_vscode_sessions(&uid))
        }
        session_groups::SessionClient::Workbuddy => {
            json_ok(session::list_sessions_for_account(&account))
        }
        session_groups::SessionClient::CodebuddyIde => json_err(
            "当前客户端暂不支持列出账号会话".to_string(),
            StatusCode::BAD_REQUEST,
        ),
    }
}

async fn api_copy_sessions(Json(body): Json<Value>) -> Response {
    let target_account_id = body
        .get("targetAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let session_ids: Vec<String> = body
        .get("sessionIds")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let Some(target) = account::find_account(&target_account_id) else {
        return json_err("目标账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    // 档位取目标账号自身（源 uid 也从该档位的登录态读）。
    let variant = account::variant_of(&target);
    let allow_bad_lines = body
        .get("allowBadLines")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // 与桌面端同形：直接返回 core 的复制报告（copied / alreadyLinked / errors / needsRecovery）。
    let mut report = match session::copy_sessions_for_switch_with_bad_lines(
        &target,
        &session_ids,
        allow_bad_lines,
    ) {
        Ok(report) => report,
        Err(error) => {
            return json_err(error, StatusCode::BAD_REQUEST);
        }
    };
    report["variant"] = json!(variant.as_str());
    json_ok(report)
}

/// POST /api/sessions/audit-duplicates —— 只读审计同名会话。
async fn api_audit_session_duplicates(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let Some(target) = account::find_account(&account_id) else {
        return json_err("账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let variant = account::variant_of(&target);
    let uid = account::get_str(&target, "uid")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let Some(uid) = uid else {
        return json_err("账号缺少 uid".to_string(), StatusCode::BAD_REQUEST);
    };
    match tokio::task::spawn_blocking(move || {
        session::audit_session_duplicates_for_user(variant, &uid)
    })
    .await
    {
        Ok(report) => json_ok(report),
        Err(error) => json_err(
            format!("审计失败：{error}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

/// POST /api/sessions/duplicate-hides —— 列出未恢复的软隐藏记录。
async fn api_list_duplicate_hides(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let Some(target) = account::find_account(&account_id) else {
        return json_err("账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let variant = account::variant_of(&target);
    let Some(uid) = account::get_str(&target, "uid").map(|v| v.trim().to_string()) else {
        return json_err("账号缺少 uid".to_string(), StatusCode::BAD_REQUEST);
    };
    match tokio::task::spawn_blocking(move || session::list_duplicate_hides_for_user(variant, &uid))
        .await
    {
        Ok(report) => json_ok(report),
        Err(error) => json_err(
            format!("读取隐藏记录失败：{error}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

/// POST /api/sessions/restore-duplicate-hide —— 恢复一次软隐藏。
async fn api_restore_duplicate_hide(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let hide_id = body
        .get("hideId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let Some(target) = account::find_account(&account_id) else {
        return json_err("账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let variant = account::variant_of(&target);
    let Some(uid) = account::get_str(&target, "uid").map(|v| v.trim().to_string()) else {
        return json_err("账号缺少 uid".to_string(), StatusCode::BAD_REQUEST);
    };
    match tokio::task::spawn_blocking(move || {
        session::restore_duplicate_hide_for_user(variant, &uid, &hide_id)
    })
    .await
    {
        Ok(report) => json_ok(report),
        Err(error) => json_err(
            format!("恢复失败：{error}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

/// POST /api/accounts/import-preview-file —— 按路径预览导入文件。
async fn api_import_preview_file(Json(body): Json<Value>) -> Response {
    let path = body
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if path.trim().is_empty() {
        return json_err("缺少文件路径".to_string(), StatusCode::BAD_REQUEST);
    }
    let password = body
        .get("password")
        .and_then(|v| v.as_str())
        .map(|v| v.to_string());
    let outcome = tokio::task::spawn_blocking(move || {
        export_import::preview_accounts_file_auto(&path, password.as_deref())
    })
    .await
    .unwrap_or_else(|error| Err(format!("后台任务失败：{error}")));
    match outcome {
        Ok(value) => json_ok(value),
        Err(reason) => json_err(reason, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/accounts/import-file —— 按路径导入账号。
async fn api_import_accounts_file(Json(body): Json<Value>) -> Response {
    let path = body
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let indexes: Vec<usize> = body
        .get("indexes")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_u64().map(|n| n as usize))
                .collect()
        })
        .unwrap_or_default();
    if path.trim().is_empty() {
        return json_err("缺少文件路径".to_string(), StatusCode::BAD_REQUEST);
    }
    let password = body
        .get("password")
        .and_then(|v| v.as_str())
        .map(|v| v.to_string());
    let outcome = tokio::task::spawn_blocking(move || {
        export_import::import_accounts_file_auto(&path, password.as_deref(), &indexes)
    })
    .await
    .unwrap_or_else(|error| Err(format!("后台任务失败：{error}")));
    match outcome {
        Ok(result) => json_ok(serde_json::to_value(result).unwrap_or(Value::Null)),
        Err(reason) => json_err(reason, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/session-groups/divergence-preview —— 消息级分叉预览（只读）。
async fn api_divergence_preview(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    let group_id = body
        .get("groupId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if group_id.is_empty() {
        return json_err("缺少 groupId".to_string(), StatusCode::BAD_REQUEST);
    }
    let max_messages = body
        .get("maxMessages")
        .and_then(|v| v.as_u64())
        .unwrap_or(10) as usize;
    let value = tokio::task::spawn_blocking(move || {
        let paths = session::SessionPaths::for_variant(variant);
        session::divergence_preview(&paths, variant, &group_id, max_messages)
    })
    .await
    .unwrap_or_else(|error| json!({ "ok": false, "reason": format!("后台任务失败：{error}") }));
    json_ok(value)
}

/// POST /api/sessions/canonical-audit —— 逻辑会话普查（只读）。
async fn api_canonical_audit(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    let limit = body.get("limit").and_then(|v| v.as_u64()).unwrap_or(30) as usize;
    let force = body.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
    let value =
        tokio::task::spawn_blocking(move || session::audit_canonical(variant, limit, force))
            .await
            .unwrap_or_else(
                |error| json!({ "ok": false, "reason": format!("后台任务失败：{error}") }),
            );
    json_ok(value)
}

/// POST /api/sessions/canonical —— 解析会话的逻辑身份。
async fn api_resolve_canonical(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    let uid = body
        .get("uid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let session_id = body
        .get("sessionId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if uid.is_empty() || session_id.is_empty() {
        return json_err("缺少 uid 或 sessionId".to_string(), StatusCode::BAD_REQUEST);
    }
    let paths = session::SessionPaths::for_variant(variant);
    json_ok(session_link::resolve_canonical(
        &paths,
        variant,
        &uid,
        &session_id,
    ))
}

/// POST /api/sessions/search —— 全局会话搜索。
async fn api_search_sessions(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    let query = body
        .get("query")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let limit = body.get("limit").and_then(|v| v.as_u64()).unwrap_or(30) as usize;
    let include_body = body
        .get("includeBody")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let value = tokio::task::spawn_blocking(move || {
        session::search_sessions(variant, &query, limit, include_body)
    })
    .await
    .unwrap_or_else(|error| json!({ "ok": false, "reason": format!("后台任务失败：{error}") }));
    json_ok(value)
}

/// POST /api/sessions/export-markdown —— 导出会话为 Markdown（只读）。
async fn api_export_session_markdown(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let session_id = body
        .get("sessionId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let Some(target) = account::find_account(&account_id) else {
        return json_err("账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let variant = account::variant_of(&target);
    let Some(uid) = account::get_str(&target, "uid").map(|v| v.trim().to_string()) else {
        return json_err("账号缺少 uid".to_string(), StatusCode::BAD_REQUEST);
    };
    let outcome = tokio::task::spawn_blocking(move || {
        session::export_session_markdown(variant, &uid, &session_id, &title)
    })
    .await
    .unwrap_or_else(|error| Err(format!("后台任务失败：{error}")));
    match outcome {
        Ok(value) => json_ok(value),
        Err(reason) => json_err(reason, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/accounts/merge-scan —— 扫描可迁移的账号资料。
async fn api_account_merge_scan(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let target_id = body
        .get("targetAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let Some(source) = account::find_account(&account_id) else {
        return json_err("来源账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let Some(target) = account::find_account(&target_id) else {
        return json_err("目标账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let variant = account::variant_of(&source);
    if account::variant_of(&target) != variant {
        return json_err("暂不支持跨档位迁移".to_string(), StatusCode::BAD_REQUEST);
    }
    let source_uid = account::get_str(&source, "uid").unwrap_or_default();
    let target_uid = account::get_str(&target, "uid").unwrap_or_default();
    json_ok(account_merge::scan_account_artifacts(
        variant,
        &source_uid,
        &target_uid,
    ))
}

/// POST /api/accounts/merge-apply —— 执行账号资料迁移。
async fn api_account_merge_apply(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let target_id = body
        .get("targetAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let overwrite = body
        .get("overwrite")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let item_ids: Vec<String> = body
        .get("itemIds")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let Some(source) = account::find_account(&account_id) else {
        return json_err("来源账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let Some(target) = account::find_account(&target_id) else {
        return json_err("目标账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let variant = account::variant_of(&source);
    if account::variant_of(&target) != variant {
        return json_err("暂不支持跨档位迁移".to_string(), StatusCode::BAD_REQUEST);
    }
    if process::is_workbuddy_running(variant) {
        return json_err(
            "请先退出 WorkBuddy 再迁移账号资料".to_string(),
            StatusCode::BAD_REQUEST,
        );
    }
    let source_uid = account::get_str(&source, "uid").unwrap_or_default();
    let target_uid = account::get_str(&target, "uid").unwrap_or_default();
    json_ok(account_merge::merge_account_artifacts(
        variant,
        &source_uid,
        &target_uid,
        &item_ids,
        overwrite,
    ))
}

/// GET /api/env-check —— 环境变量体检：上限的原始值 vs 实际生效值。
///
/// 只读：让用户能看见「我设的变量为什么没生效」（非法值一律静默回落默认）。
async fn api_env_check() -> Response {
    json_ok(serde_json::to_value(env_check::check()).unwrap_or_else(|_| json!({})))
}

/// POST /api/storage/scan —— 存储占用扫描。
async fn api_storage_scan(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    json_ok(storage::scan_storage(variant))
}

/// POST /api/auth/snapshot-status —— 登录态快照概览（只读，附带一次保鲜）。
async fn api_auth_snapshot_status(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    json_ok(
        serde_json::to_value(auth_file::auth_snapshot_report(variant))
            .unwrap_or_else(|_| json!({})),
    )
}

/// POST /api/auth/snapshot-seed —— 从历史备份回填快照（只写工具快照目录）。
async fn api_auth_snapshot_seed(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    let execute = body
        .get("execute")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let report = auth_file::seed_snapshots_from_backups(variant, &config::backup_dir(), execute);
    json_ok(serde_json::to_value(&report).unwrap_or_else(|_| json!({})))
}

/// POST /api/auth/snapshot-capture —— 采集客户端当前登录账号的整份快照。
async fn api_auth_snapshot_capture(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    match auth_file::capture_auth_snapshot(variant) {
        Ok(Some(path)) => json_ok(json!({
            "captured": true,
            "path": path.display().to_string(),
            "uid": auth_file::current_account_uid(variant),
        })),
        Ok(None) => json_ok(json!({ "captured": false, "reason": "当前没有登录态文件（未登录）" })),
        Err(reason) => json_err(reason, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/storage/ownership-audit —— 归属体检：多少正文云端还有、多少只在本地。
///
/// 只读：打开数据库用只读连接，文件只读元数据。回答「真清空本地会丢什么」。
async fn api_storage_ownership_audit(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    let paths = session::SessionPaths::for_variant(variant);
    match storage_ownership::audit_ownership(&paths, variant, 10) {
        Ok(report) => json_ok(serde_json::to_value(&report).unwrap_or_else(|_| json!({}))),
        Err(reason) => json_err(reason, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/storage/orphan-scan —— 已删除会话的正文残留（只读）。
async fn api_storage_orphan_scan(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    json_ok(storage::scan_orphan_bodies(variant))
}

/// POST /api/storage/orphan-trash —— 把残留正文移入回收站。
async fn api_storage_orphan_trash(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    json_ok(storage::trash_orphan_bodies(variant))
}

fn variant_from_body(body: &Value) -> WbVariant {
    match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    }
}

fn session_ids_from_body(body: &Value) -> Vec<String> {
    body.get("sessionIds")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// POST /api/session/recover-plan —— 列出正文仍在的已删除会话。
async fn api_session_recover_plan(Json(body): Json<Value>) -> Response {
    let variant = variant_from_body(&body);
    let paths = session::SessionPaths::for_variant(variant);
    match session_recover::plan_recover(&paths, variant) {
        Ok(plan) => json_ok_result(serde_json::to_value(plan)),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/session/recover-execute —— 恢复已删除会话；客户端运行中由 core 拒绝。
async fn api_session_recover_execute(Json(body): Json<Value>) -> Response {
    let variant = variant_from_body(&body);
    let ids = session_ids_from_body(&body);
    let paths = session::SessionPaths::for_variant(variant);
    match session_recover::execute_recover(&paths, variant, &ids, process::is_workbuddy_running) {
        Ok(outcome) => json_ok_result(serde_json::to_value(outcome)),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/session/purge-execute —— 把已删除会话正文搬入备份目录（第一阶段）。
async fn api_session_purge_execute(Json(body): Json<Value>) -> Response {
    let variant = variant_from_body(&body);
    let ids = session_ids_from_body(&body);
    let paths = session::SessionPaths::for_variant(variant);
    match session_recover::execute_purge(&paths, variant, &ids) {
        Ok(outcome) => json_ok_result(serde_json::to_value(outcome)),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/session/handoff —— 接续副本预览/执行（目标账号已存在冲突时拒绝）。
async fn api_session_handoff(Json(body): Json<Value>) -> Response {
    let source_id = body
        .get("sourceAccountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let target_id = body
        .get("targetAccountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let session_id = body.get("sessionId").and_then(Value::as_str).unwrap_or("");
    let turns = body
        .get("turns")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(3);
    let execute = body
        .get("execute")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let Some(source) = account::find_account(source_id) else {
        return json_err("源账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let Some(target) = account::find_account(target_id) else {
        return json_err("目标账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    match session_handoff::handoff_to_account(&source, &target, session_id, turns, execute) {
        Ok(result) => json_ok(result),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/storage/move-to-trash —— 类别整体移入回收站。
async fn api_storage_move_to_trash(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    let category_id = body
        .get("categoryId")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    json_ok(storage::move_to_trash(variant, category_id))
}

/// POST /api/storage/restore-trash —— 从回收站恢复。
async fn api_storage_restore_trash(Json(body): Json<Value>) -> Response {
    let entry_id = body.get("entryId").and_then(|v| v.as_str()).unwrap_or("");
    json_ok(storage::restore_from_trash(entry_id))
}

/// POST /api/storage/purge-trash —— 清空回收站（0 = 全部）。
async fn api_storage_purge_trash(Json(body): Json<Value>) -> Response {
    let days = body
        .get("olderThanDays")
        .and_then(|v| v.as_u64())
        .unwrap_or(30) as u32;
    json_ok(storage::purge_trash(days))
}

/// POST /api/storage/trim-plan —— 只读测算本批可截断的组（预算 GB + 保留轮次）。
async fn api_storage_trim_plan(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    let budget_gb = body
        .get("budgetGb")
        .and_then(Value::as_f64)
        .unwrap_or(12.0)
        .clamp(0.1, 512.0);
    let turns = body
        .get("turns")
        .and_then(Value::as_u64)
        .unwrap_or(3)
        .clamp(1, 200) as usize;
    let paths = session::SessionPaths::for_variant(variant);
    match storage_trim::plan_trim_batch(
        &paths,
        variant,
        budget_gb,
        storage_trim::TrimPolicy {
            turns,
            max_lines: 0,
        },
    ) {
        Ok(plan) => json_ok(serde_json::to_value(&plan).unwrap_or_else(|_| json!({}))),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/storage/trim-batch —— 执行截断。
///
/// `closeClient=true` 时先关客户端再搬（客户端正在读这些正文），完成后重新拉起。
/// 执行前 core 会再判一次「客户端是否在运行」，所以这个开关不是唯一防线。
async fn api_storage_trim_batch(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    let turns = body
        .get("turns")
        .and_then(Value::as_u64)
        .unwrap_or(3)
        .clamp(1, 200) as usize;
    let close_client = body
        .get("closeClient")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let group_ids: Vec<String> = body
        .get("groupIds")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if group_ids.is_empty() {
        return json_err("没有指定要截断的组".to_string(), StatusCode::BAD_REQUEST);
    }
    if close_client {
        if let Err(error) = process::close_workbuddy(variant, 20) {
            return json_err(
                format!("关闭客户端失败，本次未执行：{error}"),
                StatusCode::BAD_REQUEST,
            );
        }
    }
    let paths = session::SessionPaths::for_variant(variant);
    let result = storage_trim::execute_trim_batch(
        &paths,
        variant,
        &group_ids,
        storage_trim::TrimPolicy {
            turns,
            max_lines: 0,
        },
        process::is_workbuddy_running,
    );
    // 无论成败都把客户端拉回来：用户是被我们关掉的，不能让他自己去开。
    let relaunched = if close_client {
        process::launch_workbuddy(variant, None).is_ok()
    } else {
        false
    };
    match result {
        Ok(outcome) => {
            let mut value = serde_json::to_value(&outcome).unwrap_or_else(|_| json!({}));
            value["relaunched"] = json!(relaunched);
            json_ok(value)
        }
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/storage/restore-trim —— 按批次目录整批回滚。
async fn api_storage_restore_trim(Json(body): Json<Value>) -> Response {
    let variant = match body.get("variant").and_then(|v| v.as_str()).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    };
    let dir = body
        .get("dir")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if dir.is_empty() {
        return json_err("缺少批次目录".to_string(), StatusCode::BAD_REQUEST);
    }
    let paths = session::SessionPaths::for_variant(variant);
    match storage_trim::restore_trim(&paths, std::path::Path::new(dir)) {
        Ok(outcome) => json_ok(serde_json::to_value(&outcome).unwrap_or_else(|_| json!({}))),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/sessions/hide-exact-subgroup —— 只软隐藏「完全相同子组」的别名，正文保留。
async fn api_hide_exact_subgroup(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let cwd = body
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let keep = body
        .get("keepSessionId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let unlink_linked = body
        .get("unlinkLinked")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let session_ids: Vec<String> = body
        .get("sessionIds")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if session_ids.len() < 2 {
        return json_err("子组至少需要 2 个成员".to_string(), StatusCode::BAD_REQUEST);
    }
    let Some(target) = account::find_account(&account_id) else {
        return json_err("账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let variant = account::variant_of(&target);
    let Some(uid) = account::get_str(&target, "uid").map(|v| v.trim().to_string()) else {
        return json_err("账号缺少 uid".to_string(), StatusCode::BAD_REQUEST);
    };
    if process::is_workbuddy_running(variant) {
        return json_err(
            "请先退出 WorkBuddy 再软隐藏重复会话".to_string(),
            StatusCode::BAD_REQUEST,
        );
    }
    json_ok(session::hide_exact_subgroup_for_user(
        variant,
        &uid,
        &cwd,
        &title,
        &session_ids,
        &keep,
        unlink_linked,
    ))
}

/// POST /api/sessions/hide-duplicate-group —— 软隐藏重复组别名，正文保留。
async fn api_hide_duplicate_group(Json(body): Json<Value>) -> Response {
    let account_id = body
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let cwd = body
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let keep = body
        .get("keepSessionId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let unlink_linked = body
        .get("unlinkLinked")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let Some(target) = account::find_account(&account_id) else {
        return json_err("账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let variant = account::variant_of(&target);
    let Some(uid) = account::get_str(&target, "uid").map(|v| v.trim().to_string()) else {
        return json_err("账号缺少 uid".to_string(), StatusCode::BAD_REQUEST);
    };
    if process::is_workbuddy_running(variant) {
        return json_err(
            "请先退出 WorkBuddy 再软隐藏重复会话".to_string(),
            StatusCode::BAD_REQUEST,
        );
    }
    match tokio::task::spawn_blocking(move || {
        session::hide_duplicate_group_for_user(variant, &uid, &cwd, &title, &keep, unlink_linked)
    })
    .await
    {
        Ok(report) => json_ok(report),
        Err(error) => json_err(
            format!("软隐藏失败：{error}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

/// POST /api/sessions/copy-cross —— 跨档复制：源与目标账号都显式给出（会话管理页用）。
///
/// 与 `POST /api/sessions/copy` 同形，多一个 `sourceAccountId`：源 uid 取自该账号，
/// 不再从目标档登录态读取，支持国内版 ↔ 国际版。报告与桌面端 `copy_sessions_cross`
/// 同形（含 `sourceVariant` / `targetVariant`）。
async fn api_copy_sessions_cross(Json(body): Json<Value>) -> Response {
    let source_account_id = body
        .get("sourceAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let target_account_id = body
        .get("targetAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let session_ids: Vec<String> = body
        .get("sessionIds")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let Some(source) = account::find_account(&source_account_id) else {
        return json_err("源账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let Some(target) = account::find_account(&target_account_id) else {
        return json_err("目标账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let target_variant = account::variant_of(&target);
    let allow_bad_lines = body
        .get("allowBadLines")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut report = match session::copy_sessions_cross_with_bad_lines(
        &source,
        &target,
        &session_ids,
        allow_bad_lines,
    ) {
        Ok(report) => report,
        Err(error) => {
            return json_err(error, StatusCode::BAD_REQUEST);
        }
    };
    // 与同档端点同形：`variant` 恒为目标档（前端按目标账号渲染）。
    report["variant"] = json!(target_variant.as_str());
    json_ok(report)
}

/// POST /api/session-links/preview —— 预览当前账号 → 目标账号的关联会话同步项。
///
/// 与桌面端 `session_links_preview` 同形：直接返回 core 的只读预览（`supported` /
/// `storeStatus` / `groups`），每组的 `defaultChecked` 与 `availableModes` 是前端的
/// 勾选权限来源。`variant` 缺省取目标账号自身档位。
async fn api_session_links_preview(Json(body): Json<Value>) -> Response {
    let target_account_id = body
        .get("targetAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if target_account_id.trim().is_empty() {
        return json_err("缺少 targetAccountId".to_string(), StatusCode::BAD_REQUEST);
    }
    let Some(target) = account::find_account(&target_account_id) else {
        return json_err("目标账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let variant = match body.get("variant").and_then(Value::as_str) {
        Some(raw) => WbVariant::parse(Some(raw)),
        None => account::variant_of(&target),
    };
    match session::session_links_preview(variant, &target) {
        Ok(report) => json_ok(report),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/session-links/preview-cross —— 预览「显式来源账号 → 显式目标账号」（跨档支持）。
///
/// 与 `POST /api/session-links/preview` 同形，多一个 `sourceAccountId`；
/// 成员内容按成员自身档位读取（跨档组的源读源档、目标读目标档）。
async fn api_session_links_preview_cross(Json(body): Json<Value>) -> Response {
    let source_account_id = body
        .get("sourceAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let target_account_id = body
        .get("targetAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if source_account_id.trim().is_empty() {
        return json_err("缺少 sourceAccountId".to_string(), StatusCode::BAD_REQUEST);
    }
    let Some(source) = account::find_account(&source_account_id) else {
        return json_err("源账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let Some(target) = account::find_account(&target_account_id) else {
        return json_err("目标账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    match session::session_links_preview_cross(&source, &target) {
        Ok(report) => json_ok(report),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/session-sync/cross —— 把显式来源账号的新增同步到显式目标账号（跨档支持）。
///
/// `syncSelections` 与切号弹窗同形（core 校验缺 groupId / previewToken / mode）。
async fn api_session_sync_cross(Json(body): Json<Value>) -> Response {
    let source_account_id = body
        .get("sourceAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let target_account_id = body
        .get("targetAccountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let Some(source) = account::find_account(&source_account_id) else {
        return json_err("源账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let Some(target) = account::find_account(&target_account_id) else {
        return json_err("目标账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    let selections = match session::parse_sync_selections(body.get("syncSelections")) {
        Ok(selections) => selections,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    match session::sync_sessions_cross(&source, &target, &selections) {
        Ok(report) => json_ok(report),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

fn session_group_request(
    body: &Value,
) -> Result<(session_groups::SessionClient, Option<WbVariant>), String> {
    let client = body
        .get("client")
        .and_then(Value::as_str)
        .ok_or_else(|| "缺少 client".to_string())?;
    let client = session_groups::SessionClient::parse(client)?;
    let scope =
        session_groups::parse_variant_scope(body.get("variantScope").and_then(Value::as_str))?;
    Ok((client, scope))
}

async fn api_list_session_groups(Json(body): Json<Value>) -> Response {
    let (client, scope) = match session_group_request(&body) {
        Ok(value) => value,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    match session_groups::list(client, scope) {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_get_session_group(Json(body): Json<Value>) -> Response {
    let (client, scope) = match session_group_request(&body) {
        Ok(value) => value,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    let group_id = body.get("groupId").and_then(Value::as_str).unwrap_or("");
    let fast = body.get("fast").and_then(Value::as_bool).unwrap_or(false);
    let result = if fast {
        session_groups::detail_fast(client, scope, group_id)
    } else {
        session_groups::detail(client, scope, group_id)
    };
    match result {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_preview_session_group_pair(Json(body): Json<Value>) -> Response {
    let (client, scope) = match session_group_request(&body) {
        Ok(value) => value,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    let args = (
        body.get("groupId").and_then(Value::as_str).unwrap_or(""),
        body.get("sourceMemberId")
            .and_then(Value::as_str)
            .unwrap_or(""),
        body.get("targetMemberId")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    match session_groups::preview_pair(client, scope, args.0, args.1, args.2) {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_sync_session_group_pair(Json(body): Json<Value>) -> Response {
    let (client, scope) = match session_group_request(&body) {
        Ok(value) => value,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    let args = (
        body.get("groupId").and_then(Value::as_str).unwrap_or(""),
        body.get("sourceMemberId")
            .and_then(Value::as_str)
            .unwrap_or(""),
        body.get("targetMemberId")
            .and_then(Value::as_str)
            .unwrap_or(""),
        body.get("previewToken")
            .and_then(Value::as_str)
            .unwrap_or(""),
        body.get("mode").and_then(Value::as_str).unwrap_or(""),
    );
    let restart = body
        .get("restart")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match session_groups::sync_pair(
        client, scope, args.0, args.1, args.2, args.3, args.4, restart,
    ) {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_sync_session_group_unify(Json(body): Json<Value>) -> Response {
    let (client, scope) = match session_group_request(&body) {
        Ok(value) => value,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    let targets = match serde_json::from_value::<Vec<session_groups::GroupUnifyTarget>>(
        body.get("targets").cloned().unwrap_or(Value::Null),
    ) {
        Ok(value) => value,
        Err(error) => {
            return json_err(
                format!("目标副本参数无效：{error}"),
                StatusCode::BAD_REQUEST,
            )
        }
    };
    let group_id = body.get("groupId").and_then(Value::as_str).unwrap_or("");
    let source_member_id = body
        .get("sourceMemberId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let restart = body
        .get("restart")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match session_groups::sync_unify_batch(
        client,
        scope,
        group_id,
        source_member_id,
        &targets,
        restart,
    ) {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_sync_session_group_safe_batch(Json(body): Json<Value>) -> Response {
    let (client, scope) = match session_group_request(&body) {
        Ok(value) => value,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    let group_id = body.get("groupId").and_then(Value::as_str).unwrap_or("");
    let restart = body
        .get("restart")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match session_groups::sync_safe_batch(client, scope, group_id, restart) {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_add_session_group_member(Json(body): Json<Value>) -> Response {
    let (client, scope) = match session_group_request(&body) {
        Ok(value) => value,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    let args = (
        body.get("groupId").and_then(Value::as_str).unwrap_or(""),
        body.get("sourceMemberId")
            .and_then(Value::as_str)
            .unwrap_or(""),
        body.get("targetAccountId")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let restart = body
        .get("restart")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match session_groups::add_member(client, scope, args.0, args.1, args.2, restart) {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_copy_linked_sessions(Json(body): Json<Value>) -> Response {
    let (client, _scope) = match session_group_request(&body) {
        Ok(value) => value,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    let source_account_id = body
        .get("sourceAccountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let target_account_id = body
        .get("targetAccountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let session_ids: Vec<String> = body
        .get("sessionIds")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let restart = body
        .get("restart")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match session_groups::copy_linked_sessions(
        client,
        source_account_id,
        target_account_id,
        &session_ids,
        restart,
    ) {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_vscode_restart_precheck(Json(body): Json<Value>) -> Response {
    let target_account_ids: Vec<String> = body
        .get("targetAccountIds")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    json_ok(session_groups::vscode_restart_precheck(&target_account_ids))
}

/// 取消关联：只解除管理关系，不触碰账号内的会话内容。
/// 迁移会话归属：把会话改到另一个账号（零拷贝，不产生副本）。
async fn api_move_session_owner(Json(body): Json<Value>) -> Response {
    let variant = body.get("variant").and_then(Value::as_str).unwrap_or("");
    let source_uid = body.get("sourceUid").and_then(Value::as_str).unwrap_or("");
    let target_uid = body.get("targetUid").and_then(Value::as_str).unwrap_or("");
    let session_id = body.get("sessionId").and_then(Value::as_str).unwrap_or("");
    let parsed = match session_groups::parse_variant_scope(Some(variant)) {
        Ok(Some(value)) => value,
        Ok(None) => return json_err("缺少档位（cn / ai）".to_string(), StatusCode::BAD_REQUEST),
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    let paths = session::SessionPaths::for_variant(parsed);
    match session::move_session_owner_at(&paths, parsed, source_uid, target_uid, session_id) {
        Ok(outcome) => json_ok(json!({
            "sessionId": outcome.session_id,
            "title": outcome.title,
        })),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_unlink_session_group_member(Json(body): Json<Value>) -> Response {
    let (client, scope) = match session_group_request(&body) {
        Ok(value) => value,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    let group_id = body.get("groupId").and_then(Value::as_str).unwrap_or("");
    let member_id = body.get("memberId").and_then(Value::as_str).unwrap_or("");
    match session_groups::remove_member(client, scope, group_id, member_id) {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

/// 删除会话组：组内所有成员一起解除关联，只解除管理关系，不触碰账号内的会话内容。
async fn api_delete_session_group(Json(body): Json<Value>) -> Response {
    let (client, scope) = match session_group_request(&body) {
        Ok(value) => value,
        Err(error) => return json_err(error, StatusCode::BAD_REQUEST),
    };
    let group_id = body.get("groupId").and_then(Value::as_str).unwrap_or("");
    match session_groups::delete_group(client, scope, group_id) {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

// ---------------------------------------------------------------------------
// 签到 / 保活
// ---------------------------------------------------------------------------

/// GET /api/checkin/status —— 传 accountId 时只查询该账号；缺省保留旧批量响应。
/// 两种形式都遵守单账号自动签到开关，避免展示状态时触发已关闭账号的请求。
async fn api_checkin_status(Query(query): Query<HashMap<String, String>>) -> Response {
    if let Some(id) = query.get("accountId") {
        let Some(acc) = account::find_account(id) else {
            return json_err("账号不存在".to_string(), StatusCode::BAD_REQUEST);
        };
        let status = checkin::get_checkin_status_for_display(&acc).await;
        return json_ok(checkin_status_item(&acc, status));
    }
    let list = account::load_accounts();
    let mut items = Vec::new();
    for acc in &list {
        let status = checkin::get_checkin_status_for_display(acc).await;
        items.push(checkin_status_item(acc, status));
    }
    json_ok(json!({ "accounts": items }))
}

fn checkin_status_item(account: &Value, mut status: Value) -> Value {
    status["accountId"] = account.get("id").cloned().unwrap_or(Value::Null);
    status["email"] = json!(account::account_display_name(account));
    status["variant"] = json!(account::variant_of(account).as_str());
    status
}

async fn api_credits(Json(body): Json<Value>) -> Response {
    let id = body.get("accountId").and_then(|v| v.as_str()).unwrap_or("");
    let Some(acc) = account::find_account(id) else {
        return json_err("账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    json_ok(credits::get_credit_expiry(&acc).await)
}

fn query_flag_enabled(query: Option<&str>, name: &str) -> bool {
    query.unwrap_or("").split('&').any(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, "true"));
        key == name && matches!(value, "" | "1" | "true" | "yes")
    })
}

async fn api_credit_statistics(RawQuery(query): RawQuery) -> Response {
    json_ok(credit_usage::get_statistics(query_flag_enabled(query.as_deref(), "refresh")).await)
}

async fn api_token_statistics(RawQuery(query): RawQuery) -> Response {
    let days = query.as_deref().and_then(|value| {
        value
            .split('&')
            .find_map(|part| part.strip_prefix("days=")?.parse::<i64>().ok())
    });
    let include_requests = query_flag_enabled(query.as_deref(), "requests");
    let refresh = query_flag_enabled(query.as_deref(), "refresh");
    match tokio::task::spawn_blocking(move || {
        token_stats::get_statistics(days, include_requests, refresh)
    })
    .await
    {
        Ok(statistics) => json_ok(statistics),
        Err(error) => json_err(
            format!("扫描 Token 统计失败: {error}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

async fn api_token_requests(RawQuery(query): RawQuery) -> Response {
    let days = query.as_deref().and_then(|value| {
        value
            .split('&')
            .find_map(|part| part.strip_prefix("days=")?.parse::<i64>().ok())
    });
    let refresh = query_flag_enabled(query.as_deref(), "refresh");
    match tokio::task::spawn_blocking(move || token_stats::get_requests(days, refresh)).await {
        Ok(requests) => json_ok(requests),
        Err(error) => json_err(
            format!("扫描 Token 明细失败: {error}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

/// GET /api/rate-limits —— 模型限额台账（全部账号当前受限的模型与官方恢复时刻）。
///
/// 扫描本机日志文件，放 blocking 线程避免占用运行时线程；无受限模型时返回空数组。
async fn api_rate_limits() -> Response {
    match tokio::task::spawn_blocking(limits::get_rate_limits).await {
        Ok(payload) => json_ok(payload),
        Err(error) => json_err(
            format!("扫描模型限额失败: {error}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

/// hook 状态 + 运行期字段（最近一次 hook 事件时刻）。
fn rate_limit_hook_status() -> Value {
    let mut status = rate_limit_hook::hook_status();
    status["lastEventAt"] = json!(rate_limit_events::last_event_at());
    status
}

/// GET /api/rate-limits/hook-status —— hook 安装状态（脚本 + 三处客户端配置逐项结果）。
async fn api_rate_limit_hook_status() -> Response {
    match tokio::task::spawn_blocking(rate_limit_hook_status).await {
        Ok(status) => json_ok(status),
        Err(error) => json_err(
            format!("查询限额 hook 状态失败: {error}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

/// POST /api/rate-limits/install-hook —— 安装 hook（幂等，写前备份；同时清除「卸载过」标记）。
async fn api_install_rate_limit_hook() -> Response {
    match tokio::task::spawn_blocking(|| {
        let result = rate_limit_hook::install_hook();
        // 扫描范围随安装结果变化（只对未注册的来源扫日志），缓存必须作废。
        limits::invalidate_scan_cache();
        result.map(|_| rate_limit_hook_status())
    })
    .await
    {
        Ok(Ok(status)) => json_ok(status),
        Ok(Err(error)) => json_err(error, StatusCode::BAD_REQUEST),
        Err(error) => json_err(error.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// POST /api/rate-limits/uninstall-hook —— 卸载 hook（移除注册条目，尽量逐字节还原）。
///
/// 卸载即用户拒绝自动接入（`hookOptOut`），与安装逻辑同处 core，两个宿主共用同一语义。
async fn api_uninstall_rate_limit_hook() -> Response {
    match tokio::task::spawn_blocking(|| {
        let result = rate_limit_hook::uninstall_hook();
        limits::invalidate_scan_cache();
        result.map(|_| rate_limit_hook_status())
    })
    .await
    {
        Ok(Ok(status)) => json_ok(status),
        Ok(Err(error)) => json_err(error, StatusCode::BAD_REQUEST),
        Err(error) => json_err(error.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn api_rate_limit_config() -> Response {
    json_ok(config::load_rate_limit_config())
}

/// POST /api/rate-limits/config —— 保存限额监听配置。
///
/// 与桌面端同语义：`scanIdeLogs` 变化时作废扫描缓存，下一次按当前来源范围重算。
async fn api_save_rate_limit_config(Json(body): Json<Value>) -> Response {
    let submitted = body.get("config").unwrap_or(&body);
    match limits::save_rate_limit_config(submitted) {
        Ok(()) => json_ok(config::load_rate_limit_config()),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST),
    }
}

async fn api_sync_delete_config() -> Response {
    json_ok(config::load_sync_delete_config())
}

/// POST /api/session/sync-delete/config —— 保存同步删除开关；启用需二次确认。
async fn api_save_sync_delete_config(Json(body): Json<Value>) -> Response {
    let submitted = body.get("config").unwrap_or(&body);
    let enabled = submitted
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let confirmed = submitted
        .get("confirmed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match config::set_sync_delete_enabled(enabled, confirmed) {
        Ok(cfg) => json_ok(cfg),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_preview_delete_propagation(Json(body): Json<Value>) -> Response {
    let group_id = body.get("groupId").and_then(Value::as_str).unwrap_or("");
    let variant = WbVariant::parse(body.get("variantScope").and_then(Value::as_str));
    match delete_propagation::preview_delete_propagation(variant, group_id) {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_execute_delete_propagation(Json(body): Json<Value>) -> Response {
    let group_id = body.get("groupId").and_then(Value::as_str).unwrap_or("");
    let token = body.get("token").and_then(Value::as_str).unwrap_or("");
    let variant = WbVariant::parse(body.get("variantScope").and_then(Value::as_str));
    match delete_propagation::execute_delete_propagation(variant, group_id, token) {
        Ok(value) => json_ok(value),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

async fn api_checkin(Json(body): Json<Value>) -> Response {
    let id = body.get("accountId").and_then(|v| v.as_str()).unwrap_or("");
    let Some(acc) = account::find_account(id) else {
        return json_err("账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    json_ok(checkin::checkin_account(&acc).await)
}

async fn api_checkin_all(body: Option<Json<Value>>) -> Response {
    // 缺省（无 body / 无 variant）= 全部档位，保持与桌面端 set 前的行为一致。
    let variant = body
        .as_ref()
        .and_then(|Json(value)| value.get("variant"))
        .and_then(|value| value.as_str())
        .map(|raw| WbVariant::parse(Some(raw)));
    // `respectWindow`（camelCase，与 `accountId` 先例一致）只由账号页「刷新并签到」
    // 传 true：窗口生效且当前不在时间段内时整轮跳过；缺省 false 保持设置页 /
    // 托盘 / 旧客户端的立即签到语义。
    let respect_window = body
        .as_ref()
        .and_then(|Json(value)| value.get("respectWindow"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    json_ok(checkin::run_checkin_all(variant, respect_window).await)
}

async fn api_checkin_config() -> Response {
    json_ok(config::load_checkin_config())
}

async fn api_save_checkin_config(Json(body): Json<Value>) -> Response {
    let submitted = body.get("config").unwrap_or(&body);
    match config::save_checkin_config(submitted) {
        Ok(()) => json_ok(config::load_checkin_config()),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST),
    }
}

/// GET /api/checkin/logs —— 签到日志（每行带 `variant`，便于前端按档位过滤）。
async fn api_checkin_logs() -> Response {
    json_ok(json!({ "logs": checkin::load_checkin_logs_with_variant() }))
}

async fn api_travel_status() -> Response {
    travel::reconcile_due_travel(None).await;
    let items = account::load_accounts()
        .iter()
        .map(|acc| {
            let id = acc.get("id").and_then(Value::as_str).unwrap_or("");
            let mut value = travel::travel_display(id);
            value["accountId"] = acc.get("id").cloned().unwrap_or(Value::Null);
            value["email"] = json!(account::account_display_name(acc));
            value
        })
        .collect::<Vec<_>>();
    json_ok(json!({ "accounts": items }))
}

async fn api_travel_config() -> Response {
    json_ok(config::load_travel_config())
}

async fn api_save_travel_config(Json(body): Json<Value>) -> Response {
    let submitted = body.get("config").unwrap_or(&body);
    match config::save_travel_config(submitted) {
        Ok(()) => {
            let saved = config::load_travel_config();
            if saved.get("enabled").and_then(Value::as_bool) == Some(true) {
                tokio::spawn(async {
                    let _ = travel::run_travel_cycle().await;
                    let _ = travel::run_travel_claim_cycle().await;
                });
            }
            json_ok(saved)
        }
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST),
    }
}

async fn api_refresh_token(Json(body): Json<Value>) -> Response {
    let id = body.get("accountId").and_then(|v| v.as_str()).unwrap_or("");
    let Some(acc) = account::find_account(id) else {
        return json_err("账号不存在".to_string(), StatusCode::BAD_REQUEST);
    };
    json_ok(refresh::refresh_account_token_forced(acc).await)
}

// ---------------------------------------------------------------------------
// 自动轮换（CodeBuddy CLI）
// ---------------------------------------------------------------------------

async fn api_rotate_config() -> Response {
    json_ok(config::load_auto_rotate_config())
}

async fn api_save_rotate_config(Json(body): Json<Value>) -> Response {
    match config::save_auto_rotate_config(&body) {
        Ok(()) => json_ok(json!({ "ok": true, "config": config::load_auto_rotate_config() })),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST),
    }
}

async fn api_rotate_status() -> Response {
    json_ok(rotate::rotate_status())
}

async fn api_rotate_run() -> Response {
    json_ok(rotate::run_rotate_cycle().await)
}

async fn api_rotate_logs() -> Response {
    json_ok(json!({ "logs": rotate::rotate_logs() }))
}

// ---------------------------------------------------------------------------
// 更新
// ---------------------------------------------------------------------------

async fn api_update_check() -> Response {
    json_ok(update::update_check(None, false).await)
}

async fn api_update_config() -> Response {
    json_ok(update::load_github_config())
}

async fn api_save_update_config(Json(body): Json<Value>) -> Response {
    match update::save_github_config(&body) {
        Ok(()) => json_ok(json!({ "ok": true, "config": update::load_github_config() })),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST),
    }
}

// ---------------------------------------------------------------------------
// 静态前端
// ---------------------------------------------------------------------------

fn content_type(path: &str) -> &'static str {
    if path.ends_with(".js") || path.ends_with(".mjs") {
        "text/javascript"
    } else if path.ends_with(".css") {
        "text/css"
    } else if path.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if path.ends_with(".json") {
        "application/json"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".ico") {
        "image/x-icon"
    } else if path.ends_with(".woff2") {
        "font/woff2"
    } else {
        "application/octet-stream"
    }
}

/// 去掉 query 中的 `token`，保留其它参数，供首次启动链接跳转到干净 URL。
fn query_without_token(query: Option<&str>) -> Option<String> {
    let filtered = query?
        .split('&')
        .filter(|part| part.split_once('=').map(|(key, _)| key) != Some("token"))
        .collect::<Vec<_>>()
        .join("&");
    (!filtered.is_empty()).then_some(filtered)
}

#[allow(dead_code)] // 单测直接调用；生产路由走 static_handler_with_auth
async fn static_handler(uri: Uri) -> Response {
    static_handler_with_auth(uri, HeaderMap::new(), None).await
}

async fn static_handler_with_auth(
    uri: Uri,
    headers: HeaderMap,
    auth: Option<Extension<WebUiToken>>,
) -> Response {
    let mut path = uri.path().trim_start_matches('/').to_string();
    if path.is_empty() || path == "index.html" {
        path = "index.html".to_string();
    }
    let token = auth.as_ref().map(|value| value.0 .0.as_str());
    let cookie_token = header_text(&headers, header::COOKIE).and_then(|value| {
        value.split(';').find_map(|part| {
            part.trim()
                .strip_prefix("wb_webui_token=")
                .map(str::to_string)
        })
    });
    let query_token = uri.query().and_then(|query| {
        query.split('&').find_map(|part| {
            let (key, value) = part.split_once('=')?;
            (key == "token").then(|| value.to_string())
        })
    });
    let authorized =
        token.is_none() || cookie_token.as_deref() == token || query_token.as_deref() == token;
    if !authorized {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Body::from("请使用启动日志中的带 token 链接打开 WebUI"))
            .unwrap_or_else(|_| internal_error_response());
    }
    // 首次链接携带 token 时只用于换取 HttpOnly cookie；立刻 302 到去掉 token 的
    // 干净地址，避免它留在地址栏、浏览器历史、截图或旧浏览器的 Referer 中。
    if token.is_some() && query_token.as_deref() == token {
        let mut location = uri.path().to_string();
        if location.is_empty() {
            location.push('/');
        }
        if let Some(query) = query_without_token(uri.query()) {
            location.push('?');
            location.push_str(&query);
        }
        let cookie = format!(
            "wb_webui_token={}; Path=/; HttpOnly; SameSite=Strict",
            token.unwrap_or_default()
        );
        return Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, location)
            .header(header::SET_COOKIE, cookie)
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::empty())
            .unwrap_or_else(|_| internal_error_response());
    }
    // 前端路由回退到 index.html。Content-Type 必须按**实际命中的文件**给：按请求路径算
    // 会把 `/sessions` 这类前端路由标成 application/octet-stream，浏览器直接当下载。
    let (data, served) = match Assets::get(&path) {
        Some(f) => (f, path),
        None => match Assets::get("index.html") {
            Some(f) => (f, "index.html".to_string()),
            None => {
                return Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(Body::from("not found"))
                    .unwrap_or_else(|_| internal_error_response())
            }
        },
    };
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type(&served));
    if served == "index.html" {
        builder = builder.header(header::CACHE_CONTROL, "no-store");
    }
    builder
        .body(Body::from(data.data.into_owned()))
        .unwrap_or_else(|_| internal_error_response())
}

// ---------------------------------------------------------------------------
// 通知存档（toast 事后可查）
// ---------------------------------------------------------------------------

/// GET /api/notifications —— 最近的应用内提示（新的在前，最多 100 条）。
/// 响应构建失败时的降级（正常不会发生；避免 handler 直接 panic）。
fn internal_error_response() -> Response {
    let mut response = Response::new(Body::from("internal error"));
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response
}

async fn api_notifications() -> Response {
    match notifications::list() {
        Ok(items) => json_ok(json!({ "items": items })),
        Err(error) => json_err(error, StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// POST /api/notifications/record —— 记录一条提示（前端 toast 同步写一份）。
async fn api_record_notification(Json(body): Json<Value>) -> Response {
    let level = body.get("level").and_then(|v| v.as_str()).unwrap_or("info");
    let title = body.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let description = body.get("description").and_then(|v| v.as_str());
    match notifications::record(level, title, description) {
        Ok(()) => json_ok(json!({ "recorded": true })),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

/// POST /api/notifications/clear —— 清空通知存档。
async fn api_clear_notifications() -> Response {
    match notifications::clear() {
        Ok(()) => json_ok(json!({ "cleared": true })),
        Err(error) => json_err(error, StatusCode::BAD_REQUEST),
    }
}

fn session_tools_variant(body: &Value) -> WbVariant {
    match body.get("variant").and_then(Value::as_str).unwrap_or("cn") {
        "ai" => WbVariant::Ai,
        _ => WbVariant::Cn,
    }
}

fn session_tools_uid(body: &Value) -> Option<String> {
    body.get("uid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

async fn api_detect_session_cwd_issues(Json(body): Json<Value>) -> Response {
    let variant = session_tools_variant(&body);
    let uid = session_tools_uid(&body);
    match tokio::task::spawn_blocking(move || {
        wb_switch_core::modules::session_cwd_repair::detect_issues_for_user(variant, uid.as_deref())
            .and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
    })
    .await
    {
        Ok(Ok(value)) => json_ok(value),
        Ok(Err(err)) => json_err(err, StatusCode::BAD_REQUEST),
        Err(err) => json_err(err.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn api_find_sessions_by_old_cwd(Json(body): Json<Value>) -> Response {
    let variant = session_tools_variant(&body);
    let uid = session_tools_uid(&body);
    let old_cwd = body
        .get("oldCwd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    match tokio::task::spawn_blocking(move || {
        wb_switch_core::modules::session_cwd_repair::find_by_old_cwd_for_user(
            variant,
            &old_cwd,
            uid.as_deref(),
        )
        .and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
    })
    .await
    {
        Ok(Ok(value)) => json_ok(value),
        Ok(Err(err)) => json_err(err, StatusCode::BAD_REQUEST),
        Err(err) => json_err(err.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn api_apply_session_cwd_repair_with_restart(Json(body): Json<Value>) -> Response {
    let variant = session_tools_variant(&body);
    let uid = session_tools_uid(&body);
    let raw_overrides = body.get("overrides").cloned().unwrap_or_else(|| json!([]));
    let overrides = match serde_json::from_value::<
        Vec<wb_switch_core::modules::session_cwd_repair::CwdOverride>,
    >(raw_overrides)
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                format!("overrides 格式错误：{err}"),
                StatusCode::BAD_REQUEST,
            )
        }
    };
    match tokio::task::spawn_blocking(move || {
        wb_switch_core::modules::session_cwd_repair::apply_repair_with_restart(
            variant,
            &overrides,
            uid.as_deref(),
        )
        .and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
    })
    .await
    {
        Ok(Ok(value)) => json_ok(value),
        Ok(Err(err)) => json_err(err, StatusCode::BAD_REQUEST),
        Err(err) => json_err(err.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn api_scan_session_residuals(Json(body): Json<Value>) -> Response {
    let variant = session_tools_variant(&body);
    let uid = session_tools_uid(&body);
    match tokio::task::spawn_blocking(move || {
        wb_switch_core::modules::session_residual::scan_residuals(variant, uid.as_deref())
            .and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
    })
    .await
    {
        Ok(Ok(value)) => json_ok(value),
        Ok(Err(err)) => json_err(err, StatusCode::BAD_REQUEST),
        Err(err) => json_err(err.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn api_clean_session_residuals(Json(body): Json<Value>) -> Response {
    let variant = session_tools_variant(&body);
    let uid = session_tools_uid(&body);
    let session_ids: Vec<String> = body
        .get("sessionIds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    match tokio::task::spawn_blocking(move || {
        wb_switch_core::modules::session_residual::clean_residuals(
            variant,
            uid.as_deref(),
            &session_ids,
        )
        .and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
    })
    .await
    {
        Ok(Ok(value)) => json_ok(value),
        Ok(Err(err)) => json_err(err, StatusCode::BAD_REQUEST),
        Err(err) => json_err(err.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn api_get_session_transcript(Json(body): Json<Value>) -> Response {
    let variant = session_tools_variant(&body);
    let session_id = body
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if session_id.is_empty() {
        return json_err("缺少 sessionId".to_string(), StatusCode::BAD_REQUEST);
    }
    match tokio::task::spawn_blocking(move || {
        wb_switch_core::modules::session_transcript::get_session_transcript(variant, &session_id)
            .and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
    })
    .await
    {
        Ok(Ok(value)) => json_ok(value),
        Ok(Err(err)) => json_err(err, StatusCode::BAD_REQUEST),
        Err(err) => json_err(err.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        body_variant, checkin_status_item, is_loopback_authority, is_loopback_origin,
        query_variant, query_without_token, router, router_with_token, static_handler,
        static_handler_with_auth, WebUiToken,
    };
    use axum::body::Body;
    use axum::extract::Extension;
    use axum::http::{header, HeaderMap, Request, StatusCode, Uri};
    use serde_json::json;
    use tower::ServiceExt;
    use wb_switch_core::modules::variant::WbVariant;

    /// SPA 回退必须按**命中的文件**给 Content-Type：`/sessions` 这类前端路由曾按请求路径
    /// 被标成 application/octet-stream，浏览器直接当文件下载、页面打不开（真机验收发现）。
    #[tokio::test]
    async fn spa_fallback_serves_html_content_type() {
        for path in ["/", "/sessions", "/accounts"] {
            let resp = static_handler(Uri::from_static(path)).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            assert!(
                content_type.starts_with("text/html"),
                "{path} 的 Content-Type 应为 text/html，实际 {content_type}"
            );
        }
    }

    /// DNS rebinding 防护：只认回环 Host/Origin，相似域名与私网地址都必须拒绝。
    #[test]
    fn loopback_host_and_origin_are_enforced() {
        for host in [
            "127.0.0.1",
            "127.0.0.1:8080",
            "localhost",
            "LOCALHOST:3000",
            "[::1]",
            "[::1]:9000",
        ] {
            assert!(is_loopback_authority(host), "应允许回环 Host：{host}");
        }
        for host in [
            "evil.com",
            "evil.com:80",
            "127.0.0.1.evil.com",
            "localhost.evil.com:80",
            "10.0.0.1:8080",
            "[::2]:9000",
            "[::1]evil.com",
            "[::1]:80evil",
            "[::1]:abc",
            "user@127.0.0.1",
            "",
        ] {
            assert!(!is_loopback_authority(host), "必须拒绝 Host：{host}");
        }

        for origin in [
            "http://127.0.0.1:8080",
            "https://localhost",
            "http://[::1]:3000",
            "HTTP://LOCALHOST:80",
        ] {
            assert!(is_loopback_origin(origin), "应允许回环 Origin：{origin}");
        }
        for origin in [
            "null",
            "",
            "https://evil.com",
            "http://127.0.0.1.evil.com",
            "http://user@127.0.0.1",
            "file:///tmp/x",
        ] {
            assert!(!is_loopback_origin(origin), "必须拒绝 Origin：{origin}");
        }
    }

    /// 中间件必须真正挂在路由上：外域 Host/Origin 403，回环或无 Host 放行。
    #[tokio::test]
    async fn router_blocks_dns_rebinding_headers() {
        async fn status(host: Option<&str>, origin: Option<&str>) -> StatusCode {
            let mut builder = Request::builder().uri("/api/accounts");
            if let Some(host) = host {
                builder = builder.header(header::HOST, host);
            }
            if let Some(origin) = origin {
                builder = builder.header(header::ORIGIN, origin);
            }
            let request = builder.body(Body::empty()).unwrap();
            router().oneshot(request).await.unwrap().status()
        }

        assert_eq!(
            status(Some("evil.com"), None).await,
            StatusCode::FORBIDDEN,
            "外域 Host 必须拒绝"
        );
        assert_eq!(
            status(Some("127.0.0.1"), Some("https://evil.com")).await,
            StatusCode::FORBIDDEN,
            "外域 Origin 必须拒绝"
        );
        assert_eq!(
            status(Some("127.0.0.1"), Some("null")).await,
            StatusCode::FORBIDDEN,
            "Origin: null 必须拒绝"
        );
        // 回环 Host/Origin 与「无 Host」的非浏览器客户端放行（不应是 403）。
        assert_ne!(
            status(Some("127.0.0.1:3000"), Some("http://127.0.0.1:3000")).await,
            StatusCode::FORBIDDEN
        );
        assert_ne!(status(None, None).await, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn webui_export_endpoints_are_disabled() {
        let request = Request::builder()
            .method("POST")
            .uri("/api/export-accounts")
            .header(header::HOST, "127.0.0.1")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap();
        assert_eq!(
            router().oneshot(request).await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "WebUI 不得导出含 token 的账号记录"
        );
    }

    #[tokio::test]
    async fn webui_index_with_token_sets_cookie_and_without_token_is_rejected() {
        let response = static_handler_with_auth(
            Uri::from_static("/?token=test-token"),
            HeaderMap::new(),
            Some(Extension(WebUiToken("test-token".to_string()))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok()),
            Some("/")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        assert!(cookie.contains("wb_webui_token=test-token"), "{cookie}");

        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, "wb_webui_token=test-token".parse().unwrap());
        let response = static_handler_with_auth(
            Uri::from_static("/"),
            headers,
            Some(Extension(WebUiToken("test-token".to_string()))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let response = static_handler_with_auth(
            Uri::from_static("/"),
            HeaderMap::new(),
            Some(Extension(WebUiToken("test-token".to_string()))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn token_removal_preserves_other_query_parameters() {
        assert_eq!(query_without_token(Some("token=x")), None);
        assert_eq!(
            query_without_token(Some("token=x&variant=ai")),
            Some("variant=ai".to_string())
        );
        assert_eq!(
            query_without_token(Some("refresh=1&token=x")),
            Some("refresh=1".to_string())
        );
    }

    /// `/api/env-check` 必须真的返回体检报告：这是设置页「当前生效上限」面板的数据源。
    /// 只读接口，用站内路由直接跑，不启动后台任务。
    #[tokio::test]
    async fn env_check_route_returns_entries() {
        let request = Request::builder()
            .uri("/api/env-check")
            .header(header::HOST, "127.0.0.1")
            .header(header::COOKIE, "wb_webui_token=test-token")
            .body(Body::empty())
            .unwrap();
        let response = router_with_token("test-token".to_string())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).expect("必须是 JSON");
        let entries = value["entries"].as_array().expect("entries 必须是数组");
        assert!(
            entries.len() >= 8,
            "应覆盖全部数值上限，实际 {}",
            entries.len()
        );
        // 每条都必须带四态之一，否则界面无法上色。
        for entry in entries {
            let status = entry["status"].as_str().unwrap_or("");
            assert!(
                ["default", "applied", "clamped", "invalid"].contains(&status),
                "非法状态：{status}"
            );
        }
    }

    #[tokio::test]
    async fn webui_token_is_required_for_api() {
        async fn status(headers: Option<&str>) -> StatusCode {
            let mut builder = Request::builder()
                .uri("/api/accounts")
                .header(header::HOST, "127.0.0.1");
            if let Some(cookie) = headers {
                builder = builder.header(header::COOKIE, cookie);
            }
            let request = builder.body(Body::empty()).unwrap();
            router_with_token("test-token".to_string())
                .oneshot(request)
                .await
                .unwrap()
                .status()
        }

        assert_eq!(status(None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            status(Some("wb_webui_token=wrong")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_ne!(
            status(Some("wb_webui_token=test-token")).await,
            StatusCode::UNAUTHORIZED
        );
    }

    /// 截断接口的输入闸门：没给组、没给目录都必须 400。
    ///
    /// 这两个接口都会动文件，绝不能「参数缺失就默认处理全部」——那是最容易出事故的默认值，
    /// 一旦注入到这里，界面上的空勾选就会变成整库截断。
    #[tokio::test]
    async fn trim_endpoints_reject_empty_arguments() {
        async fn post(path: &'static str, body: serde_json::Value) -> StatusCode {
            let request = Request::builder()
                .method("POST")
                .uri(path)
                .header(header::HOST, "127.0.0.1")
                .header(header::COOKIE, "wb_webui_token=test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            router_with_token("test-token".to_string())
                .oneshot(request)
                .await
                .unwrap()
                .status()
        }

        assert_eq!(
            post("/api/storage/trim-batch", json!({ "groupIds": [] })).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post("/api/storage/restore-trim", json!({})).await,
            StatusCode::BAD_REQUEST
        );
    }

    /// 缺省档位必须与改造前一致（不传 variant 即国内版）。
    #[test]
    fn variant_query_defaults_to_cn() {
        assert_eq!(query_variant(None), WbVariant::Cn);
        assert_eq!(query_variant(Some("")), WbVariant::Cn);
        assert_eq!(query_variant(Some("refresh=true")), WbVariant::Cn);
        assert_eq!(
            query_variant(Some("refresh=true&variant=cn")),
            WbVariant::Cn
        );
        assert_eq!(query_variant(Some("variant=ai")), WbVariant::Ai);
        assert_eq!(
            query_variant(Some("variant=ai&refresh=true")),
            WbVariant::Ai
        );
        assert_eq!(query_variant(Some("variant=unknown")), WbVariant::Cn);
    }

    #[test]
    fn variant_body_defaults_to_cn() {
        assert_eq!(body_variant(&json!({})), WbVariant::Cn);
        assert_eq!(body_variant(&json!({"variant": null})), WbVariant::Cn);
        assert_eq!(body_variant(&json!({"variant": "ai"})), WbVariant::Ai);
        assert_eq!(body_variant(&json!({"accountId": "x"})), WbVariant::Cn);
    }

    #[test]
    fn web_checkin_status_keeps_account_identity() {
        let item = checkin_status_item(
            &json!({"id": "account-1", "email": "fixture-user"}),
            json!({"ok": true, "todayCheckedIn": true}),
        );

        assert_eq!(item["accountId"], "account-1");
        assert_eq!(item["email"], "fixture-user");
        assert_eq!(item["todayCheckedIn"], true);
        assert_eq!(item["variant"], "cn");
    }

    #[test]
    fn web_checkin_status_preserves_failure_state() {
        let item = checkin_status_item(
            &json!({"id": "account-2"}),
            json!({"ok": false, "todayCheckedIn": false, "error": "status failed"}),
        );

        assert_eq!(item["accountId"], "account-2");
        assert_eq!(item["ok"], false);
        assert_eq!(item["error"], "status failed");
    }

    #[test]
    fn web_checkin_status_preserves_exclusion_without_inventing_today_status() {
        let item = checkin_status_item(
            &json!({"id": "excluded"}),
            json!({"ok": false, "result": "skipped", "reason": "auto_checkin_disabled"}),
        );
        assert_eq!(item["accountId"], "excluded");
        assert_eq!(item["reason"], "auto_checkin_disabled");
        assert_eq!(item["result"], "skipped");
        assert!(item.get("todayCheckedIn").is_none());
    }

    #[test]
    fn web_checkin_status_row_carries_variant() {
        let item = checkin_status_item(
            &json!({"id": "ai-1", "variant": "ai"}),
            json!({"ok": false, "statusUnsupported": true}),
        );

        assert_eq!(item["variant"], "ai");
        assert_eq!(item["statusUnsupported"], true);
    }
}
