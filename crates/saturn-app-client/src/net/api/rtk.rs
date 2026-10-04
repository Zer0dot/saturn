use serde::Deserialize;

use super::{api_call, get, BASE_URL};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CanvasRtkSavings {
    pub canvas_id: String,
    pub observations: u64,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub estimated_saved_tokens: u64,
}

pub async fn fetch_canvas_rtk_savings() -> Result<CanvasRtkSavings, String> {
    api_call(
        get(&format!("{BASE_URL}/canvas/rtk-savings")),
        None,
        "fetch_canvas_rtk_savings",
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canvas_counts_survive_wasm32_width_and_require_complete_data() {
        let value: CanvasRtkSavings = serde_json::from_str(
            r#"{"canvas_id":"canvas-a","observations":4294967297,"input_bytes":999999999999,"output_bytes":500000000000,"estimated_saved_tokens":124999999999}"#,
        )
        .unwrap();
        assert_eq!(value.observations, 4_294_967_297);
        assert_eq!(value.estimated_saved_tokens, 124_999_999_999);
        assert!(serde_json::from_str::<CanvasRtkSavings>(r#"{"canvas_id":"a"}"#).is_err());
    }
}
