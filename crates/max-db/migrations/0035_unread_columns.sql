-- Two columns nothing reads. What a model call cost was never written:
-- no price is known to max. A row's place among what its turn said is
-- the order of the rows' ids.
alter table llm_usage drop column cost_micros;
alter table messages drop column segment;
