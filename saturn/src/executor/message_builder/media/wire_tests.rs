use super::fixtures::*;
use super::*;
use std::path::Path;
use wiremock::ResponseTemplate;

#[tokio::test]
async fn declared_openai_chat_protocol_routes_known_image_not_pdf_on_wire() {
    let uploads = tempfile::tempdir().unwrap();
    write(uploads.path(), "picture.png", PNG);
    write(uploads.path(), "paper.pdf", PDF);
    let (server, client) = mock_provider(ResponseTemplate::new(400)).await;
    let cases = [
        ("openai::gpt-4o", "picture.png", true),
        ("openai::gpt-4o-2024-08-06", "picture.png", true),
        ("openai::gpt-4o-mini", "picture.png", true),
        ("openai::gpt-4o-mini-2024-07-18", "picture.png", true),
        ("openai::gpt-4o-search-2024-08-06", "picture.png", false),
        ("openai::gpt-4o", "paper.pdf", false),
    ];
    for (model, file, _) in cases {
        let message = outgoing(&uploads.path().join(file), model, uploads.path());
        let _ = send(&client, model, vec![message]).await;
    }
    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), cases.len());
    for ((model, file, native), body) in cases.iter().zip(bodies) {
        let wire = body.to_string();
        if *native {
            let kind = &body["messages"][0]["content"][0]["type"];
            assert_eq!(kind, "image_url", "{model}: {body}");
            assert!(wire.contains("image/png;base64,"), "{model}: {body}");
        } else {
            assert!(wire.contains(file), "{model}: {body}");
            assert!(!wire.contains("image_url"), "{model}: {body}");
            assert!(!wire.contains("file_data"), "{model}: {body}");
        }
    }
}

#[tokio::test]
async fn audio_only_gpt_variants_send_initial_and_replay_source_references_on_wire() {
    let uploads = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let image = write(uploads.path(), "picture.png", PNG);
    let document = write(uploads.path(), "paper.pdf", PDF);
    let still = write(uploads.path(), "static.gif", STATIC_GIF);
    let animated = write(uploads.path(), "animated.gif", ANIMATED_GIF);
    let source = source_file(external.path(), "tool.png", PNG);
    let (server, client) = mock_provider(ResponseTemplate::new(400)).await;
    let cases = [
        ("openai::gpt-4o-transcribe", &image, "image/png", PNG),
        (
            "openai::gpt-4o-mini-tts-2025-12-15",
            &document,
            "application/pdf",
            PDF,
        ),
        (
            "openai_resp::gpt-4o-mini-transcribe",
            &image,
            "image/png",
            PNG,
        ),
        (
            "openai_resp::gpt-4o-mini-tts",
            &document,
            "application/pdf",
            PDF,
        ),
        ("openai::gpt-4o-transcribe", &still, "image/gif", STATIC_GIF),
        (
            "openai_resp::gpt-4o-mini-tts",
            &animated,
            "image/gif",
            ANIMATED_GIF,
        ),
    ];
    for (model, path, mime, bytes) in cases {
        let path_text = path.to_str().unwrap();
        let message = outgoing(path, model, uploads.path());
        let reference = message.content.parts()[0].as_text().unwrap();
        assert!(reference.contains(path_text), "{model}");
        let _ = send(&client, model, vec![message]).await;
        let name = path.file_name().unwrap().to_str().unwrap();
        let (replaced, replayed) = replay(model, mime, bytes, name, uploads.path());
        assert_eq!(replaced, 1, "{model}");
        let reference = replayed.content.parts()[0].as_text().unwrap();
        assert!(reference.contains(path_text), "{model}");
        let _ = send(&client, model, vec![replayed]).await;
        let tool = prepare_binaries_for_provider(
            attach(Path::new(&source)),
            model,
            uploads.path().to_str().unwrap(),
            std::slice::from_ref(&source),
        );
        assert!(tool[0].as_text().unwrap().contains(&source), "{model}");
    }
    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), cases.len() * 2);
    for ((model, path, _, bytes), pair) in cases.iter().zip(bodies.chunks_exact(2)) {
        for body in pair {
            let wire = body.to_string();
            assert!(wire.contains(path.to_str().unwrap()), "{model}: {wire}");
            assert!(!wire.contains(&b64(bytes)), "{model}: {wire}");
            for native in ["image_url", "input_image", "input_file", "file_data"] {
                assert!(!wire.contains(native), "{model}: {wire}");
            }
        }
    }
}

#[tokio::test]
async fn gif_wire_respects_adapter_and_frame_policy_with_real_references() {
    let uploads = tempfile::tempdir().unwrap();
    let static_path = write(uploads.path(), "static.gif", STATIC_GIF);
    let animated_path = write(uploads.path(), "animated.gif", ANIMATED_GIF);
    let (server, client) = mock_provider(ResponseTemplate::new(400)).await;
    for (model, path, native) in [
        ("gemini::gemini-2.5-pro", &static_path, false),
        ("gemini::gemini-2.5-flash", &animated_path, false),
        ("openai::gpt-4o", &static_path, true),
        ("openai::gpt-4o", &animated_path, false),
    ] {
        let message = outgoing(path, model, uploads.path());
        let part = &message.content.parts()[0];
        assert_eq!(part.as_binary().is_some(), native, "{model}: {path:?}");
        if !native {
            let reference = part.as_text().unwrap();
            assert!(reference.contains(path.to_str().unwrap()));
            assert!(reference.contains("Saturn did not send this image/gif natively"));
            assert!(!reference.contains("can't see images"));
        }
        let _ = send(&client, model, vec![message]).await;
    }
    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), 4);
    let reference_only = |wire: &str, path: &Path| {
        wire.contains(path.to_str().unwrap())
            && !wire.contains("inlineData")
            && !wire.contains("inline_data")
    };
    for (index, body) in bodies.iter().enumerate() {
        let wire = body.to_string();
        match index {
            0 => assert!(reference_only(&wire, &static_path), "{wire}"),
            1 => assert!(reference_only(&wire, &animated_path), "{wire}"),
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
    let source = source_file(external.path(), "tool.gif", STATIC_GIF);
    let tool_out = prepare_binaries_for_provider(
        attach(Path::new(&source)),
        "gemini::gemini-2.5-pro",
        uploads.path().to_str().unwrap(),
        std::slice::from_ref(&source),
    );
    assert!(tool_out[0].as_text().unwrap().contains(&source));

    for (model, path, bytes) in [
        ("gemini::gemini-2.5-pro", &static_path, STATIC_GIF),
        ("openai::gpt-4o", &animated_path, ANIMATED_GIF),
    ] {
        let name = path.file_name().unwrap().to_str().unwrap();
        let (replaced, replayed) = replay(model, "image/gif", bytes, name, uploads.path());
        assert_eq!(replaced, 1);
        let reference = replayed.content.parts()[0].as_text().unwrap();
        assert!(
            reference.contains(path.to_str().unwrap()),
            "{model}: {reference}"
        );
        assert!(!reference.contains("unavailable"), "{model}: {reference}");
    }
}

#[tokio::test]
async fn webp_and_apng_animation_routes_preserve_content_on_actual_wire_and_replay() {
    let uploads = tempfile::tempdir().unwrap();
    for (name, bytes) in [
        ("static.webp", STATIC_WEBP),
        ("animated.webp", ANIMATED_WEBP),
        ("static.png", STATIC_PNG),
        ("animated.png", ANIMATED_PNG),
    ] {
        write(uploads.path(), name, bytes);
    }
    let cases = [
        ("claude-opus-4-8", "static.webp", STATIC_WEBP, true),
        ("claude-opus-4-8", "animated.webp", ANIMATED_WEBP, false),
        ("claude-opus-4-8", "static.png", STATIC_PNG, true),
        ("claude-opus-4-8", "animated.png", ANIMATED_PNG, false),
        ("openai::kimi-k3", "animated.webp", ANIMATED_WEBP, true),
        ("openai::kimi-k3", "animated.png", ANIMATED_PNG, false),
        ("openai::gpt-4o", "animated.webp", ANIMATED_WEBP, false),
        (
            "gemini::gemini-2.5-pro",
            "animated.webp",
            ANIMATED_WEBP,
            false,
        ),
    ];
    let (server, client) = mock_provider(ResponseTemplate::new(400)).await;
    for (model, filename, _, native) in cases {
        let path = uploads.path().join(filename);
        let message = outgoing(&path, model, uploads.path());
        let part = &message.content.parts()[0];
        assert_eq!(part.as_binary().is_some(), native, "{model} {filename}");
        if !native {
            let text = part.as_text().unwrap();
            assert!(text.contains(path.to_str().unwrap()), "{model}: {text}");
            assert!(text.contains("Saturn did not send this"), "{model}: {text}");
            assert!(!text.contains("can't see images"), "{model}: {text}");
        }
        let _ = send(&client, model, vec![message]).await;
    }
    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), cases.len());
    for ((model, filename, bytes, native), body) in cases.iter().zip(bodies) {
        let body = body.to_string();
        if *native {
            assert!(body.contains(&b64(bytes)), "{model} {filename}: {body}");
            if *model == "openai::kimi-k3" {
                assert!(body.contains("image_url"), "{body}");
            }
        } else {
            assert!(body.contains(filename), "{model}: {body}");
            assert!(!body.contains(&b64(bytes)), "{model}: {body}");
            assert!(!body.contains("inline_data"), "{model}: {body}");
            assert!(!body.contains("inlineData"), "{model}: {body}");
        }
    }
    for (model, filename, bytes, mime) in [
        (
            "claude-opus-4-8",
            "animated.webp",
            ANIMATED_WEBP,
            "image/webp",
        ),
        ("claude-opus-4-8", "animated.png", ANIMATED_PNG, "image/png"),
        (
            "openai::gpt-4o",
            "animated.webp",
            ANIMATED_WEBP,
            "image/webp",
        ),
    ] {
        let (replaced, replayed) = replay(model, mime, bytes, filename, uploads.path());
        assert_eq!(replaced, 1);
        let text = replayed.content.parts()[0].as_text().unwrap();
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
    let uploads = tempfile::tempdir().unwrap();
    let wav = b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\0\0\0\0";
    let cases: &[(&str, &str, &[u8], bool)] = &[
        ("gemini::gemini-2.5-pro", "picture.png", PNG, true),
        ("gemini-2.5-pro", "paper.pdf", PDF, true),
        ("gemini::gemini-2.5-pro", "sound.wav", wav, true),
        ("gemini::gemini-2.5-pro-text", "picture.png", PNG, false),
    ];
    let (server, client) = mock_provider(ResponseTemplate::new(400)).await;
    for (model, filename, bytes, native) in cases {
        let path = write(uploads.path(), filename, bytes);
        let message = outgoing(&path, *model, uploads.path());
        let part = &message.content.parts()[0];
        assert_eq!(part.as_binary().is_some(), *native, "{model}");
        let _ = send(&client, model, vec![message]).await;
    }
    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), cases.len());
    for ((model, filename, bytes, native), body) in cases.iter().zip(bodies) {
        let wire = body.to_string();
        if *native {
            assert!(wire.contains(&b64(bytes)), "{model}: {wire}");
            let mime = if filename.ends_with(".png") {
                "image/png"
            } else if filename.ends_with(".wav") {
                "audio/wav"
            } else {
                "application/pdf"
            };
            assert!(wire.contains(mime), "{model}: {wire}");
        } else {
            assert!(!wire.contains(&b64(bytes)), "{model}: {wire}");
            assert!(wire.contains(filename), "{model}: {wire}");
        }
    }
}

#[tokio::test]
async fn reported_modalities_reach_the_openai_chat_wire() {
    use crate::media_capabilities::Modalities;
    let uploads = tempfile::tempdir().unwrap();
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
    let image_and_pdf = |on| Modalities {
        image: Some(on),
        pdf: Some(on),
        audio: None,
    };
    let savant = MediaTarget {
        user: image_and_pdf(true),
        ..MediaTarget::from("openai::subq-savant-1.4")
    };
    let muted = MediaTarget {
        user: image_and_pdf(false),
        ..all
    };
    let cases: &[(MediaTarget, &str, &[u8], Option<&str>)] = &[
        (resp, "picture.png", PNG, Some("input_image")),
        (resp, "paper.pdf", PDF, Some("input_file")),
        (all, "picture.png", PNG, Some("image_url")),
        (all, "paper.pdf", PDF, Some("file")),
        (all, "moving.gif", ANIMATED_GIF, None),
        (vision, "picture.png", PNG, Some("image_url")),
        (vision, "paper.pdf", PDF, None),
        (text, "picture.png", PNG, None),
        (unreported, "picture.png", PNG, None),
        (unreported, "paper.pdf", PDF, None),
        (savant, "picture.png", PNG, Some("image_url")),
        (savant, "paper.pdf", PDF, Some("file")),
        (muted, "picture.png", PNG, None),
        (muted, "paper.pdf", PDF, None),
    ];
    let (server, client) = mock_provider(ResponseTemplate::new(400)).await;
    for (target, filename, bytes, _) in cases {
        let path = write(uploads.path(), filename, bytes);
        let message = outgoing(&path, *target, uploads.path());
        let _ = send(&client, target.model, vec![message]).await;
    }
    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), cases.len());
    for ((target, filename, bytes, native), body) in cases.iter().zip(bodies) {
        let model = target.model;
        let encoded = b64(bytes);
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
        let image_data = format!("data:image/png;base64,{encoded}");
        let pdf_data = format!("data:application/pdf;base64,{encoded}");
        match native {
            Some("input_image") => {
                assert_eq!(resp_part("input_image")["image_url"], image_data, "{model}");
            }
            Some("input_file") => {
                let part = resp_part("input_file");
                assert_eq!(part["filename"], *filename, "{model}");
                assert_eq!(part["file_data"], pdf_data, "{model}");
            }
            Some("image_url") => {
                assert_eq!(content[0]["type"], "image_url", "{model}: {body}");
                assert_eq!(content[0]["image_url"]["url"], image_data, "{model}");
            }
            Some(_) => {
                assert_eq!(content[0]["type"], "file", "{model}: {body}");
                assert_eq!(content[0]["file"]["filename"], *filename, "{model}");
                assert_eq!(content[0]["file"]["file_data"], pdf_data, "{model}");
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
    let target = MediaTarget {
        model: "openai::vendor/reader",
        reported: crate::media_capabilities::Modalities::from_names(&["file"]),
        user: Default::default(),
    };
    let part = binary("application/pdf", PDF, None);
    let out = prepare_binaries_for_provider(vec![part], target, "/unused", &[]);
    let binary = out[0].as_binary().expect("reported file reads natively");
    assert_eq!(binary.name.as_deref(), Some("document.pdf"));
}

#[tokio::test]
async fn responses_native_pdf_requires_known_vision_model_on_wire() {
    use base64::Engine as _;
    let uploads = tempfile::tempdir().unwrap();
    write(uploads.path(), "paper.pdf", PDF);
    write(uploads.path(), "picture.png", PNG);
    let (server, client) = mock_provider(ResponseTemplate::new(400)).await;
    for (model, file) in [
        ("openai_resp::gpt-4o", "paper.pdf"),
        ("openai_resp::gpt-5.2", "paper.pdf"),
        ("openai_resp::gpt-4o-mini", "paper.pdf"),
        ("openai_resp::o3-mini", "picture.png"),
        ("openai_resp::gpt-4o", "picture.png"),
        ("openai_resp::gpt-4o-mini", "picture.png"),
    ] {
        let message = outgoing(&uploads.path().join(file), model, uploads.path());
        let _ = send(&client, model, vec![message]).await;
    }
    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), 6);
    for (index, body) in bodies.iter().enumerate() {
        let content = &body["input"][0]["content"];
        match index {
            0..=2 => {
                assert_eq!(content[0]["type"], "input_file", "{body}");
                let data = content[0]["file_data"].as_str().unwrap();
                let encoded = data.strip_prefix("data:application/pdf;base64,").unwrap();
                let decoded = base64::engine::general_purpose::STANDARD.decode(encoded);
                assert_eq!(decoded.unwrap(), PDF);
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
    let uploads = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let image = write(uploads.path(), "image.png", PNG);
    let document = write(uploads.path(), "paper.pdf", PDF);
    let gif = write(uploads.path(), "motion.gif", ANIMATED_GIF);
    let midi = write(
        uploads.path(),
        "music.mid",
        b"MThd\0\0\0\x06\0\0\0\x01\0\x60",
    );
    let (server, client) = mock_provider(ResponseTemplate::new(400)).await;
    let mut cases = Vec::new();
    for suffix in ["sol", "terra", "luna", "astra"] {
        let model = format!("openai_resp::gpt-6-{suffix}");
        cases.push((model.clone(), image.clone(), Some(PNG), "input_image"));
        cases.push((model.clone(), document.clone(), Some(PDF), "input_file"));
        cases.push((model.clone(), gif.clone(), None, ""));
        cases.push((model.clone(), midi.clone(), None, ""));
    }
    cases.push(("openai::gpt-6-sol".into(), image.clone(), None, ""));
    cases.push(("openai_resp::gpt-6-solar".into(), image.clone(), None, ""));
    for (model, file, bytes, _) in &cases {
        let message = outgoing(file, model, uploads.path());
        let part = &message.content.parts()[0];
        assert_eq!(part.as_binary().is_some(), bytes.is_some(), "{model}");
        if bytes.is_none() {
            let reference = part.as_text().unwrap();
            assert!(reference.contains(file.to_str().unwrap()), "{model}");
        }
        let _ = send(&client, model, vec![message]).await;
    }
    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), cases.len());
    for ((model, file, bytes, kind), body) in cases.iter().zip(bodies) {
        let content = &body["input"][0]["content"];
        if let Some(expected) = bytes {
            assert_eq!(content[0]["type"], *kind, "{model}: {body}");
            let field = if *kind == "input_file" {
                "file_data"
            } else {
                "image_url"
            };
            let data = content[0][field].as_str().unwrap();
            let encoded = data.split("base64,").nth(1).unwrap();
            let decoded = base64::engine::general_purpose::STANDARD.decode(encoded);
            assert_eq!(decoded.unwrap(), *expected, "{model}");
        } else if model.starts_with("openai_resp::") {
            let wire = body.to_string();
            assert!(wire.contains(file.to_str().unwrap()), "{model}: {body}");
            assert!(!wire.contains("base64,"), "{model}: {body}");
        }
    }
    let source = source_file(external.path(), "tool.png", PNG);
    for (model, native) in [
        ("openai_resp::gpt-6-sol", true),
        ("openai_resp::gpt-6-solar", false),
        ("openai::gpt-6-sol", false),
    ] {
        let tool = prepare_binaries_for_provider(
            attach(Path::new(&source)),
            model,
            uploads.path().to_str().unwrap(),
            std::slice::from_ref(&source),
        );
        assert_eq!(tool[0].as_binary().is_some(), native, "{model}");
        if !native {
            assert!(tool[0].as_text().unwrap().contains(&source));
        }
        let (replaced, replayed) = replay(model, "image/png", PNG, "image.png", uploads.path());
        assert_eq!(replaced, usize::from(!native));
        let part = &replayed.content.parts()[0];
        assert_eq!(part.as_binary().is_some(), native);
        if !native {
            assert!(part.as_text().unwrap().contains(image.to_str().unwrap()));
        }
    }
}

#[tokio::test]
async fn responses_midi_initial_and_replay_never_send_file_data() {
    let model = "openai_resp::gpt-5.2";
    let uploads = tempfile::tempdir().unwrap();
    let path = write(
        uploads.path(),
        "tune.mid",
        b"MThd\0\0\0\x06\0\x01\0\x01\0\x60MTrk\0\0\0\x04\0\xff\x2f\0",
    );
    let uploads_dir = uploads.path().to_str().unwrap();
    let (history, sent) = split_binary_message(attach(&path), model, uploads_dir, &[], &[]);
    let mut replay = vec![history];
    normalize_replayed_binaries_for_provider(&mut replay, model, uploads_dir);
    let (server, client) = mock_provider(ResponseTemplate::new(400)).await;
    for message in [sent, replay.remove(0)] {
        let _ = send(&client, model, vec![message]).await;
    }
    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), 2);
    for body in bodies {
        let wire = body.to_string();
        assert!(
            !wire.contains("file_data"),
            "unsupported MIDI on wire: {body}"
        );
        assert!(
            wire.contains(path.to_str().unwrap()) || wire.contains("[File: tune.mid (audio/mid)]"),
            "missing accessible upload reference: {body}"
        );
    }
}
