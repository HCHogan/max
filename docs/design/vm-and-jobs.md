# MicroVMs, Jobs, and Resident Services

Each conversation gets an isolated NixOS microVM running on `cloud-hypervisor` with a persistent `/work` directory. VM lifecycles are delegated to host systemd (`maxx-vm@<id>.service`), and job/service lifecycles inside a VM are delegated to guest systemd — `max` keeps no in-memory state about running jobs or background agents.

## Per-Chat MicroVMs

### Host Setup and Unprivileged Isolation

Only declarative boot-time host configuration requires root (via `nix/module.nix` on NixOS or `system-manager`). At runtime, `max` and every microVM run unprivileged as the `maxx` user (with supplementary group `kvm`):

- **TAP slots**: `maxx-taps` pre-creates multi-queue TAP interfaces (default 32 slots, hard cap 64) owned by `maxx`, one for each VM that is on. Each slot is an unbridged `/30` in `10.235.0.0/24` (host `.1`, guest `.2`). TAPs persist across unit stops so live VMs are not severed.
- **Network isolation**: `nftables` enforces source IP matching per TAP, public IPv4 egress only (masqueraded), no IPv6, and blocks all VM-to-host and VM-to-VM traffic. Network parameters and hostname (`maxvm<id>`) pass via the kernel command line (`max.ip`, `max.gateway`, `max.dns`).
- **Polkit & hardening**: A polkit rule allows `maxx` to start/stop only `maxx-vm@*` units. `cloud-hypervisor` runs under seccomp, Landlock, `NoNewPrivs`, and zero capabilities. Two unprivileged `virtiofsd` processes (read-only `/nix/store`, read-write `/work`) run inside user/mount/PID/network namespaces with UID squashing (`chown` is a no-op; `RestrictSUIDSGID` blocks setuid bits in `/work`).
- **Tailnets**: VMs cannot reach the host's tailnet (blocked by `nftables`). Instead, `/dev/net/tun` is available in the guest so Max can install Tailscale and run `tailscaled` as a resident unit under `/work/.max/systemd` (multiple tailnets run as separate userspace-networking `tailscaled` units).

### Boot, Attach, Resets, and Deploy Restarts

```mermaid
sequenceDiagram
    participant Max as max daemon
    participant Sys as Host systemd
    participant VM as maxx-vm@id (cloud-hypervisor + virtiofsd)

    Max->>Max: Take a free slot
    Max->>Max: Write boot.env, boot.json, symlink notify.vsock_7777 -> ../max.sock
    Max->>Sys: systemctl start maxx-vm@id
    Sys->>VM: Launch 2x virtiofsd + cloud-hypervisor
    Max->>VM: Poll SSH over hybrid vsock (CONNECT 22, up to 60s)
    VM-->>Max: Guest HTTP calls via vsock:7777 -> max.sock (systemd socket)
```

- **VM directory (`<vm.dir>/<id>/`)**: Holds persistent `work/`, Nix store overlay disk `nix.img`, `notify.vsock_7777 -> ../max.sock`, `notify.vsock_7776 -> ../bus.sock`, `boot.env` (for the launcher), and `boot.json` (slot, image path, and whether Max's units were enabled). `max` roots each booted image under `/nix/var/nix/gcroots/per-user/maxx/` until stop.
- **Minimum resources**: Requires ≥ 2 vCPUs (multi-queue TAP needs ≥ 2 queue pairs) and ≥ 512 MiB RAM. Typical host sizing: 8 vCPUs, 16 GiB RAM (~390 MiB guest kernel overhead), 64 GiB overlay disk.
- **Host-to-guest SSH**: Single `russh` connection per VM over the hybrid vsock socket (`CONNECT 22\n`), one channel per command. Polls every 100ms up to **60s** (`BOOT`) on cold start (~4.5s typical) or **10s** (`ATTACH`) when reattaching. Keepalive probes after 30s idle and closes after 3 missed probes.
- **Host-to-guest systemd**: The guest forwards its vsock port **7778** to its service manager's Varlink socket (`max-pid1.socket`, `systemd-socket-proxyd`), and `max` asks it there as root, a connection per question. `/status` reads the guest's uptime (`io.systemd.Manager.Describe`, the kernel's start), its memory (the root slice's `MemoryCurrent` and `EffectiveMemoryMax`) and each resident unit (`io.systemd.Unit.List` by name; a unit systemd hasn't loaded is shown by its name alone). The NixOS version shown is the booted image's, from the guest manifest, since `max` attaches to no VM of another image. `/kill` stops background jobs with `io.systemd.Unit.StartTransient`: a oneshot that runs `systemctl stop 'max-job-*.service'`, because systemd's Varlink has no method to stop a unit. Tool calls still run over SSH.
- **Guest resets end the VM**: The kernel command line sets `reboot=t panic=-1`. Because each `virtiofsd` serves one connection and exits on reset, the launcher kills `cloud-hypervisor` whenever either `virtiofsd` exits — ending the unit within ~1s so `max` notices the failure and boots fresh on the next call.
- **Failing-unit escape hatch**: Two boot failures or unexpected stops within **30 minutes** trigger the next boot with `max.units=off` and send an internal `Signal::Vm` notice to Max (`[12:00 VM #46]: ...`). If boot still fails with units off, `max` stops booting the VM by itself until a tool call asks for it.
- **Deploys and image changes**: VMs outlive `max` restarts. On startup, `Service::attach` adopts active `maxx-vm@*` units whose `boot.json` image path matches the current guest image. Any deploy that changes the guest image stops mismatched VMs (and their running jobs), and those that are on boot the new image from the queue; host-only `max` deploys leave running VMs untouched.
- **Always on**: A VM runs for as long as its conversation is one `max` serves. Three things put a conversation's VM on: the conversation has an endpoint on one of Max's current accounts (asked of the database when `max` starts, and when a conversation is made), its `/work/.max/systemd/` holds unit files, or a tool call asks for the VM. Nothing stops a VM for being idle. A 1-minute sweep re-attaches to a VM whose SSH connection closed and queues a VM that is on but not running; queued VMs boot at most **4** at a time, so a deploy that changes the guest image, which stops every VM, doesn't boot them all at once. A tool call's boot doesn't wait in the queue. With every slot taken, a further conversation has no VM and its tool calls fail saying so.
- **Cache trimming**: Inside every VM, `max-trim.timer` runs every 10 minutes; after 600s with no active or recent jobs, it runs `sync`, `drop_caches=3`, and `compact_memory` so `virtiofsd` closes FDs and `cloud-hypervisor` reclaims RAM via `fallocate` / `MADV_DONTNEED`. This is what keeps a VM that nobody uses small.
- **Store FD limit**: The `/nix/store` `virtiofsd` keeps an `O_PATH` FD per visited store entry (`LimitNOFILE = 8,388,608`); prompts tell Max to use `nix build --no-link --print-out-paths` instead of scanning `/nix/store`.
- **Operator access**: Host root can enter any running VM via `maxx-ssh <id>` (`systemd-ssh-proxy` over `vsock-mux`). Units also register with `systemd-machined` as `maxx-<id>` for `machinectl list/status/terminate`.

## Direct Guest-to-Host HTTP Socket (`max.sock`)

Guests reach `max` over plain HTTP via `http://127.0.0.1:7777` (socket-activated `max-host` socat → vsock `2:7777` → `notify.vsock_7777` → `<vm.dir>/max.sock`).

- **Systemd socket activation**: `maxx.socket` owns `max.sock` (`StandardInput=socket`, `stopIfChanged = false`). During a `max` restart, new guest requests queue in the kernel backlog instead of failing (the guest client does not retry). On accept, `max` checks `POLLHUP` and drops connections whose caller already exited.
- **Caller attribution**: On every accepted connection, `max` reads `SO_PEERCRED` PID and asks the host systemd's Varlink service which unit holds it (`io.systemd.Unit.List` by PID: `maxx-vm@7.service` → conversation 7). The same call by name tells whether a VM's unit is active; both are open to `max`'s own user. Starting and stopping a unit go through `systemctl`, since systemd's Varlink service has no method for them. Non-VM callers get `400` on VM-scoped routes. Everything inside a VM shares one caller identity (no per-run tokens, since guest code runs as root).
- **Routes**:
  - `GET /tools`, `POST /tools/<name>` — host tool schemas and execution (limit **64** concurrent calls/VM).
  - `GET /events` — NDJSON live chat event stream.
  - `POST /media`, `GET /media/<handle>` — the bytes of a file a tool sends, and of a stored file of the chat's records (see [Outbound Media and `/media`](platforms.md#outbound-media-and-media)).
  - `GET /llm`, `POST /llm/<endpoint>` — upstream LLM proxy for background agents and for an agent that runs turns in the VM.
  - `/api/<name>/<path>` — host-keyed external API proxy.
  - `/connect/<id>` — HTTP upgrade (`Upgrade: ssh`) for cross-chat VM links.
- **Connection caps**: **256** concurrent connections per VM (16 shared for non-VM callers); `maxx.service` sets `LimitNOFILE=65536` and `MemoryMax=4G`.

## Cross-Chat VM Links (`/link` and `/unlink`)

A link `A → B` (`links(from_id, to_id, made_at)`) grants conversation A one-way root SSH/SCP/SFTP access into conversation B's `/work` via `ssh c<B>.max`.

- **Issuing and redeeming** (group owner, DM peer, or bot owner — never group admins): `/link` in A issues a single-use 10-digit code (10m TTL); `/link <code>` in B creates `A → B` (self-redemption in A is rejected without consuming the code). `/unlink c#N` deletes edges in both directions from either side (existing SSH sessions stay open until closed).
- **Wire path**: Guest `ssh_config` uses `ProxyCommand maxx connect %h` (`nix/connect.js`), which issues an HTTP `Upgrade: ssh` to `127.0.0.1:7777/connect/<id>`. `max` verifies `links::linked(A, B)`, boots B if stopped, opens B's vsock:22, replies `101`, and proxies bytes. Active link sessions keep B's VM awake; restarting `max` drops open sessions.
- **Visibility**: Linked peers (`c#N <title>`, up to 40 chars) appear in `/status` (`→c#N` / `←c#N`) and in the volatile prompt block (`[能进的会话]` / `[能进来的会话]`).

## Jobs, Background Agents, and Resident Programs

All guest work runs as systemd units inside the VM (`nix/max-jobs.sh`, `nix/max-units.sh`, `nix/jobs.nix`).

### Transient Calls and Background Commands (`max-jobs.slice`)

- **Foreground calls (`maxx jobs run`)**: Used by `shell` (non-background) and `run_code`. Spawns `max-call-<16 hex>` with `--expand-environment=no`, host-supplied `RuntimeMaxSec` (120s default, 600s max), and `/run/max/jobs/<unit>/` for call state and `shown` media. Full output is saved under `/work/.max/out/` only when it exceeds `SHOWN_BYTES` (16 KiB). Closing the SSH channel stdin (on turn cancel or host crash) triggers the guest to stop the unit immediately.
- **Background commands (`maxx jobs start`)**: Spawns `max-job-<16 hex>` with `6h` default timeout (up to `24h`, no concurrency cap) and returns the unit name and output path immediately. On exit, `ExecStopPost=` runs `maxx jobs ended` and triggers `max-notify@<unit>.service` (retrying on failure), which calls `maxx wake` with exit status, duration, output tail (≤ 4,000 chars), and output file path. Explicit stops (`systemctl stop` or `/kill`) suppress the wake notice.

### Background Coding Agents (`fx`)

Max launches coding agents as ordinary background commands (`cd <dir> && fx ask --session <name> <<'EOF' ... EOF`) — no dedicated tool or host state.

- **Configuration**: Enabled when `[llm.job]` is configured (cannot use Anthropic `messages`, which `fx` doesn't speak). `GET /llm` exposes the default agent model and all `chat`/`responses` models; `POST /llm/<endpoint>` injects provider credentials and streams responses unchanged. A call names its model as `provider/model`; one that names none `max` has goes to the `[llm.job]` model.
- **The turns' catalog**: `POST /llm/<endpoint>` passes a call to any configured model, `messages` included, whether `[llm.job]` is set or not. Under `turn`, `GET /llm` lists every model with how a turn calls it (`max_proto::llm`): protocol, window, output limit, video, retries, idle window, stream idle timeout, sampling and cache settings, and which model and effort a turn is on when its conversation chose none. This is what an agent in the VM goes by; the keys stay on the host.
- **Metering**: The proxy keeps a successful answer's bytes as they pass (up to 32 MiB) and, when the stream has ended, however it ended, hands them to a meter task. The meter reads the answer as the model's protocol does and records its usage in `llm_usage` for the caller's conversation with purpose `job`, so `/status` counts it with the turns' calls. Only an answer that reached its provider's count is recorded: one that broke off, or isn't a stream, has no row. The guest never reports its own usage.
- **A turn's calls**: A call that carries `X-Max-Turn: <turn id>` is made in that turn. The proxy takes it only while the turn is open and the caller's conversation is the turn's (otherwise `409`, which clients don't retry); when the actor closes the turn the upstream stream is dropped and the caller's stream ends in an error. Its usage is recorded with the turn and purpose `turn`, and it is sent upstream with `X-Session-Id: max-<conversation>`, so a gateway that keeps a prompt cache by session keeps one for the conversation. A call without the header is a background agent's (`job`), or the classifier's with `X-Max-Purpose: intent`. The header is for an agent that runs in the VM; the agent inside `max` calls its models directly.
- **Wrapper (`nix/fx.sh`, pinned to `fx 0.0.18`, gated by `scripts/check-fx`)**: Populates `settings.json` with `max` (Chat) and `max-responses` (Responses) connections, injects `nix/fx-system.md` as `FX_HOME/AGENTS.md`, and maps `--session NAME` to `/work/.max/fx/sessions/<NAME>` with `--resume last` (unnamed runs use `--no-save`).
- **Behavior**: 4xx exits immediately; 5xx/disconnects retry with exponential backoff until the unit timeout. There is no live steering: stop the unit and resume the same `--session` in the same directory.

### Resident Programs (`/work/.max/systemd/`)

Max can install persistent `.service` and `.timer` units by writing regular files into `/work/.max/systemd/` and running `maxx units apply` (also run automatically at boot by `max-units.service` unless `max.units=off`).

- Units are copied to `/run/systemd/system` under `max-units.slice` (`CPUWeight=20`, `IOWeight=20`, `MemoryMax=50%`), enabled/started with `--no-block` (waiting up to 5s), and reported as JSON (including last 10 log lines for failed units).
- Guest systemd `DefaultEnvironment` sets `HOME=/work` and system `PATH`. Host SSH forces `SetEnv HOME=/var/empty` so a broken `/work/.bashrc` cannot break `shell` or `run_code`.

### Program Tools, Event Stream, and `/stop` Rules

- **Tools**: Programs and resident units can call all host tools plus `say`, `wake`, `rows`, and `events` (only `show`/`video` fail outside a turn call). `say` supports the full reply segmenter (reactions included: `[react#id: emoji]`), `--quiet` (Discord silent flag), and `--level`/`--title` structured cards. Calls from units pass `x-max-unit` for attribution (`-# from <unit>` on Discord, `(from <unit>)` on QQ, `sent by maxx <tool> (<unit>)` in the ledger); turn calls omit it.
- **The bus (`io.maxx.Ledger`)**: A guest's `/run/max/bus.sock` is its vsock port **7776**, which on the host is `bus.sock`, where `max` serves Varlink (`zlink`; the interfaces are in `max-proto`). The caller's conversation is told as on the HTTP socket, by the unit of the process at the other end. `Subscribe(after)` is a `more` call that sends every row after `after` and then each row as it is committed, one reply a row: the row's id, its message as the core has it (with `wake` and `internal`), whether it is a command and, for a command, the rank of whoever sent it (`anyone`, `admin`, `group_owner`, `chat_owner`, `owner`), and its delivery. The rank is the host's to say, from the bot's owners and what the platform says of the sender; whoever answers the command checks it against the rank the command needs. Every row is sent, the internal ones and what commands ordered too, and to every caller alike: `max` knows a caller as a program of its conversation and nothing more, so what to leave out is the reader's business. `Head()` gives the last row's id. A conversation follows at most 64 times at once. The stream ends with an error (`Unavailable` when the conversation's actor is gone) or with the connection, which `max` closes when it stops; one who comes again follows after the last row it read. The server runs on a thread and a runtime of its own, because zlink's server can't be a task of a multi-threaded runtime. `varlinkctl call --more /run/max/bus.sock io.maxx.Ledger.Subscribe '{"after":0}'` shows a conversation's rows from inside its VM.
- **Turns on the bus (`io.maxx.Turn`)**: What the agent inside `max` asks the conversation's actor about a turn (see [Conversation Actor and Agent](runtime.md#conversation-actor-and-agent)) is also a Varlink interface, for an agent that runs in the conversation's VM. `Start(wakes, look)` is a `more` call: the actor opens the turn behind the same fence, and the first reply is the turn (its id and number, the last row its base has, the base, the first inputs); the errors say why none was opened (`Stopped`, `Stopping`, `Open`, `Killed`, `Empty`). The stream is the agent's hold on the turn: a reply that says nothing is sent every 10s, a reply with `closed` when the actor closes the turn under the agent (`/kill`, `/stop`, a shutdown), and the agent ends the stream after finishing the turn. When the stream is dropped, which a failed write shows, the actor marks a turn that is still open as `Lost` and tells whoever it left unanswered. `Say(turn, draft)` and `Finish(turn, record, outcome)` go on another connection, since a `more` call holds its own; they are refused `Closed` for a turn that isn't open. The values that are `max-core`'s (wakes, base, inputs, draft, record, outcome) cross as objects the interface doesn't describe. What the agent says outside a turn is `io.maxx.Chat`: `Answer(text)` posts the answer to a command that is the agent's, and `Notice(to, text)` tells of a turn that failed, as a line in reply to the row `to` or, without it, as a row only later turns read. Both are answered when `max` has taken the line, not when it is in the chat. No agent in a VM uses these yet: every conversation's turns are run by the agent inside `max`, and the calls of both interfaces are answered `Unavailable`. For a conversation listed as having its agent in the VM, the actor starts no agent of its own and takes the bus's calls.
- **Following the ledger**: One who follows a conversation's ledger reads the rows after a cursor from the database, and waits on the actor's head, a `watch` of the last committed row's id, when there are none. Ids are given out in commit order by the one connection that writes, so the rows after a cursor are never missing one and never repeat one: catching up and keeping up are the same loop, and a reader far behind is only late.
- **Event stream (`GET /events`, `maxx events`)**: Follows the ledger and writes the chat's rows (not the internal ones, nor what commands ordered) as NDJSON with a 30s heartbeat. `?after=<id>` starts after that row, or at the latest 1,000 when more have come since; `maxx events` auto-reconnects after 90s silence (1–30s backoff). `tools.rows` / `maxx rows` fetches paginated raw ledger rows (up to 1,000).
- **Stop / shutdown refusals**: Under `/stop`, the actor refuses outbound actions (`say`, media sends, edits, recalls, mutes, `wake`) and drops VM notices while still permitting reads (`history`, `web_search`, `/api`, `maxx events`). `max-notify@` retries every minute so completed job reports land once `/start` runs.

## Design Rationale

- **Usage read from the answer that passes, not reported by the guest**: The host holds the keys and pays, and a guest is root in its VM, so only a count taken where the answer crosses the host can be trusted. Reading the kept bytes after the stream ends, with the parser `max` uses for its own calls, keeps the proxy a pass-through: nothing is parsed or held back on the way to the caller.
- **No root broker daemon**: Pre-creating TAPs at boot and using polkit for `maxx-vm@*` eliminates ~1,000 lines of privileged broker code and keeps VMs unprivileged, at the cost of a fixed slot count per boot.
- **Direct HTTP over systemd socket instead of MCP or per-VM proxies**: Both ends ship from the same build, and guest root makes per-run tokens unenforceable anyway. Socket activation (`maxx.socket`) queues requests across `max` restarts without maintaining versioned proxy processes per VM.
- **Guest image change restarts VMs instead of live `switch-to-configuration`**: Most deploys touch only host Rust code and leave VMs running; restarting VMs on guest image changes guarantees host and guest contracts stay in lockstep without supporting mixed protocol versions.
- **VMs always on instead of started on demand and stopped when idle**: A conversation and its VM are there together, so nothing in `max` decides when a VM may go: no idle clock, no probing the guest for background work, no cap on VMs kept for their units, no eviction when slots run out. A resident unit, a browser tab and a background command are never cut off by a timeout. The cost is memory for VMs nobody uses, bounded by the trimming above and by the number of conversations `max` serves, which is why a group must be bound and a direct chat's account listed (see [runtime.md](runtime.md)).
- **Idle cache dropping instead of dynamic memory ballooning**: Reclaiming guest page cache via `drop_caches` + `MADV_DONTNEED` avoids hypervisor balloon-sizing state machines while keeping idle VMs lean.
- **Varlink to the guest's systemd instead of commands over SSH**: What `max` asks a guest's systemd comes typed, from the interface systemd itself defines, instead of the text of `systemctl show` and `/proc` files read through a shell. The port is trusted as sshd's is: on the host only root and `max`'s user can open a VM's socket.
- **A `watch` of the head instead of a channel of rows**: A bounded channel of committed rows drops a reader that falls behind, which then has to notice, reconnect and read what it missed from the database anyway. With the database as the only source of rows there is one path, no row is copied to a reader that isn't reading, and a slow reader costs nothing.
- **`fx` in a background command instead of a custom agent manager**: Reusing systemd transient units gives `/kill`, timeout enforcement, output files, and completion wakes for free with zero host-side agent state.
- **One-way SSH links without cross-chat ask tools**: Entering B's VM over vsock SSH gives full file/tool access with minimal host code (`vm/enter.rs`) and avoids cross-conversation pending-request tables.
