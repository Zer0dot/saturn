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
