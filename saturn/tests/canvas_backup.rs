//! HTTP-surface tests for the canvas export/import endpoints. The import
//! *success* path is deliberately not exercised here — it calls
//! `std::process::exit` to restart, which would kill the test runner; the
//! staging/scrub/round-trip logic is unit-tested in `saturn::backup`.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use common::{body_json, make_test_cookie, test_app_with_config, WAIT_DEADLINE};
use futures::{stream, StreamExt};
use http_body_util::BodyExt;
use saturn::config::Config;
use tower::ServiceExt;

/// DB path lives in `dir`; `export_bundle` stages its scratch dir beside it,
/// so `dir` must be writable (the test pool itself stays in-memory).
fn cfg_with_db_path(dir: &std::path::Path) -> Config {
    let mut cfg = Config::default();
    cfg.database.path = dir.join("saturn.db").to_string_lossy().into_owned();
    cfg
}

#[tokio::test]
async fn export_returns_gzip_bundle_with_exact_length() {
    use std::io::Read;

    let tmp = tempfile::TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(cfg_with_db_path(tmp.path())).await;
    sqlx::raw_sql(
        "CREATE TABLE export_fixture (payload BLOB); INSERT INTO export_fixture VALUES (randomblob(262144))",
    )
    .execute(&pool)
    .await
    .unwrap();
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/canvas/export")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/gzip"
    );
    assert!(resp
        .headers()
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("attachment"));
    let expected_len: usize = resp.headers()["content-length"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    #[cfg(unix)]
    assert_eq!(tmp.path().read_dir().unwrap().count(), 0);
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
    assert_eq!(entry.path().unwrap(), std::path::Path::new("saturn.db"));
    assert!(entry.header().entry_type().is_file());
    assert!(entries.next().is_none());
}

#[tokio::test]
async fn export_requires_auth() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(cfg_with_db_path(tmp.path())).await;
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/canvas/export")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn export_build_failure_returns_error_not_gzip() {
    let tmp = tempfile::TempDir::new().unwrap();
    let not_a_directory = tmp.path().join("blocked");
    std::fs::write(&not_a_directory, b"not a directory").unwrap();
    let (app, _pool) = test_app_with_config(cfg_with_db_path(&not_a_directory)).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let response = app
        .oneshot(common::get_req("/api/v1/canvas/export", &cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(response.headers().get("content-disposition").is_none());
    assert_eq!(common::body_json(response).await["code"], "export_failed");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn dropping_export_response_releases_the_spool() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(cfg_with_db_path(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
    let spool_descriptors = || {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
            .filter(|path| path.starts_with(tmp.path()))
            .count()
    };

    let response = app
        .oneshot(common::get_req("/api/v1/canvas/export", &cookie))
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
async fn import_rejects_non_archive() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(cfg_with_db_path(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let boundary = "XBOUNDARY";
    let body = format!(
        "--{b}\r\n\
         Content-Disposition: form-data; name=\"file\"; filename=\"x.tar.gz\"\r\n\
         Content-Type: application/gzip\r\n\r\n\
         this is not a gzip archive\r\n\
         --{b}--\r\n",
        b = boundary
    );

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/canvas/import")
                .header("Cookie", &cookie)
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn restore_reports_compressed_and_expanded_limits_separately() {
    let tmp = tempfile::TempDir::new().unwrap();
    // Use stored deflate blocks to exceed the general API's 1 MB body limit.
    let archive = expanded_payload(1100 * 1024, flate2::Compression::none());
    let mut cfg = cfg_with_db_path(tmp.path());
    cfg.database.import_max_bytes = Some(archive.len());
    cfg.database.import_max_expanded_bytes = Some(2048);
    let live_db = tmp.path().join("saturn.db");
    let staged_db = tmp.path().join("saturn.db.import");
    std::fs::write(&live_db, b"live").unwrap();
    std::fs::write(&staged_db, b"last accepted import").unwrap();
    let (app, _pool) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    for (upload, expected_code) in [
        (vec![b'x'; archive.len() + 1], "archive_too_large"),
        (archive, "file_too_large"),
    ] {
        let body = multipart(&upload, FILE_CLOSE);
        let response = app.clone().oneshot(restore(&cookie, body)).await.unwrap();
        assert_error(response, StatusCode::PAYLOAD_TOO_LARGE, expected_code).await;
        assert_eq!(std::fs::read(&live_db).unwrap(), b"live");
        assert_eq!(std::fs::read(&staged_db).unwrap(), b"last accepted import");
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 2);
    }
}

const FILE_OPEN: &[u8] = b"--BOUNDARY\r\nContent-Disposition: form-data; name=\"file\"; filename=\"canvas.tar.gz\"\r\n\r\n";
const FILE_CLOSE: &[u8] = b"\r\n--BOUNDARY--\r\n";

fn restore(cookie: &str, body: Body) -> Request<Body> {
    Request::post("/api/v1/canvas/import")
        .header("cookie", cookie)
        .header("content-type", "multipart/form-data; boundary=BOUNDARY")
        .body(body)
        .unwrap()
}

fn multipart(upload: &[u8], close: &[u8]) -> Body {
    Body::from([FILE_OPEN, upload, close].concat())
}

fn chunked(chunks: Vec<Bytes>) -> Body {
    Body::from_stream(stream::iter(
        chunks.into_iter().map(Ok::<_, std::io::Error>),
    ))
}

async fn assert_error(response: Response, status: StatusCode, code: &str) {
    assert_eq!(response.status(), status);
    assert_eq!(body_json(response).await["code"], code);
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

#[tokio::test]
async fn restore_accepts_archive_limit_independent_of_stream_fragmentation() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut cfg = cfg_with_db_path(tmp.path());
    let archive = expanded_payload(4096, flate2::Compression::fast());
    cfg.database.import_max_bytes = Some(archive.len());
    cfg.database.import_max_expanded_bytes = Some(2048);
    let (app, _pool) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
    let bytes = Bytes::from([FILE_OPEN, &archive, FILE_CLOSE].concat());
    // Split at each byte of both delimiter lines; also exercise single-byte
    // frames across the whole body, including transport/header boundaries.
    let close = bytes.len() - FILE_CLOSE.len();
    let offsets = (1.."--BOUNDARY\r\n".len()).chain(close..bytes.len());
    for offset in offsets {
        let body = chunked(vec![bytes.slice(..offset), bytes.slice(offset..)]);
        let response = app.clone().oneshot(restore(&cookie, body)).await.unwrap();
        assert_error(response, StatusCode::PAYLOAD_TOO_LARGE, "file_too_large").await;
    }
    let body = chunked((0..bytes.len()).map(|i| bytes.slice(i..i + 1)).collect());
    let response = app.oneshot(restore(&cookie, body)).await.unwrap();
    assert_error(response, StatusCode::PAYLOAD_TOO_LARGE, "file_too_large").await;
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn restore_rejects_invalid_multipart_before_archive_staging() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut cfg = cfg_with_db_path(tmp.path());
    let archive = expanded_payload(4096, flate2::Compression::fast());
    cfg.database.import_max_expanded_bytes = Some(2048);
    let staged = tmp.path().join("saturn.db.import");
    std::fs::write(&staged, b"earlier restore").unwrap();
    let (app, _pool) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    for ending in [
        &b"\r\n--BOUNDARY-"[..],
        &b"\r\n--BOUNDARY\r\nContent-Disposition: form-data; name=\"extra\"\r\n\r\nevil\r\n--BOUNDARY--\r\n"[..],
    ] {
        let response = app.clone().oneshot(restore(&cookie, multipart(&archive, ending))).await.unwrap();
        assert_error(response, StatusCode::BAD_REQUEST, "multipart_error").await;
    }
    let body = Body::from_stream(stream::iter([
        Ok(Bytes::from([FILE_OPEN, &archive, FILE_CLOSE].concat())),
        Err(std::io::Error::other("interrupted request")),
    ]));
    let response = app.oneshot(restore(&cookie, body)).await.unwrap();
    assert_error(response, StatusCode::BAD_REQUEST, "multipart_error").await;
    assert_eq!(std::fs::read(staged).unwrap(), b"earlier restore");
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn restore_bounds_ready_preamble_and_headers_before_reading_archive() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(cfg_with_db_path(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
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
        let response = app
            .clone()
            .oneshot(restore(&cookie, Body::from_stream(body)))
            .await
            .unwrap();
        assert_error(
            response,
            StatusCode::PAYLOAD_TOO_LARGE,
            "multipart_too_large",
        )
        .await;
        assert!(bytes_read.load(Ordering::Relaxed) <= 128 * 1024);
    }
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn restore_limits_complete_multipart_framing_independently() {
    let tmp = tempfile::TempDir::new().unwrap();
    let upload = b"not an archive";
    let mut cfg = cfg_with_db_path(tmp.path());
    cfg.database.import_max_bytes = Some(upload.len());
    let (app, _pool) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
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
        let response = app.clone().oneshot(restore(&cookie, body)).await.unwrap();
        assert_error(response, status, code).await;
    }
}

#[tokio::test]
async fn restore_holds_its_slot_while_reading_and_releases_on_cancel_or_timeout() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(cfg_with_db_path(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
    let req = || restore(&cookie, multipart(b"not an archive", FILE_CLOSE));
    for cancel in [true, false] {
        let (mark_read, started) = tokio::sync::oneshot::channel();
        let body = stream::once(async move {
            let _ = mark_read.send(());
            Ok::<_, std::io::Error>(Bytes::from_static(FILE_OPEN))
        })
        .chain(stream::pending());
        let upload = tokio::spawn(
            app.clone()
                .oneshot(restore(&cookie, Body::from_stream(body))),
        );
        tokio::time::timeout(WAIT_DEADLINE, started)
            .await
            .unwrap()
            .unwrap();

        let response = app.clone().oneshot(req()).await.unwrap();
        assert_error(response, StatusCode::CONFLICT, "import_busy").await;
        if cancel {
            upload.abort();
            assert!(upload.await.unwrap_err().is_cancelled());
        } else {
            tokio::time::pause();
            let response = upload.await.unwrap().unwrap();
            tokio::time::resume();
            assert_error(
                response,
                StatusCode::REQUEST_TIMEOUT,
                "import_upload_timeout",
            )
            .await;
        }
        let response = app.clone().oneshot(req()).await.unwrap();
        assert_error(response, StatusCode::BAD_REQUEST, "invalid_archive").await;
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }
}
