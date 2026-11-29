//! Existing-record reconciliation. Remote delivery and deletion have separate
//! commit boundaries; this owner never acknowledges an unconfirmed remote PATCH.

use super::*;
use crate::contexts::sync::domain::live_decision::{
    FieldAction, Presence, RecordDecision, observations_equal, observe_mapped_fields,
    plan_mapped_record,
};
use crate::contexts::sync::infrastructure::persistence::OutboundEventRepository;
use crate::contexts::sync::infrastructure::persistence::capture::pending_native_modified_at;
use crate::contexts::sync::infrastructure::persistence::live_state::{
    self, FieldAcknowledgement, LiveIdentity, LiveKey,
};
use crate::integrations::netbox::registry::NetboxResourceDescriptor;

/// Update a bound row in the inbound transaction, or persist a conflict without changing it.
#[allow(clippy::too_many_arguments)]
pub(super) async fn reconcile_locked(
    catalog: &LocalInventoryCatalog,
    tx: &mut Transaction<'_, Postgres>,
    pool: &PgPool,
    config: &MappingConfigDocument,
    entity: InventoryEntity,
    bound: &InventoryBinding,
    current: &LiveProjection,
    remote: &RemoteLiveProjection,
    remote_schema: &NetboxResourceDescriptor,
    record: &SourceRecord,
    ack: LiveEventAck,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<(Option<Uuid>, Option<PendingFinalAuthorization>), AppError> {
    let key = LiveKey {
        identity: LiveIdentity {
            domain_id: bound.identity.domain_id,
            entity,
            external_id: Some(bound.identity.external_id.clone()),
        },
        local_id: bound.local_id,
    };
    let mut state = live_state::lock_snapshot(&mut *tx, &key, config).await?;
    if state
        .as_ref()
        .is_none_or(|state| state.lifecycle == "retired")
    {
        live_state::initialize(&mut *tx, &key, config, &current.mapping_fingerprint).await?;
        state = live_state::lock_snapshot(&mut *tx, &key, config).await?;
    }
    let state =
        state.ok_or_else(|| AppError::Conflict("live_reconciliation:state_missing".into()))?;
    if state.lifecycle != "active" || state.mapping_fingerprint != current.mapping_fingerprint {
        return Err(AppError::Conflict(
            "live_reconciliation:state_not_current".into(),
        ));
    }
    let baselines = state.baselines();
    // Native captures carry mutation times. Prefer the durable time recorded
    // before capture acknowledgement; an unconsumed capture can be newer and
    // is still authoritative until its delivery work commits.
    let pending_capture_modified = pending_native_modified_at(tx, entity, bound.local_id).await?;
    let local_modified = match (state.local_modified_at, pending_capture_modified) {
        (Some(durable), Some(pending)) => Some(durable.max(pending)),
        (durable, pending) => durable.or(pending),
    };
    let observations =
        observe_mapped_fields(config, entity, current, remote, &baselines, local_modified)?;
    let plan = plan_mapped_record(
        config,
        entity,
        current,
        remote,
        &baselines,
        local_modified,
        false,
    )?;
    let acknowledgements = |local: &LiveProjection,
                            names: &std::collections::BTreeSet<String>|
     -> Result<Vec<FieldAcknowledgement>, AppError> {
        observations
            .iter()
            .filter(|(name, _)| names.contains(*name))
            .map(|(name, observation)| {
                let mapping = config
                    .field_mappings
                    .iter()
                    .find(|field| {
                        field.source_field == *name
                            && config.entity_mappings.iter().any(|mapping| {
                                mapping.id == field.entity_mapping_id
                                    && mapping.enabled
                                    && mapping.source_entity == entity.source_key()
                                    && mapping.target_entity == entity.target_key()
                            })
                    })
                    .ok_or_else(|| {
                        AppError::Validation("live_reconciliation:field_missing".into())
                    })?;
                let local = local
                    .comparison_values
                    .get(&mapping.target_field)
                    .cloned()
                    .map_or(Presence::Missing, Presence::Present);
                Ok(FieldAcknowledgement {
                    source_field: name.clone(),
                    fingerprint: observation.fingerprint.clone(),
                    local,
                    remote: observation.remote.clone(),
                    local_observed_at: local_modified,
                    remote_observed_at: remote.modified_at,
                })
            })
            .collect()
    };
    if let RecordDecision::Hold { reason, .. } = &plan.decision {
        let names = observations.keys().cloned().collect();
        let fields = acknowledgements(current, &names)?;
        let conflict_id = live_state::hold(
            &mut *tx,
            &key,
            config,
            live_state::HoldObservation {
                provider_id: ack.source_id,
                fingerprint: &current.mapping_fingerprint,
                revision: state.revision,
                generation: state.local_generation,
                reason: reason.as_str(),
                fields: &fields,
            },
        )
        .await?;
        return Ok((Some(conflict_id), None));
    }
    let pending_authorization = if !plan.local_source_fields.is_empty() {
        let snapshot = SourceSnapshot {
            coverage: None,
            records: vec![record.clone()],
        };
        let assessment =
            super::assess_selected_live_preparation(config, &snapshot, &plan.local_source_fields);
        let batch = assessment.batch.ok_or_else(|| {
            blocked_assessment_error(
                "live_reconciliation:preparation_blocked",
                &assessment.findings,
                assessment.analysis_complete,
            )
        })?;
        let pending = SyncJob {
            id: Uuid::now_v7(),
            provider_id: config.source_provider_id,
            mapping_version: config.reference.to_wire(),
            status: SyncStatus::Running,
            started_at: Some(chrono::Utc::now()),
            finished_at: None,
            stats: serde_json::json!({}),
        };
        sqlx::query("INSERT INTO sync_job(id,provider_id,mapping_version,status,started_at,stats) VALUES ($1,$2,$3,'running',$4,'{}'::jsonb)")
            .bind(pending.id).bind(pending.provider_id).bind(&pending.mapping_version).bind(pending.started_at).execute(&mut **tx).await?;
        let (_, pending_authorization) = catalog
            .commit_pull_locked(&mut *tx, pending, batch, None, authorisation)
            .await?;
        Some(pending_authorization)
    } else {
        None
    };
    let after = live_projection::project_in_transaction(
        &mut *tx,
        config,
        entity,
        bound.local_id,
        remote_schema,
    )
    .await?;
    let RecordDecision::Apply(actions) = &plan.decision else {
        unreachable!()
    };
    let confirmed = actions
        .iter()
        .filter(|(_, action)| **action != FieldAction::WriteRemote)
        .map(|(name, _)| name.clone())
        .collect();
    let fields = acknowledgements(&after, &confirmed)?;
    if fields
        .iter()
        .any(|field| !observations_equal(&field.local, &field.remote))
    {
        return Err(AppError::Conflict(
            "live_reconciliation:unconfirmed_local_result".into(),
        ));
    }
    if !fields.is_empty() {
        live_state::acknowledge(
            &mut *tx,
            &key,
            config,
            &current.mapping_fingerprint,
            state.revision,
            state.local_generation,
            &fields,
        )
        .await?;
    }
    if !plan.remote_patch.is_empty() {
        let event = crate::contexts::sync::domain::OutboundEvent {
            id: ack.event_id,
            source_id: config.source_provider_id,
            resource_type: entity.source_key().into(),
            operation: "update".into(),
            payload: serde_json::json!({"local_id":bound.local_id,"mapping_version":config.reference.to_wire()}),
            status: crate::contexts::sync::domain::OutboundEventStatus::Pending,
            attempts: 0,
            claim_id: None,
            claim_generation: 0,
            recovered: false,
            next_attempt_at: None,
            processed_at: None,
            correlation_id: Some(ack.event_id.to_string()),
            last_error: None,
            created_at: chrono::Utc::now(),
        };
        crate::contexts::sync::infrastructure::persistence::SqlxOutboundEventRepository::new(
            pool.clone(),
        )
        .enqueue_in_transaction(&mut *tx, &event)
        .await?;
    }
    Ok((None, pending_authorization))
}
