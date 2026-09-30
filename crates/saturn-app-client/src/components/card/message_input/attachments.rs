use dioxus::prelude::*;

use crate::helpers::format::format_file_size;
use crate::models::{ModelsState, PendingFile, TierModelsState, UploadStatus};

pub(super) fn is_image_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/svg+xml"
    )
}

/// Media names for a route that uses file references instead of native parts.
pub(super) fn unviewable_media_phrase(files: &[PendingFile]) -> Option<&'static str> {
    let has_image = files.iter().any(|f| f.mime_type.starts_with("image/"));
    let has_audio = files.iter().any(|f| f.mime_type.starts_with("audio/"));
    match (has_image, has_audio) {
        (true, true) => Some("images and audio"),
        (true, false) => Some("images"),
        (false, true) => Some("audio"),
        (false, false) => None,
    }
}

/// Composer notice when Saturn routes attached media through file references.
/// `agent_model` is the node's override; `None` resolves to the default tier.
pub(super) fn media_warning(
    files: &[PendingFile],
    agent_model: Option<&str>,
    tiers: &TierModelsState,
    registry: &ModelsState,
) -> Option<String> {
    let model_id = tiers.effective_model(agent_model);
    // An unknown model reads as image-capable; SVG still uses a file path.
    if model_id.is_empty() {
        return None;
    }
    let media = if registry.supports_images(&model_id) {
        if files.iter().any(|f| f.mime_type == "image/svg+xml") {
            "SVG images"
        } else {
            return None;
        }
    } else {
        unviewable_media_phrase(files)?
    };
    let label = registry.label_for(&model_id).unwrap_or(model_id);
    Some(format!(
        "For {label}, Saturn sends attached {media} as file paths instead of native media."
    ))
}

/// Whether the composer must fetch the agent's model before it can judge
/// media capability: the graph bootstrap carries `model`, but an agent
/// spawned over SSE this session arrives without one and never refetches.
pub(super) fn needs_model_probe(
    files: &[PendingFile],
    agent_id: &str,
    model_known: bool,
    already_probed: bool,
) -> bool {
    !agent_id.starts_with("local-")
        && !model_known
        && !already_probed
        && unviewable_media_phrase(files).is_some()
}

pub(super) fn file_extension(name: &str) -> &str {
    name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("")
}

#[component]
pub(super) fn AttachmentChip(file: PendingFile, on_remove: EventHandler<usize>) -> Element {
    let size_str = format_file_size(file.size_bytes);
    let ext = file_extension(&file.name).to_uppercase();
    let local_id = file.local_id;

    let (status_class, status_icon) = match &file.status {
        UploadStatus::Uploading => ("text-sky animate-pulse", "..."),
        UploadStatus::Done => ("text-good", "ok"),
        UploadStatus::Error(_) => ("text-hot", "err"),
    };

    rsx! {
        div {
            class: "flex items-center gap-1.5 px-2 py-1 bg-gray-800 rounded border border-gray-600 max-w-[200px]",
            if let Some(ref url) = file.preview_url {
                img {
                    src: "{url}",
                    class: "w-8 h-8 rounded object-cover flex-shrink-0",
                }
            } else {
                span {
                    class: "text-[9px] text-gray-400 font-mono bg-gray-700 px-1 py-0.5 rounded flex-shrink-0",
                    "{ext}"
                }
            }
            div {
                class: "min-w-0 flex-1",
                p {
                    class: "text-[10px] text-gray-300 truncate",
                    title: "{file.name}",
                    "{file.name}"
                }
                p {
                    class: "text-[9px] text-gray-500",
                    "{size_str}"
                }
            }
            span {
                class: "text-[9px] {status_class}",
                "{status_icon}"
            }
            button {
                class: "text-mute hover:text-hot text-xs leading-none",
                onclick: move |_| on_remove.call(local_id),
                "x"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(mime: &str) -> PendingFile {
        PendingFile {
            local_id: 0,
            name: "f".into(),
            mime_type: mime.into(),
            size_bytes: 1,
            last_modified: 0.0,
            preview_url: None,
            status: UploadStatus::Done,
            uploaded_path: None,
        }
    }

    #[test]
    fn media_phrase_covers_images_audio_and_both() {
        let p = |mime: &str| unviewable_media_phrase(&[file(mime)]);
        assert_eq!(p("image/png"), Some("images"));
        assert_eq!(p("audio/wav"), Some("audio"));
        assert_eq!(
            unviewable_media_phrase(&[file("image/png"), file("audio/wav")]),
            Some("images and audio")
        );
    }

    #[test]
    fn media_phrase_is_none_for_documents() {
        // A PDF degrades too, but with a shell-extraction path — no warning.
        assert_eq!(unviewable_media_phrase(&[file("application/pdf")]), None);
        assert_eq!(unviewable_media_phrase(&[]), None);
    }

    #[test]
    fn media_phrase_covers_svg_and_other_images() {
        let p = |mime: &str| unviewable_media_phrase(&[file(mime)]);
        assert_eq!(p("image/svg+xml"), Some("images"));
        assert_eq!(p("image/heic"), Some("images"));
        assert_eq!(p("image/tiff"), Some("images"));
    }

    fn registry() -> ModelsState {
        let json = r#"{"models":[
            {"id":"deepseek-v4-flash","genai_name":"deepseek::deepseek-v4-flash",
             "provider":"deepseek","label":"DeepSeek V4 Flash","dispatchable":true,
             "supports_images":false},
            {"id":"claude-opus-4-8","genai_name":"claude-opus-4-8","provider":"anthropic",
             "label":"Claude Opus 4.8","dispatchable":true,"supports_images":true}
        ]}"#;
        ModelsState {
            models: serde_json::from_str::<crate::models::ModelsResponse>(json)
                .unwrap()
                .models,
            loaded: true,
        }
    }

    fn tiers(default_model: &str) -> TierModelsState {
        TierModelsState {
            tiers: crate::models::TierModels {
                cheap: default_model.into(),
                ..Default::default()
            },
            default_tier: crate::models::TierName::Cheap,
            ..Default::default()
        }
    }

    #[test]
    fn model_probe_fires_once_per_agent_and_only_for_media() {
        let png = [file("image/png")];
        assert!(needs_model_probe(&png, "agent-1", false, false));
        // Known model, already probed, no media, or an unsaved draft: no fetch.
        assert!(!needs_model_probe(&png, "agent-1", true, false));
        assert!(!needs_model_probe(&png, "agent-1", false, true));
        assert!(!needs_model_probe(&[], "agent-1", false, false));
        assert!(!needs_model_probe(&png, "local-42", false, false));
        // A PDF degrades without a warning, so it never justifies the fetch.
        assert!(!needs_model_probe(
            &[file("application/pdf")],
            "agent-1",
            false,
            false
        ));
    }

    #[test]
    fn svg_reference_warning_and_model_probe_apply_to_image_capable_models() {
        let svg = [file("image/svg+xml")];
        assert!(needs_model_probe(&svg, "agent-1", false, false));
        assert!(!needs_model_probe(&svg, "agent-1", false, true));
        assert_eq!(
            media_warning(&svg, Some("claude-opus-4-8"), &tiers("claude-opus-4-8"), &registry())
                .as_deref(),
            Some("For Claude Opus 4.8, Saturn sends attached SVG images as file paths instead of native media.")
        );
        assert_eq!(
            media_warning(&svg, Some("my-alias"), &tiers("claude-opus-4-8"), &registry())
                .as_deref(),
            Some("For my-alias, Saturn sends attached SVG images as file paths instead of native media.")
        );
        assert_eq!(
            media_warning(
                &[file("image/png")],
                Some("claude-opus-4-8"),
                &tiers("claude-opus-4-8"),
                &registry()
            ),
            None
        );
    }

    #[test]
    fn media_warning_names_the_agents_own_image_blind_model() {
        let warning = media_warning(
            &[file("image/png")],
            Some("deepseek-v4-flash"),
            &tiers("claude-opus-4-8"),
            &registry(),
        );
        assert_eq!(
            warning.as_deref(),
            Some("For DeepSeek V4 Flash, Saturn sends attached images as file paths instead of native media.")
        );
    }

    #[test]
    fn unverified_custom_model_warning_describes_route_not_inability() {
        let json = r#"{"models":[{"id":"openai::glm-5.1",
            "genai_name":"openai::glm-5.1","provider":"custom",
            "label":"Gateway Model","dispatchable":true,"supports_images":false}]}"#;
        let models = ModelsState {
            models: serde_json::from_str::<crate::models::ModelsResponse>(json)
                .unwrap()
                .models,
            loaded: true,
        };
        let warning = media_warning(
            &[file("image/png")],
            Some("openai::glm-5.1"),
            &tiers("openai::glm-5.1"),
            &models,
        )
        .unwrap();
        assert_eq!(warning, "For Gateway Model, Saturn sends attached images as file paths instead of native media.");
        assert!(!warning.contains("can't see"));
    }

    #[test]
    fn media_warning_follows_the_default_tier_when_the_agent_has_no_override() {
        let png = [file("image/png")];
        let blind = tiers("deepseek-v4-flash");
        assert_eq!(
            media_warning(&png, None, &blind, &registry()).as_deref(),
            Some("For DeepSeek V4 Flash, Saturn sends attached images as file paths instead of native media.")
        );
        // An override onto a capable model outranks an image-blind tier.
        assert_eq!(
            media_warning(&png, Some("claude-opus-4-8"), &blind, &registry()),
            None
        );
    }

    #[test]
    fn media_warning_resolves_a_resolved_genai_name() {
        // Agent-spawned agents store the tier's resolved genai name.
        let warning = media_warning(
            &[file("audio/wav")],
            Some("deepseek::deepseek-v4-flash"),
            &tiers("claude-opus-4-8"),
            &registry(),
        );
        assert_eq!(
            warning.as_deref(),
            Some("For DeepSeek V4 Flash, Saturn sends attached audio as file paths instead of native media.")
        );
    }

    #[test]
    fn media_warning_stays_silent_without_media_or_a_loaded_tier() {
        let png = [file("image/png")];
        let blind = tiers("deepseek-v4-flash");
        assert_eq!(media_warning(&[], None, &blind, &registry()), None);
        // Tier fetch still in flight — no model id to judge.
        assert_eq!(
            media_warning(&png, None, &TierModelsState::default(), &registry()),
            None
        );
        // Unknown model (operator alias) reads as capable.
        assert_eq!(
            media_warning(&png, Some("my-alias"), &blind, &registry()),
            None
        );
    }
}
