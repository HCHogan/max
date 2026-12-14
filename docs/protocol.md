# The Guest–Host Protocol

Everything a VM asks of the host is plain HTTP/1.1 at `http://127.0.0.1:7777` inside the guest. The guest's `max-host.socket` forwards each connection over vsock to the host's `max.sock` (see [vm-and-jobs.md](design/vm-and-jobs.md#direct-guest-to-host-http-socket-maxsock)). This document is the contract: the routes, their JSON, the errors, and the conventions a guest relies on. The JSON types are in `crates/max-wire`, which both ends build from.

## Callers and Sandboxes

There are no tokens. The host tells which sandbox a connection belongs to from the process at the other end of the socket: its PID (`SO_PEERCRED`) → the host systemd unit that holds it → `maxx-vm@<id>.service` → sandbox `<id>`. Every program in a VM is the same caller, the sandbox, and sees exactly what the sandbox may see:

- Events of the sandbox's sources only. Event ids are global, so one sandbox sees gaps.
- Its own files only (`/media`), the ones uploaded by it or attached to its events.
- `/connect` only along a link from it.

Every route below needs a VM caller, except `/llm`, which still records usage against the caller's sandbox when there is one. A call from outside any VM gets `400 bad_request` ("the call comes from no VM"). Each VM may hold 256 connections at once, and callers outside any VM 16 in all. Connections past the cap are closed without an answer.

## Errors

Every route except `/llm` and `/api` answers an error as:

```json
{"error": {"code": "rate_limited", "message": "…", "retry_after_secs": 12}}
```

`retry_after_secs` appears only where waiting helps, and a `Retry-After` header carries the same value.

| `code` | Status | Meaning |
| --- | --- | --- |
| `bad_request` | 400 | Malformed query or body, or an argument that can't apply (a reply to another source's message). |
| `forbidden` | 403 | Not allowed: editing someone else's message, a native path outside the chat, a `/connect` without a link. |
| `not_found` | 404 | No such source, message, or file in this sandbox. |
| `too_big` | 413 | A file over 64 MiB. |
| `unsupported` | 422 | The platform can't do it (an edit on QQ), or its adapter isn't running. |
| `rate_limited` | 429 | The platform's or the host's rate limit; see `retry_after_secs`. |
| `internal` | 500 | The ledger or the file store failed. |
| `upstream_failed` | 502 | The platform or upstream refused or failed. |
| `unavailable` | 503 | Not configured here, or the target VM isn't running. |
| `delivery_unknown` | 504 | The platform may or may not have delivered; resending risks a duplicate. |

`/llm` and `/api` pass upstream answers through unchanged, and give their own errors in the shape OpenAI clients read, `{"error": {"message": "…"}}`, with no code.

## Reading

### `GET /info`

What the sandbox is. Read it at start and after reconnecting.

| Field | Meaning |
| --- | --- |
| `sandbox` | The sandbox id. |
| `offset_secs` | The chats' UTC offset, for rendering times. |
| `resumed_after` | The newest event when the sandbox was last started with `/host start`, `0` if it never was. An agent treats events up to it as backlog: it reads them, and they wake nothing. |
| `head` | The newest event id in the ledger now. |
| `sources[]` | `id`, `platform` (`qq` or `discord`), `direct`, `title?`, `me` (the bot's `principal` and `name` there), and `limits`: `recall_minutes?`, `edit`, `reactions`, `silent`, `typing`. Sources whose platform adapter isn't running are left out. |
| `links` | `enterable[]` (sandboxes this one can `ssh` into) and `enterers[]` (sandboxes that can enter this one), each `{sandbox, title?}`. |
| `models[]` | Every configured model: `model` (`provider/model`), `protocol` (`chat`, `responses` or `messages`), `window`, `max_output?`, `video`, `retries`, `idle_window_secs`, `stream_idle_timeout_secs`, `temperature?`, `top_p?`, `cache_breakpoints`, `cache_hour`. |
| `apis[]` | The keyed APIs under `/api`: `name` and `about`. |
| `media_bytes` | The largest file `/media` takes. |

### `GET /events?after=N`

An NDJSON stream (`application/x-ndjson`) of the sandbox's events with id greater than `N` (default `0`), oldest first: first everything already in the ledger, then each event as it is recorded. The stream never ends by itself while max runs. It ends when max stops or the ledger can't be read, and the client follows again with `after` set to the last id it received. Because ids are assigned in commit order by a single writer, following from a cursor never skips or repeats an event.

Each line is an `Event`:

| Field | Meaning |
| --- | --- |
| `id`, `source`, `at` | Ledger id, source id, RFC 3339 time. |
| `kind` | `message`, `edit`, `delete`, `react`, `unreact`, or `event` (anything else, such as a Discord component click). |
| `sender` | `{principal, name, role?, is_owner}`. `role` is the chat's (`owner`, `admin`, `member`). `is_owner` marks the bot's owners. |
| `addressed` | The platform says it addresses the bot (a mention, a reply to the bot, a DM, a click). |
| `target?` | The event id an edit, delete, reaction, or reply points at. |
| `text` | The text. Mentions are written `<@principal>` and `<@all>`. For a reaction it is the emoji, and for an `event` the control's id. |
| `mentions` | `{principal: name}` for the mentions in `text`. Omitted when empty. |
| `attachments[]` | `{sha256, kind, name?, mime?, size?, error?}`. `kind` is `image`, `sticker`, `video`, `audio` or `file`. A file that couldn't be fetched has `sha256: null` and `error` (`too_big`, `timeout`, `download_failed`). Omitted when empty. |
| `native_id?` | The platform's id. |
| `raw` | The platform's payload as it came, for whatever the normalised fields leave out. |

### `GET /messages?after=&before=&source=&limit=`

A page of the sandbox's events in the open interval (`after`, `before`): the `limit` newest of them (default 100, 1–500), oldest first, optionally from one `source`. The answer is `{events: [Event], head}`. To read backwards, ask again with `before` set to the first id received.

### `GET /members?principals=3,12`

`[{principal, name, role?, is_owner}]`: each person's latest name and role as this sandbox's events show them, for the principals listed, or everyone who appears in the sandbox when the list is empty. Only people seen in this sandbox are known.

## Acting in a Chat

The `{s}` in a path is a source id from `/info`. A source of another sandbox is `404`. Every act is done on the platform first, then recorded as an event. The answer carries the event's id, and the same event comes through `/events`. An act's record is deduplicated against the gateway's echo of it by the platform id.

### `POST /sources/{s}/messages`

```json
{"text": "看 <@12>", "reply_to": 4031, "attachments": [{"sha256": "9f2c…", "kind": "image", "name": "a.png", "spoiler": false}], "silent": false}
```

- `text` may be empty when there are files. A message with neither is `400`.
- `<@principal>` becomes that person's native mention on the platform. A person with no account there becomes `@name`, and an unknown principal stays as written. `<@all>` mentions everyone where the platform can.
- `reply_to` must be a message of the same source.
- `attachments` name files of the sandbox by sha256, or by a unique prefix of at least 12 hex digits. `kind` is `image`, `file` or `voice`.
- `silent` sends without a notification where `limits.silent` is true.

The answer is `{id, native_id}`. A send that may or may not have arrived is `504 delivery_unknown`.

### `PATCH /sources/{s}/messages/{id}`, `DELETE …`, `POST …/reactions`

- `PATCH` with `{text}` edits one of the bot's own messages (`403` otherwise). This is `422` where `limits.edit` is false.
- `DELETE` recalls a message, within `limits.recall_minutes` where there is one.
- `POST …/reactions` with `{emoji}` reacts (`422` where `limits.reactions` is false).

Each answers `{id}`, the id of the event that records the act.

### `POST /sources/{s}/typing`

Shows the bot typing where `limits.typing` is true. It is best effort, at most once every 3 s per source, and answers `204` either way.

### `ANY /sources/{s}/native/{path}`

Calls the platform's own HTTP API as the bot: the method, the path with its query, and the body go to the platform with the bot's token added. Only paths inside the source's own chat are allowed (`403` otherwise; see [platforms.md](design/platforms.md)). The answer is the platform's status, `Content-Type`, and body as they came. When the call sent something the ledger records (a message, an edit, a recall), the answer has an `X-Max-Event-Id` header with the event's id.

## Files

### `POST /media`

The body is a file, up to 64 MiB (`413` beyond); an empty body is `400`. The host stores it by SHA-256 and grants it to the sandbox. `Content-Type` is kept as its MIME type unless it is `application/octet-stream`. The answer is `{sha256, size, mime?}`.

### `GET /media/{hash}`

A file of the sandbox, by full sha256 or a unique prefix of at least 12 hex digits. The answer sends `Content-Type` (default `application/octet-stream`), `Content-Length`, and `ETag: "<sha256>"`. A file the sandbox wasn't granted is `404`, the same as one that doesn't exist.

## Models: `/llm`

The host holds the model keys. A guest calls models through the host, which streams the answer back unchanged and meters it.

- `GET /llm` describes the background-agent model (`[llm.job]`) for tools that take one OpenAI-style endpoint: `{api, model, window, max_output, effort, models: [{api, model, window, max_output}]}`. `api` is `openai-chat-completions` or `openai-responses`, and `models` lists every model that isn't on the Messages protocol. It answers `{}` when there is no `[llm.job]`.
- `POST /llm/chat/completions`, `/llm/responses`, `/llm/messages` take the provider's own request body, which must be a JSON object with `"stream": true` (`400` otherwise; usage can only be metered from a stream).
  - `model` names a configured `provider/model`. A name the host doesn't have goes to the `[llm.job]` model, or is `404` when there is none.
  - The path must be the model's protocol (`404` otherwise).
  - The host rewrites `model` to the provider's id and adds the credentials (`Authorization: Bearer` for Chat and Responses; `x-api-key` and `anthropic-version` for Messages) and the provider's configured headers. No request headers from the guest are forwarded.
  - Every call from a sandbox also gets `x-session-id: max-<sandbox>` upstream, for gateways that route or cache by session (OpenCode Go refuses a call without one).
  - The host waits up to the provider's `stream_idle_timeout_secs` (default 120) for the response headers (`504` after that) and for each chunk after them; a stall ends the stream. A connection failure is `502`.
- Metering: the host keeps a successful answer's bytes as they pass (up to 32 MiB), notes when each chunk came, reads the usage and when the first output came from them after the stream ends however it ended, and records them in `llm_usage` against the caller's sandbox with the effort the request asked for. The guest never reports usage.

## Keyed APIs: `/api/{name}/{path}`

Calls a configured third-party API with the host's key (see [tools.md](design/tools.md#host-keyed-api-proxy-apinamepath)). The path is resolved under the API's base URL and can't leave it. `allow` rules and an hourly cap may limit which calls pass. An API may have several keys: a key the upstream answers with 401, 402 or 429 rests, and the call is made again with the next. The answer is the upstream's status, headers, and body, minus any header that contains a key; it is the host's `429` with a `Retry-After` when every key is resting.

## Links: `GET /connect/{to}`

Needs `Connection: upgrade` and `Upgrade: ssh`. When there is a link from the caller's sandbox to `to` and `to`'s VM is running, the host answers `101` and the connection becomes a byte stream to `to`'s sshd. Without a link the answer is `403`, and with no running VM it is `503`. The guest's `ssh c9.max` does this through `maxx connect` as its `ProxyCommand`.

## Guest Conventions

These are the image's, not the host's: the host knows nothing of them.

- **The agent**: `max-agent.service` runs `/work/.max/agent` when that file is executable, and otherwise the image's `max-agent`. Any program that speaks this protocol can be the sandbox's agent. The unit restarts on exit, 3 times within 120 s at most, and then hands the sandbox to `max-agent-fallback.service` (`max-agent --fallback`), which posts the failed agent's last log lines to the first source. Starting `max-agent.service` again stops the fallback. `/host fallback` does the same handover on demand.
- **Defaults**: `/etc/max/agent.json` holds the image's choices for the default agent: `model` and `effort` (`max.agent` in `nix/agent.nix`, set by the host module's `vm.agent`).
- **Paths**: `/work` is the sandbox's persistent directory and `HOME`. `/work/.max/` holds the default agent's database (`agent.db`), its memory (`memory.md`), job output (`out/`), and resident units (`systemd/`).
- **The agent's socket**: `/run/max/agent.sock`. `maxx wake` writes a wake into the agent's database and connects here to tell the agent to read it. A replacement agent is free to ignore both.
- **Web search**: `maxx web-search` asks Exa's keyless MCP endpoint from the VM, and when that refuses or fails, Exa's search API through the host's API named `exa`.
- **Environment**: `MAX_URL` (default `http://127.0.0.1:7777`) is where the default agent and `maxx` reach the host.
