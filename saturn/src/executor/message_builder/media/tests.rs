use super::fixtures::*;
use super::*;

/// A binary carrying real bytes for PNG and PDF, placeholder bytes otherwise.
fn binary_part(content_type: &str, name: &str) -> ContentPart {
    let bytes = match content_type {
        "image/png" => PNG,
        "application/pdf" => PDF,
        _ => b"fake",
    };
    binary(content_type, bytes, Some(name))
}

fn is_binary(part: &ContentPart) -> bool {
    matches!(part, ContentPart::Binary(_))
}

#[track_caller]
fn text(part: &ContentPart) -> &str {
    part.as_text()
        .unwrap_or_else(|| panic!("expected a text reference, got {part:?}"))
}

/// Text-only or unverified routes degrade a binary to a reference whose
/// hint fits the type; a reference never claims the model is blind or deaf.
#[test]
fn unsupported_binaries_degrade_to_type_matched_references() {
    let dir = tempfile::tempdir().unwrap();
    let report = source_file(dir.path(), "report.pdf", b"%PDF-1.4 fake");
    let shot = source_file(dir.path(), "shot.png", b"PNG");
    let uploads = dir.path().to_string_lossy();
    type Case<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], &'a [&'a str]);
    let cases: [Case; 7] = [
        (
            "openai::kimi-k2.6",
            "application/pdf",
            "report.pdf",
            &[
                "report.pdf",
                "application/pdf",
                "pdftotext",
                "did not send this PDF natively",
                &report,
            ],
            &["read_upload"],
        ),
        (
            "openai::kimi-k2.6",
            "application/octet-stream",
            "data.bin",
            &["data.bin", "shell tools"],
            &["pdftotext"],
        ),
        (
            "deepseek::deepseek-v4-flash",
            "image/png",
            "shot.png",
            &[
                "shot.png",
                "image/png",
                &shot,
                "did not send this image/png natively",
            ],
            &["can't see images", "shell tools"],
        ),
        (
            "deepseek::deepseek-v4-pro",
            "audio/wav",
            "clip.wav",
            &["did not send this audio/wav natively"],
            &["can't hear audio"],
        ),
        (
            "deepseek::deepseek-flash",
            "audio/mpeg",
            "clip.mp3",
            &["did not send this audio/mpeg natively"],
            &[],
        ),
        (
            "openai::kimi-k2.6",
            "audio/mpeg",
            "clip.mp3",
            &["clip.mp3"],
            &[],
        ),
        (
            "::totally-unknown-model",
            "application/pdf",
            "report.pdf",
            &["report.pdf"],
            &[],
        ),
    ];
    for (model, mime, name, present, absent) in cases {
        let parts = vec![
            ContentPart::Text("see attached".into()),
            binary_part(mime, name),
        ];
        let out = prepare_binaries_for_provider(parts, model, &uploads, &[]);
        assert!(matches!(&out[0], ContentPart::Text(t) if t == "see attached"));
        let reference = text(&out[1]);
        for needle in present {
            assert!(reference.contains(needle), "{model} {mime}: {reference}");
        }
        for needle in absent {
            assert!(!reference.contains(needle), "{model} {mime}: {reference}");
        }
    }
}

/// Routes that read a type natively keep the binary untouched.
#[test]
fn capable_routes_pass_binaries_through() {
    let pdf = || binary_part("application/pdf", "report.pdf");
    let png = || binary_part("image/png", "shot.png");
    let cases = [
        ("openai::kimi-k2.6", png(), "vision model keeps the image"),
        (
            "deepseek::deepseek-flash",
            png(),
            "DeepSeek flash keeps images",
        ),
        ("claude-opus-4-8", pdf(), "Anthropic reads PDFs"),
        ("gemini-2.5-pro", pdf(), "Gemini reads PDFs"),
        ("claude-opus-4-8", png(), "Anthropic keeps images"),
        ("anthropic::claude-opus-4-8", png(), "namespaced Anthropic"),
        ("deepseek-flash", png(), "bare DeepSeek"),
    ];
    for (model, part, why) in cases {
        let out = prepare_binaries_for_provider(vec![part], model, "/unused", &[]);
        assert!(is_binary(&out[0]), "{why}: {model}: {out:?}");
    }
}

/// Every binary, passed through or not, consumes its own source-path slot.
#[test]
fn source_paths_stay_aligned_with_their_binaries() {
    let images = tempfile::tempdir().unwrap();
    let docs = tempfile::tempdir().unwrap();
    let img = source_file(images.path(), "shot.png", b"PNG");
    let pdf = source_file(docs.path(), "doc.pdf", b"%PDF");
    for (model, image_native) in [
        ("deepseek::deepseek-v4-flash", false),
        ("openai::kimi-k2.6", true),
    ] {
        let parts = vec![
            binary_part("image/png", "shot.png"),
            binary_part("application/pdf", "doc.pdf"),
        ];
        let out = prepare_binaries_for_provider(parts, model, "", &[img.clone(), pdf.clone()]);
        assert_eq!(is_binary(&out[0]), image_native, "{model}");
        if !image_native {
            assert!(text(&out[0]).contains(&img), "{model}");
        }
        assert!(text(&out[1]).contains(&pdf), "{model}");
        assert!(!text(&out[1]).contains(&img), "{model}: no borrowed slot");
    }
}

#[test]
fn pdf_extraction_hint_shell_quotes_paths_with_a_single_quote() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "it's.pdf", b"%PDF-1.4 fake");
    let parts = vec![binary_part("application/pdf", "it's.pdf")];
    let uploads = dir.path().to_string_lossy();
    let out = prepare_binaries_for_provider(parts, "openai::kimi-k2.6", &uploads, &[]);
    assert!(
        text(&out[0]).contains(r"'\''"),
        "single quote POSIX-escaped"
    );
}

#[test]
fn source_path_is_preferred_over_uploads_dir_reconstruction() {
    let real = tempfile::tempdir().unwrap();
    let uploads = tempfile::tempdir().unwrap();
    let real_abs = source_file(real.path(), "report.pdf", b"%PDF real");
    let decoy = source_file(uploads.path(), "report.pdf", b"%PDF decoy");
    let parts = vec![binary_part("application/pdf", "report.pdf")];
    let out = prepare_binaries_for_provider(
        parts,
        "openai::kimi-k2.6",
        &uploads.path().to_string_lossy(),
        std::slice::from_ref(&real_abs),
    );
    let reference = text(&out[0]);
    assert!(
        reference.contains(&real_abs),
        "uses source path: {reference}"
    );
    assert!(
        !reference.contains(&decoy),
        "not the uploads decoy: {reference}"
    );
}

#[test]
fn tool_history_keeps_actual_source_path_for_replay() {
    let real = tempfile::tempdir().unwrap();
    let uploads = tempfile::tempdir().unwrap();
    let path = write(real.path(), "data.zzzx", b"\xff\x00");
    write(uploads.path(), "data.zzzx", b"decoy");
    let parts = vec![binary_part("application/octet-stream", "data.zzzx")];
    let msg = tool_binary_history_references(
        &parts,
        uploads.path().to_str().unwrap(),
        &[path.to_string_lossy().into_owned()],
    );
    let reference = text(&msg.content.parts()[0]);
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
    let png = write(uploads.path(), "image.png", PNG);
    let midi = write(
        uploads.path(),
        "score.mid",
        b"MThd\0\0\0\x06\0\x01\0\x01\0\x60\xff",
    );
    let paths = [
        png.to_string_lossy().into_owned(),
        midi.to_string_lossy().into_owned(),
    ];
    let parts = vec![attach(&png).remove(0), attach(&midi).remove(0)];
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
            let reference = text(&replay[0].content.parts()[index]);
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

/// History always stores a base64-free placeholder; the outgoing copy is
/// the extraction reference or, where the route reads it, the binary.
#[test]
fn split_binary_message_persists_placeholder_and_routes_outgoing() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "report.pdf", b"%PDF-1.4 fake");
    let uploads = dir.path().to_string_lossy();
    let label = ["report.pdf".to_string()];
    let pdf = binary_part("application/pdf", "report.pdf");
    for (model, native) in [("openai::kimi-k2.6", false), ("claude-opus-4-8", true)] {
        let parts = vec![pdf.clone()];
        let (history, outgoing) = split_binary_message(parts, model, &uploads, &label, &[]);
        let placeholder = text(&history.content.parts()[0]);
        assert!(placeholder.contains("[File: report.pdf"), "{placeholder}");
        assert!(!placeholder.contains("pdftotext"), "{placeholder}");
        assert!(!history.content.parts().iter().any(is_binary), "{model}");
        let sent = &outgoing.content.parts()[0];
        assert_eq!(is_binary(sent), native, "{model}");
        if !native {
            assert!(text(sent).contains("pdftotext"), "{model}");
        }
    }
}

/// An inlined text attachment yields no Binary, so positional labels would
/// misname the image: with no labels each binary is named by its own name.
#[test]
fn strip_with_no_labels_names_binaries_from_binary_name_not_position() {
    let parts = vec![
        ContentPart::Text("\n--- File: notes.md ---\nhello\n--- End file ---".to_string()),
        binary_part("image/png", "img.png"),
    ];
    let (history, _) = split_binary_message(parts, "claude-opus-4-8", "", &[], &[]);
    let texts = history.content.texts();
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
        let path = write(uploads.path(), name, bytes);
        let parts = attach(&path);
        if name.ends_with(".zzzx") {
            let reference = text(&parts[0]);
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
        let h = text(&history.content.parts()[0]);
        assert!(h.contains(name) && h.contains(mime), "{h}");
        let reference = text(&outgoing.content.parts()[0]);
        assert!(reference.contains(path.to_str().unwrap()), "{reference}");
        assert!(reference.contains(mime), "{reference}");
    }
}

#[test]
fn unsupported_replayed_binary_after_model_switch_is_a_reference() {
    let uploads = tempfile::tempdir().unwrap();
    let bytes = b"MThd\0\0\0\x06\0\x01\0\x01\0\x60\xff";
    write(uploads.path(), "score.mid", bytes);
    for model in [
        "openai_resp::gpt-5.2",
        "claude-opus-4-8",
        "gemini::gemini-3.7-flash",
    ] {
        let (replaced, replayed) = replay(model, "audio/mid", bytes, "score.mid", uploads.path());
        assert_eq!(replaced, 1);
        let reference = text(&replayed.content.parts()[0]);
        assert!(
            reference.contains(uploads.path().to_str().unwrap()),
            "{model}: {reference}"
        );
        assert!(reference.contains("audio/mid"), "{model}: {reference}");
    }
}

#[test]
fn animated_gif_is_native_only_where_full_animation_is_supported() {
    for model in [
        "claude-opus-4-8",
        "openai_resp::gpt-4o",
        "openai::gpt-4o",
        "deepseek::deepseek-flash",
        "openai::kimi-k3",
    ] {
        let prepare = |bytes: &[u8]| {
            let part = binary("image/gif", bytes, Some("image.gif"));
            prepare_binaries_for_provider(vec![part], model, "/unused", &[])
        };
        assert!(is_binary(&prepare(STATIC_GIF)[0]), "{model} static");
        let animation = prepare(ANIMATED_GIF);
        assert_eq!(
            is_binary(&animation[0]),
            model == "openai::kimi-k3",
            "{model} animation"
        );
        let truncated = prepare(&STATIC_GIF[..STATIC_GIF.len() - 1]);
        assert!(!is_binary(&truncated[0]), "{model} truncated");
    }
}

#[test]
fn mixed_history_consumes_labels_only_for_binaries_then_falls_back_to_names() {
    let pdf = |name| binary_part("application/pdf", name);
    let parts = vec![
        ContentPart::Text("before".into()),
        pdf("one.pdf"),
        ContentPart::Text("between".into()),
        pdf("two.pdf"),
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
