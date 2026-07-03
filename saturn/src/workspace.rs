//! Workspace-directory helpers. Saturn often runs as root in a container
//! (bash `runuser`s down to `agent`), so directories it creates default to
//! root-owned — the bash tool can't write into them, causing "permission
//! denied"/"could not add worktree" errors. Call [`ensure_agent_owned_dir`]
//! for any dir the agent user must own; skips the chown when `bash_user` is
//! `None` (non-container dev).

use std::path::Path;

/// Creates `path` (idempotent); chown -R to `bash_user` via shell, no UID-lookup crate.
pub fn ensure_agent_owned_dir(path: &Path, bash_user: Option<&str>) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;

    if let Some(user) = bash_user {
        let spec = format!("{}:{}", user, user);
        let status = std::process::Command::new("chown")
            .arg("-R")
            .arg(&spec)
            .arg(path)
            .status()?;
        if !status.success() {
            tracing::warn!(
                path = %path.display(),
                user = user,
                "chown for agent workspace dir failed (exit {:?}); git/npm may hit permission errors",
                status.code()
            );
        }
    }

    Ok(())
}
