use super::*;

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
        let tmp = tempfile::TempDir::new().unwrap();
        let runtime = tmp.path().join("saturn.db");
        let viz = tmp.path().join("viz.db");
        let runtime_target = PathBuf::from(import_path(runtime.to_str().unwrap()));
        let viz_target = PathBuf::from(import_path(viz.to_str().unwrap()));
        let runtime_source = tmp.path().join("new-runtime");
        let viz_source = tmp.path().join("new-viz");
        std::fs::write(&runtime, b"live runtime").unwrap();
        std::fs::write(&viz, b"live positions").unwrap();
        std::fs::write(&runtime_source, b"rejected runtime").unwrap();
        std::fs::write(&viz_source, b"rejected positions").unwrap();
        if prior_runtime {
            std::fs::write(&runtime_target, b"accepted runtime").unwrap();
        }
        if prior_viz {
            std::fs::write(&viz_target, b"accepted positions").unwrap();
        }
        let mut calls = 0;
        let result = publish_imports_with(
            &runtime_source,
            &runtime_target,
            Some((&viz_source, viz_target.clone())),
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
        assert_eq!(std::fs::read(&runtime).unwrap(), b"live runtime");
        assert_eq!(std::fs::read(&viz).unwrap(), b"live positions");
        assert_eq!(runtime_target.exists(), prior_runtime);
        assert_eq!(viz_target.exists(), prior_viz);
        assert_eq!(
            apply_staged(runtime.to_str().unwrap()).unwrap(),
            prior_runtime
        );
        assert_eq!(apply_staged(viz.to_str().unwrap()).unwrap(), prior_viz);
        assert_eq!(
            std::fs::read(&runtime).unwrap(),
            if prior_runtime {
                b"accepted runtime".as_slice()
            } else {
                b"live runtime".as_slice()
            }
        );
        assert_eq!(
            std::fs::read(&viz).unwrap(),
            if prior_viz {
                b"accepted positions".as_slice()
            } else {
                b"live positions".as_slice()
            }
        );
        assert_no_rollback_copies(tmp.path());
    }
}

#[test]
fn failed_first_publish_leaves_prior_staging_untouched() {
    for prior in [false, true] {
        let tmp = tempfile::TempDir::new().unwrap();
        let runtime = tmp.path().join("saturn.db");
        let viz = tmp.path().join("viz.db");
        let runtime_target = PathBuf::from(import_path(runtime.to_str().unwrap()));
        let viz_target = PathBuf::from(import_path(viz.to_str().unwrap()));
        let runtime_source = tmp.path().join("new-runtime");
        let viz_source = tmp.path().join("new-viz");
        std::fs::write(&runtime_source, b"rejected runtime").unwrap();
        std::fs::write(&viz_source, b"rejected positions").unwrap();
        if prior {
            std::fs::write(&runtime_target, b"accepted runtime").unwrap();
            std::fs::write(&viz_target, b"accepted positions").unwrap();
        }
        let mut calls = 0;
        let result = publish_imports_with(
            &runtime_source,
            &runtime_target,
            Some((&viz_source, viz_target.clone())),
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
        assert_eq!(runtime_target.exists(), prior);
        assert_eq!(viz_target.exists(), prior);
        assert_eq!(apply_staged(runtime.to_str().unwrap()).unwrap(), prior);
        assert_eq!(apply_staged(viz.to_str().unwrap()).unwrap(), prior);
        if prior {
            assert_eq!(std::fs::read(runtime).unwrap(), b"accepted runtime");
            assert_eq!(std::fs::read(viz).unwrap(), b"accepted positions");
        }
        assert_no_rollback_copies(tmp.path());
    }
}

#[test]
fn rollback_copy_sync_failure_leaves_prior_staging_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime_source = tmp.path().join("runtime.new");
    let viz_source = tmp.path().join("viz.new");
    let runtime_target = tmp.path().join("runtime.import");
    let viz_target = tmp.path().join("viz.import");
    let files: [(&Path, &[u8]); 4] = [
        (&runtime_source, b"new runtime"),
        (&viz_source, b"new positions"),
        (&runtime_target, b"prior runtime"),
        (&viz_target, b"prior positions"),
    ];
    for (path, bytes) in files {
        std::fs::write(path, bytes).unwrap();
    }
    let error = publish_imports_with(
        &runtime_source,
        &runtime_target,
        Some((&viz_source, viz_target.clone())),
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
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), files.len());
}

#[test]
fn successful_publish_replaces_prior_bundle_and_removes_rollback_copy() {
    let tmp = tempfile::TempDir::new().unwrap();
    let runtime = tmp.path().join("saturn.db");
    let viz = tmp.path().join("viz.db");
    let runtime_target = PathBuf::from(import_path(runtime.to_str().unwrap()));
    let viz_target = PathBuf::from(import_path(viz.to_str().unwrap()));
    let runtime_source = tmp.path().join("new-runtime");
    let viz_source = tmp.path().join("new-viz");
    std::fs::write(&runtime_source, b"new runtime").unwrap();
    std::fs::write(&viz_source, b"new positions").unwrap();
    std::fs::write(&runtime_target, b"old runtime").unwrap();
    std::fs::write(&viz_target, b"old positions").unwrap();
    assert!(publish_imports_with(
        &runtime_source,
        &runtime_target,
        Some((&viz_source, viz_target)),
        |source, target| std::fs::rename(source, target),
        std::fs::File::sync_data,
    )
    .unwrap());
    assert!(apply_staged(runtime.to_str().unwrap()).unwrap());
    assert!(apply_staged(viz.to_str().unwrap()).unwrap());
    assert_eq!(std::fs::read(runtime).unwrap(), b"new runtime");
    assert_eq!(std::fs::read(viz).unwrap(), b"new positions");
    assert_no_rollback_copies(tmp.path());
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
    let db_bytes = std::fs::read(&snapshot).unwrap();
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tarball = tar::Builder::new(encoder);
    for name in [RUNTIME_DB_MEMBER, VIZ_DB_MEMBER] {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(db_bytes.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        tarball
            .append_data(&mut header, name, db_bytes.as_slice())
            .unwrap();
    }
    let bytes = tarball.into_inner().unwrap().finish().unwrap();
    let decoder = flate2::read::GzDecoder::new(bytes.as_slice());
    let mut archive = tar::Archive::new(decoder);
    let mut entries = archive.entries().unwrap();
    for name in [RUNTIME_DB_MEMBER, VIZ_DB_MEMBER] {
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().as_ref(), Path::new(name));
        assert_eq!(entry.size(), db_bytes.len() as u64);
        let mut payload = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut payload).unwrap();
        assert_eq!(payload, db_bytes);
    }
    assert!(entries.next().is_none());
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
