use sqlx::{SqliteConnection, SqlitePool};

pub async fn get_setting(pool: &SqlitePool, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
}

pub async fn set_setting(pool: &SqlitePool, key: &str, value: &str) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
        .bind(key)
        .bind(value)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn delete_setting(pool: &SqlitePool, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM settings WHERE key = ?")
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

/// Setting keys for the tier-model surface; centralized to prevent drift.
pub const TIER_KEY_CHEAP: &str = "tier_cheap";

pub const TIER_KEY_NORMAL: &str = "tier_normal";

pub const TIER_KEY_POWERFUL: &str = "tier_powerful";

pub const TIER_KEY_DEFAULT: &str = "default_tier";

/// Legacy global effort; now only the seed for absent per-tier effort keys.
pub const REASONING_EFFORT_KEY: &str = "default_reasoning_effort";

/// Per-tier effort keys; value is an effort keyword, `""` = not adjustable.
pub const TIER_EFFORT_KEY_CHEAP: &str = "tier_effort_cheap";

pub const TIER_EFFORT_KEY_NORMAL: &str = "tier_effort_normal";

pub const TIER_EFFORT_KEY_POWERFUL: &str = "tier_effort_powerful";

/// `(tier, model key, effort key)` in ladder order.
pub const TIER_KEYS: [(&str, &str, &str); 3] = [
    ("cheap", TIER_KEY_CHEAP, TIER_EFFORT_KEY_CHEAP),
    ("normal", TIER_KEY_NORMAL, TIER_EFFORT_KEY_NORMAL),
    ("powerful", TIER_KEY_POWERFUL, TIER_EFFORT_KEY_POWERFUL),
];

/// Write every `(key, value)` pair in one transaction: all or nothing.
pub async fn set_settings_atomic(
    pool: &SqlitePool,
    pairs: &[(&str, &str)],
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    write_settings(&mut tx, pairs).await?;
    tx.commit().await
}

pub(crate) async fn write_settings(
    conn: &mut SqliteConnection,
    pairs: &[(&str, &str)],
) -> Result<(), sqlx::Error> {
    for (key, value) in pairs {
        sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
            .bind(key)
            .bind(value)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Boot migration: materialize each absent per-tier effort key from the
/// legacy global default, normalized against the tier's model (middle rule
/// when unsupported). Present keys are never touched, so reruns are no-ops.
pub async fn seed_tier_efforts(
    pool: &SqlitePool,
    config: &crate::config::Config,
    discovered: &crate::model_discovery::DiscoveredModels,
    custom: &crate::config::ModelOverridesMap,
) -> Result<(), sqlx::Error> {
    let tiers = get_tier_settings(pool, config, discovered, custom).await?;
    let mut pairs = Vec::new();
    for (tier, _, effort_key) in TIER_KEYS {
        if get_setting(pool, effort_key).await?.is_none() {
            let effort = tiers
                .efforts
                .get(tier)
                .cloned()
                .flatten()
                .unwrap_or_default();
            pairs.push((effort_key, effort));
        }
    }
    let pairs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    set_settings_atomic(pool, &pairs).await
}

/// Settings key for the user-selected web-search provider ("tavily"/"exa").
pub const WEB_SEARCH_PROVIDER_KEY: &str = "web_search_provider";

/// Settings key for the dispatcher concurrency cap override.
pub const DISPATCHER_CAP_KEY: &str = "dispatcher_max_concurrent";

/// Stored dispatcher cap, or the `saturn.toml [dispatcher]` value when
/// absent or not a positive integer (WARN + fallback, never a hard error).
pub async fn get_dispatcher_cap(
    pool: &SqlitePool,
    config: &crate::config::Config,
) -> Result<usize, sqlx::Error> {
    let fallback = config.dispatcher.max_concurrent;
    match get_setting(pool, DISPATCHER_CAP_KEY).await? {
        Some(v) => match v.parse::<usize>() {
            Ok(n) if n >= 1 => Ok(n),
            _ => {
                tracing::warn!(
                    "Stored {} = '{}' is not a positive integer; falling back to config value {}",
                    DISPATCHER_CAP_KEY,
                    v,
                    fallback
                );
                Ok(fallback)
            }
        },
        None => Ok(fallback),
    }
}

/// Settings key for the per-model context-override map (one JSON blob).
pub const MODEL_CONTEXT_KEY: &str = "model_context_overrides";

/// Per-model context overrides from `settings`; a missing or unparseable
/// blob degrades to no overrides (WARN) rather than blocking startup.
pub async fn get_model_context_overrides(
    pool: &SqlitePool,
) -> Result<crate::config::ModelContextOverrides, sqlx::Error> {
    match get_setting(pool, MODEL_CONTEXT_KEY).await? {
        Some(json) => match serde_json::from_str(&json) {
            Ok(map) => Ok(map),
            Err(e) => {
                tracing::warn!(
                    "Stored {} is not valid JSON ({}); ignoring all per-model context overrides",
                    MODEL_CONTEXT_KEY,
                    e
                );
                Ok(Default::default())
            }
        },
        None => Ok(Default::default()),
    }
}

/// Strict variant for the settings write path: a corrupt stored blob errors
/// instead of degrading, so a write can't silently rebuild the map from empty.
pub async fn get_model_context_overrides_strict(
    pool: &SqlitePool,
) -> Result<crate::config::ModelContextOverrides, sqlx::Error> {
    match get_setting(pool, MODEL_CONTEXT_KEY).await? {
        Some(json) => serde_json::from_str(&json)
            .map_err(|e| sqlx::Error::Protocol(format!("corrupt {}: {}", MODEL_CONTEXT_KEY, e))),
        None => Ok(Default::default()),
    }
}

pub async fn set_model_context_overrides(
    pool: &SqlitePool,
    overrides: &crate::config::ModelContextOverrides,
) -> Result<(), sqlx::Error> {
    let json = serde_json::to_string(overrides)
        .map_err(|e| sqlx::Error::Protocol(format!("model context serialization: {}", e)))?;
    set_setting(pool, MODEL_CONTEXT_KEY, &json).await
}

/// Settings key for the discovered-models blob (one JSON array).
pub const DISCOVERED_MODELS_KEY: &str = "discovered_models";

/// Discovered models from `settings`; a missing or unparseable blob degrades
/// to an empty set (WARN) — the next successful refresh rebuilds it.
pub async fn get_discovered_models(
    pool: &SqlitePool,
) -> Result<crate::model_discovery::DiscoveredModels, sqlx::Error> {
    match get_setting(pool, DISCOVERED_MODELS_KEY).await? {
        Some(json) => match serde_json::from_str(&json) {
            Ok(models) => Ok(models),
            Err(e) => {
                tracing::warn!(
                    "Stored {} is not valid JSON ({}); ignoring discovered models",
                    DISCOVERED_MODELS_KEY,
                    e
                );
                Ok(Default::default())
            }
        },
        None => Ok(Default::default()),
    }
}

pub async fn set_discovered_models(
    pool: &SqlitePool,
    models: &crate::model_discovery::DiscoveredModels,
) -> Result<(), sqlx::Error> {
    let json = serde_json::to_string(models)
        .map_err(|e| sqlx::Error::Protocol(format!("discovered models serialization: {}", e)))?;
    set_setting(pool, DISCOVERED_MODELS_KEY, &json).await
}

/// Built-in discovery bookkeeping, keyed by provider slot.
pub const DISCOVERY_META_KEY: &str = "discovery_meta";

/// Ids a user unchecked per built-in provider; `GET /models` omits them.
pub const HIDDEN_MODELS_KEY: &str = "hidden_models";

/// Per-custom-provider discovery bookkeeping (`<prefix><provider id>`).
pub const CUSTOM_DISCOVERY_PREFIX: &str = "custom_discovery:";

/// Unparseable blobs degrade to empty (WARN), like the discovered set.
async fn get_json<T: serde::de::DeserializeOwned + Default>(
    pool: &SqlitePool,
    key: &str,
) -> Result<T, sqlx::Error> {
    let Some(json) = get_setting(pool, key).await? else {
        return Ok(T::default());
    };
    Ok(serde_json::from_str(&json).unwrap_or_else(|e| {
        tracing::warn!("Stored {key} is not valid JSON ({e}); ignoring it");
        T::default()
    }))
}

async fn set_json<T: serde::Serialize>(
    pool: &SqlitePool,
    key: &str,
    value: &T,
) -> Result<(), sqlx::Error> {
    let json = serde_json::to_string(value)
        .map_err(|e| sqlx::Error::Protocol(format!("{key} serialization: {e}")))?;
    set_setting(pool, key, &json).await
}

pub type DiscoveryMetaMap =
    std::collections::BTreeMap<String, crate::model_discovery::DiscoveryMeta>;

pub async fn get_discovery_meta(pool: &SqlitePool) -> Result<DiscoveryMetaMap, sqlx::Error> {
    get_json(pool, DISCOVERY_META_KEY).await
}

pub async fn set_discovery_meta(
    pool: &SqlitePool,
    meta: &DiscoveryMetaMap,
) -> Result<(), sqlx::Error> {
    set_json(pool, DISCOVERY_META_KEY, meta).await
}

pub type HiddenModels = std::collections::BTreeMap<String, Vec<String>>;

pub async fn get_hidden_models(pool: &SqlitePool) -> Result<HiddenModels, sqlx::Error> {
    get_json(pool, HIDDEN_MODELS_KEY).await
}

pub async fn set_hidden_models(
    pool: &SqlitePool,
    hidden: &HiddenModels,
) -> Result<(), sqlx::Error> {
    set_json(pool, HIDDEN_MODELS_KEY, hidden).await
}

/// Per-model input-modality overrides, keyed by resolved genai name.
pub const MODALITY_OVERRIDES_KEY: &str = "model_input_overrides";

pub type ModalityOverrides =
    std::collections::BTreeMap<String, crate::media_capabilities::Modalities>;

pub async fn get_modality_overrides(pool: &SqlitePool) -> Result<ModalityOverrides, sqlx::Error> {
    get_json(pool, MODALITY_OVERRIDES_KEY).await
}

/// Stores `value` for `model`; an all-automatic value removes the entry.
pub async fn set_modality_override(
    pool: &SqlitePool,
    model: &str,
    value: crate::media_capabilities::Modalities,
) -> Result<(), sqlx::Error> {
    static WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _serialized = WRITE.lock().await;
    let mut all = get_modality_overrides(pool).await?;
    if value.is_unset() {
        all.remove(model);
    } else {
        all.insert(model.to_string(), value);
    }
    set_json(pool, MODALITY_OVERRIDES_KEY, &all).await
}

pub async fn get_custom_discovery(
    pool: &SqlitePool,
    provider_id: &str,
) -> Result<Option<crate::model_discovery::DiscoveryMeta>, sqlx::Error> {
    let key = format!("{CUSTOM_DISCOVERY_PREFIX}{provider_id}");
    Ok(get_setting(pool, &key)
        .await?
        .and_then(|json| serde_json::from_str(&json).ok()))
}

pub async fn set_custom_discovery(
    pool: &SqlitePool,
    provider_id: &str,
    meta: &crate::model_discovery::DiscoveryMeta,
) -> Result<(), sqlx::Error> {
    set_json(
        pool,
        &format!("{CUSTOM_DISCOVERY_PREFIX}{provider_id}"),
        meta,
    )
    .await
}

pub async fn delete_custom_discovery(
    pool: &SqlitePool,
    provider_id: &str,
) -> Result<(), sqlx::Error> {
    delete_setting(pool, &format!("{CUSTOM_DISCOVERY_PREFIX}{provider_id}")).await
}

pub const CLAUDE_LOGIN_LIMITS_KEY: &str = "claude_login_model_limits";

/// managed limits plus the shared catalog they were fetched for.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClaudeLoginLimits {
    /// Sorted managed model ids at fetch time; a different shared catalog
    /// means this canvas must refetch.
    #[serde(default)]
    pub catalog: Vec<String>,
    /// `claude_auth` generation at fetch time: another canvas's login or
    /// refresh (even with the same ids) rewrites it, so this canvas refetches.
    #[serde(default)]
    pub generation: String,
    /// Bare model id → reported limits; only ids in `catalog`.
    #[serde(default)]
    pub limits: std::collections::BTreeMap<String, crate::config::ModelLimits>,
}

/// Tier overrides from `settings`, per-key fallback to `saturn.toml [tiers]`
/// on miss or when a stored alias no longer resolves (WARN + fallback).
/// `discovered` extends validity so a tier pinned to a discovered model
/// survives restart instead of silently reverting.
pub async fn get_tier_settings(
    pool: &SqlitePool,
    config: &crate::config::Config,
    discovered: &crate::model_discovery::DiscoveredModels,
    custom: &crate::config::ModelOverridesMap,
) -> Result<crate::config::ResolvedTiers, sqlx::Error> {
    // A withheld model is absent from `custom` but still registered; keeping
    // its alias means a transient sign-in outage doesn't silently rewrite the
    // tier the user chose.
    let registered: std::collections::HashSet<String> = super::all_custom_model_names(pool)
        .await?
        .into_iter()
        .collect();
    let cheap = resolve_or_fallback(
        pool,
        TIER_KEY_CHEAP,
        &config.tiers.cheap,
        config,
        discovered,
        custom,
        &registered,
    )
    .await?;
    let normal = resolve_or_fallback(
        pool,
        TIER_KEY_NORMAL,
        &config.tiers.normal,
        config,
        discovered,
        custom,
        &registered,
    )
    .await?;
    let powerful = resolve_or_fallback(
        pool,
        TIER_KEY_POWERFUL,
        &config.tiers.powerful,
        config,
        discovered,
        custom,
        &registered,
    )
    .await?;
    let default_tier = match get_setting(pool, TIER_KEY_DEFAULT).await? {
        Some(v) if matches!(v.as_str(), "cheap" | "normal" | "powerful") => v,
        Some(other) => {
            tracing::warn!(
                "Stored default_tier '{}' is not one of cheap/normal/powerful; falling back to saturn.toml default '{}'",
                other,
                config.dispatcher.default_model
            );
            config.dispatcher.default_model.clone()
        }
        None => config.dispatcher.default_model.clone(),
    };

    let reasoning_effort = match get_setting(pool, REASONING_EFFORT_KEY).await? {
        Some(v) if crate::config::is_valid_reasoning_effort(&v) => v,
        Some(other) => {
            tracing::warn!(
                "Stored default_reasoning_effort '{}' is not one of off/low/medium/high/xhigh/max; falling back to saturn.toml default '{}'",
                other,
                config.tiers.default_reasoning_effort
            );
            config.tiers.default_reasoning_effort.clone()
        }
        None => config.tiers.default_reasoning_effort.clone(),
    };

    let mut stored_efforts: [Option<String>; 3] = Default::default();
    for (slot, (_, _, key)) in stored_efforts.iter_mut().zip(TIER_KEYS) {
        *slot = get_setting(pool, key).await?;
    }
    let [c, n, p] = &stored_efforts;

    crate::config::build_resolved_tiers(
        config,
        &cheap,
        &normal,
        &powerful,
        &default_tier,
        [c.as_deref(), n.as_deref(), p.as_deref()],
        &reasoning_effort,
        discovered,
    )
    .map_err(|msg| {
        // Only fails on invalid default_tier, validated above → logic error.
        sqlx::Error::Protocol(format!("tier resolution: {}", msg))
    })
}

/// Stored alias for `key`, or `config_default` when absent/unresolvable
/// (WARN on stale stored values so operators can spot them).
async fn resolve_or_fallback(
    pool: &SqlitePool,
    key: &str,
    config_default: &str,
    config: &crate::config::Config,
    discovered: &crate::model_discovery::DiscoveredModels,
    custom: &crate::config::ModelOverridesMap,
    registered: &std::collections::HashSet<String>,
) -> Result<String, sqlx::Error> {
    let stored = get_setting(pool, key).await?;
    let alias = match stored {
        Some(value)
            if config.is_valid_model_value(&value)
                || custom.contains_key(&value)
                || registered.contains(&value)
                || crate::model_discovery::find_discovered(discovered, &value).is_some() =>
        {
            value
        }
        Some(stale) => {
            tracing::warn!(
                "Stored {} = '{}' does not resolve against current models map; falling back to saturn.toml default '{}'",
                key,
                stale,
                config_default
            );
            config_default.to_string()
        }
        None => config_default.to_string(),
    };
    Ok(alias)
}

/// Built-in discovery bookkeeping and the user's input overrides in one read.
pub async fn get_media_settings(
    pool: &SqlitePool,
) -> Result<(DiscoveryMetaMap, ModalityOverrides), sqlx::Error> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM settings WHERE key IN (?, ?)")
            .bind(DISCOVERY_META_KEY)
            .bind(MODALITY_OVERRIDES_KEY)
            .fetch_all(pool)
            .await?;
    let mut meta = DiscoveryMetaMap::default();
    let mut overrides = ModalityOverrides::default();
    for (key, json) in rows {
        let parsed = if key == DISCOVERY_META_KEY {
            serde_json::from_str(&json).map(|value| meta = value)
        } else {
            serde_json::from_str(&json).map(|value| overrides = value)
        };
        if let Err(e) = parsed {
            tracing::warn!("Stored {key} is not valid JSON ({e}); ignoring it");
        }
    }
    Ok((meta, overrides))
}
