-- Per-agent reasoning-effort override for skill-scout forks.
-- NULL = scout inherits the agent's own reasoning_effort.
ALTER TABLE agents ADD COLUMN skill_scout_reasoning_effort TEXT;
