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
│ src-tauri  │      │ wb-switch-    │   桌面：Tauri 注册命令 140 个
│ (桌面壳)    │      │ server        │   WebUI：HTTP 路由 121 条 + token 鉴权
└─────┬──────┘      └──────┬────────┘
      └─────────┬──────────┘
        ┌───────▼──────────────────────────┐
        │ wb-switch-core（业务核心，纯 Rust）│
        └──────────────────────────────────┘
```

> 上图为 2026-12-27 门禁实测值（`check-command-routes.py`：注册 140 / 声明 140，HTTP 路由 121 条，前端引用 121 个；命令与路由数随功能增长，以脚本实测为准）。

- **同源双通道**：前端只调 `src/lib/api.ts` 的 `call()`；桌面走 `invoke`，WebUI 走
  `ROUTES` 表映射到 HTTP。两侧命令名必须一致，由 `scripts/check-command-routes.py` 强制。

## 2. 核心模块（`crates/wb-switch-core/src/modules/`）

| 分组 | 模块 | 职责 |
| --- | --- | --- |
| 账号 | `account` `account_circuit` `account_memory` `account_merge` `variant` `oauth` `refresh` | 账号库读写、连续失败熔断、人格/记忆合并、档位（国内版/国际版）、登录与令牌刷新 |
| 切换 | `switch` `auth_file` `auth_transaction` `process` `rate_limit_events` `rotate` | 切号主流程（备份→关客户端→写认证→启动）、切号互斥、频率保护、自动轮换 |
| 会话 | `session`（+ `session/{list,store,rows,identity,equivalent,export,search,canonical,divergence,copy_progress,body_index,copy_path,link_pairs,move_owner}`） | 列表、读取、等价判定、复制、导出、搜索、逻辑会话、差异比对、正文索引、复制路径规划、归属迁移 |
| 会话扩展 | `session_cwd_repair` `session_transcript` `session_handoff` | 工作目录检测与重绑定（备份/回滚/客户端守护）、只读一轮工作摘要与三视图解析、接续副本与交接简报 |
| 关联与分组 | `session_link`（+ `session_link/prune`）`session_groups` `session_pinned` `session_backup` | 跨账号关联、同名分组、置顶同步、DB 快照备份、孤立基线清理 |
| 用量 | `credits` `credit_usage` `official_usage` `token_stats` `limits` `travel` `checkin` | 积分到期、积分消耗统计、官方用量、Token 统计（增量读 + 缓存）、限额台账、国内/国际签到与错峰调度 |
| 宿主适配 | `codebuddy_cli` `codebuddy_ide` `codebuddy_ide_session*` `codebuddy_cn_ide` `vscode_ext` `vscode_session*` `vscode_cn_inject` `jetbrains` `linux_keyring` | CodeBuddy CLI / IDE / VS Code 插件 / JetBrains 的凭据写入与运行进程处理 |
| 运维 | `storage` `session_recover` `storage_audit` `storage_ownership` `storage_quarantine` `storage_dedupe` `storage_trim` `storage_workspace` `session_residual` `config` `error_log` `export_import` `encrypted_backup` `update` `notifications` `http_response` `env_check` | 存储与回收站（含 `kind:files` 多文件条目）、占用审计、正文归属体检、隔离、去重测算、轻量接续、工作区快照审计与清理、残留深度扫描与回收站化清理、路径与原子写、错误日志、导入导出、加密备份、更新检查、环境变量体检 |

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

**上游变迁与本 fork 的取舍（2026-12-27）**：原上游 `changexbc/workbuddy-switch` 已 404；
`wsyh4567/workbuddy-switch` 是 2026-08-19 冻结的原始源仓库；活跃维护线为
`zhujinrun/workbuddy-switch`（v0.1.63–0.1.67，首个提交 b71c435「接手维护」）。
两 fork 的架构已分叉（上游按成员原生快照切号、用 session 表多账号列表；本 fork 用
`~/.wb-switch/auth-snapshots/` 快照 + 加密快照 mergeAuth）。上游结论供参考但不直接照搬：
OAuth 扫码凭据切入客户端可能被平台吊销（236eb6a）——本 fork 加密客户端只走快照还原，
明文旧客户端仍写 token；本 fork 同步判定的归一规则是「只替换本副本 sessionId，其它 sessionId
保留为保守差异」，与上游「同时归一双方 id」不同，改动会牵动全部同步 verdict，刻意保持。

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
   合并规则（1.0.20 起保留本机字段合并；**1.0.21 起保留多账号列表**）：保留当前文件的本机字段，只替换目标 `account` / `auth`；
   `accounts` / `allAccounts` 合并保留（current ∪ 目标 ∪ 目标自身，按 uid 去重、目标排首位），
   **只给目标标 `lastLogin=true`**（客户端多账号列表读这两个数组，按 `lastLogin` 判定当前身份；
   旧版过滤成只剩目标 uid 会把客户端已登录的第二个账号从列表里抹掉）。
   快照自动采集与保鲜遍历全部档位（cn / ai），不再只处理第一个已登录档位。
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

## 3.13 账号发现、健康细分、目录修复、残留回收与会话查看器（2026-12-27）

- **本机登录账号闭环**：账号页恢复「导入本机账号 / 导入本机国际版账号」按钮后，再加一层自动发现：
  按当前档位比对 `get_status` 的本机 `uid` 与账号库（`account.id` 也认作匹配键），未入库显示横幅与一键导入。
  **只提醒、不自动写库**；`status.variant` 与页面档位不一致时不出提示。设置页快照总览把已有/缺失快照账号
  都按档位解析为显示名并逐条展示。
- **账号健康细分**：`src/lib/account-health.ts` 纯函数判定 `revoked / relogin / expired / fetch_error /
  enterprise_quota / ok`（优先级从高到低），`expiresAt` 兼容秒级与字符串时间戳；账号卡片显示单个最高优先级徽标，
  账号页支持按状态筛选（含「需关注（全部异常）」）。
- **本地 id 主键口径**：账号库每条记录必有本地 UUID `id`（`upsert_collected_account` 与 `upsert_account_in`
  都会在缺失/冲突时生成并保留已有 id）。身份匹配规则：显式带档位时按「uid + 档位」，uid 为空才回退真实邮箱；
  刷新回写缺档位字段时按 uid 匹配并继承已有档位（否则会重复追加，issue #111）。**任何情况下**非空 uid 不同
  的账号不会仅凭外部带来的同 `id` 互相覆盖，追加时若 `id` 已被占用则换发新 UUID。故不采用「纯 id 匹配、
  uid 只做参考」的激进改写（那会破坏无 id 旧记录与刷新回写收敛）。
- **工作目录修复（`session_cwd_repair.rs`）**：移植上游 zhujinrun 最新版（含空间目录集合判定、空目标显式跳过、
  迁移附属数据、完成后自动关弹框等修复），本地核对 `sessions.space_id / is_playground`、`spaces`、
  `space_folders`、`workspaces` 表均存在。写前 SQLite 在线备份，事务更新 + 正文/附件迁移 + 侧边栏快照两阶段写入，
  失败按备份回滚 DB 与已迁文件；对外只暴露 `apply_repair_with_restart`（自动关客户端 → 修 → 重启，修复失败也恢复现场）。
  不改 `session_links.json`（关联表不存 `cwd`）。UI 入口在会话页工具栏（显式选择国内/国际档），**不另建**
  上游的 `SessionManagerPage`，避免与现有会话组管理页重复。
- **空间残留深度清理（`session_residual.rs`）**：扫两类——DB 中 `deleted_at > 0` 的软删会话残留产物，与 DB 中
  完全无记录的孤立产物（正文、`.file-rollback.ndjson`、`<sid>/` 子目录等，按 `<36位UUID>` 或 `<UUID>.*` 识别）。
  与 `storage.rs` 原有「孤儿正文回收」互补（后者只搬软删会话的正文 jsonl）。
  **上游执行层是 `remove_file`/`remove_dir_all` 硬删除，本仓库改为移入 `trash/` 正式多文件回收站条目
  （`kind: "files"` + `meta.json`）**：可在存储管理恢复、受 30 天保留期自动清理。注意：这里写进 `trash/` 的是
  **符合回收站格式的正式条目**，与 DEVELOPMENT.md「临时暂存目录不得放 `trash/`」并不冲突（那条禁的是无合法
  `meta.json` 的暂存目录，会被清理器误删）。
  额外三道安全闸（仅加在公开入口，底层执行函数保持纯逻辑可单测）：① 客户端运行中一律拒绝清理（防新建 jsonl
  尚未落库被误判孤立）；② 24 小时内仍有修改的孤立产物拒绝清理；③ 执行时重扫确认仍为残留 + 逐路径 canonicalize
  锚定 `projects/` + 不碰符号链接。UI 文案明确「移出项目目录 ≠ 立即释放磁盘，清空回收站后才释放」。
- **会话记录三视图（`session_transcript.rs`）**：只读解析成员 jsonl，按真实用户发言切分轮次（工具回显、
  `<local-command-stdout>` 等不另开新轮），输出「全部（一轮一行）/ 对话 / 改动」三视图与多关键词 AND 会话内查找。
  用户文本解包 `<user_query>`；注入块按标签区间精确删除（**不用简报脚本的按词过滤**，否则会吃掉紧贴标签的首尾词
  与代码中的 `<`/`>` 比较符）；失败数按 `status=failed/error` / `output.error` / 文本最后出现的 `Exit Code: N != 0`
  判定。流式读取封顶 128 MB / 12 万行、单行解析封顶 4 MB、每轮用户/助手文本封顶，坏行容错计数并展示提示。
- **界面宿主可用性边界**：`session-cwd-repair-dialog.tsx` 与 `session-residual-cleanup-dialog.tsx` 目前
  按 `api.isDesktop()` 只在桌面版界面开放（避免 WebUI 下调用系统目录选择器插件出错）；后端对应 Tauri 命令与 HTTP POST
  路由均已就绪并通过契约门禁，WebUI 后续放开弹框即可复用。`session_transcript`（记录视图）与 Token CSV 导出无桌面限制，两端均可用。
- **上游与外部建议的取舍补充**：
  - `upstream` remote 已从 404 的 `changexbc` 改指 `zhujinrun/workbuddy-switch`，临时 `zhujinrun` remote 已删除；
    62 个提交仍不整包 merge（分叉过大），按模块移植（本轮移植 cwd-repair 全系列与残留扫描器）。
  - Token 统计的热力图（53 周）与缓存命中率本仓库**早已具备**（`TokenStatsPage`），不重复造；本轮补了缺失的明细 CSV 导出。
  - 业务接口域名已按 `api_base_for(account)` 分派（区分 `www.codebuddy.cn` / `www.workbuddy.cn` / 国际版端点，并校验
    OAuth token 签发域），不盲改上游 `a55c4d2` 涉及的正常工作接口。
  - 不加「auth 文件 mtime 外部改动即拒绝切号」闸：客户端自己续期 token 也会改 mtime，加此闸会误伤正常切号。
    「写前校验身份」已由快照按 uid 命名、写后回读 `account.uid` 校验、凭据归属保护共同覆盖。
  - 仍未做（明确留作独立专项）：`accounts.json` 整体加密存储（涉及所有读取方与跨机备份导入导出协议）、上游
    `workbuddy_auth` 原生快照模型与 `736959e`（约 1800 行刷新链重写，与本仓库凭据归属跳过逻辑冲突，需专项对账）、
    上游 IDE 切号同步明文凭据 `4f35040`（IDE 场景独立模块，本轮未改 IDE 链路）、仅会话关联模式 `436dfc9`。

## 3.14 国内 / 国际双版签到与活动门控（2026-12-27，纳入 1.0.21）

- **能力边界**：`WbVariant::supports_checkin` 对 `Cn` 与 `Ai` 均返回 `true`（前端 `variantSupportsCheckin` 同步放开）。
  国际版自官方 **5.12.5（2026-12-15）** 起上线签到活动（`yetone/magpie` 源码注释与 5.12.5 官方抓包确认；本仓库此前
  2026-09-17 因旧接口未开放而硬关）。派猫猫旅行/成长中心（`supports_travel`）仍仅国内版开放。
- **路径与积分接口分离**：签到使用独立的 `WbVariant::checkin_paths(suffix)` —— 两档位都先走
  `/v2/billing/meter/<suffix>`（含 `daily-checkin` 与 `checkin-activity-status`），国际版保留 `/billing/meter/<suffix>`
  作为**仅 HTTP/业务码 404**（`is_route_missing`）才回落的兜底；401/403/业务码/传输错误一律不回落。
  积分接口 `billing_paths` 不改（国际版余额仍先 `/billing/meter`）。
- **域名白名单与官方抓包请求头**：`checkin_api_base(account)` 按 `account.domain` 白名单分流——仅精确等于
  `codebuddy.ai` 或 `*.codebuddy.ai` 才用 `https://www.codebuddy.ai`，其余（含空域、伪装后缀 `codebuddy.ai.evil.com`）
  一律用 `https://www.workbuddy.ai`，绝不把原始 domain 直接拼进 URL。国际版请求头用 `ai_checkin_headers` 复刻官方桌面抓包
  （Electron UA、`X-Client-Version: 5.12.5`、`X-Client-Platform: windows`、`X-Client-Product: workbuddy-ai`、每次独立的
  32 位 hex `X-Request-ID`、`X-Domain`/`X-User-Id`；有 `device_token` 发 `X-Device-Token`，否则按 uid 用 `sha256` 稳定派生
  `X-Machine-ID`/`X-Session-ID`），不携带 `Origin`/`Referer`/`X-CodeBuddy-Request` 等网页头。国内版请求头与基址逐字不变。
- **活动状态门控（`active`）**：国际版状态查询 `checkin-activity-status` 解析 `data.active`：`active=false` 或
  `10001` 命中「未开启/未开放/未开始/已过期/已结束」文案时返回 `{ok:true, active:false, inactive:true}` 且**不带**
  `todayCheckedIn` 布尔值（前端不会误显「今日未签到」）。`decide_from_status` 对国际版返回 `Inactive` 决策；国际版
  `statusUnsupported` 一律返回 `Error` 而不像国内版那样盲提交。正常 `active=true` 时返回 `todayCheckedIn` 及可选的
  `dailyCredit` / `todayCredit` / `streakDays` / `endTime`。
- **账号资格预检（网络前短路）**：`account_checkin_skip` 在 `ensure_fresh_token` 之前拦截：企业号（`is_enterprise_account`：
  `enterpriseId` 或 `type ∈ {ultimate, exclusive}`）→ `skipped/enterprise_account`；`$wbEncrypted` 信封 → `skipped/encrypted_envelope`；
  国际版缺明文 `access_token` → `skipped/missing_token`。`allows_auto_checkin` 同步排除企业号与信封号，且参与托盘待签判定。
  前端 `SettingsPage` 逐账号开关与 `AccountsPage` 卡片手动签到菜单均对企业号隐藏。
- **刷新与风控分类（`10001` 按文案三分）**：`skips_refresh_before_retry` 在 `is_unauthorized` 之前短路国际版的
  业务码（`1001/1002/1003/10001/10085/41000/40901`）与风控（`11140`、`"11-128"`、`request illegal`、`unapproved channel`），
  防止「活动已过期」里的「过期」字样触发 `is_unauthorized` 白刷 token；真正的 `401`/`40100`/`403` 仍允许一次 token 刷新后重发。
  `classify_checkin_response` 把 `code=10001` 细分为：已签文案 → `already`；未开启/结束或企业不支持 → `inactive`；
  「稍后重试/系统繁忙」等瞬时错误 → 普通 `error`（不误判活动关闭，保留后续重试）。
- **不污染 `todayFailed` 的当日终结状态**：`credit_usage.rs` 把当日日志中任何非 `success/already` 行计为 `todayFailed`。
  因此 `inactive` 与 `risk_control` **都不写 `auto_checkin_logs.json`**，改写入独立的
  `~/.wb-switch/checkin-daily-state.json`（结构 `{"date":"YYYY-MM-DD","entries":{"<accountKey>":{"result","ts"}}}`，
  不含 token/邮箱；`atomic_write` 原子落盘 + 损坏自愈）：`risk_control` 当日立即终结自动签到；`inactive` 在本地 **12:00 前**
  视为暂定（随 30 分钟恢复周期复核，活动可能当天晚些开放），12:00 起视为当日终结。`run_checkin_cycle` 过滤已终结账号，
  `all_accounts_checked_in_today`（托盘）把已终结账号视为已处理；**手动入口**（单账号签到、`run_checkin_all`）不读该拦截表，
  每次实时查询服务端。`inactive` / 风控 `skipped` 也不触发 5 分钟快速重试（`had_errors` 只在 `result=="error"` 时置位）。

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
