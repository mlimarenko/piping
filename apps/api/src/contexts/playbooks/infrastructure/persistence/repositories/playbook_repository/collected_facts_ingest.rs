//! Playbook side of one token-scoped collected-facts ingestion.
//!
//! The job token, its run/run-group binding and the ingest receipt are playbook
//! data. This module owns the transaction composition and the child-scan
//! certification; the inventory library owns the inventory writes and calls
//! back into this authority at its original points.

use async_trait::async_trait;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::application::child_scan_authority::{
    ChildScanAuthority, ChildScanSubject,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::PreparedCollectedFactsIngest;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::write_transaction;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    CollectedFactsIngestRequest, CollectedFactsIngestResponse, SqlxCollectedFactsRepository,
};

use crate::contexts::playbooks::domain::{
    LaunchSpec, ProjectEntry, catalog::has_certified_child_scan,
};

use super::{append_collected_facts_receipt_tx, lock_job_token_run_tx};

/// Certifies a run's immutable launch and frozen content for one child scan.
pub struct PlaybookChildScanAuthority;

#[async_trait]
impl ChildScanAuthority for PlaybookChildScanAuthority {
    async fn certifies_child_scan(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        subject: ChildScanSubject<'_>,
        approved_runtime_digests: &[String],
    ) -> Result<bool, AppError> {
        let run: Option<(Value, Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
            "SELECT g.launch_spec, g.requested_by_user_id, r.target_id
             FROM playbook_run r JOIN playbook_run_group g ON g.id = r.run_group_id
             WHERE r.id = $1 AND r.source_kind = $2 AND r.source_id = $3",
        )
        .bind(subject.run_id)
        .bind(subject.source_kind)
        .bind(subject.source_id)
        .fetch_optional(&mut **tx)
        .await?;
        let Some((snapshot, Some(_principal), Some(target_id))) = run else {
            return Ok(false);
        };
        let Ok(launch) = serde_json::from_value::<LaunchSpec>(snapshot) else {
            return Ok(false);
        };
        if !approved_runtime_digests.contains(&launch.image_digest)
            || launch.image.trim().is_empty()
            || (subject.run_id == subject.request_run_id
                && target_id != subject.connection_target_id)
            || !launch.targets.iter().any(|target| {
                target.target_id == Some(target_id) && target.source_id == Some(subject.source_id)
            })
            || launch
                .options
                .extra_vars
                .get(format!("piping_inventory_collect_{}", subject.group))
                != Some(&Value::Bool(true))
            || launch
                .options
                .extra_vars
                .get(format!("piping_inventory_write_{}", subject.group))
                != Some(&Value::Bool(true))
        {
            return Ok(false);
        }
        let frozen: Option<(String, Value)> = sqlx::query_as(
            "SELECT tree_sha256, entries FROM playbook_project_revision WHERE project_id = $1 AND revision_id = $2",
        )
        .bind(launch.project_id)
        .bind(launch.revision_id)
        .fetch_optional(&mut **tx)
        .await?;
        let Some((tree, entries)) = frozen else {
            return Ok(false);
        };
        let Ok(entries) = serde_json::from_value::<Vec<ProjectEntry>>(entries) else {
            return Ok(false);
        };
        Ok(tree == launch.tree_sha256 && has_certified_child_scan(&launch, &entries))
    }
}

/// Lock the token's run group, run and token, then revalidate the binding.
///
/// The statement sequence, predicates and error strings are the pre-split
/// ingest gate verbatim; the caller already holds the provenance transaction.
async fn authorize_collected_facts_token_tx(
    tx: &mut Transaction<'_, Postgres>,
    token_id: Uuid,
    run_id: Uuid,
    run_group_id: Uuid,
    connection_target_id: Uuid,
    source_kind: &str,
    source_id: Uuid,
) -> Result<(), AppError> {
    lock_job_token_run_tx(tx, token_id).await?;
    let bound = sqlx::query_scalar::<_, Uuid>(
        r#"
        SELECT jt.run_id
        FROM playbook_job_token jt
        JOIN playbook_run pr ON pr.id = jt.run_id
          AND pr.target_kind = jt.target_kind AND pr.target_id = jt.target_id
          AND pr.source_kind = jt.source_kind AND pr.source_id = jt.source_id
        JOIN playbook_run_group rg ON rg.id = pr.run_group_id
        WHERE jt.id = $1
          AND jt.run_id = $2
          AND pr.run_group_id = $3
          AND jt.target_kind = 'connection_target'
          AND jt.target_id = $4
          AND jt.source_kind = $5
          AND jt.source_id = $6
          AND jt.status = 'active'
          AND jt.revoked_at IS NULL
          AND jt.expires_at > now()
          AND jt.metadata->>'audience' = 'sandbox'
          AND pr.status IN ('leased', 'dispatching', 'running')
          AND pr.finished_at IS NULL
          AND rg.status IN ('leased', 'dispatching', 'running')
          AND rg.finished_at IS NULL
        FOR UPDATE OF jt, pr
        "#,
    )
    .bind(token_id)
    .bind(run_id)
    .bind(run_group_id)
    .bind(connection_target_id)
    .bind(source_kind)
    .bind(source_id)
    .fetch_optional(&mut **tx)
    .await?;
    bound.map(|_| ()).ok_or_else(|| {
        AppError::Forbidden("playbook job token is not scoped to this inventory target".to_string())
    })
}

/// Ingest collected facts for one playbook job token and append its receipt.
pub async fn ingest_collected_facts_with_receipt(
    repository: &SqlxCollectedFactsRepository,
    pool: &PgPool,
    token_id: Uuid,
    request: CollectedFactsIngestRequest,
) -> Result<CollectedFactsIngestResponse, AppError> {
    let binding = (
        request.run_id,
        request.run_group_id,
        request.connection_target_id,
        request.inventory_kind.as_token(),
        request.inventory_id,
    );
    let prepared = SqlxCollectedFactsRepository::prepare_ingest(request)?;
    let mut tx = write_transaction::begin(pool).await?;
    authorize_collected_facts_token_tx(
        &mut tx, token_id, binding.0, binding.1, binding.2, binding.3, binding.4,
    )
    .await?;
    let response = repository.ingest_in_tx(&mut tx, prepared, true).await?;
    append_collected_facts_receipt_tx(&mut tx, token_id, &response).await?;
    tx.commit().await?;
    Ok(response)
}
