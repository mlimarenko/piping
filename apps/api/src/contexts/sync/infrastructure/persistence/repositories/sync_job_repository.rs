use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use super::repository::{CensusCandidateBatch, SyncJobListRow, SyncJobPage, SyncJobRepository};
use crate::contexts::sync::domain::{SyncJob, SyncJobStep, SyncStatus, SyncStepStatus};
use piping_inventory_domain::errors::AppError;

#[derive(Clone)]
pub struct SqlxSyncJobRepository {
    pool: PgPool,
}

/// Write one job step inside the caller's transaction.
///
/// The same `(job_id, step_key)` upsert as [`SyncJobRepository::upsert_step`],
/// but bound to a transaction the caller commits. A step that must be durable
/// together with the job row it describes — or that must survive the rollback
/// of an unrelated transaction — cannot be written through the pool.
pub(crate) async fn write_step(
    transaction: &mut Transaction<'_, Postgres>,
    step: &SyncJobStep,
) -> Result<(), AppError> {
    sqlx::query(
        r#"
        INSERT INTO sync_job_step (
            id,
            job_id,
            step_key,
            status,
            progress_current,
            progress_total,
            started_at,
            finished_at,
            metadata
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
        ON CONFLICT (job_id, step_key)
        DO UPDATE SET
            status = EXCLUDED.status,
            progress_current = EXCLUDED.progress_current,
            progress_total = EXCLUDED.progress_total,
            started_at = COALESCE(sync_job_step.started_at, EXCLUDED.started_at),
            finished_at = EXCLUDED.finished_at,
            metadata = EXCLUDED.metadata
        "#,
    )
    .bind(step.id)
    .bind(step.job_id)
    .bind(&step.step_key)
    .bind(step_status_to_string(&step.status))
    .bind(step.progress_current)
    .bind(step.progress_total)
    .bind(step.started_at)
    .bind(step.finished_at)
    .bind(&step.metadata)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

impl SqlxSyncJobRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Mark an unfinished job failed without overwriting an ambiguous commit.
    pub async fn fail_if_running(&self, job: &SyncJob) -> Result<Option<SyncJob>, AppError> {
        let row = sqlx::query!(
            "UPDATE sync_job SET status = 'failed', finished_at = $2, stats = $3 WHERE id = $1 AND status IN ('queued', 'running') RETURNING id, provider_id, mapping_version, status, started_at, finished_at, stats",
            job.id, job.finished_at, &job.stats,
        ).fetch_optional(&self.pool).await?;
        row.map(|row| {
            Ok(SyncJob {
                id: row.id,
                provider_id: row.provider_id,
                mapping_version: row.mapping_version,
                status: parse_status(&row.status)?,
                started_at: row.started_at,
                finished_at: row.finished_at,
                stats: row.stats,
            })
        })
        .transpose()
    }
}

impl SyncJobRepository for SqlxSyncJobRepository {
    async fn list_for_provider(
        &self,
        provider_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> Result<Option<SyncJobPage>, AppError> {
        if !(1..=100).contains(&limit) || offset < 0 {
            return Err(AppError::Validation("Invalid pagination".into()));
        }
        let rows = sqlx::query(
            r#"
            SELECT counts.total, page.id, page.mapping_version, page.status,
                   page.started_at, page.finished_at
            FROM sync_provider provider
            CROSS JOIN LATERAL (
                SELECT COUNT(*) AS total FROM sync_job WHERE provider_id = provider.id
            ) counts
            LEFT JOIN LATERAL (
                SELECT id, mapping_version, status, started_at, finished_at
                FROM sync_job WHERE provider_id = provider.id
                ORDER BY id DESC LIMIT $2 OFFSET $3
            ) page ON TRUE
            WHERE provider.id = $1
            ORDER BY page.id DESC
            "#,
        )
        .bind(provider_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        let Some(first) = rows.first() else {
            return Ok(None);
        };
        let total = first.try_get("total")?;
        let mut items = Vec::new();
        for row in rows {
            let id: Option<Uuid> = row.try_get("id")?;
            if let Some(id) = id {
                items.push(SyncJobListRow {
                    id,
                    mapping_version: row.try_get("mapping_version")?,
                    status: row.try_get("status")?,
                    started_at: row.try_get("started_at")?,
                    finished_at: row.try_get("finished_at")?,
                });
            }
        }
        Ok(Some(SyncJobPage { items, total }))
    }

    async fn create(&self, job: SyncJob) -> Result<SyncJob, AppError> {
        let row = sqlx::query(
            r#"
            INSERT INTO sync_job (
                id, provider_id, mapping_version, status,
                started_at, finished_at, stats
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            RETURNING id, provider_id, mapping_version, status,
                      started_at, finished_at, stats
            "#,
        )
        .bind(job.id)
        .bind(job.provider_id)
        .bind(&job.mapping_version)
        .bind(status_to_string(&job.status))
        .bind(job.started_at)
        .bind(job.finished_at)
        .bind(&job.stats)
        .fetch_one(&self.pool)
        .await?;

        map_row_to_sync_job(&row)
    }

    async fn update(&self, job: SyncJob) -> Result<SyncJob, AppError> {
        let row = sqlx::query(
            r#"
            UPDATE sync_job
            SET status = $2,
                started_at = $3,
                finished_at = $4,
                stats = $5
            WHERE id = $1
            RETURNING id, provider_id, mapping_version, status,
                      started_at, finished_at, stats
            "#,
        )
        .bind(job.id)
        .bind(status_to_string(&job.status))
        .bind(job.started_at)
        .bind(job.finished_at)
        .bind(&job.stats)
        .fetch_one(&self.pool)
        .await?;

        map_row_to_sync_job(&row)
    }

    async fn get_by_id(&self, _job_id: Uuid) -> Result<Option<SyncJob>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT id, provider_id, mapping_version, status,
                   started_at, finished_at, stats
            FROM sync_job
            WHERE id = $1
            "#,
        )
        .bind(_job_id)
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(row) => map_row_to_sync_job(&row).map(Some),
            None => Ok(None),
        }
    }

    async fn latest_for_provider(&self, provider_id: Uuid) -> Result<Option<SyncJob>, AppError> {
        // `id` is UUIDv7, so ordering by it is the durable "most recent"
        // ordering even before the job has a started_at.
        let row = sqlx::query(
            r#"
            SELECT id, provider_id, mapping_version, status,
                   started_at, finished_at, stats
            FROM sync_job
            WHERE provider_id = $1
            ORDER BY id DESC
            LIMIT 1
            "#,
        )
        .bind(provider_id)
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(row) => map_row_to_sync_job(&row).map(Some),
            None => Ok(None),
        }
    }

    async fn confirmed_census_candidates(
        &self,
        provider_id: Uuid,
        mapping_version: &str,
        limit: i64,
    ) -> Result<CensusCandidateBatch, AppError> {
        // Coarse predicate only: the completed live traversal of this area whose
        // receipt withheld nothing. The array length is checked behind a `CASE`
        // type guard, so a wrong shape is skipped instead of raising. Statistics
        // are read as text and decoded per row, because one unreadable receipt
        // must not abort the candidates that follow it. The canonical typed
        // projection decides which candidate actually proves a census.
        let rows = sqlx::query(
            r#"
            SELECT id, provider_id, mapping_version, status,
                   started_at, finished_at, stats::text AS stats
            FROM sync_job
            WHERE provider_id = $1
              AND mapping_version = $2
              AND status = 'completed'
              AND finished_at IS NOT NULL
              AND stats #>> '{origin,kind}' = 'live_traversal'
              AND CASE
                    WHEN jsonb_typeof(stats #> '{origin,receipt,traversed}') = 'array'
                     AND jsonb_typeof(stats #> '{origin,receipt,counts}') = 'array'
                     AND jsonb_typeof(stats #> '{origin,receipt,withheld}') = 'array'
                    THEN jsonb_array_length(stats #> '{origin,receipt,withheld}') = 0
                    ELSE false
                  END
            ORDER BY finished_at DESC, id DESC
            LIMIT $3
            "#,
        )
        .bind(provider_id)
        .bind(mapping_version)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        let scanned = rows.len();
        let mut jobs = Vec::with_capacity(scanned);
        for row in &rows {
            let raw: String = row.try_get("stats")?;
            // A receipt this shape cannot parse is skipped: it proves nothing,
            // and it must not abort the candidates that follow it.
            let Ok(stats) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            jobs.push(map_row_to_sync_job_with_stats(row, stats)?);
        }
        Ok(CensusCandidateBatch { scanned, jobs })
    }

    async fn upsert_step(&self, step: SyncJobStep) -> Result<SyncJobStep, AppError> {
        let row = sqlx::query(
            r#"
            INSERT INTO sync_job_step (
                id,
                job_id,
                step_key,
                status,
                progress_current,
                progress_total,
                started_at,
                finished_at,
                metadata
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
            ON CONFLICT (job_id, step_key)
            DO UPDATE SET
                status = EXCLUDED.status,
                progress_current = EXCLUDED.progress_current,
                progress_total = EXCLUDED.progress_total,
                started_at = COALESCE(sync_job_step.started_at, EXCLUDED.started_at),
                finished_at = EXCLUDED.finished_at,
                metadata = EXCLUDED.metadata
            RETURNING id, job_id, step_key, status, progress_current, progress_total, started_at,
                      finished_at, metadata
            "#,
        )
        .bind(step.id)
        .bind(step.job_id)
        .bind(&step.step_key)
        .bind(step_status_to_string(&step.status))
        .bind(step.progress_current)
        .bind(step.progress_total)
        .bind(step.started_at)
        .bind(step.finished_at)
        .bind(&step.metadata)
        .fetch_one(&self.pool)
        .await?;

        map_row_to_sync_job_step(&row)
    }
}

fn map_row_to_sync_job(row: &sqlx::postgres::PgRow) -> Result<SyncJob, AppError> {
    let stats: serde_json::Value = row.try_get("stats")?;
    map_row_to_sync_job_with_stats(row, stats)
}

/// Map one job row whose statistics the caller decoded.
fn map_row_to_sync_job_with_stats(
    row: &sqlx::postgres::PgRow,
    stats: serde_json::Value,
) -> Result<SyncJob, AppError> {
    let status: String = row.try_get("status")?;
    let status = parse_status(&status)?;

    Ok(SyncJob {
        id: row.try_get("id")?,
        provider_id: row.try_get("provider_id")?,
        mapping_version: row.try_get("mapping_version")?,
        status,
        started_at: row.try_get("started_at")?,
        finished_at: row.try_get("finished_at")?,
        stats,
    })
}

fn map_row_to_sync_job_step(row: &sqlx::postgres::PgRow) -> Result<SyncJobStep, AppError> {
    let status: String = row.try_get("status")?;
    let status = parse_step_status(&status)?;

    Ok(SyncJobStep {
        id: row.try_get("id")?,
        job_id: row.try_get("job_id")?,
        step_key: row.try_get("step_key")?,
        status,
        progress_current: row.try_get("progress_current")?,
        progress_total: row.try_get("progress_total")?,
        started_at: row.try_get("started_at")?,
        finished_at: row.try_get("finished_at")?,
        metadata: row.try_get("metadata")?,
    })
}

fn status_to_string(status: &SyncStatus) -> String {
    match status {
        SyncStatus::Queued => "queued",
        SyncStatus::Running => "running",
        SyncStatus::Completed => "completed",
        SyncStatus::Failed => "failed",
    }
    .to_string()
}

fn step_status_to_string(status: &SyncStepStatus) -> String {
    match status {
        SyncStepStatus::Queued => "queued",
        SyncStepStatus::Running => "running",
        SyncStepStatus::Completed => "completed",
        SyncStepStatus::Failed => "failed",
    }
    .to_string()
}

fn parse_status(status: &str) -> Result<SyncStatus, AppError> {
    match status {
        "queued" => Ok(SyncStatus::Queued),
        "running" => Ok(SyncStatus::Running),
        "completed" => Ok(SyncStatus::Completed),
        "failed" => Ok(SyncStatus::Failed),
        _ => Err(AppError::Validation(format!(
            "Unknown sync status '{}'",
            status
        ))),
    }
}

fn parse_step_status(status: &str) -> Result<SyncStepStatus, AppError> {
    match status {
        "queued" => Ok(SyncStepStatus::Queued),
        "running" => Ok(SyncStepStatus::Running),
        "completed" => Ok(SyncStepStatus::Completed),
        "failed" => Ok(SyncStepStatus::Failed),
        _ => Err(AppError::Validation(format!(
            "Unknown sync step status '{}'",
            status
        ))),
    }
}
