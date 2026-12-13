# maxx

[![CI](https://github.com/HCHogan/max/actions/workflows/ci.yml/badge.svg)](https://github.com/HCHogan/max/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/Rust-2024-000000.svg?logo=rust)](rust-toolchain.toml)
[![NixOS](https://img.shields.io/badge/VMs-NixOS%20%2F%20cloud--hypervisor-5277C3.svg?logo=nixos&logoColor=white)](nix/guest.nix)
[![License: MIT](https://img.shields.io/badge/License-MIT-000000.svg)](LICENSE)

English | [简体中文](README.zh-CN.md)

**maxx** is a self-hosted group-chat agent for QQ and Discord, written in Rust. The host, `max`, is a chat hypervisor: it keeps an append-only SQLite ledger of every chat, runs the platform gateways, and gives each sandbox its own NixOS microVM. The agent runs inside the VM and reaches the host over a small HTTP protocol.

*(The earlier Haskell implementation is archived at tag [`haskell-base`](https://github.com/HCHogan/max/tree/haskell-base).)*

## Key Features

- **The agent lives in the VM**: the host has no prompts, turns or model choices. Each sandbox's VM runs the default agent, `max-agent`, or any program placed at `/work/.max/agent`. The agent follows the chat as an NDJSON event stream and acts through plain HTTP ([docs/protocol.md](docs/protocol.md)).
- **Per-sandbox NixOS microVMs**: each sandbox (one or more chats bound together) gets a `cloud-hypervisor` microVM with a persistent `/work`, root access, `nix`, and a resident headless Chromium (Playwright over CDP). VMs are host systemd units and outlive host restarts.
- **Keys stay on the host**: models (`/llm`) and keyed third-party APIs (`/api`, Exa for web search among them) are proxied by the host, which adds the credentials and meters model usage from the streams that pass.
- **One model tool (`shell`)**: everything else (chat history, sending files, reactions, platform-native calls, the browser, web search, background agents) is a `maxx` command or a `tools.*` call in a script. The tool schema never changes, so the prompt cache stays warm.
- **Cache-first context**: the agent keeps its own copy of the events and projects each turn's context in turn-aligned, stride-cut blocks, so consecutive turns share their prefix. `/work/.max/memory.md` holds long-term notes, and a turn ends after an idle window (default 5 minutes).
- **QQ and Discord**: groups and DMs, replies, reactions, edits and recalls, images, voice and files, Discord components and threads through a confined native-API passthrough.
- **Background agents and resident programs**: long work runs as guest systemd units: `fx` coding agents as background commands, or `.service`/`.timer` units under `/work/.max/systemd/` that follow the chat with `maxx events` and report with `maxx wake` or `maxx send`.

## Architecture

```text
QQ & Discord gateways
  │  messages, files, reactions, edits, recalls
  ▼
max (host)
  ├── ingest              fetch files, bind chats to sandboxes, order per sandbox
  ├── SQLite ledger       append-only events, files, links, usage
  ├── /host commands      bind, link, stop/start, status, usage
  ├── VM owner            boot, attach, sweep (host systemd units)
  └── HTTP on max.sock    /events, /sources/…/messages, /media, /llm, /api, /connect
         │
         │  HTTP over vsock (127.0.0.1:7777 in the guest)
         ▼
Per-sandbox NixOS microVM (cloud-hypervisor)
  ├── max-agent           follows /events, wakes on mentions and wake rows,
  │                       runs turns, streams replies (or /work/.max/agent)
  ├── max-intent          the classifier: wakes Max when the chat may want it
  ├── shell               maxx CLI, tools.* in scripts
  ├── headless Chromium   Playwright over CDP, persistent profile
  ├── background jobs     fx and long commands as transient units
  └── resident units      /work/.max/systemd
```

Read [docs/architecture.md](docs/architecture.md) for the full system architecture, request lifecycle, concurrency model and trade-offs, and [docs/protocol.md](docs/protocol.md) for the guest–host contract.

## Repository Layout

| Path | Description |
| --- | --- |
| `crates/max-wire` | The protocol's JSON types and the `<@N>` mention syntax, shared by host and guest. |
| `crates/max-db` | SQLite schema, migrations, and compile-time checked `sqlx` queries. |
| `crates/max` | The host: ingest, file store, HTTP routes, `/host` commands, VM lifecycle, and the `/llm` and `/api` proxies. |
| `crates/max-qq` | Official QQ Bot API adapter (built on [`qqbot`](https://github.com/HCHogan/qqbot)). |
| `crates/max-discord` | Discord adapter (built on `twilight`). |
| `crates/max-cli` | The `max` binary (`run`, `check-config`, `vm-check`, `migrate-v1`). |
| `crates/max-agent` | What runs in each VM: the default agent, the classifier (`max-intent`), the LLM client on [`avouch`](https://github.com/HCHogan/avouch), and `maxx`. |
| `nix/` | The guest image (`guest.nix`, `maxx`, the JS SDK, Chromium, jobs) and the host module (`module.nix`). |
| `docs/` | Architecture, protocol and subsystem design ([docs/README.md](docs/README.md)). |

## Local Development

Nix with flakes enabled is the only prerequisite; toolchains and dependencies are pinned.

```sh
direnv allow                         # or: nix develop --impure
cargo nextest run
```

Run the standard CI checks before committing:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo nextest run
nix flake check --impure             # also runs deny, audit, machete, fx, and the NixOS checks on Linux
```

- **SQL changes**: after editing queries or migrations in `crates/max-db`, run `scripts/prepare-queries` (resets the dev DB) and commit `crates/max-db/.sqlx`. The dev database is `.devenv/state/max.db`, made by the dev shell when missing.
- **Guest changes**: any change to the guest image (`nix/` guest files, `crates/max-agent`, `crates/max-wire`) restarts every VM on deploy; see [AGENTS.md](AGENTS.md).
- **Deployment**: `nix/module.nix` ships as both a NixOS module and a [`system-manager`](https://github.com/numtide/system-manager) module for other distributions. See [docs/design/operations.md](docs/design/operations.md).

## License

[MIT](LICENSE) © 2026 Hank Hogan.
