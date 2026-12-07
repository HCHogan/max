# Documentation

Start with [architecture.md](architecture.md) for the end-to-end system overview, crate boundaries, concurrency model, and core design trade-offs.

## Subsystem Design

Each document covers one area in depth, including its protocols, failure handling, and design rationale:

- [design/runtime.md](design/runtime.md) — Turn state machine (`max-core`), conversation actor, intent classification, scopes, cancellation, and timeouts.
- [design/storage-and-context.md](design/storage-and-context.md) — PostgreSQL ledger schema, identity and permissions, context projection, prompt caching, memory, and history search.
- [design/vm-and-jobs.md](design/vm-and-jobs.md) — Per-chat NixOS microVMs, host–guest networking, cross-chat VM links, background agents (`fx`), and resident systemd units.
- [design/tools.md](design/tools.md) — Fixed two-tool model interface (`shell` / `run_code`), codemode runner, `maxx` CLI, host-keyed API proxy, Chromium, and web search.
- [design/platforms.md](design/platforms.md) — Platform adapter contract, QQ and Discord specifics, interactive components, and media ingestion/captioning.
- [design/operations.md](design/operations.md) — Configuration reference, NixOS / `system-manager` deployment, chat slash commands, and `max vm-check`.

Documentation conventions live in [AGENTS.md](../AGENTS.md#documentation).
