use sqlx::SqlitePool;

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

pub const REASONING_EFFORT_KEY: &str = "default_reasoning_effort";

/// Tier overrides from `settings`, per-key fallback to `saturn.toml [tiers]`
/// on miss or when a stored alias no longer resolves (WARN + fallback).
pub async fn get_tier_settings(
    pool: &SqlitePool,
    config: &crate::config::Config,
) -> Result<crate::config::ResolvedTiers, sqlx::Error> {
    let cheap = resolve_or_fallback(pool, TIER_KEY_CHEAP, &config.tiers.cheap, config).await?;
    let normal = resolve_or_fallback(pool, TIER_KEY_NORMAL, &config.tiers.normal, config).await?;
    let powerful =
        resolve_or_fallback(pool, TIER_KEY_POWERFUL, &config.tiers.powerful, config).await?;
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
                "Stored default_reasoning_effort '{}' is not one of off/low/medium/high; falling back to saturn.toml default '{}'",
                other,
                config.tiers.default_reasoning_effort
            );
            config.tiers.default_reasoning_effort.clone()
        }
        None => config.tiers.default_reasoning_effort.clone(),
    };

    crate::config::build_resolved_tiers(
        config,
        &cheap,
        &normal,
        &powerful,
        &default_tier,
        &reasoning_effort,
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
) -> Result<String, sqlx::Error> {
    let stored = get_setting(pool, key).await?;
    let alias = match stored {
        Some(value) if config.is_valid_model_value(&value) => value,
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
