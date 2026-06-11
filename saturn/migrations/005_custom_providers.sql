-- Custom LLM providers: end-user-defined, OpenAI-compatible providers
-- (OpenCode Zen, OpenRouter, Together, …) registered at runtime via the
-- /api/v1/custom-providers API and hot-reloaded into the genai resolver.
--
-- The encrypted API key lives directly on the provider row (ChaCha20-Poly1305,
-- the same `credentials::encrypt` scheme as the `credentials` table). It is
-- 1:1 with the provider and not refcounted, so a direct column is simpler than
-- a shared `credentials` FK and cascades cleanly when the provider is deleted —
-- and avoids colliding with `load_system_provider_keys`, which scans every
-- system-owned `credentials` row.
--
-- The migration runner (src/db/mod.rs::run_migrations) applies each file with
-- `sqlx::raw_sql` and no enclosing transaction, so wrap the body in
-- BEGIN/COMMIT to keep the multi-statement DDL atomic on a shared DB.

BEGIN;

CREATE TABLE IF NOT EXISTS custom_providers (
    id            TEXT PRIMARY KEY,
    display_name  TEXT NOT NULL,
    base_url      TEXT NOT NULL,
    -- genai adapter namespace the provider speaks ('openai' for OpenAI-compat
    -- /chat/completions; 'anthropic'/'gemini'/'openai_resp' for native).
    wire_protocol TEXT NOT NULL DEFAULT 'openai',
    -- ChaCha20-Poly1305 blob (nonce-prefixed), or NULL for a keyless provider.
    encrypted_key BLOB,
    created_at    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS custom_models (
    id            TEXT PRIMARY KEY,
    provider_id   TEXT NOT NULL,
    -- Wire model id sent to the provider, e.g. "gpt-5.5".
    model_id      TEXT NOT NULL,
    display_label TEXT NOT NULL,
    -- UI grouping hint only ('cheap'|'normal'|'powerful'); not the [tiers] system.
    tier_hint     TEXT,
    created_at    INTEGER NOT NULL,
    UNIQUE(provider_id, model_id),
    FOREIGN KEY (provider_id) REFERENCES custom_providers(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_custom_models_provider_id ON custom_models(provider_id);

COMMIT;
