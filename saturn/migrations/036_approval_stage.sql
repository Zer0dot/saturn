BEGIN;
-- Which approval stage settled a call (rule, jev, llm) and Jev's probability.
ALTER TABLE approval_decisions ADD COLUMN stage TEXT
    CHECK (stage IS NULL OR stage IN ('rule', 'jev', 'llm'));
ALTER TABLE approval_decisions ADD COLUMN jev_p REAL;
INSERT INTO schema_migrations VALUES (36,unixepoch());
COMMIT;
