-- Rows at schema 005; each expect query must return 1 at head.
INSERT INTO custom_providers (id, display_name, base_url, encrypted_key, created_at) VALUES ('f005-p', 'F005', 'https://llm.example', x'02', 1);
INSERT INTO custom_models (id, provider_id, model_id, display_label, tier_hint, created_at) VALUES ('f005-m', 'f005-p', 'm-1', 'M One', 'cheap', 1);
-- expect
SELECT wire_protocol = 'openai' AND managed_by IS NULL AND hex(encrypted_key) = '02' FROM custom_providers WHERE id = 'f005-p';
SELECT model_id = 'm-1' AND tier_hint = 'cheap' FROM custom_models WHERE id = 'f005-m';
