use crate::credentials::{decrypt, encrypt, CredentialKey};
use crate::db::models::*;
use sqlx::{SqliteConnection, SqlitePool};
use tracing::warn;

use super::{new_id, now};

// User-registered OpenAI-compatible providers; key encrypted like credentials.
// Models fold into the live override map at startup and on every mutation.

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

/// Storage update; API writers use `update_custom_provider_checked`.
/// Rewrites the key only when supplied; metadata-only edits keep it.
///
/// A changed `wire_protocol` renames every `<wire>::<model>` this provider
/// offers, so the old names are unpinned first — they would otherwise name a
/// model with no override entry.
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

    let result = if let Some(k) = api_key {
        let blob = encrypt(credential_key, k);
        sqlx::query(
            "UPDATE custom_providers SET display_name = ?, base_url = ?, wire_protocol = ?, encrypted_key = ? WHERE id = ?",
        )
        .bind(display_name)
        .bind(base_url)
        .bind(wire_protocol)
        .bind(blob)
        .bind(id)
        .execute(&mut *conn)
        .await?
    } else {
        sqlx::query(
            "UPDATE custom_providers SET display_name = ?, base_url = ?, wire_protocol = ? WHERE id = ?",
        )
        .bind(display_name)
        .bind(base_url)
        .bind(wire_protocol)
        .bind(id)
        .execute(&mut *conn)
        .await?
    };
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
    let rows: Vec<(String, String, String, String, i64, Option<String>, bool)> = sqlx::query_as(
        "SELECT id, display_name, base_url, wire_protocol, created_at, managed_by, \
         (encrypted_key IS NOT NULL) FROM custom_providers ORDER BY created_at",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, display_name, base_url, wire_protocol, created_at, managed_by, has_key)| {
                (
                    CustomProvider {
                        id,
                        display_name,
                        base_url,
                        wire_protocol,
                        created_at,
                        managed_by,
                    },
                    has_key,
                )
            },
        )
        .collect())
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

/// Delete one custom model, unpinning anything that named it. Returns true if
/// a row was removed.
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

/// Loads `(genai_name, ModelOverride)` pairs for the override map;
/// `genai_name` = `<wire_protocol>::<model_id>` pins the genai adapter. Bad
/// rows without a usable key retain denied ownership.
///
/// Disabled managed owners retain denied ownership, never BYOK fallback.
pub async fn list_custom_model_overrides(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    include_codex: bool,
) -> Result<Vec<(String, crate::config::ModelOverride)>, sqlx::Error> {
    // Deterministic order so a `<wire>::<model>` claimed by two providers
    // resolves to the same one every rebuild — `overlay_custom_models` keeps
    // the first, and a flip-flopping winner silently changes which account
    // pays. Matches `list_custom_models_for_discovery`, so UI and dispatch
    // name the same provider.
    // Managed rows are fetched even when withheld: they are emitted as an
    // explicit deny below, never omitted. An absent name resolves to the
    // adapter's BYOK slot, which is the misbilling this whole feature avoids.
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        String,
        String,
        Option<Vec<u8>>,
        String,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT p.id, p.wire_protocol, p.base_url, p.encrypted_key, m.model_id, p.managed_by \
         FROM custom_models m JOIN custom_providers p ON m.provider_id = p.id \
         WHERE NOT EXISTS (SELECT 1 FROM retired_model_names r WHERE r.name = p.wire_protocol || '::' || m.model_id) \
         ORDER BY p.created_at, p.rowid, m.created_at, m.rowid",
    )
    .fetch_all(pool)
    .await?;

    let mut discoveries = std::collections::HashMap::new();
    let mut out = Vec::with_capacity(rows.len());
    for (provider_id, wire_protocol, base_url, encrypted_key, model_id, managed_by) in rows {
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
            let meta = super::get_custom_discovery(pool, &provider_id).await?;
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
                endpoint: Some(crate::config::normalize_base_url(&base_url)),
                resolved_key,
                deny,
                input_modalities,
                ..Default::default()
            },
        ));
    }
    // No credential, endpoint, or discovery entry survives retirement.
    let retired: Vec<String> = sqlx::query_scalar("SELECT name FROM retired_model_names")
        .fetch_all(pool)
        .await?;
    for name in retired {
        out.push((
            name,
            crate::config::ModelOverride {
                deny: true,
                retired: true,
                ..Default::default()
            },
        ));
    }
    Ok(out)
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

/// One custom model as `GET /models` needs it. `provider_id` is the stable
/// DB id used to group rows under the right provider even when two providers
/// share a `group` (display_name) or a name is edited; `genai_name`
/// (`<wire_protocol>::<model_id>`) is what an agent's `model` field is set to.
pub struct CustomModelDiscovery {
    pub provider_id: String,
    pub group: String,
    pub has_key: bool,
    pub genai_name: String,
    pub label: String,
    pub tier_hint: Option<String>,
}

/// Custom models for `GET /models`, ordered by provider then model creation.
/// rowid tiebreakers keep order deterministic — `created_at` is
/// second-precision, and tier heal's fallback pick is order-sensitive.
///
/// `include_codex` must match what `list_custom_model_overrides` was given,
/// or the catalog advertises a model dispatch withholds.
pub async fn list_custom_models_for_discovery(
    pool: &SqlitePool,
    include_codex: bool,
) -> Result<Vec<CustomModelDiscovery>, sqlx::Error> {
    let rows: Vec<(String, String, bool, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT p.id, p.display_name, (p.encrypted_key IS NOT NULL), p.wire_protocol, m.model_id, m.display_label, m.tier_hint \
         FROM custom_models m JOIN custom_providers p ON m.provider_id = p.id \
         WHERE (p.managed_by IS NULL OR (p.managed_by = 'codex' AND ?)) \
         AND NOT EXISTS (SELECT 1 FROM retired_model_names r WHERE r.name = p.wire_protocol || '::' || m.model_id) \
         ORDER BY p.created_at, p.rowid, m.created_at, m.rowid",
    )
    .bind(include_codex)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(provider_id, group, has_key, wire, model_id, label, tier_hint)| {
                CustomModelDiscovery {
                    provider_id,
                    group,
                    has_key,
                    genai_name: format!("{}::{}", wire, model_id),
                    label,
                    tier_hint,
                }
            },
        )
        .collect())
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

/// Why `save_managed_provider_login` failed. `CatalogCollisionExhausted` is
/// deliberate and recoverable: nothing was written, so the stored catalog,
/// pins, and credential are exactly what they were before the call.
#[derive(Debug, thiserror::Error)]
pub enum SaveLoginError {
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    /// Cross-provider collision filtering emptied a non-empty refreshed
    /// catalog. Replacing anyway would delete the stored catalog and unpin
    /// every agent/tier/skill naming it — the exact wholesale loss the
    /// collision skip exists to prevent piecemeal. The transaction is
    /// abandoned instead; the user renames the colliding provider's models.
    #[error(
        "every refreshed model slug is already claimed by another provider; the stored catalog was kept"
    )]
    CatalogCollisionExhausted,
}

/// Upsert the single provider row owned by `managed_by` together with the
/// paired refresh credential, in one transaction. Returns the
/// provider id.
///
/// `models = Some(list)` replaces the catalog wholesale, so a slug the account
/// lost stops dispatching instead of lingering as a 400 at turn time; `None`
/// leaves it untouched — a token refresh must not rewrite the catalog from a
/// failed fetch. `create_if_missing = false` makes the call update-only,
/// returning `None` if the row is gone. Identity fields keep their stored
/// value when `None`: refresh responses routinely omit the id_token.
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
    // IMMEDIATE, not deferred: this reads the generation and then writes it.
    // A deferred tx upgrading its snapshot after a foreign commit fails with
    // SQLITE_BUSY_SNAPSHOT, which busy_timeout never retries — and a login
    // cannot be retried either, its auth code is already spent.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

    let existing: Option<String> =
        sqlx::query_scalar("SELECT id FROM custom_providers WHERE managed_by = ?")
            .bind(managed_by)
            .fetch_optional(&mut *tx)
            .await?;

    // Only a fresh sign-in may create the row. A refresh that finds it gone
    // must not resurrect it — a `logout` landed mid-flight — and takes the
    // orphaned credential with it, or the loop keeps spending a dead token.
    // Gated on the caller's intent, never on `models`: a refresh carries a
    // catalog too whenever the fetch succeeded.
    if existing.is_none() && !create_if_missing {
        sqlx::query("DELETE FROM codex_auth")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(None);
    }

    // A logout-plus-re-login can land while a refresh is still in flight. The
    // in-flight one carries the old account's tokens, so it must abandon its
    // write rather than overwrite the account the user is now signed in as.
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
        // A slug another provider already mints must not be seeded: the
        // override map keeps one winner by row order, so the loser's traffic
        // would dispatch on the winner's credential. First registration wins;
        // the user renames theirs to get this one.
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
        // Every slug collided: replacing would delete the stored catalog and
        // unpin everything naming it, on a fetch the provider never actually
        // served this account. Abandon the whole transaction — credential
        // write included — so the last-known-good catalog, pins, and stored
        // tokens survive untouched, and let the caller report a safe error
        // instead of success. The tx rolls back on drop.
        if models.is_empty() && before > 0 {
            return Err(SaveLoginError::CatalogCollisionExhausted);
        }
        let models = &models[..];

        // Decide no-op only after collision filtering under BEGIN IMMEDIATE.
        // A pre-transaction same-set check can race another provider's write
        // and bypass the collision guard entirely.
        let previous = provider_model_names(&mut tx, &id).await?;
        let kept: std::collections::HashSet<String> = models
            .iter()
            .map(|m| format!("{wire_protocol}::{m}"))
            .collect();
        let unchanged = previous.len() == kept.len() && previous.iter().all(|n| kept.contains(n));
        if !unchanged {
            // A slug the account lost is about to vanish from the catalog;
            // unpin it, or an agent keeps naming a model with no override.
            let dropped: Vec<String> = previous.into_iter().filter(|n| !kept.contains(n)).collect();
            unpin_models(&mut tx, &dropped).await?;

            sqlx::query("DELETE FROM custom_models WHERE provider_id = ?")
                .bind(&id)
                .execute(&mut *tx)
                .await?;
            for model_id in models {
                sqlx::query(
                    "INSERT INTO custom_models (id, provider_id, model_id, display_label, tier_hint, created_at) \
                     VALUES (?, ?, ?, ?, NULL, ?)",
                )
                .bind(new_id())
                .bind(&id)
                .bind(model_id)
                .bind(model_id)
                .bind(now())
                .execute(&mut *tx)
                .await?;
            }
        }
    }

    // COALESCE, not overwrite: a refresh response carries no id_token, and a
    // NULL there would blank the plan the UI shows.
    sqlx::query(
        "INSERT INTO codex_auth (id, encrypted_refresh, account_id, plan, expires_at, refresh_failed, generation, updated_at) \
         VALUES (1, ?, ?, ?, ?, 0, ?, ?) \
         ON CONFLICT(id) DO UPDATE SET encrypted_refresh = excluded.encrypted_refresh, \
           account_id = COALESCE(excluded.account_id, codex_auth.account_id), \
           plan = COALESCE(excluded.plan, codex_auth.plan), \
           expires_at = excluded.expires_at, refresh_failed = 0, \
           generation = excluded.generation, updated_at = excluded.updated_at",
    )
    .bind(encrypted_refresh)
    .bind(refresh.account_id)
    .bind(refresh.plan)
    .bind(refresh.expires_at)
    .bind(new_id())
    .bind(now())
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

/// Remove the provider row owned by `managed_by` (models cascade), unpinning
/// its slugs first — every other removal primitive does the same, and a
/// surviving pin dispatches to the adapter's own endpoint on a BYOK key.
pub async fn delete_managed_provider(
    pool: &SqlitePool,
    managed_by: &str,
) -> Result<bool, sqlx::Error> {
    // IMMEDIATE: reads then writes — see save_managed_provider_login.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM custom_providers WHERE managed_by = ?")
            .bind(managed_by)
            .fetch_all(&mut *tx)
            .await?;
    for id in &ids {
        unpin_provider_models(&mut tx, id).await?;
    }
    let result = sqlx::query("DELETE FROM custom_providers WHERE managed_by = ?")
        .bind(managed_by)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

/// Clear every pin to a provider's models before its row goes away.
///
/// A pinned `<wire>::<model>` whose override entry disappears does not stop
/// dispatching — it resolves to the adapter's own BYOK slot and silently
/// bills the user's own key at the adapter's endpoint. Agents fall back to
/// the default tier (NULL); tier and scout settings revert to defaults.
pub async fn unpin_models(
    conn: &mut sqlx::SqliteConnection,
    genai_names: &[String],
) -> Result<(), sqlx::Error> {
    for name in genai_names {
        // A conflicting custom row can be removed without reviving old pins
        // on the default tier. The retired name still owns them.
        if sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM retired_model_names WHERE name=?)",
        )
        .bind(name)
        .fetch_one(&mut *conn)
        .await?
        {
            continue;
        }
        sqlx::query("UPDATE agents SET model = NULL WHERE model = ?")
            .bind(name)
            .execute(&mut *conn)
            .await?;
        for sql in [
            "UPDATE agents SET skill_scout_model = NULL WHERE skill_scout_model = ?",
            "UPDATE agents SET tool_scout_model = NULL WHERE tool_scout_model = ?",
            "UPDATE agents SET approval_scout_model = NULL WHERE approval_scout_model = ?",
        ] {
            sqlx::query(sql).bind(name).execute(&mut *conn).await?;
        }
        sqlx::query("UPDATE skills SET model = NULL WHERE model = ?")
            .bind(name)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "DELETE FROM settings WHERE key IN ('tier_cheap', 'tier_normal', 'tier_powerful', \
             'skill_scout_model', 'tool_scout_model', 'approval_scout_model') \
             AND value = ?",
        )
        .bind(name)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Pins that now name nothing dispatchable. Only `<ns>::<model>` qualifies:
/// a bare unknown id passes through to genai verbatim and always has, so
/// clearing it would break working pins — and a discovered-model list that
/// degraded to empty this boot must not take good Anthropic pins with it.
pub fn stale_namespaced_pins(pins: Vec<String>, is_valid: impl Fn(&str) -> bool) -> Vec<String> {
    pins.into_iter()
        .filter(|m| m.contains("::") && !is_valid(m))
        .collect()
}

/// Whether `<wire_protocol>::<model_id>` is already claimed by a provider
/// other than `provider_id`. Two providers minting one genai name makes the
/// override map's winner an ordering accident — and one of them may be an
/// OAuth-managed row, so the loser's dispatch bills the wrong account.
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
/// collide with another provider's genai name.
///
/// Only a *change* can collide. An unchanged protocol mints nothing new, so a
/// metadata-only edit must pass even where a pre-guard collision already
/// exists — otherwise that row can never be edited again, not even to rotate
/// its key.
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

/// `<wire_protocol>::<model_id>` for every registered custom model.
///
/// Existence, not usability: denied credentials must not erase stored pins.
pub async fn all_custom_model_names(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT p.wire_protocol || '::' || m.model_id FROM custom_models m \
         JOIN custom_providers p ON m.provider_id = p.id UNION ALL SELECT name FROM retired_model_names",
    )
    .fetch_all(pool)
    .await
}

/// Same, restricted to models whose provider holds a stored credential.
///
/// Such a model being absent from the override map is usually transient — a
/// `SATURN_CREDENTIALS__KEY` that no longer decrypts — never a model the user
/// removed, so callers keep pins pointed at it. A keyless row is genuinely
/// broken and is deliberately excluded.
///
/// `include_codex` must be false while that sign-in is disabled: those
/// models cannot come back this boot, and treating them as transient strands
/// every agent whose tier resolves to one.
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

/// Unpin everything a provider currently offers, ahead of removing it.
async fn unpin_provider_models(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    provider_id: &str,
) -> Result<(), sqlx::Error> {
    let names = provider_model_names(&mut *tx, provider_id).await?;
    unpin_models(&mut *tx, &names).await
}

/// Delete one provider by id, taking its refresh credential with it when the
/// row is managed. One transaction: a surviving credential half would keep
/// being refreshed against a row that no longer exists.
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
    unpin_provider_models(&mut tx, id).await?;
    let result = sqlx::query("DELETE FROM custom_providers WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

/// Drop both halves of a managed login in one transaction — the provider row
/// (models cascade) and the stored refresh credential. A half-applied logout
/// would leave a never-refreshed provider dispatching.
pub async fn delete_codex_login(pool: &SqlitePool, managed_by: &str) -> Result<(), sqlx::Error> {
    require_codex(managed_by)?;
    // IMMEDIATE: reads then writes — see save_managed_provider_login.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM custom_providers WHERE managed_by = ?")
            .bind(managed_by)
            .fetch_all(&mut *tx)
            .await?;
    for id in &ids {
        unpin_provider_models(&mut tx, id).await?;
    }
    sqlx::query("DELETE FROM custom_providers WHERE managed_by = ?")
        .bind(managed_by)
        .execute(&mut *tx)
        .await?;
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
