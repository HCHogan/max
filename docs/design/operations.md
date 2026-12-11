# Operations, Configuration, and Commands

This document covers how Max is configured, deployed, operated in chat, tested, and kept up to date.

## Configuration

Settings are strictly split into two non-overlapping layers:

1. **Static TOML (`--config <path>`)**: Infrastructure, credentials, providers, models, and defaults (`crates/max/src/config.rs`). No `MAX_*` environment variables, no CLI overrides, and no hot reload.
2. **Per-conversation DB state (`conversation_settings`)**: Runtime overrides set by chat commands or Max's `config` tool (`/model`, `/effort`, `/persona`, `/proactive`, `/config`).

Every TOML struct uses `#[serde(deny_unknown_fields)]`. Optional subsystems (`vm`, `media`, `search`, `github`, `api`, `platforms.*`) are enabled only when their section is present. All secrets and private IDs (API keys, bot tokens, `owners_file`) are file paths read at startup; missing or empty files fail startup immediately.

### Top-Level Sections

| Section | Purpose |
| --- | --- |
| `utc_offset`, `owners_file`, `direct_file`, `log` | Clock offset for model timestamps (default `+08:00`), `platform:id` owner list, the list in the same form of other accounts that may open a direct chat, and tracing log level. |
| `database` | `path` of the SQLite database file, created on first start; the module sets `/var/lib/<name>/max.db`. |
| `llm` | Three-layer model configuration: `providers`, per-provider `models`, and role selections (`default`, `intent`, optional `caption`, optional `job`). |
| `platforms.qq`, `platforms.discord` | Adapter-specific sections parsed by `max-qq` / `max-discord` in `max-cli`. |
| `limits` | Default per-conversation tool call timeout (`call_time_secs`). |
| `vm`, `media`, `search`, `github`, `api` | Optional microVM slots/resources, media store path, Exa web search, GitHub commit identity, and host-keyed API proxy definitions. |

### Three-Layer LLM Configuration

1. **Providers (`[llm.providers.<name>]`)**: Provider names cannot contain `/`. Configures `base_url`, `protocol` (`responses`, `chat`, `messages`), `api_key_file`, custom `headers`, `retries`, `stream_idle_timeout_secs` (per-chunk idle timeout, not total duration), `idle_window_secs` (default `300`), `cache_breakpoints` (Chat/NInfer), and `cache_ttl` (`5m` or `1h`, Anthropic Messages).
2. **Models (`[llm.providers.<p>.models."<id>"]`)**: Declares `context_window`, optional `max_output`, `temperature`, `top_p`, `video` (enables `tools.video`), and optional `price` (`{ input, cached?, written?, output }` in USD per million tokens, `written` being the cache write price; unpriced calls show a `≥` floor in `/status`).
3. **Selections (`[llm]`)**: `default`, `intent`, optional `caption` (must support vision), and optional `job` (background `fx` agents; must use `chat` or `responses`). Referenced as `provider/model`.

If a conversation's saved `/model` is later removed from config, turns automatically fall back to `llm.default` (and its `idle_window_secs`), logging a warning and showing `default (fallback from ...)` in `/status`.

### Per-Conversation Limits

Managed via `/config` or Max's `config` tool (`conversation_settings.overrides` JSON; last writer wins):

| Setting | Valid Range | Default Source | When It Applies |
| --- | --- | --- | --- |
| `idle_window_secs` | `60..=7200` | The turn's model's provider `idle_window_secs` (default `300`); `/config` shows the default model's | Immediately (including active turn) |
| `call_time_secs` | `10..=600` | `[limits].call_time_secs` (default `60`) | Next tool call |

## Deployment (`nix/module.nix`)

`nix/module.nix` exports both `nixosModules.<name>` and `systemManagerModules.<name>` (for Debian/Ubuntu hosts).

- **Config generation and build-time check**: Freeform `settings` are rendered to TOML in the Nix store and validated at build time with `max check-config` (which checks structure and cross-field constraints without reading secret files). Config changes trigger a systemd restart; secret rotations restart via sops-nix `restartUnits`.
- **Database**: One SQLite file in max's state directory (`/var/lib/<name>/max.db`, with its `-wal` and `-shm`), which max creates and migrates when it starts; no database service. `<name>-sqlite` opens it read-only as max's user, for root. A copy for backup is taken with `VACUUM INTO` while max runs, never by copying the files.
- **Host portability (NixOS vs `system-manager`)**:
  - On non-NixOS hosts (any distribution `system-manager` takes, with systemd ≥ 258, KVM, `/dev/net/tun`, Landlock LSM, and polkitd ≥ 0.106), the module adds `<name>-nft` for the VM NAT table, `/etc/sysctl.d` for IPv4 forwarding, `/etc/polkit-1/rules.d` for unprivileged VM unit control, and `<name>-apparmor` for `virtiofsd` under Ubuntu's unprivileged user-namespace restrictions. The host firewall must allow VM forwarding.
  - Because `system-manager` uses `ReloadOrRestartUnit`, VM units and `<name>-vm-check` set `restartIfChanged = false`.
  - The systemd floor is the first release whose service manager answers at a Varlink socket, which `max` asks about units (see [vm-and-jobs.md](vm-and-jobs.md)). Activation checks it before changing anything and refuses an older host; on NixOS it is a build-time assertion.
  - Non-NixOS deployment is verified by `nestedChecks.x86_64-linux.system-manager`, on Ubuntu 26.04.

### `max vm-check`

`max vm-check --config <path>` boots a dedicated check VM on the last configured slot (under `<vm.dir>/check` with `check-` unit prefix so it never collides with production VMs) and runs end-to-end checks across `shell`, `run_code`, Playwright/Chromium + extensions, `maxx` CLI, `maxx show`/`video`, `/work/.max/systemd` units, `Vm::about`, cancellation, background commands, and a mock-provider `fx` agent.

## Chat Commands

Commands never reach the core's state machine. Their table, parser and ranks are `max-core`'s (`max_core::command`), so that every program that reads a conversation's ledger takes a command row the same way. The conversation actor parses every command, records it in the ledger as a command row, visible to any running turn, and acts on its own. A command follows the setting it changes (`Command::handler`): `/model`, `/effort` and `/persona` are the agent's and `/proactive` the classifier's, and each reads the command row in the ledger as any follower does, checks the sender's rank, changes its own settings, which nothing else writes, and answers through the actor. `max_core::command::SPECS` and `Command::rank` (`crates/max-core/src/command.rs`) are the single source of truth for parsing, tests, and Discord slash-command registration.

- **Syntax**: `/` or full-width `／` followed by a known command name. In groups, commands must `@` Max (replies do not count); in DMs, no `@` is needed. Discord exposes all commands as global slash commands with interactive cards/modals; QQ uses an externally configured command panel (`/v2/panels`).
- **Reply style**: Replies render in a fenced `text` code block (brief English, marked `sent by the system`), except `/status`, which uses native Markdown (`**key**: value` so QQ does not swallow spaces after bold). Changes that do not affect an active turn state `applies to next turn` or `applies after current turn ends (idle timeout: <dur>)`.

### Permission Ranks and Command Reference

Ranks are cumulative (higher ranks include all lower ones):

| Minimum Rank | Commands |
| --- | --- |
| Anyone | `/status`; read-only `/model`, `/model list`, `/effort`, `/proactive`, `/persona`, `/config` |
| Group owner & admins | `/kill`, `/stop`, `/start`, set `/persona`, `/clear`, `/unclear`, set `/config` |
| Group owner (or DM peer) | `/link`, `/unlink` |
| Bot owners (or DM peer) | set `/model`, `/effort`, `/proactive` |
| Bot owners | `/bind` |

Key command behaviors:

- `/status`: Answered twice, each by the one who knows. The agent's reply has the model and effort the next turn uses (or fallback), the running turn's round (with its model, if that differs), whether the persona is the conversation's own, the `/clear` watermark, and the idle window. The host's reply shows 4 Markdown blocks — (1) `maxx` version, the open turn and how long it has run / `/stop` / hourly wakes, VM links (`→c#N` / `←c#N`), and `/config` overrides; (2) 24h and 7d conversation LLM spend/tokens/cache rate (excluding background agents); (3) VM OS/arch, memory, host-counted `/work` disk usage, and systemd units (failed first with `✗`, then running, then other; max 12 lines; off VMs are not started; actor waits at most **2s** total); (4) `maxx`, `vm`, and `host` uptimes.
- `/kill`: Quietly cancels the running turn and asynchronously has the guest's systemd stop the transient `max-job-*.service` units in the VM (resident units continue running). Sends no reply.
- `/stop` / `/start`: Pause and resume replies while still recording all messages in the ledger.
- `/clear` / `/unclear`: Set or remove the context watermark (`cleared_upto`), which is the agent's: a turn's base begins after the `/clear`'s own row.
- `/model`, `/effort`, `/proactive`, `/persona`, `/config`: Inspect or update per-conversation settings. `/model`, `/effort`, `/persona`, `/clear` and `/unclear` are the agent's and `/proactive` is the classifier's: each keeps its setting and answers. `/status` doesn't show `/proactive`.
- `/bind`: Issued in DM and redeemed in an unbound group within 10 minutes; the group becomes a new conversation.
- `/link` / `/unlink`: Manage one-way cross-chat VM access (see [VM and Jobs](vm-and-jobs.md#cross-chat-vm-links-link-and-unlink)).

## Testing and Dependency Pinning

### Critical-Path Testing

Tests run under `cargo-nextest` (with temporary `#[sqlx::test]` databases) and intentionally focus on high-cost, silent-failure paths rather than exhaustive coverage of trivial glue:

- **Unit & integration tested**: `max-core` and `Intent` state machines; reply parser and segmenter; what a request shows the model, the base and the rows that follow, read from the requests the scripted provider gets; LLM lowering and recorded provider streams; ledger CRUD and migrations; actor turn lifecycles and cancellation, run by the VM's agent and classifier over the bus and `/llm`; group binding and crash recovery; QQ/Discord inbound and outbound; codemode runner; VM caller attribution; `/work` symlink and API base-URL confinement; command parser and `Scope`.
- **Verified elsewhere**: Chunker properties are formally proved in Lean 4 (`verify/`); guest jobs, `fx` wrapper, and full VM plumbing are covered by `scripts/check-fx`, NixOS `jobs` check, `max vm-check`, and the nested KVM test.

### Nightly Pin Updates

`.github/workflows/pins.yml` runs `scripts/update-pins.sh` (`nix run .#update-pins`) nightly at **13:17 UTC**, creating one commit per updated pin and pushing directly to `main` after `nix flake check --impure` passes:

- **Auto-updated**: `Cargo.lock` (only crate releases published **≥ 7 days** ago to mitigate supply-chain attacks) and flake inputs `crane`, `rust-overlay`, `microvm`, `llm-agents`, `system-manager`, `nix-vm-test`, and `advisory-db`.
- **Failure handling**: If the combined update fails `nix flake check`, pins are tested individually; failing pins are dropped and recorded on a single GitHub issue ("Pins that stayed"), which auto-closes on the next clean run.
- **Manual pins**: `nixpkgs` revisions, `rust-toolchain.toml`, `Cargo.toml` version ranges, and urgent security fixes (`cargo update --package <name> --precise <version>`).

## Design Rationale

- **A database file over a database service**: max is the database's only user and runs as one process, so SQLite in it leaves nothing else to run, upgrade or authenticate against; see [storage-and-context.md](storage-and-context.md#design-rationale).
- **Direct-to-`main` nightly pins with a 7-day crate cooldown**: Avoids Dependabot/Renovate PR churn while still gating every bump behind full CI (`deny`, `audit`, `machete`, `fx`, `jobs`, `nextest`) and protecting secrets/DB from day-zero malicious crate releases.
- **Critical-path test budget**: Trimming brittle tests of command wording, config parsing, and glue code keeps the suite fast and readable while relying on formal verification (`verify/`) and NixOS VM tests for end-to-end invariants.
