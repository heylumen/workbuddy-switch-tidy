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

## Remaining

| ID | Issue | Notes |
|---|---|---|
| SWITCH_FIELD_TEST | 快照式切号尚未真机实测 | 切号会 `taskkill` 全部 `WorkBuddy-app.exe`，不能在会话内跑；需独立终端/桌面 EXE 验证「切过去 → 切回来」 |
| SNAPSHOT_COVERAGE | 17 个账号中仍有 7 个无快照 | 只能各登录一次（工具会自动采集） |
| TOKEN_FEATURES_OFF | 加密客户端上保活/签到/积分统计不可用 | 需官方 token 通道才能恢复；解密属逆向红线，不做 |
| AUTH_WEB_CRED_DUALITY | 客户端加密登录态有效 ≠ 工具明文网页凭据有效；积分接口可能 401 | 不能用当前客户端 uid 抑制 `needs_relogin`；受影响账号需重新 OAuth 网页授权 |

## 本轮否证/约束（记录以免重走）

- 不要试图把明文令牌写回加密认证文件（客户端无法识别，且会破坏现有登录态）。
- 不要从 `accounts.json` 的 `auth_raw` 还原 cn 账号：实测 17 个 cn 条目**没有** `auth_raw`。
- 客户端旧路径的历史 `.info`（8 月）令牌早已失效，不作为回填来源。
