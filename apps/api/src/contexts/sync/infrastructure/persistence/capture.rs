//! Transactional capture persistence. Native delete assessment remains owned by
//! the inventory delete guard; capture never probes by deleting or detaches secrets.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::contexts::sync::domain::capture::{
    CaptureDestination, CaptureOperation, CapturedChange, drop_row_trigger_ddl,
    junction_capture_targets, row_capture_targets, row_trigger_ddl,
};
use crate::contexts::sync::domain::{
    InventoryEntity, MappingRef, Provider, ProviderType, model_matches_source_entity,
};
use piping_inventory_domain::errors::AppError;

const CAPTURE_COLUMNS: &str = "id, transaction_id, source_entity, local_id, operation, \
    first_preimage, final_state, junction_preimages, junction_final_states, has_junction_changes, \
    origin, actor_id, correlation_id, created_at, coalesced_at";

/// With the inventory row and domain locked, an undispatched native edit
/// cannot appear, disappear or acquire a generation after this observation.
pub(crate) async fn pending_native_modified_at(
    transaction: &mut Transaction<'_, Postgres>,
    entity: InventoryEntity,
    local_id: Uuid,
) -> Result<Option<DateTime<Utc>>, AppError> {
    Ok(sqlx::query_scalar(
        "SELECT max(coalesced_at) FROM sync_captured_change
         WHERE source_entity=$1 AND local_id=$2 AND origin='native' AND operation <> 'noop'",
    )
    .bind(entity.source_key())
    .bind(local_id)
    .fetch_one(&mut **transaction)
    .await?)
}

async fn execute_trigger_ddl(
    transaction: &mut Transaction<'_, Postgres>,
    ddl: String,
) -> Result<(), AppError> {
    // Callers generate DDL exclusively from the closed catalogue, not from a
    // provider, mapping document or request. Trigger names are fixed or hashed.
    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl.as_str()))
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

#[derive(Default)]
pub struct SqlxCapturedChangeRepository;

impl SqlxCapturedChangeRepository {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// A binding never falls back to another source. Unbound rows select only
    /// providers with an active bidirectional mapping for this specific entity:
    /// push-only mappings cannot carry the reconciliation this delivery performs
    /// and stay retained instead of becoming unexecutable queued work.
    pub async fn resolve_destination(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        entity: InventoryEntity,
        local_id: Uuid,
    ) -> Result<CaptureDestination, AppError> {
        let meta = entity
            .meta()
            .ok_or_else(|| AppError::Validation("capture:not_a_row".into()))?;
        let model = format!("{}.{}", meta.content_type.0, meta.content_type.1);
        let bound_domain: Option<Uuid> = sqlx::query_scalar(
            "SELECT domain_id FROM sync_inventory_binding WHERE source_entity=$1 AND target_entity=$2 AND local_id=$3",
        )
        .bind(entity.source_key())
        .bind(entity.target_key())
        .bind(local_id)
        .fetch_optional(&mut **transaction)
        .await?;
        let rows = sqlx::query(
            "SELECT p.id,p.domain_id,p.name,p.config,p.is_enabled,mc.logical_id,mc.version_id,em.source_entity \
             FROM sync_provider p JOIN mapping_configurations mc ON mc.source_provider_id=p.id \
             JOIN entity_mappings em ON em.mapping_config_logical_id=mc.logical_id AND em.mapping_config_version_id=mc.version_id \
             WHERE p.provider_type='netbox' AND mc.target_provider_id IS NULL AND mc.status='active' \
               AND mc.direction='bidirectional' AND em.enabled AND em.target_entity=$1 \
             FOR SHARE OF p,mc,em",
        ).bind(entity.target_key()).fetch_all(&mut **transaction).await?;
        let mut candidates = Vec::new();
        for row in rows {
            let provider = Provider {
                id: row.try_get("id")?,
                domain_id: row.try_get("domain_id")?,
                name: row.try_get("name")?,
                provider_type: ProviderType::Netbox,
                config: row.try_get("config")?,
                is_enabled: row.try_get("is_enabled")?,
            };
            let source: String = row.try_get("source_entity")?;
            if !provider.is_enabled
                || !provider.allows_remote_writes()
                || !model_matches_source_entity(&source, &model)
                || bound_domain.is_some_and(|domain_id| domain_id != provider.domain_id)
            {
                continue;
            }
            let candidate = (
                provider.id,
                MappingRef::new(row.try_get("logical_id")?, row.try_get("version_id")?),
            );
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
        match candidates.as_slice() {
            [(provider_id, mapping)] => Ok(CaptureDestination::Ready {
                provider_id: *provider_id,
                mapping: mapping.clone(),
            }),
            [] => Ok(match bound_domain {
                Some(domain_id) => CaptureDestination::BoundUnavailable { domain_id },
                None => CaptureDestination::Unmapped,
            }),
            _ => Ok(CaptureDestination::Ambiguous),
        }
    }

    pub async fn get(
        &self,
        connection: &mut PgConnection,
        transaction_id: i64,
        source_entity: &str,
        local_id: Uuid,
    ) -> Result<Option<CapturedChange>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(CAPTURE_COLUMNS)
            .push(" FROM sync_captured_change WHERE transaction_id=")
            .push_bind(transaction_id)
            .push(" AND source_entity=")
            .push_bind(source_entity)
            .push(" AND local_id=")
            .push_bind(local_id);
        query
            .build()
            .fetch_optional(connection)
            .await?
            .as_ref()
            .map(map_change)
            .transpose()
    }

    pub async fn list_by_transaction(
        &self,
        connection: &mut PgConnection,
        transaction_id: i64,
    ) -> Result<Vec<CapturedChange>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(CAPTURE_COLUMNS)
            .push(" FROM sync_captured_change WHERE transaction_id=")
            .push_bind(transaction_id)
            .push(" ORDER BY coalesced_at, id");
        query
            .build()
            .fetch_all(connection)
            .await?
            .iter()
            .map(map_change)
            .collect()
    }

    /// Retain row locks until delivery work and capture acknowledgement commit
    /// together. Other consumers skip these rows instead of dispatching twice.
    pub async fn lock_relevant(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        limit: i64,
    ) -> Result<Vec<CapturedChange>, AppError> {
        if limit <= 0 {
            return Err(AppError::Validation("capture:invalid_limit".into()));
        }
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(CAPTURE_COLUMNS).push(" FROM sync_captured_change WHERE operation <> 'noop' ORDER BY coalesced_at, id LIMIT ")
            .push_bind(limit);
        query.push(" FOR UPDATE SKIP LOCKED");
        query
            .build()
            .fetch_all(&mut **transaction)
            .await?
            .iter()
            .map(map_change)
            .collect()
    }

    /// Preview dispatchable captures without locking them. Insert/update become
    /// their own delivery signal; delete carries the durable pending-deletion
    /// handoff. Unmapped or ambiguous rows stay retained by their consumer
    /// instead of being discarded.
    pub async fn list_dispatch_candidates(
        &self,
        connection: &mut PgConnection,
        limit: i64,
        excluded: &[Uuid],
    ) -> Result<Vec<CapturedChange>, AppError> {
        if limit <= 0 {
            return Err(AppError::Validation("capture:invalid_limit".into()));
        }
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(CAPTURE_COLUMNS)
            .push(" FROM sync_captured_change WHERE operation IN ('insert','update','delete')");
        if !excluded.is_empty() {
            query
                .push(" AND id <> ALL(")
                .push_bind(excluded.to_vec())
                .push(")");
        }
        query
            .push(" ORDER BY coalesced_at, id LIMIT ")
            .push_bind(limit);
        query
            .build()
            .fetch_all(connection)
            .await?
            .iter()
            .map(map_change)
            .collect()
    }

    /// Lock one elected capture after the provider advisory lock is held. A
    /// concurrent consumer that already holds it returns `None` so this batch
    /// skips the row instead of dispatching it twice.
    pub async fn lock_dispatch_candidate(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<CapturedChange>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(CAPTURE_COLUMNS)
            .push(" FROM sync_captured_change WHERE id=")
            .push_bind(id)
            .push(" FOR UPDATE SKIP LOCKED");
        query
            .build()
            .fetch_optional(&mut **transaction)
            .await?
            .as_ref()
            .map(map_change)
            .transpose()
    }

    /// The consumer must acknowledge captures in the transaction that persists
    /// their delivery work, not before an independently committed enqueue.
    pub async fn delete_processed(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        ids: &[Uuid],
    ) -> Result<u64, AppError> {
        Ok(
            sqlx::query("DELETE FROM sync_captured_change WHERE id = ANY($1)")
                .bind(ids)
                .execute(&mut **transaction)
                .await?
                .rows_affected(),
        )
    }
}

fn map_change(row: &sqlx::postgres::PgRow) -> Result<CapturedChange, AppError> {
    let operation: String = row.try_get("operation")?;
    Ok(CapturedChange {
        id: row.try_get("id")?,
        transaction_id: row.try_get("transaction_id")?,
        source_entity: row.try_get("source_entity")?,
        local_id: row.try_get("local_id")?,
        operation: CaptureOperation::from_db_str(&operation)
            .ok_or_else(|| AppError::Database("capture:invalid_operation".into()))?,
        first_preimage: row.try_get("first_preimage")?,
        final_state: row.try_get("final_state")?,
        junction_preimages: row.try_get("junction_preimages")?,
        junction_final_states: row.try_get("junction_final_states")?,
        has_junction_changes: row.try_get("has_junction_changes")?,
        origin: row.try_get("origin")?,
        actor_id: row.try_get("actor_id")?,
        correlation_id: row.try_get("correlation_id")?,
        created_at: row.try_get("created_at")?,
        coalesced_at: row.try_get("coalesced_at")?,
    })
}

/// Explicit activation only: the migration itself attaches no inventory trigger.
/// DDL and readiness must commit together, so a failed catalogue attachment cannot
/// leave a partially activated installation.
pub async fn attach_all_capture_triggers(
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), AppError> {
    for target in row_capture_targets() {
        execute_trigger_ddl(transaction, row_trigger_ddl(target)).await?;
    }
    for target in junction_capture_targets() {
        execute_trigger_ddl(transaction, target.trigger_ddl()).await?;
    }
    Ok(())
}

pub async fn detach_all_capture_triggers(
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), AppError> {
    for target in row_capture_targets() {
        execute_trigger_ddl(transaction, drop_row_trigger_ddl(target)).await?;
    }
    for target in junction_capture_targets() {
        execute_trigger_ddl(transaction, target.drop_trigger_ddl()).await?;
    }
    Ok(())
}

pub async fn attach_entity_capture_trigger(
    transaction: &mut Transaction<'_, Postgres>,
    entity: InventoryEntity,
) -> Result<(), AppError> {
    let target = entity
        .meta()
        .ok_or_else(|| AppError::Validation("capture:not_a_row".into()))?;
    execute_trigger_ddl(transaction, row_trigger_ddl(target)).await?;
    for target in junction_capture_targets()
        .into_iter()
        .filter(|target| target.owner_entity == entity)
    {
        execute_trigger_ddl(transaction, target.trigger_ddl()).await?;
    }
    Ok(())
}

pub async fn detach_entity_capture_trigger(
    transaction: &mut Transaction<'_, Postgres>,
    entity: InventoryEntity,
) -> Result<(), AppError> {
    let target = entity
        .meta()
        .ok_or_else(|| AppError::Validation("capture:not_a_row".into()))?;
    execute_trigger_ddl(transaction, drop_row_trigger_ddl(target)).await?;
    for target in junction_capture_targets()
        .into_iter()
        .filter(|target| target.owner_entity == entity)
    {
        execute_trigger_ddl(transaction, target.drop_trigger_ddl()).await?;
    }
    Ok(())
}
