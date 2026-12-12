-- The bytes a conversation's programs uploaded: what a message of theirs
-- may name by its hash, besides the files of the conversation's own rows.
create table uploads (
    conversation_id integer not null references conversations,
    sha256 text not null references media,
    at integer not null,
    primary key (conversation_id, sha256)
) without rowid;

-- Whose accounts a person's are, for the roster.
create index identities_principal_id_idx on identities (principal_id);

-- What the workers catch up on when max starts: the rows and the files
-- that came since a time.
create index messages_received_at_idx on messages (received_at);
create index media_first_seen_at_idx on media (first_seen_at);
