//! HTTP-surface tests for the canvas export/import endpoints. The import
//! *success* path is deliberately not exercised here — it calls
//! `std::process::exit` to restart, which would kill the test runner; the
//! staging/scrub/round-trip logic is unit-tested in `saturn::backup`.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use bytes::Bytes;
use common::{get_req, test_app_with_config, Api, Reply, WAIT_DEADLINE};
use futures::{stream, StreamExt};
use http_body_util::BodyExt;
use saturn::config::Config;
use sqlx::SqlitePool;
use std::path::Path;
use tempfile::TempDir;
use tower::ServiceExt;

const EXPORT: &str = "/api/v1/canvas/export";
const FILE_OPEN: &[u8] = b"--BOUNDARY\r\nContent-Disposition: form-data; name=\"file\"; filename=\"canvas.tar.gz\"\r\n\r\n";
const FILE_CLOSE: &[u8] = b"\r\n--BOUNDARY--\r\n";

/// Logged-in app whose DB path is `<dir>/saturn.db` before `edit` runs;
/// `export_bundle` stages beside it, so the dir must be writable (the test
/// pool itself stays in-memory).
async fn backup_app(edit: impl FnOnce(&mut Config, &Path)) -> (TempDir, Api, SqlitePool) {
    let tmp = TempDir::new().unwrap();
    let mut cfg = Config::default();
    cfg.database.path = tmp.path().join("saturn.db").to_string_lossy().into_owned();
    edit(&mut cfg, tmp.path());
    let (app, pool) = test_app_with_config(cfg).await;
    (tmp, Api::login(&app, "u").await, pool)
}

async fn restore(api: &Api, body: Body) -> Reply {
    let request = Request::post("/api/v1/canvas/import")
        .header("cookie", &api.cookie)
        .header("content-type", "multipart/form-data; boundary=BOUNDARY")
        .body(body)
        .unwrap();
    api.send(request).await
}

fn multipart(upload: &[u8], close: &[u8]) -> Body {
    Body::from([FILE_OPEN, upload, close].concat())
}

fn chunked(chunks: Vec<Bytes>) -> Body {
    Body::from_stream(stream::iter(
        chunks.into_iter().map(Ok::<_, std::io::Error>),
    ))
}

fn expanded_payload(len: usize, compression: flate2::Compression) -> Vec<u8> {
    let mut header = tar::Header::new_gnu();
    let payload = vec![0; len];
    header.set_size(len as u64);
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), compression));
    archive
        .append_data(&mut header, "saturn.db", &payload[..])
        .unwrap();
    archive.into_inner().unwrap().finish().unwrap()
}

fn dir_entries(dir: &TempDir) -> usize {
    std::fs::read_dir(dir.path()).unwrap().count()
}

#[tokio::test]
async fn export_returns_gzip_bundle_with_exact_length() {
    use std::io::Read;

    let (tmp, api, pool) = backup_app(|_, _| {}).await;
    sqlx::raw_sql(
        "CREATE TABLE export_fixture (payload BLOB); INSERT INTO export_fixture VALUES (randomblob(262144))",
    )
    .execute(&pool)
    .await
    .unwrap();

    let resp = api
        .app
        .clone()
        .oneshot(get_req(EXPORT, &api.cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let headers = resp.headers();
    assert_eq!(headers["content-type"], "application/gzip");
    let disposition = headers["content-disposition"].to_str().unwrap();
    assert!(disposition.contains("attachment"));
    let expected_len: usize = headers["content-length"].to_str().unwrap().parse().unwrap();
    #[cfg(unix)]
    assert_eq!(dir_entries(&tmp), 0);
    let mut stream = resp.into_body();
    let first = stream.frame().await.unwrap().unwrap().into_data().unwrap();
    assert!(first.len() < expected_len);
    let rest = stream.collect().await.unwrap().to_bytes();
    assert_eq!(first.len() + rest.len(), expected_len);
    let mut tar = Vec::new();
    flate2::read::GzDecoder::new(first.as_ref().chain(rest.as_ref()))
        .read_to_end(&mut tar)
        .unwrap();
    let mut archive = tar::Archive::new(tar.as_slice());
    let mut entries = archive.entries().unwrap();
    let entry = entries.next().unwrap().unwrap();
    assert_eq!(entry.path().unwrap(), Path::new("saturn.db"));
    assert!(entry.header().entry_type().is_file());
    assert!(entries.next().is_none());
}

#[tokio::test]
async fn export_requires_auth() {
    let (_tmp, api, _) = backup_app(|_, _| {}).await;
    Api::anon(&api.app)
        .get(EXPORT)
        .await
        .is(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn export_build_failure_returns_error_not_gzip() {
    let (_tmp, api, _) = backup_app(|cfg, dir| {
        let not_a_directory = dir.join("blocked");
        std::fs::write(&not_a_directory, b"not a directory").unwrap();
        let db = not_a_directory.join("saturn.db");
        cfg.database.path = db.to_string_lossy().into_owned();
    })
    .await;

    let reply = api.get(EXPORT).await;
    assert!(reply.headers.get("content-disposition").is_none());
    reply.code(StatusCode::INTERNAL_SERVER_ERROR, "export_failed");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn dropping_export_response_releases_the_spool() {
    let (tmp, api, _) = backup_app(|_, _| {}).await;
    let spool_descriptors = || {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
            .filter(|path| path.starts_with(tmp.path()))
            .count()
    };

    let response = api
        .app
        .clone()
        .oneshot(get_req(EXPORT, &api.cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    assert!(body.frame().await.unwrap().unwrap().is_data());
    assert_eq!(spool_descriptors(), 1);
    drop(body);
    assert_eq!(spool_descriptors(), 0);
}

#[tokio::test]
async fn restore_reports_compressed_and_expanded_limits_separately() {
    // Stored deflate blocks exceed the general API's 1 MB body limit.
    let archive = expanded_payload(1100 * 1024, flate2::Compression::none());
    let (tmp, api, _) = backup_app(|cfg, _| {
        cfg.database.import_max_bytes = Some(archive.len());
        cfg.database.import_max_expanded_bytes = Some(2048);
    })
    .await;
    let live_db = tmp.path().join("saturn.db");
    let staged_db = tmp.path().join("saturn.db.import");
    std::fs::write(&live_db, b"live").unwrap();
    std::fs::write(&staged_db, b"last accepted import").unwrap();

    for (upload, expected_code) in [
        (vec![b'x'; archive.len() + 1], "archive_too_large"),
        (archive, "file_too_large"),
    ] {
        restore(&api, multipart(&upload, FILE_CLOSE))
            .await
            .code(StatusCode::PAYLOAD_TOO_LARGE, expected_code);
        assert_eq!(std::fs::read(&live_db).unwrap(), b"live");
        assert_eq!(std::fs::read(&staged_db).unwrap(), b"last accepted import");
        assert_eq!(dir_entries(&tmp), 2);
    }
}

#[tokio::test]
async fn restore_accepts_archive_limit_independent_of_stream_fragmentation() {
    let archive = expanded_payload(4096, flate2::Compression::fast());
    let (tmp, api, _) = backup_app(|cfg, _| {
        cfg.database.import_max_bytes = Some(archive.len());
        cfg.database.import_max_expanded_bytes = Some(2048);
    })
    .await;
    let bytes = Bytes::from([FILE_OPEN, &archive, FILE_CLOSE].concat());
    // Split at each byte of both delimiter lines; also exercise single-byte
    // frames across the whole body, including transport/header boundaries.
    let close = bytes.len() - FILE_CLOSE.len();
    let offsets = (1.."--BOUNDARY\r\n".len()).chain(close..bytes.len());
    let splits = offsets.map(|offset| vec![bytes.slice(..offset), bytes.slice(offset..)]);
    let single_bytes = (0..bytes.len()).map(|i| bytes.slice(i..i + 1)).collect();
    for chunks in splits.chain([single_bytes]) {
        restore(&api, chunked(chunks))
            .await
            .code(StatusCode::PAYLOAD_TOO_LARGE, "file_too_large");
    }
    assert_eq!(dir_entries(&tmp), 0);
}

#[tokio::test]
async fn restore_rejects_invalid_multipart_before_archive_staging() {
    let archive = expanded_payload(4096, flate2::Compression::fast());
    let (tmp, api, _) = backup_app(|cfg, _| {
        cfg.database.import_max_expanded_bytes = Some(2048);
    })
    .await;
    let staged = tmp.path().join("saturn.db.import");
    std::fs::write(&staged, b"earlier restore").unwrap();

    let interrupted = Body::from_stream(stream::iter([
        Ok(Bytes::from([FILE_OPEN, &archive, FILE_CLOSE].concat())),
        Err(std::io::Error::other("interrupted request")),
    ]));
    for body in [
        multipart(&archive, b"\r\n--BOUNDARY-"),
        multipart(
            &archive,
            b"\r\n--BOUNDARY\r\nContent-Disposition: form-data; name=\"extra\"\r\n\r\nevil\r\n--BOUNDARY--\r\n",
        ),
        interrupted,
    ] {
        restore(&api, body)
            .await
            .code(StatusCode::BAD_REQUEST, "multipart_error");
    }
    assert_eq!(std::fs::read(staged).unwrap(), b"earlier restore");
    assert_eq!(dir_entries(&tmp), 1);
}

#[tokio::test]
async fn restore_bounds_ready_preamble_and_headers_before_reading_archive() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let (tmp, api, _) = backup_app(|_, _| {}).await;
    for prefix in [&b""[..], &b"--BOUNDARY\r\nX-Padding: "[..]] {
        let bytes_read = Arc::new(AtomicUsize::new(0));
        let read_count = bytes_read.clone();
        let junk = Bytes::from_static(&[b'x'; 4096]);
        let body = stream::iter([Ok(Bytes::copy_from_slice(prefix))]).chain(stream::iter(
            (0..1024).map(move |_| {
                read_count.fetch_add(junk.len(), Ordering::Relaxed);
                Ok::<_, std::io::Error>(junk.clone())
            }),
        ));
        restore(&api, Body::from_stream(body))
            .await
            .code(StatusCode::PAYLOAD_TOO_LARGE, "multipart_too_large");
        assert!(bytes_read.load(Ordering::Relaxed) <= 128 * 1024);
    }
    assert_eq!(dir_entries(&tmp), 0);
}

#[tokio::test]
async fn restore_limits_complete_multipart_framing_independently() {
    let upload = b"not an archive";
    let (_tmp, api, _) = backup_app(|cfg, _| {
        cfg.database.import_max_bytes = Some(upload.len());
    })
    .await;
    let padding = 16 * 1024 - FILE_OPEN.len() - FILE_CLOSE.len();
    for (len, status, code) in [
        (padding, StatusCode::BAD_REQUEST, "invalid_archive"),
        (
            padding + 1,
            StatusCode::PAYLOAD_TOO_LARGE,
            "multipart_too_large",
        ),
    ] {
        let body = chunked(vec![
            Bytes::from([FILE_OPEN, upload, FILE_CLOSE].concat()),
            Bytes::from(vec![b'x'; len]),
        ]);
        restore(&api, body).await.code(status, code);
    }
}

#[tokio::test]
async fn restore_holds_its_slot_while_reading_and_releases_on_cancel_or_timeout() {
    let (tmp, api, _) = backup_app(|_, _| {}).await;
    let not_an_archive = || multipart(b"not an archive", FILE_CLOSE);
    for cancel in [true, false] {
        let (mark_read, started) = tokio::sync::oneshot::channel();
        let body = stream::once(async move {
            let _ = mark_read.send(());
            Ok::<_, std::io::Error>(Bytes::from_static(FILE_OPEN))
        })
        .chain(stream::pending());
        let held = api.clone();
        let upload = tokio::spawn(async move { restore(&held, Body::from_stream(body)).await });
        tokio::time::timeout(WAIT_DEADLINE, started)
            .await
            .unwrap()
            .unwrap();

        restore(&api, not_an_archive())
            .await
            .code(StatusCode::CONFLICT, "import_busy");
        if cancel {
            upload.abort();
            assert!(upload.await.is_err_and(|e| e.is_cancelled()));
        } else {
            tokio::time::pause();
            let reply = upload.await.unwrap();
            tokio::time::resume();
            reply.code(StatusCode::REQUEST_TIMEOUT, "import_upload_timeout");
        }
        restore(&api, not_an_archive())
            .await
            .code(StatusCode::BAD_REQUEST, "invalid_archive");
        assert_eq!(dir_entries(&tmp), 0);
    }
}
