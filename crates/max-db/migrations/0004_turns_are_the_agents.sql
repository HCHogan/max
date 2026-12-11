-- A turn, what it ended as and the tools it called are the agent's, kept in
-- the database of its conversation's VM: the host has none of them.
drop table tool_calls;
drop table turn_outcomes;

-- The index on `turn_id` goes before the column it names.
drop index messages_turn_id_idx;
alter table messages drop column turn_id;
alter table llm_usage drop column turn_id;
drop table turns;

-- The rows that were kept for turns to read and never sent to the chat (a
-- program's wake, a notice of the VM's, a turn that failed with nobody to
-- tell) are the agent's too, and no rows of the ledger: every row is one
-- of the chat.
delete from messages where internal;
alter table messages drop column internal;

-- What wakes Max is the agent's to say. The ledger keeps what the platform
-- says of a message: that it addresses Max's account, sent in a direct chat,
-- mentioning the account or replying to a message of its.
alter table messages add column addressed integer not null default 0 check (addressed in (0, 1));
update messages set addressed = 1 where wake = 'direct';
alter table messages drop column wake;
