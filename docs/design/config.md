# Configuration

There are two layers, kept apart in the code by different types: the
configuration file holds deployment infrastructure and defaults
(`crates/max/src/config.rs`), and the database holds what each
conversation set for itself (`/model`, `/effort`, `/persona`,
`/proactive`, `/config`). They are never merged into one "configuration".

The Haskell version merged its configuration field by field from the CLI,
environment variables and YAML: environment variables silently overrode
the file, unknown keys were silently ignored, and production's came from
three places. None of that is kept.

## Source and validation

- **One source: the TOML file.** The CLI has only subcommands and
  `--config`. No `MAX_*` environment variables are read; the log level is
  in the file too. There are no precedence rules.
- **Strict parsing.** Every struct has `deny_unknown_fields`. Defaults are
  written once, in the code. An optional feature is an `Option<Section>`:
  leave the section out and the feature is off. A value with a form of
  its own is read as its type, so one that isn't of that form is the
  parser's error, with its place in the file: a `provider/model`, a base
  URL, a slot's address with its prefix, a gateway or a resolver. Cross-
  field checks run at startup (a referenced model must exist, say).
- **Secrets and private values are file paths.** Keys are
  `api_key_file`, `secret_file` and the like; identifiers that mustn't
  reach the public repository, such as the owners, are files too
  (`owners_file`, one per line). The configuration file holds nothing
  sensitive. Every secret file is read at startup, and a missing one stops
  max with an error.
- **No hot reload**: a change means a restart.

The top-level sections: `utc_offset`, `owners_file`, `log`, `database`,
`llm`, `platforms.qq` and `platforms.discord` (each optional), `limits`, and the optional `vm`, `media`, `search`,
`github` and `api`, each described with its feature.

## The module

- The module (`nix/module.nix`) is the flake's `nixosModules.<name>` on
  NixOS and `systemManagerModules.<name>` on another distribution; see
  [Hosts](#hosts).
- It takes a freeform `settings`, generated into
  the store with `pkgs.formats.toml`. Paths the module manages (the
  database socket, the media directory) are set in `settings` with
  `mkDefault`; no environment variables, no `environmentFile`.
- **Its database is in a Postgres cluster of its own**,
  `<name>-postgres.service`, which nothing else on the host shares. It is
  the flake's `postgresql`, 19, the dev shell's and CI's too, made by
  initdb with the arguments in `nix/initdb.nix` (the builtin provider's
  C.UTF-8). Its data is in `/var/lib/<name>-postgres`, and it listens on
  its socket in `/run/<name>-postgres` alone, no TCP, with peer
  authentication: max connects as the role of its name, which owns the
  database and isn't a superuser; the cluster's own user,
  `<name>-postgres`, is its superuser, and `<name>-psql` opens psql as it,
  for root. `postgresql.settings` goes into its `postgresql.conf`. Why:
  [Max has a Postgres cluster of its own](../decisions/own-postgres.md).
- **A new major version is moved to by hand.** The data directory's name
  has no version in it and Postgres doesn't start on another major
  version's data, so a new one stops there rather than start an empty
  cluster. With max stopped: dump the database with the new version's
  `pg_dump`, move the data directory aside, start the cluster, which
  makes a new one, restore into it, and start max.
- **Backups are the host's**: `pg_dump` as the cluster's user, on its
  socket.
- At build time `max check-config` validates the structure without reading
  the secret files, so a mistake fails the system's build.
- A changed configuration has a new store path, and systemd restarts the
  service; rotating a secret restarts it through sops-nix's
  `restartUnits`.

## Hosts

The module is one file for two hosts, a function of the host as of the
name: NixOS, and any other distribution with systemd, Ubuntu or Debian
say, applied by [system-manager](https://github.com/numtide/system-manager).
Both run the same units, users, cluster and VMs, all from the store; they
differ only in what besides systemd's units and users a host is
configured by:

| | NixOS | system-manager |
|---|---|---|
| The VMs' nft table | `networking.nftables` | `<name>-nft`, a oneshot that loads it with the flake's `nft`; the table stays when the unit stops, as the taps do |
| The rest of the firewall | the module opens NixOS's forward chain to the taps | the host's own: it must forward the taps' traffic (ufw's and Docker's forward chains drop by default) |
| IPv4 forwarding | the host's, checked when the system is built | the host's (`/etc/sysctl.d`), checked by `<name>-taps` when it starts |
| The polkit rule | `security.polkit` | a file in `/etc/polkit-1/rules.d`, read by the host's polkitd, which must be there |
| systemd's tools for max and the scripts | the system's | the flake's nixpkgs' (the host's systemd answers them) |
| AppArmor | none | where it is on, `<name>-apparmor` loads a profile for the flake's virtiofsd with the host's `apparmor_parser`: Ubuntu's restriction on unprivileged user namespaces refuses the mounts of virtiofsd's sandbox otherwise |

system-manager restarts a changed unit by `ReloadOrRestartUnit`, which
starts one that isn't running and reloads one that can reload. So
`<name>-vm-check` has `restartIfChanged = false` (it changes with every
deploy and runs only by hand), and on system-manager the cluster's unit
has no `ExecReload`, so that a new Postgres takes effect at the deploy.
`restartIfChanged = false` keeps the VMs' units as they run, as on NixOS.

A VM's unit gets the `kvm` group as a supplementary group rather than
max's user being made a member: the group is the host's, and on
system-manager the module declares no user or group it didn't make.

What neither host's configuration gives, a host other than NixOS must
have itself: KVM and `/dev/net/tun`, Landlock in the kernel's LSMs,
polkitd with JavaScript rules (0.106 or later: Ubuntu 24.04, Debian 12),
and a multi-user Nix. machined is optional: without it (Ubuntu's
`systemd-container`) a VM isn't registered as a machine, which only logs.
The nested test `nestedChecks.x86_64-linux.system-manager` boots
Ubuntu 24.04 with the module and runs vm-check, a VM kept on, and a
deploy in it.

## Settings a conversation sets

Some limits are set by each conversation, with the command `/config` or
Max's tool `config`, so that Max can configure itself.

- **Which**: `idle_window_secs`, how long a core waits idle before it ends,
  60 to 7200 (see the [Processing flow](actor.md#processing-flow)); and
  `call_time_secs`, the wall clock of each call a program or command makes
  to one of Max's tools, `tools.file` included, 10 to 600. They are
  `max_core::limits::Setting`. Each name is the same in the configuration
  file, the command, the tool and `/status`, and each range is written
  once, in `Setting::range`, which the file's validation, the command's
  parser and the tool's schema all use.
- **Precedence**: the conversation's value, else the configuration file's,
  else the default in `limits.rs`. The file's are in `[limits]`
  (`call_time_secs`); the idle window is each provider's
  `idle_window_secs`, since it follows that provider's cache. A
  conversation holds one value per setting, whoever set it: the last to set
  it wins, a person's `/config` and Max's `config` alike.
- **Stored** in `conversation_settings.overrides`, JSON with a key per
  setting set. A value that can't be read counts as unset, rather than
  stopping the conversation.
- **When a change takes effect**: the idle window at once, for the running
  turn too (the actor works out its deadline on every pass); the call time
  from the next call of one of Max's tools, which takes it as it starts.
- **`/config`** lists every setting, with the default after those that are
  set; `/config <name>` shows one; `/config <name> <number>` sets it and
  `/config <name> default` clears it. Anyone can look; setting needs the
  group owner, an administrator or an owner (in a private chat, the other
  party), as it changes only this conversation and costs no money. A reply
  reads `call_time_secs set to 120; takes effect from Max's next program or command`.
- **`config({ idle_window_secs?, call_time_secs? })`**: with no arguments
  it only shows; a field given sets it, and 0 returns it to the default
  (null means "not given", as everywhere in the tools). It returns each
  setting's `{ value, default }`. Whether to change one is Max's judgement,
  as with `mute_member`: when someone asks with a sensible reason, or when
  it needs to, saying so briefly afterwards. The change goes through the
  actor (`Request::Configure`), the settings' only writer.

## Models

As in Codex, pi and Hermes, three layers:

1. **Provider: how to connect.** The address, the protocol (`responses`,
   `chat` or Anthropic's `messages`), authentication, headers, retries,
   timeouts, NInfer's cache breakpoints `cache_breakpoints`, Anthropic's
   cache lifetime `cache_ttl`, and the idle window `idle_window_secs`
   (300 by default). One address serving two protocols is two providers.
   The idle window follows the provider's cache lifetime: OpenAI's (from
   GPT-5.6) is at least 30 minutes, renewed on every read; Anthropic's 5
   minutes, or an hour as an option; Gemini publishes none, and keeps only
   whole messages after a few minutes (see
   [decisions/tail-split-by-turn.md](../decisions/tail-split-by-turn.md));
   DeepSeek's lasts hours to days; local vLLM and SGLang are limited only
   by GPU memory.
2. **Model: what it is.** A model sits under its provider, and its table
   name is the model id sent to the API. It records the context window,
   the maximum output, the input modalities, whether it reasons, default
   sampling and its price.
3. **Selection: who uses which model, and how.** The default, and the
   model and effort of each role: `intent`, and the optional `caption`
   and `job` (the background agents' default). References are
   `provider/model`, split at the first `/`; provider names may not
   contain `/`.

```toml
[database]
url = "postgresql:///max?host=/run/max-postgres&user=max"

[platforms.qq]
app_id_file = "/run/secrets/max/qq-app-id"
app_secret_file = "/run/secrets/max/qq-app-secret"

[platforms.discord]
token_file = "/run/secrets/max/discord-token"

# Optional: the defaults of what a conversation may set with /config
[limits]
call_time_secs = 60

# Selection: who uses which model, and how
[llm]
default = { model = "cliproxy/gpt-5.6-luna", effort = "xhigh" }
intent = { model = "local/qwen3.5-4b" }

# Provider: how to connect
[llm.providers.cliproxy]
base_url = "https://cliproxy.example/v1"
protocol = "responses"
api_key_file = "/run/secrets/max/cliproxy-api-key"
retries = 2
stream_idle_timeout_secs = 120
idle_window_secs = 300

# Model: what it is (the values are only examples)
[llm.providers.cliproxy.models."gpt-5.6-luna"]
context_window = 400000
max_output = 128000
reasoning = true
price = { input = 1.25, cached = 0.125, output = 10 }   # US$ per million tokens

[llm.providers.local]
base_url = "http://127.0.0.1:8080/v1"
protocol = "chat"

[llm.providers.local.models."qwen3.5-4b"]
context_window = 32768

[llm.providers.anthropic]
base_url = "https://api.anthropic.com/v1"
protocol = "messages"
api_key_file = "/run/secrets/max/anthropic-api-key"
cache_ttl = "1h"

[llm.providers.anthropic.models."claude-opus-5-5"]
context_window = 1000000
max_output = 128000
price = { input = 4, cached = 0.2, output = 20 }
```

- A streaming request has an idle timeout rather than a total duration, and
  retries are the provider's. (The Haskell version allowed 1800 seconds an
  attempt, and on bad evenings the retries compounded.)
- There is no built-in model catalogue; at startup the configuration is
  checked once against the server's `/models`.
- `price` is the maker's list price in US dollars per million tokens:
  `input`, `cached` (input read from the cache; `input` if left out) and
  `output`, reasoning included. It is the public API price even for a
  model reached through a subscription or free to us, so that the cost
  `/status` shows compares models; a model without one is left out of that
  cost, which then reads `≥ $…`. Tiers for long prompts are ignored.
- **Messages** sends the key as `x-api-key` with `anthropic-version`
  (`2023-06-01`); a beta feature is a provider's `headers`
  (`anthropic-beta`). An effort turns on adaptive thinking with that
  `output_config.effort`; without one, the model's default applies. The
  request always carries an output limit, the model's `max_output` or
  32,000. Anthropic caches only up to a marked block; where the marks go
  is in [Rules for a stable prefix](context.md#rules-for-a-stable-prefix).
  `cache_ttl` (`5m` by default, or `1h`) is how long what turns share is
  kept: an hour pays twice the input price to write it, and is worth it
  where a group's turns come more than five minutes apart. A turn's own
  calls are marked for five minutes. Background agents don't run on a
  `messages` provider: fx in the guest is given Chat and Responses
  connections only, and `llm.job` naming one is refused.
- `video = true` marks a model that can watch video; `tools.video` exists
  only on such models (see [Multimodal results](tools.md#multimodal-results)).
- `/model` picks a `provider/model`, or with `default` drops the
  conversation's choice, so that it follows `llm.default` again; `/effort`
  picks only the effort; there are no profiles that differ only in
  effort. (The Haskell version folded the three layers into one: of
  tank's 23 profiles, 7 had distinct addresses.)
- A conversation's choice outlives the model it names: taken out of the
  configuration, the model stays in the conversation's settings. Its
  turns then run on `llm.default`, with a warning in the log for each,
  and its idle window is the default's; `/status` names the model that
  is gone, and `/model` picks another.
- Intent has no options; its constants are in `max-core` (see
  [Intent](intent.md)).

## Open

What the model is told of isn't configurable per conversation yet: the
limits in the system prompt, in `run_code`'s and `shell`'s descriptions or
in a tool's guide (`RUN_TIME`, `BACKGROUND_TIME`, `SHOWN_BYTES`,
`PICTURES_PER_RUN`, `VIDEO_SECONDS`, `KEPT_FILE_BYTES`, `SENT_FILE_BYTES`,
`MEMORY_TOKENS`, …). The prompt and the tools are the same for every
conversation, so that they stay cached; these would need them rendered per
conversation, and a change would show only from the next turn. Those that
cost money (`MEMORY_TOKENS`, say) would be for owners only, like `/model`.
Those that keep the plumbing honest (`CALLS_AT_ONCE`,
`CONNECTIONS_AT_ONCE`, the byte caps,
`MEMORY_FILE_BYTES`) and the classifier's guard `JUDGED_WAKES_PER_HOUR`
stay fixed.

A Messages provider's cost is reckoned low: `llm_usage` has no column for
input written to the cache, so it counts at the input price, where
Anthropic charges 1.25 times that (twice for `1h`). Its price would need a
`cache_write`, and the row the tokens written.

Background agents on a `messages` provider need fx's own name for the
protocol and a third connection in `nix/fx.sh`, a change of the guest's;
the forward on `/llm` already sends such a call with `x-api-key`.
