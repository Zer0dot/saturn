/// Token in a message body: literal text or a parsed `[File: ...]` marker.
#[derive(Debug, Clone)]
pub enum FileMarkerToken<'a> {
    Text(&'a str),
    File { filename: String, mime: String },
}

/// Yield interleaved `Text` segments and parsed `File` markers; malformed
/// markers fall back to `Text` over the offending region.
pub fn parse_file_markers(text: &str) -> Vec<FileMarkerToken<'_>> {
    let mut out: Vec<FileMarkerToken<'_>> = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_start) = text[cursor..].find("[File: ") {
        let start = cursor + rel_start;
        let inner_start = start + 7; // skip "[File: "
        let after_tag = &text[inner_start..];
        let Some(end_rel) = after_tag.find(']') else {
            break;
        };
        let inner = &after_tag[..end_rel]; // "filename (mime/type)"
        let after_close = inner_start + end_rel + 1;
        if let Some((filename, mime_rest)) = inner.rsplit_once(" (") {
            if start > cursor {
                out.push(FileMarkerToken::Text(&text[cursor..start]));
            }
            let mime_type = mime_rest.trim_end_matches(')');
            out.push(FileMarkerToken::File {
                filename: filename.to_string(),
                mime: mime_type.to_string(),
            });
            cursor = after_close;
        } else {
            if start > cursor {
                out.push(FileMarkerToken::Text(&text[cursor..start]));
            }
            out.push(FileMarkerToken::Text(&text[start..after_close]));
            cursor = after_close;
        }
    }
    if cursor < text.len() {
        out.push(FileMarkerToken::Text(&text[cursor..]));
    }
    out
}
