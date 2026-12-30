<p align="center">
  <img src="assets/AppIcon.png" width="112" height="112" alt="Codex 项目排序 图标" />
</p>

# Codex 项目排序

一个轻量级 macOS 菜单栏工具，为 ChatGPT / Codex 桌面端自动按**最近提问**或**最近回复**排序左侧项目列表，并在菜单栏提供最近会话的三态指示与一键直达。

## 功能特性

- **项目自动排序**：支持在「最近提问」和「最近回复」两种排序模式之间一键切换，同时覆盖本机与通过 SSH 管理的远程项目。
- **近期会话三态直达**：菜单栏展示最近 10 个会话（含机器/项目标签），用圆点颜色区分三种状态：
  - 🟢 回复中（活跃）
  - 🔵 已回复、未读
  - ⚪ 空闲
  点击任意会话可直接通过 `codex://threads/<id>[?hostId=...]` 跳转到 ChatGPT 桌面端对应会话。
- **退出不打断工作 & 无感重连**：通过系统 LaunchServices 以本机随机调试端口启动 ChatGPT，ChatGPT 保持独立进程身份（本工具更新或重编译不会导致 ChatGPT 权限重置）。退出 `Codex 项目排序` 时仅断开调试连接，ChatGPT 正常继续运行；重新打开本工具会自动附着回当前会话。
- **开机自启**：可在菜单中直接开关登录项（管理 `~/Library/LaunchAgents/me.nowanti.codex-project-sort.plist`）。
- **版本号与一键更新**：菜单底部「检查更新」行右侧附带当前版本号；默认每天后台静默检查一次 GitHub 最新正式版（自动跟随 macOS 系统代理），发现新版本后可一键下载、校验 SHA-256 并无感替换重启，不打断正在运行的 Codex。
- **低开销只读监测**：通过文件签名跳过无变化的轮询；远程主机复用单条持久 SSH 连接并带指数退避重连（5s → 300s）。
- **顶部单行操作栏与防卡死重启**：菜单顶部合并为单行（左按钮、右状态），按运行状态自动显示「启动 / 重启 / 更新」；遇到 Codex 卡死时可在菜单直接点击「重启」（正常退出 5 秒超时后自动强制结束并重连排序），按住 `Option` 打开或点击按钮可立即「强制重启」。正在安装官方更新时会自动避让，不强杀进程。

## 架构说明

- **纯 Rust 核心 + 薄 macOS AppKit 壳**：零 Python、零 Node 依赖，编译为单一原生二进制（内置 SQLite）。
- **跨平台核心分层**：
  - `src/core/`：配置、事件采集（WAL 安全只读）、远程 SSH 查询、排序与会话状态、CDP 桥接、倒计时与日志（无 UI 依赖，便于后续扩展 Windows）。
  - `src/platform/macos/`：AppKit 菜单栏界面、LaunchServices 启动器、Sparkle 更新检测、登录项管理、会话跳转 URL 与桌面自测。
- 远程主机通过 `/usr/bin/sqlite3 -json` 查询，无需在远端安装 Python 或额外脚本。

## 环境要求

- macOS 14+（Apple Silicon；二进制最低目标为 macOS 11.0 arm64）
- 已安装 Rust 工具链（`edition = "2024"`）与 Xcode Command Line Tools
- 本机已安装 ChatGPT 桌面端（`/Applications/ChatGPT.app`）
- 如需读取远程项目，远端主机需提供支持 `-json` 的 `/usr/bin/sqlite3` 并配置好免密 SSH

## 构建与安装

```bash
# 运行单元测试
cargo test

# 构建 release 并打包签名为 Codex 项目排序.app
./build.sh

# 安装到用户应用程序目录并启动
cp -R "Codex 项目排序.app" ~/Applications/
open -a "$HOME/Applications/Codex 项目排序.app"
```

## 常用命令行参数

- `--once --since <epoch>`：输出单次项目排序与近期会话快照
- `--busy <since>`：检查本机与远程是否存在进行中的会话
- `--self-test-desktop`：验证 LaunchServices 独立进程归属、环境变量传递、三轮排序恢复及断开后自动重连

## 致谢

项目排序思路与部分侧边栏交互参考自 [RyensX/OpenCodex](https://github.com/RyensX/OpenCodex)（3.0.0）。

## 许可

[MIT](LICENSE)
