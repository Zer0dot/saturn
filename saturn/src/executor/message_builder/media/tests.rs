use super::super::resolve_attachment;
use super::*;

fn binary_part(content_type: &str, name: &str) -> ContentPart {
    use base64::Engine as _;
    use genai::chat::Binary;
    let bytes: &[u8] = match content_type {
        "image/png" => include_bytes!("../../../../tests/fixtures/deepseek_image/one_pixel.png"),
        "application/pdf" => {
            include_bytes!("../../../../tests/fixtures/anthropic_attachments/minimal.pdf")
        }
        _ => b"fake",
    };
    ContentPart::Binary(Binary::from_base64(
        content_type.to_string(),
        base64::engine::general_purpose::STANDARD.encode(bytes),
        Some(name.to_string()),
    ))
}

fn pdf_part(name: &str) -> ContentPart {
    use base64::Engine as _;
    use genai::chat::Binary;
    let encoded = base64::engine::general_purpose::STANDARD.encode(include_bytes!(
        "../../../../tests/fixtures/anthropic_attachments/minimal.pdf"
    ));
    ContentPart::Binary(Binary::from_base64(
        "application/pdf",
        encoded,
        Some(name.to_string()),
    ))
}

fn is_binary(part: &ContentPart) -> bool {
    matches!(part, ContentPart::Binary(_))
}

#[test]
fn openai_adapter_degrades_pdf_to_bash_extraction_reference() {
    // Moonshot/Kimi (OpenAI adapter) rejects the `{"type":"file"}` part a
    // PDF Binary serializes to — must degrade to a text reference with
    // the absolute path + a pdftotext hint.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("report.pdf"), b"%PDF-1.4 fake").unwrap();
    let abs = std::fs::canonicalize(dir.path().join("report.pdf")).unwrap();
    let parts = vec![
        ContentPart::Text("see attached".into()),
        binary_part("application/pdf", "report.pdf"),
    ];
    let out = prepare_binaries_for_provider(
        parts,
        "openai::kimi-k2.6",
        &dir.path().to_string_lossy(),
        &[],
    );
    assert!(matches!(&out[0], ContentPart::Text(t) if t == "see attached"));
    let t = match &out[1] {
        ContentPart::Text(t) => t,
        other => panic!("expected text reference, got {other:?}"),
    };
    assert!(t.contains("report.pdf"), "names the file: {t}");
    assert!(t.contains("application/pdf"), "names the type: {t}");
    assert!(t.contains("pdftotext"), "hints PDF text extraction: {t}");
    assert!(
        t.contains("did not send this PDF natively"),
        "explains why: {t}"
    );
    // Absolute path so a shell launched from the workspace cwd can reach it.
    assert!(
        t.contains(&*abs.to_string_lossy()),
        "carries the absolute path {}: {t}",
        abs.display()
    );
    assert!(
        !t.contains("read_upload"),
        "must not loop via read_upload: {t}"
    );
}

#[test]
fn openai_adapter_uses_generic_hint_for_non_pdf_binary() {
    // Non-PDF documents can't use pdftotext; the hint stays generic.
    let parts = vec![binary_part("application/octet-stream", "data.bin")];
    let out = prepare_binaries_for_provider(parts, "openai::kimi-k2.6", "/no/such/dir", &[]);
    let t = match &out[0] {
        ContentPart::Text(t) => t,
        other => panic!("expected text reference, got {other:?}"),
    };
    assert!(t.contains("data.bin"));
    assert!(!t.contains("pdftotext"), "no pdftotext for non-PDF: {t}");
    assert!(t.contains("shell tools"), "generic shell hint: {t}");
}

#[test]
fn text_only_model_degrades_image_to_a_path_reference() {
    // DeepSeek 400s on the `image_url` part an image Binary serializes to
    // ("unknown variant `image_url`, expected `text`") — degrade instead.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("shot.png"), b"PNG").unwrap();
    let abs = std::fs::canonicalize(dir.path().join("shot.png")).unwrap();
    let parts = vec![binary_part("image/png", "shot.png")];
    let out = prepare_binaries_for_provider(
        parts,
        "deepseek::deepseek-v4-flash",
        &dir.path().to_string_lossy(),
        &[],
    );
    let t = match &out[0] {
        ContentPart::Text(t) => t,
        other => panic!("expected text reference, got {other:?}"),
    };
    assert!(t.contains("shot.png"));
    assert!(t.contains("image/png"));
    assert!(t.contains(&*abs.to_string_lossy()), "carries the path: {t}");
    assert!(
        t.contains("did not send this image/png natively"),
        "explains routing: {t}"
    );
    assert!(
        !t.contains("can't see images"),
        "no model-blindness claim: {t}"
    );
    assert!(!t.contains("shell tools"), "no bogus shell hint: {t}");
}

#[test]
fn text_only_model_degrades_audio_too() {
    let parts = vec![binary_part("audio/wav", "clip.wav")];
    let out =
        prepare_binaries_for_provider(parts, "deepseek::deepseek-v4-pro", "/no/such/dir", &[]);
    let t = match &out[0] {
        ContentPart::Text(t) => t,
        other => panic!("expected text reference, got {other:?}"),
    };
    assert!(
        t.contains("did not send this audio/wav natively"),
        "audio routing: {t}"
    );
    assert!(
        !t.contains("can't hear audio"),
        "no model-deafness claim: {t}"
    );
}

#[test]
fn text_only_model_keeps_source_paths_aligned_when_both_degrade() {
    // With media degrading too, every binary consumes a source-path slot;
    // a misaligned `bin_idx` would hand the PDF the image's path.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("shot.png"), b"PNG").unwrap();
    std::fs::write(dir.path().join("doc.pdf"), b"%PDF").unwrap();
    let img = std::fs::canonicalize(dir.path().join("shot.png")).unwrap();
    let pdf = std::fs::canonicalize(dir.path().join("doc.pdf")).unwrap();
    let parts = vec![
        binary_part("image/png", "shot.png"),
        binary_part("application/pdf", "doc.pdf"),
    ];
    let out = prepare_binaries_for_provider(
        parts,
        "deepseek::deepseek-v4-flash",
        "",
        &[
            img.to_string_lossy().into_owned(),
            pdf.to_string_lossy().into_owned(),
        ],
    );
    let texts: Vec<&String> = out
        .iter()
        .map(|p| match p {
            ContentPart::Text(t) => t,
            other => panic!("expected every binary degraded, got {other:?}"),
        })
        .collect();
    assert!(texts[0].contains(&*img.to_string_lossy()));
    assert!(texts[1].contains(&*pdf.to_string_lossy()));
    assert!(!texts[1].contains(&*img.to_string_lossy()));
}

#[test]
fn vision_capable_openai_adapter_still_passes_images_through() {
    // Only text-only models degrade media; Kimi keeps the image part.
    let parts = vec![binary_part("image/png", "shot.png")];
    let out = prepare_binaries_for_provider(parts, "openai::kimi-k2.6", "/no/such/dir", &[]);
    assert!(is_binary(&out[0]), "image passes through on a vision model");
}

#[test]
fn source_paths_stay_aligned_when_an_image_precedes_a_document() {
    // `bin_idx` must advance on EVERY binary (image included) so a
    // passed-through image doesn't shift the doc's source-path index —
    // a regression here would attribute the image's path to the PDF.
    let imgdir = tempfile::tempdir().unwrap();
    std::fs::write(imgdir.path().join("shot.png"), b"PNG").unwrap();
    let img_abs = std::fs::canonicalize(imgdir.path().join("shot.png")).unwrap();
    let pdfdir = tempfile::tempdir().unwrap();
    std::fs::write(pdfdir.path().join("doc.pdf"), b"%PDF").unwrap();
    let pdf_abs = std::fs::canonicalize(pdfdir.path().join("doc.pdf")).unwrap();

    let parts = vec![
        binary_part("image/png", "shot.png"),
        binary_part("application/pdf", "doc.pdf"),
    ];
    // source_paths is 1:1 with binary parts: [image, pdf].
    let out = prepare_binaries_for_provider(
        parts,
        "openai::kimi-k2.6",
        "",
        &[
            img_abs.to_string_lossy().into_owned(),
            pdf_abs.to_string_lossy().into_owned(),
        ],
    );
    assert!(is_binary(&out[0]), "image passes through");
    let t = match &out[1] {
        ContentPart::Text(t) => t,
        other => panic!("expected degraded pdf, got {other:?}"),
    };
    assert!(
        t.contains(&*pdf_abs.to_string_lossy()),
        "pdf reference uses its own source path: {t}"
    );
    assert!(
        !t.contains(&*img_abs.to_string_lossy()),
        "pdf must not borrow the image's source slot: {t}"
    );
}

#[test]
fn pdf_extraction_hint_shell_quotes_paths_with_a_single_quote() {
    // A filename containing `'` (legal on Linux) must not break the hint's
    // `pdftotext '<path>'` command — POSIX-escape it as `'\''`.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("it's.pdf"), b"%PDF-1.4 fake").unwrap();
    let parts = vec![binary_part("application/pdf", "it's.pdf")];
    let out = prepare_binaries_for_provider(
        parts,
        "openai::kimi-k2.6",
        &dir.path().to_string_lossy(),
        &[],
    );
    let t = match &out[0] {
        ContentPart::Text(t) => t,
        other => panic!("expected text reference, got {other:?}"),
    };
    // The escaped quote sequence is present; no bare `'s.pdf'` that would
    // close the shell quote early.
    assert!(t.contains(r"'\''"), "single quote POSIX-escaped: {t}");
}

#[test]
fn source_path_is_preferred_over_uploads_dir_reconstruction() {
    // A tool-returned binary whose real file lives outside uploads must
    // reference THAT file, not a same-named one reconstructed under uploads.
    let real = tempfile::tempdir().unwrap();
    std::fs::write(real.path().join("report.pdf"), b"%PDF real").unwrap();
    let real_abs = std::fs::canonicalize(real.path().join("report.pdf")).unwrap();
    // A decoy with the same basename sits in uploads_dir — must NOT win.
    let uploads = tempfile::tempdir().unwrap();
    std::fs::write(uploads.path().join("report.pdf"), b"%PDF decoy").unwrap();
    let decoy_abs = std::fs::canonicalize(uploads.path().join("report.pdf")).unwrap();

    let parts = vec![binary_part("application/pdf", "report.pdf")];
    let out = prepare_binaries_for_provider(
        parts,
        "openai::kimi-k2.6",
        &uploads.path().to_string_lossy(),
        &[real_abs.to_string_lossy().into_owned()],
    );
    let t = match &out[0] {
        ContentPart::Text(t) => t,
        other => panic!("expected text reference, got {other:?}"),
    };
    assert!(
        t.contains(&*real_abs.to_string_lossy()),
        "uses source path: {t}"
    );
    assert!(
        !t.contains(&*decoy_abs.to_string_lossy()),
        "must not use the same-named uploads decoy: {t}"
    );
}

#[test]
fn tool_history_keeps_actual_source_path_for_replay() {
    let real = tempfile::tempdir().unwrap();
    let uploads = tempfile::tempdir().unwrap();
    let path = real.path().join("data.zzzx");
    std::fs::write(&path, b"\xff\x00").unwrap();
    std::fs::write(uploads.path().join("data.zzzx"), b"decoy").unwrap();
    let parts = vec![binary_part("application/octet-stream", "data.zzzx")];
    let msg = tool_binary_history_references(
        &parts,
        uploads.path().to_str().unwrap(),
        &[path.to_string_lossy().into_owned()],
    );
    let reference = msg.content.parts()[0].as_text().unwrap();
    assert!(reference.contains(path.to_str().unwrap()), "{reference}");
    assert!(
        !reference.contains(uploads.path().to_str().unwrap()),
        "{reference}"
    );
    assert!(!serde_json::to_string(&msg).unwrap().contains("ZmFrZQ=="));
}

#[test]
fn tool_binary_history_stays_model_neutral_across_replay() {
    let uploads = tempfile::tempdir().unwrap();
    let png = uploads.path().join("image.png");
    let midi = uploads.path().join("score.mid");
    std::fs::write(
        &png,
        include_bytes!("../../../../tests/fixtures/deepseek_image/one_pixel.png"),
    )
    .unwrap();
    std::fs::write(&midi, b"MThd\0\0\0\x06\0\x01\0\x01\0\x60\xff").unwrap();
    let paths = [
        png.to_string_lossy().into_owned(),
        midi.to_string_lossy().into_owned(),
    ];
    let parts = vec![
        resolve_attachment(&paths[0]).unwrap().remove(0),
        resolve_attachment(&paths[1]).unwrap().remove(0),
    ];
    let native = prepare_binaries_for_provider(
        vec![parts[0].clone()],
        "openai_resp::gpt-4o",
        uploads.path().to_str().unwrap(),
        &paths[..1],
    );
    assert!(native[0].as_binary().is_some());
    let retained = tool_binary_history_references(&parts, uploads.path().to_str().unwrap(), &paths);
    for model in [
        "openai_resp::gpt-4o",
        "openai_resp::o3-mini",
        "claude-opus-4-8",
    ] {
        let persisted = serde_json::to_string(&retained).unwrap();
        let mut replay = vec![serde_json::from_str::<ChatMessage>(&persisted).unwrap()];
        normalize_replayed_binaries_for_provider(
            &mut replay,
            model,
            uploads.path().to_str().unwrap(),
        );
        for (index, mime) in ["image/png", "audio/mid"].iter().enumerate() {
            let reference = replay[0].content.parts()[index].as_text().unwrap();
            assert!(
                reference.contains(&paths[index]) && reference.contains(mime),
                "{model}: {reference}"
            );
            assert!(
                !reference.contains("this model can't")
                    && !reference.contains("vision-capable")
                    && !reference.contains("audio-capable"),
                "{model}: {reference}"
            );
        }
    }
}

#[test]
fn split_binary_message_persists_placeholder_but_degrades_outgoing() {
    // The invariant both call sites depend on: history stores a base64-free
    // placeholder while the outgoing copy degrades to an extraction reference.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("report.pdf"), b"%PDF-1.4 fake").unwrap();
    let parts = vec![binary_part("application/pdf", "report.pdf")];
    let (history, outgoing) = split_binary_message(
        parts,
        "openai::kimi-k2.6",
        &dir.path().to_string_lossy(),
        &["report.pdf".to_string()],
        &[],
    );
    // History: a placeholder, no binary, no extraction hint (just the label).
    let h = match history.content.parts().first() {
        Some(ContentPart::Text(t)) => t.clone(),
        other => panic!("history should be a text placeholder, got {other:?}"),
    };
    assert!(h.contains("[File: report.pdf"), "history label: {h}");
    assert!(
        !h.contains("pdftotext"),
        "history is not the extraction hint: {h}"
    );
    // Outgoing: degraded to the extraction reference, also no binary.
    let o = match outgoing.content.parts().first() {
        Some(ContentPart::Text(t)) => t.clone(),
        other => panic!("outgoing should be degraded text, got {other:?}"),
    };
    assert!(
        o.contains("pdftotext"),
        "outgoing is the extraction hint: {o}"
    );
    assert!(
        !history.content.parts().iter().any(is_binary)
            && !outgoing.content.parts().iter().any(is_binary),
        "neither copy may carry the raw binary"
    );
}

#[test]
fn strip_with_no_labels_names_binaries_from_binary_name_not_position() {
    // Mixed send [notes.md, img.png]: the text file inlines as a Text part
    // (no Binary), so positional per-attachment labels would hand the
    // image the text file's name and a dead /files/ URL. Pins the helper
    // contract prompt.rs relies on by passing empty strip_labels.
    let parts = vec![
        ContentPart::Text("\n--- File: notes.md ---\nhello\n--- End file ---".to_string()),
        binary_part("image/png", "img.png"),
    ];
    let (history, _) = split_binary_message(parts, "claude-opus-4-8", "", &[], &[]);
    let texts: Vec<&str> = history
        .content
        .parts()
        .iter()
        .filter_map(|p| p.as_text())
        .collect();
    assert!(
        texts
            .iter()
            .any(|t| t.contains("[File: img.png (image/png)]")),
        "binary labeled by its own name: {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.contains("[File: notes.md")),
        "inlined text attachment must not become a placeholder: {texts:?}"
    );
}

#[test]
fn split_binary_message_keeps_binary_outgoing_for_anthropic() {
    // Anthropic ingests documents natively — the outgoing copy keeps the
    // binary, while history still stores the stripped placeholder.
    let parts = vec![pdf_part("report.pdf")];
    let (history, outgoing) = split_binary_message(
        parts,
        "claude-opus-4-8",
        "",
        &["report.pdf".to_string()],
        &[],
    );
    assert!(
        !history.content.parts().iter().any(is_binary),
        "history is always stripped"
    );
    assert!(
        outgoing.content.parts().iter().any(is_binary),
        "Anthropic outgoing keeps the binary"
    );
}

#[test]
fn openai_adapter_keeps_image_but_references_unverified_audio() {
    // Only the image capability is known for this provider/model route.
    let parts = vec![
        binary_part("image/png", "shot.png"),
        binary_part("audio/mpeg", "clip.mp3"),
    ];
    let out = prepare_binaries_for_provider(parts, "openai::kimi-k2.6", "", &[]);
    assert!(is_binary(&out[0]));
    assert!(out[1].as_text().unwrap().contains("clip.mp3"));
}

#[test]
fn deepseek_flash_keeps_images_but_references_audio() {
    let parts = vec![
        binary_part("image/png", "shot.png"),
        binary_part("audio/mpeg", "clip.mp3"),
    ];
    let out = prepare_binaries_for_provider(parts, "deepseek::deepseek-flash", "", &[]);
    assert!(is_binary(&out[0]));
    let audio = out[1]
        .as_text()
        .expect("DeepSeek audio becomes a reference");
    assert!(
        audio.contains("did not send this audio/mpeg natively"),
        "{audio}"
    );
}

#[test]
fn anthropic_and_gemini_pass_pdf_binaries_through() {
    let anthropic =
        prepare_binaries_for_provider(vec![pdf_part("report.pdf")], "claude-opus-4-8", "", &[]);
    assert!(is_binary(&anthropic[0]));

    let gemini = prepare_binaries_for_provider(
        vec![binary_part("application/pdf", "report.pdf")],
        "gemini-2.5-pro",
        "",
        &[],
    );
    assert!(is_binary(&gemini[0]));
}

#[test]
fn anthropic_preserves_images_before_utf8_fallback() {
    let prepared = prepare_binaries_for_provider(
        vec![binary_part("image/png", "shot.png")],
        "claude-opus-4-8",
        "",
        &[],
    );
    assert!(is_binary(&prepared[0]));
}

#[test]
fn unknown_text_bytes_and_midi_are_referenced_without_relabeling() {
    let uploads = tempfile::tempdir().unwrap();
    for (name, bytes, mime) in [
        (
            "notes.zzzx",
            b"plain UTF-8 bytes".as_slice(),
            "application/octet-stream",
        ),
        (
            "ascii.mid",
            b"MThd\0\0\0\x06\0\x01\0\x01\0\x60".as_slice(),
            "audio/mid",
        ),
    ] {
        let path = uploads.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
        if name.ends_with(".zzzx") {
            let reference = parts[0].as_text().unwrap();
            assert!(reference.contains("sha256="));
            assert!(!reference.contains("plain UTF-8 bytes"));
        } else {
            assert!(parts[0].as_binary().is_some());
        }
        let (history, outgoing) = split_binary_message(
            parts,
            "openai_resp::gpt-5.2",
            uploads.path().to_str().unwrap(),
            &[],
            &[],
        );
        let h = history.content.parts()[0].as_text().unwrap();
        assert!(h.contains(name) && h.contains(mime), "{h}");
        let reference = outgoing.content.parts()[0].as_text().unwrap();
        assert!(reference.contains(path.to_str().unwrap()), "{reference}");
        assert!(reference.contains(mime), "{reference}");
    }
}

#[test]
fn unsupported_replayed_binary_after_model_switch_is_a_reference() {
    use base64::Engine as _;
    let uploads = tempfile::tempdir().unwrap();
    let name = "score.mid";
    let bytes = b"MThd\0\0\0\x06\0\x01\0\x01\0\x60\xff";
    std::fs::write(uploads.path().join(name), bytes).unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut messages = vec![ChatMessage::user(MessageContent::from_parts(vec![
        ContentPart::Binary(genai::chat::Binary::from_base64(
            "audio/mid",
            encoded,
            Some(name.into()),
        )),
    ]))];
    for model in [
        "openai_resp::gpt-5.2",
        "claude-opus-4-8",
        "gemini::gemini-3.7-flash",
    ] {
        let mut replay = messages.clone();
        assert_eq!(
            normalize_replayed_binaries_for_provider(
                &mut replay,
                model,
                uploads.path().to_str().unwrap(),
            ),
            1
        );
        let reference = replay[0].content.parts()[0].as_text().unwrap();
        assert!(
            reference.contains(uploads.path().to_str().unwrap()),
            "{model}: {reference}"
        );
        assert!(reference.contains("audio/mid"), "{model}: {reference}");
    }
    messages.clear();
}

#[test]
fn known_namespaced_anthropic_and_bare_deepseek_keep_verified_images() {
    let image = binary_part("image/png", "picture.png");
    for model in ["anthropic::claude-opus-4-8", "deepseek-flash"] {
        let result = prepare_binaries_for_provider(vec![image.clone()], model, "/unused", &[]);
        assert!(is_binary(&result[0]), "{model}: {result:?}");
    }
}

#[test]
fn animated_gif_is_native_only_where_full_animation_is_supported() {
    let static_gif = include_bytes!("../../../../tests/fixtures/media/static.gif");
    let animated_gif = include_bytes!("../../../../tests/fixtures/media/animated.gif");
    for model in [
        "claude-opus-4-8",
        "openai_resp::gpt-4o",
        "openai::gpt-4o",
        "deepseek::deepseek-flash",
        "openai::kimi-k3",
    ] {
        let part = |bytes: &[u8]| {
            use base64::Engine as _;
            ContentPart::Binary(genai::chat::Binary::from_base64(
                "image/gif",
                base64::engine::general_purpose::STANDARD.encode(bytes),
                Some("image.gif".into()),
            ))
        };
        let static_out =
            prepare_binaries_for_provider(vec![part(static_gif)], model, "/unused", &[]);
        assert!(is_binary(&static_out[0]), "{model} static");
        let animation =
            prepare_binaries_for_provider(vec![part(animated_gif)], model, "/unused", &[]);
        assert_eq!(
            is_binary(&animation[0]),
            model == "openai::kimi-k3",
            "{model} animation"
        );
        let truncated = prepare_binaries_for_provider(
            vec![part(&static_gif[..static_gif.len() - 1])],
            model,
            "/unused",
            &[],
        );
        assert!(!is_binary(&truncated[0]), "{model} truncated");
    }
}

#[test]
fn unknown_model_degrades_document_binary() {
    // When the adapter can't be determined, a reference is safer than a
    // hard 400 from an unknown provider.
    let parts = vec![binary_part("application/pdf", "report.pdf")];
    let out = prepare_binaries_for_provider(parts, "::totally-unknown-model", "", &[]);
    assert!(matches!(&out[0], ContentPart::Text(_)));
}

#[test]
fn mixed_history_consumes_labels_only_for_binaries_then_falls_back_to_names() {
    let parts = vec![
        ContentPart::Text("before".into()),
        pdf_part("one.pdf"),
        ContentPart::Text("between".into()),
        pdf_part("two.pdf"),
    ];
    let (history, outgoing) =
        split_binary_message(parts, "claude-opus-4-8", "", &["custom.pdf".into()], &[]);
    assert_eq!(
        history.content.texts(),
        vec![
            "before",
            "[File: custom.pdf (application/pdf)]",
            "between",
            "[File: two.pdf (application/pdf)]"
        ]
    );
    assert!(history.content.binaries().is_empty());
    assert_eq!(outgoing.content.binaries().len(), 2);
    assert_eq!(outgoing.content.texts(), vec!["before", "between"]);
}
