-- Independent migration set. Never run under the Game migration identity/history.
-- No runtime principals are provisioned here. The schema owner must not be a caller.
CREATE SCHEMA battle_evidence;
REVOKE ALL ON SCHEMA battle_evidence FROM PUBLIC;

-- Immutable mirror of an independently authorized admission, NOT its allocator.
-- The full unsigned dungeon key and generation are big-endian octets, not signed casts.
CREATE TABLE battle_evidence.runs (
    battle_id bigint NOT NULL CHECK (battle_id BETWEEN 1 AND 4294967295),
    dungeon bytea NOT NULL CHECK (octet_length(dungeon) = 8 AND dungeon <> decode('0000000000000000','hex')),
    generation bytea NOT NULL CHECK (octet_length(generation) = 8 AND generation <> decode('0000000000000000','hex')),
    opening bytea NOT NULL CHECK (octet_length(opening) > 0),
    writer_xid bigint NOT NULL DEFAULT txid_current(),
    PRIMARY KEY (battle_id, dungeon)
);

-- One seat per run in this release. The original and its full outbox projection
-- share one immutable row. A receipt references it rather than removing it.
-- 1 decision, 2 audited seat seal, 3 group wrap, 4 irreversible generation fence.
CREATE TABLE battle_evidence.originals (
    battle_id bigint NOT NULL,
    dungeon bytea NOT NULL,
    kind smallint NOT NULL CHECK (kind BETWEEN 1 AND 4),
    record bigint GENERATED ALWAYS AS IDENTITY UNIQUE CHECK (record > 0),
    writer_xid bigint NOT NULL DEFAULT txid_current(),
    body bytea NOT NULL CHECK (octet_length(body) > 0),
    outbox bytea,
    PRIMARY KEY (battle_id, dungeon, kind),
    FOREIGN KEY (battle_id, dungeon) REFERENCES battle_evidence.runs,
    CHECK ((kind = 4 AND outbox IS NULL) OR
           (kind < 4 AND outbox IS NOT NULL AND octet_length(outbox) > 0))
);

-- Only a verified, durable Game receipt may discharge this exact original.
CREATE TABLE battle_evidence.receipts (
    original bigint PRIMARY KEY REFERENCES battle_evidence.originals(record),
    game_receipt bytea NOT NULL CHECK (octet_length(game_receipt) = 8 AND game_receipt <> decode('0000000000000000','hex')),
    writer_xid bigint NOT NULL DEFAULT txid_current()
);

-- No unblock command. Retain disputed bytes in the restricted domain only.
CREATE TABLE battle_evidence.disputes (
    battle_id bigint NOT NULL,
    dungeon bytea NOT NULL,
    disputed bytea NOT NULL,
    writer_xid bigint NOT NULL DEFAULT txid_current(),
    PRIMARY KEY (battle_id, dungeon),
    FOREIGN KEY (battle_id, dungeon) REFERENCES battle_evidence.runs
);

REVOKE ALL ON ALL TABLES IN SCHEMA battle_evidence FROM PUBLIC;
REVOKE ALL ON ALL SEQUENCES IN SCHEMA battle_evidence FROM PUBLIC;

-- Serialize even insert paths outside the Rust transaction helper. Under READ
-- COMMITTED the second query sees the previous lock holder's committed facts.
CREATE FUNCTION battle_evidence.guard_original() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog AS $$
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'invalid evidence transaction isolation';
    END IF;
    PERFORM 1 FROM battle_evidence.runs
      WHERE battle_id = NEW.battle_id AND dungeon = NEW.dungeon FOR UPDATE;
    IF NOT FOUND OR EXISTS (SELECT FROM battle_evidence.disputes
          WHERE battle_id = NEW.battle_id AND dungeon = NEW.dungeon)
       OR NEW.kind <> 1 + (SELECT count(*) FROM battle_evidence.originals
          WHERE battle_id = NEW.battle_id AND dungeon = NEW.dungeon) THEN
        RAISE EXCEPTION 'closed, disputed or incomplete evidence chain';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER guard_original BEFORE INSERT ON battle_evidence.originals
    FOR EACH ROW EXECUTE FUNCTION battle_evidence.guard_original();

CREATE FUNCTION battle_evidence.immutable() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog AS $$
BEGIN
    RAISE EXCEPTION 'evidence rows are immutable';
END;
$$;
CREATE TRIGGER immutable_run BEFORE UPDATE OR DELETE ON battle_evidence.runs
    FOR EACH ROW EXECUTE FUNCTION battle_evidence.immutable();
CREATE TRIGGER immutable_original BEFORE UPDATE OR DELETE ON battle_evidence.originals
    FOR EACH ROW EXECUTE FUNCTION battle_evidence.immutable();
CREATE TRIGGER immutable_receipt BEFORE UPDATE OR DELETE ON battle_evidence.receipts
    FOR EACH ROW EXECUTE FUNCTION battle_evidence.immutable();
CREATE TRIGGER immutable_dispute BEFORE UPDATE OR DELETE ON battle_evidence.disputes
    FOR EACH ROW EXECUTE FUNCTION battle_evidence.immutable();
REVOKE ALL ON ALL FUNCTIONS IN SCHEMA battle_evidence FROM PUBLIC;
