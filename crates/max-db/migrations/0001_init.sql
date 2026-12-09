-- Max's schema. Ids are INTEGER PRIMARY KEY AUTOINCREMENT, so they only
-- grow and are never reused. A primary key of another type is declared NOT
-- NULL, which SQLite doesn't imply. Times are INTEGER microseconds since the Unix
-- epoch, UTC. JSON is TEXT. A BOOLEAN column holds 0 or 1.

-- A person. Accounts point here; merging two people points the merged row
-- at the one kept.
create table principals (
    id integer primary key autoincrement,
    display_name text not null,
    merged_into integer references principals check (merged_into <> id),
    created_at integer not null default (cast(unixepoch('subsec') * 1000000 as integer))
);

-- An account on a platform.
create table identities (
    id integer primary key autoincrement,
    principal_id integer not null references principals,
    platform text not null check (platform in ('qq', 'qq_legacy', 'matrix', 'wechat', 'discord')),
    native_user_id text not null,
    created_at integer not null default (cast(unixepoch('subsec') * 1000000 as integer)),
    unique (platform, native_user_id)
);

create table conversations (
    id integer primary key autoincrement,
    kind text not null check (kind in ('group', 'direct')),
    title text,
    created_at integer not null default (cast(unixepoch('subsec') * 1000000 as integer)),
    -- The context's tail starts after this message, when set.
    tail_after integer
);

-- A conversation as one of Max's accounts sees it on a platform.
create table endpoints (
    id integer primary key autoincrement,
    conversation_id integer not null references conversations,
    platform text not null check (platform in ('qq', 'qq_legacy', 'matrix', 'wechat', 'discord')),
    native_id text not null,
    self_identity_id integer not null references identities,
    created_at integer not null default (cast(unixepoch('subsec') * 1000000 as integer)),
    unique (platform, self_identity_id, native_id)
);
create index endpoints_conversation_id_idx on endpoints (conversation_id);

create table turns (
    id integer primary key autoincrement,
    conversation_id integer not null references conversations,
    -- t#N within the conversation.
    ordinal integer not null,
    trigger text not null,
    from_id integer not null references messages,
    started_at integer not null,
    unique (conversation_id, ordinal)
);

-- The ledger: every message and event of every conversation, append-only.
create table messages (
    id integer primary key autoincrement,
    conversation_id integer not null references conversations,
    endpoint_id integer not null references endpoints,
    sender_identity_id integer not null references identities,
    sender_name text not null,
    sender_role text check (sender_role in ('owner', 'admin', 'member')),
    native_id text,
    sent_at integer not null,
    received_at integer not null,
    kind text not null check (kind in ('chat', 'command', 'event')),
    event text check (event in ('edit', 'unsend', 'react', 'unreact', 'use')),
    reply_to_id integer references messages,
    target_id integer references messages,
    nodes text not null,
    raw text not null,
    text text not null,
    turn_id integer references turns,
    quote_id text,
    -- The custom_id of a used control, on a `use` event.
    control text,
    unique (endpoint_id, native_id),
    check ((kind = 'event') = (event is not null)),
    check ((event is not null) = (target_id is not null)),
    check (kind <> 'event' or reply_to_id is null),
    check ((event is 'use') = (control is not null))
);
create index messages_conversation_id_id_idx on messages (conversation_id, id);
create index messages_conversation_id_sent_at_idx on messages (conversation_id, sent_at);
create index messages_endpoint_id_quote_id_idx on messages (endpoint_id, quote_id) where quote_id is not null;
create index messages_endpoint_id_sender_identity_id_id_idx on messages (endpoint_id, sender_identity_id, id);
create index messages_target_id_idx on messages (target_id) where target_id is not null;
create index messages_turn_id_idx on messages (turn_id) where turn_id is not null;

-- What became of an outbound message on an endpoint.
create table deliveries (
    id integer primary key autoincrement,
    message_id integer not null references messages,
    endpoint_id integer not null references endpoints,
    status text not null check (status in ('sent', 'failed', 'unknown')),
    native_id text check (status = 'sent' or native_id is null),
    error text,
    at integer not null,
    quote_id text,
    unique (message_id, endpoint_id),
    unique (endpoint_id, native_id),
    check ((status = 'failed') = (error is not null))
);
create index deliveries_endpoint_id_quote_id_idx on deliveries (endpoint_id, quote_id) where quote_id is not null;

-- The platform ids of a message sent in several parts, after the first.
create table delivery_parts (
    message_id integer not null,
    endpoint_id integer not null,
    ordinal integer not null check (ordinal > 0),
    native_id text not null,
    primary key (message_id, endpoint_id, ordinal),
    unique (endpoint_id, native_id),
    foreign key (message_id, endpoint_id) references deliveries (message_id, endpoint_id)
);

create table turn_outcomes (
    turn_id integer primary key references turns,
    outcome text not null check (outcome in ('answered', 'silent', 'interrupted', 'failed', 'lost')),
    failure text check (failure in ('model', 'context_exhausted')),
    error text,
    finished_at integer not null,
    run text,
    check ((outcome = 'failed') = (failure is not null)),
    check (case when failure = 'model' then error is not null else error is null end)
);

-- Each tool call of a turn, as text: what history's `tools: true` searches.
create table tool_calls (
    turn_id integer not null references turns,
    -- Its place among the turn's calls: t#N.n.
    n integer not null check (n >= 1),
    name text not null,
    arguments text not null,
    output text not null,
    primary key (turn_id, n)
);

create table llm_usage (
    id integer primary key autoincrement,
    conversation_id integer references conversations,
    turn_id integer references turns,
    purpose text not null check (purpose in ('turn', 'intent', 'historian', 'caption', 'job', 'dreamer')),
    provider text not null,
    model text not null,
    effort text,
    input integer not null,
    cached integer not null,
    output integer not null,
    reasoning integer not null,
    at integer not null,
    first_ms integer,
    took_ms integer,
    quiet_ms integer,
    cache_write integer not null default 0
);
create index llm_usage_at_idx on llm_usage (at);

-- Content-addressed blobs.
create table media (
    sha256 text primary key not null check (length(sha256) = 64 and sha256 not glob '*[^0-9a-f]*'),
    mime text,
    size integer not null check (size >= 0),
    width integer,
    height integer,
    first_seen_at integer not null,
    -- The copy sent to models, when it differs.
    model_sha256 text check (length(model_sha256) = 64 and model_sha256 not glob '*[^0-9a-f]*')
);

create table message_media (
    message_id integer not null references messages,
    ordinal integer not null check (ordinal >= 0),
    sha256 text not null references media,
    primary key (message_id, ordinal)
);
create index message_media_sha256_idx on message_media (sha256);

create table media_captions (
    sha256 text primary key not null references media,
    kind text not null check (kind in ('image', 'sticker')),
    text text not null,
    skip boolean not null default 0 check (skip in (0, 1)),
    model text,
    created_at integer not null
);

create table conversation_settings (
    conversation_id integer primary key references conversations,
    model text,
    effort text,
    persona text,
    proactive boolean not null default 1 check (proactive in (0, 1)),
    cleared_upto integer references messages,
    updated_at integer not null,
    stopped boolean not null default 0 check (stopped in (0, 1)),
    overrides text not null default '{}'
);

create table gateway_sessions (
    platform text primary key not null check (platform in ('qq', 'discord')),
    session_id text not null,
    seq integer not null,
    saved_at integer not null,
    resume_url text
);

-- One conversation's VM may enter another's.
create table links (
    from_id integer not null references conversations,
    to_id integer not null references conversations,
    made_at integer not null,
    primary key (from_id, to_id),
    check (from_id <> to_id)
);
create index links_to_id_idx on links (to_id);
