-- Skill system Phase 1 — storage + REST scaffolding.
-- Spec: (private notes).
--
-- `skills` table is a DB *index* over the filesystem source-of-truth in
-- `{config.skills.dir}/<name>/`. SKILL.md bodies live on disk; this table
-- only carries metadata used for fast list/browse and the system-prompt
-- Level 1 disclosure. Server-side mutations write disk first, then the row.
-- Startup `reindex_skills()` reconciles drift (operator-edited files, etc.).
--
-- Owner attribution: `created_by_agent_id` survives the owner's termination
-- (orphan rule A — terminated owner's skills become editable by any agent
-- via the API/tool ACL check, but the audit trail stays intact). FK uses
-- ON DELETE SET NULL so deleting an agent row doesn't drop the skill.

CREATE TABLE IF NOT EXISTS skills (
    name TEXT PRIMARY KEY,
    description TEXT NOT NULL,
    when_to_use TEXT,
    argument_hint TEXT,
    allowed_tools_json TEXT,                            -- JSON array of tool names
    source_dir TEXT NOT NULL,                           -- relative to config.skills.dir
    disable_model_invocation INTEGER NOT NULL DEFAULT 0,
    user_invocable INTEGER NOT NULL DEFAULT 1,
    model TEXT,                                         -- frontmatter model override
    effort TEXT,                                        -- low|medium|high|xhigh|max
    created_by_agent_id TEXT,                           -- nullable: operator-imported skills have NULL
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (created_by_agent_id) REFERENCES agents(id) ON DELETE SET NULL
);
CREATE INDEX IF NOT EXISTS idx_skills_updated_at ON skills(updated_at);
CREATE INDEX IF NOT EXISTS idx_skills_created_by ON skills(created_by_agent_id);

-- Per-agent override for the skill-scout model. Falls back to
-- config.skills.scout.default_model when NULL. Tier alias or namespaced
-- genai string — same value space as agents.model.
ALTER TABLE agents ADD COLUMN skill_scout_model TEXT;
