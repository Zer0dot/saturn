//! Provider media routing and model-neutral history references.

use crate::executor::{gif, png, webp};
use crate::media_capabilities::MediaTarget;
use genai::chat::{ChatMessage, ContentPart, MessageContent};

/// Replace Binary content parts with text placeholders (avoids storing
/// base64 files in the DB or broadcasting them over SSE). `paths` gives
/// each binary's file path positionally; falls back to `binary.name`.
fn binary_history(parts: &[ContentPart], paths: &[String]) -> ChatMessage {
    let mut labels = paths.iter();
    let history = parts.iter().map(|part| match part {
        ContentPart::Binary(binary) => {
            let label = labels
                .next()
                .map(String::as_str)
                .or(binary.name.as_deref())
                .unwrap_or("unnamed");
            ContentPart::Text(format!("[File: {label} ({})]", binary.content_type))
        }
        other => other.clone(),
    });
    ChatMessage::user(MessageContent::from_parts(history.collect::<Vec<_>>()))
}

/// Build the two `ChatMessage`s a binary-bearing user turn needs: history
/// (binaries → filename placeholders, never base64) and outgoing (kept for
/// adapters that accept them, else prepared for that provider).
pub(in crate::executor) fn split_binary_message<'m>(
    parts: Vec<ContentPart>,
    model: impl Into<MediaTarget<'m>>,
    uploads_dir: &str,
    strip_labels: &[String],
    source_paths: &[String],
) -> (ChatMessage, ChatMessage) {
    let history = binary_history(&parts, strip_labels);
    let outgoing = ChatMessage::user(MessageContent::from_parts(prepare_binaries_for_provider(
        parts,
        model,
        uploads_dir,
        source_paths,
    )));
    (history, outgoing)
}

/// Tool-delivered binaries need their actual source path on later turns too.
pub(in crate::executor) fn tool_binary_history_references(
    parts: &[ContentPart],
    uploads_dir: &str,
    source_paths: &[String],
) -> ChatMessage {
    let mut bin_idx = 0;
    let refs = parts.iter().map(|part| match part {
        ContentPart::Binary(binary) => {
            let source = source_paths.get(bin_idx).map(String::as_str);
            bin_idx += 1;
            let name = binary.name.as_deref().unwrap_or("unnamed");
            let reference = existing_binary_path(binary, uploads_dir, source)
                .map(|path| {
                    format!(
                        "[File: {name} ({}) at {}]",
                        binary.content_type,
                        path.display()
                    )
                })
                .unwrap_or_else(|| {
                    format!(
                        "[Historical attachment unavailable: {name} ({})]",
                        binary.content_type
                    )
                });
            ContentPart::Text(reference)
        }
        other => other.clone(),
    });
    ChatMessage::user(MessageContent::from_parts(refs.collect::<Vec<_>>()))
}

/// Prepare live binary parts for the selected provider before any request.
pub(in crate::executor) fn prepare_binaries_for_provider<'m>(
    parts: Vec<ContentPart>,
    model: impl Into<MediaTarget<'m>>,
    uploads_dir: &str,
    source_paths: &[String],
) -> Vec<ContentPart> {
    let model = model.into();
    let mut bin_idx = 0;
    parts
        .into_iter()
        .map(|part| match part {
            ContentPart::Binary(binary) => {
                let source = source_paths.get(bin_idx).map(String::as_str);
                bin_idx += 1;
                native_binary_part(binary, model).unwrap_or_else(|binary| {
                    ContentPart::Text(unsupported_binary_reference(&binary, uploads_dir, source))
                })
            }
            other => other,
        })
        .collect()
}

/// The part `model` reads natively, or the untouched binary for a fallback.
fn native_binary_part(
    mut binary: genai::chat::Binary,
    model: MediaTarget<'_>,
) -> Result<ContentPart, genai::chat::Binary> {
    use base64::Engine as _;
    if !crate::media_capabilities::supports_native(model, &binary.content_type) {
        return Err(binary);
    }
    let genai::chat::BinarySource::Base64(encoded) = &binary.source else {
        return Err(binary);
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()) else {
        return Err(binary);
    };
    if !binary_type_matches_content(&binary.content_type, &bytes, model) {
        return Err(binary);
    }
    if !matches!(
        genai::adapter::AdapterKind::from_model(model.model),
        Ok(genai::adapter::AdapterKind::Anthropic)
    ) {
        // Non-Anthropic wires name PDF file parts; OpenAI chat rejects null.
        if binary.is_pdf() && binary.name.is_none() {
            binary.name = Some("document.pdf".to_string());
        }
        return Ok(ContentPart::Binary(binary));
    }
    if is_pdf_bytes(&bytes) {
        binary.content_type = "application/pdf".to_string();
        return Ok(ContentPart::Binary(binary));
    }
    if binary.is_image() {
        return Ok(ContentPart::Binary(binary));
    }
    Err(binary)
}

fn binary_type_matches_content(content_type: &str, bytes: &[u8], model: MediaTarget<'_>) -> bool {
    match content_type.to_ascii_lowercase().as_str() {
        "application/pdf" => is_pdf_bytes(bytes),
        "image/png" => match png::classify(bytes) {
            Some(png::Frames::Static) => true,
            Some(png::Frames::Animated) => animation_allowed(model, "image/png"),
            None => false,
        },
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/gif" => match gif::classify(bytes) {
            Some(gif::Frames::Static) => true,
            Some(gif::Frames::Animated) => animation_allowed(model, "image/gif"),
            None => false,
        },
        "image/webp" => match webp::classify(bytes) {
            Some(webp::Frames::Static) => true,
            Some(webp::Frames::Animated) => animation_allowed(model, "image/webp"),
            None => false,
        },
        "audio/mpeg" => {
            bytes.starts_with(b"ID3")
                || bytes
                    .get(0..2)
                    .is_some_and(|h| h[0] == 0xff && h[1] & 0xe0 == 0xe0)
        }
        "audio/wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
        _ => false,
    }
}

fn animation_allowed(model: MediaTarget<'_>, mime: &str) -> bool {
    matches!(
        crate::media_capabilities::animation_mode(model, mime),
        Some(crate::media_capabilities::AnimationMode::AnimatedAllowed)
    )
}

fn is_pdf_bytes(bytes: &[u8]) -> bool {
    let header_end = bytes.len().min(1024);
    let has_header = bytes[..header_end].windows(8).any(|w| {
        w[0..5] == *b"%PDF-" && w[5].is_ascii_digit() && w[6] == b'.' && w[7].is_ascii_digit()
    });
    let trailer_start = bytes.len().saturating_sub(1024);
    has_header && bytes[trailer_start..].windows(5).any(|w| w == b"%%EOF")
}

/// Normalize legacy embedded binaries for every destination adapter.
pub(in crate::executor) fn normalize_replayed_binaries_for_provider<'m>(
    messages: &mut [ChatMessage],
    model: impl Into<MediaTarget<'m>>,
    uploads_dir: &str,
) -> usize {
    let model = model.into();
    let mut replaced = 0;
    for message in messages {
        let parts = std::mem::take(&mut message.content).into_parts();
        let normalized: Vec<ContentPart> = parts
            .into_iter()
            .map(|part| match part {
                ContentPart::Binary(binary) => {
                    native_binary_part(binary, model).unwrap_or_else(|binary| {
                        replaced += 1;
                        ContentPart::Text(
                            verified_replayed_reference(&binary, uploads_dir).unwrap_or_else(
                                || {
                                    format!(
                                        "[Historical attachment unavailable: {} ({})]",
                                        binary.name.as_deref().unwrap_or("unnamed"),
                                        binary.content_type
                                    )
                                },
                            ),
                        )
                    })
                }
                other => other,
            })
            .collect();
        message.content = MessageContent::from_parts(normalized);
    }
    replaced
}

/// Build the binary text stand-in: name, content type, absolute path
/// (reachable from the agent's workspace cwd), and a type-matched hint —
/// shell extraction for documents, delegation for unviewable media. Prefers
/// `source_path`, then `uploads_dir`, then the bare name.
fn unsupported_binary_reference(
    binary: &genai::chat::Binary,
    uploads_dir: &str,
    source_path: Option<&str>,
) -> String {
    existing_binary_reference(binary, uploads_dir, source_path).unwrap_or_else(|| {
        let name = binary.name.clone().unwrap_or_else(|| "unnamed".to_string());
        binary_reference_at_path(binary, &name)
    })
}

fn existing_binary_reference(
    binary: &genai::chat::Binary,
    uploads_dir: &str,
    source_path: Option<&str>,
) -> Option<String> {
    let path = existing_binary_path(binary, uploads_dir, source_path)?;
    Some(binary_reference_at_path(binary, &path.to_string_lossy()))
}

fn existing_binary_path(
    binary: &genai::chat::Binary,
    uploads_dir: &str,
    source_path: Option<&str>,
) -> Option<std::path::PathBuf> {
    crate::tools::agent_fs::with_agent_fs_blocking(None, || {
        existing_binary_path_in_domain(binary, uploads_dir, source_path)
    })
    .ok()
    .flatten()
}

fn existing_binary_path_in_domain(
    binary: &genai::chat::Binary,
    uploads_dir: &str,
    source_path: Option<&str>,
) -> Option<std::path::PathBuf> {
    match source_path.and_then(|path| std::fs::canonicalize(path).ok()) {
        Some(path) => path.is_file().then_some(path),
        None => contained_upload(uploads_dir, binary.name.as_deref().unwrap_or("unnamed")),
    }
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

fn verified_replayed_reference(binary: &genai::chat::Binary, uploads_dir: &str) -> Option<String> {
    crate::tools::agent_fs::with_agent_fs_blocking(None, || {
        verified_replayed_reference_in_domain(binary, uploads_dir)
    })
    .ok()
    .flatten()
}

fn verified_replayed_reference_in_domain(
    binary: &genai::chat::Binary,
    uploads_dir: &str,
) -> Option<String> {
    use base64::Engine as _;
    let genai::chat::BinarySource::Base64(encoded) = &binary.source else {
        return None;
    };
    let file = contained_upload(uploads_dir, binary.name.as_deref()?)?;
    let size = std::fs::metadata(&file).ok()?.len() as usize;
    if encoded.len() > size.div_ceil(3) * 4 + 4 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .ok()?;
    if bytes
        != crate::tools::agent_fs::read_upload(std::path::Path::new(uploads_dir), &file).ok()?
    {
        return None;
    }
    Some(binary_reference_at_path(binary, &file.to_string_lossy()))
}

fn binary_reference_at_path(binary: &genai::chat::Binary, path: &str) -> String {
    let name = binary.name.clone().unwrap_or_else(|| "unnamed".to_string());
    let mime = &binary.content_type;
    let how = if binary.is_image() || binary.is_audio() {
        format!(
            "Saturn did not send this {mime} natively on this route; inspect the original \
             file at this path with tools or delegate file analysis"
        )
    } else if mime.eq_ignore_ascii_case("application/pdf") {
        format!(
            "Saturn did not send this PDF natively; extract its text in bash, e.g. \
             `pdftotext {} -`",
            shell_single_quote(path)
        )
    } else {
        format!(
            "Saturn did not send this {mime} natively on this route; read it from \
             that path with your shell tools"
        )
    };
    format!("[File: {name} ({mime}) at {path} — {how}]")
}

/// POSIX single-quote for a shell-command hint. A `'` becomes `'\''`
/// (close, escaped quote, reopen) so a quoted filename can't break/inject.
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod anthropic_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod wire_tests;
