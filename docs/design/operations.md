# Operations, Configuration, and Commands

## Configuration

`max` reads one TOML file (`--config`). Unknown fields are errors. Secrets and private ids are never in the file itself: it names files that hold them, read when max starts. `max check-config` checks a file without reading any secret, and the NixOS module runs it at build time.

### Top-Level Sections

| Key | Meaning |
| --- | --- |
| `utc_offset` | The chats' clock, `+08:00` by default. Guests get it as `offset_secs`. |
| `owners_file` | The bot's owners, one `platform:native_id` per line (`#` comments). |
| `direct_file` | Further accounts whose DMs become sandboxes without a code. |
| `log.level` | A `tracing` filter. |
| `database.path`, `media.dir` | The ledger file and the file store. |
| `platforms.qq` | `app_id_file`, `app_secret_file`. |
| `platforms.discord` | `token_file`. |
| `search` | `free` (try Exa's keyless endpoint, default true) and `api_key_file` (Exa keys, one per line). Without `[search]`, `/web/search` is `unavailable`. |
| `github` | `login`, `user_id`: the git author for commits in the guests. |
| `api.<name>` | A keyed API for the guests (see [tools.md](tools.md#host-keyed-api-proxy-apinamepath)). |
| `vm` | `guest`, `mkfs`, `systemctl`, `systemd`, `unit`, `roots`, `dir`, `slots`, `dns`, and the VMs' size: `cpus` (default 2, at least 2), `memory_mib` (4096), `disk_gib` (64). The module fills in everything but the size. |

### LLM Configuration

`llm.providers.<name>` defines an upstream:

- `base_url`, `protocol` (`chat`, `responses` or `messages`), `api_key_file`, and extra `headers`;
- `retries` (default 2), `stream_idle_timeout_secs` (120), `idle_window_secs` (300);
- `cache_breakpoints`, and `cache_ttl` (`5m` or `1h`);
- `models.<id>`: `context_window`, `max_output`, `temperature`, `top_p`, `video`, and `price` (`input`, `cached`, `written`, `output` per million tokens) for `/host usage`.

A model is named `provider/model` everywhere. `llm.job` (`model`, `effort`) is the background agents' model behind `GET /llm`, and can't be on the Messages protocol. Which model a turn and the classifier use is not the host's to say: it is the guest image's `/etc/max/agent.json` (the module's `vm.agent`) and the chat's `/model`.

## Deployment (`nix/module.nix`)

`nix/module.nix` exports `nixosModules.maxx` and a `system-manager` module for other distributions. Its options are `enable`, `package`, `settings` (rendered to TOML and checked with `max check-config`), and `vm.{enable, guest, agent, slots, subnet, dns}`.

- **Units**:
  - `maxx.service` is max, with `KillMode=mixed`, `TimeoutStopSec=30`, `MemoryMax=4G`, `LimitNOFILE=65536`, and `stopIfChanged = false`.
  - `maxx.socket` owns `max.sock`.
  - `maxx-vm@.service` is a VM, with `restartIfChanged = false`, so a changed unit file applies at the VM's next boot.
  - `maxx-taps` creates the TAPs, and `maxx-vm-check` runs `max vm-check`.
  - `maxx-sqlite` opens the ledger read-only as max's user, and `maxx-ssh <id>` is a root shell in a VM.
- **The guest's image**: `vm.guest` is the flake's guest with `vm.agent` in it. Changing either changes the image, so the deploy restarts every VM (see [vm-and-jobs.md](vm-and-jobs.md#boot-attach-resets-and-deploy-restarts)). Nothing checks at build time that `vm.agent` names a configured model.
- **Database**: `/var/lib/maxx/max.db`, created and migrated by max at start. There is no database service. Back it up with `VACUUM INTO` while max runs, never by copying the files.
- **Other hosts**: through `system-manager`, on any distribution with systemd ≥ 258, KVM, `/dev/net/tun`, Landlock and polkit. There the module adds `maxx-nft` for the VMs' nftables table, a sysctl for IPv4 forwarding, the polkit rule under `/etc`, and `maxx-apparmor` for virtiofsd under Ubuntu's user-namespace restriction. The systemd floor is the first release with the Varlink service manager max asks about units.

### `max vm-check`

`max vm-check --config <path> [--command <cmd>]` boots a VM of its own on the last slot, under `<vm.dir>/check` with a `check-` unit prefix and a fresh database and sandbox. It serves that VM as max would, runs the command as root with `bash -c` in a transient guest unit, prints what it wrote (kept in `/work/.max/max-run-*.out`/`.err`), and stops the VM.

### `max migrate-v1`

`max migrate-v1 --from <old.db> --to <new.db> [--owners <file>]` copies a database of the previous schema into a new, empty ledger. It keeps the ids, so sandbox directories, links and `#id`s carry over. Chats of a retired QQ account keep their history as QQ sources whose native ids begin with `legacy:`: no chat of the bot's matches one, so nothing arrives there, and QQ refuses what is sent to one. Sends that failed and the agent's orders aren't copied. The old file is only read.

## Host Commands

Text starting with `/host` (after an optional mention of the bot) is the host's. Everything else starting with `/` is the guest's. Commands and their answers are recorded as ordinary events, so the agent sees them. They may be run by the group's owner, by anyone in a DM, or by a bot owner. `/host bind <code>` in a chat that is already bound only says which sandbox it is in.

| Command | Does |
| --- | --- |
| `/host bind` | Issues a 10-digit code, valid for 10 minutes. In a group it joins the redeeming chat to this sandbox. In a DM it makes a new sandbox for the redeeming chat. |
| `/host bind <code>` | In an unbound chat, redeems a code. |
| `/host link` | Issues a code that lets the redeeming sandbox's VM `ssh` into this one. |
| `/host link <code>` | Redeems it. A sandbox's own code is refused. |
| `/host unlink c#N` | Removes the links in both directions. |
| `/host stop` | Disables the sandbox and stops its VM. Events are still recorded. |
| `/host start` | Enables it. The sandbox's `resumed_after` becomes the newest event, so what was said while stopped is readable but wakes nothing. |
| `/host restart` | Stops the VM and boots it again. |
| `/host fallback` | Hands the chat to the image's fallback agent until `max-agent.service` starts again. |
| `/host status` | Whether the sandbox is stopped, the VM's state, uptime and memory, its sources, and its links. |
| `/host usage` | Model spend over 24 h and 30 d, per model, priced from the configuration (`≥` when a model has no price). |

The agent's own commands (`/model`, `/kill`, …) are in [runtime.md](runtime.md#commands).

## Testing and Dependency Pinning

### Critical-Path Testing

Tests run under cargo-nextest, with a temporary `#[sqlx::test]` SQLite file each. They cover what would fail silently and cost the most:

- **The host's routes and ingest** (`crates/max/src/tests.rs`, against a platform that only records): a sent message is in the chat and in the ledger as one event, a native call records what it sent, the event stream follows the ledger, a slow file keeps the order and the resume point, and host commands are recorded with their answers.
- **Isolation**: a call belongs to the VM that made its connection, a call whose caller left isn't begun, an API call stays below its base and never passes the key back, only public addresses are fetched, and a file is found only by the sandboxes it was granted to.
- **The ledger read back as written**: events, idempotent platform ids, `resumed_after` on start, and `migrate-v1` keeping ids.
- **The adapters against recorded gateway payloads**: QQ and Discord messages as the ledger records them, native calls confined to their chat, a native send recorded from its answer, QQ's rate window, Discord's own doings left to the REST answers, click acknowledgement, and splitting long text.
- **The agent's state machines without IO**: the turn (`run`), the classifier's batches and cap, the splitter, the tail's strides and shared prefixes, and memory within its budget.
- **What the model is shown**: the rendered timeline and the system prompt as insta snapshots, a turn's requests read from the scripted provider, and the LLM codec against recorded streams.
- **One pass through the agent for each way a turn starts and ends**, against a fake host (`crates/max-agent/src/testing/fake.rs`) with `/events`, sends and a scripted `/llm`: a mention, a backlog that wakes nothing, a wake then `/kill`, and a failed turn.
- **The VM service's contact with systemd**: whose unit a process is in, a unit's activity, a script started as its own unit, and a boot record read as written.

The guest's jobs, `fx` wrapper and VM plumbing are covered outside nextest:

- `scripts/check-fx` and the flake's `fx` check run the pinned fx against a fake `/llm`.
- The NixOS `jobs` check runs calls, background commands and their notices, resident units, a call made while max restarts, and fx in a background command.
- `nestedChecks.<system>.vm` boots real VMs: attribution, links, the agent and its fallback, restarts and deploys, resets, and the network's isolation.
- `nestedChecks.<system>.system-manager` does the same on Ubuntu.

### Nightly Pin Updates

`.github/workflows/pins.yml` runs `scripts/update-pins.sh` (`nix run .#update-pins`) every night. It makes one commit per moved pin and pushes to `main` what `nix flake check --impure` passes:

- **Moved automatically**: `Cargo.lock`, only to crate releases out for at least 7 days, and the flake inputs `crane`, `rust-overlay`, `microvm`, `llm-agents`, `system-manager`, `nix-vm-test` and `advisory-db`.
- **Failures**: when the combined update fails, each pin is tried alone. The ones that fail are dropped and listed in one issue, "Pins that stayed", which closes on the next clean run.
- **Moved by hand**: the nixpkgs revisions, `rust-toolchain.toml`, `Cargo.toml`'s ranges, and urgent fixes (`cargo update --package <name> --precise <version>`).

## Design Rationale

- **Secrets as files**: the configuration can live in the Nix store and be checked at build time, while the secrets stay in sops and rotate without a rebuild.
- **The guest's model choices in the image, not the host's configuration**: the host has no idea what an agent is. Defaults ship with the agent that reads them, and a chat overrides them with `/model`.
- **Host commands prefixed `/host`**: the guest owns the bare `/` namespace, so a replacement agent can define any commands without colliding with the host's.
- **Nightly pins straight to `main` with a 7-day crate cooldown**: every bump passes full CI, there is no PR churn, and day-zero malicious releases are avoided.
- **A small critical-path test budget**: tests guard ordering, isolation, idempotency and what the model sees. Wording, configuration parsing and glue are left to the NixOS checks and use.
