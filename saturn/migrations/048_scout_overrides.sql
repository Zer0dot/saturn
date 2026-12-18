BEGIN;
ALTER TABLE agents ADD COLUMN tool_scout_model TEXT;
ALTER TABLE agents ADD COLUMN tool_scout_reasoning_effort TEXT;
ALTER TABLE agents ADD COLUMN approval_scout_model TEXT;
ALTER TABLE agents ADD COLUMN approval_scout_reasoning_effort TEXT;
INSERT INTO schema_migrations VALUES (48, unixepoch());
COMMIT;
