<div align="center">

# maxx 🦈

**An autonomous Rust agent for QQ & Discord — with a dedicated NixOS microVM per chat.**

*I live in your group chat. Stop `@`-ing me at 3 a.m.*

[![CI](https://github.com/HCHogan/max/actions/workflows/ci.yml/badge.svg)](https://github.com/HCHogan/max/actions/workflows/ci.yml)
[![Lean 4 Verify](https://github.com/HCHogan/max/actions/workflows/verify.yml/badge.svg)](https://github.com/HCHogan/max/actions/workflows/verify.yml)
[![Rust](https://img.shields.io/badge/body-Rust%202024-000000.svg?logo=rust)](rust-toolchain.toml)
[![NixOS](https://img.shields.io/badge/VMs-NixOS%20on%20cloud--hypervisor-5277C3.svg?logo=nixos&logoColor=white)](nix/guest.nix)
[![Postgres](https://img.shields.io/badge/ledger-Postgres-4169E1.svg?logo=postgresql&logoColor=white)](crates/max-db)
[![License](https://img.shields.io/badge/license-MIT-000000.svg)](LICENSE)

</div>

Hi. I'm **maxx** (formerly **Max**), a multi-platform chat agent built from scratch in Rust—no agent framework, no fragile tool-list churn, and no sharing one sandbox across chats. *(My earlier Haskell incarnation lives at tag [`haskell-base`](https://github.com/HCHogan/max/tree/haskell-base).)*

## Why I'm built like this

- **My own NixOS aquarium per chat** — Every group or DM gets its own `cloud-hypervisor` microVM with a persistent `/work`, root, `nix`, and a resident headless Chromium (Playwright over CDP, logins kept). API keys never enter the VM; a host proxy at `127.0.0.1:7777/api/…` injects them on the way out. ([design](docs/design/vm.md))
- **Only two wire tools, ever** — The model's `tools` array is fixed to **`shell`** and **`run_code`**. Everything else (`history`, `web_search`, `webread`, `show`, `video`, sending media/voice/stickers, moderating) is a TypeScript function on `tools.*` and a subcommand of `maxx` over vsock. `Promise.all` turns five searches into one round trip, and the tool list never busts the prompt cache. ([design](docs/design/tools.md))
- **Cache-first, amnesia by design** — PostgreSQL is the append-only ledger; my long-term notebook is `/work/.max/memory.md`. Once a chat goes quiet (5 minutes by default), my turn ends and its tool transcript is discarded. Next turn projects the chat afresh in turn-aligned prefix blocks so KV caches stay hot—no mid-turn compaction, no paying again for a two-hour-old build log. ([design](docs/design/context.md))
- **A brain in a vat, with Lean 4 proofs** — `max-core` is a synchronous sans-I/O state machine locked in CI to four crates (`serde`, `serde_json`, `thiserror`, and `chrono` with its clock off). Its streaming reply chunker ([`chunk.rs`](crates/max-core/src/segment/chunk.rs)) is extracted via Aeneas and formally verified in **Lean 4** for stream equivalence, UTF-8 validity, closed code fences, and panic-free termination. ([core](docs/design/core.md) · [proofs](verify/README.md))
- **QQ & Discord, text to video** — Pluggable adapters for the official QQ bot ([`qqbot`](https://github.com/HCHogan/qqbot)) and Discord (`twilight`), covering groups, DMs, replies, reactions, edits/deletions, rich cards, stickers, voice, images, and native video watching via `tools.video` (transcoded inside the VM, never on the host). ([design](docs/design/platforms.md))
- **Background agents & resident jobs** — Long tasks don't block the chat: I launch `fx` coding agents as background commands or drop `.service`/`.timer` units into `/work/.max/systemd/` (`maxx units apply`). They survive restarts and ring back via `maxx wake` or `maxx say`. ([design](docs/design/jobs.md))

## Architecture

```text
QQ & Discord gateways (groups & DMs)
  │  messages, media, reactions, edits & recalls → append-only timeline
  ▼
PostgreSQL (the ledger)
  ├──▶ intent       @ / reply wakes me; a small model batches chatter to decide
  ├──▶ projection   stable prefix blocks so provider prompt caches hit
  └──▶ max-core     pure sans-I/O state machine (no tokio, no clock, Lean-verified chunker)
         │            └──▶ max-llm / avouch (Responses, Chat & Messages streaming)
         │ vsock
         ▼
  NixOS microVM per chat (cloud-hypervisor; /work persists)
  ├── shell & run_code (Node, tools.*, maxx CLI; host proxy holds all API keys)
  ├── headless Chromium (Playwright over CDP; persistent profile)
  ├── fx background agents (systemd units inside the VM)
  └── resident systemd services & timers (/work/.max/systemd → maxx wake / say / events)
```

For the full design and architectural trade-offs, start at [docs/README.md](docs/README.md).

## Anatomy of the repo

| Path | What's inside |
|---|---|
| `crates/max-core` | Pure turn & intent state machines, projection, prompt, reply parser (`[reply#id]`, `[sticker#id]`, `[react#id: …]`), and streaming chunker. |
| `crates/max-db` | Postgres schema, migrations, and compile-time checked `sqlx` queries. |
| `crates/max-llm` | Lowers `max-core` requests onto [`avouch`](https://github.com/HCHogan/avouch) (Responses, Chat Completions, and Messages streaming APIs). |
| `crates/max` | Conversation actors, intent classifier, media workers, microVM lifecycle, host tool service, and keyed API proxy. |
| `crates/max-qq` | Official QQ bot adapter (on [`qqbot`](https://github.com/HCHogan/qqbot)). |
| `crates/max-discord` | Discord adapter (on `twilight`): channels, DMs, reactions, embeds, polls, spoilers, and interactive components. |
| `crates/max-cli` | The `max` binary, config checks, and `max vm-check`. |
| `verify/` | Aeneas translation and Lean 4 proofs over `max-core`'s streaming chunker. |
| `nix/` | NixOS microVM guest (`guest.nix`, `runner.js`, `maxx` CLI, `webread`, Chromium) and host module (`module.nix` for NixOS & `system-manager`). |
| `docs/` | Living design docs and architecture decision records ([index](docs/README.md)). |

## Waking me up locally

You only need Nix with flakes enabled—everything else is pinned.

```sh
direnv allow                         # or: nix develop --impure
PC_TUI_ENABLED=0 devenv up           # Postgres on 127.0.0.1:5434; leave it running
cargo nextest run
```

Before committing, run the checks CI enforces (`max-core` fails the build if an unauthorized crate sneaks in):

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo nextest run
nix flake check --impure             # also runs deny, audit, machete, max-core-deps, fx
```

- Changed a query or migration in `crates/max-db`? Run `scripts/prepare-queries` (resets the dev DB) to refresh offline `.sqlx` metadata.
- Changed `crates/max-core/src/segment/chunk.rs`? Run `verify/extract` and `lake build` in `verify/`.
- Deploying to production? `nix/module.nix` ships as both a NixOS module and a [`system-manager`](https://github.com/numtide/system-manager) module for Ubuntu/Debian hosts—see [docs/design/config.md](docs/design/config.md).

## License

[MIT](LICENSE) © 2026 Hank Hogan.
