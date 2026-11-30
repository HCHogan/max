# Discord

Max is on Discord through its bot API, with the protocol from
[twilight](https://github.com/twilight-rs/twilight) (its gateway, HTTP
client and types; not its cache) and Discord's adapter (see
[Platforms](platforms.md)) in `crates/max-discord`. It is for the owner's
own servers: the bot isn't public, so only the owner can add it to a
server.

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
  without the right, they are text.
- **Custom emoji** `<:name:id>` and `<a:name:id>` are faces, which the model
  sees by name.
- **Replies**: `message_reference` names the quoted message, which is
  found by its id; `referenced_message` gives its text and files' names,
  to find it by when Max doesn't have its id.
- **Attachments** are media nodes, their kind from their MIME type, their
  alt text as their description. Discord's links are signed and expire,
  so each is downloaded as it comes in. A voice message is an Ogg audio
  file with no transcript.
- **Stickers** are pictures, from Discord's sticker URL; a Lottie sticker
  is its name alone.
- **Embeds**: a bot's or a webhook's (`rich`) is a card; a link's preview
  isn't entered, its link being in the text.
- **Forwards**: a forwarded message is a `[forward]` line followed by its
  content and attachments. Discord doesn't say whose it was.
- `raw` is the message as twilight reads it.

## Open

- **Threads as forks**: a thread opened from a channel's message could be
  a conversation of its own that starts from its parent's timeline up to
  that message, as a fork: its own memory, VM and core, with what came
  before in its context. It needs a conversation to begin from another's
  history, which nothing does yet.
- **Edits and deletions** come as their own events, which an `Inbound`
  can't carry; the ledger's event rows could.
