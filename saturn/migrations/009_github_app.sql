-- GitHub App installation: replaces the OAuth-App `github_connection`
-- singleton. The canvas connects by installing a GitHub App on a chosen set
-- of repositories; that installation is the universe of repos any agent can
-- reach. No access token is stored here — installation tokens are minted on
-- demand (scoped to the installed repos) and cached in process memory. The
-- only durable secret is the App private key, which lives in config/env, not
-- the database.
--
-- Singleton (`id = 1`) for now: one installation per Saturn canvas
-- (one-process-per-canvas model), mirroring the table it supersedes. The old
-- `github_connection` table is left in place but unused (a later migration may
-- drop it); existing OAuth connections require a one-time App reinstall.
CREATE TABLE IF NOT EXISTS github_installation (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    installation_id INTEGER NOT NULL,           -- GitHub App installation id
    account_login TEXT NOT NULL,                -- org/user the app is installed on
    account_type TEXT,                          -- 'User' | 'Organization'
    app_slug TEXT NOT NULL,                      -- App slug (install URL + bot identity)
    bot_login TEXT NOT NULL,                     -- "{app_slug}[bot]"
    bot_user_id INTEGER,                         -- bot account id, for commit noreply email
    repository_selection TEXT,                   -- 'all' | 'selected'
    connected_by_user_id TEXT,                   -- Saturn user who completed the install
    created_at INTEGER NOT NULL,

    FOREIGN KEY (connected_by_user_id) REFERENCES users(id)
);
