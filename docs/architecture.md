# Architecture

**maxx** is a self-hosted chat agent for QQ and Discord. Each bound group chat or DM has an append-only message timeline in SQLite, a dedicated conversation actor in the host daemon, and an isolated NixOS microVM for code execution, browsing, background agents, and long-running services.

This document describes the system end to end: how data flows, how crates and tasks are structured, what invariants hold across failures, and why the major architectural choices are what they are. Subsystem details live in [design/](README.md#subsystem-design).

## System Overview

```mermaid
flowchart LR
    subgraph Platforms
        QQ[QQ Gateway & REST]
        DC[Discord Gateway & REST]
    end

    subgraph Host["max daemon (host)"]
        AD[Platform Adapters\nmax-qq / max-discord]
        TB[Conversation Table]
        AC[Conversation Actor\none per active chat]
        LLM[max-llm / avouch]
        WK[Derived-Data Workers\ndownload / caption]
        SVC[VM Service & Host Proxy\nHTTP and Varlink bus\nover Unix sockets]
    end

    DB[(SQLite\nledger)]
    PROV[LLM Providers\nResponses / Chat / Messages]
    EXT[External APIs\nGitHub, Exa, ...]

    subgraph Guest["Per-Chat NixOS microVM (systemd unit)"]
        AGENT[max-agent / max-intent\nmax-core state machines]
        RUN[shell / maxx CLI]
        CHR[Headless Chromium]
        JOBS[fx agents & resident units]
    end

    QQ <--> AD
    DC <--> AD
    AD -->|Inbound| TB --> AC
    AC <--> DB
    AC -->|notify| WK <--> DB
    WK --> LLM <--> PROV
    AC -->|Outgoing| AD
    AGENT <-->|bus over vsock:\nrows, sends| SVC
    AGENT -->|/llm over vsock| SVC
    AGENT --> RUN
    RUN --> CHR
    RUN --> JOBS
    RUN & JOBS -->|HTTP over vsock| SVC
    SVC <--> AC
    SVC --> PROV
    SVC --> EXT
```

### End-to-End Request Lifecycle

1. **Ingest**: A platform adapter normalizes an inbound gateway event (message, reaction, edit, recall, or component click) into an `Inbound` event and sends it to the conversation table. Unbound groups are ignored except for `@maxx /bind <code>`.
2. **Commit**: The conversation actor is the single writer for its conversation. It writes the event to the append-only `messages` ledger, tells the derived-data workers of it, and moves the head that those who follow the ledger wait on. The conversation's agent, a program of its VM that runs Max's turns, is one of those followers, over the bus.
3. **Wake decision**: Slash commands are executed directly by the actor and never enter the agent loop. For ordinary messages, direct triggers (DMs, `@` mentions, replies to Max) are rows marked as wakes, which the agent starts a turn on as it reads them. Group chatter is batched and judged by a small classifier model (capped per hour) when `/proactive` is on: the classifier is a program of the VM too, follows the ledger and wakes Max by asking his agent, which keeps the wake: it is no row of the ledger, and `max` knows nothing of it. Programs inside the VM wake Max the same way via `maxx wake`.
4. **Context projection**: The agent begins a turn, at most one per conversation, asking `max` only where the ledger ends, and projects a fixed base context from the ledger's rows, which the bus gives it, and the wakes it kept itself: system prompt (persona, rules, the list of `maxx`'s commands, configured API docs), the one tool's schema, turn-aligned raw chat tail, and a volatile block (clock, participant roster, `/work/.max/memory.md`, quotes, recent images, and the wake trigger).
5. **Agent loop (`max-core`)**: The agent drives `Run`, a synchronous state machine. Each `Step::CallModel` goes to the host's `/llm`, which adds the provider's key, and streams tokens through `max-llm` / `avouch` and the Lean-verified streaming chunker; completed reply segments are said through the actor, which commits them to the ledger and queues them to the platform's outbound sender while the model is still streaming. Each `Step::RunTools` runs `shell` calls, each a unit of the VM the agent is in.
6. **Host callbacks**: Programs, background `fx` agents, and resident systemd units inside the VM call Max's tools by `maxx`, a program of the guest's that asks `max` over the bus (`bus.sock`, Varlink) for what only the host has: the chat's rows, its people, and what is done in the chat as Max's account. Host-keyed APIs (`/api/<name>/...`), LLM upstreams (`/llm/...`) and files (`/media`) go over plain HTTP via a vsock-forwarded Unix socket (`max.sock`). At both sockets the host identifies the calling VM from the peer PID's systemd unit, and it routes chat actions back through the conversation actor.
7. **Turn completion**: After the model becomes idle and stays quiet for the idle window (default 5 minutes, configurable per provider or via `/idle`), the agent ends the turn: it keeps the outcome and the run's record in its own database, and the in-memory tool transcript is dropped.

## Crate Layout and Dependencies

Crates are split only to enforce dependency direction, isolate heavy compile dependencies, or support standalone reuse. Business logic stays together in `max`.

```mermaid
flowchart TD
    CLI[max-cli] --> MAX[max]
    CLI --> QQ[max-qq]
    CLI --> DC[max-discord]
    QQ --> MAX
    QQ --> QQBOT[qqbot\nexternal repo]
    DC --> MAX
    MAX --> DB[max-db]
    MAX --> LLM[max-llm]
    MAX --> PROTO[max-proto]
    MAX --> CORE[max-core]
    DB --> CORE
    PROTO --> CORE
    LLM --> CORE
    LLM --> AVOUCH[avouch\nexternal crate]
    AGENT[max-agent] --> CORE
    AGENT --> LLM
    AGENT --> PROTO
```

| Crate | Responsibility |
| --- | --- |
| `max-core` | Pure domain logic: message/item types, turn (`Run`) and intent (`Intent`) state machines, context projection, prompt builder, reply parser, streaming chunker, and the slash commands' table and parser. Locked in CI to 4 dependencies (`serde`, `serde_json`, `thiserror`, `chrono` without `clock`). |
| `max-db` | SQLite schema, sqlx migrations, compile-time checked queries, and offline `.sqlx` metadata. |
| `max-llm` | Translates `max-core` requests/outputs to and from [`avouch`](https://github.com/HCHogan/avouch) (OpenAI Responses, Chat Completions, and Anthropic Messages). |
| `max-proto` | The Varlink interfaces `max` serves on its bus to the programs of a conversation (`io.maxx.Ledger`, `io.maxx.Chat`, `io.maxx.Members`, `io.maxx.Media`, `io.maxx.Web`): the calls' types, their errors, and the proxy a Rust client calls them by. |
| `max-agent` | The agent and the classifier as programs of a conversation's VM (`max-agent`, `max-intent`): they follow the ledger on `max`'s bus and call models through `/llm`; the agent runs turns through the bus and tool calls in the VM it is in, and keeps what programs wake Max with in a database of the conversation's directory; the classifier wakes Max. `maxx` is Max's tools, on the command line and for a program: their schemas, what the system prompt declares of them, and what each asks the bus. `max-call` runs one tool call as the agent does, for `max vm-check` and for trying one by hand. It depends on none of `max`, `max-db` or a platform. |
| `max` | Platform-agnostic runtime: config, conversation table, actors, media workers, VM manager, host HTTP service and Varlink bus, and slash commands. |
| `max-qq` | Official QQ Bot API adapter on [`qqbot`](https://github.com/HCHogan/qqbot): gateway session resume, proactive rate limiting, media upload, and QQ markup. |
| `max-discord` | Discord adapter on `twilight`: guild/DM routing, Markdown splitting, slash commands, interactive Components V2, and nonce-based delivery retries. |
| `max-cli` | The `max` binary: CLI flags, config validation (`check-config`), server lifecycle (`run`), and end-to-end VM diagnostics (`vm-check`). |

### Formal Verification (`verify/`)

The streaming reply chunker (`crates/max-core/src/segment/chunk.rs`) is written in the Aeneas-translatable subset of Rust and verified in Lean 4 (`verify/MaxVerify/`). CI checks that the extracted Lean code matches Rust and proves stream equivalence, append-only output, balanced code fences, UTF-8 preservation, content preservation, and panic-free termination. See [verify/README.md](../verify/README.md).

## Runtime Concurrency and Shutdown

All tasks are owned by a `Scope` (`crates/max/src/scope.rs`), which pairs a `JoinSet` with a `CancellationToken`. Bare `tokio::spawn` is forbidden via Clippy's `disallowed-methods`.

```text
root
├── intake            platform gateway listeners (QQ, Discord)
├── conversations     conversation table + one actor per active chat
│     └── side        acts VM programs ask for over the bus, title lookup
├── senders           per-platform outbound delivery queues
├── workers           derived-data workers (media download, image captioning)
└── services          VM supervisor, host HTTP service on max.sock, the bus
```

### Derived-Data Workers

Background workers (media download and image captioning) follow shared conventions instead of a job framework:

- **Single writer per derived table**: Workers never mutate `messages`; projection reads derived tables opportunistically.
- **Database as source of truth**: Every unit of work checks the output table first and skips already-completed rows. No durable queue, lease table, or retry-count schema is maintained.
- **Startup gap scan**: Actors push live notifications over unbounded `mpsc` channels (`worker::Rows`). Anything dropped on shutdown or crash is picked up by scanning for missing rows on the next startup.

### Graceful Shutdown Order

Under systemd (`KillMode=mixed`), `SIGTERM` goes only to the `max` process. `max-cli` tears down scopes in strict order within systemd's 75s `TimeoutStopSec`:

1. **Stop accepting VM requests**: Close the accept loop on `max.sock`. Because systemd owns the listening sockets, new guest requests queue in the kernel until the next `max` instance starts. The bus serves on until the conversations have stopped; what is asked at its socket after that waits there too.
2. **Stop intake (5s)**: Platform gateways disconnect and persist resume cursors.
3. **Stop conversations (25s)**: Each actor ends once it has done what it was doing. A turn is its agent's, in the VM: the agent finds `max` gone, ends an idle turn there, and ends one that was at work as lost when it comes to the next `max`, answering unanswered direct triggers with `error: interrupted: Max restarted`.
4. **Drain senders (15s)**: Flush already-committed outbound messages and record delivery receipts.
5. **Close workers and services (0s)**: Drop in-flight worker tasks (transactions roll back) and host service handles. Running microVMs are separate host systemd units (`maxx-vm@*`) and remain alive across `max` restarts.
6. **Shut down Tokio runtime (10s)**: Bounded `shutdown_timeout` avoids hanging on `spawn_blocking` threads.

## Data and Execution Invariants

1. **Append-only facts**: `messages` is never updated in place. Edits, reactions, recalls, and delivery receipts are recorded as separate rows or tables.
2. **Single writer per timeline**: A conversation actor serializes all writes to its timeline; readers (projection, `history`, event streams) observe consistent positions.
3. **Minimal core persistence**: `max-core` never touches a database during a turn. The agent writes a start marker to its own database when a turn begins and a final snapshot (base context, transcript, outcome) when it ends. A turn that began and never ended is marked `Lost` when the agent next comes.
4. **Stable base context, append-only transcript**: Once a turn starts, its base context is immutable. Follow-up messages and tool results append to the transcript so provider prefix caches remain intact throughout the turn.
5. **Neutral core types, raw passthrough**: Platform messages and LLM protocol payloads are normalized into typed core structs while carrying raw JSON alongside them. Lossy downgrading happens only at outbound edges.
6. **Single source of limits**: Model-visible limits live in `max_core::limits` and are interpolated directly into system prompts and tool descriptions so documentation shown to the model cannot drift from runtime enforcement.

## Core Architectural Trade-offs

These decisions shape the whole repository. Subsystem-level trade-offs are documented alongside their designs in [docs/design/](README.md#subsystem-design).

### Sans-I/O Agent Loop and In-House LLM Client (`avouch`)
- **Choice**: Both `max-core` and the LLM protocol layer (`avouch`) are written in-house as sans-I/O state machines and parsers, rather than using an agent framework or third-party SDK.
- **Why**: Group chat turns have unusual semantics — messages arrive mid-turn, replies stream out per segment while tools run, and reasoning blobs / cache breakpoints / multimodal attachments must round-trip across OpenAI Responses, Chat Completions, and Anthropic Messages without losing provider-specific opaque fields. Keeping `max-core` pure makes the state machine fast and deterministic to test without mocks or Tokio.
- **Cost**: Maintaining protocol lowering and SSE parsers directly, though `avouch` stays small by parsing only the fields Max uses and passing raw JSON through.

### One Model Tool (`shell`)
- **Choice**: The model always sees one tool, `shell`. All chat and host capabilities live inside the VM as commands of `maxx`, which a script calls as `tools.*`.
- **Why**: Adding or gating dozens of JSON-schema tools bloats prompts, breaks provider prompt caches whenever capabilities change, and forces serial model round-trips for multi-step queries. In a command or a script the model batches calls, filters large outputs, and reads on-demand manuals only when needed; and what it sees of a call is what the command printed.
- **Cost**: Every action is a command line, and the model relies on the list of commands in the system prompt.

### Cache-First Projection Instead of Conversation Summaries
- **Choice**: Context consists of a turn-aligned raw chat tail plus an agent-maintained `/work/.max/memory.md` file; older history is fetched on demand via `history`. There are no rolling summaries or mid-turn compaction.
- **Why**: Sliding windows and recomputed summaries mutate the prompt prefix on every turn, destroying KV cache hit rates and compounding summarization errors. Splitting the raw tail at prior turn boundaries guarantees byte-identical prefixes between truncations; dropping tool transcripts once a turn goes idle stops stale build logs from inflating future turns.
- **Cost**: Very long single turns that exceed the context window fail cleanly (`ContextExhausted`) rather than compacting in place, and long-term recall depends on Max keeping `memory.md` tidy and searching `history`.

### Per-Chat NixOS microVMs Managed by Host systemd
- **Choice**: Each conversation gets its own `cloud-hypervisor` microVM launched as a host systemd template unit (`maxx-vm@<id>`), communicating with `max` directly over vsock without a broker daemon.
- **Why**: Chat groups cannot share a filesystem, browser session, or background processes. Delegating VM lifetimes to systemd lets microVMs and their resident services outlive `max` deploys while keeping the `max` process unprivileged (no root at runtime). Direct vsock HTTP with systemd socket activation (`maxx.socket`) queues guest requests seamlessly across `max` restarts.
- **Cost**: Requires Linux with KVM and pre-configured TAP slots on the host, plus a slot and the memory of an idle VM for every conversation, since a VM is always on.

### Plain Failure for Rare Edge Cases
- **Choice**: Turns interrupted by a deploy or hitting the context limit are not checkpointed, resumed, or handed off to a fresh turn — they fail plainly with a one-line error, and the user can re-ask.
- **Why**: Deploy interruptions and context exhaustion are rare in group chats. Avoiding resumable turn snapshots eliminates schema complexity, duplicate side-effect risks, and permission re-validation paths.
- **Cost**: A user whose turn overlaps a restart of `max` or of the VM has to send their request again.
