//! Media in history: rows name stored bytes, requests carry them.
use crate::db;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use genai::chat::{BinarySource, ChatMessage, ContentPart};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

/// Prefix of the source of a binary part whose bytes are a media blob.
pub(crate) const SCHEME: &str = "saturn-media:";

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct MediaBlob {
    pub sha256: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// Replaces embedded media by references and returns the blobs to store with
/// the row. A payload that is not canonical base64 stays embedded.
pub fn detach(message: &mut ChatMessage) -> Vec<MediaBlob> {
    let mut blobs = Vec::new();
    for part in message.content.iter_mut() {
        let ContentPart::Binary(binary) = part else {
            continue;
        };
        let BinarySource::Base64(encoded) = &binary.source else {
            continue;
        };
        // Strict decoding: accepted bytes encode back to the same text.
        let Ok(bytes) = STANDARD.decode(encoded.as_bytes()) else {
            continue;
        };
        let sha256 = hex::encode(Sha256::digest(&bytes));
        binary.source = BinarySource::Url(format!("{SCHEME}{sha256}"));
        blobs.push(MediaBlob {
            sha256,
            mime: binary.content_type.clone(),
            bytes,
        });
    }
    blobs
}

fn reference(part: &ContentPart) -> Option<&str> {
    match part {
        ContentPart::Binary(binary) => match &binary.source {
            BinarySource::Url(url) => url.strip_prefix(SCHEME),
            BinarySource::Base64(_) => None,
        },
        _ => None,
    }
}

/// Encoded media by digest, read once; `None` marks bytes that are gone.
#[derive(Default)]
pub struct Blobs(HashMap<String, Option<Arc<str>>>);

impl Blobs {
    /// Digests that `rows` name and this set has not looked up.
    pub fn unread(&self, rows: &[ChatMessage]) -> Vec<String> {
        let named: BTreeSet<&str> = rows
            .iter()
            .flat_map(|row| row.content.parts())
            .filter_map(reference)
            .filter(|digest| !self.0.contains_key(*digest))
            .collect();
        named.into_iter().map(str::to_owned).collect()
    }

    pub async fn read(pool: &SqlitePool, digests: &[String]) -> Result<Self, sqlx::Error> {
        let mut blobs: HashMap<_, _> = digests.iter().map(|d| (d.clone(), None)).collect();
        for blob in db::media_blobs(pool, digests).await? {
            blobs.insert(blob.sha256, Some(STANDARD.encode(&blob.bytes).into()));
        }
        Ok(Self(blobs))
    }

    pub fn merge(&mut self, read: Self) {
        self.0.extend(read.0);
    }

    /// Puts the bytes back where `message` names them.
    pub(super) fn attach(&self, message: &mut ChatMessage) {
        for part in message.content.iter_mut() {
            let Some(digest) = reference(part) else {
                continue;
            };
            let encoded = self.0.get(digest).cloned().flatten();
            let ContentPart::Binary(binary) = part else {
                continue;
            };
            match encoded {
                Some(encoded) => binary.source = BinarySource::Base64(encoded),
                None => {
                    let name = binary.name.as_deref().unwrap_or("unnamed");
                    let mime = &binary.content_type;
                    let text = format!("[Historical attachment unavailable: {name} ({mime})]");
                    *part = ContentPart::Text(text);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::MessageContent;

    fn image(encoded: &str) -> ContentPart {
        ContentPart::from_binary_base64("image/png", encoded, Some("a.png".into()))
    }

    fn user(parts: Vec<ContentPart>) -> ChatMessage {
        ChatMessage::user(MessageContent::from_parts(parts))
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
        let mut row = user(vec![image("aGVsbG8=")]);
        detach(&mut row);
        let unread = Blobs::default().unread(std::slice::from_ref(&row));
        let blobs = Blobs::read(&pool, &unread).await.unwrap();
        assert!(blobs.unread(std::slice::from_ref(&row)).is_empty());
        blobs.attach(&mut row);
        let text = "[Historical attachment unavailable: a.png (image/png)]";
        assert_eq!(row.content.first_text(), Some(text));
    }

    #[test]
    fn payloads_with_no_canonical_encoding_stay_embedded() {
        for encoded in ["aGVsbG9=", "aGVsbG8", "not base64"] {
            let mut row = user(vec![image(encoded)]);
            assert!(detach(&mut row).is_empty(), "{encoded}");
            assert_eq!(json(&row), json(&user(vec![image(encoded)])));
        }
    }
}
