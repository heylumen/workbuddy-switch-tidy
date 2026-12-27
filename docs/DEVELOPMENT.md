# 开发指南

> **本 fork 的形态**：`workbuddy-switch-tidy` 便携版，**只发单文件 EXE**（Windows）。
> 不做签名安装包、不做应用内下载安装；更新检查只检测版本并打开发布页。
> 上游安装版的签名密钥 / `.sig` / updater manifest 流程在本仓库**不使用**，相关脚本仅作历史保留。
>
> 当前验证基线（2026-12-27，`1.0.21` 含国际版签到复验实测）：core lib **1071 passed / 8 ignored / 0 failed**；
> `workbuddy_switch_auth_transaction` 集成 7 passed（另有其余集成测试通过）；server **17**；Tauri crate **34**；
> 前端 vitest **16 文件 109 passed**。clippy（CI 同款三 crate `--all-targets --no-deps -D warnings`）、`cargo fmt --check`、
> `tsc`、`vite 7.3.8` build、运行时挂载冒烟、8 项门禁、修复台账（33 修 / 4 留）、PII 全部通过；CodeQL / Dependabot open alerts 0。

## 环境要求

Node.js ≥ 20、Rust stable、macOS（或 Windows/Linux）。

## 开发命令

```bash
npm ci                      # 安装前端依赖（CI 同款）
npm run tauri dev           # 桌面开发模式
npm run tauri build         # 构建单文件 EXE（产物 target/release/wb-switch-rust.exe）

npx tsc --noEmit            # 类型检查（package.json 未配 typecheck 别名，直接用 npx tsc）
npm test                    # 前端单测（vitest）
npm run build               # tsc + vite build → dist/

cargo fmt --all -- --check
# 注意：本地必须带 -D warnings，否则 CI 会红而本地是绿的（2026-11-22 踩过）
cargo clippy -p wb-switch-core -p wb-switch-server -p wb-switch-rust \
  --all-targets --no-deps -- -D warnings
cargo test -p wb-switch-core --lib
cargo test -p wb-switch-core --tests
cargo test -p wb-switch-server
cargo audit                 # 依赖漏洞；要求 0 vulnerabilities
```

### 只读诊断命令（CLI）

下列命令默认只读（除明确标注会写的命令外）：不改数据库、不删文件，可随时中断。`wb-switch` 是 **CLI / WebUI 二进制**
（构建 `wb-switch-server` 包得到 `target/release/wb-switch.exe`），默认无子命令时执行 `serve` 启动 WebUI；
**`target/release/wb-switch-rust.exe` 是桌面 GUI 程序，不能当 CLI 用**（给它传 `--exe` 冒烟也会挂起，挂载冒烟必须传 `wb-switch.exe`）。
`--variant ai` 切国际版，`--json` 输出机器可读报告。

> 唯一例外是 `repair-links`：它会**写**三个客户端的关联主表（workbuddy / vscode-ext /
> codebuddy-ide），只是没有删除动作。它列在这里是因为常用，不代表只读——2026-12-05 审计
> 发现旧版标题写「四个命令都只读」并把 `repair-links` 混在只读清单里，容易误判。

```bash
wb-switch status                     # 版本、客户端是否运行、当前登录账号与账号数
wb-switch audit-ownership            # 归属体检：云端有映射 / 只在本地 各占多少 GB
wb-switch audit-storage              # 同尺寸候选组：估算「疑似多份」占用
wb-switch verify-duplicates          # 对同尺寸候选逐行哈希，确认是否真的相同
wb-switch audit-duplicates           # 同名会话审计（消息序列公共前缀分类）
wb-switch plan-quarantine            # 隔离计划：按关联组列体积与云端覆盖，供挑试点
wb-switch contract-check             # 只读：断言依赖的表/列还在（官方改结构时早报警，有阻断项退出码 2）
wb-switch move-account --from <uid> --to <uid>          # 只读：预览整账号迁移会搬多少行
wb-switch move-account --from <uid> --to <uid> --execute --close-client   # 整账号迁移（会话+任务+投递+空间，写前整库备份）
wb-switch repair-links               # **会写**：修复三个客户端命名空间下的关联主表
wb-switch restore-deleted            # 只读：列出「已删除但正文仍在」的会话（可恢复）
wb-switch restore-deleted --execute --close-client   # 清掉删除标记让它们回到侧边栏（写前备份整库）
wb-switch purge-deleted               # 只读：可释放的已删除正文（正文仍在的那批）
wb-switch purge-deleted --execute     # 把正文搬进 ~/.wb-switch/deleted-bodies/<ts>/（**不删数据**，留清单）
wb-switch purge-deleted --restore <目录>   # 按清单整体搬回
wb-switch prune-baselines            # 清理不再被任何关联组引用的配对基线（默认只统计）
wb-switch env-check                  # 环境变量体检：原始值 vs 实际生效值，标出被夹取/回落项
wb-switch plan-dedupe --keep 1        # 只读测算：每组只留 N 份能释放多少（不删不搬）
wb-switch audit-ownership --json     # 只读：正文归属四桶（合并所有映射库版本）
wb-switch audit-workspace            # 只读：workspace/sessions 每会话占用（长会话快照常是第二大户）
wb-switch audit-migration            # 只读：迁移可行性全库统计（两条守卫各拦多少）
wb-switch audit-migration --session <id前缀>   # 只读：单个会话能否迁移及拦截原因
wb-switch plan-handoff --session <id前缀>       # 只读：接续副本体积（完整 vs 最近 N 轮）
wb-switch handoff-copy --session <id前缀> --to <目标uid前缀> [--turns 3] [--execute]
# 默认只预览并生成交接简报；--execute 才在目标账号生成接续副本（先复制、再截尾、落简报文件）
# 简报只写文件（~/.wb-switch/handoff-briefs/<新会话id>.md），**不往正文里塞伪造记录**；
# 「硬约束 / 已决策 / 待办」三节必须人工填，工具不做自动总结（不联网、不发正文）
# 关联登记由复制路径自动完成，工具不再补登记
wb-switch shape-handoff --session <副本id前缀> --brief-from <源id前缀> [--turns 3] [--variant cn|ai]
# 只补齐「已复制出来的副本」：截尾 + 落简报；用于复制成功但截尾失败的情况
wb-switch prune-workspace            # 预览：每会话保留最近 1 个提交，移入 workspace-prune/（默认跳过活动会话）
wb-switch prune-workspace --execute --include-active   # 连当前会话一起清（危险：见下）
wb-switch plan-quarantine            # 只读：隔离候选（含云端映射覆盖）
wb-switch quarantine-bodies --groups <组id> --print-script   # 只打印隔离将搬的 mv 序列
wb-switch prune-baselines --print-script                      # 只打印孤立基线将搬的 mv 序列
wb-switch trim-group --group <组id>      # 轻量接续（预览）：保 1 份完整，其余截最近 3 轮用户消息
wb-switch trim-group --group <组id> --turns 5 --lines 500 --execute --close-client  # 可调策略后真截断
wb-switch trim-group --group <组id> --turns 3 --restore-first --execute --close-client  # 改策略重切（复用同一备份目录）
wb-switch restore-trim --dir <备份目录>   # 回滚；截断后被继续写过的正文不会被覆盖
wb-switch trim-reset-baselines --dir <备份目录> --execute   # 修复旧 trim 的失效配对基线（只改关联表）
wb-switch propagate-delete --group <组id>                 # 预览跨账号传播软删（只读）
wb-switch propagate-delete --group <组id> --execute --token <token>  # 执行传播（需先开启同步删除）
wb-switch restore-delete-propagation --dir <备份目录>     # 按清单恢复本次传播
wb-switch trim-batch --max-gb 12               # 批量预览：按收益排序取候选（跳过已处理组）
wb-switch trim-batch --max-gb 12 --execute --close-client   # 批量执行（一批一个可回滚父目录）
wb-switch trim-batch --max-gb 12 --print-script   # 只打印计划里的每一步（借 fclones「脚本先审查」）
wb-switch link-verdict --group <组id> --source <小成员id前缀> --limit 3   # 只读同步判定
# 判定要对整份正文做规范化（实测约 30 MB/s）：默认跳过 > 64 MB 的成员，
# 需要连完整份一起比时加 --include-big（会慢几十秒/份）
```

### 1.0.21 新增的 Tauri / HTTP 接口（无新增 CLI 子命令，走界面操作）

- **目录修复**（Tauri 命令 → HTTP POST 路由，均在 `src/lib/api.ts` `ROUTES` 注册）：
  - `detect_session_cwd_issues` → `/api/sessions/cwd-repair/detect`（只读检测 `sessions.cwd` 与空间目录集合不一致）
  - `find_sessions_by_old_cwd` → `/api/sessions/cwd-repair/find-by-old-cwd`（按旧目录检索候选，只读）
  - `apply_session_cwd_repair_with_restart` → `/api/sessions/cwd-repair/apply`（关闭 WorkBuddy → 备份修复 → 重启）
- **空间残留清理**：
  - `scan_session_residuals` → `/api/sessions/residual-scan`（只读扫描软删残留与孤立文件）
  - `clean_session_residuals` → `/api/sessions/residual-clean`（移入 `~/.wb-switch/trash` 回收站；客户端运行中或 24h 内新孤立产物拒绝）
- **会话记录三视图**：
  - `get_session_transcript` → `/api/sessions/transcript`（只读解析一轮工作摘要/对话/改动数据）

以上两个存储治理弹框目前界面只在桌面版开放；后端命令与 HTTP 路由双端一致（由 `check-command-routes.py` 锁定）。

### 1.0.21 国际版签到（无新增命令/路由，复用既有签到接口）

- 国际版自官方 5.12.5（2026-12-15）起有签到活动（实测 5.13.4 活动窗口内 `active=true`、每日 25 积分）。`WbVariant::supports_checkin` 与前端 `variantSupportsCheckin` 对 `ai` 放开；旅行（`supports_travel`）仍仅国内版。
- 复用既有 `get_checkin_status` / `checkin` / `checkin_all` 命令与 HTTP 路由（命令数仍为 140、HTTP 路由 121）：
  - 签到路径走 `variant.checkin_paths`（`/v2/billing/meter/...` 优先，国际版仅 404 回落 `/billing/meter/...`），**不要**用积分接口的 `billing_paths`；积分接口路径未改。
  - 国际版请求基址走 `variant.checkin_api_base`（`codebuddy.ai` 白名单 → `www.codebuddy.ai`，其余 → `www.workbuddy.ai`），请求头用 `ai_checkin_headers`（官方抓包画像）。
  - `checkin-activity-status` 返回 `active=false`（或 `10001` 未开启文案）时按 `inactive` 处理，不带 `todayCheckedIn`，前端不显示「今日未签到」。
  - 企业号（`is_enterprise_account`）、`$wbEncrypted` 信封号、国际版缺明文 token 账号在 `ensure_fresh_token` 前跳过（`skipped` + `reason`：`enterprise_account` / `encrypted_envelope` / `missing_token`）。前端 `AccountsPage` 卡片与 `SettingsPage` 逐账号开关对企业号不显示个人签到入口。
  - `skips_refresh_before_retry` 对国际版业务码与风控码先于 `is_unauthorized` 短路，仅 `401/40100/403` 允许刷新一次；`10001` 按文案区分 `already`（已签到）/ `inactive`（未开放）/ 普通 `error`（稍后重试）。
  - `inactive` 与风控 `risk_control` **不写 `auto_checkin_logs.json`**（避免被 `credit_usage` 算入 `todayFailed`），记入 `~/.wb-switch/checkin-daily-state.json`（`risk_control` 当日终结，`inactive` 本地 12:00 前暂定复核、12:00 后终结）；自动周期与托盘待签判定参考该文件，手动入口实时查服务端不受其拦截。
- **测试纪律**：国际版签名单测**禁止发起真实签到/领取请求**。异步单测只调用在网络前必短路的用例（预检企业/信封/缺 token 夹具，故意带过期 `expiresAt` 与假 `refresh_token` 以证明未进刷新）或已持 `CHECKIN_RUNNING` 锁的并发拒绝用例；所有响应分类（`ai_status_from_response`、`classify_checkin_response`、`decide_from_status`、`skips_refresh_before_retry`、`ai_checkin_headers`、`checkin_paths`、`checkin_api_base`、当日状态结算）都做成纯函数断言。

> **界面入口（2026-12-05 起）**：`trim-batch` 的「测算 / 执行 / 回滚」三步已接进
> 设置页存储管理的「会话正文压缩」面板，日常压缩不必开终端。对应 HTTP
> `/api/storage/trim-plan`、`/trim-batch`、`/restore-trim` 三个路由，候选挑选由
> core 的 `plan_trim_batch` 统一提供（CLI 与界面同一套口径）。
> 两个写接口在缺组 id / 缺批次目录时一律 400，不会退化成「处理全部」。

处理记录 `~/.wb-switch/trim-history.jsonl` 与备份**解耦**：备份是临时安全网，确认后可删；
删了备份仍能从记录里认出「哪些组已截过」，否则 `trim-batch` 会把整库重复截断一遍。
想对已处理的组换策略重切，用 `trim-group`（它不看这份记录），不要用 `trim-batch`。

```bash

**分叉组默认拒绝**：同一段对话的各副本截成「最近 N 轮」后体积应当接近；实测相差 1.3–13 倍的
组，其成员其实不是同一段对话（历史「同名分叉」）。对这些组截断丢的是各分支**独有**历史，
而不是重复副本，因此 `trim-group` 会拒绝、`trim-batch` 会跳过；确认无妨后加 `--allow-divergent`。`trim-batch` 在选择阶段就排除分叉组（不占预算），
输出分别统计「已处理」「分叉」两类跳过；`restore-trim` 成功后会自动销掉该组的「已处理」标记，
使它重新回到候选。

> 为什么按「轮次」而不是「行数」：实测某对话最后 100 行里 68 行是 function_call/result、
> 只有 1 条 user —— 那是「一个巨大 agent 回合的尾巴」，拿它接续没有上下文。
> 按最近 N 轮用户消息切，起点落在 user 消息上（实测 3 轮 = 211 行 / 1.04 MB）。
> `--turns 0 --lines N` 可退回纯行数模式。
```

`plan-quarantine` 是「先验后清」的第一步：把关联组按可释放体积降序排出来，并拦下
含「只在本地」正文的组（那些隔离后无法从云端找回）。它**只读**，不移动任何文件。

隔离执行与恢复（**会动文件**，默认只预览）：

```bash
# 预览：点名要隔离的组，只打印体积与成员数，不动文件
wb-switch quarantine-bodies --groups <组id,组id>

# 执行：真的把正文移进 ~/.wb-switch/quarantine/<ts>-<uuid>/
# 硬约束：客户端已退出、组内全部有云端映射、正文都在位；事前备份数据库，先写 manifest 再搬
wb-switch quarantine-bodies --groups <组id,组id> --execute

# 试点验证建议再加 --verify-hash：搬前记录每个正文的 sha256，
# 恢复时校验内容（被改过就拒绝放回原位）。代价是读一遍正文。
wb-switch quarantine-bodies --groups <组id,组id> --execute --verify-hash

# 就在客户端里操作时再加 --close-client：先关客户端 → 搬 → 尝试重新启动。
# 关闭失败会中止执行（绝不在运行中搬正文）；重启失败只提示，不掩盖搬运结果。
wb-switch quarantine-bodies --groups <组id,组id> --execute --verify-hash --close-client

# 回滚：按 manifest 搬回原位，体积逐条校验（manifest 有哈希时还校验内容）；
# 已存在同名文件不覆盖
wb-switch restore-quarantine --dir <隔离目录>
```

隔离只搬正文，**不动数据库行与关联表**，所以搬回后客户端立刻能读到内容。执行后必须先在
客户端逐条确认会话能打开、内容完整，再考虑清理隔离目录。

> ⚠ **2026-12-05 实测结论：客户端不会从云端把缺失的正文拉回来。**
> `workbuddy.db` 没有消息正文表（正文只存在于 `projects/**/*.jsonl`），
> `edge-sync-mapping` 只存 id 路由、不含内容状态，客户端 bundle 里的
> `[History] Missing .jsonl check` 只覆盖**不含连字符**的旧式 id（我们的会话是 UUID）。
> 因此在客户端里打开被隔离的会话会是**空的**（列表里有、内容没有）。
> **隔离只适用于「确认不再需要读」的会话，不能当作省空间手段。**

5.13+ 客户端把登录态迁到 `<数据根>/auth/` 并加密（`$wbEncrypted`），因此切换改用
**整份快照**；对应如下命令：

```bash
wb-switch capture-auth-snapshot   # 把客户端当前登录态整份存成该账号快照（切号的前提）
wb-switch auth-audit [--json]     # 只读：哪些账号有快照、快照多旧、客户端是否已加密
wb-switch seed-snapshots [--execute]  # 从 ~/.wb-switch/backups 回填快照（默认只预览）
wb-switch status                  # 顺手做一次快照保鲜，并显示客户端真实昵称
```

快照存于 `~/.wb-switch/auth-snapshots/`；服务端每 3 分钟①发现「当前账号没有快照」就自动采集、
②已有快照则同步最新字节（客户端轮换 refresh token 后旧快照会失效）。因此「补齐账号」不需要
记命令：在客户端依次登录各账号即可。加密客户端上保活/签到等按 token 工作的功能会自动停用，
界面提示「客户端已加密登录态」。设置页 → 「登录态快照」提供同样的采集按钮与快照清单
（`POST /api/auth/snapshot-status` / `snapshot-capture` / `snapshot-seed`；
Tauri `auth_snapshot_status` / `auth_snapshot_capture` / `auth_snapshot_seed`）。

另有一条**会写入**的命令（其余四个只读）：

```bash
# 把会话归属改到另一个账号，零拷贝、不产生正文副本（写前自动备份数据库）
wb-switch move-owner --session <会话id> --to <账号id或uid> [--from <uid>] [--variant cn|ai] [--json]
```

`--to` 接受账号库里的账号 id 或 uid；来源默认取当前登录态。拒绝条件由 core 统一给出
（同账号 / 会话不存在 / 不属于来源账号 / 已删除 / 已有关联组 / 已登记云端映射），
任一命中都不写入。注意本机实测 98.7% 的会话已登记云端映射，所以这条命令在存量数据上
大概率会被「已登记云端映射」或「已有关联组」拦下——这是设计意图，不是 bug。

`audit-ownership` 回答的是**清理前最要紧的那个问题**：真清空本地会丢什么。
判据只有两条——正文 `projects/<编码cwd>/<id>.jsonl` 在不在，会话 id 在
`edge-sync-mapping*.db` 里有没有登记。注意「有映射」只代表云端有这个会话，
**不代表内容已完整上传**；大规模清理前应先在客户端验证云端可调出内容。

可调上限（复制路径）：

| 环境变量 | 默认 | 范围 | 作用 |
|---|---|---|---|
| `WB_SWITCH_COPY_MAX_MB` | 512 | 64–4096 | 单个会话复制上限；超限拒绝并指路「迁移」 |
| `WB_SWITCH_COPY_TOTAL_MAX_GB` | 20 | 1–512 | 单次复制**总量**上限；挡住「同一对话复制到十几个账号」 |
| `WB_SWITCH_SESSION_SUMMARY_MAX_MB` | 512 | 8–2048 | 会话摘要参与比对的正文读取上限 |
| `WB_SWITCH_TRASH_RETENTION_DAYS` | 30 | 0–365（0 关闭） | 回收站保留天数 |
| `WB_SWITCH_MOVE_BACKUP_KEEP` | 10 | 1–200 | 迁移前数据库备份保留批次（每批一次整库） |

以上变量**非法值一律静默回落默认**，所以调错时不会有任何提示——用 `wb-switch env-check`
看「原始值 → 实际生效值」，标 `✗ 未生效` 的就是写错了。
同一份体检结果也在「设置 → 当前生效上限」里展示（桌面与 WebUI 都能看，无需开终端）。

### 质量门禁（提交前建议全跑）

```bash
python scripts/check-version-consistency.py   # 版本号 6 处 + 仓库地址 4 处
python scripts/check-command-routes.py        # Tauri 命令 / 前端调用 / HTTP 路由三方一致
python scripts/check-debt-ratchet.py          # 静默丢弃 / 生产 unwrap / 最大文件行数 只减不增
python scripts/check-pii.py README.md docs/*.md
python scripts/check-repair-ledger.py   # 自动校验 docs/ 下最新台账，缺省用 maintenance-status.md
python scripts/check-local-package.py releases/1.0.18-local-YYYYMMDD   # 本地发布包结构/哈希
python scripts/check-cli-safety.py                              # 写命令预览/execute/token 契约
python scripts/check-repair-ledger.py --self-test                # 台账解析自测
python scripts/check-portability.py
python scripts/check-demo-commands.py
python scripts/check-legacy-colors.py
```

### 前端运行时冒烟（必做）

`vite build` 成功只说明「能构建」，不代表「能运行」。2026-11-22 就因为一次分包改动
（`manualChunks`）导致产物构建成功、但入口模块求值失败，桌面端直接白屏，
而当时单测 / clippy / tsc / build / 质量脚本全绿。

交付前必须跑：

```bash
npm run build            # tsc + vite build
npm run smoke            # 真实浏览器断言 window.__WB_MOUNTED__ === true
npm run smoke:exe        # 可选：直接校验可执行文件内嵌的前端产物
```

冒烟脚本（`scripts/smoke-webui.py`）用系统浏览器 + CDP，不引入新依赖；失败时会打印
资源 404 / 脚本异常详情。CI 的 `quality-gates` 已包含该步骤。

**桌面窗口无法脚本化验证**：Tauri 窗口走内嵌协议、不监听 HTTP，且 Tauri 屏蔽了 WebView2
的远程调试端口；`PrintWindow` 抓 WebView2 只能拿到空白图（实测 16×16）。所以桌面端
**每次交付前必须人工打开一次**（本机与 CI 都做不到自动判定）。好在这类失败会由下面的
「错误详情」直接说明原因，不再是黑盒白屏。

启动失败时，兜底页会显示「错误详情（可截图反馈）」，内容来自 `window.__WB_BOOT_ERRORS__`
（资源加载失败 / 脚本错误 / 未处理拒绝），可直接用于定位。

## 发布新版本（单文件 EXE）

1. 版本同步（`scripts/bump-version.sh` 依赖 `perl` 且**不改 README**，Windows 无 perl 时用 Python 精确替换）：
   根 `package.json` 与 `package-lock.json`（根 `version` 与 `packages[""].version`）、`src-tauri/tauri.conf.json`、
   `npm/package.json`（含 `optionalDependencies` 版本）、`npm/platform/*/package.json`（5 个）、
   3 个 `Cargo.toml`（`version = "..."`），随后 `cargo check` 让 `Cargo.lock` 三个包版本落地；
   **手工同步 `README.md`**：第 14 行版本标记 `版本号独立于上游（当前 **X.Y.Z**）`、第 15 行发布状态说明，并在 `## 更新日志` 顶部加 `### vX.Y.Z` 条目。
2. `python scripts/check-version-consistency.py` 确认 6 处版本与 4 处仓库地址一致。
3. 构建：`npm run build && cargo build --release -p wb-switch-rust -p wb-switch-server`。
   - 本机偶发 `rustc STATUS_ACCESS_VIOLATION`，重试或 `-j 2` 降并发即可，不是代码问题。
4. 验证：
   - `./target/release/wb-switch.exe --version` 输出目标版本；
   - `python scripts/smoke-webui.py --exe target/release/wb-switch.exe` 断言内嵌前端已挂载；
   - 全部门禁 + `cargo test` 通过。
5. 归档资产：把 EXE 复制为 `releases/workbuddy-switch-tidy_<版本>.exe`，
   并写 `releases/latest.json`（字段 `version` / `pub_date` / `notes`）。
6. 打带注释 tag `v<版本>` → 建 Release → 上传 EXE 与 `latest.json`（**严格只有这 2 个上传资产**）：
   - **Release 标题 `name` 统一与 tag 一致写 `vX.Y.Z`**（与 tag 完全相同，勿写裸版本号 `X.Y.Z`；页面「On this page」显示的就是 `name`）；
   - 正文一律用 `python scripts/release-body.py <更新日志.md>` 生成并先过 `--check`（首行是 `##` 小节标题，不带版本一级标题）并过 `check-pii.py`；
   - 资产命名 `workbuddy-switch-tidy_<版本>.exe` 与 `latest.json`、**不带 x64**、label 留空；`latest.json` 只含 `version` / `pub_date` / `notes` 三字段（`pub_date` 用当时真实时间，`notes` 非空给更新弹窗显示）；
   - **推荐顺序：建草稿（`draft: true`）→ 传齐 2 个资产 → 再 `PATCH` `draft=false` 并 `make_latest=true` 正式发布**：避免 `release-smoke` 的 `published` 事件抢跑在资产上传前（`release-smoke` 本身有 5 分钟轮询兜底，但草稿顺序更稳）。
7. 发版后验收（自动）：`.github/workflows/release-smoke.yml` 会
   - 用该 tag 的源码重建前端并跑挂载冒烟（防白屏）；
   - `python scripts/check-release-assets.py --structural --tag <tag> --dir <目录>` 校验资产结构；
   - 下载线上 EXE 实跑 20 秒（参考级）；
   - 结果写入运行摘要。
   若失败，先看是"资产未上传完"（该 job 已内置轮询等待）还是真实问题。
8. 收尾核对：`/releases/latest` 指向该 tag，下载资产与本地 SHA256 一致。

> 已废弃：上游的签名更新包（`.sig`）、多平台 `latest-*.json` 合并流程不再使用。
> `scripts/gen-update-json.sh`、`scripts/merge-update-manifests.py` 仅作历史保留。

### npm 版（webui）：**当前未发布，不要直接 publish**

现状（2026-12-27）：本地 `npm/` 已改名 `workbuddy-switch-tidy`，版本随主版本同步到 1.0.21，
但**从未发布到 npm**。npm 上的 `workbuddy-switch` 属于上游（最新 0.1.62，维护者非本仓库），
按旧文档 `npm publish` 会因无发布权失败，或在有权限时把 1.0.12 推上去覆盖上游包名。

要启用这条渠道，四件事缺一不可：

1. `npm/package.json` 与 `npm/platform/workbuddy-switch-tidy-*/package.json` 版本同步（版本门禁已覆盖）；
2. 先发布 5 个平台分包，再发布根包（根包的 `optionalDependencies` 指向它们）；
3. 平台包目录需放入对应二进制（`files: ["bin"]`，发布前本地不存在）；
4. 发布账号需对 `workbuddy-switch-tidy` 这个作用域名有权限（或换成你自己的 scope，如 `@you/wb-switch`）。

桌面单文件 EXE 才是当前唯一的正式分发渠道（见上一节）。

## 目录结构

```
src-tauri/
  src/
    commands.rs      # Tauri command 薄包装（对应 Python 版 HTTP API）
    modules/         # 已抽离到 crates/wb-switch-core（三宿主复用）
crates/
  wb-switch-core/    # 核心逻辑：account/auth_file/oauth/process/switch/session/checkin/refresh/update/config
    src/modules/session/   # session 子模块（主文件只留业务主干，按职责分块）
      body_index.rs   # 正文 jsonl 定位与索引缓存
      copy_path.rs    # 复制路径：体积/总量闸、正文写入、关联库就绪
      copy_progress.rs move_owner.rs   # 复制进度落盘 / 归属迁移（零拷贝）
      link_pairs.rs   # 关联组内既有配对解析
      list.rs divergence.rs canonical.rs equivalent.rs search.rs rows.rs store.rs paths.rs identity.rs export.rs
    src/modules/storage_audit.rs      # 只读存储体检 + 逐行内容校验
    src/modules/storage_ownership.rs  # 只读归属体检（云端有映射 / 只在本地）
  wb-switch-server/  # HTTP server + CLI：axum API + rust-embed 前端
src/                 # 前端：components/pages/lib（api.ts 双通道：Tauri invoke / HTTP fetch）
npm/                 # npm 包：package.json + bin + scripts/install.js
```

## 隐私注意事项

- 仓库不提交本地数据（accounts.json、认证文件、密钥、token 由 `.gitignore` 排除）
- 发布前用 `git grep` 扫描 token 模式（`ghp_`/`npm_`/`gho_` 等）

## CLI 退出码（2026-12-05 起）

| 码 | 含义 | 典型场景 |
|---|---|---|
| 0 | 成功 | — |
| 1 | 通用错误 | 未分类失败，可退避重试 |
| 2 | **校验失败**（也用于**用法错误**） | 哈希/清单/契约不符；或参数缺失/写法不对（打印 `用法：…`） |
| 3 | **权限/占用** | 客户端关不掉、文件被占用；先处理环境再重试 |
| 4 | 用户中断 | 预留（当前 CLI 无交互中断点） |

## 存储治理硬约束（2026-12-05 实测）

1. **客户端不会从云端拉回缺失正文**：`workbuddy.db` 没有消息表，正文只存在于
   `projects/**/*.jsonl`；映射库只存 `session_id ↔ conversation_id`；客户端的「缺失 .jsonl 检查」
   只覆盖不含连字符的旧式 id（我们的会话全是 UUID）。所以删/搬正文 = 那个账号读不到。
2. **需要客户端关闭的操作**统一用 `process::is_workbuddy_running`，其进程名单必须覆盖打包名
   （国内版含 `WorkBuddy-app`，5.12.3 起的主进程名），否则所有「运行中」门禁空转。
3. **运维锁按清单记录的真实档位**取（`try_acquire_variant_ops_lock`），不要硬编码档位。
4. **暂存目录不能放进 `trash/`**：`trash/` 由存储模块的「过期回收站清理」接管，
   它按 `trash/<id>/meta.json` 判定条目，遇到不认识布局会在下次启动**直接删掉**。
   工作区快照清理因此落在 `workspace-prune/`（本机实测被静默清除过 11 GB）。
5. **不要清理正在跑的会话的工作区快照**：客户端会立刻在最新提交里重建（拷贝而非移动），
   空间不降反升；等会话结束后再清，并预期句柄释放滞后。
6. 跨档组里成员各属不同档位：解析成员正文一律用 `session_link::member_variant`，
   封装在 `storage_dedupe::member_paths`（注入临时数据根的单测不会被切走）。


## 测试夹具与门禁常见坑（2026-12-27 实测）

1. **Safe Live Sync 锚点**：`write_account_to_auth_file` 拒绝向不存在的客户端安装锚点目录写文件
   （legacy 看 `CodeBuddyExtension` 目录、5.13+ 看数据根目录是否存在）。子进程/隔离 `HOME` 测试夹具
   必须显式 `create_dir_all` 该锚点，否则 Linux CI 会失败（本地 Windows 因目录结构不同可能侥幸通过）。
2. **测试口令别靠 PID 凑长度**：`{tag}-{pid}` 在 PID 只有 1~3 位（Windows 低 PID、Docker 容器常见 PID 1/23）
   时总长不足 8 位，会随机撞「口令至少 8 位」。测试口令一律用固定长字符串前缀。
3. **门禁必须在仓库根目录执行**：`check-repair-ledger.py` 默认找相对路径 `docs/repair-ledger-*.md`，
   并用当前目录跑 `git cat-file` / `git merge-base`；在非 git 目录跑会把全部提交误报成「不存在」。
   台账 Fixed 行提交号写 `` `SQUASHED` `` 可豁免压缩历史溯源；其他提交号必须存在且是 HEAD 祖先。
4. **trash/ 只放正式回收站条目**：`trash/<id>/meta.json` + `data/` 且格式被 `storage` 模块识别
   （单目录或 `kind: "files"` 多文件清单）才会被正确恢复与过期清理；任何临时中转目录仍禁止放 `trash/`。
5. **上游追踪**：`git fetch upstream` 即拉取活跃维护线 `zhujinrun/workbuddy-switch`（v0.1.63+）；
   原 `changexbc/workbuddy-switch` 已 404，不整包 merge，新模块优先放独立文件并在 `modules/mod.rs` 注册
   （避开 `session.rs` 行数棘轮）。
