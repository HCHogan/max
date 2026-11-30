-- Discord, through its bot API: see docs/design/discord.md.
alter table identities
    drop constraint identities_platform_check,
    add constraint identities_platform_check
        check (platform in ('qq', 'qq_legacy', 'matrix', 'wechat', 'discord'));

alter table endpoints
    drop constraint endpoints_platform_check,
    add constraint endpoints_platform_check
        check (platform in ('qq', 'qq_legacy', 'matrix', 'wechat', 'discord'));

-- Discord resumes a session at the address it gave for that, not at its
-- gateway's: QQ's sessions have none.
alter table gateway_sessions
    drop constraint gateway_sessions_platform_check,
    add constraint gateway_sessions_platform_check
        check (platform in ('qq', 'discord')),
    add column resume_url text;
