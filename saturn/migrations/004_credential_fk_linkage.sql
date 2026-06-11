-- Move catalog HTTP integrations onto the real `credential_id` FK.
--
-- Catalog integrations linked their credential only by the
-- `config.credential_lookup_name` name convention, leaving the
-- `integrations.credential_id` FK NULL. That left the delete-time refcount
-- cleanup dead (it keys on the FK) so deleting a catalog integration orphaned
-- its credential, and a watcher's replacement stranded its HTTP companion on
-- a stale credential. Backfill the FK from the name so resolution and refcount
-- operate on a stable id. Name-based resolution stays as a fallback, so this
-- backfill is an optimization, not a correctness prerequisite.
--
-- The migration runner (src/db/mod.rs::run_migrations) applies each file with
-- `sqlx::raw_sql` and no enclosing transaction, so wrap the body in
-- BEGIN/COMMIT to keep the multi-statement backfill atomic on a shared DB.

BEGIN;

-- Gated on `credential_id IS NULL` so rows that already carry the FK
-- (auth_kind != none, set at creation) are untouched, and on a matching
-- non-system credential existing so the FK is never set to NULL.
UPDATE integrations
SET credential_id = (
    SELECT c.id FROM credentials c
    WHERE c.name = json_extract(integrations.config, '$.credential_lookup_name')
      AND c.owner_user_id != 'system'
)
WHERE kind = 'http'
  AND credential_id IS NULL
  AND json_extract(config, '$.credential_lookup_name') IS NOT NULL
  AND EXISTS (
    SELECT 1 FROM credentials c
    WHERE c.name = json_extract(integrations.config, '$.credential_lookup_name')
      AND c.owner_user_id != 'system'
  );

CREATE INDEX IF NOT EXISTS idx_integrations_credential_id
    ON integrations(credential_id) WHERE credential_id IS NOT NULL;

COMMIT;
