//! Media in history: rows name stored bytes, requests carry them.
use crate::db;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use genai::chat::{Binary, BinarySource, ChatMessage, ContentPart, MessageContent};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

/// Begins the source of a stored media part: the digest of its blob follows,
/// then its [`MediaNote`], as in `saturn-media:<sha256>{"sent_to":"gpt-4o"}`.
pub(crate) const SCHEME: &str = "saturn-media:";
/// Begins it before [`detach`], with the payload in place of the digest, and
/// after it where the payload is not canonical base64.
const UNSTORED: &str = "saturn-media;base64,";

/// Follows the path in the text a model gets instead of media.
pub(crate) const NOT_SENT: &str = " — Saturn did not send this ";

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct MediaBlob {
    pub sha256: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// What a row records of its media beside type, name and bytes.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct MediaNote {
    /// The model that got the bytes; unset where the writer did not know it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sent_to: Option<String>,
    /// Where the file is, for a model that cannot take the bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) animated: bool,
    /// A request that carried the media was answered.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) accepted: bool,
}

impl MediaNote {
    /// The note of a row's media. Media that old rows embed has none.
    pub(crate) fn of(binary: &Binary) -> Option<Self> {
        let (_, _, note) = held(binary)?;
        Some(serde_json::from_str(note).unwrap_or_default())
    }
}

/// The source of a row's media until a request that carried it was answered.
/// Media without a note counts as answered.
pub(crate) fn new_source(binary: &Binary) -> Option<&str> {
    let (_, _, note) = held(binary)?;
    let BinarySource::Url(source) = &binary.source else {
        return None;
    };
    (!note.is_empty() && !MediaNote::of(binary)?.accepted).then_some(source)
}

/// New media, noted as part of a request that was answered.
pub(crate) fn accepted(binary: &Binary) -> Option<Binary> {
    new_source(binary)?;
    let (form, content, _) = held(binary)?;
    let note = MediaNote {
        accepted: true,
        ..MediaNote::of(binary)?
    };
    let source = BinarySource::Url(format!("{form}{content}{}", json!(note)));
    Some(Binary {
        source,
        ..binary.clone()
    })
}

/// How the source of a row's media begins, the digest or payload in it, and
/// the JSON of its note; no digest or payload holds a brace.
fn held(binary: &Binary) -> Option<(&'static str, &str, &str)> {
    let BinarySource::Url(url) = &binary.source else {
        return None;
    };
    let (form, rest) = [SCHEME, UNSTORED]
        .into_iter()
        .find_map(|form| Some((form, url.strip_prefix(form)?)))?;
    let (content, note) = rest.split_at(rest.find('{').unwrap_or(rest.len()));
    Some((form, content, note))
}

/// The parts of a row for an embedded `binary`: a `label`, which names it to
/// readers of the row and is never sent, then the media with its `note`.
pub(crate) fn row_parts(mut binary: Binary, label: String, note: &MediaNote) -> [ContentPart; 2] {
    if let BinarySource::Base64(encoded) = &binary.source {
        binary.source = BinarySource::Url(format!("{UNSTORED}{encoded}{}", json!(note)));
    }
    [ContentPart::Text(label), ContentPart::Binary(binary)]
}

/// Puts what `replace` makes of each media part of a row in its place. A label
/// leaves with the note it came with, so a copied row reads as a stored one.
pub(crate) fn replace_media(
    message: &mut ChatMessage,
    mut replace: impl FnMut(Binary) -> ContentPart,
) {
    let has_note = |binary: &Binary| held(binary).is_some_and(|(_, _, note)| !note.is_empty());
    let mut parts: Vec<ContentPart> = Vec::new();
    for part in std::mem::take(&mut message.content).into_parts() {
        let ContentPart::Binary(binary) = part else {
            parts.push(part);
            continue;
        };
        let labeled = has_note(&binary).then(|| binary.content_type.clone());
        let part = replace(binary);
        if let Some(mime) = labeled.filter(|_| !part.as_binary().is_some_and(has_note)) {
            parts.pop_if(|last| is_label(last.as_text(), &mime));
        }
        parts.push(part);
    }
    message.content = MessageContent::from_parts(parts);
}

/// A row whose media names its bytes alone, as a request holds them.
pub(crate) fn without_notes(mut message: ChatMessage) -> ChatMessage {
    replace_media(&mut message, |mut binary| {
        if let Some((form, content, _)) = held(&binary) {
            binary.source = BinarySource::Url(format!("{form}{content}"));
        }
        ContentPart::Binary(binary)
    });
    message
}

/// Replaces the media parts of a row for which `rewrite` has another part.
pub(crate) fn rewrite(
    message: &mut ChatMessage,
    rewrite: impl Fn(&Binary) -> Option<ContentPart>,
) -> bool {
    let mut changed = false;
    if !message.content.binaries().is_empty() {
        replace_media(message, |binary| match rewrite(&binary) {
            Some(part) => {
                changed = true;
                part
            }
            None => ContentPart::Binary(binary),
        });
    }
    changed
}

pub(crate) fn label(name: Option<&str>, mime: &str) -> String {
    format!("[File: {} ({mime})]", name.unwrap_or("unnamed"))
}

/// Loading can change the case of a type that its label keeps.
fn is_label(text: Option<&str>, mime: &str) -> bool {
    let end = format!(" ({mime})]").to_ascii_lowercase();
    text.is_some_and(|it| it.starts_with("[File: ") && it.to_ascii_lowercase().ends_with(&end))
}

/// Stands for media whose bytes are gone.
pub(crate) fn unavailable(binary: &Binary) -> String {
    let (name, mime) = (binary.name.as_deref(), &binary.content_type);
    let name = name.unwrap_or("unnamed");
    format!("[Historical attachment unavailable: {name} ({mime})]")
}

/// Reduces the media of a serialized row, bytes or stand-in, to its label.
pub(crate) fn show_by_name(entry: &mut Value) {
    let Some(Value::Array(parts)) = entry.get_mut("content") else {
        return;
    };
    let mut shown: Vec<Value> = Vec::with_capacity(parts.len());
    for part in std::mem::take(parts) {
        let binary = &part["Binary"];
        let source = binary["source"]["Url"].as_str().unwrap_or_default();
        if source.starts_with(SCHEME) || source.starts_with(UNSTORED) {
            let mime = binary["content_type"].as_str().unwrap_or_default();
            let last = shown.last().and_then(|it| it["Text"].as_str());
            if !is_label(last, mime) {
                shown.push(json!({"Text": label(binary["name"].as_str(), mime)}));
            }
        } else if let Some(label) = part["Text"].as_str().and_then(stand_in_label) {
            shown.push(json!({ "Text": label }));
        } else {
            shown.push(part);
        }
    }
    *parts = shown;
}

/// The label within a stand-in, `[File: name (type) at path — …]`.
fn stand_in_label(text: &str) -> Option<String> {
    let (file, _) = text.strip_prefix("[File: ")?.split_once(NOT_SENT)?;
    // A file name can hold anything but a slash; a type always holds one.
    let slash = file.find('/')?;
    let end = slash + file[slash..].find(") at ")?;
    text.ends_with(']')
        .then(|| format!("[File: {})]", &file[..end]))
}

/// Replaces embedded media by references and returns the blobs to store with
/// the row. A payload that is not canonical base64 stays embedded.
pub fn detach(message: &mut ChatMessage) -> Vec<MediaBlob> {
    let mut blobs = Vec::new();
    for part in message.content.iter_mut() {
        let ContentPart::Binary(binary) = part else {
            continue;
        };
        let Some(payload) = embedded(binary) else {
            continue;
        };
        // Strict decoding: accepted bytes encode back to the same text.
        let Ok(bytes) = STANDARD.decode(&*payload) else {
            continue;
        };
        let (_, _, note) = held(binary).unwrap_or_default();
        let sha256 = hex::encode(Sha256::digest(&bytes));
        binary.source = BinarySource::Url(format!("{SCHEME}{sha256}{note}"));
        blobs.push(MediaBlob {
            sha256,
            mime: binary.content_type.clone(),
            bytes,
        });
    }
    blobs
}

fn digest(binary: &Binary) -> Option<&str> {
    match held(binary)? {
        (SCHEME, digest, _) => Some(digest),
        _ => None,
    }
}

/// The payload a part holds itself.
fn embedded(binary: &Binary) -> Option<Arc<str>> {
    match &binary.source {
        BinarySource::Base64(payload) => Some(payload.clone()),
        BinarySource::Url(_) => match held(binary)? {
            (UNSTORED, payload, _) => Some(payload.into()),
            _ => None,
        },
    }
}

pub(crate) fn is_pdf(bytes: &[u8]) -> bool {
    let header_end = bytes.len().min(1024);
    let has_header = bytes[..header_end].windows(8).any(|w| {
        w[0..5] == *b"%PDF-" && w[5].is_ascii_digit() && w[6] == b'.' && w[7].is_ascii_digit()
    });
    let trailer_start = bytes.len().saturating_sub(1024);
    has_header && bytes[trailer_start..].windows(5).any(|w| w == b"%%EOF")
}

/// The media a request carries: bytes as encoded on the wire, estimated tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Weight {
    pub parts: usize,
    pub bytes: usize,
    pub tokens: usize,
}

impl Weight {
    /// Anthropic tightens its pixel limit past this many images and PDFs.
    pub const MAX_PARTS: usize = 20;
    pub const MAX_BYTES: usize = 24_000_000;

    /// Whether the conversation should be compacted for its media alone.
    pub fn is_excessive(self) -> bool {
        self.parts > Self::MAX_PARTS || self.bytes > Self::MAX_BYTES
    }
}

/// Claude's documented costs for images and PDFs, applied to every provider.
fn estimated_tokens(mime: &str, bytes: &[u8]) -> usize {
    // One per 28x28 pixels, up to this many.
    const IMAGE: usize = 4_784;
    // The text of a dense page and its picture.
    const PDF_PAGE: usize = 3_000 + 1_568;
    match mime {
        "application/pdf" => {
            let pages = bytes
                .windows(6)
                .filter(|w| w[..5] == *b"/Page" && !w[5].is_ascii_alphabetic());
            // Compressed files hide their page objects; size bounds those.
            pages.count().max(bytes.len() / 100_000).max(1) * PDF_PAGE
        }
        "image/png" => {
            let patches = |at: usize| {
                let side = bytes.get(at..at + 4)?.try_into().ok()?;
                Some((u32::from_be_bytes(side) as usize).div_ceil(28))
            };
            let area = patches(16).zip(patches(20));
            area.map_or(IMAGE, |(wide, high)| wide.saturating_mul(high).min(IMAGE))
        }
        // Gemini: 32 a second, at about 128 kbit/s.
        "audio/mpeg" | "audio/wav" => bytes.len() / 500,
        _ => IMAGE,
    }
}

/// A blob as requests carry it.
#[derive(Clone)]
struct Encoded {
    payload: Arc<str>,
    tokens: usize,
}

/// Encoded media by digest, read once; `None` marks bytes that are gone.
#[derive(Default)]
pub struct Blobs(HashMap<String, Option<Encoded>>);

impl Blobs {
    /// Digests that `rows` name and this set has not looked up.
    pub fn unread(&self, rows: &[ChatMessage]) -> Vec<String> {
        let named: BTreeSet<&str> = rows
            .iter()
            .flat_map(|row| row.content.binaries())
            .filter_map(digest)
            .filter(|digest| !self.0.contains_key(*digest))
            .collect();
        named.into_iter().map(str::to_owned).collect()
    }

    pub async fn read(pool: &SqlitePool, digests: &[String]) -> Result<Self, sqlx::Error> {
        let mut blobs: HashMap<_, _> = digests.iter().map(|d| (d.clone(), None)).collect();
        for blob in db::media_blobs(pool, digests).await? {
            let encoded = Encoded {
                payload: STANDARD.encode(&blob.bytes).into(),
                tokens: estimated_tokens(&blob.mime, &blob.bytes),
            };
            blobs.insert(blob.sha256, Some(encoded));
        }
        Ok(Self(blobs))
    }

    pub fn merge(&mut self, read: Self) {
        self.0.extend(read.0);
    }

    /// What a request for `rows` carries, once their blobs were looked up.
    pub fn weigh(&self, rows: &[ChatMessage]) -> Weight {
        let mut weight = Weight::default();
        for binary in rows.iter().flat_map(|row| row.content.binaries()) {
            let (bytes, tokens) = if let Some(payload) = embedded(binary) {
                let bytes = STANDARD.decode(&*payload).unwrap_or_default();
                let tokens = estimated_tokens(&binary.content_type, &bytes);
                (payload.len(), tokens)
            } else {
                match digest(binary).and_then(|it| self.0.get(it)) {
                    Some(Some(encoded)) => (encoded.payload.len(), encoded.tokens),
                    _ => continue,
                }
            };
            weight.parts += 1;
            weight.bytes += bytes;
            weight.tokens += tokens;
        }
        weight
    }

    /// Turns the media of a row into what a request carries: the bytes alone.
    pub(crate) fn attach(&self, message: &mut ChatMessage) {
        if message.content.binaries().is_empty() {
            return;
        }
        replace_media(message, |mut binary| {
            let payload = match digest(&binary) {
                Some(digest) => match self.0.get(digest) {
                    Some(Some(encoded)) => Some(encoded.payload.clone()),
                    _ => return ContentPart::Text(unavailable(&binary)),
                },
                None => embedded(&binary),
            };
            if let Some(payload) = payload {
                binary.source = BinarySource::Base64(payload);
            }
            ContentPart::Binary(binary)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LABEL: &str = "[File: a.png (image/png)]";

    fn image(encoded: &str) -> ContentPart {
        ContentPart::from_binary_base64("image/png", encoded, Some("a.png".into()))
    }

    /// The row parts of `part`, sent to a model from a file.
    fn noted(part: ContentPart) -> [ContentPart; 2] {
        let binary = part.into_binary().unwrap();
        let label = label(binary.name.as_deref(), &binary.content_type);
        let note = MediaNote {
            sent_to: Some("model".into()),
            path: Some("/up/{a}.png".into()),
            animated: true,
            ..Default::default()
        };
        row_parts(binary, label, &note)
    }

    fn user(parts: impl Into<Vec<ContentPart>>) -> ChatMessage {
        ChatMessage::user(MessageContent::from_parts(parts.into()))
    }

    fn json(message: &ChatMessage) -> String {
        serde_json::to_string(message).unwrap()
    }

    #[tokio::test]
    async fn a_detached_message_is_restored_from_the_store_byte_for_byte() {
        let pool = crate::test_support::pool().await;
        let original = user(vec![
            ContentPart::Text("look".into()),
            image("aGVsbG8="),
            image("aGVsbG8="),
            image("d29ybGQ="),
        ]);
        let mut row = original.clone();
        let detached = detach(&mut row);
        assert_eq!(detached.len(), 3);
        assert_eq!(detached[0].bytes, b"hello");
        assert!(!json(&row).contains("aGVsbG8="), "{}", json(&row));
        assert!(detach(&mut row).is_empty(), "a reference is left alone");
        for blob in &detached {
            db::put_media_blob(&pool, blob).await.unwrap();
        }

        let mut blobs = Blobs::default();
        let unread = blobs.unread(std::slice::from_ref(&row));
        assert_eq!(unread.len(), 2, "each digest once");
        blobs.merge(Blobs::read(&pool, &unread).await.unwrap());
        assert!(blobs.unread(std::slice::from_ref(&row)).is_empty());
        blobs.attach(&mut row);
        assert_eq!(json(&row), json(&original));
    }

    #[tokio::test]
    async fn lost_bytes_are_looked_up_once_and_say_so() {
        let pool = crate::test_support::pool().await;
        for parts in [vec![image("aGVsbG8=")], noted(image("aGVsbG8=")).into()] {
            let mut row = user(parts);
            detach(&mut row);
            let unread = Blobs::default().unread(std::slice::from_ref(&row));
            let blobs = Blobs::read(&pool, &unread).await.unwrap();
            assert!(blobs.unread(std::slice::from_ref(&row)).is_empty());
            blobs.attach(&mut row);
            let text = "[Historical attachment unavailable: a.png (image/png)]";
            assert_eq!(row.content.texts().last(), Some(&text));
        }
    }

    #[test]
    fn payloads_with_no_canonical_encoding_stay_embedded() {
        for encoded in ["aGVsbG9=", "aGVsbG8", "not base64"] {
            let mut row = user(vec![image(encoded)]);
            assert!(detach(&mut row).is_empty(), "{encoded}");
            assert_eq!(json(&row), json(&user(vec![image(encoded)])));
        }
    }

    #[test]
    fn a_label_stays_with_its_note_and_never_takes_the_users_text() {
        let quoted = || ContentPart::Text(LABEL.into());
        let sent = json(&user([quoted(), image("aGVsbG8=")]));
        let [label, media] = noted(image("aGVsbG8="));
        for parts in [
            vec![quoted(), label, media],
            vec![quoted(), image("aGVsbG8=")],
        ] {
            let mut row = user(parts);
            let before = json(&row);
            replace_media(&mut row, ContentPart::Binary);
            assert_eq!(json(&row), before);
            for _ in 0..2 {
                Blobs::default().attach(&mut row);
                assert_eq!(json(&row), sent);
            }
        }
    }

    #[test]
    fn media_is_new_until_a_request_with_it_was_answered() {
        let mut row = user(noted(image("aGVsbG8=")));
        for _ in 0..2 {
            let new = row.content.binaries()[0].clone();
            let kept = accepted(&new).unwrap();
            assert!(new_source(&new).is_some() && new_source(&kept).is_none());
            assert!(accepted(&kept).is_none());
            let (note, was) = (MediaNote::of(&kept).unwrap(), MediaNote::of(&new).unwrap());
            assert_eq!((note.path, note.animated), (was.path, was.animated));
            assert_eq!(embedded(&kept), embedded(&new));
            assert_eq!(digest(&kept), digest(&new));
            detach(&mut row);
        }
        let mut bare = user(vec![image("aGVsbG8=")]);
        assert!(new_source(bare.content.binaries()[0]).is_none());
        detach(&mut bare);
        assert!(new_source(bare.content.binaries()[0]).is_none());
    }

    #[test]
    fn clients_see_media_by_name() {
        let mut row = user(noted(image("aGVsbG8=")));
        for name in ["b.pdf (application/pdf)", "c (v2) at home.png (image/png)"] {
            row.content.push(ContentPart::Text(format!(
                "[File: {name} at /up/c (v2) at home.png{NOT_SENT}image natively; use `x`]"
            )));
        }
        let legacy = json!({"Binary": {"content_type": "image/png", "source": {"Base64": "YQ=="}}});
        let shown = json!([
            {"Text": LABEL},
            {"Text": "[File: b.pdf (application/pdf)]"},
            {"Text": "[File: c (v2) at home.png (image/png)]"},
            {"Text": "[File: d.txt (text/plain) at /up/d.txt]"},
            legacy.clone(),
        ]);
        for stored in [false, true] {
            if stored {
                assert_eq!(detach(&mut row).len(), 1);
                assert!(json(&row).contains(r#"/up/{a}.png"#));
            }
            let mut entry = serde_json::to_value(&row).unwrap();
            let parts = entry["content"].as_array_mut().unwrap();
            parts.push(json!({"Text": "[File: d.txt (text/plain) at /up/d.txt]"}));
            parts.push(legacy.clone());
            show_by_name(&mut entry);
            assert_eq!(entry["content"], shown, "stored: {stored}");
        }
        // A reference without a label is named all the same.
        let mut bare = user(vec![image("aGVsbG8=")]);
        detach(&mut bare);
        let mut entry = serde_json::to_value(&bare).unwrap();
        show_by_name(&mut entry);
        assert_eq!(entry["content"], json!([{"Text": LABEL}]));
    }

    #[tokio::test]
    async fn a_request_weighs_the_media_it_carries() {
        let pool = crate::test_support::pool().await;
        let png: &[u8] = include_bytes!("../../tests/fixtures/media/static.png");
        let pdf = b"%PDF-1.4 /PageLabels /Type /Pages /Type /Page /Type/Page\n%%EOF";
        let mut wide = png.to_vec();
        wide[16..24].copy_from_slice(&[0, 0, 4, 0, 0, 0, 0, 29]);
        for (mime, bytes, tokens) in [
            ("image/png", png, 1),
            ("image/png", &wide, 37 * 2),
            ("image/png", b"short", 4_784),
            ("image/jpeg", &[0; 9], 4_784),
            ("application/pdf", pdf, 2 * 4_568),
            ("application/pdf", &[0; 900_000], 9 * 4_568),
            ("audio/mpeg", &[0; 16_000], 32),
        ] {
            let part = ContentPart::from_binary_base64(mime, STANDARD.encode(bytes), None);
            let expected = Weight {
                parts: 1,
                bytes: STANDARD.encode(bytes).len(),
                tokens,
            };
            for parts in [vec![part.clone()], noted(part.clone()).into()] {
                let live = Blobs::default().weigh(&[user(parts)]);
                assert_eq!(live, expected, "{mime}");
            }
            let mut row = user(noted(part));
            for blob in detach(&mut row) {
                db::put_media_blob(&pool, &blob).await.unwrap();
            }
            let rows = [ChatMessage::user("no media"), row];
            let digests = Blobs::default().unread(&rows);
            let blobs = Blobs::read(&pool, &digests).await.unwrap();
            assert_eq!(blobs.weigh(&rows), expected, "stored {mime}");
            let lost = Blobs(digests.into_iter().map(|digest| (digest, None)).collect());
            assert_eq!(lost.weigh(&rows), Weight::default(), "lost {mime}");
        }
        let weight = |parts, bytes| Weight {
            parts,
            bytes,
            tokens: 0,
        };
        assert!(!weight(20, 24_000_000).is_excessive());
        assert!(weight(21, 1).is_excessive() && weight(1, 24_000_001).is_excessive());
    }
}
