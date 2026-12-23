# Platforms and Files

A platform adapter turns its gateway into `Inbound` messages for ingest and carries out the host's acts on its REST API. Adapters know nothing about sandboxes, turns or VMs. The host fetches the files an inbound message lists, and serves stored files to sandboxes.

## Adapter Contract (`crates/max/src/source.rs`)

An `Adapter` gives:

- `platform()` and `me()`: the bot's account.
- `limits(direct)`: what the platform allows in a group or a DM, as `/info` shows it.
- `listen(inbox, stop)`: run the gateway until stopped, resuming from the inbox's saved session.
- `send`, `edit`, `recall`, `react`, `typing`: the acts.
- `native(source, call)`: a raw API call confined to the source's chat, forwarded as pure passthrough.

Each `Inbound` holds:

- the chat: native id, `direct`, a `scope` JSON for addressing it later, and a title;
- the time, the kind, and the sender (native id, name, chat role);
- `addressed`: whether the platform says the message is for the bot;
- the target, for edits, deletes, reactions and quotes;
- for a quote, what the platform shows of the quoted message (its text and its files' names);
- the text as pieces (text, mentions of an account, mention of all);
- the files to fetch;
- the platform's id and quote id;
- the raw payload.

The host gives each chat a source id from the platform and native id (`qq-g-<openid>`, `qq-d-<openid>`, `dc-c-<channel>`, `dc-d-<channel>`) and each account a principal.

Errors are the protocol's codes ([protocol.md](../protocol.md#errors)): `unsupported` for what the platform can't do, `rate_limited` with seconds to wait, `delivery_unknown` when the message may have arrived, `forbidden` for a refusal of permission, and `upstream_failed` for the rest.

### Quotes

A quote's target is the event the platform's id names. Where the ledger has no such id, the host looks through the source's latest 1000 messages for what the platform shows of the quoted one, the newest first: by a file's name, then by the text, compared without mentions, faces, Markdown and whitespace. A message that quotes one of the bot's is `addressed`, with or without a mention. When nothing is found, the message's text starts with `[引用：…]`, what the quote shows, so an agent still sees what it is about; a command is left as it is.

QQ needs this. It names about a third of quoted messages by another `msg_idx` than the one it delivered them with, and one that itself quotes or holds a forward by a `TMP_` id. The part of the id that tells messages apart is encrypted, no route gives a message by its id, and the quoted author isn't told, so what the quote shows is all there is to go by. Where the id does match, looking by content chooses the same message. The same text or file sent twice is taken for the later one.

### Mentions

Text from a guest carries `<@principal>` and `<@all>` (`max-wire`'s mention syntax, ignored inside code). On the way out, the host turns each into the account's native mention on that platform. A person with no account there becomes `@name`, and an unknown principal stays as written. On the way in, native mentions become `<@principal>`, with the names in `mentions`.

## Official QQ Bot (`max-qq`)

Built on the `qqbot` crate: the WebSocket gateway with the group and C2C intents, and the REST API.

- **Chats**: groups by `group_openid` and DMs by user `openid`. A message is `addressed` when it is a DM, when QQ delivers it as an @ of the bot, or when it mentions the bot. One that quotes the bot's message is `addressed` by the host, as below.
- **Sending**: every message is proactive, rate-limited to 60 a minute for the bot and 20 a minute per chat. A send over either limit fails fast with `rate_limited` and the seconds to wait. A 429 from QQ means 60 s. Text goes as Markdown, and goes again as plain text when QQ's refusal may be about the Markdown. DMs have no mentions, and `<@all>` becomes @全体成员 in a group.
- **Files**: one file per message, and WebP pictures are refused. Only a picture carries the text as its caption: with a voice message or other file, the text isn't sent.
- **Limits**: recall within 2 minutes, with no edits, reactions, silent sends or typing.
- **Native calls**: allowed only under `/v2/groups/<the source's openid>/…` or `/v2/users/<openid>/…`, each segment after it made of ASCII letters, digits and `._-!` (what QQ's message ids use) and not of dots alone. A `POST …/messages` takes its place in the proactive-message window as any send does, and the call is forwarded unchanged without direct ledger write-back.
- **Sessions**: the gateway's session id and sequence number are saved in `gateway_sessions` and resumed on start.

## Discord (`max-discord`)

Built on `twilight` (gateway, HTTP client, models), with raw `reqwest` calls for the native passthrough and component acknowledgements, and with the guilds, guild messages and reactions, DMs and DM reactions, and message content intents.

- **Chats**: guild channels as `dc-c-<channel>` with the guild in `scope`, and DMs as `dc-d-<channel>`. A message is `addressed` in a DM, when it mentions the bot, or when it replies to the bot (never for the bot's own messages). The bot's own messages and edits from the gateway are accepted, so what a native call makes enters the ledger; an edit through max and its echo share a `native_id`. Every part of a send through max (its nonce is `<hex>.<n>`) and the bot's own reactions are skipped: max records the send whole, from Discord's answer, with all its parts' text, its files and what it replies to.
- **Events**: edits get native id `<id>@<edited_timestamp>`, so a resume's replay of the same edit is one event. Deletes (single and bulk) become `delete` events with native id `<id>#recall`. Reactions become `react` and `unreact`, with custom emoji written `:name:`.
- **Components**: a button or menu click is acknowledged at once (`DEFERRED_UPDATE_MESSAGE`, as Discord wants within 3 s) and recorded as an `addressed` `event` whose text is the control's `custom_id`. Sending components is a native call. A message laid out with components (`IS_COMPONENTS_V2`) has no content, so its text is that of its text displays.
- **Sending**: text over 2000 characters is split at lines, keeping code blocks intact, into several messages. The first part carries the files and is the event's message. Each part carries an enforced nonce `<hex>.<part>`, so a send whose answer was lost is retried once without making a second message. Lost twice, it is `delivery_unknown`. `silent` sets `SUPPRESS_NOTIFICATIONS`, and a spoiler file gets the `SPOILER_` name prefix. A 429 means 1 s.
- **Limits**: no recall window, and edits, reactions, silent sends and typing all work.
- **Native calls**: only `POST /channels/<c>/messages`, `PATCH`/`DELETE /channels/<c>/messages/<m>`, `POST /channels/<c>/threads` and `/channels/<c>/messages/<m>/threads` for the source's channel. A timeout is `PATCH /guilds/<g>/members/<u>` whose body has only `communication_disabled_until`. `GET /guilds/<g>/emojis` and `/stickers` read the guild's custom emoji and stickers, since a message uses them by id and inbound text names an emoji only by `:name:`. Every segment is alphanumeric or `_`. `Content-Type` and `X-Audit-Log-Reason` pass through. Calls are forwarded unchanged; messages, edits and deletes enter the ledger through the gateway echo.
- **Sessions**: the saved session is taken and forgotten on start, so a crash, which saves nothing, doesn't replay reactions on the next resume.
- **Guilds**: what a message doesn't say of its guild (its name, owner and admin roles, role and channel names, and which role is the bot's, whose mention addresses the bot) is kept from `GUILD_CREATE` and the role and channel events. A resume brings no `GUILD_CREATE`, so before one the bot's guilds are read over REST (the guild, its channels and active threads) into the same place.

## File Fetching and SSRF Protection

Ingest fetches every attachment an inbound message lists (`crates/max/src/fetch.rs`) before the event is written:

- **Budgets**: 10 s for pictures and stickers, 20 s for other files, covering both tries, with a 5 s connect. One retry after 500 ms, only for transient errors, 5xx and 429. At most 64 MiB.
- **Public addresses only**: every DNS answer, literal IP and redirect target must be public. Loopback, unspecified, private, CGNAT (`100.64/10`), link-local, broadcast, multicast, ULA and IPv4-mapped addresses are refused before connecting. `198.18/15`, which some proxies use for fake-IP DNS, is allowed.
- **Failure keeps the message**: a file that fails is recorded with `sha256: null` and `too_big`, `timeout` or `download_failed`. The platform's URL is still in the event's `raw` for the guest to try later.
- **Storage**: a fetched file is stored by SHA-256 and granted to the sandbox with the event.

Outbound files are the sandbox's own: uploaded by `POST /media`, or attached to its events, named by hash or a unique 12-digit prefix in `attachments`.

## Design Rationale

- **Adapters stay thin**: an adapter only translates between its platform and the host's types. Binding, ordering, recording and permission live in one place for every platform, and a new platform is one crate with no sandbox logic.
- **Fetch before writing**: an event with its files already stored is complete when the guest sees it, so no guest needs a platform URL that expires, and the per-sandbox order still holds.
- **Native calls instead of a feature per platform API**: components, threads and timeouts are each one whitelisted path rather than a host route and protocol field. The guest writes the platform's JSON and the host only confines and records.
- **Fail fast on rate limits**: the caller learns at once how long to wait and decides what to do, instead of a host queue holding acts whose context has moved on.
