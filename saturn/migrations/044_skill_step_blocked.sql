BEGIN;
ALTER TABLE callbacks ADD COLUMN skill_step_blocked INTEGER NOT NULL DEFAULT 0
    CHECK (skill_step_blocked IN (0, 1));
INSERT INTO schema_migrations VALUES (44,unixepoch());
COMMIT;
