use super::{skill_body, ToolContext, ToolResult};
use genai::chat::Tool;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::LazyLock;
use uuid::Uuid;

pub fn tool() -> Tool {
    Tool::new("publish_scene")
        .with_description("Publish a live interactive canvas in chat. Supply source or path, no secrets. Use scene_id to replace your scene.")
        .with_schema(json!({
            "type":"object", "additionalProperties":false, "required":["title"],
            "properties": {
                "title":{"type":"string","description":"Plain text, 120 bytes max."},
                "scene_id":{"type":"string"},
                "source":{"type":"string", "description":"JS function body ≤128 KiB, no DOM, imports, storage or network. scene.theme: bg,surface,gold,cream,mute,amber,sky,good,hot,sans,mono. scene.views: [{side,canvas,ctx,width,height,dpr}] pre-scaled 2D CSS px. Assign scene.frame=(seconds,dt)=>{} and scene.input=({side,type,x,y,buttons,key,id,value})=>{} (pointerdown/move/up/cancel, keydown/up, control). scene.controls([{type:'button'|'range'|'text'|'select'|'label',id,label,value,min,max,step,options:string[]}],side=scene.placement) adds bottom bar. Or scene.ui({tag,text,id,label,type,value,style:{camelCase:cssValue},children:[]},side) for safe UI. scene.save(json) ≤32 KiB restores as scene.state (initial null). scene.tone(hz,seconds) or scene.play(monoSamples,rate) after interaction. scene.propose(label,result) offers to send single-line text ≤2048 bytes with human confirmation."},
                "path":{"type":"string","description":"Private workspace file instead of source."}
            }
        }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    title: String,
    source: Option<String>,
    path: Option<String>,
    scene_id: Option<String>,
}

pub(crate) fn visible_text(text: &str, max: usize) -> bool {
    static FORBIDDEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"[\p{C}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}]|(?i:\[(?:file|attachment):)",
        )
        .unwrap()
    });
    static VISIBLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\pL\pN\pP\pS]").unwrap());
    text.len() <= max && !FORBIDDEN.is_match(text) && VISIBLE.is_match(text)
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Ok(input) = serde_json::from_value::<Input>(args.clone()) else {
        return ToolResult::Error("Expected title, source or path, and optional scene_id".into());
    };
    if !visible_text(&input.title, 120) {
        return ToolResult::Error(
            "Title must be visible single-line text, at most 120 bytes".into(),
        );
    }
    let id = match input.scene_id.as_deref().map(Uuid::parse_str).transpose() {
        Ok(id) => id.map(|id| id.to_string()),
        Err(_) => return ToolResult::Error("Invalid scene_id".into()),
    };
    let source = match (input.source, input.path) {
        (Some(source), None) => source,
        (None, Some(path)) => match skill_body::read_body_file(
            &path,
            ctx.workspace_dir,
            None,
            ctx.config.bash.user.as_deref(),
        )
        .await
        {
            Ok(source) => source,
            Err(_) => {
                return ToolResult::Error("Cannot read scene file in private workspace".into())
            }
        },
        _ => return ToolResult::Error("Provide exactly one of source or path".into()),
    };
    if source.trim().is_empty() || source.len() > 128 * 1024 || source.contains('\0') {
        return ToolResult::Error("Expected nonempty JS up to 128 KiB without NUL".into());
    }
    match crate::db::publish_scene(ctx.pool, ctx.agent_id, id, &input.title, &source).await {
        Ok(Some((scene_id, revision))) => ToolResult::Success(
            json!({"scene_id":scene_id,"title":input.title,"revision":revision}),
        ),
        Ok(None) => {
            ToolResult::Error("Only a live owner can publish or update an existing scene".into())
        }
        Err(_) => ToolResult::Error("Failed to save scene".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn scene_text_is_bounded_by_utf8_bytes(s in "[a-zé界💡]{1,128}", limit in 0usize..512) {
            prop_assert_eq!(visible_text(&s,limit),s.len()<=limit);
        }
    }
}
