# Documentation

Start with [architecture.md](architecture.md) for the end-to-end overview: the host and the guest, crate boundaries, concurrency, invariants, and the main trade-offs. [protocol.md](protocol.md) is the HTTP contract between a VM and the host, and what a replacement agent builds on.

## Subsystem Design

Each document covers one area in depth, including its failure handling and design rationale:

- [design/runtime.md](design/runtime.md): the host's tasks and ingest, the default agent's loop, wakes, turns and commands, scopes, cancellation, and the timeout inventory.
- [design/storage-and-context.md](design/storage-and-context.md): the SQLite ledger and file store, identity and binding, the agent's database, context projection and prompt caching, memory and history.
- [design/vm-and-jobs.md](design/vm-and-jobs.md): per-sandbox NixOS microVMs, `max.sock`, links between sandboxes, the guest's units and the agent's fallback, calls, background commands, `fx`, and resident units.
- [design/tools.md](design/tools.md): the model's one tool (`shell`), `maxx` and `tools.js`, Chromium, web search, and the keyed API proxy.
- [design/platforms.md](design/platforms.md): the adapter contract, QQ and Discord, mentions, native calls, and file fetching.
- [design/operations.md](design/operations.md): configuration, deployment with NixOS or `system-manager`, `/host` commands, `vm-check` and `migrate-v1`, testing, and pins.

Documentation conventions live in [AGENTS.md](../AGENTS.md#documentation).
