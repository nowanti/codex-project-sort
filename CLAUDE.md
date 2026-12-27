# Codex 项目排序

纯 Rust 核心（`src/core/`）+ 薄 macOS AppKit 壳（`src/platform/macos/`），零 Python、零 Node。

## 硬约束
- `src/core/` 保持无 AppKit/UI 依赖（`log.rs` 时间格式化目前使用 Unix `libc`）；新平台代码放 `src/platform/<os>/`。
- SQLite 只读与 WAL：仅在 `-shm` 不存在且（`-wal` 缺失或为 0 字节）时动态加 `?mode=ro&immutable=1`（或 `-shm` 缺失时回退），禁止对存在 `-shm` 的库使用 `immutable=1`，以免漏读实时 WAL 写入。
- 远程查询仅复用持久 SSH + `/usr/bin/sqlite3 -json`，不依赖远端 Python/Node。
- 退出交接保活：关闭 ChatGPT 调试管道 FD 3/4 会让桌面端立刻退出；退出本应用必须先交接给 `--hold-pipe <pid>`，并在收到 `SIGTERM` 时走正常退出流程。
- 禁止向仓库写入本机绝对路径、个人 IP、主机名或密钥；提交信息不带 AI 署名。

## 验证命令
- `cargo test --offline`（无网环境）或 `cargo test --locked`
- `cargo check --all-targets --locked`
- `./build.sh`（产出 `Codex 项目排序.app` 并执行 ad-hoc 签名与校验）
- `./target/release/codex-project-sort --self-test-desktop`
