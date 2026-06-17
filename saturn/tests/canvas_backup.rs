//! HTTP-surface tests for the canvas export/import endpoints. The import
//! *success* path is deliberately not exercised here — it calls
//! `std::process::exit` to restart, which would kill the test runner; the
//! staging/scrub/round-trip logic is unit-tested in `saturn::backup`.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{make_test_cookie, test_app_with_config};
use http_body_util::BodyExt;
use saturn::config::Config;
use tower::ServiceExt;

/// A config whose DB path lives in `dir` — `export_bundle` creates its scratch
/// directory beside this path, so it must be writable. (The test pool itself is
/// in-memory; only the path is used for scratch placement.)
fn cfg_with_db_path(dir: &std::path::Path) -> Config {
    let mut cfg = Config::default();
    cfg.database.path = dir.join("saturn.db").to_string_lossy().into_owned();
    cfg
}

#[tokio::test]
async fn export_returns_gzip_bundle() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(cfg_with_db_path(tmp.path())).await;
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
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    // gzip magic bytes.
    assert!(body.len() > 2 && body[0] == 0x1f && body[1] == 0x8b);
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
