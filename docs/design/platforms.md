# Platforms and Media

Max isolates chat-platform specifics behind the `max::adapter::Adapter` trait. Each platform lives in its own crate (`max-qq`, `max-discord`) that depends on `max`, `max-core`, `max-db`, and its protocol library; `max` itself depends on no platform crate. `max-cli` parses `[platforms.<name>]`, initializes each configured adapter, and hands them to the runtime.

## Adapter Contract

Every platform adapter is responsible for:

1. **Startup verification**: Validate credentials and fetch the bot's identity and display name before serving.
2. **Inbound intake**: Maintain the platform gateway connection, normalize events into `Inbound`, and send them to the conversation table. Permanent lockouts fail the listener and stop `max`.
3. **Outbound delivery**: Consume `Outgoing` rows per chat in ledger commit order and act as the sole writer of delivery receipts. The per-chat queues and the refused-or-unknown outcome are `max::adapter`'s, shared by every adapter; an adapter supplies how one row is sent and recorded. On startup, rows left without a response from a previous crash are marked `unknown` and never resent. On shutdown, queued rows drain within the 15s drain budget.
4. **Platform capabilities**: Typing indicators (where supported), one-time chat title lookup on actor start, the platform's limits (how long a message can be recalled for, how long a member is muted for at most), which the agent's prompt names in what it tells the model of the platform, and moderation/message-mutation rules (`recall_message`, `edit_message`, `mute_member`).

### Shared Moderation and Message Mutation Rules

Before invoking an adapter, the host enforces platform-independent checks:

- `recall_message({ id })`: Target must belong to this conversation and not already be recalled. Max's own messages can be recalled only after delivery; other members' messages can be recalled only in groups. Executed in ledger order via an unsend row.
- `edit_message({ id, text | components })`: Target must be Max's own delivered message in this conversation, not recalled, and not a question (`ask`). Checked by `Adapter::editable` and executed in ledger order via an edit row.
- `mute_member({ member, seconds })`: Group chats only; cannot mute Max; target must have spoken in the group (uses their most recent account). Refused if the conversation is stopped (`/stop`). Logged without creating a ledger row.

## Official QQ Bot (`max-qq`)

`max-qq` integrates with the official Tencent QQ Open Platform bot API via the in-house [`qqbot`](https://github.com/HCHogan/qqbot) crate.

### Connection and Sessions

- **Authentication**: Access tokens (`bots.qq.com/app/getAppAccessToken`, ~2h TTL) are refreshed 50s before expiry (new tokens can only be requested in the final 60s). REST calls go to `api.bot.qq.com`; because some failures return HTTP 200, error handling inspects `err_code` in the response body.
- **Gateway resume**: Uses an outbound WebSocket (no public webhook required; 1,500 new sessions/day limit). On shutdown, `max-qq` persists session ID and last sequence number to the database and resumes on startup, deduplicating replayed messages by platform message ID.

### Groups, DMs, and Identity

- **Required group settings**: A group must enable both "receive all group messages" (`GROUP_MESSAGE_CREATE`) and "proactive bot messaging" (off returns `40034105`).
- **DMs**: Restricted by Tencent's console trial-user allowlist.
- **Opaque per-chat openids**: QQ assigns separate `member_openid` values per group and a separate `user_openid` in DMs (`group:<group_openid>`, `c2c:<user_openid>`). There is no cross-group user identifier without a QQ Connect app, and DM users have no queryable display name.
- **Binding**: Unbound groups drop all messages except `@maxx /bind <code>`. Owners issue a 10-digit code (10-minute TTL, in-memory) via DM `/bind` and redeem it in the target group. Redeeming makes the group a new conversation and merges the owner's group account into their owner principal.

### Inbound and Outbound Specifics

- **Quote resolution**: QQ messages carry an `id` (for recall) and a 96-byte `msg_idx` / `ref_idx` (for quotes), whose first 16-byte block frequently mutates on media quotes. Resolution checks: (1) `messages.quote_id` / delivery `ref_idx`; (2) newest matching filename in the last 1,000 rows; (3) substring match on the first 16 normalized characters. Nested quote dumps are stripped down to the directly quoted message.
- **Always proactive outbound**: Passive replies expire after 5 minutes and are capped at 5 per trigger (`40034005` / `40034128`), so all outbound messages go out proactively under per-group queues that throttle to **60/min global** and **20/min (1,000/day) per group**.
- **Markdown**: Sent as `msg_type = 2`, falling back to plain text only where QQ's refusal may be of the Markdown: a client error that isn't about who asks (401, 403), how often (429) or a chat that turned proactive messages off. Any other failure is the row's outcome, with no second send taking a place in the rate's window. Uncertain outcomes (timeouts after send) are recorded as `unknown` and never resent. Supports standard Markdown and LaTeX (`\[...\]` is normalized to `$$...$$`). Because QQ swallows spaces immediately after bold text, `/status` puts a colon after bold keys (`**key**: value`).
- **Unsupported features**: Reactions fail; edits are rejected before committing a row; outgoing QQ faces render literally.
- **Media uploads (`msg_type = 7`)**: `file_info` is cached in memory by `(endpoint, sha256, filename)` until 1 hour before its 24h expiry. WebP images are transcoded to PNG. Payloads above **5 MiB** switch from direct base64 to multipart upload (`upload_prepare` with MD5, SHA-1, and `md5_10m` over the first 10,002,432 bytes, followed by 10 MiB file chunks or single-part image uploads).
- **Moderation limits**: Recall requires age ≤ 2 minutes (`40064004`) and admin privileges for non-owner/non-admin members' messages (`40062003`). Muting (`restrict_chat_setting`) is capped at **30 days** (`+08:00` RFC 3339 expiry) for ordinary members only. Member-listing endpoints are allowlist-only (`40012010`), so silent members cannot be enumerated.
- **Platform red lines**: The prompt's notes for QQ, which are the agent's as all of the prompt is (applied in both groups and DMs regardless of `/persona`) prohibit engagement on Chinese politics, GFW circumvention, pornography, gambling, drugs, and cults.

## Discord (`max-discord`)

`max-discord` builds on `twilight-gateway`, `twilight-http`, and `twilight-model` (reusing workspace `rustls` without `twilight-cache-inmemory`).

### Connection and Routing

- **Permissions and intents**: Requires Message Content Intent (missing returns close `4014`), plus View Channels, Send Messages, Read Message History, Attach Files, Embed Links, and optionally Manage Messages / Moderate Members.
- **Minimal guild cache**: At startup, `max-discord` fetches guild metadata (names, owners, roles, and non-thread channels) via REST and keeps it updated from gateway events.
- **Resume**: Gateway session ID, sequence number, and resume URL are persisted on shutdown and consumed once on startup (preventing duplicate replay of ID-less reactions after a crash). Resuming replays what was missed across an ordinary restart. A fresh session (after a crash or a stop longer than Discord keeps a session) does not read missed messages back over REST: that loss is rare, and it is accepted rather than kept up with recovery machinery.
- **Endpoints and identity**: Supports guild text/announcement/voice text channels (`channel:<guild_id>/<channel_id>`) and DMs (`dm:<channel_id>`). Threads and forum posts are ignored. Users have global `user_id`s; server owners map to `Owner`, members with `ADMINISTRATOR` to `Admin`, and others to `Member`.

### Inbound and Outbound Specifics

- **Inbound normalization**: Resolves user/role/channel mentions (respecting code spans and escapes), custom emojis, Discord `<t:...>` timestamps (formatted with `utc_offset`), rich embeds, polls, and forwards (mentions inside forwards stay plain text so forwards do not wake Max). Edits without `edited_timestamp` are ignored; synthetic IDs (`<msg_id>@<edit_time_us>`) deduplicate link-preview updates.
- **Message splitting and edits**: Outbound Markdown clamps headings to `###`, wraps tables in code blocks, and splits at **2,000 characters** on line boundaries while closing and reopening fenced code blocks. Multi-part message IDs are stored in `delivery_parts` so replies, reactions, edits, and deletions track all parts. Nonces (`<row_id>.<part>` with `enforce_nonce`) allow one safe retry when an HTTP response is lost. A 5xx answer is an outcome that isn't known, as a lost one is, since Discord may have taken the request before it failed. A row whose first part went and a later one was refused is recorded as sent with the parts that went, and logged: the row is in the chat.
- **Voice messages**: Ogg Opus attachments are sent with `IS_VOICE_MESSAGE` (`1 << 13`), extracting `duration_secs` and a 256-byte base64 `waveform` directly from Ogg pages without decoding.
- **Components V2 (`IS_COMPONENTS_V2`, `1 << 15`)**:
  - Structured notices (`level`/`title`) render as accent-colored `Container` cards (`info` `#3B82F6`, `ok` `#22C55E`, `warn` `#F59E0B`, `error` `#EF4444`), chunked at 3,600 characters.
  - `send_components` (Discord-only, outside turns) accepts raw V2 JSON arrays of up to 40 components, nested ones counted as Discord counts them, with up to 10 `/work` attachments (`attachment://`) and rejects `max:` custom IDs. When it (or `edit_message`) makes the row, max writes each known `[mention#id]` inside a `TextDisplay` as Discord shows it, `<@user>` for someone who has spoken in the channel and `@name` otherwise, so the stored components are what Discord gets; the sender lets their user mentions ping (`allowed_mentions.parse: ["users"]`) rather than walking the tree again for ids.
  - `ask` appends interactive controls (`≤ 4` options as buttons + `Other…`; `5–10` as a select menu + `Other…`). The first answer wins, posts an attribution line, and locks the controls with a checkmark.
- **Slash commands and interactions**: Global commands are synced at startup from `max_core::command::SPECS`. Interactions use a dedicated HTTP client without twilight's shared rate-limit bucket to stay inside Discord's 3-second deadline. Bare `/model`, `/effort`, `/proactive`, `/config`, and `/unlink` open interactive V2 cards; bare `/persona` opens a modal. The cards of what is the agent's or the classifier's (`/model`, `/effort`, `/proactive`, `/persona`) list the choices without the current one, which is kept in the conversation's VM and which the command's answer says; A click on a card uses it up, so the adapter first finds the clicker's rank as the command's reader will, by the bot's owners, the chat's kind and the member's role, and one who lacks it is told so while the card stays; `/clear` attaches an `Undo (/unclear)` button, which submits `/unclear` for the agent to answer, as typing it does. Non-`max:` component clicks from resident programs are immediately acknowledged (`DEFERRED_UPDATE_MESSAGE`) and logged as use rows for `maxx events`.
- **Moderation**: Recall deletes messages of any age (requires Manage Messages for others, `50013`). Muting uses Discord timeouts (`communication_disabled_until`), capped at **28 days**, refusing server owners and admins locally.

## Media Pipeline

Media flows through a content-addressed store under `<media.dir>/objects/<sha256[0..2]>/<sha256>` (read-only, atomic temp+rename, deduplicated, no GC). Inbound media nodes receive handles (`image#<msg_id>.<idx>`, `video#`, `audio#`, `file#`) linked via `message_media`.

### Downloads and SSRF Protection

- **Download worker (`media/download.rs`)**: 4 concurrent downloads, 10s connect / 60s total timeout, capped at **64 MiB** (`KEPT_FILE_BYTES`; larger files retain metadata only). Retries transient failures at **1s, 4s, 60s, and 300s**. Startup scan covers the last **1 hour**.
- **SSRF guard (`media/fetch.rs`)**: Enforces public IPs in the DNS resolver and on literal IPs across every redirect, blocking loopback, RFC 1918, `fc00::/7`, link-local, CGNAT (`100.64.0.0/10`), multicast, and IPv4-in-IPv6. Allows `198.18.0.0/15` for transparent proxy fake-IP DNS.
- **Model preparation (`media/prepare.rs`)**: At download time, images exceeding 1568px on the long edge or 1 MiB are resized to a 1568px JPEG; GIFs use the first frame. Corrupt or truncated images are excluded from model requests and captioning.

### Captioning and Model Input

- **Caption worker (`media/caption.rs`)**: Uses `[llm.caption]` (2 concurrent, 2 min timeout, 2 attempts max) to write a 1–2 sentence Chinese caption (≤ 300 chars) once per SHA-256 in `media_captions`. Startup scan covers the last **14 days**. Non-sticker images evaluated under the sticker prompt are marked `SKIP` so they stay out of `find_stickers`.
- **In context**: Historical messages show captions (`[image#123.0: ...]`). Trigger, quoted, and follow-up images are attached as base64 vision inputs (~1,200 estimated tokens each), waiting up to **10s** for images less than 10s old to finish downloading.

### Outbound Media and `/media`

| Operation | Limits & Delivery Behavior |
| --- | --- |
| Inline `[sticker#id.idx]` / `[image#id.idx]` | Split by segmenter into its own message; permits current chat's images/stickers and any chat's stickers. |
| `send_image` | PNG/JPEG/GIF/WebP from `/work`, ≤ **10 MiB** (`PICTURE_BYTES`), caption ≤ 4,000 chars; optional `reply_to` and `quiet`; waits for delivery. |
| `send_file` | Non-empty file from `/work`, ≤ **200 MiB** (`SENT_FILE_BYTES`); optional `reply_to` and `quiet`; queued asynchronously (`queued`). |
| `send_voice` | Non-empty audio from `/work`, ≤ **16 MiB** (`SENT_VOICE_BYTES`); optional `reply_to` and `quiet`; queued asynchronously (`queued`). |
| `file` | Brings a downloaded attachment (≤ 64 MiB) of this chat to `/work/chat/`. |
| `find_stickers` | Substring search over sticker captions (1–10 results, default 5; up to 8 keywords; excludes `SKIP`). |

The host does not open `/work` for these tools: a file's bytes cross between guest and host over HTTP (`service/media.rs`), and the tool itself, in the guest's `maxx`, does the crossing: it uploads a file before the call of the bus that sends it, and downloads one the records hold.

- **`POST /media`**: The client streams the file a `send_*` call names, after checking that it exists, is a regular file, is not empty and is within the tool's limit. The host streams the body into the content store (≤ 200 MiB), hashes it as it comes, and answers `{sha256, mime, size}`. A picture of at most 10 MiB is decoded there and gets its copy for the model, so `send_image` finds it ready. The client adds the hash to the call's arguments as `uploaded` (a list, in the order of `files`, for `send_components`), a field the tool's declared schema leaves out. A call without it is refused (`not_uploaded`), and so is one that names a hash its conversation neither uploaded nor has in a row of its own: the host records who uploaded what.
- **`GET /media/{handle}`**: Streams a stored file of the caller's own conversation by its handle (`file#123.0`). The `file` tool answers where the file goes in `/work/chat/` with its name and size, and the client downloads it there, replacing what was there.
- **`GET /media/{handle}?variant=model`**: Answers with the copy of a picture of the caller's own conversation that a model is sent, for the agent in the VM. A picture whose download is still on its way is waited for, 10s past its row's receipt; one that has no copy by then is `not_found`, and the model call goes without it.
- **`POST /media/shown?kind=image|video`**: Takes what a tool call left for the model, from the agent in the VM, and checks and stores it. A picture (≤ 10 MiB) is decoded, and the answer is its copy for the model with the copy's hash in `X-Max-Sha256`: that hash is the name the tool's output gives it. A video (≤ 32 MiB) has its length read from the MP4 header, and the answer is `{sha256, seconds}`; the per-call budgets (pictures, seconds of video) are the agent's to keep.

The host opens no file of a guest's `/work`. What it still reads there is names and sizes: whether `/work/.max/systemd/` holds unit files, and the disk usage `/status` shows, neither of which follows a symlink.

## Design Rationale

- **Files cross by upload, not by the host reading `/work`**: A host that opens files in a directory the guest controls needs symlink-proof traversal for every read and write, and can only serve a guest whose disk it can mount. With the bytes sent over the same socket as the call, the guest's programs read and write their own files, a tool's limits are checked on both sides, and the host's part is the same wherever the caller runs. The cost is one more request per file and a store entry for an upload whose call is then refused.
- **Separate adapter crates (`max-qq`, `max-discord`)**: Prevents platform types and quirks from leaking into `max`, while keeping `qqbot` reusable and Max-agnostic. Putting adapters inside `max` would lose compiler enforcement.
- **Official QQ Bot API over OneBot/NapCat**: Avoids personal account bans, QR maintenance, and reverse-engineered protocols at the cost of missing reactions, edits, and cross-group user IDs.
- **Discord via `twilight` without in-memory cache**: Avoids maintaining Discord's fast-changing API and per-route rate limits by hand while skipping `serenity`'s framework overhead and `twilight-cache-inmemory`'s extra dependencies.
- **Deferred / inactive platforms**: Matrix (with multi-endpoint mirroring) is deferred pending `matrix-sdk` / `sqlx` SQLite version alignment. A desktop-client WeChat prototype is archived (`8b33f38d`) because desktop automation lacks stable user IDs and scales poorly.
