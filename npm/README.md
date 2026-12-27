# workbuddy-switch-tidy（npm / WebUI 包说明）

WorkBuddy、CodeBuddy IDE、CodeBuddy CLI 与 VS Code CodeBuddy 插件账号切换工具，浏览器中操作（webui），四者均支持国内版 / 国际版，并提供积分到期与 Token 用量监控。同时提供桌面 App（Tauri）版本。

多账号共享登录态，一键切换 WorkBuddy 登录账号。**会话复制**：把当前账号的会话以新 id 复制给目标账号，源账号数据不受影响，云端归属目标账号。

> **本包尚未发布到 npm。** 包名为 `workbuddy-switch-tidy`（与仓库同名），npm 上的
> `workbuddy-switch` 属上游项目，两者不可混用。正式分发请用
> [本仓库 Release](https://github.com/heylumen/workbuddy-switch-tidy/releases) 的单文件 EXE。
>
> 原上游 GitHub Pages 演示站已随上游仓库关闭不可用；本地演示可用源码根目录的演示模式运行（详见根目录 README）。

## 快速开始

### 本地运行 WebUI / CLI（当前唯一方式）

**切勿执行 `npm i -g workbuddy-switch`**：该 npm 包名属于上游第三方项目。本仓库包名 `workbuddy-switch-tidy` **尚未发布到 npm**。在仓库根目录执行：

```bash
npm ci && npm run build
cargo build --release -p wb-switch-server
# 产出的 CLI / WebUI 二进制为 target/release/wb-switch(.exe)，默认子命令为 serve
./target/release/wb-switch serve     # 启动本地服务 + 自动打开浏览器（--no-open 不自动打开）
./target/release/wb-switch status    # 终端查看当前账号
```

如要在本机测试包内脚本包装，可在仓库根目录执行 `npm install ./npm`（仅本机离线安装，不发布到远端）。

### 桌面 App（推荐日常使用）

从 [本仓库 Releases](https://github.com/heylumen/workbuddy-switch-tidy/releases/latest) 下载 **Windows 单文件 EXE**（`workbuddy-switch-tidy_<版本>.exe`，便携免安装）。macOS / Linux 桌面版需从源码 `npm ci && npm run tauri build` 构建；未签名应用若在 macOS 被隔离，可对**自构建的 `.app`** 执行：

```bash
xattr -rd com.apple.quarantine "<路径>/<App 名>.app"
```

应用能启动但切换账号时提示无权限，请参阅下方 [macOS 权限说明](#macos-权限说明)。

## 功能

| 模块 | 说明 |
| --- | --- |
| 账号管理 | OAuth 扫码登录、导入本机账号、导入导出账号、删除账号（账号导出仅桌面版）；本机未入库登录态横幅提醒 |
| 账号切换 | 快照切号保留客户端多账号列表，双档快照自动保鲜；账号状态 5 态细分与筛选 |
| 会话复制 | 把当前账号勾选的会话复制给目标账号，源账号数据不受影响 |
| 积分到期查询 | 自动查询每个账号的积分剩余量与到期时间；7 天内到期高亮，并按紧迫程度排序、标注「建议优先使用」 |
| 签到 | 国内版与国际版均支持手动、一键与自动签到；国际版按活动 `active` 开关门控（5.12.5+），企业号、加密信封凭据与风控账号安全跳过 |
| 积分统计 | 汇总官方请求用量：总览、近 30 天趋势、模型分类、账号消耗与请求明细 |
| Token 统计 | Token 总览与趋势、缓存命中率、活跃热力图、项目/模型 Top 10；请求明细导出 CSV |
| 限额台账 | 频率限制与重置倒计时，区分国内版 / 国际版并支持档位筛选 |
| 会话记录视图 | 「一轮工作一行摘要」+「全部 / 对话 / 改动」三视图 + 会话内查找（桌面与 WebUI 均可用） |
| CodeBuddy CLI | 与 WorkBuddy 复用同一账号库，默认账号独立；切换后立即生效，无需重启 CLI |
| CodeBuddy IDE | 支持切换 CodeBuddy IDE 桌面客户端账号，与 CodeBuddy CLI 相互独立 |
| VS Code CodeBuddy 插件 | 支持切换 VS Code 内的 CodeBuddy 插件账号；VS Code 运行时可自动关闭并在写入后重新打开 |
| 插件会话复制 | 切换插件账号时，可把当前插件账号的会话复制给目标账号（加法，源账号不变） |
| 自动轮换 | 后台把积分最紧迫的账号设为 CodeBuddy CLI 后续启动账号；检测到 CLI 会话运行时会跳过 |
| 更新检查 | 从 GitHub Releases 检查新版本；发现后打开发布页手动下载单文件 EXE（不做应用内安装） |
| 权限检测 | macOS 授权引导（App 管理 / 完全磁盘访问拖拽授权 + 自动检测） |

## 使用

1. **添加与导出账号**：账号页 →「OAuth 扫码登录」「导入备份」；「导出」可将勾选账号备份为 JSON
2. **切换账号与账号信息**：账号卡片 →「切换」，可勾选复制当前会话；「账号信息」可给账号添加备注，并选择卡片上显示账号名 / 手机号 / 备注
3. **查看积分与统计**：账号页自动查询各账号积分到期情况，点「刷新积分」手动更新；侧栏进入「积分统计」「Token 统计」查看用量明细
4. **切换各客户端账号**：CodeBuddy CLI、CodeBuddy IDE、VS Code CodeBuddy 插件均可在账号卡片一键切换；其中 VS Code 插件支持在弹窗中勾选复制当前账号的会话。CodeBuddy IDE 首次使用前需先手动打开并登录一次
5. **自动轮换**：设置 → CodeBuddy CLI 自动轮换，开启后按积分紧迫程度自动设置默认账号
6. **更新**：设置页检查公开 GitHub Releases 后跳转本仓库发布页下载新版单文件 EXE；WebUI 本地构建版通过更新源码后重新构建升级

## macOS 权限说明

切换账号需要写入 WorkBuddy 认证文件，macOS 要求授权「App 管理」（或「完全磁盘访问」）：

1. 首次切换报「无权限」时，点「打开系统设置」
2. 优先在 **App 管理** 里打开 workbuddy-switch 开关；若没有，则去 **完全磁盘访问** 把 workbuddy-switch 拖进带箭头的框
3. 授权后重启本应用生效；设置页「权限检测」可随时验证

> webui 模式：由启动服务的终端进程权限决定；若终端已授权完全磁盘访问则无需额外操作。

## 许可

[MIT](../LICENSE)
