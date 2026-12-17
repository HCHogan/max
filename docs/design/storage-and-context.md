# Storage, Identity, and Context

The host keeps one SQLite ledger of everything the chats say, plus a content-addressed file store. The default agent keeps its own SQLite database in the VM: a copy of the sandbox's events, and what it alone needs (wakes, turns, settings). The agent projects each turn's context from that copy.

## The Ledger (`max-db`)

One SQLite file (`database.path`) in WAL mode, opened with 8 read connections and a single write connection. Every write transaction is `BEGIN IMMEDIATE`, so writers queue on the pool instead of failing with `SQLITE_BUSY`. Times are stored as microseconds since the epoch. Opening the file takes a lock on its directory while migrations run, so two processes never migrate at once. Queries are checked at compile time against the dev database, or offline against `crates/max-db/.sqlx`.

| Table | Holds |
| --- | --- |
| `sandboxes` | `id`, `enabled`, `resumed_after` (the newest event when it was last started), `created_at`. |
| `sources` | A chat: text id (`qq-g-…`, `qq-d-…`, `dc-c-…`, `dc-d-…` + native id), its sandbox, platform, `direct`, native id, `scope` (what the adapter needs to address it, as JSON), title, and whether it is `unbound`. Unique per platform and native id. |
| `principals` | A person: `id` and a name. |
| `identities` | A platform account → its principal. An account seen for the first time gets a new principal. |
| `events` | The timeline (see below). |
| `media` | A stored file: sha256, size, MIME type. |
| `sandbox_media` | Which sandboxes may read which files. |
| `links` | One-way VM links between sandboxes (`from_id → to_id`). |
| `llm_usage` | One row per metered `/llm` call: sandbox, provider, model, the effort the request asked for, input, cached, cache-write, output and reasoning tokens, time to the first output (thinking included), duration. |
| `gateway_sessions` | Each platform gateway's session id, sequence number and resume URL. |

### Events

An event is one thing that happened in a source. It has a kind (`message`, `edit`, `delete`, `react`, `unreact`, `event`), its sender as they were then (principal, name, chat role, whether a bot owner), whether the platform says it addresses the bot, a target event for anything that isn't a message, the text with mentions as `<@principal>`, the mentions' names, the attachments, the platform id, the platform's quote id, and the raw payload.

- **Append-only**: an edit or recall is a new event targeting the old one. Nothing is updated in place.
- **Idempotent**: `(source, native_id)` is unique. `record` upserts and says whether the event is new, so a gateway replay, a resume overlap, or the echo of the host's own send is the same event. A recall the host made has native id `<id>#recall`, so the gateway's later delete notice matches it. A Discord edit has `<id>@<edited_timestamp>`.
- **Files are granted on record**: an event's attachments are added to `sandbox_media` for its sandbox in the same transaction.
- **Roles and names live on events**: there is no member table. `/members` reads each person's latest name, role and owner flag from the sandbox's own events, so a sandbox learns nothing about people it hasn't seen.

### Files (`crates/max/src/store.rs`)

Files are stored under `media.dir` by SHA-256: fetched attachments, and uploads through `POST /media`. A sandbox reads a file only if it is granted one in `sandbox_media`, through an event of its own or its own upload. Lookups take a full hash or a unique prefix of at least 12 hex digits among the sandbox's files. The largest file is 64 MiB.

## Identity and Binding

- **Bot owners** are listed in `owners_file`, one `platform:native_id` per line. They may run `/host` commands anywhere, and their events carry `is_owner`.
- **Direct chats** become sandboxes on their own only for owners and the accounts in `direct_file`. Every other chat needs a code: `/host bind` issues a 10-digit code valid for 10 minutes, and `/host bind <code>` in an unbound chat joins that chat to the issuing sandbox, or to a new one when the code was issued in a DM.
- **Unbinding**: `/host unbind` marks the chat's source `unbound`, which makes it an unbound chat again: it is in no sandbox's sources, nothing it says is recorded, and a code binds it again, to the code's sandbox, reusing the row. Its events stay in the sandbox they were written in, and a reply, edit or reaction finds what it names only among the events of the source's sandbox now, so a chat bound elsewhere doesn't point into its old sandbox. A sandbox left with no chat is stopped, since no chat is left to stop or start it.
- **The permission unit is the sandbox.** Anything one person in its chats can make Max do, everyone can. The host doesn't gate any act by who asked for it. Who may run `/host` commands is the host's only rank: the group's owner, anyone in a DM, and the bot's owners. The default agent keeps its setting-changing commands to the chat's owner and admins as well (see [runtime.md](runtime.md)), as a guard against slips rather than a permission.

## The Agent's Database (`/work/.max/agent.db`)

The default agent's database, WAL mode, with a 10 s busy timeout. It is the agent's own, not the host's, and holds:

| Table | Holds |
| --- | --- |
| `events` | Every event the agent received from `/events`: id, source, sender, name, text, and the whole event as JSON. Rebuilt from `after=0` if lost. |
| `wakes` | Lines only Max reads: from `maxx wake`, background-command notices, restart notices, and failed turns. Each has its source, the newest event at the time, and whether a turn has taken it. |
| `turns` | Each turn's start, end, model, cut point, outcome, usage and transcript. |
| `settings` | The chat's `/model`, `/effort`, `/persona`, `/idle`, the `/clear` point (`/unclear` drops it), and the wake cursor. |
| `media` | The kinds and filenames of files seen or uploaded, for resolving `<media:prefix>`. |

`maxx history`, `maxx wake` and the agent read the same file. A replacement agent at `/work/.max/agent` doesn't have to keep it, but then `maxx history` has nothing to search.

## Context Projection and Prompt Cache Stability

A turn's base is assembled from the least volatile part to the most, so successive requests share a long cached prefix:

1. **The system prompt**: the persona (`/persona`, or the default), the scene, the one tool and `maxx`, the memory rules, the chat rules, a section for each platform among the sources, and the keyed APIs. It changes only when the persona, the platforms or the APIs do.
2. **The tail**: the timeline from the `/clear` point up to the first wake, at most 3000 events, rendered one line each (`render.rs`: `[#id HH:MM sender …] text`, with attachments as `(kind hash12: name)`). A sandbox with several sources starts each line with the source's tag: the platform's (`qq`, `dc`) for its only source there, else with the kind of chat (`qq群`, `qq私聊`, `dc频道`), numbered in the sources' order where that is shared too (`qq群1`, `qq群2`). The tag is short because every line carries it; `[来源]` gives each source's id beside it. It is split into user items at the places where the last 16 turns cut theirs, so a new turn's request begins with an earlier turn's items byte for byte.
3. **The volatile block**: `[现在]` (the time), `[来源]` (the sources and their limits), the people in context with their roles, the VM links, `[记忆]` (the memory file), and `[新消息]`, the lines from the first wake on, with their pictures inline.

### Token Budgets

Tokens are estimated as one per three bytes, and the provider's count replaces the estimate once a call reports it. The tail's budget is `high = min(window / 8, 64000)` and `low = high / 2`. While the tail is under `high` it only grows. Past `high`, it drops whole strides of `high − low` tokens from its start, so its first line moves only once per stride and the cache survives in between. Older lines are found with `maxx history`.

### Prefix Stability Rules

- Nothing in the system prompt or the tail depends on the clock, the turn, or the model's settings.
- A turn never rewrites its own earlier items. New chat lines arrive as `[新消息]` items appended at the next model call.
- The tail's cuts are the earlier turns' cut points, which the `turns` table keeps.
- Pictures are fetched from `/media` once per turn and resized (long edge 1568 px; a PNG, JPEG or WebP of up to 1 MiB is kept as it is). At most 20 MiB of a picture and 32 MiB of a video is read.
- Messages models get cache breakpoints after the system prompt and after the last two tail blocks (with 1 h TTL when `cache_hour` is set in `/etc/max/agent.json`), plus a short one at the end of the request. Chat models with `cache_breakpoints` get one between each two adjacent user items. Responses models cache by prefix alone.

## Memory and History

- **Memory**: `/work/.max/memory.md` is a file Max edits with `shell`. Each turn shows up to its first 3000 tokens in the volatile block. Nothing else is remembered across turns.
- **History**: `maxx history [words…] [--who name] [--after id] [--before id] [--limit n]` searches the agent's copy of the events. With words, it takes up to 2000 of the newest events that contain any of them and ranks them by how many of the words they contain, then by how often the words occur (capped at five per word), newest first among equals, so synonyms can be searched together. Without words, it lists in order. `--id N` shows one event whole, and `--raw` adds its platform payload.

## Design Rationale

- **SQLite in the host process over a database service**: max is the ledger's only writer and runs as one process. A file leaves nothing to run, upgrade, or authenticate against. Backups are `VACUUM INTO` while max runs.
- **A single write connection**: ids are then assigned in commit order, which is what makes the event stream's cursor exact.
- **The agent keeps a copy instead of querying the host**: projection and history search then cost the host nothing, work while the host restarts, and belong to the agent, which can store them as it likes. The host's routes stay few and generic.
- **Roles on events instead of a member table**: a role is a fact about a moment. Keeping it on the event needs no sync job, and keeps what one sandbox learns about people out of every other.
- **Projection without summaries**: summaries lose detail unpredictably and break the cache on every rewrite. A turn-aligned, stride-cut tail plus `history` and a memory file Max writes himself keeps both the cache and the facts.
