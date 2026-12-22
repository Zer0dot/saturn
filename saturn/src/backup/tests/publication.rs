use super::*;

struct Paths {
    tmp: tempfile::TempDir,
    runtime: PathBuf,
    viz: PathBuf,
    runtime_target: PathBuf,
    viz_target: PathBuf,
    runtime_source: PathBuf,
    viz_source: PathBuf,
}

fn paths() -> Paths {
    let tmp = tempfile::TempDir::new().unwrap();
    let runtime = tmp.path().join("saturn.db");
    let viz = tmp.path().join("viz.db");
    Paths {
        runtime_target: PathBuf::from(import_path(runtime.to_str().unwrap())),
        viz_target: PathBuf::from(import_path(viz.to_str().unwrap())),
        runtime_source: tmp.path().join("new-runtime"),
        viz_source: tmp.path().join("new-viz"),
        runtime,
        viz,
        tmp,
    }
}

fn assert_no_rollback_copies(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(
            !name.to_string_lossy().contains(".previous-"),
            "leftover rollback copy: {name:?}"
        );
    }
}

#[test]
fn failed_second_publish_restores_prior_bundle_before_boot() {
    for (prior_runtime, prior_viz) in [(false, false), (true, true), (true, false), (false, true)] {
        let p = paths();
        std::fs::write(&p.runtime, b"live runtime").unwrap();
        std::fs::write(&p.viz, b"live positions").unwrap();
        std::fs::write(&p.runtime_source, b"rejected runtime").unwrap();
        std::fs::write(&p.viz_source, b"rejected positions").unwrap();
        if prior_runtime {
            std::fs::write(&p.runtime_target, b"accepted runtime").unwrap();
        }
        if prior_viz {
            std::fs::write(&p.viz_target, b"accepted positions").unwrap();
        }
        let mut calls = 0;
        let result = publish_imports_with(
            &p.runtime_source,
            &p.runtime_target,
            Some((&p.viz_source, p.viz_target.clone())),
            |source, target| {
                calls += 1;
                if calls == 2 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected second publication failure",
                    ));
                }
                std::fs::rename(source, target)
            },
            std::fs::File::sync_data,
        );
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(calls, 2);
        assert_eq!(std::fs::read(&p.runtime).unwrap(), b"live runtime");
        assert_eq!(std::fs::read(&p.viz).unwrap(), b"live positions");
        assert_eq!(p.runtime_target.exists(), prior_runtime);
        assert_eq!(p.viz_target.exists(), prior_viz);
        assert_eq!(
            apply_staged(p.runtime.to_str().unwrap()).unwrap(),
            prior_runtime
        );
        assert_eq!(apply_staged(p.viz.to_str().unwrap()).unwrap(), prior_viz);
        assert_eq!(
            std::fs::read(&p.runtime).unwrap(),
            if prior_runtime {
                b"accepted runtime".as_slice()
            } else {
                b"live runtime".as_slice()
            }
        );
        assert_eq!(
            std::fs::read(&p.viz).unwrap(),
            if prior_viz {
                b"accepted positions".as_slice()
            } else {
                b"live positions".as_slice()
            }
        );
        assert_no_rollback_copies(p.tmp.path());
    }
}

#[test]
fn failed_first_publish_leaves_prior_staging_untouched() {
    for prior in [false, true] {
        let p = paths();
        std::fs::write(&p.runtime_source, b"rejected runtime").unwrap();
        std::fs::write(&p.viz_source, b"rejected positions").unwrap();
        if prior {
            std::fs::write(&p.runtime_target, b"accepted runtime").unwrap();
            std::fs::write(&p.viz_target, b"accepted positions").unwrap();
        }
        let mut calls = 0;
        let result = publish_imports_with(
            &p.runtime_source,
            &p.runtime_target,
            Some((&p.viz_source, p.viz_target.clone())),
            |_, _| {
                calls += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected first publication failure",
                ))
            },
            std::fs::File::sync_data,
        );
        assert!(result.is_err());
        assert_eq!(calls, 1);
        assert_eq!(p.runtime_target.exists(), prior);
        assert_eq!(p.viz_target.exists(), prior);
        assert_eq!(apply_staged(p.runtime.to_str().unwrap()).unwrap(), prior);
        assert_eq!(apply_staged(p.viz.to_str().unwrap()).unwrap(), prior);
        if prior {
            assert_eq!(std::fs::read(p.runtime).unwrap(), b"accepted runtime");
            assert_eq!(std::fs::read(p.viz).unwrap(), b"accepted positions");
        }
        assert_no_rollback_copies(p.tmp.path());
    }
}

#[test]
fn rollback_copy_sync_failure_leaves_prior_staging_untouched() {
    let p = paths();
    let files: [(&Path, &[u8]); 4] = [
        (&p.runtime_source, b"new runtime"),
        (&p.viz_source, b"new positions"),
        (&p.runtime_target, b"prior runtime"),
        (&p.viz_target, b"prior positions"),
    ];
    for (path, bytes) in files {
        std::fs::write(path, bytes).unwrap();
    }
    let error = publish_imports_with(
        &p.runtime_source,
        &p.runtime_target,
        Some((&p.viz_source, p.viz_target.clone())),
        |_, _| panic!("staging must not publish without a usable rollback copy"),
        |copy| {
            assert_eq!(
                copy.metadata().unwrap().len(),
                b"prior runtime".len() as u64
            );
            Err(std::io::ErrorKind::StorageFull.into())
        },
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
    for (path, bytes) in files {
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
    assert_eq!(
        std::fs::read_dir(p.tmp.path()).unwrap().count(),
        files.len()
    );
}

#[test]
fn successful_publish_replaces_prior_bundle_and_removes_rollback_copy() {
    let p = paths();
    std::fs::write(&p.runtime_source, b"new runtime").unwrap();
    std::fs::write(&p.viz_source, b"new positions").unwrap();
    std::fs::write(&p.runtime_target, b"old runtime").unwrap();
    std::fs::write(&p.viz_target, b"old positions").unwrap();
    assert!(publish_imports_with(
        &p.runtime_source,
        &p.runtime_target,
        Some((&p.viz_source, p.viz_target)),
        |source, target| std::fs::rename(source, target),
        std::fs::File::sync_data,
    )
    .unwrap());
    assert!(apply_staged(p.runtime.to_str().unwrap()).unwrap());
    assert!(apply_staged(p.viz.to_str().unwrap()).unwrap());
    assert_eq!(std::fs::read(p.runtime).unwrap(), b"new runtime");
    assert_eq!(std::fs::read(p.viz).unwrap(), b"new positions");
    assert_no_rollback_copies(p.tmp.path());
}

#[tokio::test]
async fn stage_import_with_unwritable_second_destination_cannot_apply_rejected_runtime() {
    let source = tempfile::TempDir::new().unwrap();
    let db = source.path().join("saturn.db");
    let pool = seed_runtime_db(db.to_str().unwrap()).await;
    let snapshot = source.path().join("snapshot.db");
    vacuum_into(&pool, &snapshot).await.unwrap();
    pool.close().await;
    validate_runtime_db(&snapshot).await.unwrap();
    let bytes = pack_tar_gz(&[
        (snapshot.as_path(), RUNTIME_DB_MEMBER),
        (snapshot.as_path(), VIZ_DB_MEMBER),
    ])
    .unwrap();
    let dest = tempfile::TempDir::new().unwrap();
    let runtime = dest.path().join("saturn.db");
    let viz = dest.path().join("missing-parent/viz.db");
    std::fs::write(&runtime, b"live runtime").unwrap();
    let result = stage_import(
        bytes,
        runtime.to_str().unwrap(),
        Some(viz.to_str().unwrap()),
        64 * 1024 * 1024,
    )
    .await;
    assert!(
        matches!(result, Err(BackupError::Io(_))),
        "unexpected stage_import result: {result:?}"
    );
    assert!(!apply_staged(runtime.to_str().unwrap()).unwrap());
    assert_eq!(std::fs::read(runtime).unwrap(), b"live runtime");
    assert!(!apply_staged(viz.to_str().unwrap()).unwrap());
    assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 1);
}
