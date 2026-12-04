//! Native media input policy for resolved models and their wire adapters.
//!
//! Resolve the adapter first, normalize only its namespace, select one model
//! profile, then decide MIME and animation support. Unknown names reference the
//! original file. Family rules inherit future versions; narrower exceptions
//! can withhold media without changing upload or download behavior.

use genai::adapter::AdapterKind;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MediaKind {
    Png,
    Jpeg,
    WebP,
    Gif,
    Pdf,
    Mpeg,
    Wav,
}

const IMAGE_GIF: &[MediaKind] = &[
    MediaKind::Png,
    MediaKind::Jpeg,
    MediaKind::WebP,
    MediaKind::Gif,
];
const IMAGE_PDF_GIF: &[MediaKind] = &[
    MediaKind::Png,
    MediaKind::Jpeg,
    MediaKind::WebP,
    MediaKind::Gif,
    MediaKind::Pdf,
];
const GEMINI_MEDIA: &[MediaKind] = &[
    MediaKind::Png,
    MediaKind::Jpeg,
    MediaKind::WebP,
    MediaKind::Pdf,
    MediaKind::Mpeg,
    MediaKind::Wav,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AnimationMode {
    StaticOnly,
    AnimatedAllowed,
}

#[derive(PartialEq, Eq, Debug)]
struct MediaProfile {
    kinds: &'static [MediaKind],
    animated: &'static [MediaKind],
}

static ANTHROPIC: MediaProfile = MediaProfile {
    kinds: IMAGE_PDF_GIF,
    animated: &[],
};
static GEMINI: MediaProfile = MediaProfile {
    kinds: GEMINI_MEDIA,
    animated: &[],
};
static RESPONSES: MediaProfile = MediaProfile {
    kinds: IMAGE_PDF_GIF,
    animated: &[],
};
static CHAT: MediaProfile = MediaProfile {
    kinds: IMAGE_GIF,
    animated: &[],
};
static KIMI: MediaProfile = MediaProfile {
    kinds: IMAGE_GIF,
    animated: &[MediaKind::Gif, MediaKind::WebP],
};
static DEEPSEEK: MediaProfile = MediaProfile {
    kinds: IMAGE_GIF,
    animated: &[],
};

#[derive(Clone, Copy)]
enum Action {
    Allow(&'static MediaProfile),
    Reference,
}

#[derive(Clone, Copy)]
struct Rule {
    adapter: AdapterKind,
    pattern: &'static str,
    action: Action,
}

// Anchored: '*' matches >=1 model char, '@' >=1 digit, '#' one digit.
// More literal characters win; exact wins first, then fewer wildcards.
// Equal-rank reference/conflicting allows fail closed, regardless of row order.
const fn allow(
    adapter: AdapterKind,
    pattern: &'static str,
    profile: &'static MediaProfile,
) -> Rule {
    Rule {
        adapter,
        pattern,
        action: Action::Allow(profile),
    }
}

const fn reference(adapter: AdapterKind, pattern: &'static str) -> Rule {
    Rule {
        adapter,
        pattern,
        action: Action::Reference,
    }
}

const RULES: &[Rule] = &[
    reference(AdapterKind::Anthropic, "claude-opus-*-text"),
    reference(AdapterKind::Anthropic, "claude-sonnet-*-text"),
    reference(AdapterKind::Anthropic, "claude-haiku-*-text"),
    allow(AdapterKind::Anthropic, "claude-opus-*", &ANTHROPIC),
    allow(AdapterKind::Anthropic, "claude-fable-*", &ANTHROPIC),
    allow(AdapterKind::Anthropic, "claude-sonnet-*", &ANTHROPIC),
    allow(AdapterKind::Anthropic, "claude-haiku-*", &ANTHROPIC),
    allow(AdapterKind::Gemini, "gemini-2.@-pro", &GEMINI),
    allow(AdapterKind::Gemini, "gemini-2.@-flash", &GEMINI),
    allow(AdapterKind::Gemini, "gemini-2.@-flash-lite", &GEMINI),
    allow(AdapterKind::Gemini, "gemini-3.@-flash", &GEMINI),
    allow(AdapterKind::Gemini, "gemini-3.@-flash-lite", &GEMINI),
    reference(AdapterKind::OpenAIResp, "gpt-*-text"),
    reference(AdapterKind::OpenAIResp, "gpt-*-text*"),
    reference(AdapterKind::OpenAIResp, "gpt-*-search"),
    reference(AdapterKind::OpenAIResp, "gpt-*-search*"),
    reference(AdapterKind::OpenAIResp, "gpt-*-codex"),
    reference(AdapterKind::OpenAIResp, "gpt-*-codex*"),
    reference(AdapterKind::OpenAIResp, "gpt-*-audio"),
    reference(AdapterKind::OpenAIResp, "gpt-*-audio*"),
    reference(AdapterKind::OpenAIResp, "gpt-*-realtime"),
    reference(AdapterKind::OpenAIResp, "gpt-*-realtime*"),
    reference(AdapterKind::OpenAIResp, "gpt-*-transcribe"),
    reference(AdapterKind::OpenAIResp, "gpt-*-transcribe*"),
    reference(AdapterKind::OpenAIResp, "gpt-*-tts"),
    reference(AdapterKind::OpenAIResp, "gpt-*-tts*"),
    allow(AdapterKind::OpenAIResp, "gpt-*-sol", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "gpt-*-terra", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "gpt-*-luna", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "gpt-*-astra", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "gpt-5", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "gpt-5.*", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "gpt-5-####-##-##", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "gpt-4.1", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "gpt-4.1-*", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "gpt-4o", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "gpt-4o-mini", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "gpt-4o-*", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "o3", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "o3-####-##-##", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "o4-mini", &RESPONSES),
    allow(AdapterKind::OpenAIResp, "o4-mini-####-##-##", &RESPONSES),
    reference(AdapterKind::OpenAI, "gpt-*-text"),
    reference(AdapterKind::OpenAI, "gpt-*-text*"),
    reference(AdapterKind::OpenAI, "gpt-*-search"),
    reference(AdapterKind::OpenAI, "gpt-*-search*"),
    reference(AdapterKind::OpenAI, "gpt-*-codex"),
    reference(AdapterKind::OpenAI, "gpt-*-codex*"),
    reference(AdapterKind::OpenAI, "gpt-*-audio"),
    reference(AdapterKind::OpenAI, "gpt-*-audio*"),
    reference(AdapterKind::OpenAI, "gpt-*-realtime"),
    reference(AdapterKind::OpenAI, "gpt-*-realtime*"),
    reference(AdapterKind::OpenAI, "gpt-*-transcribe"),
    reference(AdapterKind::OpenAI, "gpt-*-transcribe*"),
    reference(AdapterKind::OpenAI, "gpt-*-tts"),
    reference(AdapterKind::OpenAI, "gpt-*-tts*"),
    allow(AdapterKind::OpenAI, "gpt-4o", &CHAT),
    allow(AdapterKind::OpenAI, "gpt-4o-mini", &CHAT),
    allow(AdapterKind::OpenAI, "gpt-4o-*", &CHAT),
    allow(AdapterKind::OpenAI, "kimi-k2.6", &KIMI),
    allow(AdapterKind::OpenAI, "kimi-k3", &KIMI),
    allow(AdapterKind::OpenAI, "kimi-k2.7-code", &KIMI),
    allow(AdapterKind::DeepSeek, "deepseek-flash", &DEEPSEEK),
];

const MAX_MEDIA_MODEL_ID_BYTES: usize = 512;

fn model_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

pub(crate) fn pattern_matches(pattern: &str, id: &str) -> bool {
    let id = id.as_bytes();
    if id.is_empty() || id.len() > MAX_MEDIA_MODEL_ID_BYTES || !id.iter().copied().all(model_char) {
        return false;
    }
    let mut previous = vec![false; id.len() + 1];
    previous[0] = true;
    for token in pattern.bytes() {
        let mut next = vec![false; id.len() + 1];
        for end in 1..=id.len() {
            next[end] = match token {
                b'*' => previous[end - 1] || next[end - 1],
                b'@' => id[end - 1].is_ascii_digit() && (previous[end - 1] || next[end - 1]),
                b'#' => previous[end - 1] && id[end - 1].is_ascii_digit(),
                literal => previous[end - 1] && literal == id[end - 1],
            };
        }
        previous = next;
    }
    previous[id.len()]
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Specificity {
    exact: bool,
    literals: usize,
    fewer_wildcards: usize,
}

fn rank(pattern: &str) -> Specificity {
    let wildcards = pattern
        .bytes()
        .filter(|b| matches!(b, b'*' | b'@' | b'#'))
        .count();
    Specificity {
        exact: wildcards == 0,
        literals: pattern.len() - wildcards,
        fewer_wildcards: usize::MAX - wildcards,
    }
}

/// The per-model input switches: image, PDF and audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Modality {
    Image,
    Pdf,
    Audio,
}

impl Modality {
    pub const ALL: [Self; 3] = [Self::Image, Self::Pdf, Self::Audio];

    fn of(kind: MediaKind) -> Self {
        match kind {
            MediaKind::Png | MediaKind::Jpeg | MediaKind::WebP | MediaKind::Gif => Self::Image,
            MediaKind::Pdf => Self::Pdf,
            MediaKind::Mpeg | MediaKind::Wav => Self::Audio,
        }
    }

    fn probe(self) -> MediaKind {
        match self {
            Self::Image => MediaKind::Png,
            Self::Pdf => MediaKind::Pdf,
            Self::Audio => MediaKind::Mpeg,
        }
    }
}

/// Per-modality yes/no, `None` = unknown (reports) or automatic (overrides).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Modalities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<bool>,
}

impl Modalities {
    /// An exhaustive list of normalized names; `file` is document (PDF) input.
    pub fn from_names<S: AsRef<str>>(names: &[S]) -> Self {
        let has = |name: &str| Some(names.iter().any(|m| m.as_ref() == name));
        Self {
            image: has("image"),
            pdf: has("file"),
            audio: has("audio"),
        }
    }

    pub fn get(self, modality: Modality) -> Option<bool> {
        match modality {
            Modality::Image => self.image,
            Modality::Pdf => self.pdf,
            Modality::Audio => self.audio,
        }
    }

    pub fn set(&mut self, modality: Modality, value: Option<bool>) {
        match modality {
            Modality::Image => self.image = value,
            Modality::Pdf => self.pdf = value,
            Modality::Audio => self.audio = value,
        }
    }

    pub fn is_unset(self) -> bool {
        self == Self::default()
    }
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum StoredModalities {
    Names(Vec<String>),
    Flags(Modalities),
}

/// Reads per-model reports stored as flags or as a legacy name list.
pub fn deserialize_reports<'de, D>(
    deserializer: D,
) -> Result<std::collections::BTreeMap<String, Modalities>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let stored: std::collections::BTreeMap<String, StoredModalities> =
        serde::Deserialize::deserialize(deserializer)?;
    Ok(stored
        .into_iter()
        .map(|(id, report)| {
            let report = match report {
                StoredModalities::Names(names) => Modalities::from_names(&names),
                StoredModalities::Flags(flags) => flags,
            };
            (id, report)
        })
        .collect())
}

/// A resolved model name plus what its provider reported and what the user
/// chose. Per modality: user override, then report, then the built-in table.
#[derive(Clone, Copy, Debug)]
pub struct MediaTarget<'a> {
    pub model: &'a str,
    pub reported: Modalities,
    pub user: Modalities,
}

impl<'a> From<&'a str> for MediaTarget<'a> {
    fn from(model: &'a str) -> Self {
        Self {
            model,
            reported: Modalities::default(),
            user: Modalities::default(),
        }
    }
}
impl<'a> From<&'a String> for MediaTarget<'a> {
    fn from(model: &'a String) -> Self {
        model.as_str().into()
    }
}

const OPENAI_CHAT_WIRE: &[MediaKind] = &[
    MediaKind::Png,
    MediaKind::Jpeg,
    MediaKind::WebP,
    MediaKind::Gif,
    MediaKind::Pdf,
    MediaKind::Mpeg,
    MediaKind::Wav,
];

/// What each genai wire serializes natively; overrides cannot exceed it.
fn wire_kinds(adapter: AdapterKind) -> &'static [MediaKind] {
    match adapter {
        AdapterKind::OpenAI | AdapterKind::DeepSeek => OPENAI_CHAT_WIRE,
        AdapterKind::OpenAIResp | AdapterKind::Anthropic => IMAGE_PDF_GIF,
        AdapterKind::Gemini => GEMINI_MEDIA,
        _ => &[],
    }
}

#[derive(Clone, Copy)]
struct Effective {
    kinds: u8,
    animated: &'static [MediaKind],
}

impl Effective {
    fn has(self, kind: MediaKind) -> bool {
        self.kinds & (1 << kind as u8) != 0
    }
}

/// Where an effective modality came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ModalitySource {
    Override,
    Discovered,
    Builtin,
    /// The model's wire cannot carry this modality natively.
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ModalityState {
    pub enabled: bool,
    pub source: ModalitySource,
}

/// Each modality's effective state, in [`Modality::ALL`] order.
pub fn effective_modalities<'a>(target: impl Into<MediaTarget<'a>>) -> [ModalityState; 3] {
    let target = target.into();
    let resolved = resolve(target);
    Modality::ALL.map(|modality| {
        let Some((adapter, effective)) = resolved else {
            return ModalityState {
                enabled: false,
                source: ModalitySource::Unsupported,
            };
        };
        let source = if !carries(adapter, modality) {
            ModalitySource::Unsupported
        } else if target.user.get(modality).is_some() {
            ModalitySource::Override
        } else if target.reported.get(modality).is_some() {
            ModalitySource::Discovered
        } else {
            ModalitySource::Builtin
        };
        ModalityState {
            enabled: effective.is_some_and(|e| e.has(modality.probe())),
            source,
        }
    })
}

fn carries(adapter: AdapterKind, modality: Modality) -> bool {
    wire_kinds(adapter)
        .iter()
        .any(|kind| Modality::of(*kind) == modality)
}

/// Whether `model`'s wire can carry `modality` natively at all.
pub fn wire_carries(model: &str, modality: Modality) -> bool {
    AdapterKind::from_model(model).is_ok_and(|adapter| carries(adapter, modality))
}

fn resolve(target: MediaTarget<'_>) -> Option<(AdapterKind, Option<Effective>)> {
    let model = target.model;
    if model.len() > MAX_MEDIA_MODEL_ID_BYTES + "openai_resp::".len() {
        return None;
    }
    let adapter = AdapterKind::from_model(model).ok()?;
    let id = match adapter {
        AdapterKind::Anthropic => model.strip_prefix("anthropic::").unwrap_or(model),
        AdapterKind::Gemini => model.strip_prefix("gemini::").unwrap_or(model),
        AdapterKind::OpenAIResp => model.strip_prefix("openai_resp::").unwrap_or(model),
        AdapterKind::OpenAI => model.strip_prefix("openai::").unwrap_or(model),
        AdapterKind::DeepSeek => model.strip_prefix("deepseek::").unwrap_or(model),
        _ => return None,
    };
    let builtin = select_profile(adapter, id, RULES);
    let mut kinds = 0u8;
    for kind in wire_kinds(adapter) {
        let modality = Modality::of(*kind);
        let on = target
            .user
            .get(modality)
            .or(target.reported.get(modality))
            .unwrap_or_else(|| builtin.is_some_and(|p| p.kinds.contains(kind)));
        if on {
            kinds |= 1 << *kind as u8;
        }
    }
    let effective = (kinds != 0).then(|| Effective {
        kinds,
        animated: builtin.map_or(&[][..], |p| p.animated),
    });
    Some((adapter, effective))
}

fn effective_profile(target: MediaTarget<'_>) -> Option<Effective> {
    resolve(target).and_then(|(_, effective)| effective)
}

fn select_profile(adapter: AdapterKind, id: &str, rules: &[Rule]) -> Option<&'static MediaProfile> {
    let mut best: Option<(Specificity, Option<&MediaProfile>)> = None;
    for rule in rules {
        if rule.adapter != adapter || !pattern_matches(rule.pattern, id) {
            continue;
        }
        let score = rank(rule.pattern);
        let candidate = match rule.action {
            Action::Allow(profile) => Some(profile),
            Action::Reference => None,
        };
        match &mut best {
            Some((rank, profile)) if score == *rank => {
                if *profile != candidate {
                    *profile = None;
                }
            }
            Some((rank, _)) if score < *rank => {}
            _ => best = Some((score, candidate)),
        }
    }
    let (score, profile) = best?;
    // A winning constellation wildcard cannot bypass a specialized reference.
    if profile.is_some()
        && adapter == AdapterKind::OpenAIResp
        && rules.iter().any(|rule| {
            rule.adapter == adapter
                && matches!(rule.action, Action::Allow(_))
                && matches!(
                    rule.pattern,
                    "gpt-*-sol" | "gpt-*-terra" | "gpt-*-luna" | "gpt-*-astra"
                )
                && rank(rule.pattern) == score
                && pattern_matches(rule.pattern, id)
        })
        && rules.iter().any(|rule| {
            rule.adapter == adapter
                && matches!(rule.action, Action::Reference)
                && pattern_matches(rule.pattern, id)
        })
    {
        return None;
    }
    profile
}

fn media_kind(mime: &str) -> Option<MediaKind> {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => Some(MediaKind::Png),
        "image/jpeg" => Some(MediaKind::Jpeg),
        "image/webp" => Some(MediaKind::WebP),
        "image/gif" => Some(MediaKind::Gif),
        "application/pdf" => Some(MediaKind::Pdf),
        "audio/mpeg" => Some(MediaKind::Mpeg),
        "audio/wav" => Some(MediaKind::Wav),
        _ => None,
    }
}

/// Whether Saturn can serialize this MIME natively for this resolved model.
/// File byte signatures and animated-container validity are checked separately.
pub fn supports_native<'a>(model: impl Into<MediaTarget<'a>>, mime: &str) -> bool {
    let Some(kind) = media_kind(mime) else {
        return false;
    };
    effective_profile(model.into()).is_some_and(|profile| profile.has(kind))
}

pub(crate) fn animation_mode<'a>(
    model: impl Into<MediaTarget<'a>>,
    mime: &str,
) -> Option<AnimationMode> {
    let kind = match mime {
        "image/png" => MediaKind::Png,
        "image/webp" => MediaKind::WebP,
        "image/gif" => MediaKind::Gif,
        _ => return None,
    };
    let profile = effective_profile(model.into())?;
    if !profile.has(kind) {
        return None;
    }
    Some(if profile.animated.contains(&kind) {
        AnimationMode::AnimatedAllowed
    } else {
        AnimationMode::StaticOnly
    })
}

/// Picker hint for native PNG routing, not a promise for every image MIME.
pub fn supports_images<'a>(model: impl Into<MediaTarget<'a>>) -> bool {
    supports_native(model, "image/png")
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIMES: [&str; 7] = [
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
        "application/pdf",
        "audio/mpeg",
        "audio/wav",
    ];

    fn reported<'a>(model: &'a str, modalities: &[&str]) -> MediaTarget<'a> {
        MediaTarget {
            model,
            reported: Modalities::from_names(modalities),
            user: Modalities::default(),
        }
    }

    fn state(enabled: bool, source: ModalitySource) -> ModalityState {
        ModalityState { enabled, source }
    }

    #[test]
    fn reported_modalities_decide_native_media_on_openai_wires() {
        let id = "openai::anthropic/claude-sonnet-4.5";
        for (modalities, expected) in [
            (
                &["text", "image", "file"][..],
                [true, true, true, true, true, false, false],
            ),
            (
                &["text", "image", "audio", "video"][..],
                [true, true, true, true, false, true, true],
            ),
            (
                &["text", "file"][..],
                [false, false, false, false, true, false, false],
            ),
            (&["text"][..], [false; 7]),
            (&[][..], [false; 7]),
        ] {
            for (mime, native) in MIMES.into_iter().zip(expected) {
                assert_eq!(
                    supports_native(reported(id, modalities), mime),
                    native,
                    "{modalities:?}: {mime}"
                );
            }
            assert_eq!(supports_images(reported(id, modalities)), expected[0]);
        }
        let vision = reported("openai_resp::vendor/vision", &["image", "audio"]);
        assert!(supports_images(vision));
        assert!(
            !supports_native(vision, "audio/mpeg"),
            "Responses has no audio"
        );
        for mime in ["image/gif", "image/png", "image/webp"] {
            assert_eq!(
                animation_mode(vision, mime),
                Some(AnimationMode::StaticOnly)
            );
        }
        for mime in MIMES {
            assert!(!supports_native(id, mime), "unreported stays reference");
        }
    }

    #[test]
    fn partial_reports_fall_back_to_the_table_per_modality() {
        let opus = MediaTarget {
            model: "claude-opus-4-8",
            reported: Modalities {
                image: Some(false),
                ..Default::default()
            },
            user: Modalities::default(),
        };
        assert!(!supports_images(opus));
        assert!(supports_native(opus, "application/pdf"));
        assert_eq!(
            effective_modalities(opus),
            [
                state(false, ModalitySource::Discovered),
                state(true, ModalitySource::Builtin),
                state(false, ModalitySource::Unsupported),
            ]
        );
    }

    #[test]
    fn override_beats_report_beats_builtin_table() {
        let flash = "gemini::gemini-3.7-flash";
        let target = |reported: Modalities, user: Modalities| MediaTarget {
            model: flash,
            reported,
            user,
        };
        let none = Modalities::default();
        let no_image = Modalities {
            image: Some(false),
            ..Default::default()
        };
        let yes_image = Modalities {
            image: Some(true),
            ..Default::default()
        };
        assert!(supports_images(target(none, none)), "built-in table");
        assert!(
            !supports_images(target(no_image, none)),
            "report beats table"
        );
        assert!(
            supports_images(target(no_image, yes_image)),
            "override wins"
        );
        assert!(!supports_images(target(none, no_image)), "override off");
        assert_eq!(
            effective_modalities(target(no_image, yes_image))[0],
            state(true, ModalitySource::Override)
        );
    }

    #[test]
    fn overrides_enable_unknown_models_within_their_wire() {
        let savant = MediaTarget {
            model: "openai::subq-savant-1.4",
            reported: Modalities::default(),
            user: Modalities {
                image: Some(true),
                pdf: Some(true),
                audio: None,
            },
        };
        for mime in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
            assert!(supports_native(savant, mime), "{mime}");
        }
        assert!(supports_native(savant, "application/pdf"));
        assert!(!supports_native(savant, "audio/mpeg"));
        let claude_audio = MediaTarget {
            model: "claude-opus-4-8",
            reported: Modalities::default(),
            user: Modalities {
                audio: Some(true),
                ..Default::default()
            },
        };
        assert!(!supports_native(claude_audio, "audio/wav"));
        assert_eq!(
            effective_modalities(claude_audio)[2],
            state(false, ModalitySource::Unsupported)
        );
        let kimi_off = MediaTarget {
            model: "openai::kimi-k3",
            reported: Modalities::default(),
            user: Modalities {
                image: Some(false),
                ..Default::default()
            },
        };
        assert!(!supports_native(kimi_off, "image/gif"));
        assert_eq!(animation_mode(kimi_off, "image/gif"), None);
        assert_eq!(
            animation_mode("openai::kimi-k3", "image/gif"),
            Some(AnimationMode::AnimatedAllowed)
        );
    }

    #[test]
    fn stored_reports_accept_legacy_name_lists_and_flags() {
        #[derive(serde::Deserialize)]
        struct Holder {
            #[serde(deserialize_with = "deserialize_reports")]
            reports: std::collections::BTreeMap<String, Modalities>,
        }
        let holder: Holder =
            serde_json::from_str(r#"{"reports":{"a":["text","image"],"b":{"image":true},"c":{}}}"#)
                .unwrap();
        assert_eq!(
            holder.reports["a"],
            Modalities {
                image: Some(true),
                pdf: Some(false),
                audio: Some(false)
            }
        );
        assert_eq!(holder.reports["b"].image, Some(true));
        assert_eq!(holder.reports["b"].pdf, None);
        assert!(holder.reports["c"].is_unset());
    }

    #[test]
    fn overlong_registered_model_ids_reference_without_matching_family() {
        let prefix = "claude-opus-";
        let within = format!("{prefix}{}", "9".repeat(512 - prefix.len()));
        let beyond = format!("{within}9");
        for model in [within.as_str(), format!("anthropic::{within}").as_str()] {
            assert!(supports_native(model, "image/png"), "{model}");
        }
        for model in [beyond.as_str(), format!("anthropic::{beyond}").as_str()] {
            assert!(
                !supports_native(model, "image/png"),
                "overlong id must reference"
            );
            assert_eq!(animation_mode(model, "image/gif"), None);
            assert!(!supports_images(model));
        }
        let huge = format!("claude-opus-{}", "9".repeat(1_000_000));
        assert!(!pattern_matches("claude-opus-*", &huge));
        assert!(!supports_native(&huge, "image/png"));
        assert!(!supports_native(
            &format!("anthropic::{huge}"),
            "application/pdf"
        ));
    }

    #[test]
    fn anchored_glob_and_digit_tokens_obey_segment_boundaries() {
        assert!(pattern_matches("claude-opus-*", "claude-opus-9-1"));
        assert!(!pattern_matches("claude-opus-*", "claude-opus-"));
        assert!(!pattern_matches("claude-opus-*", "claude-opusx-9-1"));
        assert!(!pattern_matches("claude-opus-*", "claude-opus-9::other"));
        assert!(!pattern_matches("claude-opus-*", "claude-opus-9/other"));
        assert!(pattern_matches("gemini-2.@-flash", "gemini-2.10-flash"));
        assert!(!pattern_matches(
            "gemini-2.@-flash",
            "gemini-2.5-preview-flash"
        ));
        assert!(!pattern_matches("gemini-2.@-flash", "gemini-2.5.1-flash"));
        assert!(pattern_matches("gpt-4o-####-##-##", "gpt-4o-2026-09-27"));
        assert!(!pattern_matches(
            "gpt-4o-####-##-##",
            "gpt-4o-2026-09-27-text"
        ));
        assert!(!pattern_matches("gpt-4o-####-##-##", "gpt-4o-2026-ab-27"));
    }

    #[test]
    fn one_effective_profile_resolves_overlap_before_every_media_decision() {
        let broad = Rule {
            adapter: AdapterKind::Anthropic,
            pattern: "claude-opus-*",
            action: Action::Allow(&ANTHROPIC),
        };
        let narrow = Rule {
            adapter: AdapterKind::Anthropic,
            pattern: "claude-opus-*-text",
            action: Action::Reference,
        };
        let id = "claude-opus-9-1-text";
        assert!(select_profile(AdapterKind::Anthropic, id, &[broad, narrow]).is_none());
        assert!(select_profile(AdapterKind::Anthropic, id, &[narrow, broad]).is_none());
        let allow = Rule {
            adapter: AdapterKind::Anthropic,
            pattern: id,
            action: Action::Allow(&ANTHROPIC),
        };
        assert_eq!(
            select_profile(AdapterKind::Anthropic, id, &[narrow, broad, allow]),
            Some(&ANTHROPIC)
        );
        let deny = Rule {
            adapter: AdapterKind::Anthropic,
            pattern: id,
            action: Action::Reference,
        };
        for rows in [[allow, deny], [deny, allow]] {
            assert!(select_profile(AdapterKind::Anthropic, id, &rows).is_none());
        }
        let same_rank_other = Rule {
            adapter: AdapterKind::Anthropic,
            pattern: id,
            action: Action::Allow(&GEMINI),
        };
        assert!(select_profile(AdapterKind::Anthropic, id, &[allow, same_rank_other]).is_none());
        assert!(select_profile(AdapterKind::Anthropic, id, &[same_rank_other, allow]).is_none());
    }

    #[test]
    fn audio_only_gpt_variants_override_vision_family_on_both_wires() {
        let variants = [
            "gpt-4o-transcribe",
            "gpt-4o-mini-transcribe",
            "gpt-4o-mini-tts",
            "gpt-4o-mini-tts-2025-12-15",
        ];
        for adapter in ["openai", "openai_resp"] {
            for id in variants {
                let model = format!("{adapter}::{id}");
                for mime in [
                    "image/png",
                    "image/jpeg",
                    "image/webp",
                    "image/gif",
                    "application/pdf",
                    "audio/mpeg",
                    "audio/wav",
                ] {
                    assert!(!supports_native(&model, mime), "{model}: {mime}");
                }
                assert!(!supports_images(&model), "{model}");
                for mime in ["image/png", "image/webp", "image/gif"] {
                    assert_eq!(animation_mode(&model, mime), None, "{model}: {mime}");
                }
            }
            assert!(supports_images(&format!("{adapter}::gpt-4o-mini")));
        }
        assert!(supports_native(
            "openai_resp::gpt-4o-mini",
            "application/pdf"
        ));
    }

    #[test]
    fn future_family_inherits_media_but_specialized_and_wrong_wire_do_not() {
        for model in ["claude-opus-9-1", "anthropic::claude-opus-12-4"] {
            assert!(supports_native(model, "image/png"), "{model}");
            assert!(supports_native(model, "application/pdf"), "{model}");
            assert_eq!(
                animation_mode(model, "image/gif"),
                Some(AnimationMode::StaticOnly)
            );
        }
        for model in [
            "claude-opus-9-1-text",
            "anthropic::claude-opus-12-4-text",
            "claude-opus",
            "claude-opusx-9-1",
            "openai::claude-opus-9-1",
        ] {
            for mime in ["image/png", "image/gif", "application/pdf"] {
                assert!(!supports_native(model, mime), "{model}: {mime}");
            }
            assert!(!supports_images(model), "{model}");
            assert_eq!(animation_mode(model, "image/gif"), None, "{model}");
        }
        assert!(supports_native("gemini::gemini-2.8-pro", "audio/wav"));
        assert!(supports_native("gemini::gemini-2.10-flash", "image/png"));
        assert!(supports_native("gemini-2.10-flash", "image/png"));
        assert!(!supports_native(
            "gemini::gemini-2.5-preview-flash",
            "image/png"
        ));
        assert!(!supports_native(
            "gemini::gemini-2.5-preview-flash-lite",
            "image/png"
        ));
        assert!(!supports_native("gemini::gemini-2.5.1-flash", "image/png"));
        assert!(!supports_native("gemini::gemini-2.8-pro-text", "image/png"));
    }

    #[test]
    fn response_constellations_inherit_media_only_on_responses_wire() {
        for suffix in ["sol", "terra", "luna", "astra"] {
            for (version, bare_responses) in [
                ("4.1", false),
                ("5", true),
                ("5.6", true),
                ("6", true),
                ("7.2-mini", true),
            ] {
                let id = format!("gpt-{version}-{suffix}");
                let model = format!("openai_resp::{id}");
                for mime in [
                    "image/png",
                    "image/jpeg",
                    "image/webp",
                    "image/gif",
                    "application/pdf",
                ] {
                    assert!(supports_native(&model, mime), "{model}: {mime}");
                }
                for mime in [
                    "audio/mpeg",
                    "audio/wav",
                    "text/plain",
                    "application/octet-stream",
                ] {
                    assert!(!supports_native(&model, mime), "{model}: {mime}");
                }
                assert!(supports_images(&model), "{model}");
                for mime in ["image/png", "image/webp", "image/gif"] {
                    assert_eq!(
                        animation_mode(&model, mime),
                        Some(AnimationMode::StaticOnly),
                        "{model}: {mime}"
                    );
                }
                assert_eq!(supports_images(&id), bare_responses, "bare {id}");
                let chat = format!("openai::{id}");
                assert!(!supports_images(&chat), "{chat}");
                assert!(!supports_native(&chat, "application/pdf"), "{chat}");
                assert_eq!(animation_mode(&chat, "image/gif"), None, "{chat}");
            }
        }
        for id in [
            "gpt-6-",
            "gpt--sol",
            "gpt-6-solar",
            "gpt-6-lunar",
            "gpt-6-terrestrial",
            "gpt-6-astras",
            "gpt-6-SOL",
            "gpt-6-sol/other",
            "gpt-6-sol::other",
            "gpt-6-unknown",
        ] {
            let model = format!("openai_resp::{id}");
            assert!(!supports_images(&model), "{model}");
            assert!(!supports_native(&model, "application/pdf"), "{model}");
        }
        for model in [
            "openai::gpt-6-sol",
            "gemini::gpt-6-sol",
            "anthropic::gpt-6-sol",
        ] {
            assert!(!supports_images(model), "{model}");
        }
        for suffix in ["sol", "terra", "luna", "astra"] {
            for specialization in [
                "text",
                "search",
                "codex",
                "audio",
                "realtime",
                "transcribe",
                "tts",
            ] {
                let model = format!("openai_resp::gpt-5.6-{specialization}-{suffix}");
                assert!(!supports_images(&model), "{model}");
                assert!(!supports_native(&model, "application/pdf"), "{model}");
            }
        }
        let id = "gpt-5.6-tts-sol";
        let constellation = allow(AdapterKind::OpenAIResp, "gpt-*-sol", &RESPONSES);
        let specialized = reference(AdapterKind::OpenAIResp, "gpt-*-tts*");
        let exact = allow(AdapterKind::OpenAIResp, id, &RESPONSES);
        for rows in [
            [specialized, constellation, exact],
            [exact, constellation, specialized],
        ] {
            assert_eq!(
                select_profile(AdapterKind::OpenAIResp, id, &rows),
                Some(&RESPONSES)
            );
        }
        for rows in [[specialized, constellation], [constellation, specialized]] {
            assert!(select_profile(AdapterKind::OpenAIResp, id, &rows).is_none());
        }
        assert!(supports_images("openai::gpt-4o-sol"));
        assert!(!supports_native("openai::gpt-4o-sol", "application/pdf"));
    }

    #[test]
    fn fable_family_is_native_only_on_anthropic_wire() {
        for model in ["claude-fable-5-1", "anthropic::claude-fable-12-3"] {
            assert!(supports_native(model, "image/png"), "{model}");
            assert!(supports_native(model, "application/pdf"), "{model}");
            assert!(!supports_native(model, "audio/wav"), "{model}");
            assert!(!supports_native(model, "image/svg+xml"), "{model}");
            assert_eq!(
                animation_mode(model, "image/gif"),
                Some(AnimationMode::StaticOnly)
            );
            assert!(supports_images(model));
        }
        for model in [
            "openai::claude-fable-12-3",
            "openai_resp::claude-fable-12-3",
            "gemini::claude-fable-12-3",
            "anthropic::claude-fablex-12-3",
            "anthropic::claude-fable-",
        ] {
            assert!(!supports_images(model), "{model}");
            assert!(!supports_native(model, "application/pdf"), "{model}");
        }
    }

    #[test]
    fn enabled_mime_profiles_and_animation_modes_follow_one_table() {
        let types = [
            "image/png",
            "image/jpeg",
            "image/webp",
            "image/gif",
            "application/pdf",
            "audio/mpeg",
            "audio/wav",
        ];
        for (model, expected, gif) in [
            (
                "claude-opus-4-8",
                [true, true, true, true, true, false, false],
                Some(AnimationMode::StaticOnly),
            ),
            (
                "gemini::gemini-2.5-pro",
                [true, true, true, false, true, true, true],
                None,
            ),
            (
                "openai_resp::gpt-4o",
                [true, true, true, true, true, false, false],
                Some(AnimationMode::StaticOnly),
            ),
            (
                "openai::gpt-4o",
                [true, true, true, true, false, false, false],
                Some(AnimationMode::StaticOnly),
            ),
            (
                "openai::kimi-k3",
                [true, true, true, true, false, false, false],
                Some(AnimationMode::AnimatedAllowed),
            ),
            (
                "deepseek::deepseek-flash",
                [true, true, true, true, false, false, false],
                Some(AnimationMode::StaticOnly),
            ),
            ("openai::unknown", [false; 7], None),
        ] {
            for (mime, native) in types.into_iter().zip(expected) {
                assert_eq!(supports_native(model, mime), native, "{model}: {mime}");
            }
            assert_eq!(
                animation_mode(model, "image/gif"),
                gif,
                "{model} gif policy"
            );
            assert_eq!(
                animation_mode(model, "image/png"),
                if model == "openai::unknown" {
                    None
                } else {
                    Some(AnimationMode::StaticOnly)
                },
                "{model} APNG policy"
            );
            assert_eq!(
                animation_mode(model, "image/webp"),
                if model == "openai::unknown" {
                    None
                } else if model == "openai::kimi-k3" {
                    Some(AnimationMode::AnimatedAllowed)
                } else {
                    Some(AnimationMode::StaticOnly)
                },
                "{model} webp policy"
            );
        }
    }

    #[test]
    fn verified_ids_normalize_only_on_their_actual_adapter() {
        for model in [
            "gemini-2.5-pro",
            "gemini::gemini-2.5-pro",
            "gemini::gemini-2.5-flash",
            "gemini::gemini-3.7-flash",
        ] {
            for mime in ["image/png", "application/pdf", "audio/wav", "audio/mpeg"] {
                assert!(supports_native(model, mime), "{model}: {mime}");
            }
        }
        for model in ["claude-opus-4-8", "anthropic::claude-opus-4-8"] {
            assert!(supports_native(model, "image/png"), "{model}");
            assert!(supports_native(model, "application/pdf"), "{model}");
            assert!(!supports_native(model, "audio/wav"), "{model}");
        }
        for model in ["deepseek-flash", "deepseek::deepseek-flash"] {
            assert!(supports_images(model), "{model}");
            assert!(!supports_native(model, "application/pdf"), "{model}");
        }
        for model in [
            "openai::gemini-2.5-pro",
            "openai::claude-opus-4-8",
            "openai::claude-opus-9-1",
            "gemini::claude-opus-9-1",
            "anthropic::gpt-5.3",
            "gemini::deepseek-flash",
            "anthropic::gemini-2.5-pro",
            "deepseek::gemini-2.5-pro",
        ] {
            assert!(!supports_images(model), "{model}");
        }
    }

    #[test]
    fn specialized_and_unknown_variants_reference_without_family_opt_in() {
        for model in [
            "gemini::gemini-2.5-pro-text",
            "gemini::gemini-4-text",
            "gemini::gemini-2.5-flash-preview",
        ] {
            assert!(!supports_images(model), "{model}");
        }
        for model in [
            "openai_resp::gpt-4o",
            "openai_resp::gpt-5.2",
            "openai_resp::gpt-4o-2024-08-06",
        ] {
            assert!(supports_native(model, "image/jpeg"), "{model}");
            assert!(supports_native(model, "application/pdf"), "{model}");
            assert!(!supports_native(model, "audio/mpeg"), "{model}");
        }
        for model in [
            "openai_resp::o3-mini",
            "openai_resp::gpt-5.2-codex",
            "openai_resp::gpt-4o-text",
            "openai::gpt-4o-text",
            "openai::gpt-4o-search-2024-08-06",
            "openai::gpt-4o-mini-2024-07-18-text",
            "openai::some-custom-model",
            "deepseek::deepseek-v4-pro",
        ] {
            assert!(!supports_images(model), "{model}");
        }
        assert!(supports_images("openai::kimi-k3"));
        for model in [
            "gpt-4o",
            "openai::gpt-4o",
            "openai::gpt-4o-mini",
            "openai::gpt-4o-2024-08-06",
            "openai::gpt-4o-mini-2024-07-18",
        ] {
            assert!(supports_native(model, "image/png"), "{model}");
            assert!(!supports_native(model, "application/pdf"), "{model}");
            assert!(!supports_native(model, "audio/wav"), "{model}");
        }
        for mime in [
            "audio/mid",
            "image/svg+xml",
            "application/octet-stream",
            "video/mp4",
        ] {
            assert!(!supports_native("gemini::gemini-2.5-pro", mime));
        }
    }
}
