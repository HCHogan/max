-- Of the input, how much was written to the provider's prompt cache:
-- Anthropic bills a write above the input price (1.25x for 5 minutes,
-- 2x for an hour), so cost needs it apart from the rest.
alter table llm_usage add column cache_write bigint not null default 0;
