-- Per-agent reasoning effort override.
--
-- NULL = inherit the global `default_reasoning_effort` setting. An explicit
-- value (`off`/`low`/`medium`/`high`) overrides the global default for this
-- agent. Resolved at dispatch and passed to genai as the reasoning effort;
-- genai no-ops it for models that can't reason.

ALTER TABLE agents ADD COLUMN reasoning_effort TEXT;
