use super::super::resolve_attachment;
use super::*;

#[tokio::test]
async fn declared_openai_chat_protocol_routes_known_image_not_pdf_on_wire() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let uploads = tempfile::tempdir().unwrap();
    let png = include_bytes!("../../../../tests/fixtures/deepseek_image/one_pixel.png");
    let pdf = include_bytes!("../../../../tests/fixtures/anthropic_attachments/minimal.pdf");
    std::fs::write(uploads.path().join("picture.png"), png).unwrap();
    std::fs::write(uploads.path().join("paper.pdf"), pdf).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(400))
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
    let cases = [
        ("openai::gpt-4o", "picture.png", true),
        ("openai::gpt-4o-2024-08-06", "picture.png", true),
        ("openai::gpt-4o-mini", "picture.png", true),
        ("openai::gpt-4o-mini-2024-07-18", "picture.png", true),
        ("openai::gpt-4o-search-2024-08-06", "picture.png", false),
        ("openai::gpt-4o", "paper.pdf", false),
    ];
    for (model, file, _) in cases {
        let parts = resolve_attachment(&uploads.path().join(file).to_string_lossy()).unwrap();
        let (_, outgoing) =
            split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[]);
        let _ = client
            .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
            .await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), cases.len());
    for ((model, file, native), req) in cases.iter().zip(requests) {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        if *native {
            assert_eq!(
                body["messages"][0]["content"][0]["type"], "image_url",
                "{model}: {body}"
            );
            assert!(
                body.to_string().contains("image/png;base64,"),
                "{model}: {body}"
            );
        } else {
            assert!(body.to_string().contains(file), "{model}: {body}");
            assert!(!body.to_string().contains("image_url"), "{model}: {body}");
            assert!(!body.to_string().contains("file_data"), "{model}: {body}");
        }
    }
}

#[tokio::test]
async fn audio_only_gpt_variants_send_initial_and_replay_source_references_on_wire() {
    use base64::Engine as _;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let uploads = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let png = include_bytes!("../../../../tests/fixtures/deepseek_image/one_pixel.png");
    let pdf = include_bytes!("../../../../tests/fixtures/anthropic_attachments/minimal.pdf");
    let static_gif = include_bytes!("../../../../tests/fixtures/media/static.gif");
    let animated_gif = include_bytes!("../../../../tests/fixtures/media/animated.gif");
    let image = uploads.path().join("picture.png");
    let document = uploads.path().join("paper.pdf");
    std::fs::write(&image, png).unwrap();
    std::fs::write(&document, pdf).unwrap();
    let still = uploads.path().join("static.gif");
    let animated = uploads.path().join("animated.gif");
    std::fs::write(&still, static_gif).unwrap();
    std::fs::write(&animated, animated_gif).unwrap();
    let tool_path = external.path().join("tool.png");
    std::fs::write(&tool_path, png).unwrap();
    let source = std::fs::canonicalize(&tool_path)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400))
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
    let cases = [
        (
            "openai::gpt-4o-transcribe",
            &image,
            "image/png",
            png.as_slice(),
        ),
        (
            "openai::gpt-4o-mini-tts-2025-12-15",
            &document,
            "application/pdf",
            pdf.as_slice(),
        ),
        (
            "openai_resp::gpt-4o-mini-transcribe",
            &image,
            "image/png",
            png.as_slice(),
        ),
        (
            "openai_resp::gpt-4o-mini-tts",
            &document,
            "application/pdf",
            pdf.as_slice(),
        ),
        (
            "openai::gpt-4o-transcribe",
            &still,
            "image/gif",
            static_gif.as_slice(),
        ),
        (
            "openai_resp::gpt-4o-mini-tts",
            &animated,
            "image/gif",
            animated_gif.as_slice(),
        ),
    ];
    for (model, path, mime, bytes) in cases {
        let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
        let (_, outgoing) =
            split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[]);
        assert!(
            outgoing.content.parts()[0]
                .as_text()
                .unwrap()
                .contains(path.to_str().unwrap()),
            "{model}"
        );
        let _ = client
            .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
            .await;
        let binary = genai::chat::Binary::from_base64(
            mime,
            base64::engine::general_purpose::STANDARD.encode(bytes),
            Some(path.file_name().unwrap().to_str().unwrap().into()),
        );
        let mut replay = vec![ChatMessage::user(MessageContent::from_parts(vec![
            ContentPart::Binary(binary),
        ]))];
        assert_eq!(
            normalize_replayed_binaries_for_provider(
                &mut replay,
                model,
                uploads.path().to_str().unwrap()
            ),
            1,
            "{model}"
        );
        assert!(
            replay[0].content.parts()[0]
                .as_text()
                .unwrap()
                .contains(path.to_str().unwrap()),
            "{model}"
        );
        let _ = client
            .exec_chat(model, genai::chat::ChatRequest::new(replay), None)
            .await;
        let tool = prepare_binaries_for_provider(
            resolve_attachment(&source).unwrap(),
            model,
            uploads.path().to_str().unwrap(),
            std::slice::from_ref(&source),
        );
        assert!(tool[0].as_text().unwrap().contains(&source), "{model}");
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), cases.len() * 2);
    for ((model, path, _, bytes), pair) in cases.iter().zip(requests.chunks_exact(2)) {
        for request in pair {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let wire = body.to_string();
            assert!(wire.contains(path.to_str().unwrap()), "{model}: {wire}");
            assert!(
                !wire.contains(&base64::engine::general_purpose::STANDARD.encode(bytes)),
                "{model}: {wire}"
            );
            for native in ["image_url", "input_image", "input_file", "file_data"] {
                assert!(!wire.contains(native), "{model}: {wire}");
            }
        }
    }
}

#[tokio::test]
async fn gif_wire_respects_adapter_and_frame_policy_with_real_references() {
    use base64::Engine as _;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let uploads = tempfile::tempdir().unwrap();
    let static_gif = include_bytes!("../../../../tests/fixtures/media/static.gif");
    let animated_gif = include_bytes!("../../../../tests/fixtures/media/animated.gif");
    let static_path = uploads.path().join("static.gif");
    let animated_path = uploads.path().join("animated.gif");
    std::fs::write(&static_path, static_gif).unwrap();
    std::fs::write(&animated_path, animated_gif).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400))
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
    for (model, path, native) in [
        ("gemini::gemini-2.5-pro", &static_path, false),
        ("gemini::gemini-2.5-flash", &animated_path, false),
        ("openai::gpt-4o", &static_path, true),
        ("openai::gpt-4o", &animated_path, false),
    ] {
        let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
        let (_, outgoing) =
            split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[]);
        assert_eq!(
            outgoing.content.parts()[0].as_binary().is_some(),
            native,
            "{model}: {path:?}"
        );
        if !native {
            let reference = outgoing.content.parts()[0].as_text().unwrap();
            assert!(reference.contains(path.to_str().unwrap()));
            assert!(reference.contains("Saturn did not send this image/gif natively"));
            assert!(!reference.contains("can't see images"));
        }
        let _ = client
            .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
            .await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 4);
    for (index, req) in requests.iter().enumerate() {
        let wire = String::from_utf8(req.body.clone()).unwrap();
        match index {
            0 => assert!(
                wire.contains(static_path.to_str().unwrap())
                    && !wire.contains("inlineData")
                    && !wire.contains("inline_data"),
                "{wire}"
            ),
            1 => assert!(
                wire.contains(animated_path.to_str().unwrap())
                    && !wire.contains("inlineData")
                    && !wire.contains("inline_data"),
                "{wire}"
            ),
            2 => assert!(
                wire.contains("image_url") && wire.contains("image/gif;base64"),
                "{wire}"
            ),
            _ => assert!(
                wire.contains(animated_path.to_str().unwrap()) && !wire.contains("image_url"),
                "{wire}"
            ),
        }
    }

    let external = tempfile::tempdir().unwrap();
    let tool_file = external.path().join("tool.gif");
    std::fs::write(&tool_file, static_gif).unwrap();
    let source = std::fs::canonicalize(&tool_file)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let tool_parts = resolve_attachment(&source).unwrap();
    let tool_out = prepare_binaries_for_provider(
        tool_parts,
        "gemini::gemini-2.5-pro",
        uploads.path().to_str().unwrap(),
        std::slice::from_ref(&source),
    );
    assert!(tool_out[0].as_text().unwrap().contains(&source));

    for (model, path, bytes) in [
        (
            "gemini::gemini-2.5-pro",
            &static_path,
            static_gif.as_slice(),
        ),
        ("openai::gpt-4o", &animated_path, animated_gif.as_slice()),
    ] {
        let binary = genai::chat::Binary::from_base64(
            "image/gif",
            base64::engine::general_purpose::STANDARD.encode(bytes),
            Some(path.file_name().unwrap().to_string_lossy().into_owned()),
        );
        let mut history = vec![ChatMessage::user(MessageContent::from_parts(vec![
            ContentPart::Binary(binary),
        ]))];
        assert_eq!(
            normalize_replayed_binaries_for_provider(
                &mut history,
                model,
                uploads.path().to_str().unwrap()
            ),
            1
        );
        let reference = history[0].content.parts()[0].as_text().unwrap();
        assert!(
            reference.contains(path.to_str().unwrap()),
            "{model}: {reference}"
        );
        assert!(!reference.contains("unavailable"), "{model}: {reference}");
    }
}

#[tokio::test]
async fn webp_and_apng_animation_routes_preserve_content_on_actual_wire_and_replay() {
    use base64::Engine as _;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let uploads = tempfile::tempdir().unwrap();
    let static_webp = include_bytes!("../../../../tests/fixtures/media/static.webp").as_slice();
    let animated_webp = include_bytes!("../../../../tests/fixtures/media/animated.webp").as_slice();
    let static_png = include_bytes!("../../../../tests/fixtures/media/static.png").as_slice();
    let animated_png = include_bytes!("../../../../tests/fixtures/media/animated.png").as_slice();
    for (name, bytes) in [
        ("static.webp", static_webp),
        ("animated.webp", animated_webp),
        ("static.png", static_png),
        ("animated.png", animated_png),
    ] {
        std::fs::write(uploads.path().join(name), bytes).unwrap();
    }
    let cases = [
        ("claude-opus-4-8", "static.webp", static_webp, true),
        ("claude-opus-4-8", "animated.webp", animated_webp, false),
        ("claude-opus-4-8", "static.png", static_png, true),
        ("claude-opus-4-8", "animated.png", animated_png, false),
        ("openai::kimi-k3", "animated.webp", animated_webp, true),
        ("openai::kimi-k3", "animated.png", animated_png, false),
        ("openai::gpt-4o", "animated.webp", animated_webp, false),
        (
            "gemini::gemini-2.5-pro",
            "animated.webp",
            animated_webp,
            false,
        ),
    ];
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400))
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
    for (model, filename, _bytes, native) in cases {
        let path = uploads.path().join(filename);
        let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
        let (_, outgoing) =
            split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[]);
        assert_eq!(
            outgoing.content.parts()[0].as_binary().is_some(),
            native,
            "{model} {filename}"
        );
        if !native {
            let text = outgoing.content.parts()[0].as_text().unwrap();
            assert!(text.contains(path.to_str().unwrap()), "{model}: {text}");
            assert!(text.contains("Saturn did not send this"), "{model}: {text}");
            assert!(!text.contains("can't see images"), "{model}: {text}");
        }
        let _ = client
            .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
            .await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), cases.len());
    for ((model, filename, bytes, native), request) in cases.iter().zip(requests) {
        let body = String::from_utf8(request.body).unwrap();
        if *native {
            assert!(
                body.contains(&base64::engine::general_purpose::STANDARD.encode(bytes)),
                "{model} {filename}: {body}"
            );
            if *model == "openai::kimi-k3" {
                assert!(body.contains("image_url"), "{body}");
            }
        } else {
            assert!(body.contains(filename), "{model}: {body}");
            assert!(
                !body.contains(&base64::engine::general_purpose::STANDARD.encode(bytes)),
                "{model}: {body}"
            );
            assert!(!body.contains("inline_data"), "{model}: {body}");
            assert!(!body.contains("inlineData"), "{model}: {body}");
        }
    }
    for (model, filename, bytes, mime) in [
        (
            "claude-opus-4-8",
            "animated.webp",
            animated_webp,
            "image/webp",
        ),
        ("claude-opus-4-8", "animated.png", animated_png, "image/png"),
        (
            "openai::gpt-4o",
            "animated.webp",
            animated_webp,
            "image/webp",
        ),
    ] {
        let binary = genai::chat::Binary::from_base64(
            mime,
            base64::engine::general_purpose::STANDARD.encode(bytes),
            Some(filename.into()),
        );
        let mut history = vec![ChatMessage::user(MessageContent::from_parts(vec![
            ContentPart::Binary(binary),
        ]))];
        assert_eq!(
            normalize_replayed_binaries_for_provider(
                &mut history,
                model,
                uploads.path().to_str().unwrap()
            ),
            1
        );
        let text = history[0].content.parts()[0].as_text().unwrap();
        let path = uploads.path().join(filename);
        assert!(
            text.contains(path.to_str().unwrap()) && text.contains(mime),
            "{model}: {text}"
        );
        assert!(!text.contains("can't see images"), "{model}: {text}");
    }
}

#[tokio::test]
async fn namespaced_gemini_routes_verified_media_on_actual_wire() {
    use base64::Engine as _;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let uploads = tempfile::tempdir().unwrap();
    let png = include_bytes!("../../../../tests/fixtures/deepseek_image/one_pixel.png");
    let pdf = include_bytes!("../../../../tests/fixtures/anthropic_attachments/minimal.pdf");
    let wav = b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\0\0\0\0";
    let cases: &[(&str, &str, &[u8], bool)] = &[
        ("gemini::gemini-2.5-pro", "picture.png", png, true),
        ("gemini-2.5-pro", "paper.pdf", pdf, true),
        ("gemini::gemini-2.5-pro", "sound.wav", wav, true),
        ("gemini::gemini-2.5-pro-text", "picture.png", png, false),
    ];
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400))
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
    for (model, filename, bytes, native) in cases {
        let path = uploads.path().join(filename);
        std::fs::write(&path, bytes).unwrap();
        let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
        let (_, outgoing) =
            split_binary_message(parts, *model, uploads.path().to_str().unwrap(), &[], &[]);
        assert_eq!(
            outgoing.content.parts()[0].as_binary().is_some(),
            *native,
            "{model}"
        );
        let _ = client
            .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
            .await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), cases.len());
    for ((model, filename, bytes, native), request) in cases.iter().zip(requests) {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let wire = body.to_string();
        if *native {
            assert!(
                wire.contains(&base64::engine::general_purpose::STANDARD.encode(bytes)),
                "{model}: {wire}"
            );
            let mime = if filename.ends_with(".png") {
                "image/png"
            } else if filename.ends_with(".wav") {
                "audio/wav"
            } else {
                "application/pdf"
            };
            assert!(wire.contains(mime), "{model}: {wire}");
        } else {
            assert!(
                !wire.contains(&base64::engine::general_purpose::STANDARD.encode(bytes)),
                "{model}: {wire}"
            );
            assert!(wire.contains(filename), "{model}: {wire}");
        }
    }
}

#[tokio::test]
async fn reported_modalities_reach_the_openai_chat_wire() {
    use crate::media_capabilities::{MediaTarget, Modalities};
    use base64::Engine as _;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let uploads = tempfile::tempdir().unwrap();
    let png = include_bytes!("../../../../tests/fixtures/deepseek_image/one_pixel.png");
    let pdf = include_bytes!("../../../../tests/fixtures/anthropic_attachments/minimal.pdf");
    let animated = include_bytes!("../../../../tests/fixtures/media/animated.gif");
    let sonnet = "openai::anthropic/claude-sonnet-4.5";
    let target = |model, modalities: &[&str]| MediaTarget {
        model,
        reported: Modalities::from_names(modalities),
        user: Modalities::default(),
    };
    let all = target(sonnet, &["text", "image", "file"]);
    let vision = target("openai::vendor/vision", &["text", "image"]);
    let text = target("openai::meta-llama/llama-3.1-8b-instruct", &["text"]);
    let unreported = MediaTarget::from(sonnet);
    let resp = target("openai_resp::vendor/reader", &["image", "file"]);
    let savant = MediaTarget {
        user: Modalities {
            image: Some(true),
            pdf: Some(true),
            audio: None,
        },
        ..MediaTarget::from("openai::subq-savant-1.4")
    };
    let muted = MediaTarget {
        user: Modalities {
            image: Some(false),
            pdf: Some(false),
            audio: None,
        },
        ..all
    };
    let cases: &[(MediaTarget, &str, &[u8], Option<&str>)] = &[
        (resp, "picture.png", png, Some("input_image")),
        (resp, "paper.pdf", pdf, Some("input_file")),
        (all, "picture.png", png, Some("image_url")),
        (all, "paper.pdf", pdf, Some("file")),
        (all, "moving.gif", animated, None),
        (vision, "picture.png", png, Some("image_url")),
        (vision, "paper.pdf", pdf, None),
        (text, "picture.png", png, None),
        (unreported, "picture.png", png, None),
        (unreported, "paper.pdf", pdf, None),
        (savant, "picture.png", png, Some("image_url")),
        (savant, "paper.pdf", pdf, Some("file")),
        (muted, "picture.png", png, None),
        (muted, "paper.pdf", pdf, None),
    ];
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400))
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
    for (target, filename, bytes, _) in cases {
        let path = uploads.path().join(filename);
        std::fs::write(&path, bytes).unwrap();
        let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
        let (_, outgoing) =
            split_binary_message(parts, *target, uploads.path().to_str().unwrap(), &[], &[]);
        let _ = client
            .exec_chat(
                target.model,
                genai::chat::ChatRequest::new(vec![outgoing]),
                None,
            )
            .await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), cases.len());
    for ((target, filename, bytes, native), request) in cases.iter().zip(requests) {
        let model = target.model;
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let content = &body["messages"][0]["content"];
        let resp_part = |kind: &str| {
            body["input"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| item["content"].as_array())
                .flatten()
                .find(|part| part["type"] == kind)
                .cloned()
                .unwrap_or_else(|| panic!("{model}: no {kind} in {body}"))
        };
        match native {
            Some("input_image") => {
                assert_eq!(
                    resp_part("input_image")["image_url"],
                    format!("data:image/png;base64,{encoded}"),
                    "{model}"
                );
            }
            Some("input_file") => {
                let part = resp_part("input_file");
                assert_eq!(part["filename"], *filename, "{model}");
                assert_eq!(
                    part["file_data"],
                    format!("data:application/pdf;base64,{encoded}"),
                    "{model}"
                );
            }
            Some("image_url") => {
                assert_eq!(content[0]["type"], "image_url", "{model}: {body}");
                assert_eq!(
                    content[0]["image_url"]["url"],
                    format!("data:image/png;base64,{encoded}"),
                    "{model}"
                );
            }
            Some(_) => {
                assert_eq!(content[0]["type"], "file", "{model}: {body}");
                assert_eq!(content[0]["file"]["filename"], *filename, "{model}");
                assert_eq!(
                    content[0]["file"]["file_data"],
                    format!("data:application/pdf;base64,{encoded}"),
                    "{model}"
                );
            }
            None => {
                let wire = body.to_string();
                assert!(!wire.contains(&encoded), "{model}: {wire}");
                assert!(wire.contains(filename), "{model}: {wire}");
            }
        }
    }
}

#[test]
fn unnamed_native_pdf_gets_a_filename_for_openai_file_parts() {
    use base64::Engine as _;
    let pdf = include_bytes!("../../../../tests/fixtures/anthropic_attachments/minimal.pdf");
    let part = ContentPart::Binary(genai::chat::Binary::from_base64(
        "application/pdf",
        base64::engine::general_purpose::STANDARD.encode(pdf),
        None,
    ));
    let target = crate::media_capabilities::MediaTarget {
        model: "openai::vendor/reader",
        reported: crate::media_capabilities::Modalities::from_names(&["file"]),
        user: Default::default(),
    };
    let out = prepare_binaries_for_provider(vec![part], target, "/unused", &[]);
    let binary = out[0].as_binary().expect("reported file reads natively");
    assert_eq!(binary.name.as_deref(), Some("document.pdf"));
}

#[tokio::test]
async fn responses_native_pdf_requires_known_vision_model_on_wire() {
    use base64::Engine as _;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let uploads = tempfile::tempdir().unwrap();
    let pdf = include_bytes!("../../../../tests/fixtures/anthropic_attachments/minimal.pdf");
    let png = include_bytes!("../../../../tests/fixtures/deepseek_image/one_pixel.png");
    std::fs::write(uploads.path().join("paper.pdf"), pdf).unwrap();
    std::fs::write(uploads.path().join("picture.png"), png).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(400))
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
    for (model, file) in [
        ("openai_resp::gpt-4o", "paper.pdf"),
        ("openai_resp::gpt-5.2", "paper.pdf"),
        ("openai_resp::gpt-4o-mini", "paper.pdf"),
        ("openai_resp::o3-mini", "picture.png"),
        ("openai_resp::gpt-4o", "picture.png"),
        ("openai_resp::gpt-4o-mini", "picture.png"),
    ] {
        let parts = resolve_attachment(&uploads.path().join(file).to_string_lossy()).unwrap();
        let (_, outgoing) =
            split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[]);
        let _ = client
            .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
            .await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 6);
    for (index, req) in requests.iter().enumerate() {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        let content = &body["input"][0]["content"];
        match index {
            0..=2 => {
                assert_eq!(content[0]["type"], "input_file", "{body}");
                let data = content[0]["file_data"].as_str().unwrap();
                let encoded = data.strip_prefix("data:application/pdf;base64,").unwrap();
                assert_eq!(
                    base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .unwrap(),
                    pdf
                );
            }
            3 => {
                let text = content.as_str().unwrap();
                assert!(
                    text.contains(uploads.path().to_str().unwrap()) && text.contains("picture.png"),
                    "{body}"
                );
                assert!(!body.to_string().contains("input_image"), "{body}");
            }
            _ => assert_eq!(content[0]["type"], "input_image", "{body}"),
        }
    }
}

#[tokio::test]
async fn constellation_responses_wire_keeps_native_bytes_and_real_references() {
    use base64::Engine as _;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let uploads = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let png = include_bytes!("../../../../tests/fixtures/deepseek_image/one_pixel.png");
    let pdf = include_bytes!("../../../../tests/fixtures/anthropic_attachments/minimal.pdf");
    let animated = include_bytes!("../../../../tests/fixtures/media/animated.gif");
    let image = uploads.path().join("image.png");
    let document = uploads.path().join("paper.pdf");
    let gif = uploads.path().join("motion.gif");
    let midi = uploads.path().join("music.mid");
    std::fs::write(&image, png).unwrap();
    std::fs::write(&document, pdf).unwrap();
    std::fs::write(&gif, animated).unwrap();
    std::fs::write(&midi, b"MThd\0\0\0\x06\0\0\0\x01\0\x60").unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(400))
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
    let mut cases = Vec::new();
    for suffix in ["sol", "terra", "luna", "astra"] {
        let model = format!("openai_resp::gpt-6-{suffix}");
        cases.push((
            model.clone(),
            image.clone(),
            Some(png.as_slice()),
            "input_image",
        ));
        cases.push((
            model.clone(),
            document.clone(),
            Some(pdf.as_slice()),
            "input_file",
        ));
        cases.push((model.clone(), gif.clone(), None, ""));
        cases.push((model.clone(), midi.clone(), None, ""));
    }
    cases.push(("openai::gpt-6-sol".into(), image.clone(), None, ""));
    cases.push(("openai_resp::gpt-6-solar".into(), image.clone(), None, ""));
    for (model, file, bytes, _) in &cases {
        let parts = resolve_attachment(&file.to_string_lossy()).unwrap();
        let (_, outgoing) =
            split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[]);
        assert_eq!(
            outgoing.content.parts()[0].as_binary().is_some(),
            bytes.is_some(),
            "{model}"
        );
        if bytes.is_none() {
            assert!(
                outgoing.content.parts()[0]
                    .as_text()
                    .unwrap()
                    .contains(file.to_str().unwrap()),
                "{model}"
            );
        }
        let _ = client
            .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
            .await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), cases.len());
    for ((model, file, bytes, kind), request) in cases.iter().zip(requests) {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let content = &body["input"][0]["content"];
        if let Some(expected) = bytes {
            assert_eq!(content[0]["type"], *kind, "{model}: {body}");
            let data = content[0][if *kind == "input_file" {
                "file_data"
            } else {
                "image_url"
            }]
            .as_str()
            .unwrap();
            let encoded = data.split("base64,").nth(1).unwrap();
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .unwrap(),
                *expected,
                "{model}"
            );
        } else if model.starts_with("openai_resp::") {
            assert!(
                body.to_string().contains(file.to_str().unwrap()),
                "{model}: {body}"
            );
            assert!(!body.to_string().contains("base64,"), "{model}: {body}");
        }
    }
    let source_path = external.path().join("tool.png");
    std::fs::write(&source_path, png).unwrap();
    let source = std::fs::canonicalize(&source_path)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for (model, native) in [
        ("openai_resp::gpt-6-sol", true),
        ("openai_resp::gpt-6-solar", false),
        ("openai::gpt-6-sol", false),
    ] {
        let tool = prepare_binaries_for_provider(
            resolve_attachment(&source).unwrap(),
            model,
            uploads.path().to_str().unwrap(),
            std::slice::from_ref(&source),
        );
        assert_eq!(tool[0].as_binary().is_some(), native, "{model}");
        if !native {
            assert!(tool[0].as_text().unwrap().contains(&source));
        }
        let binary = genai::chat::Binary::from_base64(
            "image/png",
            base64::engine::general_purpose::STANDARD.encode(png),
            Some("image.png".into()),
        );
        let mut history = vec![ChatMessage::user(MessageContent::from_parts(vec![
            ContentPart::Binary(binary),
        ]))];
        assert_eq!(
            normalize_replayed_binaries_for_provider(
                &mut history,
                model,
                uploads.path().to_str().unwrap()
            ),
            usize::from(!native)
        );
        assert_eq!(history[0].content.parts()[0].as_binary().is_some(), native);
        if !native {
            assert!(history[0].content.parts()[0]
                .as_text()
                .unwrap()
                .contains(image.to_str().unwrap()));
        }
    }
}

#[tokio::test]
async fn responses_midi_initial_and_replay_never_send_file_data() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let uploads = tempfile::tempdir().unwrap();
    let path = uploads.path().join("tune.mid");
    std::fs::write(
        &path,
        b"MThd\0\0\0\x06\0\x01\0\x01\0\x60MTrk\0\0\0\x04\0\xff\x2f\0",
    )
    .unwrap();
    let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
    let (history, outgoing) = split_binary_message(
        parts,
        "openai_resp::gpt-5.2",
        uploads.path().to_str().unwrap(),
        &[],
        &[],
    );
    let mut replay = vec![history];
    normalize_replayed_binaries_for_provider(
        &mut replay,
        "openai_resp::gpt-5.2",
        uploads.path().to_str().unwrap(),
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(wiremock::matchers::path("/responses"))
        .respond_with(ResponseTemplate::new(400))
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
    for message in [outgoing, replay.remove(0)] {
        let _ = client
            .exec_chat(
                "openai_resp::gpt-5.2",
                genai::chat::ChatRequest::new(vec![message]),
                None,
            )
            .await;
    }
    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    for request in received {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert!(
            !body.to_string().contains("file_data"),
            "unsupported MIDI on wire: {body}"
        );
        assert!(
            body.to_string().contains(path.to_str().unwrap())
                || body.to_string().contains("[File: tune.mid (audio/mid)]"),
            "missing accessible upload reference: {body}"
        );
    }
}
