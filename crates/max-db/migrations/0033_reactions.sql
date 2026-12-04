-- Someone's reaction to a row, or its taking back: an event row whose
-- nodes are the reaction. See "Reactions" in docs/design/ledger.md.
alter table messages
    drop constraint messages_event_check,
    add constraint messages_event_check
        check (event in ('edit', 'unsend', 'react', 'unreact'));
