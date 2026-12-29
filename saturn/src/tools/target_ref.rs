//! Shared agent/user targeting: full ID first, then exact title/display name
//! and unique ID prefixes of at least [`MIN_ID_PREFIX_LEN`] characters. If the
//! name and prefix (or several prefixes) match different targets, that is an
//! ambiguity error, never an arbitrary pick.

use crate::db::{self, Agent, User};
use sqlx::SqlitePool;

pub(super) const MIN_ID_PREFIX_LEN: usize = 4;
/// Ambiguity errors list at most this many candidates.
const MAX_LISTED: usize = 5;

pub(super) enum Resolved<T> {
    Found(T),
    NotFound,
    /// Several targets matched; message is caller-facing.
    Ambiguous(String),
}

/// IDs are lowercase UUIDs; only hex/hyphen references of 4+ chars are prefixes.
fn id_prefix(reference: &str) -> Option<String> {
    let lower = reference.trim().to_ascii_lowercase();
    (lower.len() >= MIN_ID_PREFIX_LEN && lower.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
        .then_some(lower)
}

pub(super) const CALLBACK_ID_HELP: &str = "Full callback ID or a unique prefix of your pending inbound callbacks (at least 4 hex digits; keep UUID hyphens).";

fn short_callback_prefix(reference: &str) -> bool {
    (MIN_ID_PREFIX_LEN..36).contains(&reference.len())
        && reference.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

pub(super) async fn resolve_callback_id(
    pool: &SqlitePool,
    owner: &str,
    reference: &str,
) -> Result<String, String> {
    // Full IDs retain the exact lookup's ownership and terminal diagnostics.
    if reference.len() == 36 {
        return Ok(reference.to_owned());
    }
    if !short_callback_prefix(reference) {
        return Err(format!("Invalid callback ID. {CALLBACK_ID_HELP}"));
    }
    let mut ids =
        db::owned_pending_callback_ids_by_prefix(pool, owner, &reference.to_ascii_lowercase())
            .await
            .map_err(|err| format!("DB error: {err}"))?;
    match ids.len() {
        0 => Err("No pending inbound callback matches that prefix".into()),
        1 => Ok(ids.remove(0)),
        _ => Err("Ambiguous callback prefix; use more characters or the full ID".into()),
    }
}

/// Caller-facing hint for an unresolved reference.
pub(super) fn not_found_hint(reference: &str) -> &'static str {
    if reference.trim().len() < MIN_ID_PREFIX_LEN {
        " ID prefixes need at least 4 characters."
    } else {
        ""
    }
}

/// Ends the error for a reference that no user has.
pub(super) fn user_not_found_hint(reference: &str) -> String {
    format!(
        "{} A user who changed their name keeps their ID: use the one in `(human user:<ID>)` \
         on the `From:` line of their messages.",
        not_found_hint(reference)
    )
}

/// Merge the name hit with prefix hits (deduplicated by ID) into one outcome.
fn settle<T>(
    reference: &str,
    kind: &str,
    by_name: Option<T>,
    by_prefix: Vec<T>,
    id: impl Fn(&T) -> &str,
    label: impl Fn(&T) -> String,
) -> Resolved<T> {
    let mut hits: Vec<T> = by_name.into_iter().collect();
    for hit in by_prefix {
        if !hits.iter().any(|h| id(h) == id(&hit)) {
            hits.push(hit);
        }
    }
    match hits.len() {
        0 => Resolved::NotFound,
        1 => Resolved::Found(hits.remove(0)),
        n => {
            let more = if n > MAX_LISTED { ", …" } else { "" };
            let listed: Vec<_> = hits.iter().take(MAX_LISTED).map(label).collect();
            Resolved::Ambiguous(format!(
                "'{reference}' matches multiple {kind}s ({}{more}); use a full ID or more ID characters.",
                listed.join(", ")
            ))
        }
    }
}

/// Full ID hits are returned whatever their status so callers can explain why
/// a terminated agent or fork can't be targeted; titles and prefixes only
/// match active persistent agents.
pub(super) async fn resolve_agent(
    pool: &SqlitePool,
    reference: &str,
) -> Result<Resolved<Agent>, sqlx::Error> {
    if let Some(agent) = db::get_agent(pool, reference).await? {
        return Ok(Resolved::Found(agent));
    }
    let by_name = db::get_agent_by_title(pool, reference).await?;
    let by_prefix = match id_prefix(reference) {
        Some(prefix) => {
            db::find_active_agents_by_id_prefix(pool, &prefix, MAX_LISTED as i64 + 1).await?
        }
        None => Vec::new(),
    };
    Ok(settle(
        reference,
        "agent",
        by_name,
        by_prefix,
        |a| &a.id,
        |a| format!("{} '{}'", a.id, a.title),
    ))
}

pub(super) async fn resolve_user(
    pool: &SqlitePool,
    reference: &str,
) -> Result<Resolved<User>, sqlx::Error> {
    if reference != db::SYSTEM_USER_ID {
        if let Some(user) = db::get_user(pool, reference).await? {
            return Ok(Resolved::Found(user));
        }
    }
    let by_name = db::get_user_by_name(pool, reference)
        .await?
        .filter(|u| u.id != db::SYSTEM_USER_ID);
    let by_prefix = match id_prefix(reference) {
        Some(prefix) => db::find_users_by_id_prefix(pool, &prefix, MAX_LISTED as i64 + 1).await?,
        None => Vec::new(),
    };
    Ok(settle(
        reference,
        "user",
        by_name,
        by_prefix,
        |u| &u.id,
        |u| format!("{} '{}'", u.id, u.display_name),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::pool;

    proptest::proptest! {
        #[test]
        fn callback_prefix_is_a_literal_slice_of_a_uuid(bytes in proptest::array::uniform16(proptest::prelude::any::<u8>()), end in 0..=36usize) {
            let full = uuid::Uuid::from_bytes(bytes).to_string();
            let prefix = &full[..end];
            proptest::prop_assert_eq!(short_callback_prefix(prefix), (4..36).contains(&end));
            if end > 0 {
                let invalid = format!("{}%", &full[..end-1]);
                proptest::prop_assert!(!short_callback_prefix(&invalid));
            }
        }
    }

    async fn insert_agent(pool: &SqlitePool, id: &str, title: &str) {
        let a = db::create_agent(pool, db::NewAgent::new(title))
            .await
            .expect("agent");
        sqlx::query("UPDATE agents SET id = ? WHERE id = ?")
            .bind(id)
            .bind(&a.id)
            .execute(pool)
            .await
            .expect("re-id agent");
    }

    fn found<T>(resolved: Resolved<T>, id: impl Fn(T) -> String) -> Result<String, String> {
        match resolved {
            Resolved::Found(row) => Ok(id(row)),
            Resolved::NotFound => Err("not found".into()),
            Resolved::Ambiguous(msg) => Err(msg),
        }
    }

    async fn agent_id(pool: &SqlitePool, reference: &str) -> Result<String, String> {
        let resolved = resolve_agent(pool, reference).await.expect("lookup");
        found(resolved, |a| a.id)
    }

    async fn user_id(pool: &SqlitePool, reference: &str) -> Result<String, String> {
        let resolved = resolve_user(pool, reference).await.expect("lookup");
        found(resolved, |u| u.id)
    }

    #[tokio::test]
    async fn agents_resolve_by_full_id_title_or_unique_prefix() {
        let pool = pool().await;
        let a = "abcd1111-0000-4000-8000-000000000001";
        let b = "abcd2222-0000-4000-8000-000000000002";
        insert_agent(&pool, a, "alpha").await;
        insert_agent(&pool, b, "beta").await;

        assert_eq!(agent_id(&pool, a).await.unwrap(), a);
        assert_eq!(agent_id(&pool, "abcd1").await.unwrap(), a);
        assert_eq!(agent_id(&pool, "ABCD2").await.unwrap(), b);
        assert_eq!(agent_id(&pool, "beta").await.unwrap(), b);

        let err = agent_id(&pool, "abcd").await.unwrap_err();
        assert!(err.contains("more ID characters") && err.contains(a) && err.contains(b));
        assert_eq!(agent_id(&pool, "abc").await.unwrap_err(), "not found");
        assert_eq!(agent_id(&pool, "ffff").await.unwrap_err(), "not found");
        assert_eq!(
            not_found_hint("abc"),
            " ID prefixes need at least 4 characters."
        );
        assert_eq!(not_found_hint("ffff"), "");
    }

    #[tokio::test]
    async fn stored_ids_survive_renames_and_title_collisions() {
        let pool = pool().await;
        let a = "1234aaaa-0000-4000-8000-000000000001";
        let b = "5678bbbb-0000-4000-8000-000000000002";
        insert_agent(&pool, a, "worker").await;
        // A title equal to another agent's ID prefix is ambiguous, never a silent pick.
        insert_agent(&pool, b, "1234").await;
        let err = agent_id(&pool, "1234").await.unwrap_err();
        assert!(err.contains(a) && err.contains(b), "{err}");
        assert_eq!(agent_id(&pool, "1234aaaa").await.unwrap(), a);

        sqlx::query("UPDATE agents SET title = 'renamed' WHERE id = ?")
            .bind(a)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE agents SET title = 'worker' WHERE id = ?")
            .bind(b)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(agent_id(&pool, a).await.unwrap(), a);
        assert_eq!(agent_id(&pool, "1234a").await.unwrap(), a);
        assert_eq!(agent_id(&pool, "worker").await.unwrap(), b);
    }

    #[tokio::test]
    async fn prefixes_skip_terminated_agents_and_forks() {
        let pool = pool().await;
        let live = "beef0001-0000-4000-8000-000000000001";
        let dead = "beef0002-0000-4000-8000-000000000002";
        let fork = "beef0003-0000-4000-8000-000000000003";
        insert_agent(&pool, live, "live").await;
        insert_agent(&pool, dead, "dead").await;
        insert_agent(&pool, fork, "fork").await;
        sqlx::query("UPDATE agents SET status = 'terminated' WHERE id = ?")
            .bind(dead)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE agents SET ephemeral_parent_id = ? WHERE id = ?")
            .bind(live)
            .bind(fork)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(agent_id(&pool, "beef").await.unwrap(), live);
        // Full IDs still resolve so callers can explain the refusal.
        assert_eq!(agent_id(&pool, dead).await.unwrap(), dead);
    }

    #[tokio::test]
    async fn users_resolve_by_id_prefix_and_name() {
        let pool = pool().await;
        let alice = db::create_user(&pool, "Alice").await.unwrap();
        let bob = db::create_user(&pool, "Bob").await.unwrap();
        assert_eq!(user_id(&pool, &alice.id).await.unwrap(), alice.id);
        assert_eq!(user_id(&pool, &alice.id[..8]).await.unwrap(), alice.id);
        assert_eq!(user_id(&pool, "Bob").await.unwrap(), bob.id);
        assert_eq!(user_id(&pool, "system").await.unwrap_err(), "not found");
        assert_eq!(user_id(&pool, "Carol").await.unwrap_err(), "not found");

        // The ID that agents see outlives a name, also one that passes to another.
        let seen = db::short_user_id(&alice.id);
        let rename = |user: String, name| {
            let pool = pool.clone();
            async move { db::set_user_display_name(&pool, &user, name).await.unwrap() }
        };
        assert!(rename(alice.id.clone(), "Ada").await);
        assert_eq!(user_id(&pool, "Alice").await.unwrap_err(), "not found");
        assert!(rename(bob.id.clone(), "Alice").await);
        assert_eq!(user_id(&pool, "Alice").await.unwrap(), bob.id);
        assert_eq!(user_id(&pool, seen).await.unwrap(), alice.id);
        let named = db::create_user(&pool, seen).await.unwrap();
        let err = user_id(&pool, seen).await.unwrap_err();
        assert!(err.contains(&alice.id) && err.contains(&named.id), "{err}");
    }
}
