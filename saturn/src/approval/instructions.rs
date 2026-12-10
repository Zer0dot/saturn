use serde::Serialize;
use sqlx::SqliteExecutor;

pub const KEY: &str = "tool_approval_judge_instructions";
const MAX_BYTES: usize = 4_096;

pub(super) const UNREADABLE: &str = "stored LLM judge instructions are unreadable";

#[derive(Default, Serialize)]
#[serde(transparent)]
pub(crate) struct JudgeInstructions(String);

impl JudgeInstructions {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let text = raw.replace("\r\n", "\n").replace('\r', "\n");
        if text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            return Err("LLM judge instructions cannot contain control characters".into());
        }
        let text = text.trim();
        if text.len() > MAX_BYTES {
            return Err(format!(
                "LLM judge instructions must be at most {MAX_BYTES} UTF-8 bytes"
            ));
        }
        Ok(Self(text.into()))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

pub(crate) async fn load<'e>(
    executor: impl SqliteExecutor<'e>,
) -> Result<JudgeInstructions, &'static str> {
    let raw: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(KEY)
        .fetch_optional(executor)
        .await
        .map_err(|_| UNREADABLE)?;
    let Some(raw) = raw else {
        return Ok(JudgeInstructions::default());
    };
    let text: String = serde_json::from_str(&raw).map_err(|_| UNREADABLE)?;
    JudgeInstructions::parse(&text).map_err(|_| UNREADABLE)
}
