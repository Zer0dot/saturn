use super::{skill_body, ToolContext, ToolResult};
use crate::{
    api::scene_resources::validate_resources,
    db::{self, ScenePatch},
};
use genai::chat::Tool;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::LazyLock;
use uuid::Uuid;

pub fn tool() -> Tool {
    Tool::new("publish_scene")
        .with_description("Publish interactive canvases. Create with title + source or path, no secrets. Use scene_id to patch any fields (including layout alone), list:true alone for ordered inventory.")
        .with_schema(json!({
            "type":"object", "additionalProperties":false,
            "properties": {
                "title":{"type":"string","description":"Plain text, 120 bytes max."},
                "scene_id":{"type":"string"},
                "list":{"type":"boolean"},
                "placement":{"type":"string","enum":["inline","left","right"],"description":"Defaults inline. before/after inherit anchor placement."},
                "before":{"type":"string","description":"Insert before this scene_id."},
                "after":{"type":"string","description":"Insert after this scene_id."},
                "height":{"type":"integer","minimum":180,"maximum":1200},
                "status":{"type":"string","enum":["active","minimized","removed"],"description":"Set active to restore."},
                "resources":{"type":"array","maxItems":12,"items":{"type":"string"},"description":"Exact public HTTPS URLs or osm for tiles. [] clears access. Await scene.text(i) for text, scene.image(i) or scene.tile(i,z,x,y) for ImageBitmap (zero-based resource index). Viewer consent required; handle rejection, ≤4 concurrent reads. Only request visible tiles; Saturn credits OpenStreetMap."},
                "source":{"type":"string", "description":"JS function body ≤128 KiB, no DOM, imports, storage or direct network. scene.theme: bg,surface,gold,cream,mute,amber,sky,good,hot,sans,mono. scene.views: [{side,canvas,ctx,width,height,dpr}] pre-scaled 2D CSS px. Assign scene.frame=(seconds,dt)=>{} and scene.input=({side,type,x,y,buttons,key,id,value})=>{} (pointerdown/move/up/cancel, keydown/up, control). scene.gestures(true,side=scene.placement) adds canvas wheel (deltaY px, ctrlKey), pinch (scale, dx, dy), dblclick at x,y; inline wheel needs focus unless Ctrl. scene.controls([{type:'button'|'range'|'text'|'select'|'label',id,label,value,min,max,step,options:string[]}],side=scene.placement) adds bottom bar. Or scene.ui({tag,text,id,label,type,value,style:{camelCase:cssValue},children:[]},side) for safe UI. scene.save(json) ≤32 KiB restores as scene.state (initial null). scene.tone(hz,seconds) or scene.play(monoSamples,rate) after interaction. scene.propose(label,result) offers to send single-line text ≤2048 bytes with human confirmation."},
                "path":{"type":"string","description":"Private workspace file instead of source."}
            }
        }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    list: bool,
    scene_id: Option<String>,
    path: Option<String>,
    #[serde(flatten)]
    patch: ScenePatch,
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
    let Ok(Input {
        list,
        scene_id,
        path,
        mut patch,
    }) = serde_json::from_value(args.clone())
    else {
        return ToolResult::Error("Invalid scene arguments".into());
    };
    if list {
        if args.as_object().is_none_or(|o| o.len() != 1) {
            return ToolResult::Error("Use list:true alone".into());
        }
        return match db::list_scenes(ctx.pool, ctx.agent_id).await {
            Ok(scenes) => ToolResult::Success(json!(scenes)),
            Err(_) => ToolResult::Error("Failed to list scenes".into()),
        };
    }
    if patch.title.as_ref().is_some_and(|t| !visible_text(t, 120)) {
        return ToolResult::Error(
            "Title must be visible single-line text, at most 120 bytes".into(),
        );
    }
    if patch.height.is_some_and(|h| !(180..=1200).contains(&h))
        || !matches!(
            patch.placement.as_deref(),
            None | Some("inline" | "left" | "right")
        )
        || !matches!(
            patch.status.as_deref(),
            None | Some("active" | "minimized" | "removed")
        )
        || (patch.before.is_some() && patch.after.is_some())
    {
        return ToolResult::Error(
            "Invalid placement, height, status or conflicting anchors".into(),
        );
    }
    if let Some(resources) = &patch.resources {
        if let Err(error) = validate_resources(resources) {
            return ToolResult::Error(error);
        }
    }
    let id = match scene_id.as_deref().map(Uuid::parse_str).transpose() {
        Ok(id) => id.map(|id| id.to_string()),
        Err(_) => return ToolResult::Error("Invalid scene_id".into()),
    };
    if let Some(path) = path {
        if patch.source.is_some() {
            return ToolResult::Error("Provide only one of source or path".into());
        }
        patch.source = Some(
            match skill_body::read_body_file(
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
        );
    }
    if id.is_none() && (patch.title.is_none() || patch.source.is_none()) {
        return ToolResult::Error("Create with title and either source or path".into());
    }
    if patch == ScenePatch::default() {
        return ToolResult::Error("Provide at least one change".into());
    }
    if patch.source.as_ref().is_some_and(|source| {
        source.trim().is_empty() || source.len() > 128 * 1024 || source.contains('\0')
    }) {
        return ToolResult::Error("Expected nonempty JS up to 128 KiB without NUL".into());
    }
    match db::publish_scene(ctx.pool, ctx.agent_id, id, patch).await {
        Ok(Some(receipt)) => ToolResult::Success(json!(receipt)),
        Ok(None) => {
            ToolResult::Error("Requires a live owner and matching owned scene and anchor".into())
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
        fn scene_layout_patch_preserves_omitted_fields(height in 180i64..=1200, after in any::<bool>()) {
            let mut args=json!({"scene_id":"id","height":height,"resources":[]});
            args[if after {"after"} else {"before"}]=json!("anchor");
            let input:Input=serde_json::from_value(args).unwrap();
            prop_assert!(input.patch.source.is_none() && input.patch.title.is_none());
            prop_assert_eq!(input.patch.height,Some(height));
            prop_assert_eq!(input.patch.resources,Some(Vec::<String>::new()));
            prop_assert_eq!(input.patch.after.is_some(),after);
            prop_assert_eq!(input.patch.before.is_some(),!after);
        }

        #[test]
        fn scene_text_is_bounded_by_utf8_bytes(s in "[a-zé界💡]{1,128}", limit in 0usize..512) {
            prop_assert_eq!(visible_text(&s,limit),s.len()<=limit);
        }
    }
}
