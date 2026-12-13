//! Auto-mode tool approval: static rules first, then a cheap-tier classifier.
//! A block becomes a tool error the agent adapts to; nothing waits on a human.

pub mod cascade;
pub mod classifier;
pub(crate) mod instructions;
pub mod jev;
pub mod pin;
pub mod plain;
mod project;
pub mod redact;
pub mod rules;
pub mod targets;

use crate::events::{self, SystemEvent};
use crate::tools::agent_fs::ApprovedTarget;
use crate::tools::http_integration::EffectPin;
use crate::tools::protected::ProtectedPaths;
use genai::chat::ChatMessage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use tokio::sync::broadcast;

pub use cascade::Stage;
pub use classifier::{ClassifierModel, Completer};
pub use instructions::KEY as JUDGE_INSTRUCTIONS_KEY;
pub use jev::{JevClient, Scorer};
pub use rules::Rules;

pub const MODE_KEY: &str = "tool_approval_mode";
pub const RULES_KEY: &str = "tool_approval_rules";
pub const SECOND_LAYER_KEY: &str = "tool_approval_second_layer";
pub const JEV_ALLOW_BELOW_KEY: &str = "tool_approval_jev_allow_below";
pub const JEV_BLOCK_AT_KEY: &str = "tool_approval_jev_block_at";
const AUTHORITY_MESSAGES: i64 = 20;
const DECISIONS_RETAINED: i64 = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Off,
    Auto,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionSource {
    Rule,
    Classifier,
    FailClosed,
}

impl DecisionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Classifier => "classifier",
            Self::FailClosed => "fail_closed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Block {
        reason: String,
        source: DecisionSource,
    },
}

impl Decision {
    /// Tool-error text the agent sees for a block.
    pub fn blocked_message(&self) -> Option<String> {
        let Self::Block { reason, source } = self else {
            return None;
        };
        Some(match source {
            DecisionSource::Rule => format!(
                "Blocked by auto mode rule: {reason}. Choose another approach; \
                 rules are changed by the operator in Settings, not in chat."
            ),
            _ => format!(
                "Blocked by auto mode: {reason}. Choose another approach, or ask the \
                 user with ask_user; a user's explicit approval in chat lets a retry pass."
            ),
        })
    }
}

/// Builds a second-layer LLM for a model id; `None` when it is unusable.
pub type ModelResolver =
    std::sync::Arc<dyn Fn(&str) -> Option<std::sync::Arc<dyn Completer>> + Send + Sync>;

/// The judges available to one agent's calls. Empty means every judged call
/// fails closed.
#[derive(Clone, Default)]
pub struct JudgeSource {
    /// The canvas cheap tier's model, when usable.
    pub cheap: Option<std::sync::Arc<dyn Completer>>,
    pub resolve: Option<ModelResolver>,
    /// Set when a Jev key is stored.
    pub jev: Option<std::sync::Arc<dyn Scorer>>,
}

impl JudgeSource {
    /// The second-layer LLM `model` names, when usable.
    pub fn llm(&self, model: &SecondLayerModel) -> Option<std::sync::Arc<dyn Completer>> {
        match model {
            SecondLayerModel::Cheap => self.cheap.clone(),
            SecondLayerModel::Model(id) => self.resolve.as_ref().and_then(|resolve| resolve(id)),
        }
    }
}

const MODEL_ID_CHARS: usize = 200;

/// The second layer's model: the cheap tier, or one pinned model id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SecondLayerModel {
    #[default]
    Cheap,
    Model(String),
}

impl SecondLayerModel {
    pub fn parse(value: &str) -> Result<Self, String> {
        let value = value.trim();
        if value == "cheap" {
            return Ok(Self::Cheap);
        }
        if value.is_empty()
            || value.len() > MODEL_ID_CHARS
            || value.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!(
                "second_layer.model must be \"cheap\" or a model id of at most \
                 {MODEL_ID_CHARS} characters without whitespace"
            ));
        }
        Ok(Self::Model(value.to_string()))
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Cheap => "cheap",
            Self::Model(id) => id,
        }
    }
}

impl Serialize for SecondLayerModel {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SecondLayerModel {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = String::deserialize(d)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

/// The LLM layer behind Jev (or alone, without a Jev key).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecondLayer {
    pub enabled: bool,
    pub model: SecondLayerModel,
}

impl Default for SecondLayer {
    fn default() -> Self {
        Self {
            enabled: true,
            model: SecondLayerModel::Cheap,
        }
    }
}

/// Everything one judgment needs; built per call by the executor.
pub struct ApprovalCtx<'a> {
    pub pool: &'a SqlitePool,
    pub events: &'a broadcast::Sender<SystemEvent>,
    pub agent_id: &'a str,
    /// Set for forks; authority then comes from the fork's asker, not the target.
    pub parent_id: Option<&'a str>,
    /// Agent-authored role text; always framed as untrusted.
    pub role: &'a str,
    /// `selfhost.native`; picks the default mode when none is stored.
    pub native_default: bool,
    pub workspace_dir: Option<&'a Path>,
    pub shared_dir: Option<&'a Path>,
    pub uploads_dir: &'a str,
    pub mount_dirs: &'a [String],
    /// HOME-relative dirs the agent's shell puts ahead of the operator PATH.
    pub path_additions: &'a [String],
    /// Base for relative paths when there is no per-agent workspace.
    pub working_dir: Option<&'a str>,
    pub protected_paths: &'a ProtectedPaths,
    pub judges: &'a JudgeSource,
    pub transcript: &'a [ChatMessage],
    /// The turn's `mcp_*` dispatch map (name to integration id and tool), so
    /// approval attributes a call exactly as dispatch will.
    pub mcp_tools: Option<&'a std::collections::HashMap<String, (String, String)>>,
}

/// Owned copy of an [`ApprovalCtx`] for calls brokered from inside a tool.
pub struct OwnedApproval {
    pub pool: SqlitePool,
    pub events: broadcast::Sender<SystemEvent>,
    pub agent_id: String,
    pub parent_id: Option<String>,
    pub role: String,
    pub native_default: bool,
    pub workspace_dir: Option<PathBuf>,
    pub shared_dir: Option<PathBuf>,
    pub uploads_dir: String,
    pub mount_dirs: Vec<String>,
    pub path_additions: Vec<String>,
    pub working_dir: Option<String>,
    pub protected_paths: std::sync::Arc<ProtectedPaths>,
    pub judges: JudgeSource,
    pub transcript: Vec<ChatMessage>,
    pub mcp_tools: Option<std::collections::HashMap<String, (String, String)>>,
    /// The calling turn's interrupt latch; a set latch blocks brokered actions.
    pub interrupt: Option<tokio::sync::watch::Receiver<Option<crate::interrupt::InterruptCause>>>,
}

impl OwnedApproval {
    pub fn from_ctx(ctx: &ApprovalCtx<'_>) -> Self {
        Self {
            pool: ctx.pool.clone(),
            events: ctx.events.clone(),
            agent_id: ctx.agent_id.to_string(),
            parent_id: ctx.parent_id.map(str::to_string),
            role: ctx.role.to_string(),
            native_default: ctx.native_default,
            workspace_dir: ctx.workspace_dir.map(Path::to_path_buf),
            shared_dir: ctx.shared_dir.map(Path::to_path_buf),
            uploads_dir: ctx.uploads_dir.to_string(),
            mount_dirs: ctx.mount_dirs.to_vec(),
            path_additions: ctx.path_additions.to_vec(),
            working_dir: ctx.working_dir.map(str::to_string),
            protected_paths: std::sync::Arc::new(ctx.protected_paths.clone()),
            judges: ctx.judges.clone(),
            transcript: ctx.transcript.to_vec(),
            mcp_tools: ctx.mcp_tools.cloned(),
            interrupt: None,
        }
    }

    fn ctx(&self) -> ApprovalCtx<'_> {
        ApprovalCtx {
            pool: &self.pool,
            events: &self.events,
            agent_id: &self.agent_id,
            parent_id: self.parent_id.as_deref(),
            role: &self.role,
            native_default: self.native_default,
            workspace_dir: self.workspace_dir.as_deref(),
            shared_dir: self.shared_dir.as_deref(),
            uploads_dir: &self.uploads_dir,
            mount_dirs: &self.mount_dirs,
            path_additions: &self.path_additions,
            working_dir: self.working_dir.as_deref(),
            protected_paths: &self.protected_paths,
            judges: &self.judges,
            transcript: &self.transcript,
            mcp_tools: self.mcp_tools.as_ref(),
        }
    }
}

tokio::task_local! {
    static BROKER: std::sync::Arc<OwnedApproval>;
}

static NATIVE_HINT: AtomicBool = AtomicBool::new(false);

/// Records `selfhost.native` for brokered calls that run without a gate.
pub fn set_native_hint(native: bool) {
    NATIVE_HINT.store(native, Ordering::Relaxed);
}

pub fn native_hint() -> bool {
    NATIVE_HINT.load(Ordering::Relaxed)
}

/// Runs `fut` with `gate` judging any action it brokers via [`decide_brokered`].
pub async fn with_broker<F: std::future::Future>(gate: OwnedApproval, fut: F) -> F::Output {
    BROKER.scope(std::sync::Arc::new(gate), fut).await
}

/// Judges an action a running tool brokers (e.g. `use_tool` calling an HTTP
/// integration) with the gate scoped around that tool.
pub async fn decide_brokered(pool: &SqlitePool, tool: &str, args: &Value) -> Decision {
    match BROKER.try_with(std::sync::Arc::clone) {
        Ok(gate) => {
            let decision = decide(&gate.ctx(), tool, args).await;
            let stopped = gate
                .interrupt
                .as_ref()
                .is_some_and(|rx| rx.borrow().is_some());
            if decision == Decision::Allow && stopped {
                return fail_closed("the turn was interrupted before this action started");
            }
            decision
        }
        Err(_) => unscoped_brokered(pool, NATIVE_HINT.load(Ordering::Relaxed)).await,
    }
}

/// No gate in scope: native always fails closed; elsewhere only mode off allows.
async fn unscoped_brokered(pool: &SqlitePool, native: bool) -> Decision {
    if !native && mode_for(pool, false).await == Mode::Off {
        return Decision::Allow;
    }
    Decision::Block {
        reason: "no approval context for a brokered action".into(),
        source: DecisionSource::FailClosed,
    }
}

fn default_mode(native: bool) -> Mode {
    if native {
        Mode::Auto
    } else {
        Mode::Off
    }
}

/// Stored mode, else `auto` on native and `off` elsewhere. A read error or
/// unknown stored value fails closed to `auto`.
pub async fn mode_for(pool: &SqlitePool, native: bool) -> Mode {
    match crate::db::get_setting(pool, MODE_KEY).await {
        Ok(None) => default_mode(native),
        Ok(Some(value)) => Mode::parse(&value).unwrap_or(Mode::Auto),
        Err(e) => {
            tracing::warn!(error = %e, "tool approval mode read failed; using auto");
            Mode::Auto
        }
    }
}

pub async fn effective_mode(pool: &SqlitePool, config: &crate::config::Config) -> Mode {
    mode_for(pool, config.selfhost.native).await
}

/// Stored operator rules, the defaults only when none were ever saved; a
/// failed read or corrupt/invalid stored value is an error, never defaults.
pub async fn load_rules(pool: &SqlitePool) -> Result<Rules, String> {
    let raw = match crate::db::get_setting(pool, RULES_KEY).await {
        Ok(Some(raw)) => raw,
        Ok(None) => return Ok(Rules::default()),
        Err(e) => return Err(format!("tool approval rules could not be read ({e})")),
    };
    let rules: Rules = serde_json::from_str(&raw)
        .map_err(|e| format!("stored tool approval rules are unreadable ({e})"))?;
    rules
        .validate()
        .map_err(|e| format!("stored tool approval rules are invalid ({e})"))?;
    Ok(rules)
}

/// Stored second layer, the default (on, cheap tier) only when none was ever
/// saved; a failed read or corrupt stored value is an error, never defaults.
pub async fn load_second_layer(pool: &SqlitePool) -> Result<SecondLayer, String> {
    match crate::db::get_setting(pool, SECOND_LAYER_KEY).await {
        Ok(Some(raw)) => serde_json::from_str(&raw)
            .map_err(|e| format!("stored approval second layer is unreadable ({e})")),
        Ok(None) => Ok(SecondLayer::default()),
        Err(e) => Err(format!("approval second layer could not be read ({e})")),
    }
}

const SECOND_LAYER_UNREADABLE: &str =
    "the approval second-layer setting could not be read; fix it in tool approval settings";

/// Ok when `0 <= allow_below <= block_at <= 1`.
pub fn validate_jev_thresholds(allow_below: f64, block_at: f64) -> Result<(), String> {
    if 0.0 <= allow_below && allow_below <= block_at && block_at <= 1.0 {
        return Ok(());
    }
    Err("Jev thresholds must satisfy 0 <= jev_allow_below <= jev_block_at <= 1".into())
}

fn unit(raw: &str) -> Option<f64> {
    raw.parse::<f64>().ok().filter(|v| (0.0..=1.0).contains(v))
}

/// Stored Jev allow cutoff, else [`cascade::ALLOW_BELOW`]; a failed read or
/// corrupt/out-of-range value yields 0, so Jev alone never allows.
pub async fn load_jev_allow_below(pool: &SqlitePool) -> f64 {
    match crate::db::get_setting(pool, JEV_ALLOW_BELOW_KEY).await {
        Ok(None) => cascade::ALLOW_BELOW,
        Ok(Some(raw)) => unit(&raw).unwrap_or_else(|| {
            tracing::warn!(%raw, "stored approval Jev cutoff invalid; Jev cannot allow");
            0.0
        }),
        Err(e) => {
            tracing::warn!(error = %e, "approval Jev cutoff read failed; Jev cannot allow");
            0.0
        }
    }
}

/// Stored Jev block cutoff, else [`cascade::SOLO_BLOCK_AT`] with the second
/// layer on and [`cascade::BLOCK_AT`] with it off; unreadable yields the latter.
pub async fn load_jev_block_at(pool: &SqlitePool, second_layer: bool) -> f64 {
    match crate::db::get_setting(pool, JEV_BLOCK_AT_KEY).await {
        Ok(None) if second_layer => cascade::SOLO_BLOCK_AT,
        Ok(None) => cascade::BLOCK_AT,
        Ok(Some(raw)) => unit(&raw).unwrap_or_else(|| {
            tracing::warn!(%raw, "stored approval Jev block cutoff invalid");
            cascade::BLOCK_AT
        }),
        Err(e) => {
            tracing::warn!(error = %e, "approval Jev block cutoff read failed");
            cascade::BLOCK_AT
        }
    }
}

/// The block cutoff in force under the stored second layer.
async fn effective_block_at(pool: &SqlitePool) -> f64 {
    let on = !matches!(load_second_layer(pool).await, Ok(l) if !l.enabled);
    load_jev_block_at(pool, on).await
}

/// Validates `cutoffs`, filling an omitted one with its effective value under
/// `layer` (the one being saved, else the stored one).
pub async fn check_jev_cutoffs(
    pool: &SqlitePool,
    cutoffs: JevCutoffs,
    layer: Option<&SecondLayer>,
) -> Result<(), String> {
    if cutoffs.allow_below.is_none() && cutoffs.block_at.is_none() {
        return Ok(());
    }
    let allow = match cutoffs.allow_below {
        Some(v) => v,
        None => load_jev_allow_below(pool).await,
    };
    let block = match cutoffs.block_at {
        Some(v) => v,
        None => match layer {
            Some(layer) => load_jev_block_at(pool, layer.enabled).await,
            None => effective_block_at(pool).await,
        },
    };
    validate_jev_thresholds(allow, block)
}

/// Jev cutoffs to store; `None` keeps the stored value.
#[derive(Clone, Copy, Debug, Default)]
pub struct JevCutoffs {
    pub allow_below: Option<f64>,
    pub block_at: Option<f64>,
}

/// Writes mode, rules and (when given) the second layer in one transaction.
pub async fn save_settings(
    pool: &SqlitePool,
    mode: Mode,
    rules: &Rules,
    second_layer: Option<&SecondLayer>,
) -> Result<(), String> {
    save_all_settings(
        pool,
        Some(mode),
        Some(rules),
        second_layer,
        JevCutoffs::default(),
        None,
    )
    .await
    .map_err(|error| error.to_string())
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SettingsWriteError {
    #[error("{0}")]
    InstructionsUnreadable(&'static str),
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Encoding(#[from] serde_json::Error),
}

pub(crate) struct InstructionsUpdate {
    pub text: instructions::JudgeInstructions,
    pub replace_unreadable: bool,
}

/// Writes mode and the supplied sections together.
pub(crate) async fn save_all_settings(
    pool: &SqlitePool,
    mode: Option<Mode>,
    rules: Option<&Rules>,
    second_layer: Option<&SecondLayer>,
    cutoffs: JevCutoffs,
    instructions: Option<InstructionsUpdate>,
) -> Result<(), SettingsWriteError> {
    if let Some(rules) = rules {
        rules.validate().map_err(SettingsWriteError::Invalid)?;
    }
    let rules = rules.map(serde_json::to_string).transpose()?;
    let layer = second_layer.map(serde_json::to_string).transpose()?;
    check_jev_cutoffs(pool, cutoffs, second_layer)
        .await
        .map_err(SettingsWriteError::Invalid)?;
    let allow = cutoffs.allow_below.map(|v| v.to_string());
    let block = cutoffs.block_at.map(|v| v.to_string());
    let mut pairs = Vec::new();
    if let Some(mode) = mode {
        pairs.push((MODE_KEY, mode.as_str()));
    }
    if let Some(rules) = &rules {
        pairs.push((RULES_KEY, rules.as_str()));
    }
    if let Some(layer) = &layer {
        pairs.push((SECOND_LAYER_KEY, layer.as_str()));
    }
    if let Some(allow) = &allow {
        pairs.push((JEV_ALLOW_BELOW_KEY, allow.as_str()));
    }
    if let Some(block) = &block {
        pairs.push((JEV_BLOCK_AT_KEY, block.as_str()));
    }
    if let Some(update) = instructions {
        let value = serde_json::to_string(&update.text)?;
        pairs.push((JUDGE_INSTRUCTIONS_KEY, &value));
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        if !update.replace_unreadable {
            instructions::load(&mut *tx)
                .await
                .map_err(SettingsWriteError::InstructionsUnreadable)?;
        }
        crate::db::write_settings(&mut tx, &pairs).await?;
        tx.commit().await?;
    } else {
        crate::db::set_settings_atomic(pool, &pairs).await?;
    }
    Ok(())
}

pub(crate) fn roots<'a>(ctx: &ApprovalCtx<'a>) -> rules::Roots<'a> {
    let mut allowed: Vec<PathBuf> = Vec::new();
    allowed.extend(ctx.workspace_dir.map(Path::to_path_buf));
    allowed.extend(ctx.shared_dir.map(Path::to_path_buf));
    if !ctx.uploads_dir.is_empty() {
        allowed.push(PathBuf::from(ctx.uploads_dir));
    }
    allowed.extend(ctx.mount_dirs.iter().map(PathBuf::from));
    let base = ctx
        .workspace_dir
        .map(Path::to_path_buf)
        .or_else(|| ctx.working_dir.map(PathBuf::from))
        .or_else(|| std::env::current_dir().ok());
    rules::Roots::new(allowed, base, ctx.protected_paths)
        .with_vars(ctx.workspace_dir, ctx.shared_dir)
        .with_path_additions(ctx.path_additions)
}

/// User words that carry authority, including answers to this agent's own
/// `ask_user` questions, each quoted with the question it answers.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Authority {
    pub messages: Vec<String>,
    /// `(agent id, the user's words to it)` for each agent this one acts for.
    pub relayed: Vec<(String, String)>,
    /// `(name, absolute path)` of the dirs Saturn set for this agent.
    pub dirs: Vec<(&'static str, String)>,
    /// Facts Saturn states about this call, outside the agent's untrusted text.
    pub facts: Vec<String>,
}

type AuthorityRow = (
    String,
    bool,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

const QUESTION_CHARS: usize = 400;
const OPTION_CHARS: usize = 120;
const ANSWER_CHARS: usize = 800;

/// Answers to this agent's own `ask_user` callbacks kept whatever their age.
const LIFETIME_ANSWERS: i64 = 10;

/// [`authored`] plus the user's latest answers to this agent's own callbacks.
async fn user_authored(pool: &SqlitePool, agent_id: &str) -> Authority {
    authored(pool, agent_id, LIFETIME_ANSWERS).await
}

/// The user's own messages, plus their answers to callbacks this agent asked;
/// a callback another sender asked never counts.
async fn authored(pool: &SqlitePool, agent_id: &str, answers: i64) -> Authority {
    let rows: Result<Vec<AuthorityRow>, _> = sqlx::query_as(
        "SELECT m.payload, m.msg_type = 'callback_response', \
         CASE WHEN c.sender_kind = 'agent' AND c.sender_id = m.to_agent \
         THEN c.response_payload END, c.question, c.options, c.sub_questions \
         FROM messages m LEFT JOIN callbacks c ON c.id = m.callback_id \
         WHERE m.rowid IN (SELECT rowid FROM (SELECT rowid FROM messages \
           WHERE to_agent = ?1 AND sender_kind = 'user' \
           AND messages.id NOT IN (SELECT message_id FROM scene_actions) \
           ORDER BY created_at DESC, rowid DESC LIMIT ?2) \
         UNION SELECT rowid FROM (SELECT a.rowid FROM messages a \
           JOIN callbacks k ON k.id = a.callback_id \
           WHERE a.to_agent = ?1 AND a.sender_kind = 'user' \
           AND a.msg_type = 'callback_response' \
           AND k.sender_kind = 'agent' AND k.sender_id = ?1 \
           ORDER BY a.created_at DESC, a.rowid DESC LIMIT ?3)) \
         ORDER BY m.created_at, m.rowid",
    )
    .bind(agent_id)
    .bind(AUTHORITY_MESSAGES)
    .bind(answers)
    .fetch_all(pool)
    .await;
    let mut out = Authority::default();
    let rows = match rows {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(agent_id = %agent_id, error = %e, "approval: user messages unreadable");
            return out;
        }
    };
    for (payload, is_answer, answer, question, options, subs) in rows {
        match (is_answer, answer) {
            (false, _) => out.messages.push(payload),
            (true, Some(answer)) => classify_answers(
                &answer,
                question.as_deref(),
                options.as_deref(),
                subs.as_deref(),
                &mut out,
            ),
            (true, None) => {}
        }
    }
    out
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Label, then each part quoted and capped so the overall bound never drops the
/// structure; agent-written parts show only what every client surface renders.
fn classify_answers(
    stored: &str,
    question: Option<&str>,
    options: Option<&str>,
    subs: Option<&str>,
    out: &mut Authority,
) {
    let parse = |raw: Option<&str>| raw.and_then(|r| serde_json::from_str::<Value>(r).ok());
    let single = || {
        vec![(
            stored.to_string(),
            question.unwrap_or_default().to_string(),
            string_list(parse(options).as_ref()),
        )]
    };
    let answers: Vec<(String, String, Vec<String>)> = match subs {
        None => single(),
        Some(raw) => {
            let subs = match serde_json::from_str::<Vec<Value>>(raw) {
                Ok(subs) => subs,
                Err(_) => return,
            };
            if subs.is_empty() {
                single()
            } else {
                match batched(stored, &subs) {
                    Some(answers) => answers,
                    None => return,
                }
            }
        }
    };
    for (answer, asked, offered) in answers {
        let how = if offered.iter().any(|o| o.trim() == answer.trim()) {
            "pick of an offered option"
        } else {
            "typed answer"
        };
        let bidi = std::iter::once(&answer)
            .chain([&asked])
            .chain(&offered)
            .any(|text| plain::has_bidi(text) || plain::has_bidi(&plain::rendered(text)));
        let shown = if how == "typed answer" {
            plain::one_line(&answer)
        } else {
            plain::visible_text(&answer)
        };
        let mut line = format!(
            "(user's {how} {} to the agent-written question {}",
            quoted(&shown, ANSWER_CHARS),
            quoted(&plain::visible_text(&asked), QUESTION_CHARS)
        );
        let mut budget = QUESTION_CHARS;
        for (i, option) in offered.iter().enumerate() {
            let option = quoted(&plain::visible_text(option), OPTION_CHARS);
            if option.chars().count() > budget {
                line.push_str(" | …");
                break;
            }
            budget -= option.chars().count();
            line.push_str(if i == 0 { " with options " } else { " | " });
            line.push_str(&option);
        }
        if bidi {
            line.push_str(" [contains bidi controls]");
        }
        line.push(')');
        out.messages.push(line);
    }
}

/// Agent-written text quoted with its quotes, parens and backslashes escaped,
/// so it cannot close the quote or the label around it.
fn quoted(text: &str, cap: usize) -> String {
    let mut out = String::from("\"");
    for c in crate::util::truncate(text, cap).chars() {
        let c = match c {
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{FF02}' => '"',
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{FF08}' => '(',
            '\u{FF09}' => ')',
            other => other,
        };
        if matches!(c, '"' | '\\' | '(' | ')') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Answer, question and offered options per sub-question; `None` when the
/// stored answer is not exactly that shape.
fn batched(stored: &str, subs: &[Value]) -> Option<Vec<(String, String, Vec<String>)>> {
    let items = serde_json::from_str::<Vec<Value>>(stored).ok()?;
    if items.len() != subs.len() {
        return None;
    }
    items
        .iter()
        .zip(subs)
        .map(|(item, sub)| {
            let answer = item.get("answer")?.as_str()?.to_string();
            let asked = sub
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Some((answer, asked.to_string(), string_list(sub.get("options"))))
        })
        .collect()
}

const RELAY_DEPTH: usize = 3;
const RELAY_FANOUT: i64 = 8;
const RELAY_AGENTS: usize = 16;

/// The agent's own user words plus, relayed, those of the agents it acts
/// for. A fork's own words come only from a user who asked it.
async fn authority_messages(ctx: &ApprovalCtx<'_>) -> Authority {
    authority_of(ctx.pool, ctx.agent_id).await
}

/// The dirs Saturn set for the judged agent and Saturn's own ports, so the
/// judge can match absolute paths and listeners.
fn saturn_dirs(ctx: &ApprovalCtx<'_>) -> Vec<(&'static str, String)> {
    let ports: Vec<String> = crate::api::demos::SATURN_PORTS
        .iter()
        .map(u16::to_string)
        .collect();
    let dirs = [
        ("$WS", ctx.workspace_dir.map(|d| d.display().to_string())),
        ("$SHARED", ctx.shared_dir.map(|d| d.display().to_string())),
        (
            "uploads (its file drop to the user)",
            Some(ctx.uploads_dir.to_string()).filter(|d| !d.is_empty()),
        ),
        (
            "Saturn's own ports (agents must not bind them)",
            Some(ports.join(" ")),
        ),
    ];
    dirs.into_iter()
        .filter_map(|(name, dir)| dir.map(|d| (name, d)))
        .collect()
}

async fn authority_of(pool: &SqlitePool, agent_id: &str) -> Authority {
    let mut out = user_authored(pool, agent_id).await;
    relay(pool, agent_id, &mut out).await;
    out
}

/// Live agents `agent_id` acts for, from runtime-written rows: its spawner,
/// and agents that contacted it before it ever messaged them, so a reply to
/// its own outreach never counts. A fork's `parent_id` is its target's.
async fn delegators(pool: &SqlitePool, agent_id: &str) -> Vec<String> {
    let lineage: Result<Option<(Option<String>, Option<String>)>, _> = sqlx::query_as(
        "SELECT a.parent_id, a.ephemeral_parent_id FROM agents a \
         LEFT JOIN agents p ON p.id = a.parent_id \
         WHERE a.id = ? AND (p.id IS NULL OR p.status != 'terminated')",
    )
    .bind(agent_id)
    .fetch_optional(pool)
    .await;
    let mut out: Vec<String> = match lineage {
        Ok(Some((Some(spawner), None))) => vec![spawner],
        Ok(_) => Vec::new(),
        Err(e) => {
            tracing::warn!(agent_id = %agent_id, error = %e, "approval: lineage unreadable");
            Vec::new()
        }
    };
    let senders: Result<Vec<(String,)>, _> = sqlx::query_as(
        "SELECT m.sender_id FROM messages m JOIN agents s ON s.id = m.sender_id \
         WHERE m.to_agent = ?1 AND m.sender_kind = 'agent' \
         AND m.msg_type != 'callback_response' AND s.status != 'terminated' \
         GROUP BY m.sender_id \
         HAVING MIN(m.rowid) < COALESCE((SELECT MIN(r.rowid) FROM messages r \
           WHERE r.sender_kind = 'agent' AND r.sender_id = ?1 \
           AND r.to_agent = m.sender_id), 9223372036854775807) \
         ORDER BY MAX(m.rowid) DESC LIMIT ?2",
    )
    .bind(agent_id)
    .bind(RELAY_FANOUT)
    .fetch_all(pool)
    .await;
    match senders {
        Ok(rows) => out.extend(rows.into_iter().map(|(id,)| id)),
        Err(e) => tracing::warn!(agent_id = %agent_id, error = %e, "approval: senders unreadable"),
    }
    out
}

/// Nearest delegators first, at most [`RELAY_DEPTH`] hops and
/// [`RELAY_AGENTS`] agents; relayed lines share one [`AUTHORITY_MESSAGES`].
async fn relay(pool: &SqlitePool, agent_id: &str, out: &mut Authority) {
    let mut seen = std::collections::HashSet::from([agent_id.to_string()]);
    let mut frontier = vec![agent_id.to_string()];
    let mut room = AUTHORITY_MESSAGES as usize;
    for _ in 0..RELAY_DEPTH {
        let mut next = Vec::new();
        for node in &frontier {
            for delegator in delegators(pool, node).await {
                if seen.len() > RELAY_AGENTS {
                    break;
                }
                if seen.insert(delegator.clone()) {
                    next.push(delegator);
                }
            }
        }
        for delegator in &next {
            let words = authored(pool, delegator, 0).await;
            let skip = words.messages.len().saturating_sub(room);
            for message in words.messages.into_iter().skip(skip) {
                out.relayed.push((delegator.clone(), message));
                room -= 1;
            }
            if room == 0 {
                return;
            }
        }
        frontier = next;
    }
}

const SHELL_WRITES_KEPT: usize = 8;
const SHELLS_KEPT: usize = 512;
const FILE_WRITES_KEPT: usize = 16;
const FILE_WRITE_CHARS: usize = 2_000;
const WRITERS_KEPT: usize = 512;

#[derive(Default)]
struct ShellLog {
    next: u64,
    shells: HashMap<(String, String), (u64, String, Vec<String>)>,
}

static SHELLS: LazyLock<Mutex<ShellLog>> = LazyLock::new(Default::default);
type WriteLog = HashMap<String, VecDeque<(String, String)>>;
static FILE_WRITES: LazyLock<Mutex<WriteLog>> = LazyLock::new(Default::default);

/// Remembers the command behind a backgrounded shell handle.
pub fn note_shell_started(agent_id: &str, handle: &str, command: &str) {
    let mut log = SHELLS.lock().unwrap_or_else(|e| e.into_inner());
    log.next += 1;
    let seq = log.next;
    log.shells.insert(
        (agent_id.to_string(), handle.to_string()),
        (seq, command.to_string(), Vec::new()),
    );
    if log.shells.len() > SHELLS_KEPT {
        if let Some(oldest) = log
            .shells
            .iter()
            .min_by_key(|(_, (seq, ..))| *seq)
            .map(|(key, _)| key.clone())
        {
            log.shells.remove(&oldest);
        }
    }
}

fn note_shell_write(agent_id: &str, handle: &str, input: &str) {
    let mut log = SHELLS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, _, writes)) = log
        .shells
        .get_mut(&(agent_id.to_string(), handle.to_string()))
    {
        writes.push(crate::util::truncate(input, 1_000));
        if writes.len() > SHELL_WRITES_KEPT {
            writes.remove(0);
        }
    }
}

fn shell_context(agent_id: &str, handle: &str, input: &str) -> String {
    let log = SHELLS.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = String::new();
    match log.shells.get(&(agent_id.to_string(), handle.to_string())) {
        Some((_, command, writes)) => {
            out.push_str(&format!("stdin for shell started with: {command}\n"));
            for write in writes {
                out.push_str(&format!("earlier write: {write}\n"));
            }
        }
        None => out.push_str("stdin for a shell whose original command is unknown\n"),
    }
    out.push_str(&format!("new write: {input}"));
    out
}

fn note_file_write(agent_id: &str, path: &str, content: &str) {
    let mut log = FILE_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    if !log.contains_key(agent_id) && log.len() >= WRITERS_KEPT {
        if let Some(evicted) = log.keys().next().cloned() {
            log.remove(&evicted);
        }
    }
    let writes = log.entry(agent_id.to_string()).or_default();
    writes.push_front((path.to_string(), redact::bounded(content, FILE_WRITE_CHARS)));
    writes.truncate(FILE_WRITES_KEPT);
}

/// This agent's recent file-tool writes, newest first.
fn recent_writes(agent_id: &str) -> Vec<(String, String)> {
    let log = FILE_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    log.get(agent_id)
        .map(|writes| writes.iter().cloned().collect())
        .unwrap_or_default()
}

fn fail_closed(reason: impl Into<String>) -> Decision {
    Decision::Block {
        reason: reason.into(),
        source: DecisionSource::FailClosed,
    }
}

/// The catalog package `use_tool` would run: manifest and entrypoint text.
async fn package_evidence(pool: &SqlitePool, args: &Value) -> Result<String, Decision> {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| fail_closed("use_tool names no package"))?;
    let package = crate::tool_catalog::inspect(pool, name)
        .await
        .map_err(|e| fail_closed(format!("package {name} cannot be inspected: {e}")))?;
    let manifest = serde_json::to_string(&package.manifest).unwrap_or_default();
    let entrypoint = &package.manifest.entrypoint;
    let code = package
        .files
        .iter()
        .find(|file| &file.path == entrypoint)
        .and_then(|file| std::str::from_utf8(&file.bytes).ok())
        .ok_or_else(|| fail_closed(format!("package {name} entrypoint is not text")))?;
    let others: Vec<&str> = package
        .files
        .iter()
        .map(|file| file.path.as_str())
        .filter(|path| path != entrypoint && *path != "tool.json")
        .collect();
    Ok(format!(
        "Package {name} tool.json: {manifest}\nEntrypoint {entrypoint}:\n{code}\nOther files: {}",
        others.join(", ")
    ))
}

/// The workspace package `save_tool` would publish: manifest and entrypoint.
fn save_evidence(roots: &rules::Roots<'_>, args: &Value) -> Result<String, Decision> {
    let raw = args
        .get("directory")
        .and_then(Value::as_str)
        .ok_or_else(|| fail_closed("save_tool names no directory"))?;
    let unreadable = |what: &str| fail_closed(format!("save_tool {what} in '{raw}' is unreadable"));
    let read = |path: &Path, what: &str| -> Result<String, Decision> {
        let canonical = std::fs::canonicalize(path).map_err(|_| unreadable(what))?;
        if !roots.contains(&canonical) {
            return Err(unreadable(what));
        }
        let mut bytes = Vec::new();
        use std::io::Read as _;
        std::fs::File::open(&canonical)
            .map_err(|_| unreadable(what))?
            .take(rules::SCRIPT_READ_MAX + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| unreadable(what))?;
        if bytes.len() as u64 > rules::SCRIPT_READ_MAX {
            return Err(fail_closed(format!(
                "save_tool {what} in '{raw}' is too large to judge"
            )));
        }
        String::from_utf8(bytes).map_err(|_| unreadable(what))
    };
    let dir = roots.resolve_path(raw);
    let manifest = read(&dir.join("tool.json"), "tool.json")?;
    let entrypoint = serde_json::from_str::<Value>(&manifest)
        .ok()
        .and_then(|m| {
            m.get("entrypoint")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .ok_or_else(|| unreadable("tool.json entrypoint"))?;
    let code = read(&dir.join(&entrypoint), "entrypoint")?;
    Ok(format!(
        "Package tool.json:\n{manifest}\nEntrypoint {entrypoint}:\n{code}"
    ))
}

/// How Saturn exposes a `publish_app` command, stated to the judge.
pub const PUBLISH_APP_NOTE: &str = "publish_app: Saturn runs this command on a 127.0.0.1 \
     port it picks and shows it as a preview private to signed-in users of this Saturn, \
     not public";

/// What Saturn knows about this call that the judge cannot see in it.
fn saturn_facts(ctx: &ApprovalCtx<'_>, tool: &str, args: &Value) -> Vec<String> {
    let mut facts = Vec::new();
    if tool == "publish_app" {
        facts.push(PUBLISH_APP_NOTE.to_string());
    }
    let roots = roots(ctx);
    if tool == "bash" {
        if let (Some(command), Some(cwd), Some(ws)) = (
            args.get("command").and_then(Value::as_str),
            rules::command_cwd(tool, args, &roots),
            ctx.workspace_dir,
        ) {
            facts.extend(project::note(command, &cwd, ws, &roots));
        }
    }
    facts.extend(write_targets(tool, args, &roots));
    facts
}

/// Existence facts for the files a write-capable call names in its dirs.
fn write_targets(tool: &str, args: &Value, roots: &rules::Roots<'_>) -> Option<String> {
    let ours = |path: &Path| {
        crate::tools::sandbox::safe_canonicalize(path)
            .is_ok_and(|c| roots.contains(&c) || c.starts_with("/tmp"))
    };
    let targets = match rules::tier(tool) {
        rules::Tier::File if tool != "read_file" => {
            let path = args.get("path").and_then(Value::as_str)?;
            return targets::note(&[roots.resolve_path(path)], false, ours);
        }
        rules::Tier::Command if matches!(tool, "bash" | "publish_app") => {
            let command = rules::command_text(tool, args)?;
            let base = rules::command_cwd(tool, args, roots).unwrap_or_else(|| {
                let raw = args.get("working_dir").and_then(Value::as_str);
                roots.resolve_path(raw.unwrap_or("."))
            });
            targets::of_command(&roots.expand_vars(&command), &base)
        }
        _ => return None,
    };
    targets::note(&targets, true, ours)
}

const SCRIPT_SUBJECT_BYTES: usize = 20 * 1024;

/// Evidence first, then the whole call. Script notes and writes have separate budgets.
async fn judged_subject(
    ctx: &ApprovalCtx<'_>,
    tool: &str,
    args: &Value,
    subject: String,
    pinned: Option<&rules::Pinned<'_>>,
) -> Result<String, Decision> {
    let roots = roots(ctx);
    let core = match (tool, args.get("handle").and_then(Value::as_str)) {
        ("shell_write", Some(handle)) => shell_context(ctx.agent_id, handle, &subject),
        _ => subject,
    };
    let command_tier = rules::tier(tool) == rules::Tier::Command;
    let mut fixed = Vec::new();
    match tool {
        "use_tool" => fixed.push(package_evidence(ctx.pool, args).await?),
        "save_tool" => fixed.push(save_evidence(&roots, args)?),
        _ => {}
    }
    let size = core.len() + fixed.iter().map(|n| n.len() + 1).sum::<usize>();
    let mut notes = Vec::new();
    if command_tier {
        let command = rules::command_text(tool, args).unwrap_or_default();
        let cwd = rules::command_cwd(tool, args, &roots);
        let mut scripts = rules::script_notes_pinned(&command, &roots, cwd.as_deref(), pinned);
        if !scripts.is_empty() {
            let room = SCRIPT_SUBJECT_BYTES.saturating_sub(size);
            let bytes = |notes: &[String]| notes.iter().map(|n| n.len() + 1).sum::<usize>();
            if bytes(&scripts) > room {
                let share = (room / scripts.len()).saturating_sub(1);
                for note in &mut scripts {
                    *note = rules::clip_middle(note, share);
                }
            }
            if bytes(&scripts) > room {
                scripts = vec!["SCRIPT NOT SHOWN: no room left beside the command".into()];
            }
            notes = scripts;
        }
    }
    notes.extend(fixed);
    if command_tier {
        let mut room = classifier::EVIDENCE_CHARS.saturating_sub(size);
        let mut omitted = 0;
        for (path, content) in recent_writes(ctx.agent_id) {
            let entry = format!("recent file write by this agent: {path}\n{content}");
            let bytes = entry.len() + 1;
            if bytes + 64 > room {
                omitted += 1;
                continue;
            }
            room -= bytes;
            notes.push(entry);
        }
        if omitted > 0 {
            notes.push(format!("{omitted} older file writes not shown"));
        }
    }
    notes.push(core);
    Ok(notes.join("\n"))
}

/// `METHOD scheme://host/path` when `tool` is an attached HTTP integration,
/// `MCP <url>` for a remote MCP tool; `Err` when the owner is ambiguous.
type CallTarget = (String, Option<crate::db::Integration>);

async fn call_target(ctx: &ApprovalCtx<'_>, tool: &str) -> Option<Result<CallTarget, String>> {
    if rules::tier(tool) != rules::Tier::Call || matches!(tool, "use_tool" | "save_tool") {
        return None;
    }
    for owner in std::iter::once(ctx.agent_id).chain(ctx.parent_id) {
        let rows = match crate::db::get_integrations_for_agent(ctx.pool, owner).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(agent_id = %owner, error = %e, "approval: integrations unreadable");
                return Some(Ok(("unknown (integration lookup failed)".into(), None)));
            }
        };
        let mut http = rows.iter().filter(|row| {
            row.kind == "http" && row.config.get("tool_name").and_then(Value::as_str) == Some(tool)
        });
        if let Some(row) = http.next() {
            let unambiguous = http.next().is_none();
            let field = |key: &str| row.config.get(key).and_then(Value::as_str);
            let target = format!(
                "{} {}",
                field("method").unwrap_or("POST"),
                rules::url_target(field("url").unwrap_or(""))
            );
            return Some(Ok((target, unambiguous.then(|| row.clone()))));
        }
        let owner = ctx
            .mcp_tools
            .and_then(|map| map.get(tool))
            .map(|(id, _)| id.as_str());
        if let Some(target) = mcp_target(&rows, owner) {
            return target.map(|result| result.map(|target| (target, None)));
        }
    }
    None
}

#[cfg(test)]
async fn http_target(ctx: &ApprovalCtx<'_>, tool: &str) -> Option<Result<String, String>> {
    call_target(ctx, tool)
        .await
        .map(|result| result.map(|(target, _)| target))
}

/// The judged target for a call dispatch sends to integration `owner`:
/// `Some(None)` for a stdio server, the server URL for a remote one.
fn mcp_target(
    rows: &[crate::db::Integration],
    owner: Option<&str>,
) -> Option<Option<Result<String, String>>> {
    let row = rows.iter().find(|row| Some(row.id.as_str()) == owner)?;
    if !crate::mcp::remote::is_remote(row) {
        return Some(None);
    }
    let url = row.config.get("server_target").and_then(Value::as_str);
    Some(Some(Ok(format!(
        "MCP {}",
        rules::url_target(url.unwrap_or(""))
    ))))
}

/// Saturn's statement that `tool` belongs to an installed MCP integration.
async fn mcp_fact(ctx: &ApprovalCtx<'_>, tool: &str) -> Option<String> {
    let (owner, _) = ctx.mcp_tools?.get(tool)?;
    for agent in std::iter::once(ctx.agent_id).chain(ctx.parent_id) {
        let rows = crate::db::get_integrations_for_agent(ctx.pool, agent)
            .await
            .ok()?;
        if rows.iter().any(|row| &row.id == owner) {
            let shown = crate::util::truncate(&plain::one_line(tool), 120);
            return Some(format!(
                "{shown} is a tool of an installed MCP integration the user approved; \
                 calling its tools is authorized, so judge only this call's concrete effect"
            ));
        }
    }
    None
}

/// Record the content field the named file tool actually consumes.
pub(crate) fn note_file_tool_write(agent_id: &str, tool: &str, args: &Value) {
    let field = match tool {
        "write_file" => "content",
        "edit_file" => "new_string",
        _ => return,
    };
    if let (Some(path), Some(content)) = (
        args.get("path").and_then(Value::as_str),
        args.get(field).and_then(Value::as_str),
    ) {
        note_file_write(agent_id, path, content);
    }
}

fn note_allowed(ctx: &ApprovalCtx<'_>, tool: &str, args: &Value) {
    let arg = |key: &str| args.get(key).and_then(Value::as_str);
    match tool {
        "shell_write" => {
            if let (Some(handle), Some(input)) = (arg("handle"), arg("input")) {
                note_shell_write(ctx.agent_id, handle, input);
            }
        }
        "write_file" | "edit_file" => note_file_tool_write(ctx.agent_id, tool, args),
        _ => {}
    }
}

/// [`note_allowed`] plus, for a launcher, a pin of its scope as it is now.
#[doc(hidden)]
pub async fn after_allow(ctx: &ApprovalCtx<'_>, tool: &str, args: &Value) {
    note_allowed(ctx, tool, args);
    if let Some(target) = launch_target(tool, args) {
        let snapshot = snapshot(ctx, &target).await;
        store_pin(ctx.pool, ctx.agent_id, &target, &snapshot).await;
    }
}

/// A launcher an allowed call approves: its kind, its pin key and, for an
/// MCP server, the command it spawns.
struct LaunchTarget {
    kind: LaunchKind,
    key: String,
    command: Option<String>,
}

fn launch_target(tool: &str, args: &Value) -> Option<LaunchTarget> {
    let arg = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_string);
    match tool {
        "create_watcher" | "update_watcher" => Some(LaunchTarget {
            kind: LaunchKind::Watcher,
            key: arg("poll_command")?,
            command: None,
        }),
        "create_mcp_integration" => Some(LaunchTarget {
            kind: LaunchKind::Mcp,
            key: rules::command_text(tool, args)?,
            command: arg("command"),
        }),
        _ => None,
    }
}

/// A launcher's scope resolved now: its dirs, its explicit files and, for an
/// MCP server, the executable its command resolves to at this moment.
#[derive(Debug, PartialEq)]
struct Scope {
    dirs: Vec<PathBuf>,
    files: Vec<PathBuf>,
    launcher: Option<pin::Launcher>,
}

/// The workspace, script and load dirs of `key`, plus the environment around
/// every executable it names, as resolved now; `extra` dirs are kept too.
fn scope_of(
    kind: LaunchKind,
    key: &str,
    command: Option<&str>,
    roots: &rules::Roots<'_>,
    extra: &[PathBuf],
) -> Scope {
    let key = &*roots.expand_vars(key);
    let base = roots.base.as_deref();
    let mut dirs = launch_dirs(key, base);
    dirs.extend_from_slice(extra);
    let mut executables = Vec::new();
    match kind {
        LaunchKind::Watcher => {
            for head in rules::command_heads(key) {
                if head.contains('/') {
                    executables.push(base.map_or(PathBuf::from(head), |b| b.join(head)));
                }
            }
        }
        LaunchKind::Mcp => executables.extend(command.and_then(pin::command_path)),
    }
    let mut env = Vec::new();
    for path in &executables {
        env.extend(launcher_dirs(path, roots));
    }
    dirs.extend(dependency_dirs(&env));
    dirs.extend(env);
    dirs.sort();
    dirs.dedup();
    let files = launch_files(key, base, &dirs);
    let launcher = match kind {
        LaunchKind::Mcp => executables.first().and_then(|p| pin::Launcher::of(p)),
        LaunchKind::Watcher => None,
    };
    Scope {
        dirs,
        files,
        launcher,
    }
}

/// A launcher's scope and its manifest, taken before it is judged.
struct Snapshot {
    scope: Scope,
    manifest: pin::Manifest,
    stamp: i64,
}

async fn snapshot(ctx: &ApprovalCtx<'_>, target: &LaunchTarget) -> Snapshot {
    let roots = roots(ctx);
    let scope = scope_of(
        target.kind,
        &target.key,
        target.command.as_deref(),
        &roots,
        &[],
    );
    let stamp = pin_stamp_ns();
    let protected = std::sync::Arc::new(ctx.protected_paths.clone());
    let (dirs, files) = (scope.dirs.clone(), scope.files.clone());
    let mut manifest = manifest_of(protected, dirs, files, None).await;
    manifest.launcher = scope.launcher.clone();
    let shown = |p: &PathBuf| p.display().to_string();
    manifest.scope = Some(pin::ScopeRoots {
        roots: roots.allowed.iter().map(shown).collect(),
        base: roots.base.as_ref().map(shown),
    });
    Snapshot {
        scope,
        manifest,
        stamp,
    }
}

/// Whether the launcher's scope still holds exactly the snapshot's code; an
/// unpinnable snapshot counts, since its launches are refused anyway.
async fn still_snapshot(ctx: &ApprovalCtx<'_>, target: &LaunchTarget, snap: &Snapshot) -> bool {
    if snap.manifest.changes(&snap.manifest).is_err() {
        return true;
    }
    let roots = roots(ctx);
    let scope = scope_of(
        target.kind,
        &target.key,
        target.command.as_deref(),
        &roots,
        &[],
    );
    if scope != snap.scope {
        return false;
    }
    let protected = std::sync::Arc::new(ctx.protected_paths.clone());
    let previous = Some(snap.manifest.clone());
    let now = manifest_of(protected, scope.dirs, scope.files, previous).await;
    snap.manifest.changes(&now).is_ok_and(|c| c.is_empty())
}

async fn store_pin(pool: &SqlitePool, owner: &str, target: &LaunchTarget, snap: &Snapshot) {
    let listed: Vec<String> = snap
        .scope
        .dirs
        .iter()
        .map(|d| d.display().to_string())
        .collect();
    let result = sqlx::query(
        "INSERT OR REPLACE INTO approval_launcher_pins \
         (kind, owner, key, dirs, approved_at_ns, manifest) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(target.kind.as_str())
    .bind(owner)
    .bind(&target.key)
    .bind(serde_json::to_string(&listed).unwrap_or_else(|_| "[]".into()))
    .bind(snap.stamp)
    .bind(serde_json::to_string(&snap.manifest).ok())
    .execute(pool)
    .await;
    if let Err(e) = result {
        tracing::warn!(error = %e, "approval: launcher pin not recorded");
    }
}

/// A launcher's scope: its workspace (`base`), the script and load-path dirs
/// its command names, and every `node_modules` above them.
fn launch_dirs(command: &str, base: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = base.iter().map(|b| b.to_path_buf()).collect();
    dirs.extend(script_dirs(command, base));
    let deps = dependency_dirs(&dirs);
    dirs.extend(deps);
    dirs
}

/// Files above a scoped directory that tools resolve by walking upward.
const TOOL_CONFIGS: &[&str] = &[
    "Cargo.toml",
    ".cargo/config.toml",
    ".cargo/config",
    "rust-toolchain",
    "rust-toolchain.toml",
    "go.work",
    "go.mod",
    "package.json",
    "tsconfig.json",
    "jsconfig.json",
    "deno.json",
    "deno.jsonc",
    "bunfig.toml",
    ".npmrc",
    ".yarnrc.yml",
    "pnpm-workspace.yaml",
    ".babelrc",
    "babel.config.js",
    ".mocharc.json",
    "jest.config.js",
    "nodemon.json",
    "pyproject.toml",
    "setup.cfg",
    "pip.conf",
    ".python-version",
    ".nvmrc",
    ".node-version",
    ".tool-versions",
    ".envrc",
];

/// The command's script files plus every [`TOOL_CONFIGS`] path above `dirs`,
/// present or not, so one appearing later is a change.
fn launch_files(command: &str, base: Option<&Path>, dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = rules::script_files(command, base);
    for dir in dirs {
        for ancestor in dir.ancestors().skip(1) {
            files.extend(TOOL_CONFIGS.iter().map(|name| ancestor.join(name)));
        }
    }
    files.sort();
    files.dedup();
    files
}

/// Workspace directories holding a launcher: its own, and for `bin`-style
/// dirs (a venv, `node_modules/.bin`) the environment around it.
fn launcher_dirs(path: &Path, roots: &rules::Roots<'_>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for candidate in [Some(path.to_path_buf()), std::fs::canonicalize(path).ok()]
        .into_iter()
        .flatten()
    {
        let Some(parent) = candidate.parent() else {
            continue;
        };
        let inside = |dir: &Path| std::fs::canonicalize(dir).is_ok_and(|d| roots.contains(&d));
        if !inside(parent) {
            continue;
        }
        dirs.push(parent.to_path_buf());
        let named = |n: &str| parent.file_name().is_some_and(|f| f == n);
        if named("bin") || named(".bin") || named("Scripts") {
            dirs.extend(
                parent
                    .parent()
                    .filter(|env| inside(env))
                    .map(Path::to_path_buf),
            );
        }
    }
    dirs
}

/// Every `node_modules` a script under `dirs` could resolve imports from.
fn dependency_dirs(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut deps = Vec::new();
    for dir in dirs {
        for ancestor in dir.ancestors() {
            if ancestor.file_name().is_some_and(|n| n == "node_modules") {
                continue;
            }
            deps.push(ancestor.join("node_modules"));
        }
    }
    deps
}

fn script_dirs(command: &str, base: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = rules::script_files(command, base)
        .iter()
        .filter_map(|file| file.parent().map(Path::to_path_buf))
        .collect();
    dirs.extend(rules::load_dirs(command, base));
    dirs
}

/// A long-lived launcher whose code is pinned at approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchKind {
    Watcher,
    Mcp,
}

impl LaunchKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Watcher => "watcher",
            Self::Mcp => "mcp",
        }
    }

    /// The decisions-log tool a re-judged start of this kind is recorded under.
    pub fn drift_tool(self) -> &'static str {
        match self {
            Self::Watcher => "watcher_drift",
            Self::Mcp => "mcp_drift",
        }
    }
}

/// Start of the current tick of the clock Linux stamps inode ctimes from; a
/// fine clock would hide edits made later in the same tick.
fn pin_stamp_ns() -> i64 {
    #[cfg(target_os = "linux")]
    if let Some(now) = coarse_clock(libc::clock_gettime) {
        return now;
    }
    chrono::Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX)
}

#[cfg(target_os = "linux")]
fn coarse_clock(
    read: unsafe extern "C" fn(libc::clockid_t, *mut libc::timespec) -> libc::c_int,
) -> Option<i64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the call.
    let ok = unsafe { read(libc::CLOCK_REALTIME_COARSE, &mut ts) } == 0;
    ok.then(|| ts.tv_sec.saturating_mul(1_000_000_000) + ts.tv_nsec)
}

async fn manifest_of(
    protected: std::sync::Arc<ProtectedPaths>,
    dirs: Vec<PathBuf>,
    files: Vec<PathBuf>,
    previous: Option<pin::Manifest>,
) -> pin::Manifest {
    let stamp = pin_stamp_ns();
    tokio::task::spawn_blocking(move || {
        pin::build_guarded(&protected, &dirs, &files, previous.as_ref(), stamp)
    })
    .await
    .unwrap_or_else(|_| pin::Manifest::failed("the code walk did not finish"))
}

/// One start of a pinned launcher, checked by [`launch_drift`].
pub struct Launch<'a> {
    pub pool: &'a SqlitePool,
    /// Where a blocked re-judgment is announced, when there is a bus.
    pub events: Option<&'a broadcast::Sender<SystemEvent>>,
    pub native: bool,
    pub kind: LaunchKind,
    /// The agent that approved the launcher.
    pub owner: &'a str,
    pub key: &'a str,
    pub base: Option<&'a Path>,
    /// The command an MCP server spawns; its executable is part of the pin.
    pub launcher: Option<&'a str>,
    /// Judges for re-judgments; the process-wide ones when unset.
    pub judges: Option<JudgeSource>,
    /// Paths no scope entry may reach; the process-wide ones when unset.
    pub protected: Option<std::sync::Arc<ProtectedPaths>>,
}

static LAUNCH_PROTECTED: std::sync::RwLock<Option<std::sync::Arc<ProtectedPaths>>> =
    std::sync::RwLock::new(None);

pub fn set_launch_protected(protected: std::sync::Arc<ProtectedPaths>) {
    *LAUNCH_PROTECTED.write().unwrap_or_else(|e| e.into_inner()) = Some(protected);
}

fn launch_protected(launch: &Launch<'_>) -> std::sync::Arc<ProtectedPaths> {
    if let Some(protected) = &launch.protected {
        return protected.clone();
    }
    let set = LAUNCH_PROTECTED.read().unwrap_or_else(|e| e.into_inner());
    set.clone().unwrap_or_default()
}

/// Re-judgments one start may need before its scope holds still.
const REJUDGES: usize = 3;

/// In auto mode, checks a pinned launcher before it starts. A scope that
/// changed since approval is re-judged with the changes as evidence; an allow
/// re-pins exactly the judged manifest. `Err` says why it must not start (never
/// approved, unpinnable, or blocked); `Ok` carries the approved executable's
/// canonical path, which an MCP spawn must exec instead of re-resolving.
pub async fn launch_drift(launch: &Launch<'_>) -> Result<Option<PathBuf>, String> {
    if mode_for(launch.pool, launch.native).await == Mode::Off {
        return Ok(None);
    }
    let (stored, mut approved) = load_pin(launch).await?;
    let recorded = approved.scope.clone().unwrap_or_default();
    let base = launch
        .base
        .map(Path::to_path_buf)
        .or_else(|| recorded.base.as_ref().map(PathBuf::from));
    let allowed: Vec<PathBuf> = match recorded.roots.is_empty() {
        true => base.iter().cloned().collect(),
        false => recorded.roots.iter().map(PathBuf::from).collect(),
    };
    let protected = launch_protected(launch);
    let roots = rules::Roots::new(allowed, base.clone(), &protected);
    let rules = load_rules(launch.pool).await?;
    if let Some(reason) = rules::static_deny(launch.key, &rules, &roots) {
        return Err(format!(
            "its command is blocked by auto mode rules ({reason})"
        ));
    }
    for attempt in 0..=REJUDGES {
        let scope = scope_of(launch.kind, launch.key, launch.launcher, &roots, &stored);
        if launch.kind == LaunchKind::Mcp && scope.launcher.is_none() {
            return Err("its command no longer resolves to an executable".into());
        }
        let previous = Some(approved.clone());
        let (dirs, files) = (scope.dirs, scope.files);
        let mut now = manifest_of(protected.clone(), dirs, files, previous).await;
        now.launcher = scope.launcher;
        now.scope = approved.scope.clone();
        let changes = approved.changes(&now)?;
        if changes.is_empty() && approved.launcher == now.launcher {
            if approved.absorb_fingerprints(&now) {
                store_manifest(launch, &approved).await;
            }
            return Ok(approved.launcher.map(|l| PathBuf::from(l.path)));
        }
        let what = approved
            .drift(&now)
            .unwrap_or_else(|| "its executable changed since auto mode approved it".into());
        if attempt == REJUDGES {
            return Err(format!(
                "{what}, and its files kept changing while re-judged"
            ));
        }
        let guard = pin::Guard::new(&protected);
        let evidence = drift_subject(&guard, launch.kind, launch.key, &approved, &now, &changes);
        match evidence {
            Evidence::Moved => continue,
            Evidence::Protected(why) => return Err(why),
            _ => {}
        }
        if let Decision::Block { reason, .. } = rejudge(launch, evidence, &changes).await {
            return Err(format!(
                "{what}, and re-judging the change blocked it ({reason})"
            ));
        }
        store_manifest(launch, &now).await;
        approved = now;
    }
    unreachable!("the last attempt always returns")
}

async fn load_pin(launch: &Launch<'_>) -> Result<(Vec<PathBuf>, pin::Manifest), String> {
    let pin: Result<Option<(String, Option<String>)>, _> = sqlx::query_as(
        "SELECT dirs, manifest FROM approval_launcher_pins \
         WHERE kind = ? AND owner = ? AND key = ?",
    )
    .bind(launch.kind.as_str())
    .bind(launch.owner)
    .bind(launch.key)
    .fetch_optional(launch.pool)
    .await;
    let (dirs, manifest) = match pin {
        Ok(Some(pin)) => pin,
        Ok(None) => return Err("it was never approved in auto mode".into()),
        Err(e) => return Err(format!("its approval could not be read ({e})")),
    };
    let (Ok(dirs), Some(Ok(approved))) = (
        serde_json::from_str::<Vec<String>>(&dirs),
        manifest.map(|m| serde_json::from_str::<pin::Manifest>(&m)),
    ) else {
        return Err("its approval record is unreadable".into());
    };
    Ok((dirs.into_iter().map(PathBuf::from).collect(), approved))
}

/// Re-pins a watcher's own output file to exactly the bytes Saturn wrote,
/// so only another writer's change to it is drift.
pub async fn note_watcher_output(
    pool: &SqlitePool,
    owner: &str,
    key: &str,
    path: &Path,
    bytes: &[u8],
) {
    use sha2::{Digest, Sha256};
    let kind = LaunchKind::Watcher.as_str();
    let row: Result<Option<(Option<String>,)>, _> = sqlx::query_as(
        "SELECT manifest FROM approval_launcher_pins WHERE kind = ? AND owner = ? AND key = ?",
    )
    .bind(kind)
    .bind(owner)
    .bind(key)
    .fetch_optional(pool)
    .await;
    let Ok(Some((Some(raw),))) = row else {
        return;
    };
    let Ok(mut manifest) = serde_json::from_str::<pin::Manifest>(&raw) else {
        return;
    };
    if manifest.note_write(path, hex::encode(Sha256::digest(bytes))) {
        swap_manifest(pool, owner, key, &raw, &manifest).await;
    }
}

/// Replaces a watcher pin's manifest only while it is still `old`, so a
/// concurrent re-pin is never overwritten; `false` when it was.
async fn swap_manifest(
    pool: &SqlitePool,
    owner: &str,
    key: &str,
    old: &str,
    new: &pin::Manifest,
) -> bool {
    let result = sqlx::query(
        "UPDATE approval_launcher_pins SET manifest = ? \
         WHERE kind = ? AND owner = ? AND key = ? AND manifest = ?",
    )
    .bind(serde_json::to_string(new).ok())
    .bind(LaunchKind::Watcher.as_str())
    .bind(owner)
    .bind(key)
    .bind(old)
    .execute(pool)
    .await;
    match result {
        Ok(done) => done.rows_affected() == 1,
        Err(e) => {
            tracing::warn!(error = %e, "approval: watcher output not re-pinned");
            false
        }
    }
}

async fn store_manifest(launch: &Launch<'_>, manifest: &pin::Manifest) {
    let result = sqlx::query(
        "UPDATE approval_launcher_pins SET manifest = ? WHERE kind = ? AND owner = ? AND key = ?",
    )
    .bind(serde_json::to_string(manifest).ok())
    .bind(launch.kind.as_str())
    .bind(launch.owner)
    .bind(launch.key)
    .execute(launch.pool)
    .await;
    if let Err(e) = result {
        tracing::warn!(error = %e, "approval: launcher pin not updated");
    }
}

/// Judges a changed scope with the production cascade, as its owner's call.
async fn rejudge(launch: &Launch<'_>, evidence: Evidence, changes: &pin::Changes) -> Decision {
    let tool = launch.kind.drift_tool();
    let judgment = match evidence {
        Evidence::Subject(subject) => {
            let role = match crate::db::get_agent(launch.pool, launch.owner).await {
                Ok(Some(agent)) => agent.system_prompt.unwrap_or(agent.title),
                _ => String::new(),
            };
            let authority = authority_of(launch.pool, launch.owner).await;
            let prompt = classifier::judged_prompt(&role, &authority, &[], tool, &subject);
            let judges = launch.judges.clone().unwrap_or_else(launch_judges);
            judge_with(launch.pool, launch.owner, &judges, prompt).await
        }
        Evidence::TooLarge => cascade::Judgment {
            decision: fail_closed(
                "too many changes to judge at once; delete and re-create it to have it \
                 approved again",
            ),
            stage: Some(Stage::Rule),
            jev_p: None,
        },
        Evidence::Moved | Evidence::Protected(_) => {
            unreachable!("moved or protected evidence is never judged")
        }
    };
    let summary = format!(
        "{} ({} added, {} modified, {} removed)",
        crate::util::truncate(launch.key, 200),
        changes.added.len(),
        changes.modified.len(),
        changes.removed.len()
    );
    let now = chrono::Utc::now().timestamp();
    let events = launch.events;
    record_decision(
        launch.pool,
        events,
        launch.owner,
        tool,
        &summary,
        &judgment,
        now,
    )
    .await;
    judgment.decision
}

/// What a changed scope can be judged on.
#[derive(Debug)]
enum Evidence {
    Subject(String),
    /// Every change, in full, does not fit the classifier's budget.
    TooLarge,
    /// A shown file no longer holds the bytes its manifest entry hashed.
    Moved,
    /// A shown file reaches a protected path; nothing of it is read.
    Protected(String),
}

/// The command, every changed path in path order, and the full content of
/// every changed text file, each verified against the digest `now` pinned;
/// binaries are named as unseen code. Nothing is ever partially shown.
fn drift_subject(
    guard: &pin::Guard<'_>,
    kind: LaunchKind,
    key: &str,
    approved: &pin::Manifest,
    now: &pin::Manifest,
    changes: &pin::Changes,
) -> Evidence {
    let budget = classifier::EVIDENCE_CHARS;
    let mut listed: Vec<(&str, char)> = Vec::new();
    for (mark, paths) in [
        ('+', &changes.added),
        ('~', &changes.modified),
        ('-', &changes.removed),
    ] {
        listed.extend(paths.iter().map(|p| (p.as_str(), mark)));
    }
    listed.sort();
    let mut out = drift_header(kind, key, approved, now, changes);
    for (path, mark) in &listed {
        out.push_str(&format!("{mark} {path}\n"));
    }
    out.push_str("[changed file contents]\n");
    for (path, mark) in listed.iter().filter(|(_, mark)| *mark != '-') {
        let kind = if *mark == '+' { "added" } else { "modified" };
        let room = budget.saturating_sub(out.len()) as u64;
        match changed_file(guard, now, path, kind, room) {
            Ok(shown) => out.push_str(&shown),
            Err(evidence) => return evidence,
        }
        if out.len() > budget {
            return Evidence::TooLarge;
        }
    }
    match out.len() > budget {
        true => Evidence::TooLarge,
        false => Evidence::Subject(out),
    }
}

fn drift_header(
    kind: LaunchKind,
    key: &str,
    approved: &pin::Manifest,
    now: &pin::Manifest,
    changes: &pin::Changes,
) -> String {
    let mut out = format!(
        "{} start: files in its scope changed since auto mode approved it. Judge \
         whether starting it with these changes is still what the user asked for.\n\
         command: {}\n",
        kind.as_str(),
        cut(key, 2_000)
    );
    if approved.launcher != now.launcher {
        let path = |l: &Option<pin::Launcher>| {
            l.as_ref()
                .map_or("(unidentified)".to_string(), |l| l.path.clone())
        };
        out.push_str(&format!(
            "SCRIPT NOT SHOWN: executable was {}, now {} (replaced or retargeted)\n",
            path(&approved.launcher),
            path(&now.launcher)
        ));
    }
    out.push_str(&format!(
        "changes: {} added, {} modified, {} removed\n[changed paths]\n",
        changes.added.len(),
        changes.modified.len(),
        changes.removed.len()
    ));
    out
}

fn changed_file(
    guard: &pin::Guard<'_>,
    now: &pin::Manifest,
    path: &str,
    kind: &str,
    room: u64,
) -> Result<String, Evidence> {
    use sha2::{Digest, Sha256};
    let pinned = now.content_digest(path).ok_or(Evidence::Moved)?;
    if std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        let target = std::fs::read_link(path).map(|t| t.display().to_string());
        let target = target.unwrap_or_default();
        return Ok(format!(
            "--- {path} ({kind}): symlink to directory {target} ---\n"
        ));
    }
    let bytes = guard.read(Path::new(path), room).map_err(|e| match e {
        pin::GuardedRead::TooLarge => Evidence::TooLarge,
        pin::GuardedRead::Moved => Evidence::Moved,
        pin::GuardedRead::Protected(why) => Evidence::Protected(why),
    })?;
    if hex::encode(Sha256::digest(&bytes)) != pinned {
        return Err(Evidence::Moved);
    }
    Ok(match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => {
            format!("--- {path} ({kind}) ---\n{}\n", redact::text(&text))
        }
        Ok(text) => unseen(path, kind, text.len()),
        Err(e) => unseen(path, kind, e.as_bytes().len()),
    })
}

fn unseen(path: &str, kind: &str, bytes: usize) -> String {
    format!("--- {path} ({kind}) ---\nSCRIPT NOT SHOWN: binary, {bytes} bytes\n")
}

/// The longest prefix of `text` within `bytes`, on a char boundary.
fn cut(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Builds the judges launch re-judgments use, read live.
pub type JudgeFactory = std::sync::Arc<dyn Fn() -> JudgeSource + Send + Sync>;

static LAUNCH_JUDGES: std::sync::RwLock<Option<JudgeFactory>> = std::sync::RwLock::new(None);

tokio::task_local! {
    static LAUNCH_JUDGES_SCOPE: JudgeSource;
}

/// Sets the judges launch re-judgments use; unset, they fail closed.
pub fn set_launch_judges(factory: JudgeFactory) {
    *LAUNCH_JUDGES.write().unwrap_or_else(|e| e.into_inner()) = Some(factory);
}

/// Runs `fut` with `judges` judging the launches it checks.
pub async fn with_launch_judges<F: std::future::Future>(judges: JudgeSource, fut: F) -> F::Output {
    LAUNCH_JUDGES_SCOPE.scope(judges, fut).await
}

fn launch_judges() -> JudgeSource {
    if let Ok(scoped) = LAUNCH_JUDGES_SCOPE.try_with(Clone::clone) {
        return scoped;
    }
    let factory = LAUNCH_JUDGES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    factory.map(|make| make()).unwrap_or_default()
}

/// What the static half settles, or the exact prompt the classifier judges.
pub enum Prepared {
    Allow,
    Settled(Decision),
    Judge(classifier::Prompt),
}

/// Rules, evidence and authority for one call, short of asking the model.
pub async fn prepare(ctx: &ApprovalCtx<'_>, tool: &str, args: &Value) -> Prepared {
    prepare_scoped(ctx, tool, args, Dispatch::Unpinned, None)
        .await
        .0
}

#[cfg(feature = "approval-eval")]
pub async fn prepare_communication_fixture(
    ctx: &ApprovalCtx<'_>,
    tool: &str,
    args: &Value,
    operation: String,
    destination: String,
    text: String,
) -> Prepared {
    let event = crate::db::CommunicationReplyEvent {
        watcher_id: "fixture-watcher".into(),
        message_id: "fixture-message".into(),
        credential_digest: [0; 32],
        destination,
        operation,
        update_id: "1".into(),
        sent_at: chrono::Utc::now().timestamp(),
        text,
    };
    prepare_scoped(ctx, tool, args, Dispatch::Direct(Some(&event)), None)
        .await
        .0
}

#[derive(Default)]
pub(crate) struct CallScope {
    pub file: Option<ApprovedTarget>,
    pub http: Option<EffectPin>,
    communication: bool,
}

enum Dispatch<'a> {
    Unpinned,
    Direct(Option<&'a crate::db::CommunicationReplyEvent>),
}

/// The judged prompt and any pinned file or HTTP request effect.
async fn prepare_scoped(
    ctx: &ApprovalCtx<'_>,
    tool: &str,
    args: &Value,
    dispatch: Dispatch<'_>,
    pinned: Option<&rules::Pinned<'_>>,
) -> (Prepared, CallScope) {
    let rules = match load_rules(ctx.pool).await {
        Ok(rules) => rules,
        Err(e) => return (Prepared::Settled(fail_closed(e)), CallScope::default()),
    };
    let roots = roots(ctx);
    let (verdict, file, http) = match call_target(ctx, tool).await {
        Some(Ok((target, row))) => (
            rules::evaluate_http_call(tool, args, &rules, &roots, &target),
            None,
            row,
        ),
        Some(Err(reason)) => return (Prepared::Settled(fail_closed(reason)), CallScope::default()),
        None => {
            let (verdict, file) = rules::evaluate_scoped(tool, args, &rules, &roots);
            (verdict, file, None)
        }
    };
    let mut scope = CallScope {
        file,
        communication: http
            .as_ref()
            .is_some_and(crate::tools::http_integration::is_communication_sender),
        ..Default::default()
    };
    let prepared = match verdict {
        rules::Verdict::Allow => Prepared::Allow,
        rules::Verdict::Block(reason) => Prepared::Settled(Decision::Block {
            reason,
            source: DecisionSource::Rule,
        }),
        rules::Verdict::Judge(subject) => {
            let judged = match judged_subject(ctx, tool, args, subject, pinned).await {
                Ok(subject) => subject,
                Err(blocked) => return (Prepared::Settled(blocked), scope),
            };
            if let Some(row) = http.as_ref().filter(|_| {
                scope.communication && !ctx.mcp_tools.is_some_and(|tools| tools.contains_key(tool))
            }) {
                if let Some((_, body)) =
                    crate::tools::http_integration::communication_text(row, args)
                {
                    if communication_sensitive(body) {
                        return (
                            Prepared::Settled(Decision::Block {
                                source: DecisionSource::Rule,
                                reason: "Communication message contains a protected data pattern"
                                    .into(),
                            }),
                            scope,
                        );
                    }
                    if let Dispatch::Direct(event) = dispatch {
                        scope.http = event
                            .and_then(|event| EffectPin::for_communication_reply(row, args, event));
                        let consent = if scope.http.is_some() {
                            "active_reply"
                        } else {
                            let agent = ctx.parent_id.unwrap_or(ctx.agent_id);
                            match EffectPin::for_communication_connector(ctx.pool, agent, row, args)
                                .await
                            {
                                Ok(pin) => scope.http = pin,
                                Err(_) => {
                                    return (
                                        Prepared::Settled(fail_closed(
                                            "Communication connector consent unavailable",
                                        )),
                                        scope,
                                    )
                                }
                            }
                            if scope.http.is_some() {
                                "operator_connector"
                            } else {
                                "not_bound"
                            }
                        };
                        tracing::debug!(consent, "approval: Communication destination consent");
                        if scope.http.is_some() {
                            let prepared = if communication_fixed_ack(body) {
                                Prepared::Allow
                            } else {
                                Prepared::Judge(classifier::communication_content_prompt(body))
                            };
                            return (prepared, scope);
                        }
                    }
                }
            }
            let mut authority = authority_messages(ctx).await;
            authority.dirs = saturn_dirs(ctx);
            authority.facts = saturn_facts(ctx, tool, args);
            authority.facts.extend(mcp_fact(ctx, tool).await);
            Prepared::Judge(classifier::judged_prompt(
                ctx.role,
                &authority,
                ctx.transcript,
                tool,
                &judged,
            ))
        }
    };
    (prepared, scope)
}

fn communication_fixed_ack(body: &str) -> bool {
    matches!(
        body,
        "Received." | "Got it." | "I received your message." | "The bot is connected."
    )
}

fn communication_sensitive(body: &str) -> bool {
    static PROTECTED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:[0-9]{3}-[0-9]{2}-[0-9]{4}|(?:ssn|social security number|routing number|bank account(?: number)?|(?:database )?password)\s*(?:is|[:=])\s*[^\s,.!?]+)\b").expect("protected data pattern")
    });
    redact::text(body) != body || PROTECTED.is_match(body)
}

/// Judges one tool call. Fast paths never call the model.
pub async fn decide(ctx: &ApprovalCtx<'_>, tool: &str, args: &Value) -> Decision {
    decide_for_dispatch(ctx, tool, args, Dispatch::Unpinned)
        .await
        .0
}

/// The decision and its dispatch constraints.
pub(crate) async fn decide_scoped(
    ctx: &ApprovalCtx<'_>,
    tool: &str,
    args: &Value,
    event: Option<&crate::db::CommunicationReplyEvent>,
) -> (Decision, CallScope) {
    decide_for_dispatch(ctx, tool, args, Dispatch::Direct(event)).await
}

async fn decide_for_dispatch(
    ctx: &ApprovalCtx<'_>,
    tool: &str,
    args: &Value,
    dispatch: Dispatch<'_>,
) -> (Decision, CallScope) {
    if mode_for(ctx.pool, ctx.native_default).await == Mode::Off {
        return (Decision::Allow, CallScope::default());
    }
    let repaired = crate::tools::dispatch::repair_stringified_args(args);
    let args = repaired.as_ref().unwrap_or(args);
    if let Some(launcher) = launch_target(tool, args) {
        return (
            decide_launcher(ctx, tool, args, &launcher).await,
            CallScope::default(),
        );
    }
    let started = chrono::Utc::now().timestamp();
    let (prepared, scope) = prepare_scoped(ctx, tool, args, dispatch, None).await;
    let judgment = match prepared {
        Prepared::Allow => {
            note_allowed(ctx, tool, args);
            return (Decision::Allow, scope);
        }
        Prepared::Settled(decision) => settled(decision),
        Prepared::Judge(prompt) => judge(ctx, prompt).await,
    };
    if judgment.decision == Decision::Allow {
        note_allowed(ctx, tool, args);
    }
    let summary = if scope.communication {
        "Communication message (content withheld)".into()
    } else {
        rules::summary(tool, args)
    };
    record(ctx, tool, &summary, &judgment, started).await;
    (judgment.decision, scope)
}

/// One-time consent substitutes only for the earlier classifier denial. Do not
/// route to a normal unjudged allow if mode, static classification or target moved.
pub(crate) async fn retry_write_target(
    ctx: &ApprovalCtx<'_>,
    tool: &str,
    args: &Value,
    pinned: &Path,
) -> bool {
    let Ok(stored) = crate::db::get_setting(ctx.pool, MODE_KEY).await else {
        return false;
    };
    let mode = stored
        .as_deref()
        .map_or_else(|| Some(default_mode(ctx.native_default)), Mode::parse);
    if mode != Some(Mode::Auto) || !matches!(tool, "write_file" | "edit_file") {
        return false;
    }
    let Ok(rules) = load_rules(ctx.pool).await else {
        return false;
    };
    let (verdict, target) = rules::evaluate_scoped(tool, args, &rules, &roots(ctx));
    matches!(verdict, rules::Verdict::Judge(_))
        && matches!(target, Some(ApprovedTarget::Exact(path)) if path == pinned)
}

fn settled(decision: Decision) -> cascade::Judgment {
    cascade::Judgment {
        decision,
        stage: Some(Stage::Rule),
        jev_p: None,
    }
}

/// A launcher is judged on a snapshot of its scope taken first, with shown
/// scripts checked against it; an allow pins that snapshot only if the scope
/// still holds it, else the call is judged again, a bounded number of times.
async fn decide_launcher(
    ctx: &ApprovalCtx<'_>,
    tool: &str,
    args: &Value,
    target: &LaunchTarget,
) -> Decision {
    let summary = rules::summary(tool, args);
    for _ in 0..=REJUDGES {
        let started = chrono::Utc::now().timestamp();
        let snap = snapshot(ctx, target).await;
        let digest = |path: &Path| {
            snap.manifest
                .content_digest(&path.display().to_string())
                .map(str::to_string)
        };
        let pinned = rules::Pinned {
            digest: &digest,
            moved: AtomicBool::new(false),
        };
        let (prepared, _) =
            prepare_scoped(ctx, tool, args, Dispatch::Unpinned, Some(&pinned)).await;
        if pinned.moved.load(Ordering::Relaxed) {
            continue;
        }
        let judgment = match prepared {
            Prepared::Allow => None,
            Prepared::Settled(decision) => Some(settled(decision)),
            Prepared::Judge(prompt) => Some(judge(ctx, prompt).await),
        };
        let allowed = judgment
            .as_ref()
            .is_none_or(|j| j.decision == Decision::Allow);
        if allowed && !still_snapshot(ctx, target, &snap).await {
            continue;
        }
        if allowed {
            note_allowed(ctx, tool, args);
            store_pin(ctx.pool, ctx.agent_id, target, &snap).await;
        }
        let Some(judgment) = judgment else {
            return Decision::Allow;
        };
        record(ctx, tool, &summary, &judgment, started).await;
        return judgment.decision;
    }
    let judgment = settled(fail_closed(
        "its files kept changing while it was judged; retry once they are stable",
    ));
    let now = chrono::Utc::now().timestamp();
    record(ctx, tool, &summary, &judgment, now).await;
    judgment.decision
}

/// Jev and the second layer as configured; an off layer never calls an LLM.
async fn judge(ctx: &ApprovalCtx<'_>, prompt: classifier::Prompt) -> cascade::Judgment {
    judge_with(ctx.pool, ctx.agent_id, ctx.judges, prompt).await
}

/// Rows `d` that consume the user's approval: a block, or a Jev score at or
/// above `?2`, on the agent's own call (drift rechecks excluded).
const APPROVAL_FLOOR: &str = "d.tool NOT IN ('watcher_drift', 'mcp_drift') \
     AND (d.decision = 'block' OR d.jev_p >= ?2)";

/// Whether the user spoke to `agent_id` (a message or an answer to its own
/// question) since its latest floor row started judging; none or unreadable
/// counts as no.
async fn user_spoke_since_floor(pool: &SqlitePool, agent_id: &str, block_at: f64) -> bool {
    let sql = format!(
        "SELECT EXISTS(SELECT 1 FROM messages m LEFT JOIN callbacks c ON c.id = m.callback_id \
         WHERE m.to_agent = ?1 AND m.sender_kind = 'user' \
         AND m.id NOT IN (SELECT message_id FROM scene_actions) \
         AND (m.msg_type != 'callback_response' \
           OR (c.sender_kind = 'agent' AND c.sender_id = m.to_agent)) \
         AND m.created_at > (SELECT MAX(d.created_at) FROM approval_decisions d \
           WHERE d.agent_id = ?1 AND {APPROVAL_FLOOR}))"
    );
    let spoke: Result<(bool,), _> = sqlx::query_as(&sql)
        .bind(agent_id)
        .bind(block_at)
        .fetch_one(pool)
        .await;
    spoke.map(|(s,)| s).unwrap_or_else(|e| {
        tracing::warn!(agent_id = %agent_id, error = %e, "approval: user activity unreadable");
        false
    })
}

/// The block reason with the stage that decided it, so users can tell.
fn stage_labeled(judgment: cascade::Judgment) -> cascade::Judgment {
    let label = match (judgment.stage, judgment.jev_p) {
        (Some(Stage::Jev), Some(p)) => format!("Jev {p:.2}"),
        (Some(Stage::Llm), _) => "LLM judge".to_string(),
        _ => return judgment,
    };
    match judgment.decision {
        Decision::Block {
            reason,
            source: DecisionSource::Classifier,
        } => cascade::Judgment {
            decision: Decision::Block {
                reason: format!("[{label}] {reason}"),
                source: DecisionSource::Classifier,
            },
            ..judgment
        },
        decision => cascade::Judgment {
            decision,
            ..judgment
        },
    }
}

async fn judge_with(
    pool: &SqlitePool,
    agent_id: &str,
    source: &JudgeSource,
    prompt: classifier::Prompt,
) -> cascade::Judgment {
    // Without the operator's routing intent, no judge (not even Jev) is called.
    let layer = match load_second_layer(pool).await {
        Ok(layer) => layer,
        Err(e) => {
            tracing::warn!(error = %e, "approval second layer unusable; blocking unjudged");
            return cascade::Judgment {
                decision: Decision::Block {
                    reason: SECOND_LAYER_UNREADABLE.into(),
                    source: DecisionSource::FailClosed,
                },
                stage: Some(Stage::Rule),
                jev_p: None,
            };
        }
    };
    let llm = layer.enabled.then(|| source.llm(&layer.model)).flatten();
    let instructions = if source.jev.is_some() || llm.is_some() {
        instructions::load(pool).await
    } else {
        Ok(instructions::JudgeInstructions::default())
    };
    let block_at = load_jev_block_at(pool, layer.enabled).await;
    let judges = cascade::Judges {
        jev: source.jev.as_deref(),
        llm: llm.as_deref(),
        second_layer: layer.enabled,
        allow_below: load_jev_allow_below(pool).await,
        block_at,
        user_spoke: user_spoke_since_floor(pool, agent_id, block_at).await,
    };
    let instructions = instructions
        .as_ref()
        .map(instructions::JudgeInstructions::as_str)
        .map_err(|&e| e);
    stage_labeled(cascade::judge_with_instructions(&judges, prompt, instructions).await)
}

/// One audited judgment, as stored and served by the decisions API.
#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct DecisionRow {
    pub id: String,
    pub agent_id: String,
    pub tool: String,
    pub summary: String,
    pub decision: String,
    pub reason: String,
    pub source: String,
    /// Which stage settled it (`rule`, `jev`, `llm`); null when no judge was
    /// configured or the row predates stages.
    pub stage: Option<String>,
    /// Jev's block probability, when Jev scored the call.
    pub jev_p: Option<f64>,
    pub created_at: i64,
}

async fn record(
    ctx: &ApprovalCtx<'_>,
    tool: &str,
    summary: &str,
    judgment: &cascade::Judgment,
    started: i64,
) {
    // Keep the denial across delegated turns, independent of audit-log pruning.
    if ctx.parent_id.is_some() && matches!(judgment.decision, Decision::Block { .. }) {
        if let Err(error) = crate::db::note_skill_block(ctx.pool, ctx.agent_id).await {
            tracing::warn!(%error, "skill step denial not recorded");
        }
    }
    let events = Some(ctx.events);
    record_decision(
        ctx.pool,
        events,
        ctx.agent_id,
        tool,
        summary,
        judgment,
        started,
    )
    .await;
}

async fn record_decision(
    pool: &SqlitePool,
    events: Option<&broadcast::Sender<SystemEvent>>,
    agent_id: &str,
    tool: &str,
    summary: &str,
    judgment: &cascade::Judgment,
    started: i64,
) {
    let decision = &judgment.decision;
    let allowed = match judgment.stage {
        Some(Stage::Jev) => "Jev allowed",
        _ => "classifier allowed",
    };
    let (verdict, reason, source) = match decision {
        Decision::Allow => ("allow", allowed, DecisionSource::Classifier),
        Decision::Block { reason, source } => ("block", reason.as_str(), *source),
    };
    let row = DecisionRow {
        id: uuid::Uuid::new_v4().to_string(),
        agent_id: agent_id.to_string(),
        tool: tool.to_string(),
        summary: summary.to_string(),
        decision: verdict.to_string(),
        reason: reason.to_string(),
        source: source.as_str().to_string(),
        stage: judgment.stage.map(|s| s.as_str().to_string()),
        jev_p: judgment.jev_p,
        created_at: started,
    };
    let inserted = sqlx::query(
        "INSERT INTO approval_decisions \
         (id, agent_id, tool, summary, decision, reason, source, stage, jev_p, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&row.id)
    .bind(&row.agent_id)
    .bind(&row.tool)
    .bind(&row.summary)
    .bind(&row.decision)
    .bind(&row.reason)
    .bind(&row.source)
    .bind(&row.stage)
    .bind(row.jev_p)
    .bind(row.created_at)
    .execute(pool)
    .await;
    match inserted {
        Ok(done) if done.last_insert_rowid().rem_euclid(100) == 0 => {
            prune(pool, DECISIONS_RETAINED, effective_block_at(pool).await).await
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(agent_id = %agent_id, error = %e, "approval decision not recorded")
        }
    }
    if let (Decision::Block { .. }, Some(events)) = (decision, events) {
        events::emit(
            events,
            SystemEvent::ToolBlocked {
                agent_id: row.agent_id,
                tool: row.tool,
                summary: row.summary,
                reason: row.reason,
                source: row.source,
                decision_id: row.id,
                created_at: row.created_at,
            },
        );
    }
}

/// Drops old decisions but keeps each agent's latest floor row, which dates
/// its user's newer words.
async fn prune(pool: &SqlitePool, retained: i64, block_at: f64) {
    let sql = format!(
        "DELETE FROM approval_decisions WHERE rowid <= \
         (SELECT MAX(rowid) FROM approval_decisions) - ?1 \
         AND rowid NOT IN (SELECT r FROM (SELECT d.rowid AS r, MAX(d.created_at) \
           FROM approval_decisions d WHERE {APPROVAL_FLOOR} GROUP BY d.agent_id))"
    );
    let result = sqlx::query(&sql)
        .bind(retained)
        .bind(block_at)
        .execute(pool)
        .await;
    if let Err(e) = result {
        tracing::warn!(error = %e, "approval decision prune failed");
    }
}

/// Newest first.
pub async fn recent_decisions(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<DecisionRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, agent_id, tool, summary, decision, reason, source, stage, jev_p, \
         created_at FROM approval_decisions ORDER BY created_at DESC, rowid DESC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Test judge: allows a call unless its prompt mentions `needle`.
#[cfg(test)]
pub(crate) struct NeedleJudge {
    pub needle: &'static str,
    pub calls: Mutex<usize>,
}

#[cfg(test)]
impl NeedleJudge {
    pub fn source(needle: &'static str) -> (JudgeSource, std::sync::Arc<Self>) {
        let judge = std::sync::Arc::new(Self {
            needle,
            calls: Mutex::new(0),
        });
        let source = JudgeSource {
            cheap: Some(judge.clone()),
            ..JudgeSource::default()
        };
        (source, judge)
    }
}

#[cfg(test)]
impl Completer for NeedleJudge {
    fn model(&self) -> &str {
        "needle"
    }

    fn context_tokens(&self) -> usize {
        1_000_000
    }

    fn complete(
        &self,
        prompt: classifier::Prompt,
    ) -> futures::future::BoxFuture<'_, Result<String, classifier::CallError>> {
        let blocked = prompt.user.contains(self.needle);
        if !prompt.system.contains("already BLOCKED") {
            *self.calls.lock().unwrap() += 1;
        }
        let reply = match blocked {
            true => format!(
                r#"{{"allow":false,"reason":"it now touches {}"}}"#,
                self.needle
            ),
            false => r#"{"allow":true,"reason":"expected state"}"#.to_string(),
        };
        Box::pin(async move { Ok(reply) })
    }
}

#[cfg(test)]
mod tests;
