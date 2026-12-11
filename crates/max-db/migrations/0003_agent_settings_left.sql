-- What the agent and the classifier go by is theirs, files of the
-- conversation's VM: the model, its effort, the persona, whether Max joins
-- in unasked, where a /clear cut the context, and where the context's tail
-- starts. The host keeps whether the conversation is stopped, and the
-- limits that are its own; the idle window is the agent's.
--
-- SQLite drops no column that a foreign key names, as `cleared_upto` is, so
-- the table is made again with what is kept.
create table conversation_settings_kept (
    conversation_id integer primary key references conversations,
    stopped boolean not null default 0 check (stopped in (0, 1)),
    overrides text not null default '{}',
    updated_at integer not null
);
insert into conversation_settings_kept (conversation_id, stopped, overrides, updated_at)
select conversation_id, stopped, json_remove(overrides, '$.idle_window_secs'), updated_at
from conversation_settings;
drop table conversation_settings;
alter table conversation_settings_kept rename to conversation_settings;

-- The comment above `tail_after` in the schema's text would be left to end
-- the text that DROP COLUMN writes, which then doesn't parse: it is taken
-- out first, as 0002 takes a CHECK out. The drop fails if it wasn't found.
pragma writable_schema = on;
update sqlite_schema
set sql = replace(sql, '-- The context''s tail starts after this message, when set.', '')
where type = 'table' and name = 'conversations';
pragma writable_schema = reset;
alter table conversations drop column tail_after;
