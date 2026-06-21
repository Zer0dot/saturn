-- Canvas repo pool: the curated subset of the GitHub App's installed
-- repositories that this canvas actually uses. Installation tokens minted for
-- agents are scoped to these repositories (by stable `repository_id`), so the
-- canvas can narrow its reach below the full installation without reinstalling
-- the App.
--
-- Semantics: NO rows = inherit the full installation (every installed repo).
-- One or more rows = restrict to exactly those repositories. There is no
-- "empty pool means zero repos" state — that is just disconnecting.
--
-- `repo_id` is GitHub's stable numeric repository id (survives renames);
-- `repo_full_name` is cached purely for display. Rows are scoped to the
-- current installation and cleared when the installation is disconnected.
CREATE TABLE IF NOT EXISTS github_repo_pool (
    repo_id INTEGER PRIMARY KEY,
    repo_full_name TEXT NOT NULL,
    added_at INTEGER NOT NULL
);
