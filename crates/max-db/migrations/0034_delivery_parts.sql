-- Extra platform message ids when a single row goes out in more than one
-- message (e.g. Discord's 2,000-character limit). The first id stays on
-- deliveries.native_id; parts 1..N live here so reactions and replies find
-- the row and recalls delete every part even after a restart.
create table delivery_parts (
    message_id bigint not null,
    endpoint_id bigint not null,
    ordinal integer not null check (ordinal > 0),
    native_id text not null,
    primary key (message_id, endpoint_id, ordinal),
    unique (endpoint_id, native_id),
    foreign key (message_id, endpoint_id) references deliveries (message_id, endpoint_id)
);
