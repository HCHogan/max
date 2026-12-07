# Discord

Max is on Discord through its bot API, with the protocol from
[twilight](https://github.com/twilight-rs/twilight) (its gateway, HTTP
client and types; not its cache) and Discord's adapter (see
[Platforms](platforms.md)) in `crates/max-discord`. It is for the owner's
own servers: the bot isn't public, so only the owner can add it to a
server. Why twilight, and not a protocol crate of Max's own as for QQ, is
in [decisions/discord-through-twilight.md](../decisions/discord-through-twilight.md).

The configuration is `[platforms.discord]`, which `max-discord` reads:
`token_file`, the bot's token.

## Setting up

In the Developer Portal, the application's bot has **Public Bot** off and
the **Message Content Intent** on (a privileged intent, free for a bot in
fewer than 100 servers; without it the gateway closes with 4014). The
owner adds it to a server with the `bot` scope and these permissions:
View Channels, Send Messages, Read Message History, Attach Files, Embed
Links, and, for recalling and muting, Manage Messages and Moderate
Members.

## Connection

- REST goes to `discord.com/api/v10` with `Authorization: Bot <token>`;
  starting, max asks who the bot is, so a token Discord doesn't take stops
  it at once, and reads the servers (see Servers).
- Events come over the gateway, which Max connects out to, with the
  intents for servers, their messages, private messages, the reactions to
  both, and messages' content. Twilight's shard keeps the heartbeat, reconnects and resumes.
- **Resume across restarts**: at shutdown the session's id, last sequence
  number and resume URL are stored in the database, and at startup Max
  takes them from it and resumes, so what was said during a restart is
  delivered again; a message or an edit delivered twice is dropped by the
  actor, by its id, and a deletion of a row already taken back. A
  reaction has no id to be dropped by, which is why a saved session is
  resumed once: left in the database, it would be resumed after a crash
  from where the stop before it was.
- **Reading back**: a session Discord no longer resumes is replaced by a
  new one, which replays nothing; nor is there one to resume after a
  crash. So when a new session starts (`Ready`), the adapter reads over
  REST in a background task what each chat was sent since a minute before
  the latest row in it that isn't Max's own (a margin for clock skew; what
  was entered already is dropped by its id; what Max or a program of its
  said since says nothing of what Discord sent), oldest first, while the gateway loop
  keeps heartbeating, answering slash commands and buffering incoming
  message events until the readback finishes so backfilled rows enter
  first. A message read so names neither its server nor its author's
  nickname and roles, which are added for non-webhook members, asked once
  a chat. At most 1,000 messages a chat are read; what is past them is
  left, with a warning in the log. Edits and deletions made without a
  session aren't read back: REST gives no history of them. When max stops
  during a read-back, neither the rest of it nor what waited is entered,
  and the session isn't saved: the next start begins a new one and reads
  back again.
- A close code Discord gives for good (a token it no longer takes, an
  intent not allowed) ends listening with an error, and max stops.

## Servers

A message carries its channel's id and its author's roles' ids, not
whether the channel is a thread nor what the roles allow. The adapter
keeps what it needs of each server Max is in: its name, its owner, its
roles (name, permissions, and the bot a bot's own role is of) and its
channels (name and type), threads not among them. It reads them whole
over REST as Max starts, since a resumed session isn't sent the servers
again, and keeps up with the gateway's events for servers, channels and
roles after.

## Chats and people

- **Endpoints**: a server's channel is `channel:<guild_id>/<channel_id>`,
  a group; a private chat is `dm:<channel_id>`, its channel's id. The
  channels entered are text, announcement and voice channels' chats.
- **Threads** (and forums' posts, which are threads) aren't entered: their
  messages are logged and dropped. See Open.
- **Identity**: a user's id is the same in every server and private chat,
  so a person is one identity on Discord, and the owners file names the
  owner as `discord:<user_id>`.
- **Name**: the server's nickname, else the account's display name, else
  its username.
- **Role**: the server's owner is the owner; someone with a role that has
  the Administrator permission is an admin; anyone else a member. None in
  a private chat.
- **Private chats**: anyone who shares a server with Max can write to it
  privately, and each private chat is a conversation of its own, with no
  allowlist.

## Inbound

- Messages and replies are entered; a server's notices (pins, joins,
  boosts) and commands' messages aren't. Max's own messages, which the
  gateway sends back, are dropped by their author.
- **Mentions**: `<@id>` and `<@!id>` are a person, named by their nickname
  or username from the message's `mentions`; Max's id is a mention of Max.
  So is Max's own role, which Discord offers among the names when someone
  types @ and Max's name. Another role's mention is `@` and its name, a
  channel's `#` and its name. `@everyone` and `@here` mention everyone
  only when Discord says they did (`mention_everyone`); written by someone
  without the right, they are text. Markup inside fenced code blocks and
  inline code spans is left literal, so pasted tags don't mention Max;
  so is what a backslash stands before (`\<@id>`), which Discord shows
  as text and pings nobody with.
- **Custom emoji** `<:name:id>` and `<a:name:id>` are faces, which the model
  sees by name (animated state is preserved).
- **Timestamps**: `<t:unix>` and `<t:unix:style>` are rendered in the
  configured local offset (`utc_offset`) so the model sees readable dates
  and times rather than raw Unix seconds.
- **Replies**: `message_reference` names the quoted message, which is
  found by its id; `referenced_message` gives its text and files' names,
  to find it by when Max doesn't have its id.
- **Attachments** are media nodes, their kind from their MIME type, their
  alt text as their description. Discord's links are signed and expire,
  so each is downloaded as it comes in. A voice message is an Ogg audio
  file with no transcript: the notes tell the model to take it into
  `/work` with `file` and make out what it says itself.
- **Stickers** are pictures, from Discord's sticker URL; a Lottie sticker
  is its name alone.
- **Embeds**: a bot's or a webhook's (`rich`) is a card, followed by its
  `fields` as `name: value` lines (so structured alerts and bot replies
  aren't truncated or dropped when they have only fields); a link's preview
  isn't entered, its link being in the text.
- **Polls**: a Discord poll is entered as `[poll] <question>` followed by
  its options.
- **Forwards**: a forwarded message is a `[forward]` line followed by its
  content and attachments; mentions of Max inside a forward stay plain text
  so forwarding an old message doesn't wake Max. Discord doesn't say whose
  it was.
- **Reactions** (see [Reactions](ledger.md#reactions)): a reaction added
  or removed (`MESSAGE_REACTION_ADD`, `MESSAGE_REACTION_REMOVE`) is an
  `Inbound` whose event names the message by its id and whose node is
  the emoji, a server's own as a face. One added in a server carries its
  member, whose name and role it is; one removed names only the user,
  and so does one in a private chat. Max's own come back and are
  dropped. Clearing every reaction, or every one of an emoji, isn't
  entered.
- **Edits** (see [Edits and deletions](ledger.md#edits-and-deletions)):
  Discord sends a message again (`MESSAGE_UPDATE`, the whole message)
  whenever anything of it changes, a link's preview arriving or a pin as
  much as its author's edit. Only an edit moves its `edited_timestamp`,
  so an update without one isn't entered, and an edit's `Inbound` has the
  id `<message id>@<edit time in µs>`: an update that changes nothing
  but the preview of an edited link has the edit's id, and is dropped as
  a message said twice is. Its nodes are the message as it reads now.
  Max's own edits, which the gateway sends back, aren't entered: Max's
  edit row is its record of them.
- **Deletions** (`MESSAGE_DELETE`, and `MESSAGE_DELETE_BULK` for each of
  its messages) are an `Inbound` whose event names the message. Discord
  doesn't say who deleted it, so the row is shown as its author's, one
  of Max's that an admin deleted too. A deletion of what Max took back
  itself isn't entered: that message has the unsend row Max sent. Nor is
  one of a single message of the several a long row of Max's went out
  as, the rest of which the chat still has.
- `raw` is the message as twilight reads it, the reaction, or the ids of
  a deleted message.

## Outbound

- **Format**: Discord renders Markdown, with headings to `###`, code
  blocks, quotes, lists and masked links, but not tables, horizontal rules
  or LaTeX. The sender puts a table in a code block, its columns as
  written, turns standalone horizontal rules (`---`) into a grey subtext
  rule (`-# ────────────────`), and makes a deeper heading `###`; the
  model is told to write neither tables nor LaTeX (see
  [Notes for the model](#notes-for-the-model)).
- **Length**: a bot's message holds 2,000 characters. A longer row goes
  out in several, cut where a line ends (within a line longer than a
  message), a code block that is cut closed at the cut and opened again,
  with its language, after it. The first message is the row's delivery,
  quotes what the row replies to and carries what it attaches; the
  remaining parts' ids are stored in `delivery_parts` so reactions and
  replies to any part resolve to the row and an unsend deletes every part
  even across restarts, the rest too when someone has deleted the first. A part Discord refuses after the first went out
  ends the row there: the parts that went out are its delivery, the
  caller is told it was said, and the log has the rest.
- **Mentions**: `<@user_id>`. `allowed_mentions` lets a message ping only
  the people it mentions, and everyone only where it mentions everyone;
  a reply pings whom it replies to.
- **Quotes**: `message_reference` with the quoted message's id, and
  `fail_if_not_exists: false`, so a reply to a deleted message is sent
  anyway.
- **Never two copies**: each message carries the nonce `<row id>.<part>`
  with `enforce_nonce`, so Discord answers a second send of it within a
  few minutes with the first. When an answer is lost, the message is sent
  once more; if that answer is lost too, the row is recorded `unknown`.
- **Rates**: twilight's client keeps to Discord's per-route rate limits,
  waiting where they say.
- **Attachments**: a picture, voice message or file goes in the first
  message, under its name (made from its kind and MIME type where it has
  none; prefixed with `SPOILER_` when marked as a spoiler), with the text
  as the message. WebP is sent as it is. A server without boosts takes
  10 MiB a file; Discord's refusal of a larger one is the delivery's
  failure.
- **Voice messages**: audio that is Ogg Opus (`send_voice`'s) goes as a
  voice message: flag `IS_VOICE_MESSAGE` (`1 << 13`), no text (what else
  the row says follows in a message of its own), and the attachment's
  `duration_secs` and `waveform`, read from the Ogg pages without decoding
  the audio. The length is the last page's granule position, less the
  header's pre-skip, at 48 kHz. The waveform, up to 256 bytes in base64, is
  the Opus packets' sizes, averaged into bars and scaled to 0–255: Opus is
  coded at a variable rate, so speech takes bigger packets than a pause,
  and the bars follow it. Other audio goes as an audio file, which Discord
  plays in the chat. The notes tell the model to make Opus with ffmpeg.
- **Custom emoji** of Discord's in a row go out as `<:name:id>` or
  `<a:name:id>` when animated.
- **Reactions**: Max's react row (see [Reactions](ledger.md#reactions))
  is `PUT /channels/{channel}/messages/{id}/reactions/{emoji}/@me` on the
  message as it came in, or as the first of the messages Max's row went
  out as. Only a Unicode emoji; Discord refuses anything else, and the
  refusal is the delivery's failure.
- **Edits**: Max's edit row (see
  [Edits and deletions](ledger.md#edits-and-deletions)) changes what its
  row went out as with `PATCH /channels/{channel}/messages/{id}`, at any
  age, in the row's form: text as the row would go out now (its unit's
  `-# from` line, a card's container), part by part, with the parts the new
  words don't need deleted and dropped from `delivery_parts`, and none
  added: words that need more messages than the row went out as fail. A
  row sent as components gets its new components, prepared as
  `send_components` prepares them. Files aren't sent again: Discord keeps
  a message's attachments when an edit doesn't name them, so a component's
  `attachment://` still finds them. A row with a voice message or audio
  isn't editable (`Adapter::editable`); an edit pings nobody.
- **Deletion**: `DELETE /channels/{channel}/messages/{id}`, at any age.
  Someone else's message needs the Manage Messages permission in the
  channel; a private chat's, only Max's own.
- **Which unit**: a program's row that names the unit that said it (see
  "Which unit said it" in [jobs.md](jobs.md#programs-call-tools)) begins
  with the line `-# from <unit>`, which Discord shows in small grey type
  (omitted for a bare voice message with no text, since a voice message
  carries no text of its own).
- **Components V2**: what Max sends with a layout or controls, a card and
  a question's controls, goes as a Components V2 message (flag
  `IS_COMPONENTS_V2`, `1 << 15`), which has no `content` and no embeds:
  its text is a `TextDisplay`, whose mentions ping as a message's do, and
  its file a `MediaGallery` (a picture) or a `File` that names it by
  `attachment://`, since such a message shows no file a component
  doesn't. A message of text alone goes as text.
- **Structured notices**: a program's row said with `level` (`info`, `ok`,
  `warn`, `error`) or `title` goes as a card: a `Container` with a fixed
  accent colour per level (`info` blue `#3B82F6`, `ok` green `#22C55E`,
  `warn` amber `#F59E0B`, `error` red `#EF4444`; none when only `title`
  is given), the title as a `###` heading in the first, the body, and
  `-# from <unit>` under the last instead of a leading line. A body longer
  than 3,600 characters (a V2 message holds 4,000 of text in all) is cut
  as a long row is, a container a message.
- **Components V2 (`send_components`)**: a Discord-only host tool
  (`TURN = false`, named only in Discord's platform notes; `maxx help
  components` holds the component reference) that sends a raw Discord
  Components V2 JSON array with `IS_COMPONENTS_V2` (`1 << 15`), omitting
  `content`. Buttons and select menus may carry a
  `custom_id` of the caller's (see [Controls](#controls)): 1 to 100
  characters, none twice in a message, and none starting with `max:`,
  which is the adapter's for Max's own controls; text inputs and labels,
  which only a modal holds, are refused. Optional `/work` paths in `files`
  (up to 10, unique filenames of ASCII letters, digits, `.`, `_` and `-`,
  since Discord renames any other and the reference then finds nothing)
  are stored and attached for `attachment://` references, whole
  `[mention#id]` markers outside code in `TextDisplay` nodes
  (`segment::mentions`) resolve to
  `<@user_id>` with matching `allowed_mentions.users` (and no `@everyone`),
  and a resident unit prepends a `-# from <unit>` `TextDisplay`. The raw
  array is kept in `raw["components_v2"]`, while extracted text, link
  labels/URLs, image descriptions and attached files are stored in the
  row's nodes so search and later turns read them, a control as `[button
  <id>: <label>]` or `[select <id>: <label>=<value>, …]`. Other platforms
  refuse the call.
- **Quiet**: a program's row said with `quiet` (see
  [Resident programs](jobs.md#resident-programs)) goes with the flag
  `SUPPRESS_NOTIFICATIONS` (`1 << 12`): it shows, and notifies nobody.
- **Questions**: a row that offers options (`ask`, see
  [How replies are written](ledger.md#how-replies-are-written)) has its
  controls under its last message, which then goes as Components V2, its
  text and file followed by the controls: up to four options are buttons
  on one row with `Other…`, five to ten a select menu with `Other…` on a
  row below. A row of the options alone, and a row whose last message is a
  voice message, has them in a message of its own, with no text. A
  control's `custom_id` is `max:ask:<row id>:<use>`, so a click is
  understood after a restart. What a click does is in
  [Questions](#questions).
- **Typing**: `POST /channels/{channel}/typing`, which Discord shows as
  "maxx is typing…" for 10 seconds, or until Max sends a message; when
  the actor shows it is in [What the group sees](actor.md#what-the-group-sees).
- The gateway sends Max's own messages back; inbound drops them.

## Slash commands

Max's commands (see [Commands](commands.md)) are also Discord's slash
commands, in `commands.rs`: Discord shows them as one types `/`, with
their options and suggestions, and they need no @. What is declared,
suggested and submitted is made from Max's own list,
`max::command::SPECS`, and its ranks; what the adapter writes of a
command by its name is Discord's own controls for it, the cards and
modals below.

- **Declared** as Max starts, `PUT /applications/{app}/commands`, which
  replaces whatever was declared before: global, for servers and the
  bot's private chats (`contexts` 0 and 1). An argument is a string
  option; one of a few words (`/proactive`'s on, off and default) has
  them as choices. A command whose bare form needs a group's admin or
  owner (`Command::rank`: `/kill`, `/stop`, `/start`, `/clear`,
  `/unclear`, `/link`, `/unlink`) is shown only to members with Administrator
  (`default_member_permissions`), so Max's own rule and Discord's agree;
  the rest are shown to all, and Max refuses in words what someone may
  not do, as it does a typed command. A failure to declare is logged and
  Max starts all the same.
- **Suggestions**: Discord asks as an option is typed
  (`APPLICATION_COMMAND_AUTOCOMPLETE`), and the adapter answers from what
  it was given at start, at most 25, those containing what was typed: as
  the list says, the configured models with `list` and `default`, the
  efforts in `command::EFFORTS` (any other word is taken too), or the
  settings' names. Max isn't asked.
- **A command used** is answered at once, within Discord's 3 seconds,
  with a message of the bot's that shows it as it would be typed, its
  arguments in the list's order (`/model provider/model`), with no
  pings; Discord heads it "<name> used /model". That message is the
  command's row: its id the row's, its sender whoever used the command,
  their role from the interaction's permissions, and in a server an @ of
  Max before the text, so it goes through the table and the actor as a
  typed command does, and Max's answer quotes it. Nothing waits on the
  answer, so `/kill`, which has none, and a channel nobody bound, whose
  messages are dropped, leave no interaction hanging. The gateway's copy
  of the message is Max's own and is dropped.
- **Cards and modals**: bare configuration commands open Discord's
  controls as input UI, and every confirmed choice still enters the ledger
  publicly as the corresponding command row (so Max sees every change and
  the actor enforces all ranks as usual):
  - `/model`, `/unlink`, `/effort`, `/proactive` and `/config` (without
    arguments) are answered with a card in the channel, a Components V2
    message: the current setting over a select menu of the models (with
    `default`), the linked conversations, or a setting's values, or over
    buttons, the current one highlighted. `/config`'s card has a menu a
    setting, of `default` and a few values in its range (and the value in
    force); any other is typed. Models one menu can't hold (25 options,
    100 characters an option) are shown as the typed `/model` shows them.
    A card is anyone's to choose on, and is chosen on once: the choice
    changes the card in place, within Discord's 3 seconds
    (`UPDATE_MESSAGE`), to the command it chose and `-# chosen by <name>`
    (Discord's header over it names whoever opened it), and the card is
    then that command's row: its id the row's, its sender whoever chose,
    their role from the interaction's permissions. So the actor checks
    their rank as it does a typed command's, and Max's answer quotes the
    card. A card nobody chooses on stays as it is, and isn't a row. Between
    a choice and its answer, the adapter remembers the last 64 cards
    chosen on, so a second pick is told so, alone;
  - `/persona` (without arguments, for admins or in a DM) opens a modal
    pre-filled with the current persona. A persona longer than a modal
    holds (4,000 characters) is shown as the typed `/persona` shows it, to
    be set by typing. What is submitted unchanged is told so, alone, and
    leaves no row;
  - `/clear` goes with an `Undo (/unclear)` button under it, a Components
    V2 message. For the server's owner and admins, a click takes the
    button off and submits `/unclear` while that `/clear` is the context's
    last; after a later `/clear` or an `/unclear` it only says so.
  Taking controls off a message, a question's or a /clear's, reads the
  message and sends back what else it shows, since Discord takes a V2
  layout whole.
- In a thread, which Max doesn't read, or an unbound server channel (for
  any command other than `/bind`), the command is answered only to whoever
  used it (ephemeral), saying so.
- The interactions are answered in tasks of the listener's, apart from
  the gateway loop, through a client of their own without twilight's
  ratelimiter: twilight puts every interaction's answer in one bucket,
  so one slow answer held the others past their 3 seconds, and an
  interaction is answered once, so there is nothing to limit. An answer
  Discord refuses is logged with how old the interaction was when it
  came and how long the answer took.

## Questions

A question of Max's (see [Outbound](#outbound)) is answered once, by
whoever answers first, and each answer is a public message and a row, as
a slash command is:

- **An option picked**, on a button or in the menu: the bot posts
  `-# <name> chose: <option>` in the channel, with no pings. That message
  is the answer's row: its id the row's, its sender whoever picked, their
  role from the interaction's permissions, its text the option, quoting
  the question; so Max sees them reply to the question with the option.
  The question's controls are then disabled, the option marked ✓: the
  adapter reads the message and sends it back with its text and file as
  they are and the controls locked, `PATCH
  /channels/{channel}/messages/{message}`, since Discord takes a V2
  layout whole.
  The interaction's own answer only acknowledges the click
  (`DEFERRED_UPDATE_MESSAGE`): a message in it would show as a reply to
  the question. If the message isn't posted, the question stays open.
- **`Other…`** opens a modal for an answer in words, at most 1,800
  characters so the message that shows it holds it whole. It is entered
  as a pick is, shown under `-# <name> answered:`, and `Other…` is
  marked.
- **A reply in the chat**: the first message of someone else's that
  quotes the question disables its controls, none marked. A message that
  doesn't quote it, in a DM too, leaves it open.

The ledger says which came first: a question's answer is the first row of
someone other than Max that quotes it (`ledger::ask_card`), and a click
on an answered question is told so, alone. Between an answer and its row
reaching the ledger, the adapter remembers the last 64 questions it
answered, so a second click or reply doesn't answer again.

## Controls

A button or select menu that a program put on a message with
`send_components` is the program's to answer. When someone uses one,
the adapter answers Discord at once with `DEFERRED_UPDATE_MESSAGE`,
which changes nothing on screen (Discord wants an answer in 3 seconds,
and a program in a VM, which may be booting, can't promise it), and
enters a use row (see [Controls](ledger.md#controls)): its sender whoever
used it, with their role from the interaction's permissions, its target
the message, its control the `custom_id` and its values a menu's picked
values. The row is entered even when Discord didn't take the answer: the
control was used all the same. What the program does about it, through
`maxx events`, is its own. A control whose id starts with `max:` is one of
Max's own (a question's, a command's) and is answered as above.

## Group management

What `recall_message` and `mute_member` check of their own is in
[Group management](platforms.md#group-management). Discord's adapter adds
Discord's rules, which its notes tell the model:

- **Recalling** is deleting: any message, at any age. Someone else's
  needs Manage Messages; Max isn't asked first, and Discord's refusal
  (50013) comes back in words.
- **Muting** is a timeout, `PATCH /guilds/{guild}/members/{user}` with
  `communication_disabled_until`, at most 28 days ahead; lifting it sets
  it to null. It needs Moderate Members and a role above the member's;
  the server's owner and admins can't be timed out, and are refused
  before Discord is asked. Doing it twice does no harm.

## Notes for the model

The adapter's notes tell the model that Discord's Markdown has headings
to `###` and supports neither tables nor LaTeX; how to mask spoilers
(`||text||`, and `spoiler: true` on `send_image` / `send_file`); that
`<t:unix:f>` and `<t:unix:R>` render in each viewer's local timezone or as
a live countdown; how to react, `[react#id: 👍]`, and how others'
reactions read; how a question's options show and how an answer reads;
and its rules for recalling, muting and voice messages.

## Open

- **Threads as forks**: a thread opened from a channel's message could be
  a conversation of its own that starts from its parent's timeline up to
  that message, as a fork: its own memory, VM and core, with what came
  before in its context. It needs a conversation to begin from another's
  history, which nothing does yet.
