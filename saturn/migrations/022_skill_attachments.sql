-- Per-agent skill attachments. An attachment controls only which skills
-- render in the agent's system-prompt SKILLS section — any agent may still
-- invoke any skill by name. Cascade both ways: deleting the agent or the
-- skill row removes the attachment.

CREATE TABLE IF NOT EXISTS agent_skills (
    agent_id TEXT NOT NULL,
    skill_name TEXT NOT NULL,
    attached_at INTEGER NOT NULL,
    attached_by TEXT NOT NULL CHECK (attached_by IN ('scout', 'self', 'user')),
    last_used_at INTEGER,
    use_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (agent_id, skill_name),
    FOREIGN KEY (agent_id) REFERENCES agents(id) ON DELETE CASCADE,
    FOREIGN KEY (skill_name) REFERENCES skills(name) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_agent_skills_skill ON agent_skills(skill_name);

-- Canvas-wide usage signal (any invocation path), independent of attachments.
ALTER TABLE skills ADD COLUMN last_used_at INTEGER;
