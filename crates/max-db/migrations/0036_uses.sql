-- Someone's use of a control on a row: a button pressed or an option
-- picked, an event row whose `control` is the control's id and whose nodes
-- are the values picked. See "Controls" in docs/design/ledger.md.
alter table messages
    add column control text,
    drop constraint messages_event_check,
    add constraint messages_event_check
        check (event in ('edit', 'unsend', 'react', 'unreact', 'use')),
    add constraint messages_control_check
        check ((event is not distinct from 'use') = (control is not null));
