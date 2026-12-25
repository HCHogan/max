# MicroVMs, the Guest, and Jobs

Each sandbox has a NixOS microVM on `cloud-hypervisor` with a persistent `/work`. The VM is a host systemd unit (`maxx-vm@<id>.service`), and everything inside it (the agent, calls, background commands, resident programs) is a guest systemd unit. max keeps no in-memory record of what runs in a VM.

## Host Setup and Unprivileged Isolation

Root is needed only for the declarative host configuration (`nix/module.nix`, on NixOS or through `system-manager`). At runtime max and every VM run as the unprivileged `maxx` user in group `kvm`.

- **TAP slots**: `maxx-taps` creates multi-queue TAPs at boot (default 32, at most 64), one per VM that can run at a time. Each is an unbridged `/30` in `vm.subnet` (default `10.235.0.0/24`), with the host at `.1` and the guest at `.2`.
- **Network isolation**: nftables checks each TAP's source address and allows only public IPv4 out, masqueraded. There is no IPv6, and the host, other VMs, private ranges and the host's tailnet are unreachable. The address, gateway, resolvers (`vm.dns`) and hostname (`maxvm<id>`) come on the kernel command line, and so does the git author from `[github]`.
- **Hardening**: a polkit rule lets `maxx` start and stop only `maxx-vm@*` units. `cloud-hypervisor` runs with seccomp, Landlock, no new privileges and no capabilities. Two `virtiofsd` (read-only `/nix/store`, read-write `/work`) run in their own namespaces with UIDs squashed. The guest sees the CPU's virtualisation (`--cpus nested=on`), so it has `/dev/kvm` for VMs of its own; that puts the host's nested KVM within reach of what runs in a VM, a cost taken for running emulators and VM tests in a sandbox.
- **Operator access**: `maxx-ssh <id>` is a root shell in a running VM. Each VM is registered with machined as `maxx-<id>` for `machinectl list/status/terminate`.

## Boot, Attach, Resets, and Deploy Restarts

```mermaid
sequenceDiagram
    participant Max as max
    participant Sys as host systemd
    participant VM as maxx-vm@id
    Max->>Max: take a free slot; write boot.env, boot.json; link notify.vsock_7777 -> ../max.sock
    Max->>Sys: systemctl start maxx-vm@id
    Sys->>VM: 2x virtiofsd + cloud-hypervisor
    Max->>VM: ask the guest's systemd (vsock 7778) every 100 ms, up to 60 s
    VM-->>Max: guest calls arrive on max.sock
```

- **The VM directory** (`<vm.dir>/<id>/`) holds `work/`, the store overlay disk `nix.img`, `boot.env` for the launcher, `boot.json` (slot, guest image, whether resident units were on), and the vsock links. The booted image is GC-rooted under `vm.roots` while the VM runs.
- **Which VMs run**: the VM of every enabled sandbox. At start max boots the enabled sandboxes' VMs, at most 4 at a time, and stops any whose sandbox is disabled. `/host stop` stops a VM and `/host start` brings it back. Binding a new chat starts its sandbox's VM. Nothing stops a VM for being idle. With every slot taken, a further sandbox has no VM until one frees.
- **The sweep**: every 60 s max asks each running guest's systemd whether it is there. A guest that hasn't answered within 50 s is attached again, and stopped if it still doesn't answer. A VM that should be on but isn't running is booted.
- **Attach on start**: VMs outlive max. A starting max attaches to each running `maxx-vm@*` whose `boot.json` names the image it would boot and whose slot is free, within 10 s. It stops the other running VMs, all at once, before it boots any.
- **A stop is a shutdown**: the unit's `ExecStop=` asks the guest's systemd to power off, so whoever stops a VM, the agent gets its SIGTERM, records its turn and leaves the wake that has the next one go on, and Max's programs close what they have open. A guest that doesn't take the request within 5 s, or isn't off in 30 s, is cut off by SIGTERM to `cloud-hypervisor`. The VM keeps its slot until its unit has ended, since a VM booted on it meanwhile would share its TAP.
- **Deploys**: a deploy that changes the guest image (anything under `nix/` the guest includes, `max-agent`, `max-wire`, `vm.agent`) stops every VM, with its background work, and each boots the new image. Host-only deploys leave VMs running. Both ends of the protocol change together this way, and no mixed versions run.
- **Resets end the VM**: the kernel runs with `reboot=t panic=-1`. Each virtiofsd serves one connection, so the launcher ends `cloud-hypervisor` when either has exited and it is still there 2 s later, and the next sweep boots the VM fresh.
- **Failing boots**: two failures within 30 minutes boot the VM next with `max.units=off`, without the resident units. The guest then wakes Max as source `vm` (`max-units-off.service`). If that boot fails too, max leaves the VM off until `/host start` or `/host restart`, `/host status` says so, and a message that addresses the bot in one of its chats gets a line from the host naming `/host start`: nothing else would answer it. One left off this way is not stopped: its sandbox stays enabled, and a restart of max boots it again. So does the sweep when it finds the unit running, started by something other than max: such a VM is on the slot of its last boot, which another VM may have by now. Every boot stops the unit first for the same reason.
- **The guest's systemd**: the guest forwards vsock port 7778 to its service manager's Varlink socket (`max-pid1.socket`). That is max's only way into a guest, used to tell that it is up, for `/host status` (uptime, memory), for `/host fallback`, and for `vm-check`'s commands, each a transient unit polled every 100 ms until it ends.
- **Memory**: `max-trim.timer` drops the guest's caches after 600 s with no job, so cloud-hypervisor returns the memory. The store's virtiofsd keeps a descriptor for each store path the guest has visited, so its `LimitNOFILE` is high.

## Direct Guest-to-Host HTTP Socket (`max.sock`)

Inside the guest, `max-host.socket` listens at `127.0.0.1:7777` and forwards each connection over vsock to the host, where cloud-hypervisor connects it to `notify.vsock_7777`, a link to `<vm.dir>/max.sock`. The protocol is [protocol.md](../protocol.md).

- **Socket activation**: `maxx.socket` owns `max.sock` and hands it to max at start (`LISTEN_FDS`). While max restarts, guest calls wait in the backlog instead of failing, and with the socket left up, a call even starts max. To keep max down, stop `maxx.socket` too. Outside systemd, max binds the socket itself.
- **Caller attribution**: for each connection max reads the peer's PID (`SO_PEERCRED`) and asks host systemd's Varlink which unit holds it: `maxx-vm@7.service` means sandbox 7. A connection whose caller has already hung up is dropped before it is read.
- **Caps**: 256 connections at once per VM and 16 for callers outside any VM. `maxx.service` has `LimitNOFILE=65536` and `MemoryMax=4G`.

## Cross-Sandbox Links

A link `A → B` lets A's VM enter B's as root: `ssh c<B>.max`, plus `scp` and `sftp`. Codes come from `/host link` in B and are redeemed with `/host link <code>` in A (see [operations.md](operations.md#host-commands)). A sandbox can't redeem its own code. `/host unlink c#N` removes the link in both directions, and open sessions stay until closed.

The guest's `ssh_config` has `Host *.max` with `ProxyCommand maxx connect %h`. `maxx connect` sends `GET /connect/<B>` with `Upgrade: ssh`. max checks the link and that B's VM is running, answers `101`, and joins the connection to B's sshd on vsock port 22. `/info` lists both directions, and the agent shows them to the model.

## The Guest

| Unit | What it does |
| --- | --- |
| `max-host.socket` | `127.0.0.1:7777` → vsock 2:7777, the host. |
| `max-agent.service` | The sandbox's agent (below). |
| `max-agent-fallback.service` | The image's agent in fallback mode. |
| `max-pid1.socket` | vsock 7778 → the guest's systemd Varlink, for the host. |
| `max-browser.service` | Headless Chromium with CDP on port 9222 (see [tools.md](tools.md#resident-headless-chromium)). |
| `max-units.service` | `maxx units apply` at boot, unless `max.units=off`. |
| `max-units-off.service` | On a units-off boot, wakes Max as source `vm`. |
| `max-trim.timer` | Drops caches when no job has run for 600 s. |
| `max-notify@.service` | Delivers a background command's end as a wake, retrying from 2 s up to every 60 s. |
| `sshd` | On vsock 22, for links and the operator. |

Guest systemd's `DefaultEnvironment` sets `HOME=/work` and `MAX_URL`. `/dev/net/tun` is there, so Max can run `tailscaled` as a resident unit to reach a tailnet.

### The Agent Unit and Its Fallback

`max-agent.service` runs `/work/.max/agent` when that file is executable and the image's `max-agent` otherwise, in `/work`, with `Restart=always` (after 1 s) and `TimeoutStopSec=20`. After 3 starts within 120 s (whether failing or exiting) it gives up, and systemd starts `max-agent-fallback.service` (`max-agent --fallback`, `Restart=always`). The fallback posts the failed agent's last 40 journal lines to the first source and goes on as the image's agent. Starting `max-agent.service` again stops the fallback. `/host fallback` does the switch on demand through a transient unit.

The image's defaults for the agent (`model`, `effort` and the models' tuning, `models`) are `/etc/max/agent.json`, from `max.agent` in `nix/agent.nix`, which the host module sets from `vm.agent`. A model named there that isn't in `/info` leaves the agent without a model until `/model` sets one.

## Jobs, Background Agents, and Resident Programs

All work in a guest is systemd units (`nix/max-jobs.sh`, `nix/max-units.sh`, `nix/jobs.nix`).

### Calls and Background Commands (`max-jobs.slice`)

- **A call** (`maxx jobs run`, the `shell` tool) is a transient `max-call-<hex>` unit with its `RuntimeMaxSec` (120 s default, 600 s max) and `/run/max/jobs/<unit>/` as `MAX_CALL`, where `maxx show` leaves pictures. Its full output is saved in `/work/.max/out/<unit>.txt`, and shown up to 16 KiB as head and tail. The caller holds the call's stdin, and the unit stops when it closes, so a turn that ends stops its calls. What to run comes as a line on that stdin and reaches bash through a file, never as an argument, so a `pkill -f` in a call doesn't match the call itself.
- **A background command** (`maxx jobs start`, `shell` with `background: true`) is a `max-job-<hex>` unit with a 6 h limit by default and 24 h at most, and returns at once with the unit and its output file. When it ends, `max-notify@` wakes Max with `[<unit> 完成] <title>`, the exit status, how long it ran, and the end of its output (at most 3000 characters), as the job's own unit. An explicit stop (`systemctl stop`, `/kill`) sends no notice.

### Background Coding Agents (`fx`)

Max runs coding agents as ordinary background commands: `cd <dir> && fx ask --session <name> <<'EOF' … EOF`. The wrapper `nix/fx.sh` reads `GET /info` and points fx's `max` (Chat) and `max-responses` (Responses) connections at `http://127.0.0.1:7777/llm`. It installs `nix/fx-system.md` as fx's system instructions and keeps a named session under `/work/.max/fx/sessions/<name>`, resumed on the next run. The background-agent model is `[llm.job]`, which can't use the Messages protocol. There is no live steering: stop the unit and resume the session.

### Resident Programs (`/work/.max/systemd/`)

Max installs persistent `.service` and `.timer` units by writing them to `/work/.max/systemd/` and running `maxx units apply`, which also runs at every boot. The units are copied to `/run/systemd/system` under `max-units.slice` (CPU and IO weight 20, `MemoryMax=50%`), started without blocking, and reported as JSON with the last log lines of any that failed. A program in one calls the host like any other (`maxx send`, `maxx events`, `maxx wake`).

## Design Rationale

- **No root broker**: TAPs made at boot and a polkit rule for `maxx-vm@*` keep every VM unprivileged with no privileged daemon, at the cost of a fixed number of slots.
- **VMs on while enabled, not on demand**: nothing in max decides when a VM may go, so a resident unit, a browser tab or a background command is never cut off by an idle timeout. Memory for idle VMs is bounded by trimming and by the number of sandboxes.
- **One HTTP socket, attributed by process**: a guest is root, so a token handed to it protects nothing. The connection's process is the one identity it can't forge. Socket activation queues calls across max restarts with no proxy process per VM.
- **Varlink to the guest's systemd instead of SSH**: the answers are typed, max needs no SSH client, and a hung guest shows up as an unanswered question.
- **The image restarts VMs instead of switching them live**: host and guest always run the same contract, and most deploys touch only the host.
- **Replaceable agent, fixed fallback**: the image's agent is a default, not the only choice. The fallback is still the image's, so a broken replacement can never leave a chat silent without saying why.
- **fx in a background command**: systemd already gives stopping, time limits, output files and end notices. The host keeps no agent state.
