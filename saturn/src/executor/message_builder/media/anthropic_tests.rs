use super::fixtures::*;
use super::*;
use std::path::Path;
use wiremock::{MockServer, ResponseTemplate};

fn attachment_fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/anthropic_attachments")
        .join(name)
}

async fn mock_anthropic_client() -> (MockServer, genai::Client) {
    mock_provider(ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "id": "msg_fixture", "type": "message", "role": "assistant",
        "model": "claude-opus-4-8",
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })))
    .await
}

/// The bodies received, every one of them on the Messages API.
async fn message_bodies(server: &MockServer) -> Vec<serde_json::Value> {
    for request in server.received_requests().await.unwrap() {
        assert_eq!(request.url.path(), "/messages");
    }
    bodies(server).await
}

async fn send_anthropic_fixture(client: &genai::Client, message: ChatMessage) {
    send(client, "claude-opus-4-8", vec![message])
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
        let message = outgoing(
            &attachment_fixture(name),
            "claude-opus-4-8",
            Path::new("/unused"),
        );
        send_anthropic_fixture(&client, message).await;
    }
    let bodies = message_bodies(&server).await;
    assert_eq!(bodies.len(), names.len());
    for (name, body) in names.iter().zip(bodies) {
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
    let names = ["repository.bundle", "archive.tar.gz"];
    for name in names {
        let path = attachment_fixture(name);
        let (_, outgoing) = split_binary_message(
            attach(&path),
            "claude-opus-4-8",
            "/unused",
            &[],
            &[path.to_string_lossy().into_owned()],
        );
        send_anthropic_fixture(&client, outgoing).await;
    }
    let bodies = message_bodies(&server).await;
    assert_eq!(bodies.len(), 2);
    for (name, body) in names.iter().zip(bodies) {
        let text = body["messages"][0]["content"].as_str().unwrap();
        assert!(text.contains(name), "reference names {name}: {body}");
        assert!(text.contains("read it from that path"), "{body}");
        assert!(!body.to_string().contains("\"type\":\"document\""));
    }
}

#[test]
fn unknown_mime_does_not_relabel_pdf_bytes() {
    let part = binary("application/octet-stream", PDF, Some("renamed.bin"));
    let prepared = prepare_binaries_for_provider(vec![part], "claude-opus-4-8", "/unused", &[]);
    let reference = prepared[0]
        .as_text()
        .expect("unknown type stays a reference");
    assert!(reference.contains("application/octet-stream"));
    assert!(reference.contains("renamed.bin"));
}

#[test]
fn anthropic_does_not_trust_pdf_extension_for_binary_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = include_bytes!("../../../../tests/fixtures/anthropic_attachments/archive.tar.gz");
    let path = write(temp.path(), "not-really.pdf", bytes);
    let part = binary("application/pdf", bytes, Some("not-really.pdf"));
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
    let uploads = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir().unwrap();
    write(uploads.path(), "same.mid", b"different");
    let secret = write(private.path(), "secret", b"secret");
    for name in ["same.mid", "../secret", secret.to_str().unwrap()] {
        let (replaced, replayed) = replay(
            "claude-opus-4-8",
            "audio/mid",
            b"MThd original",
            name,
            uploads.path(),
        );
        assert_eq!(replaced, 1, "{name}");
        assert_eq!(
            replayed.content.texts(),
            [format!(
                "[Historical attachment unavailable: {name} (audio/mid)]"
            )]
        );
    }
}

#[tokio::test]
async fn replayed_legacy_binary_uses_existing_artifact_reference() {
    let uploads = tempfile::tempdir().unwrap();
    let bytes =
        include_bytes!("../../../../tests/fixtures/anthropic_attachments/repository.bundle");
    write(uploads.path(), "repository.bundle", bytes);
    let mime = "application/octet-stream";
    let (replaced, replayed) = replay(
        "claude-opus-4-8",
        mime,
        bytes,
        "repository.bundle",
        uploads.path(),
    );
    assert_eq!(replaced, 1);
    let (server, client) = mock_anthropic_client().await;
    send_anthropic_fixture(&client, replayed).await;

    let bodies = message_bodies(&server).await;
    assert_eq!(bodies.len(), 1);
    let text = bodies[0]["messages"][0]["content"].as_str().unwrap();
    assert!(text.contains("[File: repository.bundle"));
    assert!(text.contains(uploads.path().to_str().unwrap()));
    assert!(!text.contains("Historical attachment unavailable"));
    assert!(!bodies[0].to_string().contains("\"type\":\"document\""));
}

#[tokio::test]
async fn future_opus_family_and_exception_use_actual_wire_and_source_paths() {
    let uploads = tempfile::tempdir().unwrap();
    let image = write(uploads.path(), "picture.png", PNG);
    let document = write(uploads.path(), "paper.pdf", PDF);
    let (server, client) = mock_anthropic_client().await;
    let cases = [
        ("claude-opus-9-1", &image, true, "image"),
        ("anthropic::claude-opus-10-2", &document, true, "document"),
        ("anthropic::claude-opus-10-2-text", &image, false, "text"),
        ("claude-opus-9-1-text", &document, false, "text"),
    ];
    for (model, path, native, _) in cases {
        let message = outgoing(path, model, uploads.path());
        let part = &message.content.parts()[0];
        assert_eq!(part.as_binary().is_some(), native, "{model}");
        if !native {
            let reference = part.as_text().unwrap();
            assert!(
                reference.contains(path.to_str().unwrap()),
                "{model}: {reference}"
            );
        }
        let _ = send(&client, model, vec![message]).await;
    }
    let bodies = message_bodies(&server).await;
    assert_eq!(bodies.len(), cases.len());
    for ((model, path, native, kind), body) in cases.iter().zip(bodies) {
        let content = &body["messages"][0]["content"];
        let wire = body.to_string();
        let path = path.to_str().unwrap();
        if *native {
            assert_eq!(content[0]["type"], *kind, "{model}: {body}");
            let expected = if path.ends_with(".png") { PNG } else { PDF };
            assert!(wire.contains(&b64(expected)), "{model}: {body}");
        } else {
            assert!(content.as_str().unwrap().contains(path), "{model}: {body}");
            assert!(wire.contains(path), "{model}: {body}");
            assert!(!wire.contains("base64"), "{model}: {body}");
        }
    }

    let external = tempfile::tempdir().unwrap();
    let source = source_file(external.path(), "tool.png", PNG);
    for (model, native) in [
        ("anthropic::claude-opus-10-2", true),
        ("anthropic::claude-opus-10-2-text", false),
    ] {
        let prepared = prepare_binaries_for_provider(
            attach(Path::new(&source)),
            model,
            uploads.path().to_str().unwrap(),
            std::slice::from_ref(&source),
        );
        assert_eq!(prepared[0].as_binary().is_some(), native, "{model}");
        if !native {
            assert!(prepared[0].as_text().unwrap().contains(&source));
        }
        let (changed, replayed) = replay(model, "image/png", PNG, "picture.png", uploads.path());
        assert_eq!(changed, usize::from(!native), "{model}");
        let part = &replayed.content.parts()[0];
        assert_eq!(part.as_binary().is_some(), native, "{model}");
        if !native {
            assert!(part.as_text().unwrap().contains(image.to_str().unwrap()));
        }
    }
}

#[tokio::test]
async fn uploaded_svg_on_image_capable_anthropic_models_uses_actual_path_reference() {
    let uploads = tempfile::tempdir().unwrap();
    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>";
    let path = source_file(uploads.path(), "diagram.svg", svg);
    let image = uploads.path().join("diagram.svg");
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
        let _ = send(&client, model, vec![outgoing]).await;
    }
    let bodies = message_bodies(&server).await;
    assert_eq!(bodies.len(), 2);
    for body in bodies {
        let wire = body.to_string();
        assert!(wire.contains(&path), "{body}");
        assert!(!wire.contains("base64"), "{body}");
        assert!(!wire.contains("\"type\":\"image\""), "{body}");
    }
}

#[tokio::test]
async fn genuine_pdf_serializes_as_anthropic_pdf_document() {
    use base64::Engine as _;
    let (server, client) = mock_anthropic_client().await;
    let message = outgoing(
        &attachment_fixture("minimal.pdf"),
        "claude-opus-4-8",
        Path::new("/unused"),
    );
    send_anthropic_fixture(&client, message).await;

    let bodies = message_bodies(&server).await;
    assert_eq!(bodies.len(), 1);
    let document = &bodies[0]["messages"][0]["content"][0];
    assert_eq!(document["type"], "document");
    assert_eq!(document["source"]["type"], "base64");
    assert_eq!(document["source"]["media_type"], "application/pdf");
    let data = document["source"]["data"].as_str().unwrap();
    let decoded = base64::engine::general_purpose::STANDARD.decode(data);
    assert_eq!(decoded.unwrap(), PDF);
}
