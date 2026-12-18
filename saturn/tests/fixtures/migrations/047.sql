INSERT INTO custom_providers (id,display_name,base_url,wire_protocol,encrypted_key,created_at) VALUES ('f047-p','Claude','https://api.anthropic.com','anthropic',x'47',1);
-- expect
SELECT managed_by IS NULL AND encrypted_key=x'47' FROM custom_providers WHERE id='f047-p';
