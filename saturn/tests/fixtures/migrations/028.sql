-- Rows at schema 028; each expect query must return 1 at head.
INSERT INTO claude_auth (id, encrypted_refresh, plan, expires_at, generation, updated_at) VALUES (1, x'28', 'max', 99, 'g1', 1);
INSERT INTO custom_providers (id,display_name,base_url,wire_protocol,encrypted_key,created_at,managed_by) VALUES ('f028-p','Claude','https://api.anthropic.com','anthropic',x'28',1,'claude');
INSERT INTO custom_models (id,provider_id,model_id,display_label,created_at) VALUES ('f028-m','f028-p','claude-test','Test',1);
INSERT INTO settings (key,value) VALUES ('claude_login_model_limits','{}');
-- expect
SELECT COUNT(*) = 0 FROM sqlite_master WHERE name = 'claude_auth';
SELECT COUNT(*) = 0 FROM custom_providers WHERE id='f028-p';
SELECT COUNT(*) = 0 FROM custom_models WHERE id='f028-m';
SELECT COUNT(*) = 0 FROM settings WHERE key='claude_login_model_limits';
SELECT COUNT(*) = 1 FROM retired_model_names WHERE name='anthropic::claude-test';
