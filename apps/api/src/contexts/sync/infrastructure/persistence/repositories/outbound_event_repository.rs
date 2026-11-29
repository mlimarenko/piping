use chrono::{DateTime, Utc};
use sqlx::{PgExecutor, PgPool, Row};
use uuid::Uuid;

use super::super::local_inventory_target::{
    begin_domain_transaction, remove_binding, write_binding,
};
use super::repository::OutboundEventRepository;
use crate::contexts::sync::domain::{
    InventoryBinding, InventoryCommitAuthorisation, MappingRef, OutboundBindingChange,
};
use crate::contexts::sync::domain::{
    OutboundEvent, OutboundEventCounters, OutboundEventStatus, PendingSupersede,
};
use piping_inventory_domain::errors::AppError;

#[derive(Clone)]
pub struct SqlxOutboundEventRepository {
    pool: PgPool,
}

/// Aggregate outbound queue depth plus the age of the oldest deliverable event.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutboxQueueSnapshot {
    pub pending: i64,
    pub in_progress: i64,
    pub failed: i64,
    pub dead_letter: i64,
    pub oldest_pending_age_seconds: f64,
}

/// Read-only queue snapshot for the outbox worker's metrics sampling. One
/// aggregate query: per-status counts plus the oldest `pending`/`failed` row
/// age, coalesced to zero for an empty queue.
pub async fn outbox_queue_snapshot(pool: &sqlx::PgPool) -> Result<OutboxQueueSnapshot, AppError> {
    let row = sqlx::query(
        r#"
        SELECT
            COUNT(*) FILTER (WHERE status = 'pending') AS pending,
            COUNT(*) FILTER (WHERE status = 'in_progress') AS in_progress,
            COUNT(*) FILTER (WHERE status = 'failed') AS failed,
            COUNT(*) FILTER (WHERE status = 'dead_letter') AS dead_letter,
            COALESCE(
                EXTRACT(EPOCH FROM (
                    NOW() - MIN(created_at) FILTER (WHERE status IN ('pending', 'failed'))
                )),
                0
            )::double precision AS oldest_pending_age_seconds
        FROM sync_outbound_event
        "#,
    )
    .fetch_one(pool)
    .await?;

    Ok(OutboxQueueSnapshot {
        pending: row.try_get("pending")?,
        in_progress: row.try_get("in_progress")?,
        failed: row.try_get("failed")?,
        dead_letter: row.try_get("dead_letter")?,
        oldest_pending_age_seconds: row.try_get("oldest_pending_age_seconds")?,
    })
}

impl SqlxOutboundEventRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl OutboundEventRepository for SqlxOutboundEventRepository {
    async fn enqueue(&self, event: &OutboundEvent) -> Result<(), AppError> {
        let mut transaction = self.pool.begin().await?;
        self.enqueue_in_transaction(&mut transaction, event).await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn enqueue_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: &OutboundEvent,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO sync_outbound_event (
                id,
                source_id,
                resource_type,
                operation,
                payload,
                status,
                attempts,
                claim_id,
                claim_generation,
                next_attempt_at,
                processed_at,
                correlation_id,
                last_error,
                created_at,
                updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
            "#,
        )
        .bind(event.id)
        .bind(event.source_id)
        .bind(&event.resource_type)
        .bind(&event.operation)
        .bind(&event.payload)
        .bind(status_to_string(&event.status))
        .bind(event.attempts)
        .bind(event.claim_id)
        .bind(event.claim_generation)
        .bind(event.next_attempt_at)
        .bind(event.processed_at)
        .bind(event.correlation_id.as_deref())
        .bind(event.last_error.as_deref())
        .bind(event.created_at)
        .bind(Utc::now())
        .execute(&mut **transaction)
        .await?;

        Ok(())
    }

    async fn list_pending(&self, limit: usize) -> Result<Vec<OutboundEvent>, AppError> {
        let limit = limit as i64;
        let rows = sqlx::query(
            r#"
            SELECT id,
                   source_id,
                   resource_type,
                   operation,
                   payload,
                   status,
                   attempts,
                   claim_id,
                   claim_generation,
                   false AS recovered,
                   next_attempt_at,
                   processed_at,
                   correlation_id,
                   last_error,
                   created_at
            FROM sync_outbound_event
            WHERE (status IN ('pending', 'failed') AND (next_attempt_at IS NULL OR next_attempt_at <= NOW()))
               OR status = 'in_progress'
            ORDER BY created_at ASC
            LIMIT $1
            "#,
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(map_row).collect()
    }

    async fn claim(&self, event_id: Uuid) -> Result<Option<OutboundEvent>, AppError> {
        let claim_id = Uuid::now_v7();
        // A dispatcher can hold the event during I/O and still need another
        // pool connection for authorization. Recovery must not wait on it.
        let row = sqlx::query("WITH candidate AS (SELECT id, status='in_progress' AS recovered FROM sync_outbound_event WHERE id=$1 AND (status='in_progress' OR (status IN ('pending','failed') AND (next_attempt_at IS NULL OR next_attempt_at <= now()))) FOR UPDATE SKIP LOCKED) UPDATE sync_outbound_event e SET status='in_progress', claim_id=$2, claim_generation=e.claim_generation+1, updated_at=now() FROM candidate WHERE e.id=candidate.id RETURNING e.*,candidate.recovered")
            .bind(event_id).bind(claim_id).fetch_optional(&self.pool).await?;
        row.as_ref().map(map_row).transpose()
    }

    async fn begin_create_attempt(
        &self,
        event: &OutboundEvent,
        local_id: Uuid,
    ) -> Result<bool, AppError> {
        // The domain lease serialises this check with other creates. Attempts survive replay,
        // process failure and duplicate producers; only this owner records a possible POST.
        let result = sqlx::query("UPDATE sync_outbound_event SET attempts=attempts+1, updated_at=now() WHERE id=$1 AND status='in_progress' AND claim_id=$5 AND claim_generation=$6 AND attempts=0 AND NOT EXISTS (SELECT 1 FROM sync_outbound_event prior WHERE prior.source_id=$2 AND prior.resource_type=$3 AND lower(prior.operation)='create' AND prior.payload->>'local_id'=$4 AND prior.id<>$1 AND prior.attempts>0 AND prior.status<>'succeeded')")
            .bind(event.id).bind(event.source_id).bind(&event.resource_type).bind(local_id.to_string())
            .bind(event.claim_id).bind(event.claim_generation)
            .execute(&self.pool).await?;
        Ok(result.rows_affected() == 1)
    }

    async fn begin_site_update_attempt(
        &self,
        event: &OutboundEvent,
        binding: &InventoryBinding,
        mapping: &MappingRef,
        revision: i64,
        generation: i64,
        authorized_resolution: bool,
    ) -> Result<Option<serde_json::Value>, AppError> {
        let marker = serde_json::json!({
            "domain_id": binding.identity.domain_id,
            "local_id": binding.local_id,
            "external_id": binding.identity.external_id,
            "mapping_version": mapping.to_wire(),
            "revision": revision,
            "generation": generation,
            "claim_id": event.claim_id,
            "claim_generation": event.claim_generation,
            "authorized_resolution": authorized_resolution,
            "outcome": "possible"
        });
        let reserved =
            update_unattempted_site_signal(&self.pool, event, binding, mapping, Some(&marker))
                .await?;
        Ok(reserved.then_some(marker))
    }

    async fn lock_site_update_attempt(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: &OutboundEvent,
        marker: &serde_json::Value,
    ) -> Result<(), AppError> {
        let locked = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM sync_outbound_event
             WHERE id = $1 AND source_id = $2 AND status = 'in_progress'
               AND claim_id = $3 AND claim_generation = $4
               AND resource_type = $5 AND operation = $6
               AND payload = jsonb_set($7::jsonb, '{site_update_attempt}', $8::jsonb)
             FOR UPDATE SKIP LOCKED",
        )
        .bind(event.id)
        .bind(event.source_id)
        .bind(event.claim_id)
        .bind(event.claim_generation)
        .bind(&event.resource_type)
        .bind(&event.operation)
        .bind(&event.payload)
        .bind(marker)
        .fetch_optional(&mut **transaction)
        .await?;
        if locked.is_none() {
            return Err(AppError::Conflict(
                "Outbound site update attempt is no longer claimed".into(),
            ));
        }
        Ok(())
    }

    async fn finish_site_update_attempt(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: &OutboundEvent,
        confirmed: bool,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            r#"
            WITH finished AS (
                UPDATE sync_outbound_event
                SET payload = jsonb_set(payload, '{site_update_attempt,outcome}', to_jsonb($5::text)),
                    status = CASE WHEN $6 THEN 'succeeded' ELSE status END,
                    processed_at = CASE WHEN $6 THEN now() ELSE processed_at END,
                    last_error = CASE WHEN $6 THEN NULL ELSE last_error END,
                    updated_at = now()
                WHERE id = $1 AND source_id = $2 AND status = 'in_progress'
                  AND claim_id = $3::uuid AND claim_id IS NOT NULL AND claim_generation = $4::bigint
                  AND resource_type = 'dcim.sites' AND lower(operation) = 'update'
                  AND resource_type = $7 AND operation = $8
                  AND payload - 'site_update_attempt' = $9::jsonb
                  AND payload->'site_update_attempt'->>'outcome' = 'possible'
                  AND payload->'site_update_attempt'->>'claim_id' = $3::uuid::text
                  AND payload->'site_update_attempt'->>'claim_generation' = $4::bigint::text
                RETURNING id, payload->'site_update_attempt' AS marker
            ),
            reconciled AS (
                UPDATE sync_outbound_event AS prior
                SET payload = jsonb_set(
                        prior.payload, '{site_update_attempt}',
                        (prior.payload->'site_update_attempt')
                            || jsonb_build_object('outcome', 'reconciled', 'reconciled_by', finished.id)
                    ),
                    updated_at = now()
                FROM finished
                WHERE $6 AND finished.marker->'authorized_resolution' = 'true'::jsonb
                  AND prior.id <> finished.id
                  AND prior.resource_type = 'dcim.sites' AND lower(prior.operation) = 'update'
                  AND prior.payload->'site_update_attempt'->>'outcome' = 'possible'
                  AND prior.payload->'site_update_attempt'->>'domain_id' = finished.marker->>'domain_id'
                  AND prior.payload->'site_update_attempt'->>'local_id' = finished.marker->>'local_id'
                  AND prior.payload->'site_update_attempt'->>'external_id' = finished.marker->>'external_id'
                RETURNING prior.id
            )
            SELECT id FROM finished
            "#,
        )
        .bind(event.id)
        .bind(event.source_id)
        .bind(event.claim_id)
        .bind(event.claim_generation)
        .bind(if confirmed {
            "confirmed"
        } else {
            "not_applied"
        })
        .bind(confirmed)
        .bind(&event.resource_type)
        .bind(&event.operation)
        .bind(&event.payload)
        .fetch_optional(&mut **transaction)
        .await?;
        if result.is_none() {
            return Err(AppError::Conflict(
                "Outbound site update attempt is no longer claimed".into(),
            ));
        }
        Ok(())
    }

    async fn complete_unchanged_site_update(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: &OutboundEvent,
        binding: &InventoryBinding,
        mapping: &MappingRef,
    ) -> Result<bool, AppError> {
        update_unattempted_site_signal(&mut **transaction, event, binding, mapping, None).await
    }

    async fn supersede_unattempted_local(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        source_id: Uuid,
        resource_type: &str,
        local_id: Uuid,
    ) -> Result<PendingSupersede, AppError> {
        let attempted: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM sync_outbound_event WHERE source_id=$1 AND resource_type=$2 AND payload->>'local_id'=$3 AND lower(operation) IN ('create','update') AND status IN ('pending','failed','in_progress') AND (attempts > 0 OR claim_id IS NOT NULL))",
        )
        .bind(source_id)
        .bind(resource_type)
        .bind(local_id.to_string())
        .fetch_one(&mut **transaction)
        .await?;
        if attempted {
            return Ok(PendingSupersede::Attempted);
        }
        let superseded = sqlx::query(
            "UPDATE sync_outbound_event SET status='succeeded', processed_at=now(), last_error='SUPERSEDED_BY_NATIVE_DELETE', updated_at=now() WHERE source_id=$1 AND resource_type=$2 AND payload->>'local_id'=$3 AND lower(operation) IN ('create','update') AND status IN ('pending','failed') AND attempts=0 AND claim_id IS NULL",
        )
        .bind(source_id)
        .bind(resource_type)
        .bind(local_id.to_string())
        .execute(&mut **transaction)
        .await?
        .rows_affected();
        if superseded == 0 {
            Ok(PendingSupersede::None)
        } else {
            Ok(PendingSupersede::Superseded(superseded))
        }
    }

    async fn complete(
        &self,
        event: &OutboundEvent,
        change: OutboundBindingChange,
        authorisation: &dyn InventoryCommitAuthorisation,
    ) -> Result<(), AppError> {
        // `source_id` is the operational transport. Its durable domain is
        // resolved from the provider row and never inferred from that id.
        let domain_id = event_domain(&self.pool, event.source_id).await?;
        let mut transaction = begin_domain_transaction(&self.pool, domain_id).await?;
        let current_domain: Option<Uuid> =
            sqlx::query_scalar("SELECT domain_id FROM sync_provider WHERE id=$1 FOR SHARE")
                .bind(event.source_id)
                .fetch_optional(&mut *transaction)
                .await?;
        if current_domain != Some(domain_id) {
            return Err(AppError::Conflict(
                "outbound_event:provider_domain_changed".into(),
            ));
        }
        let row = sqlx::query("SELECT status FROM sync_outbound_event WHERE id=$1 AND claim_id=$2 AND claim_generation=$3 FOR UPDATE")
            .bind(event.id)
            .bind(event.claim_id)
            .bind(event.claim_generation)
            .fetch_one(&mut *transaction)
            .await?;
        if row.try_get::<String, _>("status")? != "in_progress" {
            return Err(AppError::Conflict(
                "Outbound event is no longer claimed".into(),
            ));
        }
        match change {
            OutboundBindingChange::None => {}
            OutboundBindingChange::Bind(binding) => {
                validate_event_binding(event, domain_id, &binding)?;
                write_binding(&mut transaction, &binding, None, None).await?;
            }
            OutboundBindingChange::Remove(binding) => {
                validate_event_binding(event, domain_id, &binding)?;
                remove_binding(&mut transaction, &binding).await?;
            }
        }
        sqlx::query("UPDATE sync_outbound_event SET status='succeeded', processed_at=now(), last_error=NULL, updated_at=now() WHERE id=$1")
            .bind(event.id).execute(&mut *transaction).await?;
        authorisation.ensure_owned().await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn mark_failed(
        &self,
        event: &OutboundEvent,
        attempts: i32,
        next_attempt_at: Option<DateTime<Utc>>,
        last_error: Option<&str>,
    ) -> Result<(), AppError> {
        let status = if next_attempt_at.is_some() {
            "failed"
        } else {
            "dead_letter"
        };
        let result = sqlx::query(
            r#"
            UPDATE sync_outbound_event
            SET status = $2,
                attempts = GREATEST(attempts, $3),
                next_attempt_at = $4,
                last_error = $5,
                processed_at = CASE WHEN $2 = 'dead_letter' THEN NOW() ELSE processed_at END,
                updated_at = NOW()
            WHERE id = $1 AND status = 'in_progress' AND claim_id=$6 AND claim_generation=$7
            "#,
        )
        .bind(event.id)
        .bind(status)
        .bind(attempts)
        .bind(next_attempt_at)
        .bind(last_error)
        .bind(event.claim_id)
        .bind(event.claim_generation)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(
                "Outbound event is no longer claimed".to_string(),
            ));
        }
        Ok(())
    }

    async fn replay_dead_letter(&self, source_id: Uuid, limit: usize) -> Result<usize, AppError> {
        let limit = limit as i64;
        let result = sqlx::query(
            r#"
            WITH selected AS (
                SELECT id
                FROM sync_outbound_event
                WHERE source_id = $1
                  AND status = 'dead_letter'
                  AND NOT (
                      resource_type = 'dcim.sites' AND lower(operation) = 'update'
                      AND (COALESCE(payload ? 'site_update_attempt', false)
                           OR COALESCE(last_error LIKE 'FRESH_OBSERVATION_REQUIRED:%', false))
                  )
                ORDER BY updated_at ASC
                LIMIT $2
            )
            UPDATE sync_outbound_event AS events
            SET status = 'pending',
                next_attempt_at = NULL,
                processed_at = NULL,
                updated_at = NOW()
            FROM selected
            WHERE events.id = selected.id AND events.status = 'dead_letter'
              AND NOT (
                  events.resource_type = 'dcim.sites' AND lower(events.operation) = 'update'
                  AND (COALESCE(events.payload ? 'site_update_attempt', false)
                       OR COALESCE(events.last_error LIKE 'FRESH_OBSERVATION_REQUIRED:%', false))
              )
            "#,
        )
        .bind(source_id)
        .bind(limit)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() as usize)
    }

    async fn get_counters(&self, source_id: Uuid) -> Result<OutboundEventCounters, AppError> {
        let row = sqlx::query(
            r#"
            SELECT
                COUNT(*) FILTER (WHERE status IN ('pending', 'in_progress')) AS pending_count,
                COUNT(*) FILTER (WHERE status IN ('failed', 'dead_letter')) AS failed_count,
                MAX(processed_at) FILTER (WHERE status = 'succeeded') AS last_successful_outbound_at
            FROM sync_outbound_event
            WHERE source_id = $1
            "#,
        )
        .bind(source_id)
        .fetch_one(&self.pool)
        .await?;

        Ok(OutboundEventCounters {
            pending_count: row.try_get::<i64, _>("pending_count")?,
            failed_count: row.try_get::<i64, _>("failed_count")?,
            last_successful_outbound_at: row
                .try_get::<Option<DateTime<Utc>>, _>("last_successful_outbound_at")?,
        })
    }
}

/// Reserving a PATCH and settling a no-op require the same unattempted claim.
/// Only a marked, authorized resolution may proceed past another possible attempt.
async fn update_unattempted_site_signal<'e>(
    executor: impl PgExecutor<'e>,
    event: &OutboundEvent,
    binding: &InventoryBinding,
    mapping: &MappingRef,
    marker: Option<&serde_json::Value>,
) -> Result<bool, AppError> {
    validate_event_binding(event, binding.identity.domain_id, binding)?;
    let result = sqlx::query(
        r#"
        UPDATE sync_outbound_event AS e
        SET payload = CASE WHEN $8::jsonb IS NULL THEN e.payload
                      ELSE jsonb_set(e.payload, '{site_update_attempt}', $8::jsonb) END,
            status = CASE WHEN $8::jsonb IS NULL THEN 'succeeded' ELSE e.status END,
            processed_at = CASE WHEN $8::jsonb IS NULL THEN now() ELSE e.processed_at END,
            last_error = CASE WHEN $8::jsonb IS NULL THEN NULL ELSE e.last_error END,
            updated_at = now()
        WHERE e.id = $1 AND e.source_id = $2 AND e.status = 'in_progress'
          AND e.claim_id = $3 AND e.claim_id IS NOT NULL AND e.claim_generation = $4
          AND e.resource_type = 'dcim.sites' AND lower(e.operation) = 'update'
          AND e.resource_type = $5 AND e.operation = $6 AND e.payload = $7::jsonb
          AND jsonb_typeof(e.payload) = 'object'
          AND e.payload->>'local_id' = $9 AND e.payload->>'mapping_version' = $10
          AND NOT (e.payload ? 'site_update_attempt')
          AND (COALESCE($8::jsonb->'authorized_resolution' = 'true'::jsonb, false) OR NOT EXISTS (
              SELECT 1 FROM sync_outbound_event AS prior
              WHERE prior.id <> e.id
                AND prior.resource_type = 'dcim.sites' AND lower(prior.operation) = 'update'
                AND prior.payload->'site_update_attempt'->>'outcome' = 'possible'
                AND prior.payload->'site_update_attempt'->>'domain_id' = $11
                AND prior.payload->'site_update_attempt'->>'local_id' = $9
                AND prior.payload->'site_update_attempt'->>'external_id' = $12
          ))
        "#,
    )
    .bind(event.id)
    .bind(event.source_id)
    .bind(event.claim_id)
    .bind(event.claim_generation)
    .bind(&event.resource_type)
    .bind(&event.operation)
    .bind(&event.payload)
    .bind(marker)
    .bind(binding.local_id.to_string())
    .bind(mapping.to_wire())
    .bind(binding.identity.domain_id.to_string())
    .bind(&binding.identity.external_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// The durable domain of one operational transport.
async fn event_domain(pool: &PgPool, source_id: Uuid) -> Result<Uuid, AppError> {
    sqlx::query_scalar::<_, Uuid>("SELECT domain_id FROM sync_provider WHERE id=$1")
        .bind(source_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::Conflict("outbound_event:provider_domain_unavailable".into()))
}

fn validate_event_binding(
    event: &OutboundEvent,
    domain_id: Uuid,
    binding: &crate::contexts::sync::domain::InventoryBinding,
) -> Result<(), AppError> {
    let local_id = event
        .payload
        .get("local_id")
        .and_then(serde_json::Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok());
    if domain_id.is_nil()
        || binding.identity.domain_id != domain_id
        || binding.identity.entity.source_key() != event.resource_type
        || Some(binding.local_id) != local_id
    {
        return Err(AppError::Validation(
            "Outbound binding does not match event identity".into(),
        ));
    }
    Ok(())
}

fn map_row(row: &sqlx::postgres::PgRow) -> Result<OutboundEvent, AppError> {
    let status: String = row.try_get("status")?;
    Ok(OutboundEvent {
        id: row.try_get("id")?,
        source_id: row.try_get("source_id")?,
        resource_type: row.try_get("resource_type")?,
        operation: row.try_get("operation")?,
        payload: row.try_get("payload")?,
        status: parse_status(&status)?,
        attempts: row.try_get("attempts")?,
        claim_id: row.try_get("claim_id")?,
        claim_generation: row.try_get("claim_generation")?,
        recovered: row.try_get("recovered")?,
        next_attempt_at: row.try_get("next_attempt_at")?,
        processed_at: row.try_get("processed_at")?,
        correlation_id: row.try_get("correlation_id")?,
        last_error: row.try_get("last_error")?,
        created_at: row.try_get("created_at")?,
    })
}

fn parse_status(value: &str) -> Result<OutboundEventStatus, AppError> {
    match value {
        "pending" => Ok(OutboundEventStatus::Pending),
        "in_progress" => Ok(OutboundEventStatus::InProgress),
        "succeeded" => Ok(OutboundEventStatus::Succeeded),
        "failed" => Ok(OutboundEventStatus::Failed),
        "dead_letter" => Ok(OutboundEventStatus::DeadLetter),
        other => Err(AppError::Validation(format!(
            "Unknown outbound event status '{}'",
            other
        ))),
    }
}

fn status_to_string(status: &OutboundEventStatus) -> &'static str {
    match status {
        OutboundEventStatus::Pending => "pending",
        OutboundEventStatus::InProgress => "in_progress",
        OutboundEventStatus::Succeeded => "succeeded",
        OutboundEventStatus::Failed => "failed",
        OutboundEventStatus::DeadLetter => "dead_letter",
    }
}
