//! Transaction-scoped live synchronization history. These helpers never send
//! requests or infer that an enqueued request succeeded.
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use crate::contexts::sync::domain::inventory_export::digest;
use crate::contexts::sync::domain::inventory_sync::{
    InventoryBinding, InventoryIdentity, MappingConfigDocument,
};
use crate::contexts::sync::domain::live_decision::{Baseline, Presence, field_fingerprint};
use piping_inventory_domain::errors::AppError;

#[derive(Debug, Clone)]
pub struct LiveKey {
    pub identity: LiveIdentity,
    pub local_id: Uuid,
}

#[derive(Debug, Clone)]
pub struct LiveIdentity {
    pub domain_id: Uuid,
    pub entity: crate::contexts::sync::domain::InventoryEntity,
    pub external_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FieldAcknowledgement {
    pub source_field: String,
    pub fingerprint: String,
    pub local: Presence,
    pub remote: Presence,
    pub local_observed_at: Option<DateTime<Utc>>,
    pub remote_observed_at: Option<DateTime<Utc>>,
}

impl FieldAcknowledgement {
    fn validate_timestamps(&self) -> Result<(), AppError> {
        for timestamp in [self.local_observed_at, self.remote_observed_at]
            .into_iter()
            .flatten()
        {
            validate_timestamp(timestamp)?;
        }
        Ok(())
    }
}

/// PostgreSQL stores microseconds. Rounding would change the ordering evidence
/// used by last_write_wins after the observation is reloaded.
fn validate_timestamp(timestamp: DateTime<Utc>) -> Result<(), AppError> {
    if timestamp.timestamp_subsec_nanos() >= 1_000_000_000
        || !timestamp.timestamp_subsec_nanos().is_multiple_of(1_000)
    {
        return Err(AppError::Validation(
            "live_state:lossy_observation_timestamp".into(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct LiveSnapshot {
    pub mapping_fingerprint: String,
    pub local_generation: i64,
    pub acknowledged_generation: i64,
    pub revision: i64,
    pub lifecycle: String,
    pub local_modified_at: Option<DateTime<Utc>>,
    pub fields: Vec<FieldAcknowledgement>,
}

impl LiveSnapshot {
    pub(crate) fn baselines(&self) -> BTreeMap<String, Baseline> {
        self.fields
            .iter()
            .map(|field| {
                (
                    field.source_field.clone(),
                    Baseline {
                        fingerprint: field.fingerprint.clone(),
                        local: field.local.clone(),
                        remote: field.remote.clone(),
                    },
                )
            })
            .collect()
    }
}

/// Lock a snapshot for a decision or CAS. The caller owns the transaction.
pub async fn lock_snapshot(
    tx: &mut Transaction<'_, Postgres>,
    key: &LiveKey,
    config: &MappingConfigDocument,
) -> Result<Option<LiveSnapshot>, AppError> {
    validate_key(key, config)?;
    let row = sqlx::query("SELECT mapping_fingerprint,local_generation,acknowledged_generation,sync_revision,lifecycle,local_modified_at FROM sync_live_state WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND target_entity=$4 AND external_id IS NOT DISTINCT FROM $5 FOR UPDATE")
        .bind(key.identity.domain_id).bind(key.identity.entity.source_key()).bind(key.local_id).bind(key.identity.entity.target_key()).bind(&key.identity.external_id).fetch_optional(&mut **tx).await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let rows = sqlx::query("SELECT source_field,field_fingerprint,local_present,local_value,remote_present,remote_value,local_observed_at,remote_observed_at FROM sync_live_field WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 ORDER BY source_field")
        .bind(key.identity.domain_id).bind(key.identity.entity.source_key()).bind(key.local_id).fetch_all(&mut **tx).await?;
    let mut fields = Vec::with_capacity(rows.len());
    for field in rows {
        let local = if field.try_get("local_present")? {
            Presence::Present(field.try_get("local_value")?)
        } else {
            Presence::Missing
        };
        let remote = if field.try_get("remote_present")? {
            Presence::Present(field.try_get("remote_value")?)
        } else {
            Presence::Missing
        };
        fields.push(FieldAcknowledgement {
            source_field: field.try_get("source_field")?,
            fingerprint: field.try_get("field_fingerprint")?,
            local,
            remote,
            local_observed_at: field.try_get("local_observed_at")?,
            remote_observed_at: field.try_get("remote_observed_at")?,
        });
    }
    Ok(Some(LiveSnapshot {
        mapping_fingerprint: row.try_get("mapping_fingerprint")?,
        local_generation: row.try_get("local_generation")?,
        acknowledged_generation: row.try_get("acknowledged_generation")?,
        revision: row.try_get("sync_revision")?,
        lifecycle: row.try_get("lifecycle")?,
        local_modified_at: row.try_get("local_modified_at")?,
        fields,
    }))
}

pub fn mapping_fingerprint(
    key: &LiveKey,
    config: &MappingConfigDocument,
) -> Result<String, AppError> {
    validate_key(key, config)?;
    let entity = config
        .entity_mappings
        .iter()
        .find(|m| {
            m.enabled
                && m.source_entity == key.identity.entity.source_key()
                && m.target_entity == key.identity.entity.target_key()
        })
        .ok_or_else(|| AppError::Validation("live_state:invalid_mapping".into()))?;
    let mut fields = config
        .field_mappings
        .iter()
        .filter(|f| f.entity_mapping_id == entity.id)
        .map(|field| {
            Ok((
                field.source_field.clone(),
                field_fingerprint(key.identity.entity, field)?,
            ))
        })
        .collect::<Result<Vec<_>, AppError>>()?;
    fields.sort();
    let bytes = serde_json::to_vec(&(
        key.identity.entity.source_key(),
        key.identity.entity.target_key(),
        fields,
    ))
    .map_err(|_| AppError::Validation("live_state:invalid_fingerprint".into()))?;
    Ok(digest(&bytes))
}

fn validate_key(key: &LiveKey, config: &MappingConfigDocument) -> Result<(), AppError> {
    if key.local_id.is_nil()
        || key.identity.domain_id.is_nil()
        || key.identity.domain_id != config.source_domain_id
        || key
            .identity
            .external_id
            .as_ref()
            .is_some_and(String::is_empty)
        || !config.entity_mappings.iter().any(|m| {
            m.enabled
                && m.source_entity == key.identity.entity.source_key()
                && m.target_entity == key.identity.entity.target_key()
        })
    {
        return Err(AppError::Validation("live_state:invalid_identity".into()));
    }
    Ok(())
}

fn validate_fields(
    key: &LiveKey,
    config: &MappingConfigDocument,
    fields: &[FieldAcknowledgement],
) -> Result<(), AppError> {
    let entity_mapping = config
        .entity_mappings
        .iter()
        .find(|m| {
            m.enabled
                && m.source_entity == key.identity.entity.source_key()
                && m.target_entity == key.identity.entity.target_key()
        })
        .ok_or_else(|| AppError::Validation("live_state:invalid_mapping".into()))?;
    let mut names = std::collections::HashSet::new();
    for field in fields {
        field.validate_timestamps()?;
        let permitted = config.field_mappings.iter().find(|mapping| {
            mapping.entity_mapping_id == entity_mapping.id
                && mapping.source_field == field.source_field
                && key.identity.entity.field(&mapping.target_field).is_some()
        });
        if permitted
            .map(|field| field_fingerprint(key.identity.entity, field))
            .transpose()?
            .as_deref()
            != Some(field.fingerprint.as_str())
            || !names.insert(&field.source_field)
        {
            return Err(AppError::Validation("live_state:invalid_field".into()));
        }
    }
    Ok(())
}

/// Fail-closed check that the captured native row still exists. Table identity
/// comes only from the closed inventory catalogue.
pub async fn local_row_exists(
    tx: &mut Transaction<'_, Postgres>,
    entity: crate::contexts::sync::domain::InventoryEntity,
    local_id: Uuid,
) -> Result<bool, AppError> {
    let table = entity
        .table()
        .ok_or_else(|| AppError::Validation("live_state:not_a_row".into()))?;
    let row_exists = format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE id=$1)");
    Ok(
        sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(row_exists.as_str()))
            .bind(local_id)
            .fetch_one(&mut **tx)
            .await?,
    )
}

/// Create history for an exact binding or an unbound native row.
pub async fn initialize(
    tx: &mut Transaction<'_, Postgres>,
    key: &LiveKey,
    config: &MappingConfigDocument,
    mapping_fingerprint: &str,
) -> Result<(), AppError> {
    validate_key(key, config)?;
    if mapping_fingerprint != self::mapping_fingerprint(key, config)? {
        return Err(AppError::Validation(
            "live_state:invalid_fingerprint".into(),
        ));
    }
    if !local_row_exists(tx, key.identity.entity, key.local_id).await? {
        return Err(AppError::Conflict("live_state:local_missing".into()));
    }
    // A retired history row is not a second live owner: an explicit unlink must
    // leave the pair bindable again. Reactivation starts a new revision and drops
    // the stale per-field baseline, so any earlier hold keeps its own revision.
    let inserted = sqlx::query("INSERT INTO sync_live_state (domain_id, source_entity, local_id, target_entity, external_id, mapping_fingerprint) SELECT $1,$2,$3,$4,$5,$6 WHERE (($5::text IS NULL AND NOT EXISTS (SELECT 1 FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3)) OR ($5::text IS NOT NULL AND EXISTS (SELECT 1 FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND target_entity=$4 AND external_id=$5))) ON CONFLICT (domain_id, source_entity, local_id) DO UPDATE SET target_entity=EXCLUDED.target_entity, external_id=EXCLUDED.external_id, mapping_fingerprint=EXCLUDED.mapping_fingerprint, lifecycle='active', local_generation=0, acknowledged_generation=0, local_modified_at=NULL, sync_revision=sync_live_state.sync_revision+1 WHERE sync_live_state.lifecycle='retired'")
        .bind(key.identity.domain_id).bind(key.identity.entity.source_key()).bind(key.local_id)
        .bind(key.identity.entity.target_key()).bind(&key.identity.external_id).bind(mapping_fingerprint)
        .execute(&mut **tx).await?.rows_affected();
    if inserted == 0 {
        return Err(AppError::Conflict(
            "live_state:binding_missing_or_state_exists".into(),
        ));
    }
    sqlx::query(
        "DELETE FROM sync_live_field WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3",
    )
    .bind(key.identity.domain_id)
    .bind(key.identity.entity.source_key())
    .bind(key.local_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Create history for an exact binding whose native row was removed before any
/// baseline was acknowledged. The engine must not invent an acknowledged
/// baseline for that row: the state exists only to anchor the durable
/// administrator hold that blocks an unproven remote deletion.
pub async fn initialize_deleted_binding(
    tx: &mut Transaction<'_, Postgres>,
    key: &LiveKey,
    config: &MappingConfigDocument,
    mapping_fingerprint: &str,
) -> Result<(), AppError> {
    validate_key(key, config)?;
    let Some(external_id) = key.identity.external_id.as_deref() else {
        return Err(AppError::Validation(
            "live_state:deleted_row_requires_binding".into(),
        ));
    };
    if mapping_fingerprint != self::mapping_fingerprint(key, config)? {
        return Err(AppError::Validation(
            "live_state:invalid_fingerprint".into(),
        ));
    }
    let inserted = sqlx::query(
        "INSERT INTO sync_live_state (domain_id, source_entity, local_id, target_entity, external_id, mapping_fingerprint, lifecycle) \
         SELECT $1,$2,$3,$4,$5,$6,'delete_pending' WHERE EXISTS (SELECT 1 FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND target_entity=$4 AND external_id=$5) \
         ON CONFLICT (domain_id, source_entity, local_id) DO NOTHING",
    )
    .bind(key.identity.domain_id)
    .bind(key.identity.entity.source_key())
    .bind(key.local_id)
    .bind(key.identity.entity.target_key())
    .bind(external_id)
    .bind(mapping_fingerprint)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Err(AppError::Conflict(
            "live_state:binding_missing_or_state_exists".into(),
        ));
    }
    Ok(())
}

/// Retire state after its exact binding and remote record are confirmed gone.
/// Field history remains for audit and future re-creation decisions.
pub async fn retire_local(
    tx: &mut Transaction<'_, Postgres>,
    domain_id: Uuid,
    entity: crate::contexts::sync::domain::InventoryEntity,
    local_id: Uuid,
) -> Result<u64, AppError> {
    if domain_id.is_nil() || local_id.is_nil() {
        return Err(AppError::Validation(
            "live_state:invalid_capture_identity".into(),
        ));
    }
    Ok(sqlx::query(
        "UPDATE sync_live_state SET lifecycle='retired' WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND lifecycle <> 'retired'",
    )
    .bind(domain_id)
    .bind(entity.source_key())
    .bind(local_id)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

/// Persist a durable delete request before its outbound signal is acknowledged.
pub async fn mark_delete_pending(
    tx: &mut Transaction<'_, Postgres>,
    key: &LiveKey,
    config: &MappingConfigDocument,
) -> Result<(), AppError> {
    validate_key(key, config)?;
    let changed = sqlx::query("UPDATE sync_live_state SET lifecycle='delete_pending' WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND target_entity=$4 AND external_id IS NOT DISTINCT FROM $5 AND lifecycle IN ('active','delete_pending')")
        .bind(key.identity.domain_id)
        .bind(key.identity.entity.source_key())
        .bind(key.local_id)
        .bind(key.identity.entity.target_key())
        .bind(&key.identity.external_id)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    if changed != 1 {
        return Err(AppError::Conflict(
            "live_state:delete_pending_not_active".into(),
        ));
    }
    Ok(())
}

/// Mark an inventory change. Capture must call this in the native write transaction.
pub async fn mark_local_change(
    tx: &mut Transaction<'_, Postgres>,
    key: &LiveKey,
    delete: bool,
) -> Result<i64, AppError> {
    let generation = sqlx::query_scalar::<_, i64>("UPDATE sync_live_state SET local_generation=local_generation+1, lifecycle=CASE WHEN $4 THEN 'delete_pending' ELSE 'active' END WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND lifecycle <> 'retired' AND external_id IS NOT DISTINCT FROM $5 AND target_entity=$6 RETURNING local_generation")
        .bind(key.identity.domain_id).bind(key.identity.entity.source_key()).bind(key.local_id).bind(delete).bind(&key.identity.external_id).bind(key.identity.entity.target_key())
        .fetch_optional(&mut **tx).await?;
    generation.ok_or_else(|| AppError::Conflict("live_state:not_active".into()))
}

/// Persist the native modification time of a captured change and mark the live
/// state dirty in the same transaction that enqueues its delivery work. The
/// caller must have locked or initialized the state first and acknowledges the
/// capture in that same transaction, so a durable time remains after the capture
/// row is removed. A missing state is a refusal, never a silent no-op.
pub async fn record_capture_observation(
    tx: &mut Transaction<'_, Postgres>,
    domain_id: Uuid,
    entity: crate::contexts::sync::domain::InventoryEntity,
    local_id: Uuid,
    captured_at: DateTime<Utc>,
) -> Result<i64, AppError> {
    if domain_id.is_nil() || local_id.is_nil() {
        return Err(AppError::Validation(
            "live_state:invalid_capture_identity".into(),
        ));
    }
    validate_timestamp(captured_at)?;
    let generation = sqlx::query_scalar::<_, i64>(
        "UPDATE sync_live_state SET local_generation=local_generation+1, local_modified_at=GREATEST(COALESCE(local_modified_at,$4),$4) WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND lifecycle <> 'retired' RETURNING local_generation",
    )
    .bind(domain_id)
    .bind(entity.source_key())
    .bind(local_id)
    .bind(captured_at)
    .fetch_optional(&mut **tx)
    .await?;
    generation.ok_or_else(|| AppError::Conflict("live_state:capture_state_missing".into()))
}

/// Re-pin a mapping under the state lock. Changed or removed fields lose their
/// old interpretation; unchanged fields keep their synchronized baselines.
pub async fn reconfigure(
    tx: &mut Transaction<'_, Postgres>,
    key: &LiveKey,
    config: &MappingConfigDocument,
    expected_fingerprint: &str,
    expected_revision: i64,
) -> Result<i64, AppError> {
    let snapshot = lock_snapshot(tx, key, config)
        .await?
        .ok_or_else(|| AppError::Conflict("live_state:stale_observation".into()))?;
    if snapshot.mapping_fingerprint != expected_fingerprint
        || snapshot.revision != expected_revision
    {
        return Err(AppError::Conflict("live_state:stale_observation".into()));
    }
    let pending: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sync_live_conflict WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND resolved_at IS NULL)")
        .bind(key.identity.domain_id).bind(key.identity.entity.source_key()).bind(key.local_id).fetch_one(&mut **tx).await?;
    if pending {
        return Err(AppError::Conflict("live_state:unresolved_conflict".into()));
    }
    let entity = config
        .entity_mappings
        .iter()
        .find(|m| {
            m.enabled
                && m.source_entity == key.identity.entity.source_key()
                && m.target_entity == key.identity.entity.target_key()
        })
        .ok_or_else(|| AppError::Validation("live_state:invalid_mapping".into()))?;
    for old in &snapshot.fields {
        let mut matching = config
            .field_mappings
            .iter()
            .filter(|f| f.entity_mapping_id == entity.id && f.source_field == old.source_field);
        let current = matching.next();
        if matching.next().is_some() {
            return Err(AppError::Validation("live_state:invalid_mapping".into()));
        }
        if current
            .map(|field| field_fingerprint(key.identity.entity, field))
            .transpose()?
            .as_deref()
            != Some(old.fingerprint.as_str())
        {
            sqlx::query("DELETE FROM sync_live_field WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND source_field=$4")
                .bind(key.identity.domain_id).bind(key.identity.entity.source_key()).bind(key.local_id).bind(&old.source_field).execute(&mut **tx).await?;
        }
    }
    let next = mapping_fingerprint(key, config)?;
    let revision = sqlx::query_scalar("UPDATE sync_live_state SET mapping_fingerprint=$4, sync_revision=sync_revision+1, local_generation=local_generation+1 WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 RETURNING sync_revision")
        .bind(key.identity.domain_id).bind(key.identity.entity.source_key()).bind(key.local_id).bind(next).fetch_one(&mut **tx).await?;
    Ok(revision)
}

fn json_presence(value: &Presence) -> (bool, Option<Value>) {
    match value {
        Presence::Missing => (false, None),
        Presence::Present(value) => (true, Some(value.clone())),
    }
}

/// Acknowledge only confirmed fields at the sent generation. A later local edit
/// may coexist with this completion but remains dirty via local_generation.
pub async fn acknowledge(
    tx: &mut Transaction<'_, Postgres>,
    key: &LiveKey,
    config: &MappingConfigDocument,
    mapping_fingerprint: &str,
    expected_revision: i64,
    applied_generation: i64,
    fields: &[FieldAcknowledgement],
) -> Result<i64, AppError> {
    validate_key(key, config)?;
    validate_fields(key, config, fields)?;
    if key.identity.external_id.is_none() {
        return Err(AppError::Conflict(
            "live_state:unbound_acknowledgement".into(),
        ));
    }
    if fields.iter().any(|field| {
        matches!(field.local, Presence::Missing) || matches!(field.remote, Presence::Missing)
    }) {
        return Err(AppError::Validation(
            "live_state:missing_acknowledgement".into(),
        ));
    }
    if applied_generation < 0
        || expected_revision < 0
        || mapping_fingerprint != self::mapping_fingerprint(key, config)?
    {
        return Err(AppError::Validation("live_state:invalid_revision".into()));
    }
    let entity_mapping = config
        .entity_mappings
        .iter()
        .find(|m| {
            m.enabled
                && m.source_entity == key.identity.entity.source_key()
                && m.target_entity == key.identity.entity.target_key()
        })
        .ok_or_else(|| AppError::Validation("live_state:invalid_mapping".into()))?;
    let complete = config
        .field_mappings
        .iter()
        .filter(|f| f.entity_mapping_id == entity_mapping.id)
        .all(|f| fields.iter().any(|a| a.source_field == f.source_field));
    let row = sqlx::query("UPDATE sync_live_state SET acknowledged_generation=CASE WHEN $9 THEN $6 ELSE acknowledged_generation END, sync_revision=sync_revision+1 WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND mapping_fingerprint=$4 AND sync_revision=$5 AND acknowledged_generation <= $6 AND local_generation >= $6 AND external_id IS NOT DISTINCT FROM $7 AND target_entity=$8 AND EXISTS (SELECT 1 FROM sync_inventory_binding b WHERE b.domain_id=$1 AND b.source_entity=$2 AND b.local_id=$3 AND b.external_id=$7 AND b.target_entity=$8) AND NOT EXISTS (SELECT 1 FROM sync_live_conflict c WHERE c.domain_id=$1 AND c.source_entity=$2 AND c.local_id=$3 AND c.resolved_at IS NULL) RETURNING sync_revision")
        .bind(key.identity.domain_id).bind(key.identity.entity.source_key()).bind(key.local_id)
        .bind(mapping_fingerprint).bind(expected_revision).bind(applied_generation)
        .bind(&key.identity.external_id).bind(key.identity.entity.target_key()).bind(complete)
        .fetch_optional(&mut **tx).await?;
    let revision: i64 = row
        .ok_or_else(|| AppError::Conflict("live_state:stale_observation".into()))?
        .try_get("sync_revision")?;
    for field in fields {
        let (lp, lv) = json_presence(&field.local);
        let (rp, rv) = json_presence(&field.remote);
        sqlx::query("INSERT INTO sync_live_field (domain_id,source_entity,local_id,source_field,field_fingerprint,local_present,local_value,remote_present,remote_value,local_observed_at,remote_observed_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT (domain_id,source_entity,local_id,source_field) DO UPDATE SET field_fingerprint=EXCLUDED.field_fingerprint, local_present=EXCLUDED.local_present, local_value=EXCLUDED.local_value, remote_present=EXCLUDED.remote_present, remote_value=EXCLUDED.remote_value, local_observed_at=EXCLUDED.local_observed_at, remote_observed_at=EXCLUDED.remote_observed_at")
            .bind(key.identity.domain_id).bind(key.identity.entity.source_key()).bind(key.local_id)
            .bind(&field.source_field).bind(&field.fingerprint).bind(lp).bind(lv).bind(rp).bind(rv)
            .bind(field.local_observed_at).bind(field.remote_observed_at).execute(&mut **tx).await?;
    }
    Ok(revision)
}

/// After a confirmed create, bind the provider identity and acknowledge the
/// applied fields in the same caller-owned transaction. Roll back on error.
pub async fn acknowledge_create(
    tx: &mut Transaction<'_, Postgres>,
    key: &LiveKey,
    config: &MappingConfigDocument,
    external_id: &str,
    fingerprint: &str,
    revision: i64,
    generation: i64,
    fields: &[FieldAcknowledgement],
) -> Result<i64, AppError> {
    if key.identity.external_id.is_some() {
        return Err(AppError::Conflict("live_state:already_bound".into()));
    }
    let canonical = crate::contexts::sync::domain::inventory_sync::normalize_netbox_id(
        &Value::String(external_id.to_owned()),
    )?;
    if canonical != external_id {
        return Err(AppError::Validation("live_state:invalid_remote_id".into()));
    }
    let snapshot = lock_snapshot(tx, key, config)
        .await?
        .ok_or_else(|| AppError::Conflict("live_state:stale_observation".into()))?;
    if snapshot.mapping_fingerprint != fingerprint
        || snapshot.revision != revision
        || snapshot.local_generation < generation
    {
        return Err(AppError::Conflict("live_state:stale_observation".into()));
    }
    let identity = InventoryIdentity {
        domain_id: key.identity.domain_id,
        entity: key.identity.entity,
        external_id: canonical.clone(),
    };
    let binding = InventoryBinding {
        identity,
        local_id: key.local_id,
    };
    super::local_inventory_target::write_binding(tx, &binding, None, None).await?;
    let changed = sqlx::query("UPDATE sync_live_state SET external_id=$4 WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND external_id IS NULL")
        .bind(key.identity.domain_id).bind(key.identity.entity.source_key()).bind(key.local_id).bind(&canonical).execute(&mut **tx).await?.rows_affected();
    if changed != 1 {
        return Err(AppError::Conflict("live_state:stale_observation".into()));
    }
    let bound = LiveKey {
        identity: LiveIdentity {
            domain_id: key.identity.domain_id,
            entity: key.identity.entity,
            external_id: Some(canonical),
        },
        local_id: key.local_id,
    };
    acknowledge(
        tx,
        &bound,
        config,
        fingerprint,
        revision,
        generation,
        fields,
    )
    .await
}

pub(crate) struct HoldObservation<'a> {
    pub provider_id: Uuid,
    pub fingerprint: &'a str,
    pub revision: i64,
    pub generation: i64,
    pub reason: &'a str,
    pub fields: &'a [FieldAcknowledgement],
}

/// Persist one unresolved, revision-fenced observation without arbitrary raw payloads.
pub(crate) async fn hold(
    tx: &mut Transaction<'_, Postgres>,
    key: &LiveKey,
    config: &MappingConfigDocument,
    observation: HoldObservation<'_>,
) -> Result<Uuid, AppError> {
    validate_hold_source(key, config, observation.provider_id)?;
    validate_fields(key, config, observation.fields)?;
    if observation.generation < 0
        || observation.revision < 0
        || observation.fingerprint != mapping_fingerprint(key, config)?
    {
        return Err(AppError::Validation("live_state:invalid_revision".into()));
    }
    let current = lock_snapshot(tx, key, config)
        .await?
        .ok_or_else(|| AppError::Conflict("live_state:stale_observation".into()))?;
    if current.revision != observation.revision
        || current.local_generation != observation.generation
        || current.mapping_fingerprint != observation.fingerprint
    {
        return Err(AppError::Conflict("live_state:stale_observation".into()));
    }
    if !matches!(
        observation.reason,
        "baseline_unknown"
            | "mapping_changed"
            | "manual_conflict"
            | "timestamp_ambiguous"
            | "direction_unavailable"
            | "delete_versus_update"
            | "observation_missing"
            | "conditional_delete_unavailable"
    ) {
        return Err(AppError::Validation(
            "live_state:invalid_hold_reason".into(),
        ));
    }
    persist_conflict(tx, key, observation).await
}

/// Persist one unresolved, revision-fenced observation for a baseline whose
/// mapping has been reconfigured. The active mapping no longer matches the
/// persisted fingerprint, so the ordinary revision fence in [`hold`] cannot
/// apply; the observation is validated against the active mapping and recorded
/// against the persisted baseline it contradicts.
pub(crate) async fn hold_mapping_changed(
    tx: &mut Transaction<'_, Postgres>,
    key: &LiveKey,
    config: &MappingConfigDocument,
    provider_id: Uuid,
    fields: &[FieldAcknowledgement],
) -> Result<Uuid, AppError> {
    validate_hold_source(key, config, provider_id)?;
    validate_fields(key, config, fields)?;
    let current = lock_snapshot(tx, key, config)
        .await?
        .ok_or_else(|| AppError::Conflict("live_state:stale_observation".into()))?;
    persist_conflict(
        tx,
        key,
        HoldObservation {
            provider_id,
            fingerprint: &current.mapping_fingerprint,
            revision: current.revision,
            generation: current.local_generation,
            reason: "mapping_changed",
            fields,
        },
    )
    .await
}

/// The unresolved administrator decision for an exact binding, if any.
pub async fn unresolved_conflict(
    tx: &mut Transaction<'_, Postgres>,
    key: &LiveKey,
) -> Result<Option<Uuid>, AppError> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM sync_live_conflict WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND resolved_at IS NULL LIMIT 1",
    )
    .bind(key.identity.domain_id)
    .bind(key.identity.entity.source_key())
    .bind(key.local_id)
    .fetch_optional(&mut **tx)
    .await?)
}

fn validate_hold_source(
    key: &LiveKey,
    config: &MappingConfigDocument,
    provider_id: Uuid,
) -> Result<(), AppError> {
    validate_key(key, config)?;
    if provider_id.is_nil()
        || provider_id != config.source_provider_id
        || key.identity.external_id.is_none()
    {
        return Err(AppError::Validation(
            "live_state:invalid_hold_source".into(),
        ));
    }
    Ok(())
}

async fn persist_conflict(
    tx: &mut Transaction<'_, Postgres>,
    key: &LiveKey,
    observation: HoldObservation<'_>,
) -> Result<Uuid, AppError> {
    let id = Uuid::now_v7();
    let persisted = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO sync_live_conflict (
             id, domain_id, source_entity, local_id, observation_revision, mapping_fingerprint,
             reason, observation, origin_provider_id, origin_external_id, origin_target_entity
         )
         SELECT $1, domain_id, source_entity, local_id, sync_revision, mapping_fingerprint,
                $6, $7, $12, external_id, target_entity
         FROM sync_live_state
         WHERE domain_id=$2 AND source_entity=$3 AND local_id=$4 AND mapping_fingerprint=$5
           AND sync_revision=$8 AND external_id IS NOT DISTINCT FROM $9 AND target_entity=$10
           AND local_generation=$11
         ON CONFLICT (domain_id, source_entity, local_id, observation_revision)
         DO UPDATE SET id=sync_live_conflict.id
         WHERE sync_live_conflict.resolved_at IS NULL
           AND sync_live_conflict.mapping_fingerprint=EXCLUDED.mapping_fingerprint
           AND sync_live_conflict.reason=EXCLUDED.reason
           AND sync_live_conflict.observation=EXCLUDED.observation
         RETURNING id",
    )
    .bind(id)
    .bind(key.identity.domain_id)
    .bind(key.identity.entity.source_key())
    .bind(key.local_id)
    .bind(observation.fingerprint)
    .bind(observation.reason)
    .bind(conflict_observation(observation.fields))
    .bind(observation.revision)
    .bind(&key.identity.external_id)
    .bind(key.identity.entity.target_key())
    .bind(observation.generation)
    .bind(observation.provider_id)
    .fetch_optional(&mut **tx)
    .await?;
    persisted.ok_or_else(|| {
        AppError::Conflict("live_state:stale_or_changed_conflict_observation".into())
    })
}

/// The observation used for both the durable hold and a later decision fence.
pub(crate) fn conflict_observation(fields: &[FieldAcknowledgement]) -> Value {
    let mut fields: Vec<_> = fields.iter().collect();
    fields.sort_by(|left, right| left.source_field.cmp(&right.source_field));
    Value::Array(
        fields
            .into_iter()
            .map(|field| {
                let (local_present, local) = json_presence(&field.local);
                let (remote_present, remote) = json_presence(&field.remote);
                json!({"field":field.source_field, "fingerprint":field.fingerprint,
            "local_present":local_present, "local":local,
            "remote_present":remote_present, "remote":remote})
            })
            .collect(),
    )
}
