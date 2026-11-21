-- Additive identity: never reinterpret existing concrete/operator model pins.
BEGIN;
ALTER TABLE agents ADD COLUMN model_tier TEXT
    CHECK (model_tier IN ('cheap', 'normal', 'powerful'));
CREATE TRIGGER agent_model_binding_insert BEFORE INSERT ON agents
WHEN NEW.model IS NOT NULL AND NEW.model_tier IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'conflicting model and model_tier'); END;
CREATE TRIGGER agent_model_binding_update BEFORE UPDATE OF model, model_tier ON agents
WHEN NEW.model IS NOT NULL AND NEW.model_tier IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'conflicting model and model_tier'); END;
-- Record the upgrade in the same transaction as its DDL: a crash may not
-- leave the new column committed with no ledger row to skip it on restart.
INSERT INTO schema_migrations (id, applied_at)
VALUES (33, CAST(strftime('%s', 'now') AS INTEGER));
COMMIT;
