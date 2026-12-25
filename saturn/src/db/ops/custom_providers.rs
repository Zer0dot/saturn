use crate::config::{Config, ModelOverridesMap};
use crate::credentials::{decrypt, encrypt, CredentialKey};
use crate::db::models::*;
use crate::model_discovery::{DiscoveredModel, DiscoveredModels, DiscoveryMeta};
use genai::adapter::AdapterKind;
use sqlx::{SqliteConnection, SqlitePool};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use tracing::warn;

use super::{
    get_setting, new_id, now, write_settings, ModalityOverrides, CUSTOM_DISCOVERY_PREFIX,
    DISCOVERED_MODELS_KEY, MODALITY_OVERRIDES_KEY,
};

/// Inserts a custom provider; encrypts `api_key`. Returns the new id.
pub async fn insert_custom_provider(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: Option<&str>,
) -> Result<String, sqlx::Error> {
    let id = new_id();
    let encrypted: Option<Vec<u8>> = api_key.map(|k| encrypt(credential_key, k));
    sqlx::query(
        "INSERT INTO custom_providers (id, display_name, base_url, wire_protocol, encrypted_key, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(display_name)
    .bind(base_url)
    .bind(wire_protocol)
    .bind(encrypted)
    .bind(now())
    .execute(pool)
    .await?;
    Ok(id)
}

/// Storage update; API writers use `update_custom_provider_checked`. Keeps the
/// key unless one is supplied; a changed protocol unpins the renamed models.
pub async fn update_custom_provider(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    id: &str,
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let updated = update_custom_provider_on(
        &mut tx,
        credential_key,
        id,
        display_name,
        base_url,
        wire_protocol,
        api_key,
    )
    .await?;
    tx.commit().await?;
    Ok(updated)
}

async fn update_custom_provider_on(
    conn: &mut SqliteConnection,
    credential_key: &CredentialKey,
    id: &str,
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let renamed: Option<String> =
        sqlx::query_scalar("SELECT wire_protocol FROM custom_providers WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .filter(|old: &String| old != wire_protocol);
    if renamed.is_some() {
        let stale = provider_model_names(conn, id).await?;
        unpin_models(conn, &stale).await?;
    }

    let result = sqlx::query(
        "UPDATE custom_providers SET display_name = ?, base_url = ?, wire_protocol = ?, \
         encrypted_key = COALESCE(?, encrypted_key) WHERE id = ?",
    )
    .bind(display_name)
    .bind(base_url)
    .bind(wire_protocol)
    .bind(api_key.map(|key| encrypt(credential_key, key)))
    .bind(id)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Fetch one custom provider (non-secret columns).
pub async fn get_custom_provider(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<CustomProvider>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, display_name, base_url, wire_protocol, created_at, managed_by \
         FROM custom_providers WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// List providers with a `has_key` flag; key bytes stay in the DB layer.
pub async fn list_custom_providers_with_key_status(
    pool: &SqlitePool,
) -> Result<Vec<(CustomProvider, bool)>, sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct Row {
        #[sqlx(flatten)]
        provider: CustomProvider,
        has_key: bool,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, display_name, base_url, wire_protocol, created_at, managed_by, \
         (encrypted_key IS NOT NULL) AS has_key FROM custom_providers ORDER BY created_at",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.provider, r.has_key)).collect())
}

/// Unchecked storage insert; API writers use `insert_custom_model_checked`.
pub async fn insert_custom_model(
    pool: &SqlitePool,
    provider_id: &str,
    model_id: &str,
    display_label: &str,
    tier_hint: Option<&str>,
) -> Result<String, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    insert_custom_model_on(&mut conn, provider_id, model_id, display_label, tier_hint).await
}

async fn insert_custom_model_on(
    conn: &mut SqliteConnection,
    provider_id: &str,
    model_id: &str,
    display_label: &str,
    tier_hint: Option<&str>,
) -> Result<String, sqlx::Error> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO custom_models (id, provider_id, model_id, display_label, tier_hint, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(provider_id)
    .bind(model_id)
    .bind(display_label)
    .bind(tier_hint)
    .bind(now())
    .execute(conn)
    .await?;
    Ok(id)
}

/// Delete one custom model, unpinning anything that named it.
pub async fn delete_custom_model(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    // IMMEDIATE: reads then writes — see save_managed_provider_login.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let name: Option<String> = sqlx::query_scalar(
        "SELECT p.wire_protocol || '::' || m.model_id FROM custom_models m \
         JOIN custom_providers p ON m.provider_id = p.id WHERE m.id = ?",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(name) = name {
        unpin_models(&mut tx, &[name]).await?;
    }
    let result = sqlx::query("DELETE FROM custom_models WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

/// List models under a provider.
pub async fn list_custom_models(
    pool: &SqlitePool,
    provider_id: &str,
) -> Result<Vec<CustomModel>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, provider_id, model_id, display_label, tier_hint, created_at \
         FROM custom_models WHERE provider_id = ? ORDER BY created_at",
    )
    .bind(provider_id)
    .fetch_all(pool)
    .await
}

/// `(<wire_protocol>::<model_id>, ModelOverride)` pairs for the override map.
/// Keyless, withheld-managed and retired names are explicit denies.
pub async fn list_custom_model_overrides(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    include_codex: bool,
) -> Result<Vec<(String, crate::config::ModelOverride)>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    custom_model_overrides_on(&mut conn, credential_key, include_codex).await
}

async fn custom_model_overrides_on(
    conn: &mut SqliteConnection,
    credential_key: &CredentialKey,
    include_codex: bool,
) -> Result<Vec<(String, crate::config::ModelOverride)>, sqlx::Error> {
    // Same order as discovery: the first claimant wins a shared name.
    // An omitted name would fall back to the adapter's BYOK key (misbilling).
    #[derive(sqlx::FromRow)]
    struct Row {
        provider_id: String,
        wire_protocol: String,
        base_url: String,
        encrypted_key: Option<Vec<u8>>,
        model_id: String,
        managed_by: Option<String>,
        account_id: Option<String>,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT p.id AS provider_id, p.wire_protocol, p.base_url, p.encrypted_key, m.model_id, p.managed_by, \
         (SELECT account_id FROM codex_auth WHERE p.managed_by = 'codex') AS account_id \
         FROM custom_models m JOIN custom_providers p ON m.provider_id = p.id \
         WHERE NOT EXISTS (SELECT 1 FROM retired_model_names r WHERE r.name = p.wire_protocol || '::' || m.model_id) \
         ORDER BY p.created_at, p.rowid, m.created_at, m.rowid",
    )
    .fetch_all(&mut *conn)
    .await?;

    let mut discoveries = std::collections::HashMap::new();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Row {
            provider_id,
            wire_protocol,
            base_url,
            encrypted_key,
            model_id,
            managed_by,
            account_id,
        } = row;
        if managed_by
            .as_deref()
            .is_some_and(|owner| owner != "codex" || !include_codex)
        {
            out.push((
                format!("{}::{}", wire_protocol, model_id),
                crate::config::ModelOverride {
                    deny: true,
                    ..Default::default()
                },
            ));
            continue;
        }
        let resolved_key = encrypted_key.and_then(|blob| match decrypt(credential_key, &blob) {
            Ok(key) if !key.trim().is_empty() => Some(key),
            _ => {
                warn!(model_id = %model_id, "custom provider key is unusable; denying model");
                None
            }
        });
        let deny = resolved_key.is_none();
        if !discoveries.contains_key(&provider_id) {
            let key = format!("{CUSTOM_DISCOVERY_PREFIX}{provider_id}");
            let meta: Option<DiscoveryMeta> = json_setting(conn, &key).await?;
            discoveries.insert(provider_id.clone(), meta);
        }
        let current_base = crate::config::normalize_base_url(&base_url);
        let input_modalities = discoveries[&provider_id]
            .as_ref()
            // Only OpenAI-protocol listings report modalities.
            .filter(|_| matches!(wire_protocol.as_str(), "openai" | "openai_resp"))
            .filter(|meta| meta.base_url.as_deref() == Some(current_base.as_str()))
            .and_then(|meta| meta.input_modalities.get(&model_id))
            .copied()
            .unwrap_or_default();
        out.push((
            format!("{}::{}", wire_protocol, model_id),
            crate::config::ModelOverride {
                endpoint: Some(current_base),
                resolved_key,
                deny,
                input_modalities,
                account_id,
                ..Default::default()
            },
        ));
    }
    // No credential, endpoint, or discovery entry survives retirement.
    let retired: Vec<String> = sqlx::query_scalar("SELECT name FROM retired_model_names")
        .fetch_all(&mut *conn)
        .await?;
    out.extend(retired.into_iter().map(refusal));
    Ok(out)
}

fn refusal(name: String) -> (String, crate::config::ModelOverride) {
    let refused = crate::config::ModelOverride {
        deny: true,
        retired: true,
        ..Default::default()
    };
    (name, refused)
}

/// A JSON setting on the caller's connection; an unreadable one is unset.
async fn json_setting<T: serde::de::DeserializeOwned>(
    conn: &mut SqliteConnection,
    key: &str,
) -> Result<Option<T>, sqlx::Error> {
    let raw = get_setting(conn, key).await?;
    Ok(raw.and_then(|raw| serde_json::from_str(&raw).ok()))
}

const PROVIDER_MODELS_KEY: &str = "provider_model_names";

/// Who serves each `<wire>::<model>` name, as this canvas last published it.
#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct ProviderModels {
    /// Name to provider id.
    owned: BTreeMap<String, String>,
    /// Names no provider serves any more; the wire's own API key would.
    refused: BTreeSet<String>,
}

/// What a provider change did to this canvas's pins. Turns that started on
/// the old ones must be interrupted.
#[derive(Default)]
pub struct SettledPins {
    /// Still dispatch, but on another account than before.
    pub rerouted: HashSet<String>,
    /// Id and title of the live agents pinned to a name a provider just took.
    pub repinned: BTreeMap<String, String>,
    /// Whether the second approval judge was on a rerouted name.
    pub judge_repinned: bool,
    /// Lost their provider; pins were cleared.
    pub released: HashSet<String>,
    /// Whether any provider gained or lost a model.
    pub changed: bool,
}

/// Moves this canvas's pins off every name that changed hands, so that no pin
/// changes the account it bills, and returns the override map to publish.
pub async fn settle_model_overrides(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    config: &Config,
) -> Result<(ModelOverridesMap, SettledPins), sqlx::Error> {
    // One write transaction: the map must describe the owners the pins saw.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let (settled, refused) = settle_pins(&mut tx, config).await?;
    let codex = config.selfhost.codex_oauth;
    let mut custom = custom_model_overrides_on(&mut tx, credential_key, codex).await?;
    tx.commit().await?;
    custom.extend(refused.into_iter().map(refusal));
    let mut overrides = crate::config::build_models_overrides(&config.merged_models());
    crate::config::overlay_custom_models(&mut overrides, custom);
    Ok((overrides, settled))
}

/// Returns the settled pins and every name this canvas must refuse.
async fn settle_pins(
    conn: &mut SqliteConnection,
    config: &Config,
) -> Result<(SettledPins, BTreeSet<String>), sqlx::Error> {
    // Newest first: the oldest provider keeps a name that two of them claim.
    let owned: BTreeMap<String, String> = sqlx::query_as(
        "SELECT p.wire_protocol || '::' || m.model_id, p.id FROM custom_models m \
         JOIN custom_providers p ON m.provider_id = p.id ORDER BY p.created_at DESC, p.rowid DESC",
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let stored: Option<ProviderModels> = json_setting(conn, PROVIDER_MODELS_KEY).await?;
    // A first load cannot tell which account the existing pins meant.
    let known = stored.clone().unwrap_or_else(|| ProviderModels {
        owned: owned.clone(),
        ..Default::default()
    });
    let mut settled = SettledPins {
        changed: owned != known.owned,
        ..Default::default()
    };

    for name in owned.keys() {
        // A bare OpenAI id may also be pinned as `openai_resp::<id>`.
        let Some(id) = name.strip_prefix("openai_resp::") else {
            continue;
        };
        if known.owned.contains_key(name)
            || known.refused.contains(name)
            || config.genai_name_is_reserved(name)
        {
            continue;
        }
        let agents: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, title FROM agents WHERE status != 'terminated' \
             AND ? IN (model, skill_scout_model, tool_scout_model, approval_scout_model)",
        )
        .bind(name)
        .fetch_all(&mut *conn)
        .await?;
        settled.repinned.extend(agents);
        let key_name = Some(crate::config::openai_key_name(id));
        let key_name = key_name.filter(|name| !owned.contains_key(name));
        move_pins(conn, name, key_name.as_deref()).await?;
        if let Some(key_name) = &key_name {
            move_modality_override(conn, name, key_name).await?;
        }
        settled.judge_repinned |= move_judge(conn, name, key_name.as_deref()).await?;
        settled.rerouted.insert(name.clone());
    }

    let released: Vec<String> = known
        .owned
        .iter()
        .filter(|(name, provider)| owned.get(*name) != Some(*provider))
        .map(|(name, _)| name.clone())
        .filter(|name| !config.genai_name_is_reserved(name))
        .collect();
    unpin_models(conn, &released).await?;
    let discovered: DiscoveredModels = json_setting(conn, DISCOVERED_MODELS_KEY)
        .await?
        .unwrap_or_default();
    let mut refused = known.refused;
    refused.extend(released.iter().cloned());
    let (refused, rerouted): (BTreeSet<_>, BTreeSet<_>) = refused.into_iter().partition(|name| {
        !owned.contains_key(name)
            && !is_key_catalog_name(name, &discovered)
            && !config.genai_name_is_reserved(name)
    });
    for name in &rerouted {
        settled.judge_repinned |= move_judge(conn, name, None).await?;
    }
    settled.rerouted.extend(rerouted);
    settled.released.extend(released);

    let next = ProviderModels { owned, refused };
    if stored.as_ref() != Some(&next) {
        let raw = serde_json::to_string(&next).expect("maps of strings serialize");
        write_settings(conn, &[(PROVIDER_MODELS_KEY, &raw)]).await?;
    }
    Ok((settled, next.refused))
}

/// Whether the API key's own catalog uses this exact name.
fn is_key_catalog_name(name: &str, discovered: &[DiscoveredModel]) -> bool {
    match name.split_once("::") {
        Some(("gemini", _)) => true,
        Some(("openai", id)) => {
            matches!(AdapterKind::from_model(id), Ok(AdapterKind::OpenAI))
                || discovered.iter().any(|m| m.id == name)
        }
        _ => false,
    }
}

async fn move_modality_override(
    conn: &mut SqliteConnection,
    from: &str,
    to: &str,
) -> Result<(), sqlx::Error> {
    let stored: Option<ModalityOverrides> = json_setting(conn, MODALITY_OVERRIDES_KEY).await?;
    let mut all = stored.unwrap_or_default();
    let Some(value) = all.remove(from) else {
        return Ok(());
    };
    all.entry(to.to_string()).or_insert(value);
    let raw = serde_json::to_string(&all).expect("modality overrides serialize");
    write_settings(conn, &[(MODALITY_OVERRIDES_KEY, &raw)]).await
}

fn require_codex(owner: &str) -> Result<(), sqlx::Error> {
    if owner != "codex" {
        return Err(sqlx::Error::Protocol(
            "unsupported managed provider owner".into(),
        ));
    }
    Ok(())
}

/// Decrypt the access token for the provider owned by `managed_by`.
/// Returns `None` when the row or usable credential is absent.
pub async fn get_managed_provider_access_token(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    managed_by: &str,
) -> Result<Option<String>, sqlx::Error> {
    require_codex(managed_by)?;
    let blob: Option<Option<Vec<u8>>> =
        sqlx::query_scalar("SELECT encrypted_key FROM custom_providers WHERE managed_by = ?")
            .bind(managed_by)
            .fetch_optional(pool)
            .await?;
    let Some(Some(blob)) = blob else {
        return Ok(None);
    };
    match decrypt(credential_key, &blob) {
        Ok(token) => Ok(Some(token)),
        Err(_) => {
            tracing::warn!("managed provider access token failed to decrypt");
            Ok(None)
        }
    }
}

/// One custom model as `GET /models` needs it, grouped by stable `provider_id`.
#[derive(sqlx::FromRow)]
pub struct CustomModelDiscovery {
    pub provider_id: String,
    pub group: String,
    pub has_key: bool,
    pub genai_name: String,
    pub label: String,
    pub tier_hint: Option<String>,
}

/// Custom models for `GET /models`; rowid breaks second-precision ties for
/// tier heal. `include_codex` must match `list_custom_model_overrides`.
pub async fn list_custom_models_for_discovery(
    pool: &SqlitePool,
    include_codex: bool,
) -> Result<Vec<CustomModelDiscovery>, sqlx::Error> {
    sqlx::query_as(
        "SELECT p.id AS provider_id, p.display_name AS \"group\", (p.encrypted_key IS NOT NULL) AS has_key, \
         p.wire_protocol || '::' || m.model_id AS genai_name, \
         m.display_label || iif(p.managed_by IS NULL, '', ' (Codex)') AS label, m.tier_hint \
         FROM custom_models m JOIN custom_providers p ON m.provider_id = p.id \
         WHERE (p.managed_by IS NULL OR (p.managed_by = 'codex' AND ?)) \
         AND NOT EXISTS (SELECT 1 FROM retired_model_names r WHERE r.name = p.wire_protocol || '::' || m.model_id) \
         ORDER BY p.created_at, p.rowid, m.created_at, m.rowid",
    )
    .bind(include_codex)
    .fetch_all(pool)
    .await
}

/// Provider a model belongs to; `None` when the model id is unknown.
pub async fn get_custom_model_provider_id(
    pool: &SqlitePool,
    model_row_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT provider_id FROM custom_models WHERE id = ?")
        .bind(model_row_id)
        .fetch_optional(pool)
        .await
}

/// Owner tag of a provider row; `None` for user-registered providers.
pub async fn get_custom_provider_managed_by(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let row: Option<Option<String>> =
        sqlx::query_scalar("SELECT managed_by FROM custom_providers WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(row.flatten())
}

/// Why `save_managed_provider_login` failed; nothing was written either way.
#[derive(Debug, thiserror::Error)]
pub enum SaveLoginError {
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    /// Collision filtering emptied a non-empty refreshed catalog.
    #[error(
        "every refreshed model slug is already claimed by another provider; the stored catalog was kept"
    )]
    CatalogCollisionExhausted,
}

/// Upsert the `managed_by` provider row and its refresh credential in one
/// transaction; returns the provider id. `models: Some` replaces the catalog,
/// `None` keeps it. Without `create_if_missing`, a missing row returns `None`.
#[allow(clippy::too_many_arguments)]
pub async fn save_managed_provider_login(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    managed_by: &str,
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: &str,
    models: Option<&[String]>,
    create_if_missing: bool,
    refresh: CodexRefresh<'_>,
) -> Result<Option<String>, SaveLoginError> {
    require_codex(managed_by)?;
    let encrypted = encrypt(credential_key, api_key);
    let encrypted_refresh = encrypt(credential_key, refresh.token);
    // A deferred read-then-write fails with SQLITE_BUSY_SNAPSHOT, unretried.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

    let existing: Option<String> =
        sqlx::query_scalar("SELECT id FROM custom_providers WHERE managed_by = ?")
            .bind(managed_by)
            .fetch_optional(&mut *tx)
            .await?;

    // A refresh after a logout must not resurrect the row; drop its credential.
    // Gate on create_if_missing, never models: refreshes carry catalogs too.
    if existing.is_none() && !create_if_missing {
        sqlx::query("DELETE FROM codex_auth")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(None);
    }

    // A refresh superseded by a re-login carries the old account's tokens.
    if let Some(expected) = refresh.expect_generation {
        let current: Option<String> =
            sqlx::query_scalar("SELECT generation FROM codex_auth WHERE id = 1")
                .fetch_optional(&mut *tx)
                .await?;
        if current.as_deref() != Some(expected) {
            tracing::warn!("managed provider refresh superseded by a newer sign-in; discarding it");
            return Ok(None);
        }
    }

    let id = match existing {
        Some(id) => {
            sqlx::query(
                "UPDATE custom_providers SET display_name = ?, base_url = ?, wire_protocol = ?, \
                 encrypted_key = ? WHERE id = ?",
            )
            .bind(display_name)
            .bind(base_url)
            .bind(wire_protocol)
            .bind(&encrypted)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            id
        }
        None => {
            let id = new_id();
            sqlx::query(
                "INSERT INTO custom_providers (id, display_name, base_url, wire_protocol, \
                 encrypted_key, created_at, managed_by) VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(display_name)
            .bind(base_url)
            .bind(wire_protocol)
            .bind(&encrypted)
            .bind(now())
            .bind(managed_by)
            .execute(&mut *tx)
            .await?;
            id
        }
    };

    if let Some(models) = models {
        // First registration wins a slug another provider already mints.
        let mut models = models.to_vec();
        let taken: Vec<String> = sqlx::query_scalar(
            "SELECT m.model_id FROM custom_models m JOIN custom_providers p ON m.provider_id = p.id \
             WHERE p.id != ? AND p.wire_protocol = ?",
        )
        .bind(&id)
        .bind(wire_protocol)
        .fetch_all(&mut *tx)
        .await?;
        let before = models.len();
        models.retain(|m| !taken.contains(m));
        if models.len() < before {
            tracing::warn!(
                "skipping {} model(s) another provider already registers under {wire_protocol}",
                before - models.len()
            );
        }
        // Abandon (roll back on drop) rather than wipe the stored catalog.
        if models.is_empty() && before > 0 {
            return Err(SaveLoginError::CatalogCollisionExhausted);
        }
        let models = &models[..];

        // Decide no-op only after collision filtering under the writer lock.
        let previous = provider_model_names(&mut tx, &id).await?;
        let kept: std::collections::HashSet<String> = models
            .iter()
            .map(|m| format!("{wire_protocol}::{m}"))
            .collect();
        let unchanged = previous.len() == kept.len() && previous.iter().all(|n| kept.contains(n));
        if !unchanged {
            let dropped: Vec<String> = previous.into_iter().filter(|n| !kept.contains(n)).collect();
            unpin_models(&mut tx, &dropped).await?;

            sqlx::query("DELETE FROM custom_models WHERE provider_id = ?")
                .bind(&id)
                .execute(&mut *tx)
                .await?;
            for model_id in models {
                insert_custom_model_on(&mut tx, &id, model_id, model_id, None).await?;
            }
        }
    }

    // Refresh responses omit the id_token, so they keep the stored identity; a
    // sign-in may be another account and never does.
    sqlx::query(
        "INSERT INTO codex_auth (id, encrypted_refresh, account_id, plan, expires_at, refresh_failed, generation, updated_at) \
         VALUES (1, ?, ?, ?, ?, 0, ?, ?) \
         ON CONFLICT(id) DO UPDATE SET encrypted_refresh = excluded.encrypted_refresh, \
           account_id = COALESCE(excluded.account_id, iif(?, NULL, codex_auth.account_id)), \
           plan = COALESCE(excluded.plan, iif(?, NULL, codex_auth.plan)), \
           expires_at = excluded.expires_at, refresh_failed = 0, \
           generation = excluded.generation, updated_at = excluded.updated_at",
    )
    .bind(encrypted_refresh)
    .bind(refresh.account_id)
    .bind(refresh.plan)
    .bind(refresh.expires_at)
    .bind(new_id())
    .bind(now())
    .bind(create_if_missing)
    .bind(create_if_missing)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(Some(id))
}

/// A managed refresh credential, saved atomically with its provider row.
pub struct CodexRefresh<'a> {
    pub token: &'a str,
    pub account_id: Option<&'a str>,
    pub plan: Option<&'a str>,
    /// Unix seconds the paired access token expires.
    pub expires_at: i64,
    /// Generation this credential was derived from; the write is abandoned if
    /// the stored one has moved on. `None` for a login, which always wins.
    pub expect_generation: Option<&'a str>,
}

/// Remove the provider row owned by `managed_by` (models cascade) after
/// unpinning its slugs.
pub async fn delete_managed_provider(
    pool: &SqlitePool,
    managed_by: &str,
) -> Result<bool, sqlx::Error> {
    // IMMEDIATE: reads then writes — see save_managed_provider_login.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let removed = delete_managed_provider_on(&mut tx, managed_by).await?;
    tx.commit().await?;
    Ok(removed)
}

async fn delete_managed_provider_on(
    conn: &mut SqliteConnection,
    managed_by: &str,
) -> Result<bool, sqlx::Error> {
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM custom_providers WHERE managed_by = ?")
            .bind(managed_by)
            .fetch_all(&mut *conn)
            .await?;
    let mut removed = false;
    for id in &ids {
        removed |= delete_provider_on(conn, id).await?;
    }
    Ok(removed)
}

/// Unpin everything a provider currently offers, then delete it (models cascade).
async fn delete_provider_on(conn: &mut SqliteConnection, id: &str) -> Result<bool, sqlx::Error> {
    let names = provider_model_names(conn, id).await?;
    unpin_models(conn, &names).await?;
    let result = sqlx::query("DELETE FROM custom_providers WHERE id = ?")
        .bind(id)
        .execute(conn)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Clears every pin to these names; a surviving one would name a refused
/// model, or a later provider that reuses the name.
pub async fn unpin_models(
    conn: &mut sqlx::SqliteConnection,
    genai_names: &[String],
) -> Result<(), sqlx::Error> {
    for name in genai_names {
        // A retired name still owns its pins.
        if sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM retired_model_names WHERE name=?)",
        )
        .bind(name)
        .fetch_one(&mut *conn)
        .await?
        {
            continue;
        }
        move_pins(conn, name, None).await?;
    }
    Ok(())
}

/// Re-pins everything but the second approval judge from `from` to `to`, or
/// clears it. A move skips skills, which never dispatch their model.
async fn move_pins(
    conn: &mut SqliteConnection,
    from: &str,
    to: Option<&str>,
) -> Result<(), sqlx::Error> {
    for sql in [
        "UPDATE agents SET model = ?2 WHERE model = ?1",
        "UPDATE agents SET skill_scout_model = ?2 WHERE skill_scout_model = ?1",
        "UPDATE agents SET tool_scout_model = ?2 WHERE tool_scout_model = ?1",
        "UPDATE agents SET approval_scout_model = ?2 WHERE approval_scout_model = ?1",
        "UPDATE skills SET model = NULL WHERE ?2 IS NULL AND model = ?1",
        "UPDATE settings SET value = ?2 WHERE ?2 IS NOT NULL AND value = ?1 \
         AND key IN ('tier_cheap', 'tier_normal', 'tier_powerful', \
         'skill_scout_model', 'tool_scout_model', 'approval_scout_model')",
        "DELETE FROM settings WHERE ?2 IS NULL AND value = ?1 \
         AND key IN ('tier_cheap', 'tier_normal', 'tier_powerful', \
         'skill_scout_model', 'tool_scout_model', 'approval_scout_model')",
    ] {
        let done = sqlx::query(sql).bind(from).bind(to);
        done.execute(&mut *conn).await?;
    }
    Ok(())
}

/// Re-pins the second approval judge; true if it was on `from`. Without a `to`
/// it gets a name nothing serves, so judged calls fail closed until re-pinned.
async fn move_judge(
    conn: &mut SqliteConnection,
    from: &str,
    to: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let moved = sqlx::query(
        "UPDATE settings SET value = json_replace(value, '$.model', coalesce(?2, 'removed::' || ?1)) \
         WHERE key = 'tool_approval_second_layer' \
         AND iif(json_valid(value), json_extract(value, '$.model') = ?1, 0)",
    )
    .bind(from)
    .bind(to)
    .execute(conn)
    .await?;
    Ok(moved.rows_affected() > 0)
}

/// Pins that now name nothing dispatchable. Only `<ns>::<model>` qualifies:
/// a bare unknown id passes through to genai verbatim.
pub fn stale_namespaced_pins(pins: Vec<String>, is_valid: impl Fn(&str) -> bool) -> Vec<String> {
    pins.into_iter()
        .filter(|m| m.contains("::") && !is_valid(m))
        .collect()
}

/// Whether another provider (or a retired name) already claims
/// `<wire_protocol>::<model_id>`; a shared name bills the wrong account.
async fn genai_name_taken_on(
    conn: &mut SqliteConnection,
    provider_id: &str,
    model_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM custom_models m JOIN custom_providers p ON m.provider_id = p.id
         WHERE m.model_id = ?1 AND p.id != ?2 AND p.wire_protocol = mine.wire_protocol)
         OR EXISTS(SELECT 1 FROM retired_model_names WHERE name = mine.wire_protocol || '::' || ?1)
         FROM custom_providers mine WHERE mine.id = ?2",
    )
    .bind(model_id)
    .bind(provider_id)
    .fetch_one(conn)
    .await
}

/// Whether re-minting `provider_id`'s models under `wire_protocol` would
/// collide. An unchanged protocol never does, so legacy collisions stay editable.
pub async fn wire_protocol_change_collides(
    pool: &SqlitePool,
    provider_id: &str,
    wire_protocol: &str,
) -> Result<bool, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    wire_protocol_change_collides_on(&mut conn, provider_id, wire_protocol).await
}

async fn wire_protocol_change_collides_on(
    conn: &mut SqliteConnection,
    provider_id: &str,
    wire_protocol: &str,
) -> Result<bool, sqlx::Error> {
    let current: Option<String> =
        sqlx::query_scalar("SELECT wire_protocol FROM custom_providers WHERE id = ?")
            .bind(provider_id)
            .fetch_optional(&mut *conn)
            .await?;
    if current.as_deref() == Some(wire_protocol) {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM custom_models mine
         JOIN custom_models other ON other.model_id = mine.model_id
         JOIN custom_providers op ON other.provider_id = op.id
         WHERE mine.provider_id = ?1 AND op.id != ?1 AND op.wire_protocol = ?2)
         OR EXISTS(SELECT 1 FROM custom_models mine JOIN retired_model_names r
         ON r.name = ?2 || '::' || mine.model_id WHERE mine.provider_id = ?1)",
    )
    .bind(provider_id)
    .bind(wire_protocol)
    .fetch_one(conn)
    .await
}

/// `<wire_protocol>::<model_id>` for every registered or retired custom model,
/// usable or not: denied credentials must not erase stored pins.
pub async fn all_custom_model_names(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT p.wire_protocol || '::' || m.model_id FROM custom_models m \
         JOIN custom_providers p ON m.provider_id = p.id UNION ALL SELECT name FROM retired_model_names",
    )
    .fetch_all(pool)
    .await
}

/// Live models whose provider holds a key; their absence from the override
/// map is transient (e.g. an undecryptable key), so pins to them are kept.
/// `include_codex` must be false while that sign-in is disabled.
pub async fn keyed_custom_model_names(
    pool: &SqlitePool,
    include_codex: bool,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT p.wire_protocol || '::' || m.model_id FROM custom_models m \
         JOIN custom_providers p ON m.provider_id = p.id \
         WHERE p.encrypted_key IS NOT NULL AND (p.managed_by IS NULL \
           OR (p.managed_by = 'codex' AND ?)) \
         AND NOT EXISTS (SELECT 1 FROM retired_model_names r WHERE r.name = p.wire_protocol || '::' || m.model_id)",
    )
    .bind(include_codex)
    .fetch_all(pool)
    .await
}

/// Every distinct non-null model pin across agents and their scouts.
pub async fn distinct_agent_model_pins(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT model FROM agents WHERE model IS NOT NULL \
         UNION SELECT skill_scout_model FROM agents WHERE skill_scout_model IS NOT NULL \
         UNION SELECT tool_scout_model FROM agents WHERE tool_scout_model IS NOT NULL \
         UNION SELECT approval_scout_model FROM agents WHERE approval_scout_model IS NOT NULL",
    )
    .fetch_all(pool)
    .await
}

/// Model ids of the `managed_by` provider's catalog; empty when signed out.
pub async fn managed_model_ids(
    pool: &SqlitePool,
    managed_by: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT model_id FROM custom_models WHERE provider_id = (\
           SELECT id FROM custom_providers WHERE managed_by = ? \
           ORDER BY created_at, rowid LIMIT 1) \
         ORDER BY created_at",
    )
    .bind(managed_by)
    .fetch_all(pool)
    .await
}

/// `<wire_protocol>::<model_id>` for every model a provider currently offers.
pub async fn provider_model_names(
    conn: &mut sqlx::SqliteConnection,
    provider_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT p.wire_protocol || '::' || m.model_id FROM custom_models m \
         JOIN custom_providers p ON m.provider_id = p.id WHERE p.id = ?",
    )
    .bind(provider_id)
    .fetch_all(conn)
    .await
}

/// Delete one provider by id, and its refresh credential when managed, in one
/// transaction.
pub async fn delete_provider_with_credential(
    pool: &SqlitePool,
    id: &str,
) -> Result<bool, sqlx::Error> {
    // IMMEDIATE: reads then writes — see save_managed_provider_login.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let managed: Option<Option<String>> =
        sqlx::query_scalar("SELECT managed_by FROM custom_providers WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(owner) = managed.flatten() {
        require_codex(&owner)?;
        sqlx::query("DELETE FROM codex_auth")
            .execute(&mut *tx)
            .await?;
    }
    let removed = delete_provider_on(&mut tx, id).await?;
    tx.commit().await?;
    Ok(removed)
}

/// Drop the managed provider row (models cascade) and the refresh credential
/// in one transaction.
pub async fn delete_codex_login(pool: &SqlitePool, managed_by: &str) -> Result<(), sqlx::Error> {
    require_codex(managed_by)?;
    // IMMEDIATE: reads then writes — see save_managed_provider_login.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    delete_managed_provider_on(&mut tx, managed_by).await?;
    sqlx::query("DELETE FROM codex_auth")
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

#[derive(Debug, thiserror::Error)]
pub enum CustomModelMutationError {
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error("no such provider")]
    NotFound,
    #[error("provider is managed by a sign-in")]
    Managed,
    #[error("another provider already registers that model name")]
    NameTaken,
    #[error("a built-in or operator-configured model already uses that name")]
    NameReserved,
    #[error("that model_id is already registered for this provider")]
    Duplicate,
    #[error("no such model for this provider")]
    MissingModel,
}

async fn editable_provider_protocol(
    conn: &mut SqliteConnection,
    provider_id: &str,
) -> Result<String, CustomModelMutationError> {
    let (wire, managed): (String, Option<String>) =
        sqlx::query_as("SELECT wire_protocol, managed_by FROM custom_providers WHERE id = ?")
            .bind(provider_id)
            .fetch_optional(conn)
            .await?
            .ok_or(CustomModelMutationError::NotFound)?;
    if managed.is_some() {
        return Err(CustomModelMutationError::Managed);
    }
    Ok(wire)
}

/// Claim a model name under the same write exclusion as managed catalog writers.
pub async fn insert_custom_model_checked(
    pool: &SqlitePool,
    config: &crate::config::Config,
    provider_id: &str,
    model_id: &str,
    display_label: &str,
    tier_hint: Option<&str>,
) -> Result<String, CustomModelMutationError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let wire = editable_provider_protocol(&mut tx, provider_id).await?;
    if config.genai_name_is_reserved(&format!("{wire}::{model_id}")) {
        return Err(CustomModelMutationError::NameReserved);
    }
    if genai_name_taken_on(&mut tx, provider_id, model_id).await? {
        return Err(CustomModelMutationError::NameTaken);
    }
    let id =
        insert_custom_model_on(&mut tx, provider_id, model_id, display_label, tier_hint).await?;
    tx.commit().await?;
    Ok(id)
}

/// Rename validation, unpinning, and mutation commit together or not at all.
pub async fn update_custom_provider_checked(
    pool: &SqlitePool,
    config: &crate::config::Config,
    credential_key: &CredentialKey,
    id: &str,
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: Option<&str>,
) -> Result<bool, CustomModelMutationError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let current = editable_provider_protocol(&mut tx, id).await?;
    if current != wire_protocol {
        if wire_protocol_change_collides_on(&mut tx, id, wire_protocol).await? {
            return Err(CustomModelMutationError::NameTaken);
        }
        let models: Vec<String> =
            sqlx::query_scalar("SELECT model_id FROM custom_models WHERE provider_id = ?")
                .bind(id)
                .fetch_all(&mut *tx)
                .await?;
        if models
            .iter()
            .any(|model| config.genai_name_is_reserved(&format!("{wire_protocol}::{model}")))
        {
            return Err(CustomModelMutationError::NameReserved);
        }
    }
    let updated = update_custom_provider_on(
        &mut tx,
        credential_key,
        id,
        display_name,
        base_url,
        wire_protocol,
        api_key,
    )
    .await?;
    tx.commit().await?;
    Ok(updated)
}

/// An unmanaged provider's base URL and decrypted key (`None` = keyless).
/// `Ok(None)` = no such provider. An undecryptable key is an error.
pub async fn get_custom_provider_endpoint(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    id: &str,
) -> Result<Option<CustomEndpoint>, CustomModelMutationError> {
    let row: Option<(String, String, Option<Vec<u8>>, Option<String>)> = sqlx::query_as(
        "SELECT base_url, wire_protocol, encrypted_key, managed_by FROM custom_providers WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some((base_url, wire_protocol, encrypted_key, managed_by)) = row else {
        return Ok(None);
    };
    if managed_by.is_some() {
        return Err(CustomModelMutationError::Managed);
    }
    let key = match encrypted_key {
        None => None,
        Some(blob) => Some(decrypt(credential_key, &blob).map_err(|_| {
            sqlx::Error::Protocol("custom provider key could not be decrypted".into())
        })?),
    };
    Ok(Some(CustomEndpoint {
        base_url,
        wire_protocol,
        key,
    }))
}

/// Where and how to reach an unmanaged custom provider.
#[derive(Debug, Clone)]
pub struct CustomEndpoint {
    pub base_url: String,
    pub wire_protocol: String,
    pub key: Option<String>,
}

/// Which model a batch rejected, and why.
#[derive(Debug)]
pub struct BatchFailure {
    pub model_id: Option<String>,
    pub error: CustomModelMutationError,
}

impl From<sqlx::Error> for BatchFailure {
    fn from(e: sqlx::Error) -> Self {
        Self {
            model_id: None,
            error: CustomModelMutationError::Sqlx(e),
        }
    }
}

fn reject(model_id: &str, error: CustomModelMutationError) -> BatchFailure {
    BatchFailure {
        model_id: Some(model_id.to_string()),
        error,
    }
}

/// Adds and removes many models of one provider atomically. Removal unpins
/// like [`delete_custom_model`]; additions take their id as label.
pub async fn apply_custom_model_batch(
    pool: &SqlitePool,
    config: &crate::config::Config,
    provider_id: &str,
    add: &[String],
    remove: &[String],
) -> Result<(), BatchFailure> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let wire = editable_provider_protocol(&mut tx, provider_id)
        .await
        .map_err(|error| BatchFailure {
            model_id: None,
            error,
        })?;
    for model_id in remove {
        let row: Option<String> = sqlx::query_scalar(
            "SELECT id FROM custom_models WHERE provider_id = ? AND model_id = ?",
        )
        .bind(provider_id)
        .bind(model_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Err(reject(model_id, CustomModelMutationError::MissingModel));
        };
        unpin_models(&mut tx, &[format!("{wire}::{model_id}")]).await?;
        sqlx::query("DELETE FROM custom_models WHERE id = ?")
            .bind(row)
            .execute(&mut *tx)
            .await?;
    }
    for model_id in add {
        if config.genai_name_is_reserved(&format!("{wire}::{model_id}")) {
            return Err(reject(model_id, CustomModelMutationError::NameReserved));
        }
        if genai_name_taken_on(&mut tx, provider_id, model_id).await? {
            return Err(reject(model_id, CustomModelMutationError::NameTaken));
        }
        let exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM custom_models WHERE provider_id = ? AND model_id = ?",
        )
        .bind(provider_id)
        .bind(model_id)
        .fetch_one(&mut *tx)
        .await?;
        if exists > 0 {
            return Err(reject(model_id, CustomModelMutationError::Duplicate));
        }
        insert_custom_model_on(&mut tx, provider_id, model_id, model_id, None).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn update_rotates_the_key_only_when_one_is_supplied() {
        let pool = crate::test_support::pool().await;
        let key = CredentialKey::from_secret("custom-provider-tests");
        for (n, (initial, update, expected, why)) in [
            (Some("sk-old"), None, Some("sk-old"), "None keeps the key"),
            (Some("sk-old"), Some("sk-new"), Some("sk-new"), "rotates"),
            (None, None, None, "keyless stays keyless"),
        ]
        .into_iter()
        .enumerate()
        {
            let url = format!("http://p{n}.test/v1/");
            let id = insert_custom_provider(&pool, &key, why, &url, "openai", initial)
                .await
                .unwrap();
            insert_custom_model(&pool, &id, "m", "m", None)
                .await
                .unwrap();
            let updated = update_custom_provider(&pool, &key, &id, why, &url, "openai", update);
            assert!(updated.await.unwrap(), "{why}");

            let providers = list_custom_providers_with_key_status(&pool).await.unwrap();
            let has_key = providers.iter().find(|(p, _)| p.id == id).unwrap().1;
            assert_eq!(has_key, expected.is_some(), "{why}");
            let overrides = list_custom_model_overrides(&pool, &key, false)
                .await
                .unwrap();
            let resolved = overrides
                .iter()
                .find(|(_, o)| o.endpoint.as_deref() == Some(url.as_str()))
                .map(|(_, o)| o.resolved_key.as_deref());
            assert_eq!(resolved, Some(expected), "{why}");
        }
    }
}
