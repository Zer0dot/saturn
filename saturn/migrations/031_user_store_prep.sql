-- Multi-canvas P2: prepare the canvas database for the host-level user store.
--
-- Identity, provider credentials and the skills catalog move to a separate
-- SQLite file attached as `us` (see src/db/user_store.rs). SQLite cannot
-- enforce a foreign key across databases, so the two canvas tables that
-- reference moving tables are rebuilt without that key, and system-owned
-- credentials (BYOK provider keys, web-search keys) split out of `credentials`
-- into `user_credentials`, which moves with the rest. A runtime with no user
-- store attached keeps every table here and behaves as before.
PRAGMA foreign_keys = OFF;
BEGIN;

CREATE TABLE user_credentials (
    id TEXT PRIMARY KEY,
    owner_user_id TEXT NOT NULL,
    name TEXT NOT NULL,
    encrypted_value BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE(owner_user_id, name)
);
INSERT INTO user_credentials (id, owner_user_id, name, encrypted_value, created_at)
    SELECT id, owner_user_id, name, encrypted_value, created_at
    FROM credentials WHERE owner_user_id = 'system';

-- credentials: same shape, no FK to users. `integrations.credential_id`
-- keeps resolving by table name across the rebuild.
CREATE TABLE credentials_p2 (
    id TEXT PRIMARY KEY,
    owner_user_id TEXT NOT NULL,
    name TEXT NOT NULL,
    encrypted_value BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE(owner_user_id, name)
);
INSERT INTO credentials_p2 (id, owner_user_id, name, encrypted_value, created_at)
    SELECT id, owner_user_id, name, encrypted_value, created_at
    FROM credentials WHERE owner_user_id != 'system';
DROP TABLE credentials;
ALTER TABLE credentials_p2 RENAME TO credentials;
CREATE INDEX idx_credentials_owner ON credentials(owner_user_id);

-- agent_skills: same shape, no FK to skills. Attachments to a skill that no
-- longer exists are ignored on read and removed when the skill is deleted.
CREATE TABLE agent_skills_p2 (
    agent_id TEXT NOT NULL,
    skill_name TEXT NOT NULL,
    attached_at INTEGER NOT NULL,
    attached_by TEXT NOT NULL CHECK (attached_by IN ('scout', 'self', 'user')),
    last_used_at INTEGER,
    use_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (agent_id, skill_name),
    FOREIGN KEY (agent_id) REFERENCES agents(id) ON DELETE CASCADE
);
INSERT INTO agent_skills_p2 (agent_id, skill_name, attached_at, attached_by, last_used_at, use_count)
    SELECT agent_id, skill_name, attached_at, attached_by, last_used_at, use_count
    FROM agent_skills;
DROP TABLE agent_skills;
ALTER TABLE agent_skills_p2 RENAME TO agent_skills;
CREATE INDEX idx_agent_skills_skill ON agent_skills(skill_name);

-- Permanent id of the canvas that created the skill; NULL = this canvas
-- (pre-P2 row, stamped when the catalog is adopted into the user store).
ALTER TABLE skills ADD COLUMN created_by_canvas TEXT;

COMMIT;
PRAGMA foreign_keys = ON;
