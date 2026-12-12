# 架构说明

本文说明代码分层、模块职责与关键数据流。改动模块职责时请同步更新本文件。

## 1. 分层

```
┌─────────────────────────────────────────────┐
│ 前端 src/（React + TS + Tailwind）           │  页面 / 组件 / 类型 / HTTP 与 Tauri 双通道
└───────────────┬─────────────────────────────┘
                │  call(cmd, args)
      ┌─────────┴──────────┐
      │                    │
┌─────▼──────┐      ┌──────▼────────┐
│ src-tauri  │      │ wb-switch-    │   桌面：Tauri 命令（117 个）
│ (桌面壳)    │      │ server        │   WebUI：HTTP 路由（99 条）+ token 鉴权
└─────┬──────┘      └──────┬────────┘
      └─────────┬──────────┘
        ┌───────▼──────────────────────────┐
        │ wb-switch-core（业务核心，纯 Rust）│
        └──────────────────────────────────┘
```

- **同源双通道**：前端只调 `src/lib/api.ts` 的 `call()`；桌面走 `invoke`，WebUI 走
  `ROUTES` 表映射到 HTTP。两侧命令名必须一致，由 `scripts/check-command-routes.py` 强制。

## 2. 核心模块（`crates/wb-switch-core/src/modules/`）

| 分组 | 模块 | 职责 |
| --- | --- | --- |
| 账号 | `account` `account_circuit` `account_memory` `account_merge` `variant` `oauth` `refresh` | 账号库读写、连续失败熔断、人格/记忆合并、档位（国内版/国际版）、登录与令牌刷新 |
| 切换 | `switch` `auth_file` `auth_transaction` `process` `rate_limit_events` `rotate` | 切号主流程（备份→关客户端→写认证→启动）、切号互斥、频率保护、自动轮换 |
| 会话 | `session`（+ `session/{list,store,rows,identity,equivalent,export,search,canonical,divergence,copy_progress,body_index,copy_path,link_pairs,move_owner}`） | 列表、读取、等价判定、复制、导出、搜索、逻辑会话、差异比对、正文索引、复制路径规划、归属迁移 |
| 关联与分组 | `session_link`（+ `session_link/prune`）`session_groups` `session_pinned` `session_backup` | 跨账号关联、同名分组、置顶同步、DB 快照备份、孤立基线清理 |
| 用量 | `credits` `credit_usage` `official_usage` `token_stats` `limits` `travel` | 积分到期、积分消耗统计、官方用量、Token 统计（增量读 + 缓存）、限额台账 |
| 宿主适配 | `codebuddy_cli` `codebuddy_ide` `codebuddy_ide_session*` `codebuddy_cn_ide` `vscode_ext` `vscode_session*` `vscode_cn_inject` `jetbrains` `linux_keyring` | CodeBuddy CLI / IDE / VS Code 插件 / JetBrains 的凭据写入与运行进程处理 |
| 运维 | `storage` `session_recover` `storage_audit` `storage_ownership` `storage_quarantine` `storage_dedupe` `storage_trim` `config` `error_log` `export_import` `encrypted_backup` `update` `notifications` `http_response` `env_check` | 存储与回收站、占用审计、正文归属体检、隔离、去重测算、轻量接续、路径与原子写、错误日志、导入导出、加密备份、更新检查、环境变量体检 |

`session.rs` 仍保留编排逻辑；纯函数与数据访问已下沉到 `session/` 子模块。`session.rs`
行数由债务棘轮锁定，只减不增。

### 存储治理工具（只读优先）

| 模块 | CLI | 会动文件？ | 关键约束 |
| --- | --- | --- | --- |
| `storage_audit` | （存储页） | 否 | 只统计体积与分类 |
| `storage_ownership` | `audit-ownership` | 否 | 四桶（云端有映射/只在本地/回收站/孤儿）+ 侧边栏五档；**必须合并所有 `edge-sync-mapping*.db`**，只看最高版本会误判「只在本地」 |
| `storage_dedupe` | `plan-dedupe` | 否 | 每组按「内容最新 → 体积大」建议保留项；跨档组成员按**成员自己的档位**找正文 |
| `storage_quarantine` | `plan-quarantine` / `quarantine-bodies` / `restore-quarantine` | 是（默认预览） | 全部成员须有云端映射；`--verify-hash` 记 sha256；恢复时内容不符则**不放回原位** |
| `storage_trim` | `trim-group` / `trim-batch` / `restore-trim` | 是（默认预览） | 每组件保 1 份完整，其余截为**最近 N 轮用户消息**；执行前备份原件；回滚时正文被写过则**拒绝覆盖**；已处理记录在 `trim-history.jsonl`（与备份解耦） |

**「简报 + 尾部」接续副本**（`handoff-copy`）：先走已验证的跨账号复制，再把**新副本**
截到最近 N 轮用户消息，并落一份交接简报。简报只记录文件事实（标题、规模、时间跨度、
最近几轮用户原文），「硬约束 / 已决策 / 待办」三节**留空待人工确认**——自动总结要么依赖联网、
要么靠猜，猜错的约束比没有更危险。简报作为独立文件保存，不伪造客户端记录。**关联登记由复制路径自己完成**（`commit_links` 会
按成员口径写入关联存储，实测副本自动成为源会话所在组的 Active 成员），工具不需要再补一步——
上一版曾额外登记一次，属重复写入，已删除。

两个实测踩过的点，改这个功能时必须照顾：

1. **目标账号可能是另一档位**：副本会落到 `~/.workbuddy-ai/projects/`，截尾与后续读写都必须用
   **目标账号档位**的 `SessionPaths`，不能用命令行 `--variant`。
2. 复制成功但截尾失败时，重跑 `handoff-copy` 会因「已存在等价副本」拿不到新 id；
   用 `shape-handoff --session <副本id> --brief-from <源id> --variant <档位>` 补这一步。

**迁移（零拷贝换归属）的适用边界**（`audit-migration` 实测）：正文不按账号分目录，
归属只由 `sessions.user_id` 决定，所以「换号继续」本来可以是一条 UPDATE。但两条守卫
（关联组成员 / 已登记云端映射）拦掉了 75% 的会话，而**恰恰是关联组成员造成了磁盘膨胀**——
所以迁移解决不了膨胀，只适合「把一段对话从 A 号交给 B 号继续用」。

**共同硬约束**：

1. **客户端不会从云端拉回缺失正文**（实测 2026-12-05：`workbuddy.db` 无消息表、映射只存 id 路由、
   客户端缺失检查只覆盖不含连字符的旧式 id）。因此「搬走正文」在本机等于「那个账号读不到」，
   隔离只适用于确认不再需要的会话。
2. 需要客户端关闭的路径统一走 `process::is_workbuddy_running`；**进程名必须覆盖打包名**
   （国内版含 `WorkBuddy-app`），否则守卫空转。
3. 运维锁按**清单记录的真实档位**获取（`try_acquire_variant_ops_lock`），不得硬编码档位。
4. **测体积必须逐子目录再求和**：`Get-ChildItem -Recurse` / `du` 对 `.workbuddy` **会漏算**
   （2026-12-05 三次实测：根递归报 7.3 / 16.85 / 18.72 GB，而 `dir /s` 与「逐子目录求和」
   都是 44–60 GB）。判断体积基准一律用「逐顶层子目录求和」。除 `projects` 外，
   `workspace/sessions/<uuid>/modify_backup_v2/` 是客户端「修改前自动备份」的逐提交快照，
   长会话可涨到十几 GB——统计体积时不要漏掉它。

## 3. 关键数据流

### 切号（`switch_account`）
```
频率保护 → 取 auth 事务锁 → 读目标账号 → 预检登录态
  → 备份当前认证文件（失败即中止）
  → [restart] 关客户端 → 恢复未完成会话写入（阻塞则暂停启动）
  → 写认证文件 → [restart] 启动客户端
  → 可选：复制会话 / 同步关联副本 → 记录最近切换
```

### 跨账号复制会话（`session::copy_*` + `session/copy_progress.rs`）
```
读源行（源库）→ 生成新 session id → insert_session_copy()
  ├ 归一：id/user_id/created_at/updated_at/deleted_at/project_id/space_id/status
  ├ 正文：复制 JSONL 并建立映射
  └ 失败：标记 stale / 回滚，绝不留下半份数据
```
`project_id` 与 `space_id` **一律归一为空**：它们属于源账号的云端数据，继承会导致目标端
分组错乱或整组会话被客户端丢弃。

### 用量统计（`token_stats` / `credit_usage`）
```
源目录扫描 → append-only 增量读（offset 续读）→ 聚合 → 磁盘缓存（按 source）
官方接口可用 → 走官方口径；不可用 → 本地观察口径（超出覆盖范围显示「—」）
```

## 3.5 内容摘要的两个版本（2026-12-04）

判定「两份会话内容是否相同」依赖正文摘要，现有两个版本：

| 版本 | 归一方式 | 是否计入非对话记录 | 用途 |
| --- | --- | --- | --- |
| **v1** | 把会话 id **全文替换**成标记 | 计入（快照/队列也算内容） | 存量基线、存量操作日志 |
| **v2** | 只把每条记录的 **sessionId 字段**替换成标记 | **跳过** `file-history-snapshot` / `queue-operation` | 新写基线与新写操作 |

为什么需要 v2：

1. v1 的全文替换会把消息正文里出现的同一串 id 一起归一，导致「正文提到该 id」与
   「没提到」的两份内容算出同一摘要 —— 真实差异被抹平；
2. v1 把快照记录计入内容，于是「剥离快照的副本」会被判成内容不同。

过渡策略（不做全量迁移）：`BaselineRecord` 与配对记录都带 `normalization_version`，
比对时**按记录里的版本**读内容（`read_content_snapshot_with_version`）；读取侧接受
`[v1, v2]`，新写的一律 v2。于是存量组继续按 v1 比对，下次成功同步时自然升级。
`identical / fastForward / ahead` 三类判定不依赖基线，因此过渡期不会误报分叉。

## 3.6 会话归属迁移（零拷贝，2026-12-04）

正文在 `projects/<编码cwd>/<id>.jsonl`，**不按账号分目录**；归属只由 `sessions.user_id`
决定。所以「换个账号继续用这段对话」不需要复制正文：

```
move_session_owner_at(paths, variant, source_uid, target_uid, session_id)
  → 校验（同账号 / 不存在 / 不属于源账号 / 已软删 / 关联组成员 / 已登记云端映射 → 拒绝）
  → 备份整库到 store_root/move-backups/<ts>-<uuid>
  → UPDATE sessions SET user_id, updated_at[, space_id = NULL]
  → 回读校验 user_id
```

拒绝关联组成员是因为组成员身份以 uid 为准，改完会出现身份错乱；拒绝云端映射是因为
本地改归属会被云端回写覆盖。`space_id` 归一为空与复制路径同一口径（避免悬空引用）。

**切换账号时的顺序（2026-12-05 起）**：`move_owner_session_ids` 先执行迁移，
`copy_session_ids` 才是复制。界面默认走迁移、把「复制副本」降为显式选项——
实测本机 50 GB 正文里 88.4% 是关联组成员，同一段对话被逐个账号复制出来，
而迁移只是一条 `UPDATE`。迁移逐条执行，失败不阻断切换（账号仍会切过去），
但失败原因随报告带回界面——否则用户只会看到「会话没跟过来」而不知道原因。

## 3.7 存储归属体检与复制总量闸（2026-12-05）

**为什么需要归属体检**：`audit-storage` 只说「多少体积疑似多份」，`verify-duplicates`
只说「疑似里哪些真的相同」，都回答不了清理前最要紧的问题——**清空本地会永久丢什么**。

`audit_ownership(paths, variant, keep_top)` 是只读分桶：

| 桶 | 判据 | 丢失代价 |
|---|---|---|
| `cloudBacked` | 会话 id 在 `edge-sync-mapping*.db` 有登记 | 丢了能从云端找回 |
| `localOnly` | 正文在、无登记、`deleted_at IS NULL` | **丢了就没了** |
| `localTrashed` | 正文在、无登记、已进客户端回收站 | 客户端已不可见 |
| `orphan` | 正文在、`sessions` 表无对应行 | 已不可见，占磁盘 |

三个易错点：① 必须合并数据根下**所有** `edge-sync-mapping*.db`（实测 v2/v3/v4 并存，
只看最高版本会把行误判成「只在本地」）；② `session_id` 与 `conversation_id` 两列都可能是
会话 id，有哪列读哪列；③ 映射只代表「云端有这个会话」，不代表内容已完整上传。

第四个易错点是口径：**「`sessions` 有行但无正文」必须按 `deleted_at` 拆开**。
回收站里的行本来就没有正文，是正常残留；未删除的行缺正文才是异常。混成一个数会得出
「客户端能在无正文状态下工作」这种反向结论（2026-12-05 实测：1517 个全是回收站行，
未删除的 1669 个全部有正文）。因此报告分成 `dbOnlyLive` 与 `dbOnlyTrashed`，
且结论优先级里 `dbOnlyLive > 0` 排在「可全量找回」之前。

**侧边栏五档**（2026-12-06 新增，只读统计）：在上面的「云端/本地」四桶之外，再按
`deleted_at` 与正文是否存在拆出五种可见性——`liveWithBody`（未删除有正文）、
`liveMissingBody`（未删除缺正文，真异常）、`trashedWithBody`（回收站里有正文）、
`trashedMissingBody`（回收站残留行）、`orphanBody`（正文在、`sessions` 无行）。
这个维度与「云端有没有映射」正交：一份正文可以既在云端映射里、又属于回收站。
CLI 的 `audit-ownership` 与存储页都直接展示五档计数。

同一轮实测结论（2026-12-05，国内版）：1852 份正文 / 50.87 GB 中 98.7% 有云端映射，
「只在本地且未删除」为 0。真正撑爆磁盘的不是逐字重复（逐行校验 0 组完全相同），而是
**跨账号复制**：321 个多成员组覆盖 88.4% 体积，其中 28 个组各有 13 个成员（等于账号数），
单组最大 11.62 GB，共享前缀冗余上界 37.6 GB（74.9%）。

**复制总量闸**因此加在复制路径上（`session/copy_path.rs`）：单文件上限之外，再加
`WB_SWITCH_COPY_TOTAL_MAX_GB`（默认 20）限制单次新增总量；已有目标成员的条目豁免。
超限即拒绝，并在文案里指路零拷贝的「迁移到本账号」。界面在勾选时就显示合计体积。

## 3.8 会话正文压缩 trim 与接续副本 handoff（2026-12-05）

**为什么存在**：客户端**不会**从云端拉回缺失正文（实测否证：`workbuddy.db` 无消息表，
映射只有 id 路由，客户端缺失检查只覆盖旧式无连字符 id）。所以正文不能删、也不能搬走，
只能在本地压。而同一段对话常被复制到十几个账号（实测 28 组各 13 成员、单组最大 11.9 GB），
每组只有 1 份需要保留完整历史，其余只需要「接着聊」的近期上下文。

### trim：每组留 1 份完整，其余截为最近 N 轮用户消息

| 决定 | 理由 |
|---|---|
| 按**用户轮次**而非行数切 | 实测某对话最后 100 行里 68 行是工具调用、仅 1 条 user —— 那是「一个巨大 agent 回合的尾巴」，拿它接续等于没有上下文 |
| 保留**最新那份**完整 | 继续用过的副本内容最全；按 mtime 判定，不按体积 |
| **分叉组一律拒绝** | 各副本截断后体积差 1.3–13 倍，或正文末条时间戳不一致，说明它们不是同一段对话，截断丢的是各分支独有历史（mtime 会被复制/回滚改掉，末条时间戳是内容事实） |
| **近期仍在写的组跳过**（默认 15 分钟窗口） | 正在聊的对话不能被截成 3 轮；窗口过后自动恢复，无需人工解除 |
| 执行前备份原件 + manifest 记双侧 sha256 | 回滚时若正文已被继续写过则**拒绝覆盖**并如实报告 |
| 处理记录 `trim-history.jsonl` 与备份解耦 | 删掉备份后仍能认出「哪些组已截过」，否则批量会把整库重复截断一遍 |
| 写路径持**档位操作锁** | 与复制/同步/隔离串行化，避免交错写同一批 jsonl（2026-12-05 审计补） |

三段式接口：`plan_trim_batch`（只读测算，候选挑选的**单一来源**，CLI 与界面共用）→
`execute_trim_batch`（一批一个可回滚父目录）→ `restore_trim`（按清单整批搬回）。
界面入口在「设置 → 存储管理 → 会话正文压缩」，对应 HTTP
`/api/storage/trim-plan｜trim-batch｜restore-trim`。

### handoff：给新账号一份「能接着聊」的最小副本

`plan_handoff`（只读测算）→ `build_brief`（三节简报：硬约束 / 已决策 / 待办，需人工填写）→
`handoff-copy`（写入尾部接续正文 + 复制 + 自动登记关联组）。简报生成有两道质量过滤：
剔除 `<system-reminder>` 等注入块、剔除工具回报并反转义 HTML 实体——不滤则简报全是噪音。
目前**只有 CLI**，界面未接。

## 3.9 已删除会话的恢复与两阶段释放（2026-12-05）

客户端「删除会话」只写 `sessions.deleted_at`，**正文 jsonl 仍留在磁盘**。实测本机
1646 个回收站行里有 **129 个正文仍在、合计 6.50 GB**——它们既不是可用会话，也不是垃圾。

| 动作 | 命令 | 语义 |
|---|---|---|
| 恢复 | `restore-deleted --execute` | 清 `deleted_at`，重启客户端后回到侧边栏；写前备份整库；要求客户端已退出 |
| 释放（一阶段） | `purge-deleted --execute` | 把正文 `rename` 进 `~/.wb-switch/deleted-bodies/<ts>/` + manifest（from/file/bytes），**不删数据、不改数据库行**；磁盘此时不变 |
| 撤销 | `purge-deleted --restore <目录>` | 按清单搬回原位 |
| 释放（二阶段） | 手工删备份目录 | 真正还盘；不做自动化，等人工确认 |

两条硬约束：①只处理「此刻仍 `deleted_at` 非空」的会话，活会话一个都不碰；
②释放路径上不做物理删除——删目录必须由人确认（与「JSONL 永不物理删除」一致）。

## 3.10 账号失败熔断（2026-12-06）

`account_circuit` 是一个**只服务自动刷新**的小状态机：

- 状态：`consecutive_failures` / `paused_until` / `last_failure_at` / `last_error`；
- 落盘：`~/.wb-switch/account_state.json`，键优先 `id`，其次 `uid`、`email`，不写 token；
- 规则：连续 3 次失败 → 暂停 30 分钟；成功一次即清零；暂停期内再失败不延长、不累加；
- 入口：`refresh_account_token` 是自动入口（先查暂停），`refresh_account_token_forced`
  是手动入口；Tauri 命令与 HTTP `/api/refresh-token` 走 forced，保活/惰性刷新/额度查询走自动入口。

为什么不在 `refresh_account_token` 里直接一刀切：用户手动点「刷新」时应该允许立刻重试，
否则一次网络抖动会让按钮看起来坏了 30 分钟。自动路径暂停、手动路径放行，是这条边界的取舍。

## 3.11 同步删除状态（B-16，2026-12-06）

复制路径在解析目标成员时会额外识别「目标账号已软删除的同一逻辑会话」。默认关闭时保持
旧行为（隐藏副本可恢复并复用）；在设置页开启「同步删除状态」并二次确认后，复制/切换
遇到这类目标副本会直接跳过，报告 `skippedDeleted`，不新建 UUID、不把已删内容复活。

配置落在 `~/.wb-switch/sync_delete_config.json`，默认 `{"enabled": false}`；开启的请求
必须带 `confirmed: true`，否则后端直接拒绝。

第二阶段（`delete_propagation`）支持显式传播：`propagate-delete --group` 先只读预览，
返回已删除来源、待传播目标和绑定当前成员/删除状态的 token；`--execute --token` 才写
`sessions.deleted_at`。执行前写 `delete-propagation/<ts>/manifest.json`，记录每个目标
本次写入值；`restore-delete-propagation` 只在当前值仍等于该写入值时恢复。只改行状态，
不删 JSONL、不改 edge mapping，且受 `sync_delete_config.json` 开关约束。

## 3.12 登录态加密与快照切号（2026-12-11 首版；1.0.20 修正合并与复核）

**客户端改了什么**：认证文件从
`%LOCALAPPDATA%\CodeBuddyExtension\Data\Public\auth\workbuddy-desktop.info`
迁到 `<数据根>/auth/workbuddy-desktop.info`（bundle 里 `resolveAuthStorageDirectory(e){join(e,"auth")}`
与 `resolveLegacyAuthStorageDirectory` 并存），令牌字段变成
`{"$wbEncrypted":1,"envelope":…}`（AES-GCM 信封，密钥由 `keyblob` / 系统保护）。
迁移会留下 `<file>.migrated` 标记（内含 `appVersion`）。

**为什么不偷懒按令牌写**：本地无法重建信封。把明文令牌写进加密文件，等于让客户端读到一个
它不认识的格式——既切不动，又会破坏当前登录态。因此 `write_account_to_auth_file_at` 在检测到
信封时**失败关闭**，由上层改走快照。

**两套路径**：
- `auth_file_path_modern()`：`<数据根>/auth/<name>`（5.13+）；
- `auth_file_path_legacy()`：`CodeBuddyExtension/Data/Public/auth/<name>`（旧版）；
- 读：新文件在→新，否则旧；写：新目录存在或 `.migrated` 在→只写新。
- Safe Live Sync 锚点：两种布局父目录都叫 `auth`，**只能**用「路径里有没有 `CodeBuddyExtension`」区分。

**快照切号**（`auth-snapshots/<variant>-<uid>.info`，客户端文件的完整快照）：
1. 关客户端 → 2. 采集当前账号快照 → 3. 用目标快照合并写回 → 4. 回读 `account.uid` 校验 →
   5. 启动客户端后等待实际 `auth.uid` 收敛到目标账号。
   合并规则（1.0.20）：保留当前文件的本机字段，只替换目标 `account` / `auth`；
   `accounts` / `allAccounts` 只保留目标 uid，避免客户端启动时恢复上一个登录身份。
   `$wbEncrypted` 信封原样搬运，不解析、不改写。
快照会**过期**：客户端续期会轮换 refresh token 且只写活动文件，所以后台每 3 分钟把活动文件
同步进当前账号快照；`status` / `auth-audit` 触发时也会保鲜。首次补齐用
`capture-auth-snapshot` 或 `seed-snapshots`（从 `~/.wb-switch/backups/` 里挑最新信封备份回填，
明文备份一律跳过）。

**凭据双轨**：客户端加密登录态只证明客户端可登录，不代表工具账号库里的明文网页授权有效；
积分 / 签到 / 用量查询仍依赖账号库的明文凭据。因此不能用「uid 与当前客户端一致」抑制
`needs_relogin`；明文凭据被网关拒绝时，需要重新 OAuth 网页授权。

**边界**：本工具不解密、不逆向信封；`$wbEncrypted` 存在时保活/签到/积分统计一律停用并说明原因
（继续用旧明文令牌请求只会刷 401 并抬高风控特征）。

## 4. 安全边界

| 边界 | 措施 |
| --- | --- |
| WebUI 监听 | 仅绑定 `127.0.0.1`，并为每次启动生成随机 token |
| DNS rebinding | 校验 `Host` / `Origin` 必须为回环，否则 403（含单测） |
| 备份导出 | WebUI 禁用导出；桌面导出可选口令加密（PBKDF2-HMAC-SHA256 210k + AES-256-GCM） |
| 日志 | 账号标识脱敏（昵称首字符 / uid 前 6 位），不打印邮箱与令牌 |
| 删除 | 统一进回收站，二次确认，默认保留 30 天 |

## 5. 质量门禁（`scripts/`）

| 门禁 | 作用 |
| --- | --- |
| `check-version-consistency.py` | 6 处版本号 + 4 处仓库地址一致 |
| `check-command-routes.py` | Tauri 命令 ↔ 前端调用 ↔ HTTP 路由三方一致 |
| `check-debt-ratchet.py` | 静默丢弃数 / 生产 unwrap / 最大文件行数 / TODO 只减不增 |
| `check-release-assets.py` | 发布资产命名与体积（`--structural` 供发版后验收） |
| `check-portability.py` `check-demo-commands.py` `check-legacy-colors.py` `check-pii.py` `check-repair-ledger.py` | 可移植性、截图演示命令覆盖、旧色回退、隐私扫描、维护状态一致性 |
| `check-local-package.py` | 本地发布包命名/体积/SHA256/latest.json/更新日志结构 |
| `check-cli-safety.py` | 写命令必须解析 `--execute`；搬移类必须有 `--print-script`；软删传播必须有 `--token` |
| `smoke-webui.py` | 真实浏览器断言 `__WB_MOUNTED__`（`--dist` / `--exe`），防白屏 |

CI（`.github/workflows/`）：`test.yml`（门禁 + 三平台测试）、`build.yml`（单文件 EXE）、
`release-smoke.yml`（发版后自动验收：前端挂载 / 资产结构 / EXE 启动存活）。
