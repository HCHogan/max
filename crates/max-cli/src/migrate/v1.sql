-- v1's schema as its six migrations left it, with made-up rows.
CREATE TABLE principals (
    id integer primary key autoincrement,
    display_name text not null,
    merged_into integer references principals check (merged_into <> id),
    created_at integer not null default (cast(unixepoch('subsec') * 1000000 as integer))
);
CREATE TABLE identities (
    id integer primary key autoincrement,
    principal_id integer not null references principals,
    platform text not null check (platform in ('qq', 'qq_legacy', 'matrix', 'wechat', 'discord')),
    native_user_id text not null,
    created_at integer not null default (cast(unixepoch('subsec') * 1000000 as integer)),
    unique (platform, native_user_id)
);
CREATE TABLE conversations (
    id integer primary key autoincrement,
    kind text not null check (kind in ('group', 'direct')),
    title text,
    created_at integer not null default (cast(unixepoch('subsec') * 1000000 as integer)));
CREATE TABLE endpoints (
    id integer primary key autoincrement,
    conversation_id integer not null references conversations,
    platform text not null check (platform in ('qq', 'qq_legacy', 'matrix', 'wechat', 'discord')),
    native_id text not null,
    self_identity_id integer not null references identities,
    created_at integer not null default (cast(unixepoch('subsec') * 1000000 as integer)),
    unique (platform, self_identity_id, native_id)
);
CREATE INDEX endpoints_conversation_id_idx on endpoints (conversation_id);
CREATE TABLE messages (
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
    event text,
    reply_to_id integer references messages,
    target_id integer references messages,
    nodes text not null,
    raw text not null,
    text text not null,
    quote_id text,
    -- The custom_id of a used control, on a `use` event.
    control text, addressed integer not null default 0 check (addressed in (0, 1)),
    unique (endpoint_id, native_id),
    check ((kind = 'event') = (event is not null)),
    check ((event is not null) = (target_id is not null)),
    check (kind <> 'event' or reply_to_id is null),
    check ((event is 'use') = (control is not null))
);
CREATE INDEX messages_conversation_id_id_idx on messages (conversation_id, id);
CREATE INDEX messages_conversation_id_sent_at_idx on messages (conversation_id, sent_at);
CREATE INDEX messages_endpoint_id_quote_id_idx on messages (endpoint_id, quote_id) where quote_id is not null;
CREATE INDEX messages_endpoint_id_sender_identity_id_id_idx on messages (endpoint_id, sender_identity_id, id);
CREATE INDEX messages_target_id_idx on messages (target_id) where target_id is not null;
CREATE TABLE deliveries (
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
CREATE INDEX deliveries_endpoint_id_quote_id_idx on deliveries (endpoint_id, quote_id) where quote_id is not null;
CREATE TABLE delivery_parts (
    message_id integer not null,
    endpoint_id integer not null,
    ordinal integer not null check (ordinal > 0),
    native_id text not null,
    primary key (message_id, endpoint_id, ordinal),
    unique (endpoint_id, native_id),
    foreign key (message_id, endpoint_id) references deliveries (message_id, endpoint_id)
);
CREATE TABLE llm_usage (
    id integer primary key autoincrement,
    conversation_id integer references conversations,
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
CREATE INDEX llm_usage_at_idx on llm_usage (at);
CREATE TABLE media (
    sha256 text primary key not null check (length(sha256) = 64 and sha256 not glob '*[^0-9a-f]*'),
    mime text,
    size integer not null check (size >= 0),
    width integer,
    height integer,
    first_seen_at integer not null,
    -- The copy sent to models, when it differs.
    model_sha256 text check (length(model_sha256) = 64 and model_sha256 not glob '*[^0-9a-f]*')
);
CREATE TABLE message_media (
    message_id integer not null references messages,
    ordinal integer not null check (ordinal >= 0),
    sha256 text not null references media,
    primary key (message_id, ordinal)
);
CREATE INDEX message_media_sha256_idx on message_media (sha256);
CREATE TABLE media_captions (
    sha256 text primary key not null references media,
    kind text not null check (kind in ('image', 'sticker')),
    text text not null,
    skip boolean not null default 0 check (skip in (0, 1)),
    model text,
    created_at integer not null
);
CREATE TABLE gateway_sessions (
    platform text primary key not null check (platform in ('qq', 'discord')),
    session_id text not null,
    seq integer not null,
    saved_at integer not null,
    resume_url text
);
CREATE TABLE links (
    from_id integer not null references conversations,
    to_id integer not null references conversations,
    made_at integer not null,
    primary key (from_id, to_id),
    check (from_id <> to_id)
);
CREATE INDEX links_to_id_idx on links (to_id);
CREATE TABLE "conversation_settings" (
    conversation_id integer primary key references conversations,
    stopped boolean not null default 0 check (stopped in (0, 1)),
    overrides text not null default '{}',
    updated_at integer not null
);
CREATE TABLE uploads (
    conversation_id integer not null references conversations,
    sha256 text not null references media,
    at integer not null,
    primary key (conversation_id, sha256)
) without rowid;
CREATE INDEX identities_principal_id_idx on identities (principal_id);
CREATE INDEX messages_received_at_idx on messages (received_at);
CREATE INDEX media_first_seen_at_idx on media (first_seen_at);

insert into principals (id, display_name, merged_into, created_at) values
    (1, 'Max', null, 1), (2, '小明', null, 2), (3, '小红', 2, 3);
insert into identities (id, principal_id, platform, native_user_id, created_at) values
    (10, 1, 'qq', 'BOT_QQ', 1), (11, 2, 'qq', 'U_XM', 2), (12, 3, 'discord', '9001', 3),
    (13, 2, 'qq_legacy', '10001', 4);
insert into conversations (id, kind, title, created_at) values
    (5, 'group', '测试群', 10), (6, 'group', 'general', 11);
insert into conversation_settings (conversation_id, stopped, overrides, updated_at) values
    (6, 1, '{}', 12);
insert into endpoints (id, conversation_id, platform, native_id, self_identity_id, created_at) values
    (50, 5, 'qq', 'group:G_TEST', 10, 10), (60, 6, 'discord', 'channel:700/800', 10, 11),
    (51, 5, 'qq_legacy', 'group:20002', 13, 9);
insert into media (sha256, mime, size, first_seen_at) values
    ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'image/png', 5, 20);
insert into messages (id, conversation_id, endpoint_id, sender_identity_id, sender_name, sender_role,
    native_id, sent_at, received_at, kind, event, reply_to_id, target_id, nodes, raw, text, quote_id,
    control, addressed) values
    (99, 5, 51, 13, '小明', 'member', '7001', 1765500000000000, 1765500000000000, 'chat', null, null, null,
        '[{"type":"text","text":"旧号说的"}]', '{}', '旧号说的', null, null, 0),
    (100, 5, 50, 11, '小明', 'member', 'M100', 1765600000000000, 1765600000000001, 'chat', null, null, null,
        '[{"type":"text","text":"hi "},{"type":"mention","target":{"identity":10},"display":"Max"},{"type":"media","media":{"blob":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"meta":{"kind":"image","mime":"image/png","size":5,"name":"a.png","description":null}}]',
        '{"message_scene":{"ext":["msg_idx=IDX100"]}}', 'hi @Max [image]', 'IDX100', null, 1),
    (101, 5, 50, 10, 'Max', null, null, 1765600001000000, 1765600001000000, 'chat', null, 100, null,
        '[{"type":"text","text":"收到"}]', '{"said_by":"max"}', '收到', null, null, 0),
    (102, 5, 50, 10, 'Max', null, null, 1765600002000000, 1765600002000000, 'chat', null, null, null,
        '[{"type":"text","text":"refused"}]', '{"said_by":"max"}', 'refused', null, null, 0),
    (103, 5, 50, 11, '小明', 'member', null, 1765600003000000, 1765600003000000, 'event', 'kill', null, 100,
        '[]', '{}', '', null, null, 0),
    (104, 5, 50, 11, '小明', 'member', null, 1765600004000000, 1765600004000000, 'event', 'react', null, 101,
        '[{"type":"text","text":"👍"}]', '{}', '👍', null, null, 0),
    (105, 5, 50, 11, '小明', 'member', null, 1765600005000000, 1765600005000000, 'event', 'react', null, 102,
        '[{"type":"text","text":"👍"}]', '{}', '👍', null, null, 0),
    (106, 6, 60, 12, '小红', 'admin', 'D106', 1765600006000000, 1765600006000000, 'chat', null, null, null,
        '[{"type":"mention","target":"all","display":"everyone"},{"type":"text","text":" 看这里"}]', '{}', '@everyone 看这里', null, null, 0),
    (107, 6, 60, 12, '小红', 'admin', null, 1765600007000000, 1765600007000000, 'event', 'use', null, 106,
        '[{"type":"text","text":"a"}]', '{}', 'a', null, 'pick', 0);
insert into deliveries (id, message_id, endpoint_id, status, native_id, error, at, quote_id) values
    (1, 101, 50, 'sent', 'M101', null, 1765600001000000, 'REF101'),
    (2, 102, 50, 'failed', null, 'refused', 1765600002000000, null);
insert into message_media (message_id, ordinal, sha256) values
    (100, 0, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa');
insert into uploads (conversation_id, sha256, at) values
    (6, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 30);
insert into links (from_id, to_id, made_at) values (5, 6, 40);
insert into llm_usage (conversation_id, purpose, provider, model, effort, input, cached, output,
    reasoning, at, first_ms, took_ms, quiet_ms, cache_write) values
    (5, 'turn', 'p', 'm', null, 100, 50, 10, 0, 50, 1, 2, null, 0);
