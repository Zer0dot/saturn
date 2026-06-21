-- Per-agent repo extras: repositories granted to a single agent on top of the
-- canvas pool. An agent's effective scope is `canvas_pool ∪ agent_extras`, so
-- these extend one agent's reach (e.g. to a sensitive repo) without widening
-- the canvas baseline for everyone.
--
-- A row is added only after the human user approves the agent's
-- `request_github_repo` request (an approval-gated `ask_user` callback). Rows
-- are scoped to the current installation and cleared on disconnect. `repo_id`
-- is GitHub's stable numeric id; `repo_full_name` is cached for display and the
-- system-prompt disclosure.
CREATE TABLE IF NOT EXISTS github_agent_repo (
    agent_id TEXT NOT NULL,
    repo_id INTEGER NOT NULL,
    repo_full_name TEXT NOT NULL,
    added_at INTEGER NOT NULL,

    PRIMARY KEY (agent_id, repo_id),
    FOREIGN KEY (agent_id) REFERENCES agents(id)
);

CREATE INDEX IF NOT EXISTS idx_github_agent_repo_agent
    ON github_agent_repo(agent_id);
