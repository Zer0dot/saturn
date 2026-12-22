//! Credentials owned by the sentinel system user: rows in `user_credentials`,
//! one per name (`(owner_user_id, name)` is UNIQUE).

use super::users::SYSTEM_USER_ID;
use super::{new_id, now};
use crate::credentials::{encrypt, CredentialKey};
use sqlx::SqlitePool;

/// Encrypted system credentials whose name starts with `prefix`; callers
/// filter by name before decrypting.
pub(super) async fn system_credentials(
    pool: &SqlitePool,
    prefix: &str,
) -> Result<Vec<(String, Vec<u8>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT name, encrypted_value FROM user_credentials WHERE owner_user_id = ? AND name LIKE ?",
    )
    .bind(SYSTEM_USER_ID)
    .bind(format!("{prefix}%"))
    .fetch_all(pool)
    .await
}

/// Encrypt and upsert a system credential; the original `created_at` is kept
/// so the UI's "set at <time>" doesn't bounce on re-POST.
pub(super) async fn upsert_system_credential(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    name: &str,
    plaintext: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO user_credentials (id, owner_user_id, name, encrypted_value, created_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(owner_user_id, name) DO UPDATE SET encrypted_value = excluded.encrypted_value",
    )
    .bind(new_id())
    .bind(SYSTEM_USER_ID)
    .bind(name)
    .bind(encrypt(credential_key, plaintext))
    .bind(now())
    .execute(pool)
    .await?;
    Ok(())
}

/// `true` if a row was removed.
pub(super) async fn delete_system_credential(
    pool: &SqlitePool,
    name: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM user_credentials WHERE owner_user_id = ? AND name = ?")
        .bind(SYSTEM_USER_ID)
        .bind(name)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saving_again_replaces_the_value_and_keeps_created_at() {
        let pool = crate::test_support::pool().await;
        let key = CredentialKey::from_secret("k");
        upsert_system_credential(&pool, &key, "groq", "old")
            .await
            .unwrap();
        sqlx::query("UPDATE user_credentials SET created_at = 7")
            .execute(&pool)
            .await
            .unwrap();
        upsert_system_credential(&pool, &key, "groq", "new")
            .await
            .unwrap();

        let rows: Vec<(Vec<u8>, i64)> =
            sqlx::query_as("SELECT encrypted_value, created_at FROM user_credentials")
                .fetch_all(&pool)
                .await
                .unwrap();
        let [(value, created_at)] = rows.as_slice() else {
            panic!("expected one row, got {}", rows.len());
        };
        assert_eq!(crate::credentials::decrypt(&key, value).unwrap(), "new");
        assert_eq!(*created_at, 7);
    }
}
