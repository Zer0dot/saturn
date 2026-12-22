//! Helpers shared across the REST suites.

use sqlx::SqlitePool;

pub(crate) async fn user_id(pool: &SqlitePool, name: &str) -> String {
    let user = saturn::db::get_user_by_name(pool, name).await.unwrap();
    user.expect("user exists").id
}
