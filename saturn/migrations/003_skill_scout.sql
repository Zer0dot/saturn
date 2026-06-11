-- Skill scout — marks an ephemeral fork as a skill scout.
-- Spec: (private notes).
--
-- The scout is a Hermes-style ephemeral fork that reviews its parent's recent
-- work and may author a skill on the parent's behalf. `create_skill` is
-- otherwise denied to ephemeral forks; the tool-dispatch ephemeral gate grants
-- a narrow exception for forks with `is_skill_scout = 1` (create only — never
-- update/delete). The column is observable so scouts can be counted/audited.

ALTER TABLE agents ADD COLUMN is_skill_scout INTEGER NOT NULL DEFAULT 0;
