# maxx

[![CI](https://github.com/HCHogan/max/actions/workflows/ci.yml/badge.svg)](https://github.com/HCHogan/max/actions/workflows/ci.yml)
[![Lean 4 Verify](https://github.com/HCHogan/max/actions/workflows/verify.yml/badge.svg)](https://github.com/HCHogan/max/actions/workflows/verify.yml)
[![Rust](https://img.shields.io/badge/Rust-2024-000000.svg?logo=rust)](rust-toolchain.toml)
[![NixOS](https://img.shields.io/badge/VMs-NixOS%20%2F%20cloud--hypervisor-5277C3.svg?logo=nixos&logoColor=white)](nix/guest.nix)
[![License: MIT](https://img.shields.io/badge/License-MIT-000000.svg)](LICENSE)

[English](README.md) | 简体中文

**maxx** 是一个使用 Rust 编写的自托管多平台聊天 Agent，支持 QQ 与 Discord。每个会话拥有独立的只追加（append-only）SQLite 账本、无 I/O 的纯状态机核心，以及按会话隔离的 NixOS microVM。

*（早期的 Haskell 版本归档在 [`haskell-base`](https://github.com/HCHogan/max/tree/haskell-base) tag。）*

## 核心特性

- **按会话隔离的 NixOS microVM**：每个群聊或私聊运行一台独立的 `cloud-hypervisor` microVM，挂载持久化 `/work`，内部具备 root 权限、`nix` 与常驻无头 Chromium（Playwright over CDP）。所有 API Key 均留在宿主机代理中，不进入虚拟机。
- **模型只有一个固定工具（`shell`）**：其余能力（历史检索、网页搜索、读网页、看图/看视频、发文件/语音/组件、群管理等）都是虚拟机内 `maxx` 的命令，脚本里是 `tools.*`。工具列表永不变动，避免破坏 Prompt Cache，并允许模型在代码里批量并发调用。
- **缓存优先的上下文投影**：SQLite 保存完整聊天账本，`/work/.max/memory.md` 保存长期记忆。会话空闲超时（默认 5 分钟）后当前轮次结束、丢弃工具调用轨迹；下一轮直接从账本按轮次边界重新投影前缀稳定的上下文，无需轮内压缩即可保持高缓存命中率。
- **无 I/O 核心与 Lean 4 形式化验证**：`max-core` 为纯同步状态机，CI 强制其仅依赖 4 个 crate（`serde`、`serde_json`、`thiserror` 及关闭时钟的 `chrono`）。流式回复分片器（[`chunk.rs`](crates/max-core/src/segment/chunk.rs)）经 Aeneas 提取并在 Lean 4 中证明了流式等价性、UTF-8 合法性、代码块闭合、内容不丢失与无 panic 终止。
- **QQ 与 Discord 适配**：支持群聊与私聊、引用回复、表情回应、编辑与撤回、卡片/组件、表情包、图片、语音，以及在虚拟机内转码后直接观看视频。
- **后台 Agent 与常驻服务**：耗时任务不阻塞聊天——可通过后台命令启动 `fx` 编码 Agent，或在 `/work/.max/systemd/` 放置常驻 `.service`/`.timer` 单元。虚拟机与其中的服务跨宿主机重启存活，通过 `maxx wake` 或 `maxx say` 回传结果。

## 架构概览

```text
QQ & Discord 网关（群聊与私聊）
  │  消息、媒体、回应、编辑、撤回
  ▼
宿主机上的 max
  ├── SQLite 账本        （只追加的聊天时间线 + 派生表）
  ├── 总线（Varlink）     （账本行、发送、编辑、撤回、成员、媒体、网页搜索）
  └── HTTP 代理          （/llm 与 /api 持有密钥；/media）
         │
         │  经 vsock 的 Varlink 与 HTTP
         ▼
按会话隔离的 NixOS microVM（cloud-hypervisor，由宿主机 systemd 托管）
  ├── max-agent          （跑轮次：max-core 的无 I/O 状态机、按轮次切分以命中 Prompt Cache
  │                       的上下文投影、Lean 验证分片器、max-llm / avouch）
  ├── max-intent         （@ 与回复立即唤醒；小模型过滤普通闲聊）
  ├── shell              （maxx CLI、脚本里的 tools.*）
  ├── 常驻无头 Chromium   （Playwright over CDP，保留登录态）
  ├── 后台 Agent         （作为临时 systemd unit 运行的 fx）
  └── 常驻服务与定时任务   （/work/.max/systemd → maxx wake / say / events）
```

完整架构设计、端到端请求流、并发模型与核心权衡见 [docs/architecture.md](docs/architecture.md)（英文）。

## 仓库结构

| 路径 | 说明 |
| --- | --- |
| `crates/max-core` | 纯轮次/意图状态机、上下文投影、提示词、回复解析与流式分片器。 |
| `crates/max-proto` | `max` 与虚拟机之间总线的 Varlink 接口。 |
| `crates/max-agent` | 每个虚拟机里跑的东西：跑轮次的 agent、意图判定器和 `maxx`。 |
| `crates/max-db` | SQLite 表结构、迁移与编译期检查的 `sqlx` 查询。 |
| `crates/max-llm` | 将 `max-core` 请求转换为 [`avouch`](https://github.com/HCHogan/avouch) 流式调用。 |
| `crates/max` | 宿主：写账本的会话 Actor、媒体后台 Worker、microVM 生命周期、VM 访问的总线与 HTTP 服务、密钥代理。 |
| `crates/max-qq` | QQ 官方机器人适配器（基于 [`qqbot`](https://github.com/HCHogan/qqbot)）。 |
| `crates/max-discord` | Discord 适配器（基于 `twilight`）：频道、私聊、斜杠命令、Components V2、回应与媒体。 |
| `crates/max-cli` | `max` 可执行文件（`run`、`check-config`、`vm-check`）。 |
| `verify/` | 针对 `max-core` 流式分片器的 Aeneas 翻译与 Lean 4 证明（[verify/README.md](verify/README.md)）。 |
| `nix/` | NixOS microVM 镜像（`guest.nix`、`maxx`、JS SDK、Chromium）与宿主机模块（`module.nix`）。 |
| `docs/` | 架构与子系统设计文档（[docs/README.md](docs/README.md)）。 |

## 本地开发

仅需启用 Flakes 的 Nix，其余工具链与依赖均已锁定。

```sh
direnv allow                         # 或执行：nix develop --impure
cargo nextest run
```

提交前运行 CI 检查：

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo nextest run
nix flake check --impure             # 同时运行 deny、audit、machete、max-core-deps、fx
```

- **修改 SQL / 迁移**：更新 `crates/max-db` 后运行 `scripts/prepare-queries`（会重置本地开发库）并提交 `crates/max-db/.sqlx`。本地开发库是 `.devenv/state/max.db`，不存在时 dev shell 会自动创建。
- **修改分片器**：改动 `crates/max-core/src/segment/chunk.rs` 后，在 `verify/` 下执行 `./extract` 与 `lake build`。
- **生产部署**：`nix/module.nix` 同时支持 NixOS 与 Debian/Ubuntu 宿主机上的 [`system-manager`](https://github.com/numtide/system-manager)，详见 [docs/design/operations.md](docs/design/operations.md)。

## 许可证

[MIT](LICENSE) © 2026 Hank Hogan.
