//! Fixtures shared by the media routing tests.

use super::super::resolve_attachment;
use super::*;
use crate::prefix::media::Blobs;
use base64::Engine as _;
pub(super) use genai::chat::MessageContent;
use std::path::{Path, PathBuf};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub(super) const PNG: &[u8] =
    include_bytes!("../../../../tests/fixtures/deepseek_image/one_pixel.png");
pub(super) const PDF: &[u8] =
    include_bytes!("../../../../tests/fixtures/anthropic_attachments/minimal.pdf");
pub(super) const STATIC_GIF: &[u8] = include_bytes!("../../../../tests/fixtures/media/static.gif");
pub(super) const ANIMATED_GIF: &[u8] =
    include_bytes!("../../../../tests/fixtures/media/animated.gif");
pub(super) const STATIC_WEBP: &[u8] =
    include_bytes!("../../../../tests/fixtures/media/static.webp");
pub(super) const ANIMATED_WEBP: &[u8] =
    include_bytes!("../../../../tests/fixtures/media/animated.webp");
pub(super) const STATIC_PNG: &[u8] = include_bytes!("../../../../tests/fixtures/media/static.png");
pub(super) const ANIMATED_PNG: &[u8] =
    include_bytes!("../../../../tests/fixtures/media/animated.png");

pub(super) fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub(super) fn binary(mime: &str, bytes: &[u8], name: Option<&str>) -> ContentPart {
    let name = name.map(str::to_string);
    ContentPart::Binary(genai::chat::Binary::from_base64(mime, b64(bytes), name))
}

/// `bytes` written to `dir/name`.
pub(super) fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

/// `bytes` written to `dir/name`, as the canonical path a tool reports.
pub(super) fn source_file(dir: &Path, name: &str, bytes: &[u8]) -> String {
    let path = write(dir, name, bytes);
    std::fs::canonicalize(path)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

pub(super) fn attach(path: &Path) -> Vec<ContentPart> {
    resolve_attachment(&path.to_string_lossy()).unwrap()
}

/// The row of a message that holds `parts`.
pub(super) fn row<'m>(
    parts: Vec<ContentPart>,
    model: impl Into<MediaTarget<'m>>,
    uploads: &str,
    sources: &[String],
) -> ChatMessage {
    let parts = row_of_media(parts, model, uploads, sources);
    ChatMessage::user(MessageContent::from_parts(parts))
}

/// What a request carries for a `row` that holds its own bytes.
pub(super) fn sent(row: &ChatMessage) -> ChatMessage {
    let mut sent = row.clone();
    Blobs::default().attach(&mut sent);
    sent
}

/// What a request to `model` carries for `parts`.
pub(super) fn prepared<'m>(
    parts: Vec<ContentPart>,
    model: impl Into<MediaTarget<'m>>,
    uploads: &str,
    sources: &[String],
) -> Vec<ContentPart> {
    sent(&row(parts, model, uploads, sources))
        .content
        .into_parts()
}

/// The request message of a user turn that attaches `path`.
pub(super) fn outgoing<'m>(
    path: &Path,
    model: impl Into<MediaTarget<'m>>,
    uploads: &Path,
) -> ChatMessage {
    sent(&row(attach(path), model, uploads.to_str().unwrap(), &[]))
}

/// A legacy history row embedding `bytes` as `name`, normalized for `model`:
/// the replacement count and the replayed message.
pub(super) fn replay(
    model: &str,
    mime: &str,
    bytes: &[u8],
    name: &str,
    uploads: &Path,
) -> (usize, ChatMessage) {
    let part = binary(mime, bytes, Some(name));
    let mut history = vec![ChatMessage::user(MessageContent::from_parts(vec![part]))];
    let replaced =
        normalize_replayed_binaries_for_provider(&mut history, model, uploads.to_str().unwrap());
    (replaced, history.remove(0))
}

/// A provider answering every POST with `response`, and a client pinned to it.
pub(super) async fn mock_provider(response: ResponseTemplate) -> (MockServer, genai::Client) {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(response)
        .mount(&server)
        .await;
    let endpoint = format!("{}/", server.uri());
    let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
        move |mut target: genai::ServiceTarget| {
            target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
            target.auth = genai::resolver::AuthData::from_single("hermetic-test-key");
            Ok(target)
        },
    );
    let client = genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client builds");
    (server, client)
}

pub(super) async fn send(
    client: &genai::Client,
    model: &str,
    messages: Vec<ChatMessage>,
) -> genai::Result<genai::chat::ChatResponse> {
    let request = genai::chat::ChatRequest::new(messages);
    client.exec_chat(model, request, None).await
}

/// The JSON bodies the mock provider received, in order.
pub(super) async fn bodies(server: &MockServer) -> Vec<serde_json::Value> {
    let requests = server.received_requests().await.unwrap();
    requests.iter().map(|r| r.body_json().unwrap()).collect()
}
