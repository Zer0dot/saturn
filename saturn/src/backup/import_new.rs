//! Import a backup into a new private canvas; no archived principal becomes
//! a login and no existing canvas is restarted or changed.

use super::{import_archive, import_projection, import_stage::Stage, BackupError};
use crate::{config::Config, db};
use sqlx::{SqliteConnection, SqlitePool};
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub(crate) enum ImportError {
    #[error("another canvas is being imported")]
    Busy,
    #[error("the importing user no longer has canvas access")]
    Denied,
    #[error("the import key was already used for a different or retired canvas")]
    Conflict,
    #[error("canvas capacity was reached")]
    Limit,
    #[error(transparent)]
    Archive(#[from] BackupError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

// The supervisor and child entrypoint have the same trusted host root. Do
// not use the current canvas's workspace, upload path, or archive metadata.
// Standalone dev runtimes have no supported child startup/visibility boundary.
pub(crate) fn available(config: &Config) -> bool {
    canvas_base(config).is_some()
}

fn canvas_base(config: &Config) -> Option<PathBuf> {
    config.tools.bash.namespace_pid_file.as_ref()?;
    let base = std::env::var_os("SUPERVISOR_CANVAS_BASE")
        .filter(|base| !base.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| "/data/canvases".into());
    let mut leaves = base.strip_prefix("/data").ok()?.components().peekable();
    leaves.peek()?;
    for part in leaves {
        let Component::Normal(part) = part else {
            return None;
        };
        let part = part.to_str()?;
        if matches!(
            part,
            "state" | "uploads" | "skills" | "workspace" | "agentroot"
        ) || !part
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return None;
        }
    }
    Some(base)
}

/// Keep the admitted operation and its stage lease alive if the HTTP future
/// is dropped. Tokio and SQLite workers may still own path-addressed work;
/// releasing the lease before all of them are awaited permits scratch reuse.
pub(crate) async fn run_owned<F>(operation: F) -> Result<F::Output, tokio::task::JoinError>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(operation).await
}

pub(crate) struct Upload {
    stage: Stage,
    dir: PathBuf,
}

impl Upload {
    pub(crate) async fn start(
        config: &Config,
        pool: &SqlitePool,
    ) -> Result<Option<Self>, ImportError> {
        let Some(base) = canvas_base(config) else {
            return Ok(None);
        };
        Self::start_at(&base, pool).await.map(Some)
    }

    async fn start_at(base: &Path, pool: &SqlitePool) -> Result<Self, ImportError> {
        let stage = Stage::lock(base).map_err(|error| match error.kind() {
            io::ErrorKind::WouldBlock => ImportError::Busy,
            _ => ImportError::Io(error),
        })?;
        reconcile(&stage, pool).await?;
        let dir = stage.start()?;
        Ok(Self { stage, dir })
    }

    pub(crate) fn archive_path(&self) -> PathBuf {
        self.dir.join("bundle.tar.gz")
    }

    pub(crate) async fn finish(
        self,
        pool: &SqlitePool,
        request: Request<'_>,
    ) -> Result<Published, ImportError> {
        // For an exact retry, check receipt and current-canvas access in one
        // snapshot. Publishing a new import does the same check before commit.
        let receipt = async {
            let mut tx = pool.begin().await?;
            require_source(&mut tx, &request).await?;
            lookup_receipt(&mut tx, &request).await
        }
        .await;
        match receipt {
            Ok(None) => {}
            other => {
                if let Err(error) = self.clear(pool).await {
                    tracing::warn!(%error, "canvas import retry scratch reconciliation pending");
                }
                return Ok(other?.expect("matched receipt or error"));
            }
        }
        let (upload, extracted) = tokio::task::spawn_blocking(move || {
            let result = (|| {
                let archive = self.archive_path();
                let input = File::open(&archive)?;
                let dir = tempfile::Builder::new()
                    .prefix("source-")
                    .tempdir_in(&self.dir)?;
                let members =
                    import_archive::unpack(input, dir.path(), request.max_expanded_bytes)?;
                // The receipt uses the upload hash, not the file. Reclaim compressed
                // scratch before SQLite writes the projection on the same volume.
                std::fs::remove_file(archive)?;
                Ok::<_, BackupError>((dir, members))
            })();
            // Keep the host lock until the worker stops even if the HTTP
            // request is canceled while the blocking decompressor is active.
            (self, result)
        })
        .await
        .map_err(io::Error::other)?;
        let result = async {
            let (private_sources, extracted) = extracted?;
            let source = extracted.runtime.ok_or(BackupError::MissingRuntimeDb)?;
            let state = upload.stage.new_state()?;
            import_projection::project(
                &source,
                extracted.user.as_deref(),
                extracted.viz.as_deref(),
                &state.join(super::RUNTIME_DB_MEMBER),
                &state.join(super::VIZ_DB_MEMBER),
                pool,
            )
            .await?;
            drop(private_sources);
            upload.publish(pool, &request).await
        }
        .await;
        if let Err(error) = upload.clear(pool).await {
            // Never undo a committed publication if cleanup fails. The next
            // import or runtime boot retries the exact private journal.
            tracing::warn!(%error, "canvas import scratch reconciliation pending");
        }
        result
    }

    pub(crate) async fn clear(self, pool: &SqlitePool) -> Result<(), ImportError> {
        reconcile(&self.stage, pool).await
    }

    async fn publish(
        &self,
        pool: &SqlitePool,
        request: &Request<'_>,
    ) -> Result<Published, ImportError> {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        // The upload/validation can outlive authorization for a source child.
        // Recheck live entry and membership on the same connection as publish.
        require_source(&mut tx, request).await?;
        if let Some(created) = lookup_receipt(&mut tx, request).await? {
            return Ok(created);
        }
        let canvas = db::register_canvas_on(&mut tx, request.name, request.creator)
            .await
            .map_err(|error| match error {
                db::CreateCanvasError::Limit => ImportError::Limit,
                db::CreateCanvasError::Sqlx(error) => ImportError::Db(error),
            })?;
        sqlx::query("INSERT INTO us.canvas_import_receipts VALUES (?, ?, ?, ?, ?)")
            .bind(request.creator)
            .bind(request.key)
            .bind(request.archive_sha256)
            .bind(request.name)
            .bind(&canvas.id)
            .execute(&mut *tx)
            .await?;
        self.stage.publish(&canvas.id)?;
        tx.commit().await?;
        Ok(Published {
            canvas,
            created: true,
        })
    }
}

pub(crate) struct Request<'a> {
    pub(crate) creator: &'a str,
    pub(crate) source_canvas: &'a str,
    pub(crate) key: &'a str,
    pub(crate) name: &'a str,
    pub(crate) archive_sha256: &'a str,
    pub(crate) max_expanded_bytes: u64,
}

pub(crate) struct Published {
    pub(crate) canvas: db::Canvas,
    pub(crate) created: bool,
}

async fn require_source(
    conn: &mut SqliteConnection,
    request: &Request<'_>,
) -> Result<(), ImportError> {
    let admitted: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM us.canvases c
          WHERE c.id = ? AND (c.access = 'open' OR EXISTS (
             SELECT 1 FROM us.canvas_members m WHERE m.canvas_id = c.id AND m.user_id = ?)))",
    )
    .bind(request.source_canvas)
    .bind(request.creator)
    .fetch_one(conn)
    .await?;
    if !admitted {
        return Err(ImportError::Denied);
    }
    Ok(())
}

async fn lookup_receipt(
    conn: &mut SqliteConnection,
    request: &Request<'_>,
) -> Result<Option<Published>, ImportError> {
    let receipt: Option<(String, String, String)> = sqlx::query_as(
        "SELECT canvas_id, archive_sha256, requested_name FROM us.canvas_import_receipts
         WHERE creator_id = ? AND request_key = ?",
    )
    .bind(request.creator)
    .bind(request.key)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((id, hash, name)) = receipt else {
        return Ok(None);
    };
    if hash != request.archive_sha256 || name != request.name {
        return Err(ImportError::Conflict);
    }
    let canvas = sqlx::query_as::<_, db::Canvas>(
        "SELECT c.id, c.name, m.role, c.created_at FROM us.canvases c
          JOIN us.canvas_members m ON m.canvas_id = c.id WHERE c.id = ? AND m.user_id = ?",
    )
    .bind(id)
    .bind(request.creator)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(Some(Published {
        canvas: canvas.ok_or(ImportError::Conflict)?,
        created: false,
    }))
}

async fn reconcile(stage: &Stage, pool: &SqlitePool) -> Result<(), ImportError> {
    let witness = stage.witness()?;
    let Some(witness) = witness else {
        return Ok(stage.reconcile(None, false)?);
    };
    // An async commit may have completed even if its caller was canceled.
    // Resolve it after acquiring the identical SQLite writer lock before
    // treating an unregistered final root as orphaned.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let committed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM us.canvases WHERE id = ?1)
                 OR EXISTS (SELECT 1 FROM us.retired_canvases WHERE id = ?1)",
    )
    .bind(&witness.id)
    .fetch_one(&mut *tx)
    .await?;
    stage.reconcile(Some(witness), committed)?;
    tx.rollback().await?;
    Ok(())
}

pub async fn recover_at_boot(
    config: &Config,
    pool: &SqlitePool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let Some(base) = canvas_base(config) else {
        return Ok(());
    };
    if !base.join(".import-as-new/pending").exists() || !db::user_store::is_attached(pool).await? {
        return Ok(());
    }
    let stage = match Stage::lock(&base) {
        Ok(stage) => stage,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    reconcile(&stage, pool).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DatabaseConfig;
    use sha2::{Digest, Sha256};

    async fn attached(home: &Path, label: &str) -> (SqlitePool, DatabaseConfig) {
        let config = DatabaseConfig {
            path: home
                .join(format!("{label}-runtime.db"))
                .display()
                .to_string(),
            ..Default::default()
        };
        let store = home.join(format!("{label}-users.db"));
        let pool = db::user_store::open(&config, store.to_str(), "default")
            .await
            .unwrap();
        (pool, config)
    }

    async fn set_upload(base: &Path, pool: &SqlitePool, archive: &[u8]) -> Upload {
        let upload = Upload::start_at(base, pool).await.unwrap();
        std::fs::write(upload.archive_path(), archive).unwrap();
        upload
    }

    #[tokio::test]
    async fn real_export_import_publishes_once_and_retired_receipts_do_not_create_again() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("canvases");
        let (source, source_cfg) = attached(temp.path(), "source").await;
        let agent = db::create_agent(
            &source,
            "Archived agent",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        db::create_user(&source, "Archive-only person")
            .await
            .unwrap();
        let bundle = super::super::export_bundle_bytes(&source, &source_cfg.path, None, "default")
            .await
            .unwrap();
        let hash = hex::encode(Sha256::digest(&bundle));
        let (host, _) = attached(temp.path(), "host").await;
        let host_store = temp.path().join("host-users.db");
        sqlx::query(
            "INSERT INTO skills (name, description, source_dir, created_at, updated_at) \
             VALUES ('unclaimed', 'Host skill', 'host', 1, 1)",
        )
        .execute(&host)
        .await
        .unwrap();
        let creator = db::create_user(&host, "Importer").await.unwrap();
        let source_canvas = db::create_canvas(&host, "Current", &creator.id)
            .await
            .unwrap();
        let first = set_upload(&base, &host, &bundle).await;
        let original = db::list_canvases_for(&host, &creator.id).await.unwrap();
        assert_eq!(original.len(), 2);
        assert!(matches!(
            Upload::start_at(&base, &host).await,
            Err(ImportError::Busy)
        ));
        let req = |name| Request {
            creator: &creator.id,
            source_canvas: &source_canvas.id,
            key: "request",
            name,
            archive_sha256: &hash,
            max_expanded_bytes: 16 * 1024 * 1024,
        };
        let mut over_budget = req("Imported");
        over_budget.max_expanded_bytes = 4096;
        assert!(matches!(
            first.finish(&host, over_budget).await,
            Err(ImportError::Archive(BackupError::ExpandedTooLarge {
                cap: 4096
            }))
        ));
        assert!(!base.join(".import-as-new/pending").exists());
        assert_eq!(
            db::list_canvases_for(&host, &creator.id).await.unwrap(),
            original
        );
        let created = set_upload(&base, &host, &bundle)
            .await
            .finish(&host, req("Imported"))
            .await
            .unwrap();
        assert!(created.created);
        let id = &created.canvas.id;
        assert_ne!(id, &source_canvas.id);
        assert_eq!(created.canvas.role.as_deref(), Some("owner"));
        assert_eq!(
            db::list_canvases_for(&host, &creator.id)
                .await
                .unwrap()
                .len(),
            3
        );
        assert!(original.iter().all(|row| row != &created.canvas));
        assert!(!db::may_use_canvas(&host, id, "archive-only").await.unwrap());
        assert!(db::get_user_by_name(&host, "Archive-only person")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agents")
                .fetch_one(&host)
                .await
                .unwrap(),
            0
        );
        let runtime = db::user_store::open(
            &DatabaseConfig {
                path: base.join(id).join("state/saturn.db").display().to_string(),
                ..Default::default()
            },
            host_store.to_str(),
            id,
        )
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT created_by_canvas FROM skills WHERE name = 'unclaimed'",
            )
            .fetch_one(&host)
            .await
            .unwrap(),
            None,
            "opening an imported child must not claim an existing host skill",
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT status FROM agents WHERE id = ?")
                .bind(&agent.id)
                .fetch_one(&runtime)
                .await
                .unwrap(),
            "terminated"
        );
        // Both the unchanged request and mismatched first-use data are handled
        // without replacing an existing canvas or restoring it to use.
        let repeat = set_upload(&base, &host, &bundle)
            .await
            .finish(&host, req("Imported"))
            .await
            .unwrap();
        assert!(!repeat.created);
        assert_eq!(repeat.canvas, created.canvas);
        assert!(matches!(
            set_upload(&base, &host, &bundle)
                .await
                .finish(&host, req("Different"))
                .await,
            Err(ImportError::Conflict)
        ));
        assert!(db::retire_canvas(&host, id, &creator.id).await.unwrap());
        assert!(matches!(
            set_upload(&base, &host, &bundle)
                .await
                .finish(&host, req("Imported"))
                .await,
            Err(ImportError::Conflict)
        ));
        let attempted = set_upload(&base, &host, &bundle).await;
        assert!(db::retire_canvas(&host, &source_canvas.id, &creator.id)
            .await
            .unwrap());
        assert!(matches!(
            attempted.finish(&host, req("Imported")).await,
            Err(ImportError::Denied)
        ));
        assert_eq!(
            db::list_canvases_for(&host, &creator.id)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(base.join(id).join("state/viz.db").is_file());
        assert!(!base.join(".import-as-new/pending").exists());
    }

    #[tokio::test]
    async fn dropping_the_caller_keeps_the_stage_fenced_until_real_publication_finishes() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("canvases");
        let (source, source_config) = attached(temp.path(), "source").await;
        let bundle =
            super::super::export_bundle_bytes(&source, &source_config.path, None, "default")
                .await
                .unwrap();
        let hash = hex::encode(Sha256::digest(&bundle));
        let (host, _) = attached(temp.path(), "host").await;
        let creator = db::create_user(&host, "Importer").await.unwrap();
        let upload = set_upload(&base, &host, &bundle).await;
        let (started, at_stage) = tokio::sync::oneshot::channel();
        let (release, after_drop) = tokio::sync::oneshot::channel();
        let (finished, outcome) = tokio::sync::oneshot::channel();
        let worker_host = host.clone();
        let worker_id = creator.id.clone();
        let caller = tokio::spawn(run_owned(async move {
            started.send(()).unwrap();
            after_drop.await.unwrap();
            let result = upload
                .finish(
                    &worker_host,
                    Request {
                        creator: &worker_id,
                        source_canvas: "default",
                        key: "test",
                        name: "Imported",
                        archive_sha256: &hash,
                        max_expanded_bytes: 16 * 1024 * 1024,
                    },
                )
                .await;
            finished.send(result.map(|value| value.canvas)).unwrap();
        }));
        at_stage.await.unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert!(matches!(
            Upload::start_at(&base, &host).await,
            Err(ImportError::Busy)
        ));
        assert_eq!(
            db::list_canvases_for(&host, &creator.id)
                .await
                .unwrap()
                .len(),
            1
        );
        release.send(()).unwrap();
        let canvas = outcome.await.unwrap().unwrap();
        assert!(base.join(&canvas.id).join("state/saturn.db").is_file());
        assert_eq!(
            db::list_canvases_for(&host, &creator.id)
                .await
                .unwrap()
                .len(),
            2
        );
        assert!(!base.join(".import-as-new/pending").exists());
        Upload::start_at(&base, &host)
            .await
            .unwrap()
            .clear(&host)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn recovery_removes_only_uncommitted_import_roots() {
        for committed in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().join("canvases");
            let (host, _) = attached(temp.path(), "host").await;
            let creator = db::create_user(&host, "Importer").await.unwrap();
            let upload = Upload::start_at(&base, &host).await.unwrap();
            let state = upload.stage.new_state().unwrap();
            for member in [super::super::RUNTIME_DB_MEMBER, super::super::VIZ_DB_MEMBER] {
                std::fs::write(state.join(member), b"staged state").unwrap();
            }
            let sibling = base.join("other");
            std::fs::create_dir(&sibling).unwrap();
            let mut tx = host.begin_with("BEGIN IMMEDIATE").await.unwrap();
            let canvas = db::register_canvas_on(&mut tx, "Imported", &creator.id)
                .await
                .unwrap();
            upload.stage.publish(&canvas.id).unwrap();
            if committed {
                tx.commit().await.unwrap();
            } else {
                tx.rollback().await.unwrap();
            }
            drop(upload); // Simulates crash between atomic rename and response.
            let next = Upload::start_at(&base, &host).await.unwrap();
            assert_eq!(base.join(&canvas.id).is_dir(), committed);
            assert!(sibling.is_dir());
            next.clear(&host).await.unwrap();
        }
    }
}
