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

    let resp = post(&format!("{BASE_URL}/files"))
        .body(form_data)
        .map_err(|e| format!("upload_file body failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("upload_file request failed: {e}"))?;

    if !resp.ok() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("upload_file returned status {status}: {text}"));
    }

    resp.json::<UploadFileResponse>()
        .await
        .map_err(|e| format!("upload_file parse failed: {e}"))
}
