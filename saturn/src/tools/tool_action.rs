use super::{http_integration, ToolContext, ToolResult};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

const MAX_REQUEST_BYTES: u64 = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_ACTIONS: usize = 8;

#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    HttpIntegration {
        integration: String,
        arguments: serde_json::Map<String, Value>,
    },
}

impl Action {
    async fn execute(self, ctx: &ToolContext<'_>) -> ToolResult {
        match self {
            Self::HttpIntegration {
                integration,
                arguments,
            } => {
                if super::validate_tool_name(&integration).is_err() {
                    return ToolResult::Error("invalid_integration_name".into());
                }
                let args = Value::Object(arguments);
                let decision =
                    crate::approval::decide_brokered(ctx.pool, &integration, &args).await;
                if let Some(blocked) = decision.blocked_message() {
                    return ToolResult::Error(blocked);
                }
                http_integration::exec_brokered(ctx, &integration, &args).await
            }
        }
    }
}

async fn request(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
) -> Result<Option<Action>, String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_REQUEST_BYTES + 1)
        .read_until(b'\n', &mut bytes)
        .await
        .map_err(|_| "Saturn action channel failed".to_string())?;
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() as u64 > MAX_REQUEST_BYTES || !bytes.ends_with(b"\n") {
        return Err("Saturn action request is over the limit or incomplete".into());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "Invalid Saturn action request".into())
}

pub(super) async fn serve(
    ctx: &ToolContext<'_>,
    reader: impl AsyncRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
) -> Result<(), String> {
    let mut reader = BufReader::new(reader);
    for index in 0..=MAX_ACTIONS {
        let Some(action) = request(&mut reader).await? else {
            return Ok(());
        };
        if index == MAX_ACTIONS {
            return Err("Saturn action limit reached".into());
        }
        let result = match action.execute(ctx).await {
            ToolResult::Success(result) => result,
            ToolResult::SuccessWithBinary(..) => {
                return Err("Unsupported Saturn action result".into())
            }
            ToolResult::Error(error) if error == "integration_credential_pending" => {
                return Err("Integration credentials are pending. Wait for the existing request before explicitly retrying.".into());
            }
            ToolResult::Error(error) => return Err(format!("Saturn action failed: {error}")),
        };
        let mut frame =
            serde_json::to_vec(&json!({ "result": result })).map_err(|e| e.to_string())?;
        if frame.len() >= MAX_RESPONSE_BYTES {
            return Err("Saturn action result is over the limit".into());
        }
        frame.push(b'\n');
        writer
            .write_all(&frame)
            .await
            .map_err(|_| "Saturn action channel failed".to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn action_frame_cannot_select_identity_or_other_dispatch() {
        let valid = br#"{"operation":"http_integration","integration":"sample","arguments":{"agent_id":"business-field"}}"#;
        let mut frame = valid.to_vec();
        frame.push(b'\n');
        assert!(matches!(
            request(&mut frame.as_slice()).await.unwrap(),
            Some(Action::HttpIntegration { .. })
        ));
        let mut frame = &b"{\"operation\":\"http_integration\",\"integration\":\"sample\",\"arguments\":{},\"agent_id\":\"other\"}\n"[..];
        assert!(request(&mut frame).await.is_err());
        let mut frame = &b"{\"operation\":\"browse_tools\",\"arguments\":{}}\n"[..];
        assert!(request(&mut frame).await.is_err());
    }

    #[tokio::test]
    async fn action_frame_buffer_is_bounded_without_newline() {
        let data = vec![b' '; MAX_REQUEST_BYTES as usize * 2];
        let mut input = data.as_slice();
        assert!(request(&mut input).await.is_err());
        assert_eq!(input.len(), MAX_REQUEST_BYTES as usize - 1);
        assert!(request(&mut b"".as_slice()).await.unwrap().is_none());
    }
}
