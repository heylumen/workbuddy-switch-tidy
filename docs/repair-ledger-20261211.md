# 修复台账 — 2026-12-11（WorkBuddy 5.13+ 加密登录态适配）

> 本轮起因：客户端升级到 5.13.1 后，`workbuddy-switch` 出现「状态显示上一个账号 /
> 切号看起来成功但客户端不变 / 后台刷 12153 refresh token revoked」。

## Fixed

| ID | Issue | 修复 | 提交 |
|---|---|---|---|
| AUTH_PATH_MOVED | 客户端把认证文件迁到 `<数据根>/auth/`，工具仍读 `CodeBuddyExtension/...`，状态显示旧账号、切号写到无人读的位置 | `auth_file_path()` 改为新优先/旧回落；新增 `auth_file_path_modern/legacy`；写入目标按「新目录或 `.migrated` 存在」判定，旧路径只读 | `e67d914` |
| AUTH_LAYOUT_ANCHOR | Safe Live Sync 用父目录名判断布局，但两种布局父目录都叫 `auth`，legacy 被误判成新布局（单测当场抓到） | 改为检测路径里是否含 `CodeBuddyExtension` | `e67d914` |
| AUTH_ENCRYPTED_WRITE | 5.13 令牌是 `$wbEncrypted` 信封；按 token 改写会把明文塞进客户端读不懂的文件 | 检测到信封即**失败关闭**，交上层走快照 | `e67d914` |
| AUTH_SNAPSHOT_MODEL | 加密客户端无法按令牌切号 | 新增整份快照：关客户端 → 采当前 → 目标快照覆盖 → 回读 uid 校验；无快照时给「先登录一次」指引 | `e67d914` |
| REFRESH_401_STORM | 加密客户端上仍用 `accounts.json` 里的旧明文令牌刷新，持续 401（12-09 起 195 条 12153） | 检测到加密登录态直接短路，界面改提示「自动刷新停用」而非「需要重新登录」 | `e67d914` |
| AUTH_SNAPSHOT_STALE | 快照若停在登录那一刻，客户端轮换 refresh token 后切过去会提示重新登录 | 后台每 3 分钟保鲜；`status`/`auth-audit` 触发时也保鲜 | `18a26ee` |
| AUTH_SNAPSHOT_BOOTSTRAP | 加密客户端要求每账号登录一次才能有快照 | `capture-auth-snapshot` + 自动采集 + 设置页按钮 | `60ca996` |
| SNAPSHOT_SEED | 用户质疑「必须所有账号登录一遍？」 | `seed-snapshots` 从 `~/.wb-switch/backups` 按 uid 取最新**信封**备份回填；明文备份跳过；实测 21 份备份覆盖 10 账号，17 个账号已有 10 个快照 | `2f2c0ee` |
| NICKNAME_DOUBLE_MASK | 客户端 skeleton 的昵称已脱敏（`192****1033`），再套一层变 `1**********`，看着像读错账号 | 含 `*` 原样输出 | `73404b2` |
| VERSION_NOT_BUMPED | 1.0.18 已发布，兼容性修复需要独立版本号 | 八处版本号统一 1.0.19，README 如实标注「构建中，最新已发布仍为 1.0.18」 | `73404b2` |
| DESKTOP_LOOP_GAP | 快照自动采集只加在 server，桌面 EXE 用户享受不到（打第一版包时发现） | 同步加到 `spawn_background_loops` 并重打包 | `8b4c4fc` |
| AUTH_SNAPSHOT_MERGE | 加密快照整份覆盖，可能把旧账号列表/本机字段一起带回去；文件写对也不代表客户端接受 | 移植 Koi `mergeAuth`：保留当前本机字段，只替换目标 account/auth，过滤 accounts/allAccounts；启动后等待实际 uid 收敛 | `SQUASHED` |
| SECURITY_DEPS | `cargo audit` 报 3 个依赖漏洞：serde_json 三连、rustix、yanked serde 1.0.229 | serde_json 1.0.157、rustix 1.1.6、serde 1.0.230；`cargo audit` 0 漏洞，npm audit 0 | `SQUASHED` |
| SECURITY_POLICY | GitHub Security 页无安全策略与公开公告 | 新增 `SECURITY.md`：私密报告入口、范围、凭据报告要求 | `SQUASHED` |
| AUTH_MULTI_ACCOUNT_LIST_TRUNCATED | 1.0.20 `merge_auth_documents` 把 `accounts`/`allAccounts` 只留目标 uid；客户端多账号显示读这两个数组 → 切一次号后列表只剩一个账号（「已登录两个账号只显示第一个」） | 合并 current ∪ target ∪ 目标，按 uid 去重、目标排首位，只给目标标 `lastLogin=true`；旧断言改为保留多账号 + 新增连续切换用例 | `SQUASHED` |
| AUTH_SNAPSHOT_LOOP_FIRST_VARIANT_ONLY | `capture_auth_snapshot_if_missing` / `refresh_current_snapshot` 用 `find_map([Cn, Ai])` 只处理第一个已登录档位：国内版在线时国际版快照永不采集/保鲜（实测 `ai-*` 快照 0 个） | 逐档位遍历；抽出可注入 `_for` 版本；新增两档同时登录的采集/保鲜用例 | `SQUASHED` |
| IMPORT_LOCAL_NO_UI | `fb34ae0` 移除导入本机入口后 `import_local` 无 UI 调用方：客户端里登录的第二个账号不会自动进入账号库，也没有按钮导入 | 账号页恢复「导入本机账号 / 导入本机国际版账号」按钮，调用既有 store.importLocal | `SQUASHED` |
| TOKEN_STATS_CLIPPY_LINT | `(input>0).then(\|\|…)` 在 clippy 0.1.101 报 `unnecessary_lazy_evaluations`，使 workspace `-D warnings` 变红（改动前就存在） | 改为显式 if/else（移植上游 zhujinrun 77bc09a） | `SQUASHED` |
| ACCOUNT_IDENTITY_UID_ONLY | `upsert_collected_account` 只比 uid：同一手机号/邮箱同时登录国内版与国际版时，后登录的一档覆盖另一档的账号记录（登录 → 列表少一条） | 有档位信息时按「uid + 档位」匹配；再次采集缺档位字段仍按 uid 命中并继承已有档位；新增用例 `same_uid_in_other_variant_does_not_overwrite` | `SQUASHED` |
| LAUNCH_INHERITS_PARENT_JOB | Windows 启动 WorkBuddy 继承本进程作业/进程树，本进程被清理时连带终止客户端与对话 | 移植上游 eb55758：BREAKAWAY_FROM_JOB + DETACHED_PROCESS + NEW_PROCESS_GROUP，作业禁止 breakaway 回退 explorer.exe；新增标志用例 | `SQUASHED` |
| REFRESH_RACES_LIVE_CLIENT | 自动刷新/保活会对「官方客户端正在登录并运行的账号」再刷 refresh token → 两边轮换同一凭据链互相作废（12153 revoked） | 自动刷新入口检测「客户端运行中且当前登录 uid == 本账号 uid」时跳过并标 refresh_skipped（不改 needs_relogin）；手动强制刷新不受影响；新增 5 断言用例 | `SQUASHED` |

| ACCOUNT_HEALTH_ONLY_TWO_STATES | 卡片只有「需重新登录 / Token 过期」两态：已确认吊销与普通重登混淆、刷新/积分取数失败与企业配额异常无区分、无状态筛选 | 5 态细分（已确认吊销 / 需重新登录 / Token 过期 / 刷新或积分取数失败 / 企业配额异常）+ 正常；卡片单徽标带判定依据 tooltip；账号页新增状态筛选（含「需关注（全部异常）」） | `SQUASHED` |
| LOCAL_LOGGED_IN_NOT_DISCOVERED | 恢复了手动「导入本机」按钮，但用户不知道当前客户端登录的账号未入库（国际版只显示第一个账号的诱因之一） | 账号页按当前档位比对 auth uid 与账号库，缺失显示横幅（账号名 + 短 uid）并附一键导入按钮；不静默写库，status 档位不一致不提示 | `SQUASHED` |
| SNAPSHOT_MISSING_UID_ONLY | 设置页快照总览与缺快照名单只显示一排短 uid，用户看不出哪个账号缺快照 | 按档位从账号库解析显示名：已有快照行显示「账号名 + 短 uid」；缺快照账号逐条列出卡片（未入库账号单独标注） | `SQUASHED` |
| UPSERT_ACCOUNT_ID_VARIANT_GAP | upsert_account_in（刷新回写）uid 回退匹配不看档位；同 id 不同非空 uid 会整行覆盖别人账号；追加时不查 id 是否已被占用 | 显式带档位时 uid 匹配与 id 匹配都限定同档；同 id 非空 uid 不同视为外部冲突回退 uid 匹配或换发新 UUID 追加，保证本地 id 主键唯一 | `SQUASHED` |
| TOKEN_DETAIL_NO_CSV | Token 统计已有热力图与缓存命中率，但请求明细只能分页看，不能导出 | 明细弹框新增导出 CSV（导出全部已加载行而非仅当前页），带 UTF-8 BOM、引号/换行转义与公式注入防护 | `SQUASHED` |
| SESSION_CWD_CANNOT_REBIND | 项目文件夹搬移后，客户端只能改空间目录，无法改单会话 sessions.cwd，正文与侧边栏快照仍挂旧路径 | 移植上游最新目录修复模块（35 用例）：自动检测/旧目录检索/手工覆盖，在线备份 DB + 事务改 cwd + 迁移正文及 rollback/acp/子代理目录 + 更新侧边栏快照，失败补偿回滚并带客户端关闭重启守护；会话页工具栏入口 | `SQUASHED` |
| RESIDUAL_SIDECARS_UNCOVERED | 原孤儿正文回收只搬已软删会话的正文 jsonl，漏掉 .file-rollback.ndjson、子代理目录与数据库已无记录的表外孤立文件；上游方案为不可恢复硬删除 | 移植上游扫描器并改造执行层为写入 ~/.wb-switch/trash 多文件回收站条目（可恢复、30 天到期清理）；加三道安全闸（运行中拒清、24h 内新写入孤立文件拒清、重扫与 projects 锚定），UI 如实标注「清空回收站后才释放磁盘」 | `SQUASHED` |
| TRASH_FILES_PARTIAL_LOSS | 原多文件回收站条目恢复在部分失败时仍删除整个条目目录（未恢复文件永久丢失），stored 无越界校验，且仅 rename 跨卷直接失败 | 抽出 restore_files_entry：stored 单层文件名白名单、rename 失败回退跨卷复制后删源、部分失败保留未恢复项 meta 与数据供重试 | `SQUASHED` |
| LINUX_AUTH_TXN_ANCHOR_MISSING | 主干自 12-12 起 CI cargo test (ubuntu-latest) 必败并因矩阵 fail-fast 取消其余检查，卡死 PR 合并：测试夹具未建客户端安装锚点目录，撞上 1.0.20 Safe Live Sync 拒绝凭空创建目录守卫 | 测试 worker 按 auth_path 布局预建 CodeBuddyExtension 锚点或数据根目录（只限 wb-switch-auth-test- 前缀临时目录）；本地集成测试 7/7 通过 | `SQUASHED` |
| SESSION_THREE_VIEW_MISSING | 会话查看只有列表与最近几条预览，缺「全部/对话/改动」三视图、一轮工作摘要与会话内查找 | 新增只读模块 session_transcript（7 用例）与记录视图弹框：一轮一行摘要（步数/命令/文件改动/失败红点/耗时）、默认展开对话、改动过滤、多关键词 AND 查找；流式预算上限与坏行容错；成员卡片「记录视图」入口 | `SQUASHED` |
| BACKUP_TEST_PID_PASSWORD_LEN | encrypted_backup 测试口令为 {tag}-{pid}：进程 PID 只有 1~3 位时凑不够 8 位下限，导致 7 条单测在低 PID 或容器 CI 下随机失败 | 测试口令改为固定长前缀加 PID 拼接（任意 PID 位数均远超 8 位） | `SQUASHED` |
| AI_CHECKIN_UNSUPPORTED | 国际版自官方 5.12.5（2026-12-15）起已有签到活动（5.13.4 实测 active=true、每日 25 积分、活动窗口至 2026-12-31），但工具仍沿用 2026-09-17 旧结论把国际版签到硬关（supports_checkin 仅 Cn，状态查询直接返回 statusUnsupported，手动/一键/自动全部跳过） | supports_checkin 放开至 Cn+Ai（旅行仍仅 Cn）；新增独立 checkin_paths（/v2 优先、仅 404 回落，billing_paths 积分路径不动）与域名白名单 checkin_api_base、官方抓包画像 ai_checkin_headers；checkin-activity-status 按 active 门控（Ai statusUnsupported 不盲提）；企业/信封/缺明文 token 在网络前跳过；业务码与风控码（10001 按已签/未开放/稍后重试文案细分，11140/11-128 风控）先于 is_unauthorized 短路绝不误刷 token；inactive 与风控写入独立 checkin-daily-state.json（12 点前 inactive 暂定、风控立即当日终结），不写 checkin 日志污染 todayFailed，手动入口实时查状态不受拦截；前端开放 AI 签到入口、分结果 toast 与汇总，设置页与卡片对企业号隐藏个人签到；单测改为纯函数与预检短路断言零触网 | `SQUASHED` |

## Remaining

| ID | Issue | Notes |
|---|---|---|
| SWITCH_FIELD_TEST | 快照式切号 A→B→A 真机回归待用户确认 | 1.0.21 已发布（保留客户端多账号列表修复与凭据归属保护已上线），线上 release-smoke 与 EXE 启动存活通过；仍待用户在桌面 EXE 实测切过去再切回，并确认客户端两个账号都在列表里（切号会关闭客户端，不能在会话内跑） |
| SNAPSHOT_COVERAGE | 部分账号仍缺登录态快照 | 2026-12-27 实测账号库 23 个账号（国内 21 / 国际 2），已有快照 18 份（cn 17 / ai 1），仍缺 5 个（cn 4、ai 1）；设置页已按名称逐条列出，各登录一次即可自动采集 |
| TOKEN_FEATURES_OFF | 加密客户端上保活/签到/积分统计不可用 | 需官方 token 通道才能恢复；解密属逆向红线，不做 |
| AUTH_WEB_CRED_DUALITY | 客户端加密登录态有效 ≠ 工具明文网页凭据有效；积分接口可能 401 | 不能用当前客户端 uid 抑制 `needs_relogin`；受影响账号需重新 OAuth 网页授权 |

## 本轮否证/约束（记录以免重走）

- 不要试图把明文令牌写回加密认证文件（客户端无法识别，且会破坏现有登录态）。
- 不要从 `accounts.json` 的 `auth_raw` 还原 cn 账号：实测 17 个 cn 条目**没有** `auth_raw`。
- 客户端旧路径的历史 `.info`（8 月）令牌早已失效，不作为回填来源。
