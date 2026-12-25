//! Content-addressed media that history rows name instead of embedding.
use super::now;
use crate::prefix::media::{MediaBlob, SCHEME};
use sqlx::{SqliteExecutor, SqlitePool};
use std::collections::HashSet;

/// Stores `blob`, or renews it when its bytes are already there.
pub async fn put_media_blob<'e>(
    executor: impl SqliteExecutor<'e>,
    blob: &MediaBlob,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO media_blobs (sha256, mime, bytes, created_at) VALUES (?, ?, ?, ?)
         ON CONFLICT(sha256) DO UPDATE SET created_at = excluded.created_at",
    )
    .bind(&blob.sha256)
    .bind(&blob.mime)
    .bind(&blob.bytes)
    .bind(now())
    .execute(executor)
    .await?;
    Ok(())
}

/// The stored blobs among `digests`; a missing one is left out.
pub async fn media_blobs(
    pool: &SqlitePool,
    digests: &[String],
) -> Result<Vec<MediaBlob>, sqlx::Error> {
    sqlx::query_as(
        "SELECT sha256, mime, bytes FROM media_blobs
         WHERE sha256 IN (SELECT value FROM json_each(?))",
    )
    .bind(sqlx::types::Json(digests))
    .fetch_all(pool)
    .await
}

/// Deletes blobs stored before `stored_before` that no history row names.
/// Rows are read without the write lock, so the cutoff must lie in the past:
/// storing the same bytes again renews `created_at` and keeps the blob.
pub async fn sweep_media_blobs(pool: &SqlitePool, stored_before: i64) -> Result<u64, sqlx::Error> {
    use futures::TryStreamExt;
    let old: Vec<String> =
        sqlx::query_scalar("SELECT sha256 FROM media_blobs WHERE created_at < ?")
            .bind(stored_before)
            .fetch_all(pool)
            .await?;
    let mut unused: HashSet<String> = old.into_iter().collect();
    if unused.is_empty() {
        return Ok(0);
    }
    let mut rows = sqlx::query_scalar::<_, String>(
        "SELECT message_json FROM agent_history WHERE instr(message_json, ?)",
    )
    .bind(SCHEME)
    .fetch(pool);
    while let Some(json) = rows.try_next().await? {
        for tail in json.split(SCHEME).skip(1) {
            tail.get(..64).map(|digest| unused.remove(digest));
        }
    }
    drop(rows);
    let deleted = sqlx::query(
        "DELETE FROM media_blobs WHERE created_at < ?
         AND sha256 IN (SELECT value FROM json_each(?))",
    )
    .bind(stored_before)
    .bind(sqlx::types::Json(&unused))
    .execute(pool)
    .await?;
    Ok(deleted.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, test_support};
    use genai::chat::{ChatMessage, ContentPart};

    async fn age(pool: &SqlitePool, sha256: &str) -> i64 {
        sqlx::query_scalar("SELECT created_at FROM media_blobs WHERE sha256 = ?")
            .bind(sha256)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_blob_lives_while_a_row_names_it_and_for_a_grace_after_its_last_store() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "a").await.id;
        let mut stored = Vec::new();
        for encoded in ["aGVsbG8=", "d29ybGQ=", "cmVuZXc="] {
            let part = ContentPart::from_binary_base64("image/png", encoded, None);
            let mut message = ChatMessage::user(part);
            let blob = crate::prefix::media::detach(&mut message).remove(0);
            put_media_blob(&pool, &blob).await.unwrap();
            stored.push((message, blob));
        }
        sqlx::query("UPDATE media_blobs SET created_at = 10")
            .execute(&pool)
            .await
            .unwrap();
        let (named, renewed) = (&stored[0], &stored[2].1);
        db::append_history_message(&pool, &id, &named.0, None, None)
            .await
            .unwrap();
        put_media_blob(&pool, renewed).await.unwrap();
        assert!(age(&pool, &renewed.sha256).await > 10);

        assert_eq!(sweep_media_blobs(&pool, 10).await.unwrap(), 0, "too young");
        assert_eq!(sweep_media_blobs(&pool, 11).await.unwrap(), 1);
        let digests: Vec<_> = stored.iter().map(|(_, b)| b.sha256.clone()).collect();
        let mut kept = media_blobs(&pool, &digests).await.unwrap();
        kept.sort_by_key(|blob| digests.iter().position(|d| *d == blob.sha256));
        assert_eq!(kept, [named.1.clone(), renewed.clone()]);
        assert!(media_blobs(&pool, &[]).await.unwrap().is_empty());
    }
}
