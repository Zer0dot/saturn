use super::{post, BASE_URL};

/// Upload a canvas export archive; runtime stages it and restarts to apply.
/// Caller should surface a "reconnecting" state and reload once back.
pub async fn import_canvas(file: &web_sys::File) -> Result<(), String> {
    let form_data = web_sys::FormData::new().map_err(|e| format!("FormData::new failed: {e:?}"))?;
    form_data
        .append_with_blob("file", file)
        .map_err(|e| format!("FormData append failed: {e:?}"))?;

    let resp = post(&format!("{BASE_URL}/canvas/import"))
        .body(form_data)
        .map_err(|e| format!("import_canvas body failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("import_canvas request failed: {e}"))?;

    if !resp.ok() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("import returned status {status}: {text}"));
    }
    Ok(())
}

#[cfg(feature = "ui-production")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportNewCanvasError {
    Denied,
    Busy,
    Limit,
    InvalidName,
    InvalidKey,
    Unavailable,
    UploadTimeout,
    BadArchive,
    TooLarge,
    MultipartTooLarge,
    ExpandedTooLarge,
    ProjectionTooLarge,
    InsufficientStorage,
    Conflict,
    Unconfirmed,
}

#[cfg(feature = "ui-production")]
impl ImportNewCanvasError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Denied => "You can't import a canvas with this account.",
            Self::Busy => "Another canvas operation is in progress. Try again shortly.",
            Self::Limit => "Canvas limit reached. Make room before importing.",
            Self::InvalidName => "Enter a canvas name of 1–64 characters.",
            Self::InvalidKey => "The server rejected this import key. Change the name or file to start a new import.",
            Self::Unavailable => "Import as new isn't available on this server.",
            Self::UploadTimeout => "Upload timed out. Retry without changes to reuse this import.",
            Self::BadArchive => "This archive can't be imported. Choose a valid Saturn export.",
            Self::TooLarge => "This archive exceeds the server's upload limit.",
            Self::MultipartTooLarge => "The upload form is too large. Shorten the archive filename and retry.",
            Self::ExpandedTooLarge => "This archive is too large after decompression.",
            Self::ProjectionTooLarge => "This archive exceeds the limits for importing history into a new canvas.",
            Self::InsufficientStorage => "Not enough disk space. Free space or grow the storage volume, then retry.",
            Self::Conflict => "This import key conflicts with another request. Choose the name and file again.",
            Self::Unconfirmed => "Import wasn't confirmed. Retry without changes to avoid duplicates. Changing the name or file starts a separate import.",
        }
    }
}

/// Keep this key for the same name and File object, including uncertain outcomes.
#[cfg(feature = "ui-production")]
pub fn new_canvas_import_key() -> Result<String, ImportNewCanvasError> {
    use wasm_bindgen::JsCast;
    let crypto = js_sys::Reflect::get(&js_sys::global(), &"crypto".into())
        .map_err(|_| ImportNewCanvasError::Unconfirmed)?;
    let random = js_sys::Reflect::get(&crypto, &"getRandomValues".into())
        .ok()
        .and_then(|value| value.dyn_into::<js_sys::Function>().ok())
        .ok_or(ImportNewCanvasError::Unconfirmed)?;
    let values = js_sys::Uint8Array::new_with_length(16);
    random
        .call1(&crypto, &values)
        .map_err(|_| ImportNewCanvasError::Unconfirmed)?;
    let mut bytes = [0; 16];
    values.copy_to(&mut bytes);
    Ok(import_key_from_entropy(bytes))
}

#[cfg(feature = "ui-production")]
fn import_key_from_entropy(mut bytes: [u8; 16]) -> String {
    // UUIDv4 from cryptographic bytes, including on HTTP selfhost where
    // randomUUID is unavailable. Never fall back to Math.random.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

#[cfg(feature = "ui-production")]
fn valid_import_key(key: &str) -> bool {
    key.len() == 36
        && key.bytes().enumerate().all(|(i, byte)| {
            if [8, 13, 18, 23].contains(&i) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

#[cfg(feature = "ui-production")]
fn validated_import_canvas(row: super::Canvas) -> Result<super::Canvas, ImportNewCanvasError> {
    let safe_id = !row.id.is_empty()
        && row.id != "default"
        && row
            .id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if safe_id && row.path == format!("/c/{}", row.id) && !row.name.trim().is_empty() {
        Ok(row)
    } else {
        Err(ImportNewCanvasError::Unconfirmed)
    }
}

#[cfg(feature = "ui-production")]
fn import_new_error(status: u16, code: &str) -> ImportNewCanvasError {
    use ImportNewCanvasError::*;
    match (status, code) {
        (401 | 403, _) => Denied,
        (409, "canvas_limit") => Limit,
        (409, "import_busy" | "canvas_busy") => Busy,
        (409, "import_conflict") => Conflict,
        (400, "invalid_name") => InvalidName,
        (400, "invalid_import_key") => InvalidKey,
        (404, "canvases_unavailable") => Unavailable,
        (408, "import_upload_timeout") => UploadTimeout,
        (
            400,
            "no_file" | "multipart_error" | "read_error" | "invalid_archive" | "corrupt_database"
            | "schema_too_new",
        ) => BadArchive,
        (413, "file_too_large") => ExpandedTooLarge,
        (413, "multipart_too_large") => MultipartTooLarge,
        (413, "projection_too_large") => ProjectionTooLarge,
        (413, _) => TooLarge,
        (507, "insufficient_storage") => InsufficientStorage,
        _ => Unconfirmed,
    }
}

#[cfg(feature = "ui-production")]
pub async fn import_as_new_canvas(
    name: &str,
    file: &web_sys::File,
    idempotency_key: &str,
) -> Result<super::Canvas, ImportNewCanvasError> {
    use ImportNewCanvasError::Unconfirmed;
    if !valid_import_key(idempotency_key) {
        return Err(Unconfirmed);
    }
    let form = web_sys::FormData::new().map_err(|_| Unconfirmed)?;
    form.append_with_str("name", name)
        .map_err(|_| Unconfirmed)?;
    form.append_with_blob("file", file)
        .map_err(|_| Unconfirmed)?;
    let response = post(&format!("{BASE_URL}/canvases/import"))
        .header("Idempotency-Key", idempotency_key)
        .body(form)
        .map_err(|_| Unconfirmed)?
        .send()
        .await
        .map_err(|_| Unconfirmed)?;
    let status = response.status();
    if matches!(status, 200 | 201) {
        return validated_import_canvas(response.json().await.map_err(|_| Unconfirmed)?);
    }
    #[derive(serde::Deserialize)]
    struct ErrorBody {
        #[serde(default)]
        code: String,
    }
    let code = response
        .json::<ErrorBody>()
        .await
        .ok()
        .map(|body| body.code)
        .unwrap_or_default();
    Err(import_new_error(status, &code))
}

#[cfg(all(test, feature = "ui-production"))]
mod new_canvas_tests {
    use super::*;

    proptest::proptest! {
        #[test]
        fn import_entropy_is_formatted_as_uuid_v4(bytes in proptest::prelude::any::<[u8; 16]>()) {
            let key = import_key_from_entropy(bytes);
            proptest::prop_assert!(valid_import_key(&key));
            proptest::prop_assert_eq!(key.as_bytes()[14], b'4');
            proptest::prop_assert!(matches!(key.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
        }

        #[test]
        fn new_canvas_acknowledgements_admit_only_the_literal_child_path(
            id in "[A-Za-z0-9_-]{1,96}",
            suffix in ".{1,48}",
        ) {
            proptest::prop_assume!(id != "default");
            let exact = format!("/c/{id}");
            proptest::prop_assert!(validated_import_canvas(row(&id, &exact)).is_ok());
            let decorated = format!("{exact}{suffix}");
            proptest::prop_assert_eq!(
                validated_import_canvas(row(&id, &decorated)),
                Err(ImportNewCanvasError::Unconfirmed)
            );
            for path in [
                format!("//host.invalid{exact}"),
                format!("https://host.invalid{exact}"),
                format!("{exact}/../default"),
                format!("{exact}?next=/"),
                format!("{exact}#fragment"),
            ] {
                proptest::prop_assert_eq!(
                    validated_import_canvas(row(&id, &path)),
                    Err(ImportNewCanvasError::Unconfirmed)
                );
            }
        }

        #[test]
        fn canvas_ids_cannot_smuggle_a_path_delimiter(
            prefix in "[A-Za-z0-9_-]{0,32}",
            delimiter in proptest::sample::select(vec!['/', '\\', '.', '%', '?', '#', ':', '\0', ' ', 'é']),
            suffix in "[A-Za-z0-9_-]{0,32}",
        ) {
            let id = format!("{prefix}{delimiter}{suffix}");
            let path = format!("/c/{id}");
            proptest::prop_assert_eq!(
                validated_import_canvas(row(&id, &path)),
                Err(ImportNewCanvasError::Unconfirmed)
            );
        }
    }

    fn row(id: &str, path: &str) -> super::super::Canvas {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": "Imported", "path": path,
        }))
        .expect("minimal import acknowledgement")
    }

    #[test]
    fn import_accepts_only_a_literal_new_child_path() {
        for id in ["r1", "a-b_c", "1234"] {
            assert!(validated_import_canvas(row(id, &format!("/c/{id}"))).is_ok());
        }
        for (id, path) in [
            ("default", "/c/default"),
            ("", "/c/"),
            ("..", "/c/.."),
            ("r1", "//evil.invalid"),
            ("r1", "/c/r2"),
            ("r1", "/c/r1/"),
            ("r1", "/c/r1?x=1"),
            ("r1", "/c/r1#x"),
            ("r%31", "/c/r%31"),
            ("a/b", "/c/a/b"),
            ("a\\b", "/c/a\\b"),
        ] {
            assert_eq!(
                validated_import_canvas(row(id, path)),
                Err(ImportNewCanvasError::Unconfirmed)
            );
        }
    }

    #[test]
    fn canvas_import_distinguishes_upload_expansion_history_and_storage_limits() {
        use ImportNewCanvasError::*;
        for (status, code, expected) in [
            (413, "archive_too_large", TooLarge),
            (413, "file_too_large", ExpandedTooLarge),
            (413, "multipart_too_large", MultipartTooLarge),
            (413, "projection_too_large", ProjectionTooLarge),
            (507, "insufficient_storage", InsufficientStorage),
        ] {
            assert_eq!(import_new_error(status, code), expected);
        }
    }

    #[test]
    fn import_errors_and_keys_do_not_turn_uncertain_results_into_success() {
        assert!(valid_import_key("19e6c219-80cd-4810-b1c0-87f87d78df08"));
        assert_eq!(
            import_key_from_entropy([0; 16]),
            "00000000-0000-4000-8000-000000000000"
        );
        assert_eq!(
            import_key_from_entropy([255; 16]),
            "ffffffff-ffff-4fff-bfff-ffffffffffff"
        );
        for key in ["", "../../../", "19e6c219-80cd-4810-b1c0-87f87d78df0g"] {
            assert!(!valid_import_key(key));
        }
        assert_eq!(import_new_error(403, ""), ImportNewCanvasError::Denied);
        assert_eq!(
            import_new_error(400, "invalid_import_key"),
            ImportNewCanvasError::InvalidKey
        );
        assert_eq!(
            import_new_error(404, "canvases_unavailable"),
            ImportNewCanvasError::Unavailable
        );
        assert_eq!(
            import_new_error(408, "import_upload_timeout"),
            ImportNewCanvasError::UploadTimeout
        );
        assert_eq!(
            import_new_error(409, "canvas_limit"),
            ImportNewCanvasError::Limit
        );
        assert_eq!(
            import_new_error(409, "import_busy"),
            ImportNewCanvasError::Busy
        );
        assert_eq!(
            import_new_error(409, "import_conflict"),
            ImportNewCanvasError::Conflict
        );
        assert_eq!(
            import_new_error(400, "invalid_archive"),
            ImportNewCanvasError::BadArchive
        );
        for status in [202, 404, 500] {
            assert_eq!(
                import_new_error(status, ""),
                ImportNewCanvasError::Unconfirmed
            );
        }
    }
}
