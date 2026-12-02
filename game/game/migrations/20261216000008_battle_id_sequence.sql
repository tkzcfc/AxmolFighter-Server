-- Battle ids must stay unique across game server restarts (and across game instances sharing
-- this database): battle servers, player reconnect records and battle results are all keyed
-- by battle_id. The range matches the uint32 battle_id in the protocol; NO CYCLE makes
-- exhaustion an explicit error instead of silently reusing old ids.
CREATE SEQUENCE IF NOT EXISTS battle_ids
    AS BIGINT
    MINVALUE 1
    MAXVALUE 4294967295
    START WITH 1
    NO CYCLE;
