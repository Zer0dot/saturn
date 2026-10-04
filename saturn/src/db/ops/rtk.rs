use serde::Serialize;
use sqlx::SqlitePool;

#[derive(Clone)]
pub struct RtkObservation {
    pub id: String,
    pub filter: &'static str,
    pub input_bytes: usize,
    pub output_bytes: usize,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct CanvasRtkSavings {
    pub canvas_id: String,
    pub observations: u64,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub estimated_saved_tokens: u64,
}

pub async fn record_rtk_observation(
    pool: &SqlitePool,
    observation: &RtkObservation,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO rtk_observations (id, filter, input_bytes, output_bytes, created_at) \
         VALUES (?, ?, ?, ?, ?) ON CONFLICT(id) DO NOTHING",
    )
    .bind(&observation.id)
    .bind(observation.filter)
    .bind(observation.input_bytes as i64)
    .bind(observation.output_bytes as i64)
    .bind(chrono::Utc::now().timestamp())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get_canvas_rtk_savings(pool: &SqlitePool) -> Result<CanvasRtkSavings, sqlx::Error> {
    let (canvas_id, observations, input_bytes, output_bytes, saved): (String, i64, i64, i64, i64) =
        sqlx::query_as(
            "SELECT canvas_id, observations, input_bytes, output_bytes, saved \
             FROM rtk_canvas CROSS JOIN (SELECT COUNT(*) AS observations, \
             COALESCE(SUM(input_bytes), 0) AS input_bytes, \
             COALESCE(SUM(output_bytes), 0) AS output_bytes, \
             COALESCE(SUM((input_bytes + 3) / 4 - (output_bytes + 3) / 4), 0) AS saved \
             FROM rtk_observations) WHERE singleton = 1",
        )
        .fetch_one(pool)
        .await?;
    Ok(CanvasRtkSavings {
        canvas_id,
        observations: observations as u64,
        input_bytes: input_bytes as u64,
        output_bytes: output_bytes as u64,
        estimated_saved_tokens: saved as u64,
    })
}
