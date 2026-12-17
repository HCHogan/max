-- A chat that `/host unbind` took out of its sandbox: what it says is no
-- longer recorded, and it is in no sandbox's sources, until a bind code
-- binds it again, to that code's sandbox. Its events stay where they are.
alter table sources add column unbound boolean not null default 0 check (unbound in (0, 1));
