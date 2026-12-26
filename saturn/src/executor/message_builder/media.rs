//! Provider media routing: what a model gets for a file, and what its row keeps.

use crate::executor::{gif, png, webp};
use crate::media_capabilities::{animation_mode, supports_native, AnimationMode, MediaTarget};
use crate::prefix::media::{self, MediaNote, NOT_SENT};
use genai::chat::{Binary, BinarySource, ChatMessage, ContentPart};

/// The parts of the row that holds a turn's files, or those its tools read:
/// media as it is sent to `model`, or the text `model` gets instead.
pub(in crate::executor) fn row_of_media<'m>(
    parts: Vec<ContentPart>,
    model: impl Into<MediaTarget<'m>>,
    uploads_dir: &str,
    source_paths: &[String],
) -> Vec<ContentPart> {
    let model = model.into();
    let mut sources = source_paths.iter();
    let mut row = Vec::with_capacity(parts.len());
    for part in parts {
        let ContentPart::Binary(binary) = part else {
            row.push(part);
            continue;
        };
        let path = existing_path(&binary, uploads_dir, sources.next());
        match native(binary, model) {
            Ok((binary, animated)) => {
                let label = media::label(binary.name.as_deref(), &binary.content_type);
                let note = MediaNote {
                    sent_to: Some(model.model.to_string()),
                    path,
                    animated,
                    ..Default::default()
                };
                row.extend(media::row_parts(binary, label, &note));
            }
            Err(binary) => row.push(ContentPart::Text(stand_in(&binary, path.as_deref()))),
        }
    }
    row
}

/// The media as `model` reads it natively, and whether it is animated; else
/// the untouched binary.
fn native(binary: Binary, model: MediaTarget<'_>) -> Result<(Binary, bool), Binary> {
    let mime = &binary.content_type;
    // Bytes are only decoded for a type the model takes.
    let Some(animated) = accepts(model, mime, false)
        .then(|| frames(&binary))
        .flatten()
    else {
        return Err(binary);
    };
    if animated && !accepts(model, mime, true) {
        return Err(binary);
    }
    Ok((for_wire(binary, model.model), animated))
}

/// Whether `model` reads complete media of type `mime` natively.
fn accepts(model: MediaTarget<'_>, mime: &str, animated: bool) -> bool {
    if animated {
        let mode = animation_mode(model, &mime.to_ascii_lowercase());
        mode == Some(AnimationMode::AnimatedAllowed)
    } else {
        supports_native(model, mime)
    }
}

fn for_wire(mut binary: Binary, model: &str) -> Binary {
    use genai::adapter::AdapterKind;
    if binary.is_pdf() {
        if matches!(AdapterKind::from_model(model), Ok(AdapterKind::Anthropic)) {
            binary.content_type = "application/pdf".to_string();
        } else {
            // Non-Anthropic wires name PDF file parts; OpenAI chat rejects null.
            binary.name.get_or_insert_with(|| "document.pdf".into());
        }
    }
    binary
}

/// Whether embedded media is animated, or `None` where its bytes are not
/// complete media of the type it claims.
fn frames(binary: &Binary) -> Option<bool> {
    use base64::Engine as _;
    let BinarySource::Base64(encoded) = &binary.source else {
        return None;
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .ok()?;
    let still = match binary.content_type.to_ascii_lowercase().as_str() {
        "image/png" => return png::classify(&bytes).map(|it| it == png::Frames::Animated),
        "image/gif" => return gif::classify(&bytes).map(|it| it == gif::Frames::Animated),
        "image/webp" => return webp::classify(&bytes).map(|it| it == webp::Frames::Animated),
        "application/pdf" => media::is_pdf(&bytes),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "audio/mpeg" => {
            bytes.starts_with(b"ID3")
                || bytes
                    .get(0..2)
                    .is_some_and(|h| h[0] == 0xff && h[1] & 0xe0 == 0xe0)
        }
        "audio/wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
        _ => false,
    };
    still.then_some(false)
}

/// Settles what `model` gets for the media of loaded rows, without a request
/// having to ask again. Returns how many parts became text.
pub(in crate::executor) fn normalize_replayed_binaries_for_provider<'m>(
    messages: &mut [ChatMessage],
    model: impl Into<MediaTarget<'m>>,
    uploads_dir: &str,
) -> usize {
    let model = model.into();
    let mut replaced = 0;
    for message in messages {
        if message.content.binaries().is_empty() {
            continue;
        }
        media::replace_media(message, |binary| {
            let text = match MediaNote::of(&binary) {
                Some(note) if stays_native(&note, &binary.content_type, model) => {
                    return ContentPart::Binary(for_wire(binary, model.model));
                }
                Some(note) => stand_in(&binary, note.path.as_deref()),
                None => match native(binary, model) {
                    Ok((binary, _)) => return ContentPart::Binary(binary),
                    Err(binary) => verified_replayed_reference(&binary, uploads_dir)
                        .unwrap_or_else(|| media::unavailable(&binary)),
                },
            };
            replaced += 1;
            ContentPart::Text(text)
        });
    }
    replaced
}

/// The model that got the bytes keeps them, whatever its settings say now;
/// any other is judged by the built-in table alone.
fn stays_native(note: &MediaNote, mime: &str, model: MediaTarget<'_>) -> bool {
    match note.sent_to.as_deref() {
        Some(sent_to) if sent_to == model.model => true,
        Some(_) => accepts(model.model.into(), mime, note.animated),
        None => accepts(model, mime, note.animated),
    }
}

/// The text `model` gets instead of `binary`, which its row holds.
pub(in crate::executor) fn text_instead_of(binary: Binary, model: &str) -> ContentPart {
    let path = MediaNote::of(&binary).and_then(|note| note.path);
    // As a reload would have it, so both make the same text.
    let binary = for_wire(binary, model);
    ContentPart::Text(stand_in(&binary, path.as_deref()))
}

fn existing_path(binary: &Binary, uploads_dir: &str, source: Option<&String>) -> Option<String> {
    let path = crate::tools::agent_fs::with_agent_fs_blocking(None, || {
        match source.and_then(|path| std::fs::canonicalize(path).ok()) {
            Some(path) => path.is_file().then_some(path),
            None => contained_upload(uploads_dir, display_name(binary)),
        }
    });
    Some(path.ok()??.to_string_lossy().into_owned())
}

fn display_name(binary: &Binary) -> &str {
    binary.name.as_deref().unwrap_or("unnamed")
}

/// `name` as a regular file directly under `uploads_dir`, symlinks resolved.
fn contained_upload(uploads_dir: &str, name: &str) -> Option<std::path::PathBuf> {
    if std::path::Path::new(name).file_name()?.to_str()? != name {
        return None;
    }
    let root = std::fs::canonicalize(uploads_dir).ok()?;
    let file = std::fs::canonicalize(root.join(name)).ok()?;
    (file.starts_with(&root) && file.is_file()).then_some(file)
}

/// A reference to the upload named like `binary`, only if its bytes match.
fn verified_replayed_reference(binary: &Binary, uploads_dir: &str) -> Option<String> {
    use base64::Engine as _;
    let BinarySource::Base64(encoded) = &binary.source else {
        return None;
    };
    crate::tools::agent_fs::with_agent_fs_blocking(None, || {
        let file = contained_upload(uploads_dir, binary.name.as_deref()?)?;
        let size = std::fs::metadata(&file).ok()?.len() as usize;
        if encoded.len() > size.div_ceil(3) * 4 + 4 {
            return None;
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.as_bytes())
            .ok()?;
        let upload = crate::tools::agent_fs::read_upload(std::path::Path::new(uploads_dir), &file);
        (bytes == upload.ok()?).then(|| stand_in(binary, Some(&file.to_string_lossy())))
    })
    .ok()
    .flatten()
}

/// The text `model` gets instead of `binary`: name, content type, absolute
/// path (reachable from the agent's workspace cwd), and a type-matched hint —
/// shell extraction for documents, delegation for unviewable media.
fn stand_in(binary: &Binary, path: Option<&str>) -> String {
    let name = display_name(binary);
    let path = path.unwrap_or(name);
    let mime = &binary.content_type;
    let how = if binary.is_image() || binary.is_audio() {
        format!(
            "{mime} natively on this route; inspect the original \
             file at this path with tools or delegate file analysis"
        )
    } else if mime.eq_ignore_ascii_case("application/pdf") {
        format!(
            "PDF natively; extract its text in bash, e.g. \
             `pdftotext {} -`",
            shell_single_quote(path)
        )
    } else {
        format!(
            "{mime} natively on this route; read it from \
             that path with your shell tools"
        )
    };
    format!("[File: {name} ({mime}) at {path}{NOT_SENT}{how}]")
}

/// POSIX single-quote for a shell-command hint. A `'` becomes `'\''`
/// (close, escaped quote, reopen) so a quoted filename can't break/inject.
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod anthropic_tests;
#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod wire_tests;
