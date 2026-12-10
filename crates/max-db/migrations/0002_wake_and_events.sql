-- A message can wake Max: `wake` names what the wake is from, and a row
-- without it is context only. The host writes `direct` on a message that
-- addresses Max and `vm` on a notice of the VM's; a program in the VM names
-- its own.
alter table messages add column wake text check (wake is null or kind = 'chat');
-- A row kept here for turns to read, never sent to the chat.
alter table messages add column internal integer not null default 0 check (internal in (0, 1));

update messages set internal = 1 where raw ->> 'said_by' in ('wake', 'vm', 'failed');
update messages set wake = 'vm' where raw ->> 'said_by' = 'vm';
update messages set wake = coalesce(raw ->> 'unit', 'program') where raw ->> 'said_by' = 'wake';

-- Which events there are is checked where a row is read (max_db::ledger), so
-- a new one needs no change here. SQLite can't alter a CHECK; one whose
-- removal leaves the stored rows as they are is taken out of the schema's
-- text, as https://sqlite.org/lang_altertable.html#otheralter has it. The
-- reset reads the schema again on this connection; the columns added above
-- make every other connection do so.
pragma writable_schema = on;
update sqlite_schema
set sql = replace(
    sql,
    'event text check (event in (''edit'', ''unsend'', ''react'', ''unreact'', ''use'')),',
    'event text,'
)
where type = 'table' and name = 'messages';
pragma writable_schema = reset;

-- Fails the migration if the text above wasn't found.
create temp table event_check_gone (gone integer check (gone));
insert into event_check_gone
select sql not like '%event in (%' from sqlite_schema where type = 'table' and name = 'messages';
drop table event_check_gone;
