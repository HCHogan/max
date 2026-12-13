# maxx

[![CI](https://github.com/HCHogan/max/actions/workflows/ci.yml/badge.svg)](https://github.com/HCHogan/max/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/Rust-2024-000000.svg?logo=rust)](rust-toolchain.toml)
[![NixOS](https://img.shields.io/badge/VMs-NixOS%20%2F%20cloud--hypervisor-5277C3.svg?logo=nixos&logoColor=white)](nix/guest.nix)
[![License: MIT](https://img.shields.io/badge/License-MIT-000000.svg)](LICENSE)

[English](README.md) | 简体中文

**maxx** 是一个使用 Rust 编写的自托管群聊 Agent，支持 QQ 与 Discord。宿主 `max` 是一个“聊天虚拟机管理器”：它为每个聊天维护只追加（append-only）的 SQLite 账本，运行各平台网关，并为每个沙箱分配一台独立的 NixOS microVM。Agent 运行在虚拟机内，通过一套精简的 HTTP 协议访问宿主。

*（早期的 Haskell 版本归档在 [`haskell-base`](https://github.com/HCHogan/max/tree/haskell-base) tag。）*

## 核心特性

- **Agent 运行在虚拟机里**：宿主不含提示词、轮次或模型选择。每个沙箱的虚拟机运行默认 agent `max-agent`，或放在 `/work/.max/agent` 的任意程序。Agent 以 NDJSON 事件流跟随聊天，通过普通 HTTP 执行操作（[docs/protocol.md](docs/protocol.md)）。
- **按沙箱隔离的 NixOS microVM**：每个沙箱（绑定在一起的一个或多个聊天）拥有一台 `cloud-hypervisor` microVM，挂载持久化 `/work`，内部有 root 权限、`nix` 与常驻无头 Chromium（Playwright over CDP）。虚拟机是宿主的 systemd unit，宿主重启时不受影响。
- **密钥只在宿主**：模型（`/llm`）与带密钥的第三方 API（`/api`，网页搜索用的 Exa 也在其中）都由宿主代理，宿主负责注入凭据，并从经过的流中统计模型用量。
- **模型只有一个工具（`shell`）**：其余能力（聊天记录、发文件、回应、平台原生调用、浏览器、网页搜索、后台 agent）都是 `maxx` 命令或脚本里的 `tools.*` 调用。工具定义永不变动，Prompt Cache 保持命中。
- **缓存优先的上下文**：agent 保存一份事件副本，按轮次边界、整段步长切分投影每轮的上下文，使相邻轮次共享前缀。`/work/.max/memory.md` 保存长期笔记；空闲超时（默认 5 分钟）后一轮结束。
- **QQ 与 Discord**：群聊与私聊、回复、回应、编辑与撤回、图片、语音与文件；Discord 的组件与子区通过受限的原生 API 透传实现。
- **后台 agent 与常驻程序**：耗时任务作为虚拟机内的 systemd unit 运行：`fx` 编程 agent 以后台命令运行，或在 `/work/.max/systemd/` 下放置 `.service`/`.timer`，用 `maxx events` 跟随聊天，用 `maxx wake` 或 `maxx send` 汇报。

## 架构

```text
QQ & Discord 网关
  │  消息、文件、回应、编辑、撤回
  ▼
max（宿主）
  ├── ingest              下载文件、把聊天绑定到沙箱、按沙箱保序
  ├── SQLite 账本          只追加的事件、文件、链接、用量
  ├── /host 命令           bind、link、stop/start、status、usage
  ├── VM 管理              启动、接管、巡检（宿主 systemd unit）
  └── max.sock 上的 HTTP   /events、/sources/…/messages、/media、/llm、/api、/connect
         │
         │  经 vsock 的 HTTP（虚拟机内为 127.0.0.1:7777）
         ▼
按沙箱隔离的 NixOS microVM（cloud-hypervisor）
  ├── max-agent           跟随 /events，被 @ 或唤醒行唤醒，
  │                       跑轮次、流式发送回复（或 /work/.max/agent）
  ├── max-intent          判定器：群里可能需要 Max 时唤醒它
  ├── shell               maxx CLI、脚本中的 tools.*
  ├── 无头 Chromium        Playwright over CDP，持久化配置
  ├── 后台任务             fx 与长命令，作为临时 unit 运行
  └── 常驻 unit            /work/.max/systemd
```

完整的系统架构、请求生命周期、并发模型与权衡见 [docs/architecture.md](docs/architecture.md)；宿主与虚拟机之间的协议见 [docs/protocol.md](docs/protocol.md)。

## 仓库结构

| 路径 | 说明 |
| --- | --- |
| `crates/max-wire` | 协议的 JSON 类型与 `<@N>` 提及语法，宿主与虚拟机共用。 |
| `crates/max-db` | SQLite 表结构、迁移与编译期检查的 `sqlx` 查询。 |
| `crates/max` | 宿主：ingest、文件存储、HTTP 路由、`/host` 命令、虚拟机生命周期，以及 `/llm` 与 `/api` 代理。 |
| `crates/max-qq` | QQ 官方机器人适配器（基于 [`qqbot`](https://github.com/HCHogan/qqbot)）。 |
| `crates/max-discord` | Discord 适配器（基于 `twilight`）。 |
| `crates/max-cli` | `max` 可执行文件（`run`、`check-config`、`vm-check`、`migrate-v1`）。 |
| `crates/max-agent` | 每台虚拟机里运行的东西：默认 agent、判定器（`max-intent`）、基于 [`avouch`](https://github.com/HCHogan/avouch) 的 LLM 客户端，以及 `maxx`。 |
| `nix/` | 虚拟机镜像（`guest.nix`、`maxx`、JS SDK、Chromium、任务）与宿主模块（`module.nix`）。 |
| `docs/` | 架构、协议与子系统设计文档（[docs/README.md](docs/README.md)）。 |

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
nix flake check --impure             # 同时运行 deny、audit、machete、fx，Linux 上还有 NixOS 检查
```

- **修改 SQL / 迁移**：更新 `crates/max-db` 后运行 `scripts/prepare-queries`（会重置本地开发库）并提交 `crates/max-db/.sqlx`。本地开发库是 `.devenv/state/max.db`，不存在时 dev shell 会自动创建。
- **修改虚拟机镜像**：任何影响镜像的改动（`nix/` 下的 guest 文件、`crates/max-agent`、`crates/max-wire`）在部署时都会重启所有虚拟机，详见 [AGENTS.md](AGENTS.md)。
- **生产部署**：`nix/module.nix` 同时提供 NixOS 模块与面向其他发行版的 [`system-manager`](https://github.com/numtide/system-manager) 模块，详见 [docs/design/operations.md](docs/design/operations.md)。

## 许可证

[MIT](LICENSE) © 2026 Hank Hogan.
