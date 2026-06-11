//! Workspace-directory helpers.
//!
//! When Saturn runs as root inside a container (so bash can `runuser` down to an
//! unprivileged `agent` user), directories created by the Saturn process are
//! owned by root by default. The bash tool then can't write into them — agents
//! hit things like "fatal: could not add worktree" or "permission denied"
//! running npm/git in their own workspace.
//!
//! Every call site that creates a directory the agent user needs to own
//! should go through [`ensure_agent_owned_dir`]. If `bash_user` is `None`
//! (non-container dev), we skip the chown and leave ownership unchanged.

use std::path::Path;

/// Create `path` (idempotent) and chown it recursively to `bash_user` if set.
///
/// Shelling out to `chown -R` matches the pattern used in the Dockerfile and
/// avoids pulling in a Unix-users crate just for UID lookup.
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
