# Codex 项目排序

纯 Rust 核心（`src/core/`）+ 薄 macOS AppKit 壳（`src/platform/macos/`），零 Python、零 Node。

## 硬约束
- `src/core/` 保持无 AppKit/UI 依赖（`log.rs` 时间格式化目前使用 Unix `libc`）；新平台代码放 `src/platform/<os>/`。
- SQLite 只读与 WAL：仅在 `-shm` 不存在且（`-wal` 缺失或为 0 字节）时动态加 `?mode=ro&immutable=1`（或 `-shm` 缺失时回退），禁止对存在 `-shm` 的库使用 `immutable=1`，以免漏读实时 WAL 写入。
- 远程查询仅复用持久 SSH + `/usr/bin/sqlite3 -json`，不依赖远端 Python/Node。
- 宿主拉起与无 TCC 继承：通过 `/usr/bin/open -na /Applications/ChatGPT.app --args --remote-debugging-port=0` 经 LaunchServices 拉起 ChatGPT，再经本机回环 `DevToolsActivePort` WebSocket 附着（`src/core/ws.rs` 零外部依赖）；禁止改回直接 spawn `--remote-debugging-pipe` 子进程，以免把 ChatGPT 的 App 管理/磁盘权限连坐到本应用。
- 禁止向仓库写入本机绝对路径、个人 IP、主机名或密钥；提交信息不带 AI 署名。

## 验证命令
- `cargo test --offline`（无网环境）或 `cargo test --locked`
- `cargo check --all-targets --locked`
- `./build.sh`（产出 `Codex 项目排序.app` 并执行 ad-hoc 签名与校验）
- `./target/release/codex-project-sort --self-test-desktop`
