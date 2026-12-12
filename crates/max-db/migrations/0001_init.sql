-- max's schema. Ids are INTEGER PRIMARY KEY AUTOINCREMENT, so they only
-- grow and are never reused. A primary key of another type is declared NOT
-- NULL, which SQLite doesn't imply. Times are INTEGER microseconds since
-- the Unix epoch, UTC. JSON is TEXT. A BOOLEAN column holds 0 or 1.

-- A VM, and the chats whose events it reads.
create table sandboxes (
    id integer primary key autoincrement,
    -- Whether its VM is kept running: `/host stop` clears it.
    enabled boolean not null default 1 check (enabled in (0, 1)),
    -- The newest event when `/host start` last started it again.
    resumed_after integer not null default 0,
    created_at integer not null
);

-- A chat on a platform, bound to a sandbox.
create table sources (
    -- Readable and safe in a URL: qq-g-<openid>, dc-c-<channel>, ...
    id text primary key not null,
    sandbox_id integer not null references sandboxes,
    platform text not null check (platform in ('qq', 'discord')),
    direct boolean not null check (direct in (0, 1)),
    -- The platform's id of the chat: a group's or a user's openid, a
    -- channel's snowflake.
    native_id text not null,
    -- What the platform's native calls from this source may touch, such as
    -- a Discord channel's guild.
    scope text not null default '{}',
    title text,
    created_at integer not null,
    unique (platform, native_id)
);
create index sources_sandbox_id_idx on sources (sandbox_id);

-- A person. Each account on a platform is one of a person's.
create table principals (
    id integer primary key autoincrement,
    -- The name last seen.
    name text not null,
    created_at integer not null
);

create table identities (
    platform text not null check (platform in ('qq', 'discord')),
    native_user_id text not null,
    principal_id integer not null references principals,
    primary key (platform, native_user_id)
) without rowid;
create index identities_principal_id_idx on identities (principal_id);

-- The ledger: every event of every source, append-only.
create table events (
    id integer primary key autoincrement,
    sandbox_id integer not null references sandboxes,
    source_id text not null references sources,
    at integer not null,
    kind text not null check (kind in ('message', 'edit', 'delete', 'react', 'unreact', 'event')),
    sender_id integer not null references principals,
    sender_name text not null,
    sender_role text check (sender_role in ('owner', 'admin', 'member')),
    sender_owner boolean not null check (sender_owner in (0, 1)),
    addressed boolean not null check (addressed in (0, 1)),
    target_id integer references events,
    text text not null,
    -- {"<principal>": "<name>"}
    mentions text not null default '{}',
    -- [{"sha256", "kind", "name", "mime", "size", "error"}]
    attachments text not null default '[]',
    native_id text,
    -- The id the platform quotes it by, where that isn't native_id (QQ's
    -- msg_idx and ref_idx).
    quote_id text,
    raw text not null default 'null',
    check (kind = 'message' or target_id is not null)
);
create index events_sandbox_id_id_idx on events (sandbox_id, id);
create unique index events_source_id_native_id_idx on events (source_id, native_id)
    where native_id is not null;
create index events_source_id_quote_id_idx on events (source_id, quote_id)
    where quote_id is not null;
create index events_sandbox_id_sender_id_id_idx on events (sandbox_id, sender_id, id);
-- What refers to an event, which SQLite looks up when an event's id
-- changes or goes: without it, a scan of every event.
create index events_target_id_idx on events (target_id) where target_id is not null;

-- Content-addressed files, stored under the media directory by hash.
create table media (
    sha256 text primary key not null check (length(sha256) = 64 and sha256 not glob '*[^0-9a-f]*'),
    size integer not null check (size >= 0),
    mime text,
    created_at integer not null
);

-- The files a sandbox may read: those of its events and those it uploaded.
create table sandbox_media (
    sandbox_id integer not null references sandboxes,
    sha256 text not null references media,
    created_at integer not null,
    primary key (sandbox_id, sha256)
) without rowid;

-- One sandbox's VM may enter another's by ssh.
create table links (
    from_id integer not null references sandboxes,
    to_id integer not null references sandboxes,
    made_at integer not null,
    primary key (from_id, to_id),
    check (from_id <> to_id)
) without rowid;
create index links_to_id_idx on links (to_id);

-- A model call through /llm, as its stream reported it.
create table llm_usage (
    id integer primary key autoincrement,
    sandbox_id integer references sandboxes,
    provider text not null,
    model text not null,
    effort text,
    input integer not null,
    cached integer not null,
    cache_write integer not null,
    output integer not null,
    reasoning integer not null,
    at integer not null,
    first_ms integer,
    took_ms integer
);
create index llm_usage_sandbox_id_at_idx on llm_usage (sandbox_id, at);

-- Where a platform's gateway session resumes from.
create table gateway_sessions (
    platform text primary key not null check (platform in ('qq', 'discord')),
    session_id text not null,
    seq integer not null,
    resume_url text,
    saved_at integer not null
);
