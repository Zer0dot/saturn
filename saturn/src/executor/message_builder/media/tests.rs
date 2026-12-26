use super::fixtures::*;
use super::*;
use crate::media_capabilities::Modalities;
use crate::prefix::media::Blobs;
use crate::prefix::{project, Wire};
use crate::{db, test_support};
use sqlx::SqlitePool;

/// A binary carrying real bytes for PNG and PDF, placeholder bytes otherwise.
fn binary_part(content_type: &str, name: &str) -> ContentPart {
    let bytes = match content_type {
        "image/png" => PNG,
        "application/pdf" => PDF,
        _ => b"fake",
    };
    binary(content_type, bytes, Some(name))
}

fn json(value: &(impl serde::Serialize + ?Sized)) -> String {
    serde_json::to_string(value).unwrap()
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
        let out = prepared(parts, model, &uploads, &[]);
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
        let out = prepared(vec![part], model, "/unused", &[]);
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
        let out = prepared(parts, model, "", &[img.clone(), pdf.clone()]);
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
    let out = prepared(parts, "openai::kimi-k2.6", &uploads, &[]);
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
    let out = prepared(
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

/// A row holds what was sent, base64-free: the extraction reference or,
/// where the route reads the file, its name and a reference to its bytes.
#[test]
fn a_row_holds_what_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "report.pdf", PDF);
    let uploads = dir.path().to_string_lossy();
    let pdf = binary_part("application/pdf", "report.pdf");
    for (model, native) in [("openai::kimi-k2.6", false), ("claude-opus-4-8", true)] {
        let mut history = row(vec![pdf.clone()], model, &uploads, &[]);
        let outgoing = sent(&history);
        assert_eq!(media::detach(&mut history).len(), usize::from(native));
        assert!(!json(&history).contains(&b64(PDF)), "{model}");
        let stored = history.content.parts();
        let sent = &outgoing.content.parts()[0];
        assert!(text(&stored[0]).contains("[File: report.pdf"), "{model}");
        assert_eq!(is_binary(sent), native, "{model}");
        assert_eq!(stored.iter().any(is_binary), native, "{model}");
        if native {
            assert!(!text(&stored[0]).contains("pdftotext"), "{model}");
        } else {
            assert!(text(sent).contains("pdftotext"), "{model}");
            assert_eq!(json(stored), json(outgoing.content.parts()), "{model}");
        }
    }
}

/// An inlined text attachment yields no Binary, so positional labels would
/// misname the image.
#[test]
fn a_label_names_its_own_file_not_one_by_position() {
    let parts = vec![
        ContentPart::Text("\n--- File: notes.md ---\nhello\n--- End file ---".to_string()),
        binary_part("image/png", "img.png"),
    ];
    let history = row(parts, "claude-opus-4-8", "", &[]);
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
        let uploads = uploads.path().to_str().unwrap();
        let row = row(parts, "openai_resp::gpt-5.2", uploads, &[]);
        let reference = text(&row.content.parts()[0]);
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
            prepared(vec![part], model, "/unused", &[])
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

#[tokio::test]
async fn texts_and_labeled_media_keep_their_order() {
    let pdf = |name| binary_part("application/pdf", name);
    let parts = vec![
        ContentPart::Text("before".into()),
        pdf("one.pdf"),
        ContentPart::Text("between".into()),
        pdf("two.pdf"),
    ];
    let model = "claude-opus-4-8";
    let history = row(parts, model, "", &[]);
    let outgoing = sent(&history);
    assert_eq!(
        history.content.texts(),
        vec![
            "before",
            "[File: one.pdf (application/pdf)]",
            "between",
            "[File: two.pdf (application/pdf)]"
        ]
    );
    assert!(!json(&history).contains("Base64"));
    assert_eq!(history.content.binaries().len(), 2);
    assert_eq!(outgoing.content.binaries().len(), 2);
    assert_eq!(outgoing.content.texts(), vec!["before", "between"]);

    let pool = test_support::pool().await;
    let stored = store(&pool, history).await;
    let replayed = replayed(&pool, &stored, model.into()).await;
    assert_eq!(replayed, wire(&outgoing, model, &Blobs::default()));
}

/// The request bytes for `message` on `model`.
fn wire(message: &ChatMessage, model: &str, blobs: &Blobs) -> String {
    let rows = [ChatMessage::system("standing"), message.clone()];
    let wire = Wire {
        provider: None,
        model,
        binding: None,
    };
    json(&project(&rows, wire, blobs))
}

/// Stores `row` as a turn does and returns its JSON.
async fn store(pool: &SqlitePool, mut row: ChatMessage) -> String {
    for blob in media::detach(&mut row) {
        db::put_media_blob(pool, &blob).await.unwrap();
    }
    json(&row)
}

/// The request bytes for `row` with the blobs it names.
async fn wire_stored(pool: &SqlitePool, row: ChatMessage, model: &str) -> String {
    let unread = Blobs::default().unread(std::slice::from_ref(&row));
    wire(&row, model, &Blobs::read(pool, &unread).await.unwrap())
}

/// A `stored` row as a later turn holds it.
fn loaded(stored: &str, target: MediaTarget<'_>) -> ChatMessage {
    let mut rows = vec![serde_json::from_str(stored).unwrap()];
    normalize_replayed_binaries_for_provider(&mut rows, target, "/unused");
    rows.remove(0)
}

/// The request bytes a later turn sends for a `stored` row.
async fn replayed(pool: &SqlitePool, stored: &str, target: MediaTarget<'_>) -> String {
    wire_stored(pool, loaded(stored, target), target.model).await
}

/// `model` with its image input switched by the user.
fn images(model: &str, on: bool) -> MediaTarget<'_> {
    MediaTarget {
        user: Modalities {
            image: Some(on),
            ..Default::default()
        },
        ..model.into()
    }
}

/// Any media, attached or read by a tool, is sent as it was the first time.
#[tokio::test]
async fn a_stored_row_replays_the_bytes_that_were_sent() {
    let pool = test_support::pool().await;
    let dir = tempfile::tempdir().unwrap();
    let uploads = dir.path().to_str().unwrap();
    let files: [(&str, &str, &[u8]); 8] = [
        ("a.png", "image/png", PNG),
        ("a.pdf", "application/pdf", PDF),
        ("a.gif", "image/gif", STATIC_GIF),
        ("moving.gif", "image/gif", ANIMATED_GIF),
        ("moving.webp", "image/webp", ANIMATED_WEBP),
        ("broken.png", "image/png", b"PNG"),
        ("tone.mp3", "audio/mpeg", b"ID3"),
        ("score.mid", "audio/mid", b"MThd"),
    ];
    // The user may quote the label of the file that follows.
    let quoted = ContentPart::Text("[File: a.png (image/png)]".into());
    let mut parts = vec![ContentPart::Text("look".into()), quoted];
    let mut sources = Vec::new();
    for (name, mime, bytes) in files {
        sources.push(source_file(dir.path(), name, bytes));
        parts.push(binary(mime, bytes, Some(name)));
    }
    // Their files do not exist.
    parts.push(binary("application/pdf", PDF, None));
    parts.push(binary("image/png", PNG, Some("gone.png")));

    let vision = MediaTarget {
        reported: Modalities::from_names(&["image", "file"]),
        ..MediaTarget::from("openai::vendor/reader")
    };
    let mut targets = vec![vision];
    targets.extend(
        [
            "claude-opus-4-8",
            "openai_resp::gpt-4o",
            "openai::kimi-k3",
            "gemini::gemini-2.5-pro",
            "deepseek::deepseek-v4-pro",
        ]
        .map(MediaTarget::from),
    );
    for target in targets {
        let model = target.model;
        for sources in [&[][..], &sources] {
            let row = row(parts.clone(), target, uploads, sources);
            let first = wire(&sent(&row), model, &Blobs::default());
            assert_eq!(first.matches("a.png (image/png)]").count(), 1, "{model}");
            let stored = store(&pool, row).await;
            assert_eq!(replayed(&pool, &stored, target).await, first, "{model}");
            let row = serde_json::from_str(&stored).unwrap();
            assert_eq!(wire_stored(&pool, row, model).await, first, "{model}");
        }
    }
}

#[tokio::test]
async fn a_capability_setting_does_not_reach_media_already_sent() {
    let pool = test_support::pool().await;
    for model in ["openai::vendor/custom", "claude-opus-4-8"] {
        for on in [true, false] {
            let part = binary("image/png", PNG, Some("a.png"));
            let row = row(vec![part], images(model, on), "", &[]);
            let first = wire(&sent(&row), model, &Blobs::default());
            assert_eq!(first.contains(&b64(PNG)), on, "{model}");
            let stored = store(&pool, row).await;
            for target in [images(model, on), images(model, !on), model.into()] {
                assert_eq!(replayed(&pool, &stored, target).await, first, "{model}");
            }
        }
    }
}

/// An Ask of a running agent stores the rows that agent loaded.
#[tokio::test]
async fn a_loaded_row_copied_to_a_fork_replays_like_the_original() {
    let pool = test_support::pool().await;
    let dir = tempfile::tempdir().unwrap();
    let uploads = dir.path().to_str().unwrap();
    let path = source_file(dir.path(), "a.gif", ANIMATED_GIF);
    // The user quotes the label of the file that follows.
    let parts = vec![
        ContentPart::Text("[File: a.gif (image/gif)]".into()),
        binary("image/gif", ANIMATED_GIF, Some("a.gif")),
    ];
    let kimi = images("openai::kimi-k3", true);
    let row = row(parts, kimi, uploads, &[]);
    let first = wire(&sent(&row), kimi.model, &Blobs::default());
    let stored = store(&pool, row).await;
    let copy = [(loaded(&stored, kimi), ())];
    let copy = crate::ask_snapshot::public_history_with_metadata(copy);
    let copy = json(&copy[0].0);
    for on in [true, false] {
        let target = images(kimi.model, on);
        assert_eq!(replayed(&pool, &copy, target).await, first, "{on}");
        // Its animation and its path reach a model that cannot play it.
        let claude = images("claude-opus-4-8", on);
        let stand_in = replayed(&pool, &copy, claude).await;
        assert!(!stand_in.contains(&b64(ANIMATED_GIF)) && stand_in.contains(&path));
        assert_eq!(stand_in, replayed(&pool, &stored, claude).await, "{on}");
    }
}

/// The built-in table alone decides for another model, and the text it gets
/// does not depend on the file still being there.
#[tokio::test]
async fn switching_models_and_back_restores_the_bytes() {
    let pool = test_support::pool().await;
    let dir = tempfile::tempdir().unwrap();
    let path = source_file(dir.path(), "a.gif", ANIMATED_GIF);
    let part = binary("image/gif", ANIMATED_GIF, Some("a.gif"));
    let uploads = dir.path().to_str().unwrap();
    let kimi = "openai::kimi-k3";
    let moving = row(vec![part], kimi, uploads, &[]);
    let first = wire(&sent(&moving), kimi, &Blobs::default());
    let stored = store(&pool, moving).await;

    for other in [
        "claude-opus-4-8".into(),
        images("openai::vendor/custom", true),
    ] {
        let before = replayed(&pool, &stored, other).await;
        assert!(before.contains(&path) && before.contains("did not send this image/gif"));
        std::fs::remove_file(&path).ok();
        assert_eq!(replayed(&pool, &stored, other).await, before);
    }
    assert_eq!(replayed(&pool, &stored, kimi.into()).await, first);

    for (from, mime, bytes) in [
        (kimi, "image/png", PNG),
        ("openai_resp::gpt-4o", "Application/PDF", PDF),
    ] {
        let part = binary(mime, bytes, Some("a"));
        let stored = store(&pool, row(vec![part], from, "", &[])).await;
        let claude = replayed(&pool, &stored, "claude-opus-4-8".into()).await;
        assert!(claude.contains(&b64(bytes)) && !claude.contains("[File: "));
    }
}

#[tokio::test]
async fn a_lost_blob_reads_the_same_in_every_request() {
    let pool = test_support::pool().await;
    let part = binary("image/png", PNG, Some("a.png"));
    let stored = store(&pool, row(vec![part], "claude-opus-4-8", "", &[])).await;
    sqlx::query("DELETE FROM media_blobs")
        .execute(&pool)
        .await
        .unwrap();
    for model in ["claude-opus-4-8", "openai_resp::gpt-4o", "openai::kimi-k3"] {
        let gone = "[Historical attachment unavailable: a.png (image/png)]";
        let expected = wire(&ChatMessage::user(gone), model, &Blobs::default());
        let lost = replayed(&pool, &stored, model.into()).await;
        assert_eq!(lost, expected, "{model}");
    }
}

/// A row keeps a payload that cannot be stored apart from it.
#[tokio::test]
async fn a_row_that_was_never_detached_carries_its_own_bytes() {
    let pool = test_support::pool().await;
    let part = binary("image/png", PNG, Some("a.png"));
    let copy = json(&row(vec![part], "claude-opus-4-8", "", &[]));
    let sent = replayed(&pool, &copy, "claude-opus-4-8".into()).await;
    assert!(sent.contains(&b64(PNG)) && !sent.contains("[File: "));
    let sent = replayed(&pool, &copy, "openai_resp::o3-mini".into()).await;
    assert!(!sent.contains(&b64(PNG)) && sent.contains("a.png"));
}
