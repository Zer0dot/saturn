use super::super::resolve_attachment;
use super::*;
use std::path::Path;

fn attachment_fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/anthropic_attachments")
        .join(name)
}

async fn mock_anthropic_client() -> (wiremock::MockServer, genai::Client) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "msg_fixture", "type": "message", "role": "assistant",
            "model": "claude-opus-4-8",
            "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1}
        })))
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

async fn send_anthropic_fixture(client: &genai::Client, message: ChatMessage) {
    client
        .exec_chat(
            "claude-opus-4-8",
            genai::chat::ChatRequest::new(vec![message]),
            None,
        )
        .await
        .expect("hermetic Anthropic request succeeds");
}

#[tokio::test]
async fn anthropic_references_text_code_sql_logs_and_patches() {
    let (server, client) = mock_anthropic_client().await;
    let names = [
        "notes.md",
        "example.rs",
        "query.sql",
        "runtime.log",
        "change.patch",
    ];
    for name in names {
        let parts = resolve_attachment(&attachment_fixture(name).to_string_lossy()).unwrap();
        let (_, outgoing) = split_binary_message(parts, "claude-opus-4-8", "/unused", &[], &[]);
        send_anthropic_fixture(&client, outgoing).await;
    }

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), names.len());
    for (name, request) in names.iter().zip(received) {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let content = body["messages"][0]["content"].as_str().unwrap();
        assert!(
            content.contains(name),
            "serialized text names {name}: {body}"
        );
        let original = std::fs::read_to_string(attachment_fixture(name)).unwrap();
        assert!(
            !content.contains(original.trim()),
            "automatic body leaked: {body}"
        );
        assert!(content.contains("sha256="), "missing identity: {body}");
        assert!(
            !body.to_string().contains("\"type\":\"document\""),
            "{name} must not serialize as a document: {body}"
        );
    }
}

#[tokio::test]
async fn anthropic_references_unsupported_files_without_document_parts() {
    let (server, client) = mock_anthropic_client().await;
    for name in ["repository.bundle", "archive.tar.gz"] {
        let path = attachment_fixture(name);
        let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
        let (_, outgoing) = split_binary_message(
            parts,
            "claude-opus-4-8",
            "/unused",
            &[],
            &[path.to_string_lossy().into_owned()],
        );
        send_anthropic_fixture(&client, outgoing).await;
    }

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    for (name, request) in ["repository.bundle", "archive.tar.gz"].iter().zip(received) {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let text = body["messages"][0]["content"].as_str().unwrap();
        assert!(text.contains(name), "reference names {name}: {body}");
        assert!(text.contains("read it from that path"), "{body}");
        assert!(!body.to_string().contains("\"type\":\"document\""));
    }
}

#[test]
fn unknown_mime_does_not_relabel_pdf_bytes() {
    use base64::Engine as _;
    use genai::chat::Binary;
    let encoded = base64::engine::general_purpose::STANDARD.encode(include_bytes!(
        "../../../../tests/fixtures/anthropic_attachments/minimal.pdf"
    ));
    let part = ContentPart::Binary(Binary::from_base64(
        "application/octet-stream",
        encoded,
        Some("renamed.bin".into()),
    ));
    let prepared = prepare_binaries_for_provider(vec![part], "claude-opus-4-8", "/unused", &[]);
    let reference = prepared[0]
        .as_text()
        .expect("unknown type stays a reference");
    assert!(reference.contains("application/octet-stream"));
    assert!(reference.contains("renamed.bin"));
}

#[test]
fn anthropic_does_not_trust_pdf_extension_for_binary_bytes() {
    use base64::Engine as _;
    use genai::chat::Binary;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("not-really.pdf");
    let bytes = include_bytes!("../../../../tests/fixtures/anthropic_attachments/archive.tar.gz");
    std::fs::write(&path, bytes).unwrap();
    let part = ContentPart::Binary(Binary::from_base64(
        "application/pdf",
        base64::engine::general_purpose::STANDARD.encode(bytes),
        Some("not-really.pdf".into()),
    ));
    let prepared = prepare_binaries_for_provider(
        vec![part],
        "claude-opus-4-8",
        "/unused",
        &[path.to_string_lossy().into_owned()],
    );
    let text = prepared[0]
        .as_text()
        .expect("invalid PDF becomes reference");
    assert!(text.contains("not-really.pdf"));
    assert!(text.contains(&path.to_string_lossy().to_string()));
}

#[test]
fn replayed_binary_cannot_point_at_a_different_upload_or_private_path() {
    use base64::Engine as _;
    let uploads = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir().unwrap();
    std::fs::write(uploads.path().join("same.mid"), b"different").unwrap();
    std::fs::write(private.path().join("secret"), b"secret").unwrap();
    let bin = |name: &str| {
        genai::chat::Binary::from_base64(
            "audio/mid",
            base64::engine::general_purpose::STANDARD.encode(b"MThd original"),
            Some(name.into()),
        )
    };
    assert!(
        verified_replayed_reference(&bin("same.mid"), uploads.path().to_str().unwrap()).is_none()
    );
    assert!(
        verified_replayed_reference(&bin("../secret"), uploads.path().to_str().unwrap()).is_none()
    );
    assert!(verified_replayed_reference(
        &bin(private.path().join("secret").to_str().unwrap()),
        uploads.path().to_str().unwrap()
    )
    .is_none());
}

#[tokio::test]
async fn replayed_legacy_binary_uses_existing_artifact_reference() {
    use base64::Engine as _;
    use genai::chat::Binary;
    let uploads = tempfile::tempdir().unwrap();
    let bytes =
        include_bytes!("../../../../tests/fixtures/anthropic_attachments/repository.bundle");
    std::fs::write(uploads.path().join("repository.bundle"), bytes).unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut messages = vec![ChatMessage::user(MessageContent::from_parts(vec![
        ContentPart::Binary(Binary::from_base64(
            "application/octet-stream",
            encoded,
            Some("repository.bundle".into()),
        )),
    ]))];

    let replaced = normalize_replayed_binaries_for_provider(
        &mut messages,
        "claude-opus-4-8",
        uploads.path().to_str().unwrap(),
    );
    assert_eq!(replaced, 1);
    let (server, client) = mock_anthropic_client().await;
    send_anthropic_fixture(&client, messages.remove(0)).await;

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    let text = body["messages"][0]["content"].as_str().unwrap();
    assert!(text.contains("[File: repository.bundle"));
    assert!(text.contains(uploads.path().to_str().unwrap()));
    assert!(!text.contains("Historical attachment unavailable"));
    assert!(!body.to_string().contains("\"type\":\"document\""));
}

#[tokio::test]
async fn future_opus_family_and_exception_use_actual_wire_and_source_paths() {
    use base64::Engine as _;
    let uploads = tempfile::tempdir().unwrap();
    let png = include_bytes!("../../../../tests/fixtures/deepseek_image/one_pixel.png");
    let pdf = include_bytes!("../../../../tests/fixtures/anthropic_attachments/minimal.pdf");
    let image = uploads.path().join("picture.png");
    let document = uploads.path().join("paper.pdf");
    std::fs::write(&image, png).unwrap();
    std::fs::write(&document, pdf).unwrap();
    let (server, client) = mock_anthropic_client().await;
    let cases = [
        ("claude-opus-9-1", &image, true, "image"),
        ("anthropic::claude-opus-10-2", &document, true, "document"),
        ("anthropic::claude-opus-10-2-text", &image, false, "text"),
        ("claude-opus-9-1-text", &document, false, "text"),
    ];
    for (model, path, native, _) in cases {
        let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
        let (_, outgoing) =
            split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[]);
        assert_eq!(
            outgoing.content.parts()[0].as_binary().is_some(),
            native,
            "{model}"
        );
        if !native {
            let reference = outgoing.content.parts()[0].as_text().unwrap();
            assert!(
                reference.contains(path.to_str().unwrap()),
                "{model}: {reference}"
            );
        }
        let _ = client
            .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
            .await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), cases.len());
    for ((model, path, native, kind), request) in cases.iter().zip(requests) {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let content = &body["messages"][0]["content"];
        if *native {
            assert_eq!(content[0]["type"], *kind, "{model}: {body}");
            let expected = if path.extension().unwrap() == "png" {
                png.as_slice()
            } else {
                pdf.as_slice()
            };
            let encoded = base64::engine::general_purpose::STANDARD.encode(expected);
            assert!(body.to_string().contains(&encoded), "{model}: {body}");
        } else {
            assert!(
                content.as_str().unwrap().contains(path.to_str().unwrap()),
                "{model}: {body}"
            );
            assert!(
                body.to_string().contains(path.to_str().unwrap()),
                "{model}: {body}"
            );
            assert!(!body.to_string().contains("base64"), "{model}: {body}");
        }
    }

    let external = tempfile::tempdir().unwrap();
    let tool_path = external.path().join("tool.png");
    std::fs::write(&tool_path, png).unwrap();
    let source = std::fs::canonicalize(&tool_path)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for (model, native) in [
        ("anthropic::claude-opus-10-2", true),
        ("anthropic::claude-opus-10-2-text", false),
    ] {
        let tool_parts = resolve_attachment(&source).unwrap();
        let prepared = prepare_binaries_for_provider(
            tool_parts,
            model,
            uploads.path().to_str().unwrap(),
            std::slice::from_ref(&source),
        );
        assert_eq!(prepared[0].as_binary().is_some(), native, "{model}");
        if !native {
            assert!(prepared[0].as_text().unwrap().contains(&source));
        }
        let binary = genai::chat::Binary::from_base64(
            "image/png",
            base64::engine::general_purpose::STANDARD.encode(png),
            Some("picture.png".into()),
        );
        let mut history = vec![ChatMessage::user(MessageContent::from_parts(vec![
            ContentPart::Binary(binary),
        ]))];
        let changed = normalize_replayed_binaries_for_provider(
            &mut history,
            model,
            uploads.path().to_str().unwrap(),
        );
        assert_eq!(changed, usize::from(!native), "{model}");
        assert_eq!(
            history[0].content.parts()[0].as_binary().is_some(),
            native,
            "{model}"
        );
        if !native {
            assert!(history[0].content.parts()[0]
                .as_text()
                .unwrap()
                .contains(image.to_str().unwrap()));
        }
    }
}

#[tokio::test]
async fn uploaded_svg_on_image_capable_anthropic_models_uses_actual_path_reference() {
    let uploads = tempfile::tempdir().unwrap();
    let image = uploads.path().join("diagram.svg");
    std::fs::write(&image, b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>").unwrap();
    let path = std::fs::canonicalize(&image)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let (server, client) = mock_anthropic_client().await;
    for model in ["anthropic::claude-opus-4-8", "anthropic::claude-fable-9-1"] {
        let parts = crate::tools::read_file::read_as_content_parts(&image).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].as_binary().unwrap().content_type, "image/svg+xml");
        let (_, outgoing) = split_binary_message(
            parts,
            model,
            uploads.path().to_str().unwrap(),
            &[],
            std::slice::from_ref(&path),
        );
        let reference = outgoing.content.parts()[0].as_text().unwrap();
        assert!(reference.contains(&path), "{model}: {reference}");
        assert!(reference.contains("image/svg+xml"), "{model}: {reference}");
        let _ = client
            .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
            .await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert!(body.to_string().contains(&path), "{body}");
        assert!(!body.to_string().contains("base64"), "{body}");
        assert!(!body.to_string().contains("\"type\":\"image\""), "{body}");
    }
}

#[tokio::test]
async fn genuine_pdf_serializes_as_anthropic_pdf_document() {
    let (server, client) = mock_anthropic_client().await;
    let parts = resolve_attachment(&attachment_fixture("minimal.pdf").to_string_lossy()).unwrap();
    let (_, outgoing) = split_binary_message(parts, "claude-opus-4-8", "/unused", &[], &[]);
    send_anthropic_fixture(&client, outgoing).await;

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    let document = &body["messages"][0]["content"][0];
    assert_eq!(document["type"], "document");
    assert_eq!(document["source"]["type"], "base64");
    assert_eq!(document["source"]["media_type"], "application/pdf");
    let data = document["source"]["data"].as_str().unwrap();
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap();
    assert_eq!(
        decoded,
        include_bytes!("../../../../tests/fixtures/anthropic_attachments/minimal.pdf")
    );
}
