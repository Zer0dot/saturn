//! Local portable fixtures exercise inode/path attacks through the real API.
//! They do NOT establish managed-worker kernel isolation; that has its own gate.
mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::{req, test_app_with_config, test_config, Api, Reply};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn upload(cookie: &str, name: &str, bytes: &[u8]) -> Request<Body> {
    let boundary = "saturn-pinned-upload-boundary";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    ).into_bytes();
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let mut request = req(Method::POST, "/api/v1/files", cookie);
    request.headers_mut().insert(
        "content-type",
        format!("multipart/form-data; boundary={boundary}")
            .parse()
            .unwrap(),
    );
    *request.body_mut() = Body::from(body);
    request
}

async fn send_upload(api: &Api, name: &str, bytes: &[u8]) -> Reply {
    api.send(upload(&api.cookie, name, bytes)).await
}

async fn fixture(root: &Path) -> (Api, sqlx::SqlitePool) {
    let mut config = test_config();
    config.uploads.dir = root.to_string_lossy().into_owned();
    let (app, pool) = test_app_with_config(config).await;
    (Api::login(&app, "upload-boundary-human").await, pool)
}

/// An empty `uploads` root beside an outside file `name` holding `secret`.
fn jail(name: &str, secret: &[u8]) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("uploads");
    std::fs::create_dir(&root).unwrap();
    let outside = temp.path().join(name);
    std::fs::write(&outside, secret).unwrap();
    (temp, root, outside)
}

#[tokio::test]
async fn existing_wrong_upload_bytes_are_not_deduplicated() {
    let directory = tempfile::tempdir().unwrap();
    let (api, _pool) = fixture(directory.path()).await;
    let bytes = b"the human uploaded these bytes";
    let digest = hex::encode(Sha256::digest(bytes));
    let short = directory.path().join(format!("{}.txt", &digest[..16]));
    std::fs::write(&short, b"different existing bytes").unwrap();

    let body = send_upload(&api, "proof.txt", bytes)
        .await
        .is(StatusCode::CREATED);
    let stored = Path::new(body["path"].as_str().unwrap());
    assert_eq!(
        stored.file_name().unwrap().to_str().unwrap(),
        format!("{digest}.txt")
    );
    assert_eq!(std::fs::read(stored).unwrap(), bytes);
    assert_eq!(std::fs::read(short).unwrap(), b"different existing bytes");
    let repeated = send_upload(&api, "proof.txt", bytes)
        .await
        .is(StatusCode::CREATED);
    assert_eq!(repeated["path"], body["path"]);
}

#[tokio::test]
async fn relative_upload_root_does_not_repeat_the_directory_in_the_write_path() {
    let directory = tempfile::tempdir_in(".").unwrap();
    let relative_root = directory
        .path()
        .strip_prefix(std::env::current_dir().unwrap())
        .unwrap();
    assert!(!relative_root.is_absolute());
    let (api, _pool) = fixture(relative_root).await;
    let bytes = b"relative configured upload directory";
    let body = send_upload(&api, "relative.txt", bytes)
        .await
        .is(StatusCode::CREATED);
    let path = Path::new(body["path"].as_str().unwrap());
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    let filename = path.file_name().unwrap().to_str().unwrap();
    let download = api.get(&format!("/api/v1/files/{filename}")).await;
    assert_eq!(download.status, StatusCode::OK);
    assert_eq!(download.text.as_bytes(), bytes.as_slice());
}

#[cfg(unix)]
#[tokio::test]
async fn upload_refuses_an_outside_symlink_even_when_target_bytes_match() {
    let bytes = b"same bytes do not authorize an outside inode";
    let (_temp, root, outside) = jail("core-secret.txt", bytes);
    let digest = hex::encode(Sha256::digest(bytes));
    std::os::unix::fs::symlink(&outside, root.join(format!("{}.txt", &digest[..16]))).unwrap();
    let (api, _pool) = fixture(&root).await;

    send_upload(&api, "secret.txt", bytes)
        .await
        .is(StatusCode::FORBIDDEN);
    assert_eq!(std::fs::read(outside).unwrap(), bytes);
    assert!(!root.join(format!("{digest}.txt")).exists());
}

#[cfg(unix)]
#[tokio::test]
async fn prepared_download_rejects_a_delayed_outside_symlink_swap() {
    let (_temp, root, outside) = jail("core-secret.txt", b"core authority must never be served");
    let path = root.join("pending.txt");
    std::fs::write(&path, b"safe upload").unwrap();
    let (api, _pool) = fixture(&root).await;

    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&outside, &path).unwrap();
    let response = api.get("/api/v1/files/pending.txt").await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert!(!response.text.contains("core authority"));
}

#[cfg(unix)]
#[tokio::test]
async fn concurrent_download_swaps_never_serve_an_outside_inode() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let (_temp, root, outside) = jail("core-secret.txt", b"outside authority secret");
    let path = root.join("racing.txt");
    std::fs::write(&path, b"safe upload").unwrap();
    let (api, _pool) = fixture(&root).await;
    let running = Arc::new(AtomicBool::new(true));
    let worker_running = running.clone();
    let swapping = std::thread::spawn(move || {
        let next = root.join("next");
        while worker_running.load(Ordering::Relaxed) {
            std::os::unix::fs::symlink(&outside, &next).unwrap();
            std::fs::rename(&next, &path).unwrap();
            std::fs::write(&next, b"safe upload").unwrap();
            std::fs::rename(&next, &path).unwrap();
        }
    });
    for _ in 0..100 {
        let response = api.get("/api/v1/files/racing.txt").await;
        assert!(matches!(
            response.status,
            StatusCode::OK | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ));
        if response.status == StatusCode::OK {
            assert_eq!(response.header("content-disposition"), "attachment");
            assert_eq!(response.header("x-content-type-options"), "nosniff");
            assert_eq!(response.text.as_bytes(), b"safe upload".as_slice());
        }
    }
    running.store(false, Ordering::Relaxed);
    swapping.join().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn history_does_not_materialize_through_an_outside_symlink() {
    use base64::Engine as _;
    use genai::chat::{Binary, ChatMessage, ContentPart, MessageContent};
    let bytes = include_bytes!("fixtures/anthropic_attachments/minimal.pdf");
    let (_temp, root, outside) = jail("core-secret.pdf", bytes);
    let digest = hex::encode(Sha256::digest(bytes));
    std::os::unix::fs::symlink(&outside, root.join(format!("{}.pdf", &digest[..16]))).unwrap();
    let (api, pool) = fixture(&root).await;
    let agent = common::create_test_agent(&pool, "History boundary", None).await;
    let message = ChatMessage::user(MessageContent::from_parts(vec![ContentPart::Binary(
        Binary::from_base64(
            "application/pdf",
            base64::engine::general_purpose::STANDARD.encode(bytes),
            Some("proof.pdf".into()),
        ),
    )]));
    saturn::db::append_history_message(&pool, &agent.id, &message, None, Some("self"))
        .await
        .unwrap();

    let uri = format!("/api/v1/agents/{}/history", agent.id);
    let history = api.get(&uri).await.ok();
    assert!(history[0]["content"][0].get("Text").is_none());
    assert_eq!(history[0]["from"], "self");
    assert_eq!(std::fs::read(outside).unwrap(), bytes);
    assert!(!root.join(format!("{digest}.pdf")).exists());
}
