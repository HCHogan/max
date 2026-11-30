# Discord through twilight

Max's Discord adapter takes Discord's gateway, REST client and types from
twilight's crates, and keeps its own small record of the servers it is
in, rather than a protocol crate of its own as QQ has in qqbot.

## Context

Max is wanted in the owner's Discord server. Discord's bot API is large
and public, and changes: new message types, fields and limits come every
few months. Its REST API has per-route rate limits, announced in headers,
that a client must keep to or be blocked. The gateway is the same scheme
as QQ's (Hello, Identify, heartbeats, Resume), which qqbot already
implements for QQ.

## Decision

- `twilight-gateway`, `twilight-http` and `twilight-model`, without
  their default features: no gateway compression, TLS through the rustls
  and platform verifier already in the tree.
- Not `twilight-cache-inmemory`: the adapter keeps a server's name, owner,
  roles and channels itself (`Guilds`), read whole over REST as Max
  starts and kept by the gateway's events.
- Discord's markup (mentions, emoji, Markdown as Discord renders it) is
  read and written in `max-discord`, as twilight leaves it as text.

## Why

- twilight's types follow Discord's API, maintained by people who follow
  its changes; a crate of Max's own would have to.
- Its REST client keeps to Discord's rate limits, per route and global.
- It is split into crates by part, with no framework around them, so
  Max takes the protocol and leaves the rest; it brings no second version
  of anything already in the tree.
- Its gateway takes a saved session and resume URL, so the session
  survives a restart, as QQ's does.

## Cost

- A dependency that moves with Discord: its releases come every few
  months, and a major one can change the types the adapter reads.
- Its cache isn't used, so `Guilds` is a small cache of Max's own, which
  must keep up with the events that change it.
- `enforce_nonce` isn't one of its builder's fields, so the adapter
  writes the message's JSON itself.

## Alternatives

- **A protocol crate of Max's own**, as qqbot is for QQ: the gateway would
  be much like qqbot's, but the REST client's rate limits and Discord's
  types would be Max's to keep up to date, for a platform with no quirks
  that need it.
- **serenity**: a framework, with its own cache, event handlers and
  command framework around the protocol; the adapter needs only the
  protocol.
- **twilight's cache**: brings dashmap and a second hashbrown, and caches
  far more than the four things the adapter needs.
