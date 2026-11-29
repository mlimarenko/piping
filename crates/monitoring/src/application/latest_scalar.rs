//! Bounded latest scalar projection for the fleet poller.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};

#[derive(Debug, Clone, Serialize)]
pub struct ScalarKey {
    pub device_id: Option<Uuid>,
    pub virtual_machine_id: Option<Uuid>,
    pub metric_query_id: Uuid,
}

#[derive(Debug, Clone, Serialize)]
pub struct LatestScalar {
    #[serde(flatten)]
    pub key: ScalarKey,
    pub query_source_id: Uuid,
    pub value_type: &'static str,
    pub text_value: Option<String>,
    pub number_value: Option<f64>,
    pub boolean_value: Option<bool>,
    pub label: Option<String>,
    pub observed_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

pub async fn generation(pool: &PgPool) -> Result<i64, AppError> {
    sqlx::query_scalar("SELECT generation FROM monitoring_search_generation WHERE singleton")
        .fetch_one(pool)
        .await
        .map_err(classify_sqlx_error_owned)
}

/// Replace successful host/query pairs only if no resolver input changed since
/// the tick began. Failed fetches do not supply keys and cannot refresh rows.
pub async fn write(
    pool: &PgPool,
    tick_generation: i64,
    tick_started_at: DateTime<Utc>,
    keys: &[ScalarKey],
    values: &[LatestScalar],
) -> Result<bool, AppError> {
    let mut tx = pool.begin().await.map_err(classify_sqlx_error_owned)?;
    let current: i64 = sqlx::query_scalar(
        "SELECT generation FROM monitoring_search_generation WHERE singleton FOR UPDATE",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)?;
    if current != tick_generation {
        return Ok(false);
    }
    sqlx::query(
        "DELETE FROM monitoring_latest_scalar WHERE generation <> $1 OR expires_at <= now()",
    )
    .bind(current)
    .execute(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)?;
    for chunk in keys.chunks(1000) {
        let keys = serde_json::to_value(chunk).map_err(|e| AppError::Internal(e.to_string()))?;
        sqlx::query(
        r#"DELETE FROM monitoring_latest_scalar s USING
        jsonb_to_recordset($1::jsonb) AS k(device_id uuid, virtual_machine_id uuid, metric_query_id uuid)
        WHERE s.metric_query_id = k.metric_query_id AND s.observed_at <= $2 AND
          ((k.device_id IS NOT NULL AND s.device_id = k.device_id) OR
           (k.virtual_machine_id IS NOT NULL AND s.virtual_machine_id = k.virtual_machine_id))"#,
    )
    .bind(keys)
    .bind(tick_started_at)
    .execute(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)?;
    }
    for chunk in values.chunks(1000) {
        let values = serde_json::to_value(chunk).map_err(|e| AppError::Internal(e.to_string()))?;
        sqlx::query(
            r#"INSERT INTO monitoring_latest_scalar
        (device_id, virtual_machine_id, metric_query_id, query_source_id, value_type,
         text_value, number_value, boolean_value, label, observed_at, expires_at, generation)
        SELECT device_id, virtual_machine_id, metric_query_id, query_source_id, value_type,
               text_value, number_value, boolean_value, label, observed_at, expires_at, $2
        FROM jsonb_to_recordset($1::jsonb) AS v(
          device_id uuid, virtual_machine_id uuid, metric_query_id uuid, query_source_id uuid,
          value_type text, text_value text, number_value double precision, boolean_value boolean,
          label text, observed_at timestamptz, expires_at timestamptz)
        WHERE expires_at > now()
        ON CONFLICT DO NOTHING"#,
        )
        .bind(values)
        .bind(current)
        .execute(&mut *tx)
        .await
        .map_err(classify_sqlx_error_owned)?;
    }
    tx.commit().await.map_err(classify_sqlx_error_owned)?;
    Ok(true)
}
