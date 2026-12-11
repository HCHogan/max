# Storage, Context Projection, and Identity

This document covers Max's SQLite schema and append-only ledger, reply parsing and delivery tracking, identity and permissions, cache-friendly context projection, memory, and `history` recall.

## Database and Schema (`max-db`)

Max keeps everything in one SQLite file, built into the binary (`/var/lib/<name>/max.db` in production, `.devenv/state/max.db` in the dev shell), in WAL mode with `synchronous = NORMAL`, foreign keys on, and a 5 s busy timeout. Nothing else runs beside max: no database server, socket or role. `<name>-sqlite` opens the file read-only as max's user.

### Core Tables

| Group | Tables | Notes |
| --- | --- | --- |
| Platform & Identity | `conversations`, `endpoints`, `principals`, `identities`, `conversation_settings`, `links` | `conversations` holds `kind` and `title`; `conversation_settings` holds what the host keeps of a chat (`stopped`, `overrides`), while the agent's and the classifier's settings are files of the conversation's directory; `links` stores directional VM access edges. |
| Ledger | `messages`, `deliveries`, `delivery_parts` | Append-only message timeline. `deliveries` tracks outbound status (`sent`, `failed`, `unknown`); `delivery_parts` stores secondary platform IDs for split messages. |
| Media | `media`, `message_media`, `media_captions` | Content-addressed by SHA-256. |
| Turns & Usage | `turns`, `turn_outcomes`, `tool_calls`, `llm_usage` | `turns` records start marker (`ordinal` `t#N`, trigger, `from`); `turn_outcomes` stores final snapshot (`RunRecord`) and outcome; `tool_calls` (`t#N.n`) is written from the run in the outcome's transaction; `llm_usage` logs `turn`/`intent`/`caption` calls with `first_ms`, `took_ms`, `quiet_ms`, and `job` calls, which are a VM's own through `/llm`, read from the answer as it passes. |

Connections (`max_db::Db`): reads take a connection from a pool of read-only connections; every write goes through a single write connection, so writers queue in the process instead of contending for SQLite's lock. A transaction takes the write lock at its start (`BEGIN IMMEDIATE`), so it never fails halfway when another process (`max vm-check`) has written the file meanwhile. Opening the database locks its directory while the migrations are applied, so two processes that start on a database not yet migrated apply them one after the other. Two rules follow from the single writer:
- A function called inside a write transaction takes the transaction's `&mut Conn` and never asks `Db` for another write connection, which would wait for the one its caller holds.
- A write transaction does database work only: no file or network I/O and no waiting on other tasks while it is open, since every other writer waits behind it.

Schema conventions:
- Queries are compile-time checked with `sqlx` (offline metadata committed in `crates/max-db/.sqlx`). SQLite reports less than a server would: a column read through an expression, a join or a `RETURNING` clause states its type and nullability in the query (`as "x!: i64"`). Applied migrations are immutable.
- Ids are `INTEGER PRIMARY KEY AUTOINCREMENT`: they only grow and are never reused. A primary key of another type is declared `NOT NULL`, which SQLite doesn't imply.
- Times are `INTEGER` microseconds since the Unix epoch, UTC, so they sort and compare as numbers. JSON is `TEXT`, read with SQLite's JSON functions. A `BOOLEAN` column holds 0 or 1, checked.
- NUL characters (`U+0000`) are replaced with `U+FFFD` before writing text or JSON: SQLite's `LIKE`, `instr` and much of its C API stop at a NUL.

## Append-Only Timeline and Message Format

The conversation actor is the sole writer for its conversation's timeline, committing one row per transaction before handling the next event so `id` order equals commit and processing order. The actor tracks three positions:

- `head`: Latest committed row ID.
- `from`: Snapshot position where the active turn's base context ended (`..=from` in base; `> from` fed as follow-up).
- `seen`: Latest row ID included in a model request (updated at `CallModel`, `/kill`, and startup); voids any `Wake` whose IDs are all `<= seen`.

### Message Nodes and Special Rows

Inbound messages normalize into `Message { nodes: Vec<Node>, raw: Value }` where `Node` covers `Text`, `Mention`, `Emote`, `Media`, `Card`, `Forward`, and `Unsupported` (each non-text node persists a text fallback at write time). `raw.said_by` distinguishes provenance (`program`, `host`, `wake`, `vm`, `failed`). Two columns say what a row does rather than who wrote it: `wake` names what the row wakes Max as, and `internal` marks a row that is kept for turns to read and never sent to the chat. A row's `raw` reads back whole for rows of Max's account (written by a turn, or carrying `said_by`); other rows' platform payloads stay in the ledger and read back as `null`.

- **Reactions, edits, deletions, and component uses**: Stored as append-only event rows (`react`/`unreact`, `edit`, `unsend`, `use`) referencing `target_id`. They never mutate earlier rows and never wake Max.
- **What a command orders**: `/kill`, and a `/stop` or `/start` that changes something, commit an event row after the command's own (`kill`, `stop`, `start`, with `target_id` the command's row and the command's sender). The row is for those who follow the ledger, which learn from it at once to end a turn or to start none; it repeats its command, so the tail, `history`, `rows` and `maxx events` leave it out. Which events exist is checked where a row is read, not by the table.
- **A wake is a property of a message**: A chat row with `wake` set wakes Max, and every other row is context. The value is the wake's source. The host writes two, which a program can't use: `direct` on a message that addresses Max (sent in a direct chat, mentioning Max, or replying to a message of Max's; a command is never one), decided in the transaction that commits the row, and `vm` on a notice from the VM service. A program names its own: `maxx wake --source`, or else the name of the unit that called, or `program` from a turn's own call. Stored on the row, the reason reads the same to a subscriber that replays the ledger as to one that follows it.
- **External wakes and VM notices**: `maxx wake`, the classifier's verdicts and host VM failure notices commit as internal ledger rows (`said_by: "wake"` / `"vm"`), rendered as `[12:00 max-wake #45]: ...` and `[12:00 VM #46]: ...`. A wake with a source of its own shows it after the id, `[12:00 max-wake #45 (intent)]: [判定：...]` for the classifier, and `raw.for` lists the rows a wake says it is for. They wake Max and remain visible in future tails and `history` so subsequent turns know why Max spoke, while being excluded from outbound delivery, classifier context, and `maxx events`.
- **Silent turn failures**: A failed classifier/program wake writes an internal `said_by: "failed"` row so later turns know which wakes went unhandled.
- **Outbound delivery**: Every spoken segment or tool post commits to `messages` *before* queuing to the platform sender. Unconfirmed deliveries after a crash are marked `unknown` (`（可能没发出去）`) on startup and never resent; explicit send failures render as `（没发出去）` on the next turn.

### Reply Segmenter and Markup (`crates/max-core/src/segment/`)

All model text passes through `Segmenter` (whose chunker `chunk.rs` is formally verified in Lean 4 for stream equivalence, balanced fences, UTF-8 validity, content preservation, and termination):

- **Splitting**: Blank lines split messages (never inside code fences); `[split]` forces a cut; thematic breaks (`---`, `***`, `___`) cut and are dropped. The first Markdown heading (`#`–`###### `) enters section mode (headings start new messages; blank lines stay together) until a line-start `[reply#id]` returns to blank-line mode. `<think>...</think>` outside code is stripped as reasoning.
- **Inline tags**:
  - `[reply#id]`: Sets `reply_to` (validated against non-event rows in this conversation).
  - `[mention#N]`: Validated against the turn's roster; unknown IDs degrade to `@name` or are stripped.
  - `[sticker#id.idx]` / `[image#id.idx]`: Emitted as standalone media messages.
  - `[react#id: emoji]`: Committed and sent as a reaction row ahead of accompanying text.
  - `[ask: A | B | ...]`: 2–10 single-line options (≤ 80 chars each), stored in `raw.ask` and rendered as Discord buttons/menus or numbered lines on QQ.
  - `[silence]`: Suppresses output when standalone; stripped if mixed with text.
  - `[face#id]` / `[face: name]` and leaked tool-call syntax are stripped outside code.

### Turn Reasoning Passthrough

- OpenAI Responses sends `store: false` and `include: ["reasoning.encrypted_content"]` (never `previous_response_id`).
- Chat Completions passes `reasoning_content` within the current turn's tool loop and stores Gemini thought signatures in `ToolCall.opaque`.
- Leading aloud-thinking leaks (`Thinking Process:`, `**Thought Process**`, `思考过程：`) fail with retryable `Error::Aloud` before emitting any segment. Reasoning never crosses turn boundaries.

## Identity and Permissions

- **Principals vs. Identities**: The ledger records platform accounts (`identities`, unique per `(platform, native_user_id)`), while the model sees people (`principals`, `[mention#N]`). Principals resolve dynamically via `coalesce(merged_into, id)` so account merges are reversible and never rewrite historical rows.
- **Concurrency**: `principals` and `identities` are the only multi-writer tables. An account not found without the lock is looked for again and created in one transaction that holds the write lock from its start, so no account is created twice.
- **Merging**: Only `/bind` automatically merges the bot owner's QQ group account into their DM principal. Other merges are manual DB updates; avatars are never used to match accounts.
- **Roster**: Projected once per turn via a single query for participants in the tail and wake trigger; newcomers arriving mid-turn include roster lines in `[新消息]`. Outbound `[mention#N]` resolves to the principal's most recently active identity on that endpoint.
- **Permission boundary**: **The conversation is the finest grain of permission.** Tools and turns do not enforce per-user authorization (every group shares one root VM, one memory file, and one context). Only actor-level slash commands enforce role ranks (`Anyone` < `Admin` < `GroupOwner` < `ChatOwner` < `Owner`).

## Context Projection and Prompt Cache Stability

The agent, in the conversation's VM, projects each turn's immutable base context when the turn is opened. `max` gives the data over the bus and renders nothing of it: the ledger's rows (`Ledger.Before`, `Picked`), whose the identities in them are and what the chat calls those people (`Chat.Principals`, `Roster`), where earlier turns' bases ended (`Turn.Ends`), and the chat's clock, Max's own account and the VM links (`Chat.About`). The layout, the line format and the budgets are `max-core`'s (`project`, `render`), which the host uses too for what `history` gives a program, so a row reads the same wherever it is shown. A row that comes while a turn runs is rendered by the agent the same way, with a roster line for whoever the turn hasn't met. The context is ordered from least-changing to most-changing:

1. **System**: Persona, chat rules, generated TypeScript tool declarations, platform notes, and host-keyed API summaries.
2. **Tools**: Fixed two-tool schema (`run_code`, `shell`).
3. **Raw tail**: Rows after `max(tail_after, cleared_upto)` up to `from` (excluding wake triggers and what commands ordered), formatted as `[HH:MM name #id]: text` with date headers and silence-gap markers, split into separate user messages at prior turn boundaries.
4. **Volatile block**: Current time (`utc_offset`), participant roster, `[记忆]` memory file, quoted/forwarded messages, wake triggers, and attached images.

Where the tail begins is the conversation's own state, the file `/work/.max/context.json`: `tail_after`, the last row a tail over its budget was cut at, and `cleared_upto`, the row of the `/clear` in force. Like the agent's other settings it is a file anything in the VM can write, which is the conversation's own business. The agent reads a base's rows back from `from`, a page at a time, until it reaches that row or the tail is over its high watermark, where the tail is cut and the cut kept: a conversation whose file is new, gone or far behind costs its first base the tail's budget in rows, never the whole ledger.

### Token Budgets (`max_core::project::Budgets`)

| Budget | Formula / Value |
| --- | --- |
| Tail high watermark | `min(C / 8, 64,000)` tokens |
| Tail low watermark | `high / 2` (32,000 tokens on ≥ 512k windows) |
| Single item cap (`Budgets::single`) | `min(C * 15%, 25,000)` tokens, floor `2,000` (over-cap truncates to ~2,000 chars + `全文见 #id`) |
| Tool output cap (`SHOWN_BYTES`) | `16 KiB` (first 8 KiB + last 8 KiB; full output in `/work/.max/out/<unit>.txt`) |
| Memory file cap | `MEMORY_TOKENS = 3,000` (warned at 80%; unread if file > `256 KiB`) |

### Prefix Cache Stability Rules

- **Turn-aligned tail splits**: Every turn after `tail_after` cuts the tail at its `turns.from_id` (and before its waking row), rendering each slice as its own user message. This keeps prior messages byte-identical across turns so Gemini's message-boundary implicit cache (~90% hit rate) and OpenAI's token-prefix cache stay warm.
- **Chunked truncation**: When the tail exceeds the high watermark, `tail_after` advances in discrete `(high - low)` chunks rather than sliding one message at a time.
- **Anthropic cache breakpoints**: Places up to 4 markers — end of system prompt, end of second-to-last tail slice, end of last tail slice (guarding the 20-block lookback), and end of request. The first three use the provider's `cache_ttl` (`5m` or `1h`); the fourth uses `5m`.
- **Session affinity**: Turn requests include `X-Session-Id: max-<conversation_id>` (and `prompt_cache_key` on Responses) so gateways route consecutive turns to the same cache.

## Memory and `history` Recall

### Agent-Maintained Memory (`/work/.max/memory.md`)

Long-term notes live in `/work/.max/memory.md` inside each conversation's VM. At turn start, the agent reads it and puts it into the volatile block under `[记忆]`. Keeping memory in the volatile block avoids busting the system prefix cache and keeps user-influenced notes out of the system prompt. Max updates and tidies the file itself via `shell` (moving lengthy details to `/work/.max/memory/`).

### Unified `history` Tool

A single conversation-scoped `history` tool handles both search (`query` present) and browsing (`query` absent), ignoring `/clear`:

- **Parameters**: `query`, `who` (substring match on `messages.sender_name`), `from`/`to` (`YYYY-MM-DD`, `YYYY-MM-DD HH:MM`, or `#id`), `around`/`before`/`after` (default 10, max 50; `0`/`0` fetches a full truncated row), `limit`, `page`, `tools: bool`, and `call: "t#N.n"`.
- **Chat search**: Searches `chat` rows (`messages.text` and `media_captions.text`) with up to 8 lowercased terms (`≤ 50` chars) narrowed in SQL by `text like '%term%'` within the conversation and range, then each candidate's contained terms are counted in Rust with Unicode case folding (SQLite's `LIKE` folds ASCII only, so the SQL is the coarser filter). `who` matches without regard to ASCII case. Ranked by matched-term share then recency, deduplicated by body (default 10, max 30; snippets ≤ 160 chars). Globally capped at 4 concurrent searches across all chats.
- **Chat read**: Returns all row kinds in tail format (default 50, max 100), paginated within `Budgets::single`, along with `people` roster lines and a `next` cursor.
- **Tool-call recall (`tools: true`)**: Searches or reads `tool_calls` (arguments + 16 KiB-truncated results; excludes reasoning and background agents). `call: "t#N.n"` reads a specific call in pages.

## Design Rationale

- **No rolling summaries or historian worker**: Multi-level summarization previously consumed more output tokens per day than all chat turns combined, introduced factual drift, and invalidated prompt caches. A 64k turn-aligned tail plus `memory.md` and `history` is simpler and more accurate.
- **Embedded SQLite over a PostgreSQL server**: One process writes and reads a few hundred MB; a server added a cluster to run, back up and upgrade, a socket and roles, and a running database before rust-analyzer or the tests could check a query. The file is copied with `VACUUM INTO` and checked with `integrity_check`.
- **Substring scans over an index (`pg_trgm`, FTS5)**: Search is narrowed to one conversation and scanned. On production data (191 real `history` queries) the scan's p50/p90 were 111/205 ms for messages and 102/396 ms for tool calls, against PostgreSQL's trigram indexes at 112/232 and 738/1146, with identical results in identical order. FTS5 was faster only when every term had three characters or more (half the queries; Chinese terms are often one or two), at 3.2 times the file's size, three sets of triggers and two query paths.
- **Keyword search over vector embeddings (`pgvector` + `bge-m3`)**: A 4-week production study (880 searches) showed keyword hits accounted for 68% of results with 11.5% model adoption vs. 1.5% for semantic-only hits (only 3/880 searches benefited from vectors). Dropping embeddings removed 1.35 GB of indexes, a superuser extension, and up to 5s of search latency.
- **Memory as a plain file over DB extraction tables**: Automated extraction models misclassified facts and accumulated stale commitments, while scheduled host tidying barely changed files. Letting Max edit `memory.md` directly works better with zero host machinery.
- **Wakes as unsent ledger rows**: Storing `maxx wake` and VM notices as ledger rows (rather than ephemeral turn inputs) ensures future turns see why Max spoke proactively, without inventing a second timeline table.
- **No avatar-based identity matching**: Public avatars are trivially spoofed (demonstrated in production within a day of enabling self-linking), so cross-chat merging stays explicit and manual.
- **Conversation-level permission granularity**: Per-user tool ACLs are unenforceable when a group shares one root VM, one browser profile, and one memory file. Private workflows belong in DMs.
