-- Floating alias ids left the registry; rewrite stored alias values to the
-- concrete model each alias last pointed at, everywhere model ids persist.

UPDATE agents SET model = 'claude-haiku-4-5' WHERE model = 'haiku';
UPDATE agents SET model = 'claude-sonnet-4-6' WHERE model = 'sonnet';
UPDATE agents SET model = 'claude-opus-4-8' WHERE model = 'opus';
UPDATE agents SET model = 'kimi-k2.6' WHERE model = 'kimi';

UPDATE agents SET skill_scout_model = 'claude-haiku-4-5' WHERE skill_scout_model = 'haiku';
UPDATE agents SET skill_scout_model = 'claude-sonnet-4-6' WHERE skill_scout_model = 'sonnet';
UPDATE agents SET skill_scout_model = 'claude-opus-4-8' WHERE skill_scout_model = 'opus';
UPDATE agents SET skill_scout_model = 'kimi-k2.6' WHERE skill_scout_model = 'kimi';

UPDATE skills SET model = 'claude-haiku-4-5' WHERE model = 'haiku';
UPDATE skills SET model = 'claude-sonnet-4-6' WHERE model = 'sonnet';
UPDATE skills SET model = 'claude-opus-4-8' WHERE model = 'opus';
UPDATE skills SET model = 'kimi-k2.6' WHERE model = 'kimi';

UPDATE settings SET value = 'claude-haiku-4-5'
WHERE key IN ('tier_cheap', 'tier_normal', 'tier_powerful') AND value = 'haiku';
UPDATE settings SET value = 'claude-sonnet-4-6'
WHERE key IN ('tier_cheap', 'tier_normal', 'tier_powerful') AND value = 'sonnet';
UPDATE settings SET value = 'claude-opus-4-8'
WHERE key IN ('tier_cheap', 'tier_normal', 'tier_powerful') AND value = 'opus';
UPDATE settings SET value = 'kimi-k2.6'
WHERE key IN ('tier_cheap', 'tier_normal', 'tier_powerful') AND value = 'kimi';
