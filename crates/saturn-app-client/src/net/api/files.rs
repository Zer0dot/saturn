use serde::Deserialize;

use super::{post, BASE_URL};

#[derive(Debug, Deserialize)]
pub struct UploadFileResponse {
    pub path: String,
    #[allow(dead_code)]
    pub size_bytes: u64,
    #[allow(dead_code)]
    pub mime_type: String,
}

pub async fn upload_file(file: &web_sys::File) -> Result<UploadFileResponse, String> {
    let form_data = web_sys::FormData::new().map_err(|e| format!("FormData::new failed: {e:?}"))?;

    form_data
        .append_with_blob("file", file)
        .map_err(|e| format!("FormData append failed: {e:?}"))?;

    send_upload(form_data, "upload_file").await
}

/// Upload a raw blob (e.g. a canvas export); the server derives extension +
/// mime from `filename`.
pub async fn upload_blob(
    blob: &web_sys::Blob,
    filename: &str,
) -> Result<UploadFileResponse, String> {
    let form_data = web_sys::FormData::new().map_err(|e| format!("FormData::new failed: {e:?}"))?;

    form_data
        .append_with_blob_and_filename("file", blob, filename)
        .map_err(|e| format!("FormData append failed: {e:?}"))?;

    send_upload(form_data, "upload_blob").await
}

async fn send_upload(
    form_data: web_sys::FormData,
    ctx: &str,
) -> Result<UploadFileResponse, String> {
    let resp = post(&format!("{BASE_URL}/files"))
        .body(form_data)
        .map_err(|e| format!("{ctx} body failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("{ctx} request failed: {e}"))?;

    if !resp.ok() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("{ctx} returned status {status}: {text}"));
    }

    resp.json::<UploadFileResponse>()
        .await
        .map_err(|e| format!("{ctx} parse failed: {e}"))
}
