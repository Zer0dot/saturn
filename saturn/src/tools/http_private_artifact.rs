//! Lossless HTTP captures stay in one persistent caller's private workspace.
//! Receipts prove transport completion, not domain validity or freshness.

use crate::db;
use crate::tools::{agent_fs::with_agent_fs, protected::validate_tool_path, ToolContext};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;
const DIRECTORY: &str = ".http-private-artifacts";

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HttpResponseMode {
    #[default]
    Inline,
    PrivateArtifact,
}

pub async fn lock_policy(id: &str) -> tokio::sync::OwnedMutexGuard<()> {
    use std::sync::{Arc, Mutex, OnceLock, Weak};
    type Locks = Mutex<std::collections::HashMap<String, Weak<tokio::sync::Mutex<()>>>>;
    static LOCKS: OnceLock<Locks> = OnceLock::new();
    let lock = {
        let mut locks = LOCKS
            .get_or_init(|| Mutex::new(Default::default()))
            .lock()
            .unwrap();
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = locks.get(id).and_then(Weak::upgrade).unwrap_or_else(|| {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            locks.insert(id.to_owned(), Arc::downgrade(&lock));
            lock
        });
        lock
    };
    lock.lock_owned().await
}

pub async fn guarded_update(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    agent_id: &str,
    expected: &Value,
    title: Option<&str>,
    config: Option<&str>,
) -> Result<(), &'static str> {
    let raw: Option<String> = sqlx::query_scalar("SELECT config FROM integrations WHERE id = ?")
        .bind(integration_id)
        .fetch_optional(pool)
        .await
        .map_err(|_| "integration_update_failed")?;
    let raw = raw.ok_or("integration_unavailable")?;
    let current: Value = serde_json::from_str(&raw).map_err(|_| "invalid_response_policy")?;
    require_owner(&current, agent_id)?;
    if &current != expected {
        return Err("integration_changed_retry");
    }
    let changed = if let Some(new_config) = config {
        let value: Value =
            serde_json::from_str(new_config).map_err(|_| "invalid_response_policy")?;
        require_owner(&value, agent_id)?;
        limit(&value)?;
        value != current
    } else {
        false
    };
    let mut tx = pool
        .begin()
        .await
        .map_err(|_| "integration_update_failed")?;
    // The raw-config predicate atomically couples authorization to publication.
    let result = sqlx::query("UPDATE integrations SET title = COALESCE(?, title), config = COALESCE(?, config), updated_at = ? WHERE id = ? AND config = ?")
        .bind(title).bind(config).bind(chrono::Utc::now().timestamp()).bind(integration_id).bind(&raw)
        .execute(&mut *tx).await.map_err(|_| "integration_update_failed")?;
    if result.rows_affected() != 1 {
        return Err("integration_changed_retry");
    }
    if changed {
        sqlx::query("DELETE FROM settings WHERE key = ?")
            .bind(format!(
                "approval_communication_destination:{integration_id}"
            ))
            .execute(&mut *tx)
            .await
            .map_err(|_| "integration_update_failed")?;
    }
    tx.commit().await.map_err(|_| "integration_update_failed")
}

pub fn mode(config: &Value) -> Result<HttpResponseMode, &'static str> {
    match config.get("response_mode") {
        None => Ok(HttpResponseMode::Inline),
        Some(value) => serde_json::from_value(value.clone()).map_err(|_| "invalid_response_mode"),
    }
}

pub fn limit(config: &Value) -> Result<u64, &'static str> {
    let bytes = match config.get("max_response_bytes") {
        None => MAX_RESPONSE_BYTES,
        Some(value) => value.as_u64().ok_or("invalid_response_limit")?,
    };
    if !(1..=MAX_RESPONSE_BYTES).contains(&bytes) {
        return Err("invalid_response_limit");
    }
    Ok(bytes)
}

pub fn require_owner(config: &Value, agent_id: &str) -> Result<(), &'static str> {
    if mode(config)? == HttpResponseMode::PrivateArtifact
        && config.get("artifact_owner_id").and_then(Value::as_str) != Some(agent_id)
    {
        return Err("private_artifact_owner_required");
    }
    Ok(())
}

pub fn apply_policy(
    config: &mut Value,
    agent_id: &str,
    response_mode: Option<HttpResponseMode>,
    max_response_bytes: Option<u64>,
) -> Result<(), &'static str> {
    require_owner(config, agent_id)?;
    let new_mode = response_mode.unwrap_or(mode(config)?);
    let new_limit = max_response_bytes.unwrap_or(limit(config)?);
    if !(1..=MAX_RESPONSE_BYTES).contains(&new_limit) {
        return Err("invalid_response_limit");
    }
    config["response_mode"] = json!(new_mode);
    config["max_response_bytes"] = json!(new_limit);
    if new_mode == HttpResponseMode::PrivateArtifact {
        config["artifact_owner_id"] = json!(agent_id);
    } else if let Some(obj) = config.as_object_mut() {
        obj.remove("artifact_owner_id");
    }
    Ok(())
}

pub async fn authorized_workspace(
    ctx: &ToolContext<'_>,
    config: &Value,
) -> Result<PathBuf, &'static str> {
    require_owner(config, ctx.agent_id)?;
    if ctx.ephemeral_parent_id.is_some() || !ctx.workspace.enabled {
        return Err("private_artifact_persistent_workspace_required");
    }
    let workspace = ctx
        .workspace_dir
        .ok_or("private_artifact_workspace_required")?;
    let id =
        uuid::Uuid::parse_str(ctx.agent_id).map_err(|_| "private_artifact_workspace_required")?;
    if id.to_string() != ctx.agent_id {
        return Err("private_artifact_workspace_required");
    }
    let expected = Path::new(&ctx.workspace.root)
        .join("agents")
        .join(ctx.agent_id);
    let workspace = workspace.to_owned();
    let sandbox = ctx.sandbox.clone();
    let protected = ctx.protected_paths.clone();
    with_agent_fs(ctx.config.bash.user.as_deref(), move || {
        if std::fs::symlink_metadata(&workspace)
            .map(|m| !m.is_dir())
            .unwrap_or(true)
            || workspace.canonicalize().ok() != expected.canonicalize().ok()
            || expected.canonicalize().is_err()
        {
            return Err("private_artifact_workspace_required");
        }
        validate_tool_path(&sandbox, &protected, &workspace.join(DIRECTORY), "written")
            .map_err(|_| "private_artifact_storage_denied")?;
        Ok(workspace)
    })
    .await
    .map_err(|_| "private_artifact_storage_denied")?
}

pub async fn persist(
    ctx: &ToolContext<'_>,
    workspace: PathBuf,
    integration_id: String,
    status: u16,
    bytes: Vec<u8>,
) -> Result<Value, &'static str> {
    let pool = ctx.pool.clone();
    let agent_id = ctx.agent_id.to_string();
    let fs_user = ctx.config.bash.user.clone();
    // Keep the workspace guard held even if the calling tool future is cancelled.
    tokio::spawn(async move {
        let _guard = crate::workspace::lock_agent_workspace(&agent_id).await;
        match db::get_agent(&pool, &agent_id).await {
            Ok(Some(agent)) if agent.status != db::AgentStatus::Terminated => {}
            _ => return Err("private_artifact_agent_unavailable"),
        }
        with_agent_fs(fs_user.as_deref(), move || {
            store(&workspace, &agent_id, &integration_id, status, &bytes)
        })
        .await
        .map_err(|_| "private_artifact_storage_failed")?
        .map_err(|_| "private_artifact_storage_failed")
    })
    .await
    .map_err(|_| "private_artifact_storage_failed")?
}

#[cfg(unix)]
fn store(
    workspace: &Path,
    agent_id: &str,
    integration_id: &str,
    status: u16,
    bytes: &[u8],
) -> std::io::Result<Value> {
    use std::ffi::CString;
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::OpenOptionsExt;

    if bytes.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(std::io::Error::other("response limit"));
    }
    let root = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(workspace)?;
    let dirname = CString::new(DIRECTORY).unwrap();
    // All names below this pinned descriptor are server-generated components.
    unsafe {
        if libc::mkdirat(root.as_raw_fd(), dirname.as_ptr(), 0o700) != 0
            && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    let dir_fd = unsafe {
        libc::openat(
            root.as_raw_fd(),
            dirname.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dir_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let dir = unsafe { std::fs::File::from_raw_fd(dir_fd) };
    let meta = dir.metadata()?;
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o777 != 0o700 {
        return Err(std::io::Error::other("private directory permissions"));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let temporary = CString::new(format!(".{id}.partial")).unwrap();
    let filename = format!("{id}.response");
    let destination = CString::new(filename.as_bytes()).unwrap();
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            temporary.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        let linked = unsafe {
            libc::linkat(
                dir.as_raw_fd(),
                temporary.as_ptr(),
                dir.as_raw_fd(),
                destination.as_ptr(),
                0,
            )
        };
        if linked != 0 {
            return Err(std::io::Error::last_os_error());
        }
        dir.sync_all()?;
        Ok(())
    })();
    unsafe {
        libc::unlinkat(dir.as_raw_fd(), temporary.as_ptr(), 0);
    }
    if let Err(error) = result {
        unsafe {
            libc::unlinkat(dir.as_raw_fd(), destination.as_ptr(), 0);
        }
        return Err(error);
    }
    let digest = hex::encode(Sha256::digest(bytes));
    Ok(json!({
        "response_mode": "private_artifact",
        "status": status,
        "artifact_id": id,
        "owner_agent_id": agent_id,
        "integration_id": integration_id,
        "relative_path": format!("{DIRECTORY}/{filename}"),
        "byte_count": bytes.len(),
        "sha256": digest,
        "captured_at": chrono::Utc::now().to_rfc3339(),
        "transport_complete": true,
        "domain_validation": "required"
    }))
}

#[cfg(not(unix))]
fn store(_: &Path, _: &str, _: &str, _: u16, _: &[u8]) -> std::io::Result<Value> {
    Err(std::io::Error::other(
        "private artifacts require Unix filesystem semantics",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_owner_cannot_be_rebound() {
        let mut config = json!({});
        assert_eq!(mode(&config), Ok(HttpResponseMode::Inline));
        apply_policy(
            &mut config,
            "alice",
            Some(HttpResponseMode::PrivateArtifact),
            None,
        )
        .unwrap();
        assert_eq!(
            require_owner(&config, "bob"),
            Err("private_artifact_owner_required")
        );
        assert!(apply_policy(&mut config, "bob", Some(HttpResponseMode::Inline), None).is_err());
        assert_eq!(config["artifact_owner_id"], "alice");
        assert!(apply_policy(&mut config, "alice", None, Some(MAX_RESPONSE_BYTES + 1)).is_err());
        assert!(mode(&json!({"response_mode":"other"})).is_err());
        assert!(limit(&json!({"max_response_bytes":0})).is_err());
    }

    #[tokio::test]
    async fn stale_snapshot_publication_fails_after_private_enable() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let alice =
            crate::db::create_agent(&pool, "alice", None, None, None, None, None, None, false)
                .await
                .unwrap();
        let bob = crate::db::create_agent(&pool, "bob", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let stale = json!({"response_mode":"inline"});
        let row = crate::db::create_integration(
            &pool,
            "http",
            "http",
            "test",
            &stale.to_string(),
            true,
            "self_only",
            "agent",
            &alice.id,
        )
        .await
        .unwrap();
        let mut private = stale.clone();
        apply_policy(
            &mut private,
            &alice.id,
            Some(HttpResponseMode::PrivateArtifact),
            None,
        )
        .unwrap();
        guarded_update(
            &pool,
            &row.id,
            &alice.id,
            &stale,
            None,
            Some(&private.to_string()),
        )
        .await
        .unwrap();
        assert_eq!(
            guarded_update(
                &pool,
                &row.id,
                &bob.id,
                &stale,
                None,
                Some(&stale.to_string())
            )
            .await,
            Err("private_artifact_owner_required")
        );
        assert_eq!(
            guarded_update(
                &pool,
                &row.id,
                &alice.id,
                &stale,
                None,
                Some(&stale.to_string())
            )
            .await,
            Err("integration_changed_retry")
        );
        let stored = crate::db::get_integration(&pool, &row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.config, private);
    }

    #[cfg(unix)]
    #[test]
    fn stores_exact_wire_bytes_with_private_metadata_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let bytes = b"{\"duplicate\":1,\"duplicate\":2,\"sentinel\":\"PRIVATE_SYNTHETIC\"}\xff";
        let receipt = store(tmp.path(), "alice", "synthetic", 422, bytes).unwrap();
        assert!(!receipt.to_string().contains("PRIVATE_SYNTHETIC"));
        let path = tmp.path().join(receipt["relative_path"].as_str().unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(receipt["sha256"], hex::encode(Sha256::digest(bytes)));
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            path.parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_storage_and_workspace() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), tmp.path().join(DIRECTORY)).unwrap();
        assert!(store(tmp.path(), "alice", "test", 200, b"sentinel").is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        let link = tmp.path().join("workspace-link");
        symlink(outside.path(), &link).unwrap();
        assert!(store(&link, "alice", "test", 200, b"sentinel").is_err());
    }
}
