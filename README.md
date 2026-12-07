# maxx

[![CI](https://github.com/HCHogan/max/actions/workflows/ci.yml/badge.svg)](https://github.com/HCHogan/max/actions/workflows/ci.yml)
[![Lean 4 Verify](https://github.com/HCHogan/max/actions/workflows/verify.yml/badge.svg)](https://github.com/HCHogan/max/actions/workflows/verify.yml)
[![Rust](https://img.shields.io/badge/Rust-2024-000000.svg?logo=rust)](rust-toolchain.toml)
[![NixOS](https://img.shields.io/badge/VMs-NixOS%20%2F%20cloud--hypervisor-5277C3.svg?logo=nixos&logoColor=white)](nix/guest.nix)
[![License: MIT](https://img.shields.io/badge/License-MIT-000000.svg)](LICENSE)

English | [简体中文](README.zh-CN.md)

**maxx** is a self-hosted, multi-platform chat agent written in Rust for QQ and Discord. Each conversation runs with an append-only PostgreSQL ledger, a sans-I/O agent core, and its own isolated NixOS microVM.

*(The earlier Haskell implementation is archived at tag [`haskell-base`](https://github.com/HCHogan/max/tree/haskell-base).)*

## Key Features

- **Per-chat NixOS microVMs**: Every group or DM gets a dedicated `cloud-hypervisor` microVM with persistent `/work`, root access inside the guest, `nix`, and a resident headless Chromium instance (Playwright over CDP). API keys never enter the guest; a host proxy injects credentials on outbound requests.
- **Two fixed model tools (`shell` and `run_code`)**: Platform and host capabilities (`history`, `web_search`, `webread`, `show`, `video`, sending media/voice/components, moderation) are exposed inside the VM as `tools.*` JS helpers and the `maxx` CLI over vsock. Keeping the model's tool schema constant prevents prompt-cache invalidation and lets the model batch operations in code.
- **Cache-first context projection**: PostgreSQL stores the append-only chat timeline; `/work/.max/memory.md` holds long-term notes. After an idle window (default 5 minutes), a turn ends and its tool transcript is dropped. The next turn projects a turn-aligned, prefix-stable context from the ledger so provider prompt caches stay warm without mid-turn compaction.
- **Sans-I/O core with Lean 4 verification**: `max-core` is a synchronous state machine restricted in CI to four crates (`serde`, `serde_json`, `thiserror`, and `chrono` without `clock`). Its streaming reply chunker ([`chunk.rs`](crates/max-core/src/segment/chunk.rs)) is extracted with Aeneas and verified in Lean 4 for stream equivalence, UTF-8 validity, balanced code fences, content preservation, and panic-free termination.
- **QQ and Discord adapters**: Supports groups, DMs, replies, reactions, edits/deletions, embeds/cards, stickers, images, voice messages, and video inspection (transcoded inside the VM).
- **Background agents and resident services**: Long-running work runs as systemd units inside the chat's VM — either `fx` coding agents launched as background commands or persistent `.service`/`.timer` units under `/work/.max/systemd/`. They survive host restarts and report back via `maxx wake` or `maxx say`.

## Architecture

```text
QQ & Discord Gateways (groups & DMs)
  │  inbound messages, media, reactions, edits, recalls
  ▼
PostgreSQL Ledger (append-only timeline + turn records + derived tables)
  ├──▶ Intent Classifier  (@ / reply triggers immediately; small model filters chatter)
  ├──▶ Projection         (turn-aligned stable prefix blocks for prompt caching)
  └──▶ max-core           (sans-I/O turn state machine + Lean-verified chunker)
         ├──▶ max-llm / avouch   (OpenAI Responses, Chat Completions, Anthropic Messages)
         │
         │  SSH & HTTP over vsock
         ▼
Per-Chat NixOS microVM (cloud-hypervisor, managed as host systemd units)
  ├── shell & run_code    (Node runner, tools.*, maxx CLI; host proxy holds API keys)
  ├── Headless Chromium   (Playwright over CDP, persistent browser profile)
  ├── Background agents   (fx running as transient systemd units)
  └── Resident services   (/work/.max/systemd → maxx wake / say / events)
```

Read [docs/architecture.md](docs/architecture.md) for the full system architecture, lifecycle walkthrough, concurrency model, and design trade-offs.

## Repository Layout

| Path | Description |
| --- | --- |
| `crates/max-core` | Pure turn and intent state machines, context projection, prompts, reply parser, and streaming chunker. |
| `crates/max-db` | PostgreSQL schema, migrations, and compile-time checked `sqlx` queries. |
| `crates/max-llm` | Lowers `max-core` requests onto [`avouch`](https://github.com/HCHogan/avouch) for streaming LLM calls. |
| `crates/max` | Conversation actors, intent classifier, media workers, microVM lifecycle, host tool service, and API proxy. |
| `crates/max-qq` | Official QQ Bot API adapter (built on [`qqbot`](https://github.com/HCHogan/qqbot)). |
| `crates/max-discord` | Discord adapter (built on `twilight`): channels, DMs, slash commands, Components V2, reactions, and media. |
| `crates/max-cli` | The `max` binary (`run`, `check-config`, `vm-check`). |
| `verify/` | Aeneas extraction and Lean 4 proofs for `max-core`'s streaming chunker ([verify/README.md](verify/README.md)). |
| `nix/` | NixOS microVM guest image (`guest.nix`, `runner.js`, `maxx`, Chromium) and host module (`module.nix`). |
| `docs/` | Architecture and subsystem design documentation ([docs/README.md](docs/README.md)). |

## Local Development

Nix with flakes enabled is the only prerequisite; toolchains and dependencies are pinned.

```sh
direnv allow                         # or: nix develop --impure
PC_TUI_ENABLED=0 devenv up           # starts Postgres on 127.0.0.1:5434
cargo nextest run
```

Run the standard CI checks before committing:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo nextest run
nix flake check --impure             # also runs deny, audit, machete, max-core-deps, fx
```

- **SQL changes**: After editing queries or migrations in `crates/max-db`, run `scripts/prepare-queries` (resets the dev DB) and commit `crates/max-db/.sqlx`. Use `SQLX_OFFLINE=true` to build without Postgres running.
- **Chunker changes**: After editing `crates/max-core/src/segment/chunk.rs`, run `verify/extract` and `lake build` inside `verify/`.
- **Deployment**: `nix/module.nix` ships as both a NixOS module and a [`system-manager`](https://github.com/numtide/system-manager) module for Debian/Ubuntu hosts. See [docs/design/operations.md](docs/design/operations.md).

## License

[MIT](LICENSE) © 2026 Hank Hogan.
