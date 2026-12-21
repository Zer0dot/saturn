use serde::Deserialize;
use web_sys::FormData;

use super::post;

#[derive(Debug, Deserialize)]
pub struct UploadFileResponse {
    pub path: String,
}

/// Upload a canvas export archive; runtime stages it and restarts to apply.
/// Caller should surface a "reconnecting" state and reload once back.
pub async fn import_canvas(file: &web_sys::File) -> Result<(), String> {
    let fill = |form: &FormData| form.append_with_blob("file", file);
    send_form("canvas/import", "import_canvas", "import", fill).await?;
    Ok(())
}

pub async fn upload_file(file: &web_sys::File) -> Result<UploadFileResponse, String> {
    upload("upload_file", |form| form.append_with_blob("file", file)).await
}

/// Upload a raw blob (e.g. a canvas export); the server derives extension +
/// mime from `filename`.
pub async fn upload_blob(
    blob: &web_sys::Blob,
    filename: &str,
) -> Result<UploadFileResponse, String> {
    let fill = |form: &FormData| form.append_with_blob_and_filename("file", blob, filename);
    upload("upload_blob", fill).await
}

async fn upload(
    name: &str,
    fill: impl FnOnce(&FormData) -> Result<(), wasm_bindgen::JsValue>,
) -> Result<UploadFileResponse, String> {
    send_form("files", name, name, fill)
        .await?
        .json()
        .await
        .map_err(|e| format!("{name} parse failed: {e}"))
}

/// POSTs a multipart form filled by `fill`; a rejection reads
/// `{rejected} returned status {status}: {body}`.
async fn send_form(
    path: &str,
    name: &str,
    rejected: &str,
    fill: impl FnOnce(&FormData) -> Result<(), wasm_bindgen::JsValue>,
) -> Result<gloo_net::http::Response, String> {
    let form = FormData::new().map_err(|e| format!("FormData::new failed: {e:?}"))?;
    fill(&form).map_err(|e| format!("FormData append failed: {e:?}"))?;
    let resp = post(path)
        .req
        .body(form)
        .map_err(|e| format!("{name} body failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("{name} request failed: {e}"))?;
    if !resp.ok() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("{rejected} returned status {status}: {text}"));
    }
    Ok(resp)
}
