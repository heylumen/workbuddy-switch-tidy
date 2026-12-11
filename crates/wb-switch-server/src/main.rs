//! workbuddy-switch CLI：npm 安装形态的入口。
//!
//! ```bash
//! workbuddy-switch              # 启动本地服务 + 打开浏览器 webui
//! workbuddy-switch serve        # 只起服务不开浏览器（--port / --no-open）
//! workbuddy-switch status       # 终端输出当前账号
//! workbuddy-switch version      # 版本号
//! ```

mod api;

use serde_json::json;

use wb_switch_core::modules::{
    account, auth_file, checkin, config, contract, delete_propagation, env_check, process, rotate,
    session, session_groups, session_handoff, session_link, session_recover, storage_audit,
    storage_dedupe, storage_ownership, storage_quarantine, storage_trim, storage_workspace, travel,
    update, variant::WbVariant,
};

/// 退出码语义（借 wb-migrate 的约定）：自动化调用要能区分「可重试」与「必须人工」。
/// - 0 成功
/// - 1 通用错误（可重试或未分类）
/// - 2 校验失败（哈希/清单/契约不符，重试也没用，需人工核对）
/// - 3 权限/占用（客户端关不掉、文件被占用；先处理环境再重试）
/// - 4 用户中断（当前 CLI 无交互中断点，预留；接入交互式确认后使用）
const EXIT_VALIDATION: i32 = 2;
const EXIT_PERMISSION: i32 = 3;

fn default_port() -> u16 {
    57890
}

/// 后台任务：自动签到启动即核验，之后按 core 计算的下一轮延迟睡眠（未设置
/// 签到时间段时固定 30 分钟）；自动轮换按配置间隔执行；
/// 限额 hook 信号每秒轮询一次、启动时后台默认接入。
fn spawn_background_loops() {
    tokio::spawn(async move {
        if let Err(error) = config::compact_checkin_logs() {
            eprintln!("[签到] 历史日志整理失败: {error}");
        }
        let _ = checkin::run_checkin_cycle(checkin::CheckinCycleMode::StartupVerify).await;
        loop {
            tokio::time::sleep(checkin::next_cycle_delay()).await;
            let _ = checkin::run_checkin_cycle(checkin::CheckinCycleMode::PeriodicRecovery).await;
        }
    });

    tokio::spawn(async move {
        let mut last_cycle_at: i64 = 0;
        loop {
            let cfg = config::load_auto_rotate_config();
            if cfg.get("enabled").and_then(|v| v.as_bool()) == Some(true) {
                let interval_minutes = cfg
                    .get("check_interval_minutes")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(5)
                    .max(1);
                let now = config::now_ms();
                if now - last_cycle_at >= interval_minutes * 60_000 {
                    last_cycle_at = now;
                    let _ = rotate::run_rotate_cycle().await;
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    });

    // 派猫猫旅行：启动即派发，之后周期性补派（并重试 no-buddy / 瞬时错误）。
    tokio::spawn(async move {
        let _ = travel::run_travel_cycle().await;
        loop {
            tokio::time::sleep(travel::TRAVEL_RETRY_INTERVAL).await;
            let _ = travel::run_travel_cycle().await;
        }
    });

    // 旅行领取：启动立刻查一轮（避免重启后空等 15 分钟漏领），之后按周期检查。
    tokio::spawn(async move {
        let _ = travel::run_travel_claim_cycle().await;
        loop {
            tokio::time::sleep(travel::TRAVEL_CLAIM_INTERVAL).await;
            let _ = travel::run_travel_claim_cycle().await;
        }
    });

    // 快照保鲜：客户端每次续期都会轮换 refresh token 并只写活动文件，
    // 快照若一直停在登录那一刻，几天后切过去就会提示重新登录。
    // 抄 WorkBuddyOne 的做法：每 3 分钟把活动登录态同步进当前账号的快照。
    tokio::spawn(async move {
        loop {
            // 新账号登录后自动采集一次（否则用户得记命令），已有快照则保鲜。
            if let Err(error) = auth_file::capture_auth_snapshot_if_missing() {
                eprintln!("[auth] 自动采集快照失败: {error}");
            }
            if let Err(error) = auth_file::refresh_current_snapshot() {
                eprintln!("[auth] 快照保鲜失败: {error}");
            }
            tokio::time::sleep(std::time::Duration::from_secs(180)).await;
        }
    });

    // 限额 hook 信号：轮询 `~/.wb-switch/hook-events.jsonl`，入账后由前端下次拉取可见。
    // webui 没有 Tauri 事件通道，因此不需要推送回调（桌面端见 src-tauri/src/lib.rs）。
    wb_switch_core::modules::rate_limit_events::spawn_watcher(|| {});

    // 默认接入：后台线程自动安装 hook（幂等、非阻塞、失败静默）；
    // 装上了就作废扫描缓存——扫描范围从全量收窄到「未注册的来源」。
    std::thread::spawn(|| {
        if wb_switch_core::modules::rate_limit_hook::auto_install_on_startup() {
            wb_switch_core::modules::limits::invalidate_scan_cache();
        }
    });
}

/// CLI 档位参数：`--variant ai` / `--variant=ai`；缺省国内版。
///
/// 与 Tauri 命令的可选 `variant` 参数、HTTP 路由的 query/body 字段同义。
fn variant_arg(args: &[String]) -> WbVariant {
    let raw = args.iter().enumerate().find_map(|(index, arg)| {
        if let Some(value) = arg.strip_prefix("--variant=") {
            return Some(value.to_string());
        }
        arg.eq("--variant")
            .then(|| args.get(index + 1).cloned().unwrap_or_default())
    });
    WbVariant::parse(raw.as_deref())
}

/// 只保留首字符：终端/日志里不出现完整昵称。
fn mask_label(text: &str) -> String {
    let chars: Vec<char> = text.trim().chars().collect();
    match chars.len() {
        0 => "未知".to_string(),
        1 => "*".to_string(),
        n => format!("{}{}", chars[0], "*".repeat(n - 1)),
    }
}

/// uid 只保留前 6 位，便于用户自己核对是哪个账号，又不至于完整暴露。
fn mask_uid(uid: &str) -> String {
    let head: String = uid.trim().chars().take(6).collect();
    format!("{head}…")
}

fn print_status(variant: WbVariant) {
    // 查看状态时顺手让当前账号的快照跟上续期（客户端轮换令牌后快照会过期）。
    // 失败不影响状态输出，只提示一句。
    if let Err(error) = auth_file::refresh_current_snapshot() {
        eprintln!("[auth] 快照保鲜跳过：{error}");
    }
    let auth = auth_file::read_auth_file(variant);
    let current = auth.as_ref().map(|a| {
        let acct = a.get("account").cloned().unwrap_or_else(|| json!({}));
        // 5.13 起 nickname 是加密信封；客户端 skeleton 里有明文昵称，优先用它。
        let skeleton_name = account::display_value(&acct, "uid")
            .as_str()
            .and_then(|uid| auth_file::nickname_from_skeleton(variant, uid));
        json!({
            "uid": account::display_value(&acct, "uid"),
            "nickname": skeleton_name
                .map(serde_json::Value::String)
                .unwrap_or_else(|| account::display_value(&acct, "nickname")),
            "email": account::display_value(&acct, "email"),
        })
    });
    let running = process::is_workbuddy_running(variant);
    println!("workbuddy-switch v{}", update::APP_VERSION);
    println!("WorkBuddy 运行中: {}", if running { "是" } else { "否" });
    match current {
        Some(c) => {
            let name = c
                .get("nickname")
                .and_then(|v| v.as_str())
                .filter(|v| !v.trim().is_empty())
                // 客户端 skeleton 里的昵称自带脱敏（如 `192****1033`），再套一层
                // 就变成 `1**********`，看起来像读错了账号。已经带 `*` 的原样输出。
                .map(|v| {
                    if v.contains('*') {
                        v.to_string()
                    } else {
                        mask_label(v)
                    }
                })
                .or_else(|| {
                    // 没有昵称时用 uid 前缀，绝不回退到邮箱：终端输出常被贴进 issue。
                    c.get("uid")
                        .and_then(|v| v.as_str())
                        .filter(|v| !v.trim().is_empty())
                        .map(mask_uid)
                })
                .unwrap_or_else(|| "未知".to_string());
            println!("当前账号: {name}");
        }
        None => println!("当前账号: 未登录"),
    }
    println!("账号数: {}", account::load_accounts().len());
}

#[tokio::main]
async fn main() {
    // 启动维护：回收站按保留期自动清理（默认 30 天；环境变量设为 0 可关闭）。
    {
        let result = wb_switch_core::modules::storage::purge_expired_on_start();
        let purged = result
            .get("purged")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        if purged > 0 {
            eprintln!("[trash] 已清理 {purged} 个过期回收站条目");
        }
    }
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("serve");
    match cmd {
        "status" => print_status(variant_arg(&args)),
        "capture-auth-snapshot" => capture_auth_snapshot(&args),
        "auth-audit" => auth_audit(&args),
        "seed-snapshots" => seed_snapshots(&args),
        "repair-links" => repair_links(),
        "audit-duplicates" => audit_duplicates(&args),
        "audit-storage" => audit_storage(&args),
        "verify-duplicates" => verify_duplicates(&args),
        "audit-ownership" => audit_ownership(&args),
        "move-owner" => move_owner(&args),
        "restore-deleted" => restore_deleted(&args),
        "contract-check" => contract_check(&args),
        "move-account" => move_account(&args),
        "purge-deleted" => {
            // `--restore <目录>`：按清单把正文搬回，撤销一次释放。
            if let Some(dir) = flag_value(&args, "--restore") {
                let paths = session::SessionPaths::for_variant(variant_arg(&args));
                match session_recover::restore_purged(&paths, std::path::Path::new(&dir)) {
                    Ok((restored, missing)) => {
                        println!("已搬回 {restored} 份正文（{missing} 份缺失或原位已存在）")
                    }
                    Err(error) => {
                        eprintln!("搬回失败：{error}");
                        std::process::exit(1);
                    }
                }
            } else {
                purge_deleted(&args)
            }
        }
        "plan-quarantine" => plan_quarantine(&args),
        "plan-dedupe" => plan_dedupe(&args),
        "audit-workspace" => audit_workspace(&args),
        "plan-handoff" => plan_handoff(&args),
        "handoff-copy" => handoff_copy(&args),
        "shape-handoff" => shape_handoff(&args),
        "audit-migration" => audit_migration(&args),
        "prune-workspace" => prune_workspace(&args),
        "trim-group" => trim_group(&args),
        "trim-batch" => trim_batch(&args),
        "link-verdict" => link_verdict(&args),
        "restore-trim" => restore_trim(&args),
        "trim-reset-baselines" => trim_reset_baselines(&args),
        "quarantine-bodies" => quarantine_bodies(&args),
        "restore-quarantine" => restore_quarantine(&args),
        "prune-baselines" => prune_baselines(&args),
        "propagate-delete" => propagate_delete(&args),
        "restore-delete-propagation" => restore_delete_propagation(&args),
        "env-check" => env_check(&args),
        "version" | "--version" | "-V" => {
            println!("workbuddy-switch {}", env!("CARGO_PKG_VERSION"));
        }
        _ => serve(&args).await,
    }
}

/// 只读内容校验：对同尺寸候选组逐行哈希，找出「确认完全相同」的簇。
///
/// 默认只看 >=50MB 的组、最多 20 组，避免一次扫完几十 GB；全程只读。
fn verify_duplicates(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let min_mb: u64 = args
        .iter()
        .position(|arg| arg == "--min-mb")
        .and_then(|index| args.get(index + 1))
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(50);
    let limit: usize = args
        .iter()
        .position(|arg| arg == "--limit")
        .and_then(|index| args.get(index + 1))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(20);
    let paths = session::SessionPaths::for_variant(variant);
    match storage_audit::verify_storage(&paths, min_mb * 1024 * 1024, limit) {
        Ok(report) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
                return;
            }
            let mb = |bytes: u64| bytes as f64 / 1024.0 / 1024.0;
            println!(
                "校验 {} 组 / {} 个文件（跳过 {} 个无法读取）",
                report.verified_groups, report.verified_files, report.unreadable_files
            );
            println!(
                "确认完全相同 {} 簇，多出 {} 个文件；实测可回收 {:.1} MB（{:.2} GB）",
                report.identical_clusters,
                report.redundant_files,
                mb(report.reclaimable_bytes),
                mb(report.reclaimable_bytes) / 1024.0,
            );
            if report.top_clusters.is_empty() {
                println!("没有发现内容完全相同的组（同尺寸不等于相同）。");
                return;
            }
            println!();
            println!(
                "{:>10}  {:>4}  {:>8}  {:>12}  样例",
                "单文件MB", "份数", "条数", "可回收MB"
            );
            for cluster in &report.top_clusters {
                println!(
                    "{:>10.1}  {:>4}  {:>8}  {:>12.1}  {}",
                    mb(cluster.size_bytes),
                    cluster.copies,
                    cluster.records,
                    mb(cluster.wasted_bytes),
                    cluster.sample.first().cloned().unwrap_or_default(),
                );
            }
            println!();
            println!(
                "以上仅统计，未删除任何文件。回收需要另行执行，且会先备份数据库、正文进回收站。"
            );
        }
        Err(error) => eprintln!("内容校验失败：{error}"),
    }
}

/// 把指定关联组的正文移入隔离目录（默认只预览；`--execute` 才真的搬）。
///
/// 为什么默认不搬：隔离会让这些会话在客户端里读不到正文，必须由人先确认试点范围。
/// `--execute` 还会再过一遍硬约束：客户端已退出、组内全部有云端映射、正文都在位。
fn quarantine_bodies(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let execute = args.iter().any(|arg| arg == "--execute");
    // 试点验证推荐开：记录内容哈希，恢复时能证明正文没被改坏（代价是读一遍正文）。
    let verify_hash = args.iter().any(|arg| arg == "--verify-hash");
    // 显式开关：先关客户端再搬，搬完（无论成败）尝试重启。给「人在客户端里」的场景用，
    // 不关就可能让客户端读到半份正文——这是隔离唯一的真实风险点。
    let close_client = args.iter().any(|arg| arg == "--close-client");
    let Some(raw_groups) = flag_value(args, "--groups") else {
        eprintln!(
            "用法：workbuddy-switch quarantine-bodies --groups <组id,组id> [--execute] [--verify-hash] [--variant cn|ai] [--json]"
        );
        eprintln!("     不带 --execute 只预览；组 id 用 plan-quarantine 查。");
        eprintln!("     在客户端里操作时加 --close-client：脚本会先关客户端、搬完再尝试启动。");
        eprintln!("     ⚠ 客户端不会从云端拉回缺失正文：隔离后这些会话点开是空的。");
        std::process::exit(EXIT_VALIDATION);
    };
    let groups: Vec<String> = raw_groups
        .split(',')
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect();
    let paths = session::SessionPaths::for_variant(variant);

    if !execute {
        // 预览：复用只读计划，只把点名到的组挑出来展示。
        // limit 取 usize::MAX：否则组多时点名会被截断，误报成「未在计划中」。
        match storage_quarantine::plan_quarantine(&paths, variant, usize::MAX) {
            Ok(plan) => {
                let picked: Vec<&storage_quarantine::QuarantineCandidate> = plan
                    .candidates
                    .iter()
                    .filter(|item| groups.contains(&item.group_id))
                    .collect();
                let blocked: Vec<&storage_quarantine::BlockedGroup> = plan
                    .blocked
                    .iter()
                    .filter(|item| groups.contains(&item.group_id))
                    .collect();
                let total: u64 = picked.iter().map(|item| item.bytes).sum();
                if !execute && args.iter().any(|arg| arg == "--print-script") {
                    println!("#!/bin/sh");
                    println!("# 仅供审查：以下是隔离计划将搬走的正文（目标目录执行时才生成）");
                    println!("mkdir -p \"$QUARANTINE_DIR\"");
                    for item in &picked {
                        for path in &item.body_paths {
                            let name = std::path::Path::new(path)
                                .file_name()
                                .and_then(|value| value.to_str())
                                .unwrap_or("session.jsonl");
                            println!("mv -- {} \"$QUARANTINE_DIR/{}\"", shell_quote(path), name);
                        }
                    }
                    for item in &blocked {
                        println!(
                            "# 不建议隔离：{}（{}）",
                            truncate_label(&item.title, 30),
                            item.reason
                        );
                    }
                    return;
                }
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "dryRun": true,
                            "groups": groups,
                            "candidates": picked,
                            "blocked": blocked,
                            "bytes": total,
                        }))
                        .unwrap_or_default()
                    );
                    return;
                }
                println!("预览（未执行）：点名 {} 个组", groups.len());
                for item in &picked {
                    println!(
                        "  可隔离 {:>8.1} MB  {:>3} 成员  {}",
                        item.bytes as f64 / 1024.0 / 1024.0,
                        item.members,
                        truncate_label(&item.title, 36)
                    );
                }
                for item in &blocked {
                    println!(
                        "  ✗ 不建议：{}（{}）",
                        truncate_label(&item.title, 30),
                        item.reason
                    );
                }
                let unknown: Vec<&String> = groups
                    .iter()
                    .filter(|id| {
                        !plan.candidates.iter().any(|item| &item.group_id == *id)
                            && !plan.blocked.iter().any(|item| &item.group_id == *id)
                    })
                    .collect();
                for id in unknown {
                    println!("  ? 未在计划中：{id}（可能不是关联组，或没有正文）");
                }
                println!();
                println!(
                    "合计约 {:.2} GB。确认无误后加 --execute 才会真正搬动文件。",
                    total as f64 / 1024.0 / 1024.0 / 1024.0
                );
            }
            Err(error) => eprintln!("预览失败：{error}"),
        }
        return;
    }

    if close_client {
        println!("正在关闭客户端…（--close-client）");
        if let Err(error) = process::close_workbuddy(variant, 20) {
            eprintln!("关闭客户端失败：{error}；为避免读到半份正文，本次不执行");
            std::process::exit(EXIT_PERMISSION);
        }
    }
    let outcome_result = storage_quarantine::execute_quarantine(
        &paths,
        variant,
        &groups,
        process::is_workbuddy_running,
        verify_hash,
    );
    if close_client {
        // 无论成功失败都尝试把客户端拉起来：否则用户面对的是一个被关掉的应用。
        print!("正在重新启动客户端…");
        match process::launch_workbuddy(variant, None) {
            Ok(()) => println!("已启动"),
            Err(error) => println!("启动失败（可手动打开）：{error}"),
        }
    }
    match outcome_result {
        Ok(outcome) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_default()
                );
                return;
            }
            println!(
                "已隔离 {} 个文件（{:.2} GB），涉及 {} 个组",
                outcome.moved_files,
                outcome.bytes as f64 / 1024.0 / 1024.0 / 1024.0,
                outcome.groups
            );
            println!("隔离目录：{}", outcome.dir);
            println!("数据库备份：{}", outcome.db_backup);
            if verify_hash {
                println!("已记录内容哈希：恢复时会校验，内容被改过则拒绝放回原位");
            }
            println!();
            if outcome.client_started_during_run {
                eprintln!("⚠ 搬运期间客户端被启动：这会读到半份正文，请立刻按下面说明恢复");
            }
            println!("{}", outcome.advice);
        }
        Err(error) => {
            eprintln!("隔离未执行：{error}");
            std::process::exit(1);
        }
    }
}

/// 按 manifest 把隔离的正文搬回原位。
fn restore_quarantine(args: &[String]) {
    let Some(dir) = flag_value(args, "--dir") else {
        eprintln!("用法：workbuddy-switch restore-quarantine --dir <隔离目录> [--close-client]");
        eprintln!("     --close-client：先关客户端 → 搬回 → 尝试重新启动（与隔离同一防护）。");
        std::process::exit(EXIT_VALIDATION);
    };
    let variant = variant_arg(args);
    let close_client = args.iter().any(|arg| arg == "--close-client");
    let paths = session::SessionPaths::for_variant(variant);
    if close_client {
        println!("正在关闭客户端…（--close-client）");
        if let Err(error) = process::close_workbuddy(variant, 20) {
            eprintln!("关闭客户端失败：{error}；为避免客户端读到半份内容，本次不恢复");
            std::process::exit(EXIT_PERMISSION);
        }
    }
    let outcome_result = storage_quarantine::restore_quarantine(&paths, std::path::Path::new(&dir));
    if close_client {
        print!("正在重新启动客户端…");
        match process::launch_workbuddy(variant, None) {
            Ok(()) => println!("已启动"),
            Err(error) => println!("启动失败（可手动打开）：{error}"),
        }
    }
    match outcome_result {
        Ok(outcome) => {
            println!(
                "已恢复 {} 个文件（{:.2} GB）",
                outcome.restored_files,
                outcome.bytes as f64 / 1024.0 / 1024.0 / 1024.0
            );
            if outcome.skipped_existing > 0 {
                println!(
                    "跳过 {} 个：原位已有同名文件，未覆盖（请人工核对）",
                    outcome.skipped_existing
                );
            }
            if outcome.missing_files > 0 {
                println!(
                    "{} 个在隔离目录里找不到对应文件，未处理",
                    outcome.missing_files
                );
            }
            if outcome.corrupt_files > 0 {
                println!(
                    "⚠ {} 个内容哈希对不上，未放回原位（副本仍在隔离目录，请人工核对）",
                    outcome.corrupt_files
                );
            }
        }
        Err(error) => {
            eprintln!("恢复失败：{error}");
            std::process::exit(1);
        }
    }
}

/// 环境变量体检：只读列出各上限的原始值与实际生效值，指出被夹取/回落项。
fn env_check(args: &[String]) {
    let json = args.iter().any(|arg| arg == "--json");
    let report = env_check::check();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
        return;
    }
    println!("环境变量体检（只读）：");
    for entry in &report.entries {
        let raw = entry.raw.as_deref().unwrap_or("（未设置）");
        let flag = match entry.status {
            "invalid" => "✗ 未生效",
            "clamped" => "△ 已夹取",
            "applied" => "✓",
            _ => "·",
        };
        println!(
            "  {flag} {:40} 原始={:20} 生效={:12} {}",
            entry.name, raw, entry.effective, entry.note
        );
    }
    if report.warnings.is_empty() {
        println!();
        println!("没有需要处理的问题。");
    } else {
        println!();
        println!("需要处理：");
        for line in &report.warnings {
            println!("  - {line}");
        }
    }
}

/// 清理「不再被任何关联组引用」的配对基线（默认只统计；`--execute` 才搬走）。
/// B-16：把已删除状态显式传播到同组其他账号；默认只预览，`--execute --token` 才写。
fn propagate_delete(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let Some(group) = flag_value(args, "--group") else {
        eprintln!("用法：workbuddy-switch propagate-delete --group <组id> [--variant cn|ai] [--execute --token <预览token>] [--json]");
        eprintln!("     只写 sessions.deleted_at，不删正文；执行前会写可恢复清单。");
        std::process::exit(EXIT_VALIDATION);
    };
    let execute = args.iter().any(|arg| arg == "--execute");
    let result = if execute {
        let Some(token) = flag_value(args, "--token") else {
            eprintln!("--execute 必须带预览返回的 --token");
            std::process::exit(EXIT_VALIDATION);
        };
        delete_propagation::execute_delete_propagation(variant, &group, &token)
    } else {
        delete_propagation::preview_delete_propagation(variant, &group)
    };
    match result {
        Ok(value) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).unwrap_or_default()
                );
            } else {
                println!("{}", value["advice"].as_str().unwrap_or("完成"));
                if let Some(deleted) = value["deleted"].as_array() {
                    println!("已删除来源：{} 个", deleted.len());
                }
                if let Some(targets) = value["targets"].as_array() {
                    println!("待传播目标：{} 个", targets.len());
                }
                if let Some(token) = value["token"].as_str() {
                    println!("token: {token}");
                }
                if let Some(dir) = value["backupDir"].as_str() {
                    println!("备份清单：{dir}");
                }
            }
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(EXIT_VALIDATION);
        }
    }
}

fn restore_delete_propagation(args: &[String]) {
    let Some(dir) = flag_value(args, "--dir") else {
        eprintln!("用法：workbuddy-switch restore-delete-propagation --dir <备份目录>");
        std::process::exit(EXIT_VALIDATION);
    };
    match delete_propagation::restore_delete_propagation(std::path::Path::new(&dir)) {
        Ok(value) => println!(
            "已恢复 {} 个；跳过 {} 个（状态已变化）",
            value["restored"], value["skipped"]
        ),
        Err(error) => {
            eprintln!("恢复失败：{error}");
            std::process::exit(1);
        }
    }
}

fn prune_baselines(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let execute = args.iter().any(|arg| arg == "--execute");
    let paths = session::SessionPaths::for_variant(variant);
    match session_link::prune_orphan_baselines(&paths, execute) {
        Ok(outcome) => {
            if !execute && args.iter().any(|arg| arg == "--print-script") {
                println!("#!/bin/sh");
                println!("# 仅供审查：以下是孤立基线将搬到的目标（目录执行时才生成）");
                println!("mkdir -p \"$PRUNE_DIR\"");
                for path in &outcome.orphan_paths {
                    let name = std::path::Path::new(path)
                        .file_name()
                        .and_then(|value| value.to_str())
                        .unwrap_or("baseline.json");
                    println!("mv -- {} \"$PRUNE_DIR/{}\"", shell_quote(path), name);
                }
                println!(
                    "# 孤立 {} 个 / {:.1} MB；加 --execute 才会真的搬走。",
                    outcome.orphan_files,
                    outcome.orphan_bytes as f64 / 1024.0 / 1024.0
                );
                return;
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_default()
                );
                return;
            }
            println!(
                "基线快照：{} 个文件 / {:.1} MB（仍被引用 {} 个）",
                outcome.total_files,
                outcome.total_bytes as f64 / 1024.0 / 1024.0,
                outcome.referenced_files
            );
            println!(
                "孤立 {} 个 / {:.1} MB",
                outcome.orphan_files,
                outcome.orphan_bytes as f64 / 1024.0 / 1024.0
            );
            if let Some(dir) = outcome.pruned_dir.as_ref() {
                println!("已搬到：{dir}");
            }
            println!();
            println!("{}", outcome.advice);
        }
        Err(error) => eprintln!("基线清理未执行：{error}"),
    }
}

/// 采集「客户端当前登录账号」的整份快照（加密客户端切号的唯一基础）。
///
/// 抄的是同类项目的共同做法：**不解析令牌，整份文件搬**。采集不关闭客户端、
/// 不改任何客户端文件，只从登录态文件复制一份到 `~/.wb-switch/auth-snapshots/`。
fn capture_auth_snapshot(args: &[String]) {
    let variant = variant_arg(args);
    match auth_file::capture_auth_snapshot(variant) {
        Ok(Some(path)) => {
            println!("已采集当前账号快照：{}", path.display());
            if let Some(uid) = auth_file::current_account_uid(variant) {
                if let Some(name) = auth_file::nickname_from_skeleton(variant, &uid) {
                    println!("账号：{}（{}…）", name, mask_uid(&uid));
                }
            }
            println!("换到别的账号后，这份快照就能一键切回。");
        }
        Ok(None) => {
            println!("当前没有登录态文件（未登录）；请先在客户端登录一个账号再采集。");
        }
        Err(error) => eprintln!("采集失败：{error}"),
    }
}

/// 从历史备份回填快照（默认只预览，`--execute` 才写）。
///
/// 加密客户端上「每账号登录一次」是硬约束，但工具历次切号前的备份里就存着
/// 那些账号的登录态。能用的先回填，把需要人工登录的账号压到最少。
fn seed_snapshots(args: &[String]) {
    let variant = variant_arg(args);
    let execute = args.iter().any(|arg| arg == "--execute");
    let json = args.iter().any(|arg| arg == "--json");
    let report = auth_file::seed_snapshots_from_backups(variant, &config::backup_dir(), execute);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
        return;
    }
    println!(
        "历史备份回填（{}）：{} 份可回填，{} 个已有快照跳过，{} 份格式不可用{}",
        variant.as_str(),
        report.seeded,
        report.skipped_existing,
        report.unusable,
        if execute {
            ""
        } else {
            "（预览，未写入）"
        }
    );
    for item in report.items.iter().filter(|item| !item.skipped) {
        println!("  {}…  ← {}", mask_uid(&item.uid), item.note);
    }
    if !report.missing.is_empty() {
        println!();
        println!(
            "仍需登录一次的账号（{} 个）：{}",
            report.missing.len(),
            report
                .missing
                .iter()
                .map(|uid| mask_uid(uid))
                .collect::<Vec<_>>()
                .join("、")
        );
    } else {
        println!();
        println!("所有账号都已具备快照。");
    }
    if !execute && report.seeded > 0 {
        println!();
        println!("确认无误后加 --execute 写入：workbuddy-switch seed-snapshots --execute");
    }
}

/// 只读审计：每个账号「有没有快照、快照多旧、客户端是否已加密」。
///
/// 快照过期是这类工具最常见的坑：客户端轮换 refresh token 后，旧快照切过去会提示
/// 重新登录。这里把快照时间摊开，配合「切前自动保鲜」一起用。
fn auth_audit(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    // 审计前先保鲜，避免把刚过期的快照当可用。
    if let Err(error) = auth_file::refresh_current_snapshot() {
        eprintln!("[auth] 快照保鲜跳过：{error}");
    }
    let snapshots = auth_file::list_auth_snapshots(variant);
    let current_uid = auth_file::current_account_uid(variant);
    let encrypted = auth_file::client_uses_encrypted_auth(variant);
    let accounts = account::load_accounts();
    let same_variant: Vec<&serde_json::Value> = accounts
        .iter()
        .filter(|acc| account::variant_of(acc) == variant)
        .collect();
    let with_snapshot = same_variant
        .iter()
        .filter(|acc| {
            let uid = account::get_str(acc, "uid").unwrap_or_default();
            snapshots.iter().any(|snap| snap.uid == uid)
        })
        .count();

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "variant": variant.as_str(),
                "clientEncrypted": encrypted,
                "currentUid": current_uid.map(|uid| mask_uid(&uid)),
                "accounts": same_variant.len(),
                "accountsWithSnapshot": with_snapshot,
                "snapshots": snapshots.iter().map(|snap| json!({
                    "uid": mask_uid(&snap.uid),
                    "bytes": snap.bytes,
                    "modifiedAt": snap.modified_at,
                    "isCurrent": snap.is_current,
                })).collect::<Vec<_>>(),
            }))
            .unwrap_or_default()
        );
        return;
    }

    println!(
        "档位：{}（{}）",
        variant.as_str(),
        if encrypted {
            "客户端已加密登录态"
        } else {
            "客户端仍为明文登录态"
        }
    );
    if let Some(uid) = current_uid.as_deref() {
        let name = auth_file::nickname_from_skeleton(variant, uid)
            .unwrap_or_else(|| format!("{}…", mask_uid(uid)));
        println!("当前账号：{name}");
    }
    println!(
        "账号：{} 个，其中 {} 个已有快照",
        same_variant.len(),
        with_snapshot
    );
    if snapshots.is_empty() {
        println!();
        println!("还没有任何快照。先在客户端登录一个账号，然后运行：");
        println!("  workbuddy-switch capture-auth-snapshot");
        return;
    }
    println!();
    println!(
        "{:<12} {:>10} {:>16}  状态",
        "账号(uid)", "体积", "快照时间"
    );
    let now = config::now_ms();
    for snap in &snapshots {
        let age_days = if snap.modified_at > 0 {
            (now - snap.modified_at) / 86_400_000
        } else {
            0
        };
        println!(
            "{:<12} {:>10} {:>16}  {}{}",
            mask_uid(&snap.uid),
            format!("{} B", snap.bytes),
            config::local_minute(snap.modified_at).unwrap_or_else(|| "—".to_string()),
            if snap.is_current { "当前账号" } else { "" },
            // 超过 7 天的快照大概率已被轮换作废，明确标出来。
            if age_days > 7 {
                "（超过 7 天，可能已失效）"
            } else {
                ""
            },
        );
    }
    println!();
    println!("{}", auth_file::auth_snapshot_report(variant).advice);
    println!("提示：切号前会对当前账号自动保鲜；长期不用的账号切过去若提示重新登录，登录一次再采集即可。");
}

/// 只读隔离计划：按关联组列出体积与云端覆盖，供人工挑试点（不做任何改动）。
fn plan_quarantine(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let limit: usize = args
        .iter()
        .position(|arg| arg == "--limit")
        .and_then(|index| args.get(index + 1))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(15);
    let paths = session::SessionPaths::for_variant(variant);
    match storage_quarantine::plan_quarantine(&paths, variant, limit) {
        Ok(plan) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&plan).unwrap_or_default()
                );
                return;
            }
            let gb = |bytes: u64| bytes as f64 / 1024.0 / 1024.0 / 1024.0;
            let mb = |bytes: u64| bytes as f64 / 1024.0 / 1024.0;
            println!(
                "隔离计划（{}）：活跃成员正文 {:.2} GB，可候选 {:.2} GB / {} 组",
                plan.variant,
                gb(plan.total_bytes),
                gb(plan.candidate_total_bytes),
                plan.candidates.len()
            );
            if !plan.candidates.is_empty() {
                println!();
                println!(
                    "{:>10}  {:>4}  {:>8}  标题（组 id 前缀）",
                    "可释放MB", "成员", "云端"
                );
                for item in &plan.candidates {
                    println!(
                        "{:>10.1}  {:>4}  {:>8}  {}（{}…）",
                        mb(item.bytes),
                        item.members,
                        if item.all_cloud_backed {
                            "全有"
                        } else {
                            "缺"
                        },
                        truncate_label(&item.title, 36),
                        item.group_id.chars().take(8).collect::<String>(),
                    );
                }
            }
            if !plan.blocked.is_empty() {
                println!();
                println!("不建议隔离的组（含只在本地内容）：");
                for item in &plan.blocked {
                    println!(
                        "  {:>10.1} MB  {}：{}",
                        mb(item.bytes),
                        truncate_label(&item.title, 30),
                        item.reason
                    );
                }
            }
            println!();
            println!("{}", plan.advice);
            println!();
            println!("⚠ 重要：客户端**不会**从云端把缺失的正文拉回来（实测 2026-12-05：");
            println!("   workbuddy.db 无消息表，正文只存在于 jsonl；缺失检查只覆盖不含连字符的旧式 id）。");
            println!("   因此隔离后该账号下这些会话仍出现在列表里，但点开看不到内容。");
            println!("   只在「这些会话已经不需要再读」时才隔离，不要把它当成省空间手段。");
        }
        Err(error) => eprintln!("生成隔离计划失败：{error}"),
    }
}

/// 批量轻量接续：按收益排序，一批处理若干组（默认预算 5 GB 原件），一批一个可回滚目录。
fn trim_batch(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let execute = args.iter().any(|arg| arg == "--execute");
    let close_client = args.iter().any(|arg| arg == "--close-client");
    let turns: usize = flag_value(args, "--turns")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(3)
        .max(1);
    let budget_gb: f64 = flag_value(args, "--max-gb")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(5.0);
    let paths = session::SessionPaths::for_variant(variant);

    // 候选挑选收在 core：界面与 CLI 必须同一套口径，两边各写一份迟早对不上。
    let batch = match storage_trim::plan_trim_batch(
        &paths,
        variant,
        budget_gb,
        storage_trim::TrimPolicy {
            turns,
            max_lines: 0,
        },
    ) {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!("测算失败：{error}");
            std::process::exit(1);
        }
    };
    if batch.candidates.is_empty() {
        println!(
            "没有可处理的组（预算 {budget_gb} GB 内没有新候选；已处理 {} 组、分叉 {} 组、无需截断 {} 组、正在使用 {} 组、计划失败 {} 组）",
            batch.skipped_existing,
            batch.skipped_divergent,
            batch.skipped_nothing,
            batch.skipped_active,
            batch.skipped_others
        );
        return;
    }
    let picked: Vec<String> = batch
        .candidates
        .iter()
        .map(|item| item.group_id.clone())
        .collect();
    println!(
        "本批候选 {} 个组，原件合计 {:.1} GB（预算 {:.1} GB；预计释放 {:.1} GB；已跳过 {} 个已处理组、{} 个分叉组、{} 个无需截断组、{} 个正在使用组、{} 个计划失败组）",
        picked.len(),
        batch.picked_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
        budget_gb,
        batch.freed_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
        batch.skipped_existing,
        batch.skipped_divergent,
        batch.skipped_nothing,
        batch.skipped_active,
        batch.skipped_others
    );

    if !execute && args.iter().any(|arg| arg == "--print-script") {
        // 借 fclones 的「生成脚本 → 审查 → 执行」：把打算做的每一步打印成可审查的 fs 操作。
        // 注意这是**我们打算做的事**，不是客户端视角的真实效果；只用于审查。
        println!("#!/bin/sh");
        println!("# 仅供审查：以下是 trim 计划将执行的每一步（备份目录名在真正执行时才生成）");
        for item in &batch.candidates {
            match storage_trim::plan_trim(
                &paths,
                variant,
                &item.group_id,
                storage_trim::TrimPolicy {
                    turns,
                    max_lines: 0,
                },
            ) {
                Ok(plan) => {
                    println!(
                        "# 组 {} · {}",
                        plan.group_id,
                        truncate_label(&plan.title, 30)
                    );
                    for entry in &plan.entries {
                        if entry.kept_full {
                            println!("#   保留完整：{}", entry.path);
                            continue;
                        }
                        println!(
                            "#   备份并截断：{}（{:.1} MB）",
                            entry.path,
                            entry.before_bytes as f64 / 1024.0 / 1024.0
                        );
                    }
                }
                Err(error) => println!("# 组 {} 预览失败：{error}", item.group_id),
            }
        }
        println!();
        println!("上述内容只是计划，不会被执行；确认后加 --execute（会先备份再截断）。");
        return;
    }

    if !execute {
        for item in &batch.candidates {
            println!(
                "  {:>8.1} MB → 释放 {:>8.1} MB  {}（{}…）",
                item.before_bytes as f64 / 1024.0 / 1024.0,
                item.freed_bytes as f64 / 1024.0 / 1024.0,
                truncate_label(&item.title, 30),
                item.group_id.chars().take(8).collect::<String>()
            );
        }
        println!();
        println!("加 --execute 才会真正截断（先备份原件；一批一个可回滚目录）。");
        return;
    }

    if close_client {
        println!("正在关闭客户端…（--close-client）");
        if let Err(error) = process::close_workbuddy(variant, 20) {
            eprintln!("关闭客户端失败：{error}；本次不执行");
            std::process::exit(EXIT_PERMISSION);
        }
    }
    let result = storage_trim::execute_trim_batch(
        &paths,
        variant,
        &picked,
        storage_trim::TrimPolicy {
            turns,
            max_lines: 0,
        },
        process::is_workbuddy_running,
    );
    if close_client {
        print!("正在重新启动客户端…");
        match process::launch_workbuddy(variant, None) {
            Ok(()) => println!("已启动"),
            Err(error) => println!("启动失败（可手动打开）：{error}"),
        }
    }
    match result {
        Ok(outcome) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_default()
                );
                return;
            }
            println!(
                "本批完成：截断 {} 份，释放 {:.1} MB，跳过 {} 个组",
                outcome.trimmed,
                outcome.freed_bytes as f64 / 1024.0 / 1024.0,
                outcome.skipped_groups
            );
            for (group, note, count, freed) in &outcome.details {
                println!(
                    "  {}…  {} 份 / {:.1} MB  {}",
                    &group[..8.min(group.len())],
                    count,
                    *freed as f64 / 1024.0 / 1024.0,
                    note
                );
            }
            println!("批次目录：{}", outcome.dir);
            println!();
            println!("{}", outcome.advice);
        }
        Err(error) => {
            eprintln!("批量截断未执行：{error}");
            std::process::exit(1);
        }
    }
}

/// 只读：打印某关联组的成对同步判定（截断后会不会破坏关联同步，用这个看）。
fn link_verdict(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let Some(group) = flag_value(args, "--group") else {
        eprintln!("用法：workbuddy-switch link-verdict --group <组id> [--source <会话id前缀>] [--limit N] [--json]");
        eprintln!(
            "     每对都要把来源内容规范化一遍：完整份 900 MB 时很慢，抽查请用小成员作 --source。"
        );
        std::process::exit(EXIT_VALIDATION);
    };
    let paths = session::SessionPaths::for_variant(variant);
    let members = match session_link::load_store(&paths) {
        session_link::StoreState::Ready(store) => store
            .groups
            .iter()
            .find(|g| g.id == group)
            .map(|g| {
                g.members
                    .iter()
                    .filter(|m| m.state == session_link::MemberState::Active)
                    .map(|m| (m.member_id.clone(), m.session_id.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    if members.len() < 2 {
        eprintln!("该组活跃成员不足 2 个，无法成对判定");
        std::process::exit(1);
    }
    // 来源可选：默认第一个成员，但完整份可能 900 MB，抽查时用小成员当来源快得多。
    let source_index = flag_value(args, "--source")
        .and_then(|prefix| members.iter().position(|m| m.1.starts_with(&prefix)))
        .unwrap_or(0);
    let source = &members[source_index];
    // 每对都要把来源内容规范化一遍（完整份可能 900 MB），所以支持 --limit 抽查。
    let limit: usize = flag_value(args, "--limit")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(members.len() - 1);
    // 判定要对整份正文做规范化（实测约 30 MB/s）：900 MB 的完整份单份就要 20–30 秒。
    // 诊断只需要「成员之间是否一致」，默认跳过超大正文，需要时用 --include-big 显式打开。
    let include_big = args.iter().any(|arg| arg == "--include-big");
    let big_limit: u64 = 64 * 1024 * 1024;
    let mut rows = Vec::new();
    let mut skipped_big = 0usize;
    for (_index, target) in members
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != source_index)
        .take(limit)
    {
        if !include_big {
            let bytes = session::find_project_jsonl(&paths, &target.1)
                .and_then(|path| std::fs::metadata(path).ok())
                .map(|meta| meta.len())
                .unwrap_or(0);
            if bytes > big_limit {
                skipped_big += 1;
                continue;
            }
        }
        match session_groups::preview_pair(
            session_groups::SessionClient::Workbuddy,
            // WorkBuddy 走单一数据根，不接受档位筛选（传 Some 会被拒）。
            None,
            &group,
            &source.0,
            &target.0,
        ) {
            Ok(preview) => rows.push(json!({
                "source": source.1,
                "target": target.1,
                "verdict": preview.get("verdict").cloned().unwrap_or(json!(null)),
                "message": preview.get("message").cloned().unwrap_or(json!(null)),
            })),
            Err(error) => rows.push(json!({
                "source": source.1,
                "target": target.1,
                "error": error,
            })),
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_default()
        );
        return;
    }
    println!("成对同步判定（来源 {}… → 其余成员）", &source.1[..8]);
    for row in &rows {
        let verdict = row["verdict"].as_str().unwrap_or("-");
        let note = row["message"]
            .as_str()
            .or(row["error"].as_str())
            .unwrap_or("");
        let target = row["target"].as_str().unwrap_or("-");
        let head: String = target.chars().take(8).collect();
        println!(
            "  {head:<10} {verdict:<12} {}",
            note.chars().take(60).collect::<String>()
        );
    }
    if skipped_big > 0 {
        println!();
        println!(
            "已跳过 {skipped_big} 个超过 {} MB 的成员（规范化一份要几十秒）；加 --include-big 才比对",
            big_limit / 1024 / 1024
        );
    }
}

/// 轻量接续：把某组的冗余副本截为「最近 N 行」，保留 1 份完整。
///
/// 默认只预览；`--execute` 才动文件（先备份原件）。`--close-client` 用于就在客户端里操作时。
fn trim_group(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let execute = args.iter().any(|arg| arg == "--execute");
    let close_client = args.iter().any(|arg| arg == "--close-client");
    let turns: usize = flag_value(args, "--turns")
        .or_else(|| flag_value(args, "--keep-turns"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(3)
        .max(1);
    let max_lines: usize = flag_value(args, "--lines")
        .or_else(|| flag_value(args, "--keep-lines"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let policy = storage_trim::TrimPolicy { turns, max_lines };
    let restore_first = args.iter().any(|arg| arg == "--restore-first");
    let allow_divergent = args.iter().any(|arg| arg == "--allow-divergent");
    let Some(group) = flag_value(args, "--group") else {
        eprintln!("用法：workbuddy-switch trim-group --group <组id> [--turns 3] [--lines N] [--restore-first] [--execute] [--close-client] [--json]");
        eprintln!("     不带 --execute 只预览；组 id 用 plan-quarantine / plan-dedupe 查。");
        eprintln!(
            "     ⚠ 截断后那些账号看不到更早内容（仍可继续对话）；原件会先备份到 trim-backups/。"
        );
        std::process::exit(EXIT_VALIDATION);
    };
    let paths = session::SessionPaths::for_variant(variant);

    if !execute {
        match storage_trim::plan_trim(&paths, variant, &group, policy) {
            Ok(plan) => {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&plan).unwrap_or_default()
                    );
                    return;
                }
                println!("截断预览（{}）：{}", plan.title, plan.group_id);
                println!(
                    "  成员 {} 个，保留最新 1 份完整，其余截为最近 {} 轮用户消息{}",
                    plan.members,
                    plan.keep_lines,
                    if plan.max_lines > 0 {
                        format!("（最多 {} 行）", plan.max_lines)
                    } else {
                        String::new()
                    }
                );
                println!(
                    "  {:.1} MB → {:.1} MB，可释放 {:.1} MB（{} 份要截）",
                    plan.before_bytes as f64 / 1024.0 / 1024.0,
                    plan.after_bytes as f64 / 1024.0 / 1024.0,
                    plan.freed_bytes as f64 / 1024.0 / 1024.0,
                    plan.to_trim
                );
                println!();
                println!("{:>10} {:>10}  处理", "原MB", "截后MB");
                for entry in &plan.entries {
                    let tag = if entry.kept_full {
                        "保留完整".to_string()
                    } else if let Some(reason) = entry.skipped.as_deref() {
                        format!("跳过：{reason}")
                    } else {
                        "截断".to_string()
                    };
                    println!(
                        "{:>10.1} {:>10.1}  {}（{}…）",
                        entry.before_bytes as f64 / 1024.0 / 1024.0,
                        entry.after_bytes as f64 / 1024.0 / 1024.0,
                        tag,
                        entry.session_id.chars().take(8).collect::<String>()
                    );
                }
                if let Some(hint) = plan.divergent_hint.as_deref() {
                    println!();
                    println!("⚠ 疑似分叉组：{hint}");
                }
                println!();
                println!("{}", plan.advice);
                if restore_first {
                    println!();
                    println!("※ 上面是**当前状态**的预览。加 --execute 时会先回滚上一批截断，");
                    println!("  再按新策略重切（复用同一备份目录，回滚始终指向真原件）。");
                }
            }
            Err(error) => eprintln!("预览失败：{error}"),
        }
        return;
    }

    if close_client {
        println!("正在关闭客户端…（--close-client）");
        if let Err(error) = process::close_workbuddy(variant, 20) {
            eprintln!("关闭客户端失败：{error}；为避免读写冲突，本次不执行");
            std::process::exit(EXIT_PERMISSION);
        }
    }
    // 先回滚原件，再按新策略重切；并**复用同一个备份目录**，
    // 保证「一个组只有一份真原件备份」——否则回滚会指向上一轮的截断态，拿不回原件。
    let mut reuse_dir: Option<std::path::PathBuf> = None;
    if restore_first {
        match storage_trim::latest_backup_for_group(&paths, &group) {
            Some(dir) => match storage_trim::restore_trim(&paths, &dir) {
                Ok(outcome) => {
                    println!(
                        "先回滚上一批截断：恢复 {} 份（哈希不符未覆盖 {} 份）",
                        outcome.restored, outcome.changed_on_disk
                    );
                    if outcome.changed_on_disk > 0 {
                        eprintln!(
                            "有 {} 份在截断后被继续写过，未覆盖；为避免混淆，本次不重新截断",
                            outcome.changed_on_disk
                        );
                        std::process::exit(1);
                    }
                    reuse_dir = Some(dir);
                }
                Err(error) => {
                    eprintln!("回滚失败，未继续截断：{error}");
                    std::process::exit(1);
                }
            },
            None => println!("没有找到该组的截断备份，直接重新截断"),
        }
    }
    let result = storage_trim::execute_trim_into(
        &paths,
        variant,
        &group,
        policy,
        process::is_workbuddy_running,
        reuse_dir.as_deref(),
        allow_divergent,
    );
    if close_client {
        print!("正在重新启动客户端…");
        match process::launch_workbuddy(variant, None) {
            Ok(()) => println!("已启动"),
            Err(error) => println!("启动失败（可手动打开）：{error}"),
        }
    }
    match result {
        Ok(outcome) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_default()
                );
                return;
            }
            println!(
                "已截断 {} 份，释放 {:.1} MB；保留 {} 份完整，跳过 {} 份",
                outcome.trimmed,
                outcome.freed_bytes as f64 / 1024.0 / 1024.0,
                outcome.kept_full,
                outcome.skipped
            );
            println!("备份目录：{}", outcome.dir);
            println!();
            println!("{}", outcome.advice);
        }
        Err(error) => {
            eprintln!("截断未执行：{error}");
            std::process::exit(1);
        }
    }
}

/// 回滚截断：仅当正文仍是「截断后的样子」时才覆盖，避免冲掉之后的新对话。
fn restore_trim(args: &[String]) {
    let Some(dir) = flag_value(args, "--dir") else {
        eprintln!("用法：workbuddy-switch restore-trim --dir <备份目录>");
        std::process::exit(EXIT_VALIDATION);
    };
    let variant = variant_arg(args);
    let paths = session::SessionPaths::for_variant(variant);
    match storage_trim::restore_trim(&paths, std::path::Path::new(&dir)) {
        Ok(outcome) => {
            println!("已恢复 {} 份原件", outcome.restored);
            if outcome.changed_on_disk > 0 {
                println!(
                    "{} 份在截断后又被继续对话写过，**未覆盖**（否则会冲掉新消息）；请人工处理",
                    outcome.changed_on_disk
                );
            }
            if outcome.missing_backup > 0 {
                println!("{} 份在备份目录里找不到原件", outcome.missing_backup);
            }
        }
        Err(error) => {
            eprintln!("恢复失败：{error}");
            std::process::exit(1);
        }
    }
}

/// 修复旧 trim 留下的失效配对基线：只改关联表，不碰正文。
fn trim_reset_baselines(args: &[String]) {
    let Some(dir) = flag_value(args, "--dir") else {
        eprintln!("用法：workbuddy-switch trim-reset-baselines --dir <trim 批次目录> --execute");
        std::process::exit(EXIT_VALIDATION);
    };
    if !args.iter().any(|arg| arg == "--execute") {
        println!("只读预览：加 --execute 才会清除涉及已截断成员的配对基线。");
        return;
    }
    let variant = variant_arg(args);
    let paths = session::SessionPaths::for_variant(variant);
    match storage_trim::reset_trimmed_baselines_for_dir(&paths, std::path::Path::new(&dir)) {
        Ok(reset) => println!("已清除 {reset} 条受影响的同步基线；正文未改动。"),
        Err(error) => {
            eprintln!("清理基线失败：{error}");
            std::process::exit(1);
        }
    }
}

/// 补齐：只把「已经复制出来的副本」截尾 + 落简报（不重新复制）。
///
/// 为什么需要：实测复制成功但截尾失败（副本落在另一个档位的数据根），
/// 重新跑 handoff-copy 会因「已存在等价副本」而拿不到新 id。这个命令专门补这一步。
fn shape_handoff(args: &[String]) {
    let json = args.iter().any(|arg| arg == "--json");
    let turns: usize = flag_value(args, "--turns")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(3);
    let (Some(copy_arg), Some(source_arg)) = (
        flag_value(args, "--session"),
        flag_value(args, "--brief-from"),
    ) else {
        eprintln!("用法：workbuddy-switch shape-handoff --session <副本id前缀> --brief-from <源会话id前缀>");
        eprintln!("     [--turns 3] [--variant cn|ai]   # --variant 指副本所在档位");
        std::process::exit(EXIT_VALIDATION);
    };
    let variant = variant_arg(args);
    let paths = session::SessionPaths::for_variant(variant);
    let brief = match session_handoff::build_brief(
        &paths_source_for(args, source_arg.as_str()),
        &source_arg,
        turns,
    ) {
        Ok(brief) => brief,
        Err(error) => {
            eprintln!("生成交接简报失败：{error}");
            std::process::exit(1);
        }
    };
    let copy_id = match session_handoff::resolve_session_id(&paths, &copy_arg) {
        Ok(id) => id,
        Err(error) => {
            eprintln!("定位副本失败：{error}");
            std::process::exit(1);
        }
    };
    match session_handoff::shape_continuation(
        &paths,
        &copy_id,
        storage_trim::TrimPolicy {
            turns,
            max_lines: 0,
        },
        &brief,
    ) {
        Ok(shape) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&shape).unwrap_or_default()
                );
                return;
            }
            println!("已补齐接续副本：{}…", &shape.session_id[..8]);
            println!(
                "   正文 {:.2} MB → {:.2} MB",
                shape.before_bytes as f64 / 1024.0 / 1024.0,
                shape.after_bytes as f64 / 1024.0 / 1024.0
            );
            println!("   简报：{}", shape.brief_path);
        }
        Err(error) => {
            eprintln!("补齐失败：{error}");
            std::process::exit(1);
        }
    }
}

/// 简报的来源会话总在国内版数据根（工作副本都在那边）。
fn paths_source_for(_args: &[String], _source: &str) -> session::SessionPaths {
    session::SessionPaths::for_variant(wb_switch_core::modules::variant::WbVariant::Cn)
}

/// 「简报 + 尾部」接续副本：默认只预览；`--execute` 才真的在目标账号生成副本。
fn handoff_copy(args: &[String]) {
    let variant = variant_arg(args);
    let execute = args.iter().any(|arg| arg == "--execute");
    let turns: usize = flag_value(args, "--turns")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(3);
    let (Some(session_arg), Some(to_arg)) =
        (flag_value(args, "--session"), flag_value(args, "--to"))
    else {
        eprintln!(
            "用法：workbuddy-switch handoff-copy --session <会话id前缀> --to <目标账号uid前缀>"
        );
        eprintln!("     [--turns 3] [--execute]");
        eprintln!("     默认只预览（算体积 + 生成交接简报），加 --execute 才在目标账号生成副本。");
        std::process::exit(EXIT_VALIDATION);
    };
    let paths = session::SessionPaths::for_variant(variant);

    // 源账号与唯一会话 id：复用迁移审计（它已校验前缀唯一并给出 owner uid）。
    let audit = match session::move_owner::audit_migration(&paths, variant, &session_arg) {
        Ok(audit) => audit,
        Err(error) => {
            eprintln!("定位会话失败：{error}");
            std::process::exit(1);
        }
    };
    let source_uid = audit.owner_uid.clone();
    let accounts = account::load_accounts_at(&account::accounts_file_in(&paths.store_root));
    // uid 是账号 JSON 里的 `uid` 字段（工具内唯一身份）。
    let uid_of = |acc: &serde_json::Value| account::get_str(acc, "uid").unwrap_or_default();
    let find = |prefix: &str| {
        accounts
            .iter()
            .find(|acc| uid_of(acc).starts_with(prefix))
            .cloned()
    };
    let Some(source_acc) = find(&source_uid) else {
        eprintln!(
            "源账号 {}… 不在本机账号库",
            &source_uid[..8.min(source_uid.len())]
        );
        std::process::exit(1);
    };
    let Some(target_acc) = find(&to_arg) else {
        eprintln!("目标账号 {to_arg}… 不在本机账号库");
        std::process::exit(1);
    };
    let target_uid = uid_of(&target_acc);
    if target_uid == source_uid {
        eprintln!("目标账号与源账号相同");
        std::process::exit(1);
    }

    // 1) 先出简报（只读）。
    let brief = match session_handoff::build_brief(&paths, &session_arg, turns) {
        Ok(brief) => brief,
        Err(error) => {
            eprintln!("生成交接简报失败：{error}");
            std::process::exit(1);
        }
    };
    println!(
        "接续副本计划：{}… → {}",
        &brief.session_id[..8],
        &target_uid[..8]
    );
    println!("  原标题: {}", brief.title);
    println!("  正文只留最近 {} 轮用户消息", brief.turns);
    println!();
    println!("--- 交接简报（会保存为独立文件，可粘到新会话首条消息）---");
    println!("{}", brief.markdown);
    println!("-------------------------------------------------------------");
    if !execute {
        println!();
        println!("加 --execute 才会真的在目标账号生成接续副本（先复制、再截尾、并落简报文件）。");
        return;
    }

    // 2) 前置检查：目标账号是否已有一段等价对话并登记在别的组（那样必然被存储校验拒绝）。
    let target_variant_for_check = account::variant_of(&target_acc);
    let target_paths_for_check = session::SessionPaths::for_variant(target_variant_for_check);
    match session_handoff::precheck_target(
        &paths,
        &target_paths_for_check,
        &brief.session_id,
        &target_uid,
    ) {
        Ok(Some(conflict)) => {
            eprintln!(
                "❌ {}…",
                &conflict.target_session_id[..8.min(conflict.target_session_id.len())]
            );
            eprintln!("   {}", conflict.advice);
            std::process::exit(1);
        }
        Ok(None) => {}
        Err(error) => eprintln!("⚠ 前置检查未完成（继续尝试）：{error}"),
    }

    // 目标账号可能是另一档位（实测踩过：目标竟然是国家版之外的 Ai 档，副本落在
    // `~/.workbuddy-ai/projects/`，而截尾还在国内版数据根里找）。所以后面所有
    // 「读副本 / 写关联」都必须用**目标账号档位**的路径，而不是命令行 --variant。
    let target_variant = account::variant_of(&target_acc);
    let target_paths = session::SessionPaths::for_variant(target_variant);
    if target_variant != variant {
        println!(
            "  注意：目标账号属于 {} 档，副本会落在该档位的数据根",
            target_variant.as_str()
        );
    }

    // 3) 用既有跨账号复制路径生成副本（已验证的流程，含 DB 备份与失败回滚）。
    let report = match session::copy_sessions_cross(
        &source_acc,
        &target_acc,
        std::slice::from_ref(&brief.session_id),
    ) {
        Ok(report) => report,
        Err(error) => {
            if error.contains("同时属于多个同步组") {
                eprintln!("复制被拒：目标账号已有一段等价对话，且已登记在另一个关联组。");
                eprintln!(
                    "  同一个会话不能同时属于两个组；请先合并/解除其中一个组，或换目标账号。"
                );
            } else {
                eprintln!("复制失败（未做任何截断）：{error}");
            }
            std::process::exit(1);
        }
    };
    let new_id = report
        .get("copied")
        .and_then(|v| v.as_array())
        .and_then(|items| items.first())
        .and_then(|item| item.get("newId"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let Some(new_id) = new_id else {
        eprintln!("复制没有产生新会话（可能已存在等价副本）。原始响应：");
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
        std::process::exit(1);
    };

    // 4) 截尾 + 落简报。
    let shape = match session_handoff::shape_continuation(
        &target_paths,
        &new_id,
        storage_trim::TrimPolicy {
            turns,
            max_lines: 0,
        },
        &brief,
    ) {
        Ok(shape) => shape,
        Err(error) => {
            eprintln!("副本已生成（{new_id}）但截尾失败：{error}");
            eprintln!("该副本仍是完整正文，可手动处理或删除。");
            std::process::exit(1);
        }
    };
    // 5) 关联登记不用我们做：复制路径的 `commit_links` 已按成员口径写入关联存储。

    println!();
    println!("✅ 已在目标账号生成接续副本：{}…", &shape.session_id[..8]);
    println!(
        "   正文 {:.1} MB → {:.2} MB；简报：{}",
        shape.before_bytes as f64 / 1024.0 / 1024.0,
        shape.after_bytes as f64 / 1024.0 / 1024.0,
        shape.brief_path
    );
    println!("   下一步：在该会话里把简报粘成第一条消息，再继续对话。");
}

/// 只读：迁移（零拷贝换归属）到底可行到什么程度。
///
/// 不给 `--session` 时输出全库统计；给了就审这一个会话，逐条列出拦截原因。
fn audit_migration(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let paths = session::SessionPaths::for_variant(variant);
    match flag_value(args, "--session") {
        Some(prefix) => match session::move_owner::audit_migration(&paths, variant, &prefix) {
            Ok(audit) => {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&audit).unwrap_or_default()
                    );
                    return;
                }
                println!(
                    "迁移审计（{}）：{}…",
                    variant.as_str(),
                    audit.session_id.chars().take(8).collect::<String>()
                );
                println!("  标题: {}", truncate_label(&audit.title, 40));
                println!(
                    "  归属: {}…  正文 {:.1} MB（正文不按账号分目录）",
                    audit.owner_uid.chars().take(8).collect::<String>(),
                    audit.body_bytes as f64 / 1024.0 / 1024.0
                );
                println!(
                    "  云端映射: {}",
                    if audit.has_mapping { "有" } else { "无" }
                );
                match audit.group_id.as_deref() {
                    Some(group) => println!(
                        "  关联组: {}…（{} 个活跃副本）",
                        &group[..8.min(group.len())],
                        audit.group_members
                    ),
                    None => println!("  关联组: 不在任何组里"),
                }
                println!();
                if audit.migratable {
                    println!("✅ 现在可以迁移（一条 UPDATE，零拷贝、零上下文损失）");
                } else {
                    println!("❌ 不能迁移：");
                    for reason in &audit.blockers {
                        println!("   - {reason}");
                    }
                }
            }
            Err(error) => {
                eprintln!("审计失败：{error}");
                std::process::exit(1);
            }
        },
        None => match session::move_owner::audit_migration_summary(&paths, variant) {
            Ok(summary) => {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&summary).unwrap_or_default()
                    );
                    return;
                }
                println!("迁移可行性全库统计（{}）", variant.as_str());
                println!(
                    "  会话总数 {}，有云端映射 {}",
                    summary.sessions, summary.mapped
                );
                println!("  两条守卫都拦:      {}", summary.blocked_both);
                println!("  只被云端映射拦:    {}", summary.blocked_mapping_only);
                println!("  只被关联组拦:      {}", summary.blocked_group_only);
                println!("  两条都不拦（可迁移）: {}", summary.migratable);
                println!();
                println!("{}", summary.advice);
            }
            Err(error) => {
                eprintln!("统计失败：{error}");
                std::process::exit(1);
            }
        },
    }
}

/// 只读：换账号继续同一段对话时，「接续副本」要多大（完整 vs 最近 N 轮）。
fn plan_handoff(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let turns: usize = flag_value(args, "--turns")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(3);
    let Some(session) = flag_value(args, "--session") else {
        eprintln!(
            "用法：workbuddy-switch plan-handoff --session <会话id前缀> [--turns 3] [--json]"
        );
        eprintln!("     只读：算「接续副本」体积；不会复制任何数据。");
        std::process::exit(EXIT_VALIDATION);
    };
    let paths = session::SessionPaths::for_variant(variant);
    match session_handoff::plan_handoff(&paths, &session, turns) {
        Ok(plan) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&plan).unwrap_or_default()
                );
                return;
            }
            println!(
                "接续测算（{}）：{}…",
                variant.as_str(),
                plan.session_id.chars().take(8).collect::<String>()
            );
            println!(
                "  完整正文 {:.1} MB → 只带最近 {} 轮 {:.2} MB（{:.1}%）",
                plan.full_bytes as f64 / 1024.0 / 1024.0,
                plan.turns,
                plan.tail_bytes as f64 / 1024.0 / 1024.0,
                plan.ratio * 100.0
            );
            println!("  该会话在 {} 个账号有副本", plan.members);
            println!();
            println!("{}", plan.advice);
            println!();
            println!("注意：截断会让新账号看不到更早的对话内容与早期约定；要保住关键约束请用「简报 + 尾部」而不是纯截断。");
        }
        Err(error) => {
            eprintln!("测算失败：{error}");
            std::process::exit(1);
        }
    }
}

/// 清理 `workspace/sessions/` 的旧提交快照（移入工具回收站，可搬回）。
fn prune_workspace(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let execute = args.iter().any(|arg| arg == "--execute");
    let include_active = args.iter().any(|arg| arg == "--include-active");
    let keep_last: usize = flag_value(args, "--keep-last")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(1);
    let min_idle_hours: u64 = flag_value(args, "--min-idle-hours")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1);
    let paths = session::SessionPaths::for_variant(variant);
    let plan =
        storage_workspace::plan_prune_workspace(&paths, keep_last, min_idle_hours, include_active);
    if !execute {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&plan).unwrap_or_default()
            );
            return;
        }
        println!(
            "工作区快照清理预览（{}）：保留每会话最近 {} 个提交",
            variant.as_str(),
            plan.keep_last
        );
        println!(
            "  可清理 {} 个会话 / {} 个提交 / {:.2} GB；跳过 {} 个活动会话",
            plan.items.len(),
            plan.items.iter().map(|i| i.commits.len()).sum::<usize>(),
            plan.total_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
            plan.skipped_active
        );
        for item in plan.items.iter().take(8) {
            println!(
                "  {:>9.1} MB  {}…  提交 {}",
                item.bytes as f64 / 1024.0 / 1024.0,
                item.session_id.chars().take(8).collect::<String>(),
                item.commits.join(",")
            );
        }
        println!();
        println!("{}", plan.advice);
        println!("加 --execute 才会真的移动；正在跑的会话需 --include-active 才纳入。");
        return;
    }
    match storage_workspace::execute_prune_workspace(&paths, &plan) {
        Ok(outcome) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_default()
                );
                return;
            }
            println!(
                "已清理 {} 个会话 / {} 个提交 / {:.2} GB",
                outcome.sessions,
                outcome.commits,
                outcome.moved_bytes as f64 / 1024.0 / 1024.0 / 1024.0
            );
            println!("回收站目录：{}", outcome.trash_dir);
            println!();
            println!("{}", outcome.advice);
        }
        Err(error) => {
            eprintln!("清理未执行：{error}");
            std::process::exit(1);
        }
    }
}

/// 只读：客户端 `workspace/sessions/` 占用审计（长对话的逐提交快照常是第二大户）。
fn audit_workspace(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let paths = session::SessionPaths::for_variant(variant);
    let audit = storage_workspace::audit_workspace(&paths);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&audit).unwrap_or_default()
        );
        return;
    }
    println!("工作区快照审计（{}）", variant.as_str());
    println!("  根目录: {}", audit.root);
    println!(
        "  {} 个会话 / {:.2} GB / {} 个文件",
        audit.sessions,
        audit.total_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
        audit.total_files
    );
    if audit.active_sessions > 0 {
        println!(
            "  近 1 小时内仍在写: {} 个 / {:.2} GB（当前会话，不要动）",
            audit.active_sessions,
            audit.active_bytes as f64 / 1024.0 / 1024.0 / 1024.0
        );
    }
    println!();
    println!(
        "{:>9} {:>7} {:>6} {:>7}  会话",
        "MB", "文件", "提交", "闲置h"
    );
    for item in &audit.top {
        println!(
            "{:>9.1} {:>7} {:>6} {:>7}  {}…",
            item.bytes as f64 / 1024.0 / 1024.0,
            item.files,
            item.commits,
            item.idle_hours,
            item.session_id.chars().take(8).collect::<String>()
        );
    }
    println!();
    println!("{}", audit.advice);
}

/// 只读测算「同组只留 N 份」能省多少：不删、不搬，只给数字。
///
/// 为什么需要它：「搬走正文等云端回填」已被实测否证，剩下唯一能真腾空间的做法是
/// **主动放弃副本**。那是个口径决策，决策前先得知道「留 1 份能省多少、留 2 份能省多少」。
fn plan_dedupe(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let keep: usize = flag_value(args, "--keep")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .max(1);
    let paths = session::SessionPaths::for_variant(variant);
    match storage_dedupe::plan_dedupe(&paths, variant, keep) {
        Ok(plan) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&plan).unwrap_or_default()
                );
                return;
            }
            println!(
                "去重测算（{}）：每组保留 {} 份，{} 个组",
                plan.variant, plan.keep_per_group, plan.groups
            );
            println!(
                "  现有 {:.2} GB → 保留 {:.2} GB，**可释放 {:.2} GB**",
                plan.total_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
                (plan.total_bytes - plan.freed_bytes) as f64 / 1024.0 / 1024.0 / 1024.0,
                plan.freed_bytes as f64 / 1024.0 / 1024.0 / 1024.0
            );
            if plan.missing_bodies > 0 {
                println!("  另有 {} 个成员缺正文，未计入", plan.missing_bodies);
            }
            println!();
            println!(
                "{:>9} {:>4} {:>9}  建议保留",
                "可释放MB", "成员", "组合计MB"
            );
            for item in plan.plans.iter().take(15) {
                let keeper = item
                    .entries
                    .iter()
                    .find(|entry| entry.keep)
                    .map(|entry| entry.session_id.chars().take(8).collect::<String>())
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    "{:>9.1} {:>4} {:>9.1}  {}（{}…）",
                    item.freed_bytes as f64 / 1024.0 / 1024.0,
                    item.members,
                    item.total_bytes as f64 / 1024.0 / 1024.0,
                    truncate_label(&item.title, 32),
                    keeper
                );
            }
            if plan.plans.len() > 15 {
                println!("  …另有 {} 个组未列出", plan.plans.len() - 15);
            }
            println!();
            println!("{}", plan.advice);
        }
        Err(error) => eprintln!("测算未执行：{error}"),
    }
}

/// 取 `--flag value` 或 `--flag=value` 的值。
fn flag_value(args: &[String], name: &str) -> Option<String> {
    let with_eq = format!("{name}=");
    args.iter()
        .enumerate()
        .find_map(|(index, arg)| {
            if let Some(value) = arg.strip_prefix(&with_eq) {
                return Some(value.trim().to_string());
            }
            arg.eq(name)
                .then(|| args.get(index + 1).map(|value| value.trim().to_string()))
                .flatten()
        })
        .filter(|value| !value.is_empty())
}

/// 把会话归属改到另一个账号（零拷贝，不产生正文副本）。
///
/// `--to` 既接受账号库里的账号 id，也接受 uid（两者都便于从界面/脚本取值）。
/// 拒绝条件由 core 统一给出：同账号、会话不存在、不属于来源账号、已删除、
/// 已有关联组、已登记云端映射 —— 任一命中都不写入，原样打印原因。
/// 整账号迁移：把某账号的全部会话与账号级资产改到另一个账号（默认只预览）。
fn move_account(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let execute = args.iter().any(|arg| arg == "--execute");
    let close_client = args.iter().any(|arg| arg == "--close-client");
    let Some(from) = flag_value(args, "--from") else {
        eprintln!(
            "用法：move-account --from <源 uid> --to <目标 uid> [--execute] [--close-client]"
        );
        std::process::exit(1);
    };
    let Some(to) = flag_value(args, "--to") else {
        eprintln!("缺少 --to <目标 uid>");
        std::process::exit(1);
    };
    if from == to {
        eprintln!("源与目标相同，无需迁移");
        std::process::exit(1);
    }
    let paths = session::SessionPaths::for_variant(variant);

    if !execute {
        let preview = match session::move_owner::preview_account_move(&paths, &from) {
            Ok(preview) => preview,
            Err(error) => {
                eprintln!("预览失败：{error}");
                std::process::exit(1);
            }
        };
        let show = |value: Option<usize>| {
            value
                .map(|n| n.to_string())
                .unwrap_or_else(|| "（表不存在）".to_string())
        };
        println!("整账号迁移预览：{from} → {to}");
        println!(
            "  会话 {}｜定时任务 {}｜投递记录 {}｜记忆 {}｜空间 {}",
            show(preview.sessions),
            show(preview.automations),
            show(preview.automation_outbox),
            show(preview.memory),
            show(preview.spaces),
        );
        println!();
        println!("这是「把整个账号挪走」，不只是搬对话：定时任务、投递记录、空间归属都会跟随。");
        println!("加 --execute 才会写库（写前整库备份）；迁移不可逆，但可从备份目录回滚。");
        return;
    }

    println!(
        "注意：定时任务（automations）与投递记录会**跟随**迁移到目标账号，目标账号会开始执行它们。"
    );
    if close_client {
        println!("正在关闭客户端…（--close-client）");
        if let Err(error) = process::close_workbuddy(variant, 30) {
            eprintln!("关闭客户端失败：{error}；本次不执行");
            std::process::exit(EXIT_PERMISSION);
        }
    }
    let result = session::move_owner::move_account_ownership(
        &paths,
        variant,
        &from,
        &to,
        process::is_workbuddy_running,
    );
    if close_client {
        print!("正在重新启动客户端…");
        match process::launch_workbuddy(variant, None) {
            Ok(()) => println!("已启动"),
            Err(error) => println!("启动失败（可手动打开）：{error}"),
        }
    }
    match result {
        Ok(outcome) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_default()
                );
                return;
            }
            println!(
                "已迁移：会话 {} 条｜定时任务 {}｜投递记录 {}｜记忆 {}｜空间 {}",
                outcome.sessions,
                outcome
                    .automations
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "—".into()),
                outcome
                    .automation_outbox
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "—".into()),
                outcome
                    .memory
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "—".into()),
                outcome
                    .spaces
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "—".into()),
            );
            println!("整库备份：{}", outcome.db_backup);
            println!("重启客户端后生效。");
        }
        Err(error) => {
            eprintln!("整账号迁移未完成：{error}");
            std::process::exit(1);
        }
    }
}

/// 结构契约自检：断言我们依赖的表/列还在（只读，退出码 2 表示有阻断项）。
fn contract_check(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let paths = session::SessionPaths::for_variant(variant);
    let report = contract::check_contract(&paths, variant);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
    } else {
        println!("结构契约自检（{}）", report.variant);
        for item in &report.items {
            let mark = match item.status {
                "ok" => "OK  ",
                "skip" => "跳过",
                _ => "缺失",
            };
            println!("  [{mark}] {:<28} {}", item.name, item.detail);
        }
        if report.blocking.is_empty() {
            println!("\n依赖的结构都在。");
        } else {
            println!("\n有 {} 项阻断（写入路径会出错）：", report.blocking.len());
            for line in &report.blocking {
                println!("  - {line}");
            }
        }
    }
    if !report.blocking.is_empty() {
        std::process::exit(EXIT_VALIDATION);
    }
}

/// 释放已删除会话的正文：搬进工具备份目录（默认只预览；不改数据库、不物理删除）。
fn purge_deleted(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let execute = args.iter().any(|arg| arg == "--execute");
    let paths = session::SessionPaths::for_variant(variant);

    let plan = match session_recover::plan_recover(&paths, variant) {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!("列出可释放会话失败：{error}");
            std::process::exit(1);
        }
    };
    if !execute {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&plan).unwrap_or_default()
            );
            return;
        }
        println!(
            "可释放 {} 个已删除会话的正文，合计 {:.2} GB（另有 {} 个空壳无正文）",
            plan.sessions.len(),
            plan.body_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
            plan.missing_body
        );
        println!();
        println!("{}", plan.advice);
        println!();
        println!("加 --execute 才会搬走正文（**只搬家、不删除**，改完可再确认删除备份目录）。");
        return;
    }
    let ids: Vec<String> = plan
        .sessions
        .iter()
        .map(|item| item.session_id.clone())
        .collect();
    if process::is_workbuddy_running(variant) {
        // 不阻断（这些会话已删除、客户端不会打开它们），但用户应当知道风险。
        println!(
            "⚠ 客户端正在运行：建议退出后再释放（运行中若有句柄占用会整体跳过，不会丢数据）。"
        );
    }
    match session_recover::execute_purge(&paths, variant, &ids) {
        Ok(outcome) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_default()
                );
                return;
            }
            println!(
                "已搬走 {} 份正文（{:.2} GB），跳过 {} 个",
                outcome.moved,
                outcome.bytes as f64 / 1024.0 / 1024.0 / 1024.0,
                outcome.skipped
            );
            println!("备份目录：{}", outcome.dir);
            println!();
            println!("{}", outcome.advice);
        }
        Err(error) => {
            eprintln!("释放未执行：{error}");
            std::process::exit(1);
        }
    }
}

/// 恢复已删除会话：清掉 `deleted_at` 让会话回到侧边栏（默认只预览）。
fn restore_deleted(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let execute = args.iter().any(|arg| arg == "--execute");
    let close_client = args.iter().any(|arg| arg == "--close-client");
    let paths = session::SessionPaths::for_variant(variant);

    let plan = match session_recover::plan_recover(&paths, variant) {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!("列出可恢复会话失败：{error}");
            std::process::exit(1);
        }
    };
    if json && !execute {
        println!(
            "{}",
            serde_json::to_string_pretty(&plan).unwrap_or_default()
        );
        return;
    }
    let mb = |bytes: u64| bytes as f64 / 1024.0 / 1024.0;
    println!(
        "可恢复 {} 个会话（正文合计 {:.2} MB）；另有 {} 个已删除但正文缺失（空壳，不处理）",
        plan.sessions.len(),
        mb(plan.body_bytes),
        plan.missing_body
    );
    for item in plan.sessions.iter().take(20) {
        println!(
            "  {:>8.1} KB  {}（{}…）",
            item.body_bytes as f64 / 1024.0,
            truncate_label(&item.title, 34),
            item.session_id.chars().take(8).collect::<String>()
        );
    }
    if plan.sessions.len() > 20 {
        println!("  …共 {} 个，只显示前 20 个", plan.sessions.len());
    }
    if !execute {
        println!();
        println!("{}", plan.advice);
        println!("加 --execute 才会真正清掉删除标记（写前备份整个会话库）。");
        return;
    }
    if plan.sessions.is_empty() {
        return;
    }
    if close_client {
        println!("正在关闭客户端…（--close-client）");
        if let Err(error) = process::close_workbuddy(variant, 20) {
            eprintln!("关闭客户端失败：{error}；本次不执行");
            std::process::exit(EXIT_PERMISSION);
        }
    }
    let ids: Vec<String> = plan
        .sessions
        .iter()
        .map(|item| item.session_id.clone())
        .collect();
    let result =
        session_recover::execute_recover(&paths, variant, &ids, process::is_workbuddy_running);
    if close_client {
        print!("正在重新启动客户端…");
        match process::launch_workbuddy(variant, None) {
            Ok(()) => println!("已启动"),
            Err(error) => println!("启动失败（可手动打开）：{error}"),
        }
    }
    match result {
        Ok(outcome) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_default()
                );
                return;
            }
            println!(
                "已恢复 {} 个会话（跳过 {} 个）；库备份：{}",
                outcome.restored, outcome.skipped, outcome.db_backup
            );
            println!("重启客户端后它们会回到侧边栏。");
        }
        Err(error) => {
            eprintln!("恢复未执行：{error}");
            std::process::exit(1);
        }
    }
}

fn move_owner(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let Some(session_id) = flag_value(args, "--session") else {
        eprintln!(
            "用法：workbuddy-switch move-owner --session <会话id> --to <账号id或uid> [--from <uid>] [--variant cn|ai] [--json]"
        );
        std::process::exit(EXIT_VALIDATION);
    };
    let Some(target) = flag_value(args, "--to") else {
        eprintln!("missing --to：目标账号 id 或 uid");
        std::process::exit(EXIT_VALIDATION);
    };

    // 来源默认取当前登录态，--from 供脚本显式指定（例如已切换过账号的场景）。
    let source_uid = flag_value(args, "--from").or_else(|| session::current_user_uid(variant));
    let Some(source_uid) = source_uid else {
        eprintln!("没有读到当前登录账号，无法确定来源；可用 --from <uid> 指定");
        std::process::exit(1);
    };

    let accounts = account::load_accounts();
    let matched = accounts
        .iter()
        .filter(|acc| account::variant_of(acc) == variant)
        .find(|acc| {
            let id = account::display_value(acc, "id");
            let uid = account::display_value(acc, "uid");
            id.as_str() == Some(target.as_str()) || uid.as_str() == Some(target.as_str())
        });
    let Some(target_acc) = matched else {
        eprintln!(
            "账号库里没有匹配「{target}」的{}账号（共 {} 个候选）",
            variant.as_str(),
            accounts
                .iter()
                .filter(|acc| account::variant_of(acc) == variant)
                .count()
        );
        std::process::exit(1);
    };
    let target_uid = account::display_value(target_acc, "uid")
        .as_str()
        .unwrap_or_default()
        .to_string();
    if target_uid.is_empty() {
        eprintln!("目标账号缺少 uid，无法迁移");
        std::process::exit(1);
    }

    let paths = session::SessionPaths::for_variant(variant);
    match session::move_session_owner_at(&paths, variant, &source_uid, &target_uid, &session_id) {
        Ok(outcome) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "variant": variant.as_str(),
                        "sessionId": outcome.session_id,
                        "title": outcome.title,
                        "fromUid": mask_uid(&source_uid),
                        "toUid": mask_uid(&target_uid),
                    }))
                    .unwrap_or_default()
                );
                return;
            }
            println!(
                "已迁移：{}（{}）\n  归属：{} → {}",
                outcome.title,
                mask_uid(&outcome.session_id),
                mask_uid(&source_uid),
                mask_uid(&target_uid)
            );
            println!("零拷贝：没有产生任何正文副本。");
        }
        Err(error) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "ok": false, "error": error }))
                        .unwrap_or_default()
                );
            } else {
                eprintln!("迁移失败：{error}");
            }
            std::process::exit(1);
        }
    }
}

/// 只读归属体检：分「云端有映射（丢了能回来）」与「只在本地（丢了就没了）」。
///
/// 决定「保数据」还是「清空重来」的那一个数字就来自这里；全程只读，不改任何文件。
fn audit_ownership(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let paths = session::SessionPaths::for_variant(variant);
    match storage_ownership::audit_ownership(&paths, variant, 15) {
        Ok(report) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
                return;
            }
            let mb = |bytes: u64| bytes as f64 / 1024.0 / 1024.0;
            let gb = |bytes: u64| bytes as f64 / 1024.0 / 1024.0 / 1024.0;
            let share = |bytes: u64| {
                if report.total_bytes == 0 {
                    0.0
                } else {
                    bytes as f64 * 100.0 / report.total_bytes as f64
                }
            };
            println!(
                "归属体检（{}）：扫到 {} 个正文，合计 {:.2} GB",
                report.variant,
                report.scanned_files,
                gb(report.total_bytes)
            );
            println!();
            println!("{:>34}  {:>6}  {:>10}  {:>6}", "分类", "份数", "GB", "占比");
            for (label, bucket) in [
                ("云端有映射（丢了能回来）", &report.cloud_backed),
                ("只在本地且未删除（丢了就没了）", &report.local_only),
                ("只在本地但已在回收站", &report.local_trashed),
                ("孤儿正文（表里已无记录）", &report.orphan),
            ] {
                println!(
                    "{:>34}  {:>6}  {:>10.2}  {:>5.1}%",
                    label,
                    bucket.files,
                    gb(bucket.bytes),
                    share(bucket.bytes)
                );
            }
            println!();
            let visibility = &report.sidebar_visibility;
            println!(
                "侧边栏五档：可见 {}（缺正文 {}）/ 回收站 {}（缺正文 {}）/ 表外孤儿 {}",
                visibility.live_with_body,
                visibility.live_missing_body,
                visibility.trashed_with_body,
                visibility.trashed_missing_body,
                visibility.orphan_body
            );
            if report.mapping_dbs.is_empty() {
                println!("映射库：数据根下没有 edge-sync-mapping*.db（全部按「只在本地」计）");
            } else {
                let detail: Vec<String> = report
                    .mapping_dbs
                    .iter()
                    .map(|db| {
                        if db.readable {
                            format!("{} {} 行", db.file, db.rows)
                        } else {
                            format!("{} 读取失败", db.file)
                        }
                    })
                    .collect();
                println!("映射库：{}", detail.join("、"));
            }
            // 两类分开报：未删除却缺正文是真异常，已删除的只是回收站残留行。
            if report.db_only_live > 0 {
                println!(
                    "⚠ 有 {} 个**未删除**会话在本地读不到正文（客户端能看到、内容不在本地）",
                    report.db_only_live
                );
            }
            if report.db_only_trashed > 0 {
                println!(
                    "另有 {} 个已进回收站的会话行没有正文（正常残留，不占空间）",
                    report.db_only_trashed
                );
            }
            println!();
            println!("结论：{}", report.verdict);

            if !report.local_only_top.is_empty() {
                println!();
                println!("{:>10}  {:>10}  {:>8}  标题", "MB", "id前缀", "uid前缀");
                for sample in &report.local_only_top {
                    println!(
                        "{:>10.1}  {:>10}  {:>8}  {}",
                        mb(sample.size_bytes),
                        sample.id_prefix,
                        sample.owner_prefix,
                        truncate_label(&sample.title, 40)
                    );
                }
            }
            println!();
            println!("以上仅统计，未修改、未删除任何文件。");
        }
        Err(error) => eprintln!("归属体检失败：{error}"),
    }
}

/// 标题截断：终端表格不被超长标题撑破。
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn truncate_label(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.trim().chars().collect();
    if chars.len() <= limit {
        return chars.iter().collect();
    }
    let mut out: String = chars.iter().take(limit).collect();
    out.push('…');
    out
}

/// 只读存储体检：按文件尺寸找出「疑似多份」的会话正文，估算可回收空间。
///
/// 同尺寸只算候选（915MB 是客户端日志切分阈值，不同会话会撞尺寸），
/// 这里不读正文、不改文件；是否真的重复需要另行逐行校验。
fn audit_storage(args: &[String]) {
    let variant = variant_arg(args);
    let json = args.iter().any(|arg| arg == "--json");
    let paths = session::SessionPaths::for_variant(variant);
    match storage_audit::audit_storage(&paths, 20) {
        Ok(report) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
                return;
            }
            let mb = |bytes: u64| bytes as f64 / 1024.0 / 1024.0;
            println!(
                "扫描 {} 个会话正文，合计 {:.1} MB",
                report.scanned_files,
                mb(report.total_bytes)
            );
            println!(
                "同尺寸候选 {} 组 / {} 个文件；若每组保留一份可回收 {:.1} MB（{:.2} GB）",
                report.candidate_groups,
                report.candidate_files,
                mb(report.wasted_bytes),
                mb(report.wasted_bytes) / 1024.0,
            );
            if report.hardlinked_copies > 0 {
                println!(
                    "  其中 {} 条其实是同一物理文件的另一个名字（硬链接）：删它们**不会**释放空间",
                    report.hardlinked_copies
                );
            }
            if report.top_groups.is_empty() {
                println!("没有发现同尺寸候选。");
                return;
            }
            println!();
            println!(
                "{:>10}  {:>4}  {:>12}  样例",
                "单文件MB", "份数", "可回收MB"
            );
            for group in &report.top_groups {
                println!(
                    "{:>10.1}  {:>4}  {:>12.1}  {}",
                    mb(group.size_bytes),
                    group.copies,
                    mb(group.wasted_bytes),
                    group.sample.first().cloned().unwrap_or_default(),
                );
            }
            println!();
            println!("提示：以上只是「同尺寸」候选，不等于内容相同；确认前不要手工删除任何文件。");
        }
        Err(error) => eprintln!("存储体检失败：{error}"),
    }
}

/// 只读审计同名会话：不修改数据库/正文/关联表。
fn audit_duplicates(args: &[String]) {
    let variant = variant_arg(args);
    let only_uid = args
        .iter()
        .enumerate()
        .find_map(|(index, arg)| {
            if let Some(value) = arg.strip_prefix("--uid=") {
                return Some(value.trim().to_string());
            }
            arg.eq("--uid")
                .then(|| args.get(index + 1).map(|value| value.trim().to_string()))
                .flatten()
        })
        .filter(|value| !value.is_empty());
    let accounts = account::load_accounts();
    let mut reports = Vec::new();
    for acct in accounts {
        if account::variant_of(&acct) != variant {
            continue;
        }
        let uid = acct
            .get("uid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if uid.is_empty() || only_uid.as_deref().is_some_and(|wanted| wanted != uid) {
            continue;
        }
        reports.push(session::audit_session_duplicates_for_user(variant, &uid));
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "variant": variant.as_str(),
            "accounts": reports,
        }))
        .unwrap_or_else(|_| "{}".to_string())
    );
}

/// 修复三套关联主表：仅清理可丢弃的历史元数据，备份后原子写回。
fn repair_links() {
    let targets = [
        (
            "workbuddy",
            session::SessionPaths::for_variant(WbVariant::Cn),
        ),
        ("vscode-ext", session::SessionPaths::for_vscode_ext()),
        ("codebuddy-ide", session::SessionPaths::for_codebuddy_ide()),
    ];
    for (name, paths) in targets {
        if !paths.session_links_file().is_file() {
            println!("{name}: 无关联主表，跳过");
            continue;
        }
        match session_link::repair_store(&paths) {
            Ok(report) => println!("{name}: {report}"),
            Err(error) => {
                println!("{name}: 修复失败：{error}");
                std::process::exit(1);
            }
        }
    }
}

async fn serve(args: &[String]) {
    let mut port = default_port();
    if let Some(i) = args.iter().position(|a| a == "--port") {
        if let Some(p) = args.get(i + 1).and_then(|p| p.parse::<u16>().ok()) {
            port = p;
        }
    }

    let token = uuid::Uuid::new_v4().simple().to_string();
    let app = api::router_with_token(token.clone());
    let addr = format!("127.0.0.1:{port}");
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("启动失败: 端口 {port} 被占用或不可用（{e}）。可用 --port 指定其他端口。");
            std::process::exit(1);
        }
    };

    let webui_url = format!("http://{addr}/?token={token}");
    println!("workbuddy-switch v{}", update::APP_VERSION);
    println!("webui: {webui_url}");
    println!("按 Ctrl+C 停止服务。");

    let no_open = args.iter().any(|a| a == "--no-open");
    if !no_open {
        open_browser(&webui_url);
    }

    spawn_background_loops();

    // 服务循环意外结束（端口被抢占、accept 失败等）：打印原因并以非零码退出，
    // 不留一个看起来正常、实际不再响应的进程（生产代码禁止 unwrap）。
    if let Err(error) = axum::serve(listener, app).await {
        eprintln!("[server] HTTP 服务异常退出：{error}");
        std::process::exit(1);
    }
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let mut c = std::process::Command::new("cmd");
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW：开浏览器不闪 cmd 窗
        }
        let _ = c.args(["/C", "start", url]).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::variant_arg;
    use wb_switch_core::modules::variant::WbVariant;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// 不传档位时必须仍是国内版（改造前行为）。
    #[test]
    fn cli_variant_defaults_to_cn() {
        assert_eq!(variant_arg(&args(&["status"])), WbVariant::Cn);
        assert_eq!(variant_arg(&args(&["status", "--debug"])), WbVariant::Cn);
        assert_eq!(variant_arg(&args(&["status", "--variant"])), WbVariant::Cn);
        assert_eq!(variant_arg(&args(&["status", "cn"])), WbVariant::Cn);
        assert_eq!(
            variant_arg(&args(&["status", "--variant=cn"])),
            WbVariant::Cn
        );
    }

    #[test]
    fn cli_variant_reads_space_and_equals_forms() {
        assert_eq!(
            variant_arg(&args(&["status", "--variant", "ai"])),
            WbVariant::Ai
        );
        assert_eq!(
            variant_arg(&args(&["status", "--variant=ai"])),
            WbVariant::Ai
        );
        assert_eq!(
            variant_arg(&args(&["status", "--variant", "AI", "--no-open"])),
            WbVariant::Ai
        );
        assert_eq!(
            variant_arg(&args(&["--variant=ai", "status"])),
            WbVariant::Ai
        );
    }
}
