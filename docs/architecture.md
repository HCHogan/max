# Architecture

Max is a group-chat agent for QQ and Discord, split into two parts:

- **The host, `max`**, is a chat hypervisor with no AI in it. It keeps the ledger of everything the chats say, runs the platform gateways, runs one NixOS microVM per sandbox, and serves each VM over HTTP: its chats' events, acts in those chats, its files, and the models and APIs it can call with the host's keys.
- **The guest** is the VM. Its agent, the default one or any program at `/work/.max/agent`, follows the events, decides when to speak, runs the model, and acts through the host.

The contract between the two is [protocol.md](protocol.md). The subsystems are in [design/](README.md#subsystem-design).

## System Overview

A **sandbox** is the unit of isolation and permission: one VM, one `/work`, one agent. A **source** is a chat on a platform (a QQ group or DM, a Discord channel or DM). A sandbox has one or more sources, bound to it with `/host bind`. Everything given to a sandbox is given to everyone in its chats.

```mermaid
flowchart LR
    QQ[QQ gateway] --> Ingest
    DC[Discord gateway] --> Ingest
    subgraph Host["max (host)"]
        Ingest["ingest: fetch files,<br/>bind, order per sandbox"] --> Ledger[(SQLite ledger)]
        Ingest --> Cmd["/host commands"]
        Ledger --> Hub["hub: head watch"]
        Hub --> HTTP["HTTP on max.sock<br/>events, acts, media,<br/>/llm, /api, /web, /connect"]
        HTTP --> Post["post: platform first,<br/>then record"] --> Ledger
        VMs["VM owner: boot, attach,<br/>sweep, stop"]
    end
    HTTP -- "vsock 7777" --- Guest
    VMs -- "maxx-vm@id via systemd,<br/>guest systemd via vsock 7778" --- Guest
    subgraph Guest["sandbox VM (NixOS, cloud-hypervisor)"]
        Agent["max-agent<br/>(or /work/.max/agent)"]
        Jobs["shell calls, background<br/>commands, fx, resident units"]
        Agent --> Jobs
    end
    HTTP -- "keys added" --> LLM[model providers]
    HTTP -- "keys added" --> APIs[keyed APIs, Exa]
```

### End-to-End Request Lifecycle

1. A platform gateway delivers a message to its adapter, which normalises it into an `Inbound` with its files listed.
2. Ingest finds the source's sandbox. An unbound chat is dropped unless it is an owner's or a listed account's DM (which makes a new sandbox) or carries `/host bind <code>`. Ingest then fetches the files concurrently, and the sandbox's queue writes its events in arrival order once their files are in.
3. The ledger records the event (idempotent on the platform id), grants its files to the sandbox, and moves the hub's `head` watch. A `/host` command is answered right after.
4. The sandbox's agent, following `GET /events`, receives the event. If the event addresses Max, or the classifier (`max-intent`, which follows the events too) wakes Max because it judges the chat wants a word, the agent opens a turn.
5. The turn projects a context from the agent's own copy of the events, calls the model through `POST /llm/…`, and runs `shell` calls as systemd units in the VM.
6. As the model streams, each finished message is posted through `POST /sources/{s}/messages`. The host sends it on the platform, records it, and the agent sees its own message come back through `/events`.

## Crate Layout and Dependencies

```text
max-cli ──► max, max-qq, max-discord, max-db, max-wire
max-qq, max-discord ──► max, max-db, max-wire
max ──► max-db, max-wire, avouch (metering only)
max-db ──► max-wire
max-agent ──► max-wire, avouch
```

| Crate | Role |
| --- | --- |
| `max-wire` | The protocol's JSON types (events, info, requests, errors) and the `<@N>` mention syntax. Depends only on `chrono`, `serde`, `serde_json`. |
| `max-db` | The SQLite ledger: migrations, compile-time checked queries, one writer connection. |
| `max` | The host: ingest, file fetching and store, the HTTP routes, host commands, the VM owner, the `/llm` and `/api` proxies, `Scope`. |
| `max-qq`, `max-discord` | Platform adapters implementing `max::source::Adapter`. |
| `max-cli` | The `max` binary: `run`, `check-config`, `vm-check`, `migrate-v1`. |
| `max-agent` | What runs in a VM: the default agent (`max-agent`), the classifier (`max-intent`), and `maxx`, the tools' CLI. Built into the guest image. |

`max-agent` doesn't depend on `max` or `max-db`, so a change to the host doesn't change the guest image. A change to `max-agent` or `max-wire` does, and that restarts every VM on deploy (see [vm-and-jobs.md](design/vm-and-jobs.md#boot-attach-resets-and-deploy-restarts)).

## Runtime Concurrency and Shutdown

On the host, every task is owned by a `Scope` (`crates/max/src/scope.rs`), a `JoinSet` with a `CancellationToken`. Clippy's `disallowed-methods` forbids bare `tokio::spawn`.

```text
root scope
├── platform gateways      one listen task per adapter
├── ingest                 one queue task per sandbox; file fetches per message
├── HTTP server            accept loop on max.sock; one task per connection
├── VM owner               sweeps, boots, attaches; vsock link tunnels
└── /llm meter             reads usage from finished streams
```

Shutdown on SIGTERM or SIGINT closes the root scope with a 10 s grace: gateways stop and save their resume points, the accept loop stops, and tasks that don't finish in time are aborted. Then the database closes, and the runtime gets 10 s for blocking threads. The module's `TimeoutStopSec` is 30 s. VMs are separate host units (`maxx-vm@<id>`) and keep running. Calls they make while max is down wait in `maxx.socket`'s backlog for the next max.

In the guest, the agent is a single loop over a `select!`: events from the host, pokes on its socket, the running turn, the idle timer, and SIGTERM. The classifier is a unit of its own that wakes Max through the agent's database and socket, as `maxx wake` does. A lost connection to the host interrupts nothing: the agent waits 2 s, reads `/info` again, and follows from the last event it kept. See [runtime.md](design/runtime.md).

## Data and Execution Invariants

1. **The ledger is append-only.** Edits, recalls and reactions are events of their own that point at their target. An event is recorded once per platform id, so a gateway echo of the host's own send, or a replay after a resume, is the same event.
2. **Events are ordered per sandbox.** A slow file never lets a later message of the same sandbox be recorded first, and a gateway's saved resume point never passes an event that isn't written yet, except one the ledger refused, which is given up with a warning.
3. **Platform first, then record.** An act is recorded only after the platform accepted it. One whose fate is unknown is reported as `delivery_unknown`, not retried blindly. Discord sends carry an idempotency nonce and are retried once.
4. **A sandbox sees only its own.** Every route is scoped to the calling VM's sandbox, which the host learns from the connection's process. No token exists that a guest could leak.
5. **Keys stay on the host.** Model, API and platform credentials are added by the host on the way out. A guest never holds one.
6. **The host knows nothing of the agent.** No prompt, turn, wake, or model choice lives in the host. Replacing `/work/.max/agent` changes everything about how Max behaves without a deploy.
7. **A sandbox's VM runs while the sandbox is enabled**, never stopped for being idle, and outlives max restarts.

## Core Architectural Trade-offs

### The Host as a Hypervisor, the Agent in the VM

All model logic lives in the guest, so the host is small, has no prompt to keep in step, and is restarted or deployed without touching a turn. The agent can be changed, or replaced per sandbox, without a host deploy. The cost is one extra hop for each model call and act, and an agent that must handle reconnects itself. A guest is root in its VM anyway, so moving the agent there gives it nothing it couldn't already do.

### HTTP and NDJSON as the Contract

The protocol is plain HTTP that any language reaches with `curl`. Events are one NDJSON stream with an integer cursor, so catching up and keeping up are the same loop. A replacement agent needs no library. Varlink, gRPC or MCP would each need a client in every program that wants to act.

### One Model Tool (`shell`)

The default agent gives the model one tool. Everything else (the chat's history, sending files, the browser, web search, background agents) is a command of `maxx` or a JS function in the VM. A fixed tool schema keeps the prompt cache warm, and programs can batch actions. See [tools.md](design/tools.md).

### Cache-First Projection Instead of Summaries

A turn's context is projected from the agent's copy of the events, aligned to where earlier turns cut, so consecutive turns share a long prefix. A turn ends after an idle window and its tool transcript is dropped. Nothing is summarised. See [storage-and-context.md](design/storage-and-context.md#context-projection-and-prompt-cache-stability).

### Per-Sandbox NixOS microVMs Managed by systemd

VM lifecycles are host systemd units started through polkit. Jobs and resident programs are guest systemd units. max keeps no record of what runs, so a restart of max loses nothing. The cost is a fixed number of TAP slots and a VM restart whenever the guest image changes.

### Plain Failure for Rare Edge Cases

A turn that fails says `error: …` in the chat. A send that may have been lost is reported, not resumed. An agent that keeps crashing hands the chat to a fallback that posts its logs. Recovery machinery for rare failures costs more than it saves.
