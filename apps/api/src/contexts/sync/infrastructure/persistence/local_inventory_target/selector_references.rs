//! Authority for the selector references one commit attaches.
//!
//! `inventory_dataflow_selector` is the single storage for flow endpoints and
//! address-group members, so appending a row hands the caller a reference it did
//! not have: the parent collection action says nothing about the visibility of
//! the attached address group, and the group's persisted members may already
//! reference IP ranges the caller cannot read. The REST writers resolve exactly
//! that through the range owner in `dataflow_repository::references`; a pull or
//! transfer reaches the same owner with the same preimage instead of trusting
//! the provider payload.
//!
//! The persisted selector rows of one owner and side are the preimage and the
//! append is the candidate, because a source observation never removes or
//! rewrites a stored row. A range retained in both sets needs no new read right,
//! so an unchanged selector is not decided again. A group the same commit
//! creates has no persisted member rows, and this writer only stores prefix and
//! IP-address members, so such a row contributes no range dependency.
//!
//! # The owner row is the serialization point
//!
//! A preimage read that is not protected by the owner's own row lock is stale:
//! a flow that already selects a group contributes no decision, yet a concurrent
//! writer may remove that selector and commit between the preimage read and the
//! append, so the append would re-insert the group without any decision. Both
//! REST writers already hold the parent row (`FOR UPDATE`) for their whole
//! rewrite, so this module takes the same lock on every planned selector owner
//! before any planner action decision or preimage read and holds it to commit:
//!
//! 1. the planned flow rows `FOR UPDATE`, ascending by id;
//! 2. the planned address-group rows `FOR UPDATE`, ascending by id;
//! 3. the referenced persisted address groups `FOR SHARE`, ascending by id;
//! 4. the newly attached IP ranges `FOR SHARE`, ascending by id.
//!
//! The kind priority is canonical, not lexical: `inventory_address_group` sorts
//! before `inventory_dataflow`, and a REST flow update takes the flow row first
//! and the selected groups afterwards, so a batch that locked the group first
//! would deadlock with it. Steps 3 and 4 are the range owner's own order and stay
//! unchanged.
//!
//! An owner the plan creates has no row to lock. That is decided by the plan's
//! own intent - no durable domain binding - and never by absence alone: a bound
//! row that is gone is refused as [`MISSING_BOUND_OWNER`] instead of being
//! recreated under an `Update` decision. A selector that references a group
//! which is neither persisted nor created by this plan fails closed; it is never
//! silently skipped.
//!
//! Bindings describe remote identity, so `sync_inventory_binding` is keyed by
//! the durable `sync_domain` that owns the row, not by the transport that
//! happened to deliver it: one domain may carry several transports.

use std::collections::BTreeSet;

use sqlx::{Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use piping_inventory_domain::inventory::domain::native::dataflow::{DataflowEndpointInput, EndpointType};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::native::dataflow_repository::references;
use crate::contexts::sync::domain::{FieldKind, InventoryCommitAuthorisation, InventoryEntity};
use piping_inventory_domain::errors::AppError;

use super::{PlannedRow, dataflow_selectors, template_validation};

/// The canonical error of a bound row the plan expects to update but cannot find.
const MISSING_BOUND_OWNER: &str = "inventory_transfer:bound_row_missing";

/// The range decisions one commit must replay before it becomes durable.
pub(super) struct AttachedReferences {
    ranges: Vec<references::DecidedRange>,
}

/// The selector owners one commit holds, and which of them it creates.
pub(super) struct OwnerLocks {
    created: BTreeSet<(InventoryEntity, Uuid)>,
}

impl OwnerLocks {
    /// Whether this plan creates that owner row, keyed by entity and id so two
    /// kinds that share a UUID value cannot be confused.
    fn is_planned_new(&self, entity: InventoryEntity, id: Uuid) -> bool {
        self.created.contains(&(entity, id))
    }
}

/// The canonical owner lock priority: a flow before the groups its selectors
/// reference. Any other selector owner is ordered after both until its own
/// writer is examined, and every kind is ascending by row id.
fn selector_owner_rank(entity: InventoryEntity) -> u8 {
    match entity {
        InventoryEntity::Dataflow => 0,
        _ => 1,
    }
}

/// Lock every planned selector owner row `FOR UPDATE` before any planner action
/// decision or preimage read.
///
/// The order is the owner-kind rank and then the row id, so two commits that
/// touch an overlapping owner set take it in the same order and the sequence
/// stays compatible with a REST flow update. An absent row is either created by
/// this plan or refused: a row the plan expected to update must still exist.
///
/// `domain_id` is the durable domain the batch writes, the same identity its
/// bindings are stored under; the transport is never the binding key.
pub(super) async fn lock_owners(
    transaction: &mut Transaction<'_, Postgres>,
    planned: &[PlannedRow],
    domain_id: Uuid,
) -> Result<OwnerLocks, AppError> {
    let mut owners: Vec<(u8, Uuid, usize)> = planned
        .iter()
        .enumerate()
        .filter(|(_, plan)| owns_selectors(plan.entity))
        .map(|(index, plan)| (selector_owner_rank(plan.entity), plan.local_id, index))
        .collect();
    owners.sort_unstable();
    owners.dedup_by(|left, right| left.1 == right.1);

    let mut created = BTreeSet::new();
    for (_, id, index) in owners {
        let plan = &planned[index];
        let table = plan
            .entity
            .table()
            .ok_or_else(|| AppError::Internal("inventory_preflight:selector_owner".into()))?;
        let mut query = QueryBuilder::<Postgres>::new("SELECT id FROM ");
        query
            .push(table)
            .push(" WHERE id=")
            .push_bind(id)
            .push(" FOR UPDATE");
        let existing: Option<Uuid> = query
            .build_query_scalar()
            .fetch_optional(&mut **transaction)
            .await?;
        if existing.is_some() {
            continue;
        }
        if is_bound(transaction, domain_id, plan).await? {
            return Err(AppError::Conflict(MISSING_BOUND_OWNER.into()));
        }
        created.insert((plan.entity, id));
    }
    Ok(OwnerLocks { created })
}

/// Whether the durable domain binding already owns this planned row, which is
/// the plan's own statement that it updates that row rather than creating it.
async fn is_bound(
    transaction: &mut Transaction<'_, Postgres>,
    domain_id: Uuid,
    plan: &PlannedRow,
) -> Result<bool, AppError> {
    let bound: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sync_inventory_binding \
         WHERE domain_id=$1 AND source_entity=$2 AND external_id=$3)",
    )
    .bind(domain_id)
    .bind(&plan.source_entity)
    .bind(&plan.external_id)
    .fetch_one(&mut **transaction)
    .await?;
    Ok(bound)
}

fn owns_selectors(entity: InventoryEntity) -> bool {
    entity
        .field_iter()
        .any(|field| matches!(field.kind(), FieldKind::SelectorRows { .. }))
}

/// Decide every reference the planned selector rows newly attach.
///
/// Runs before the writer touches any row: a refused group or range leaves the
/// whole commit free of partial selector, binding or scalar writes. The owner
/// rows are locked first, so no concurrent rewrite can move the preimage between
/// this decision and the append that follows it. The record of the decisions
/// travels back to [`Self::recheck`], which replays them after the last write
/// wait.
pub(super) async fn authorize_attachments(
    transaction: &mut Transaction<'_, Postgres>,
    owners: &OwnerLocks,
    planned: &[PlannedRow],
    admitted: &mut template_validation::AdmittedReferenceReceipt,
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<AttachedReferences, AppError> {
    let mut authorize = template_validation::ReferenceAuthorizer {
        authorisation,
        domain_id: None,
    };
    let mut ranges = Vec::new();
    for plan in planned {
        for selectors in &plan.selectors {
            let stored =
                dataflow_selectors::native_rows(&mut *transaction, plan.local_id, selectors)
                    .await?;
            let appended = dataflow_selectors::appended_rows(selectors, &stored);
            if appended.is_empty() {
                continue;
            }
            let original: Vec<DataflowEndpointInput> =
                stored.iter().map(|row| row.input.clone()).collect();
            let mut candidate = original.clone();
            for row in appended {
                candidate.push(row.endpoint()?);
            }
            let preimage_groups = address_groups(&original);
            let candidate_groups = address_groups(&candidate);
            let referenced: Vec<Uuid> = preimage_groups.union(&candidate_groups).copied().collect();
            let persisted = references::persisted_groups(&mut **transaction, &referenced).await?;
            // A newly referenced group must be either persisted or created by
            // this plan; nothing else may reach the resolver.
            let unresolved: Vec<Uuid> = candidate_groups
                .difference(&preimage_groups)
                .copied()
                .filter(|id| {
                    !persisted.contains(id)
                        && !owners.is_planned_new(InventoryEntity::AddressGroup, *id)
                })
                .collect();
            if !unresolved.is_empty() {
                return Err(AppError::Validation(
                    "Endpoint object does not exist".into(),
                ));
            }
            let attached: Vec<Uuid> = candidate_groups
                .difference(&preimage_groups)
                .copied()
                .collect();
            if !attached.is_empty() {
                template_validation::authorize_attached_group_reads(
                    &mut *transaction,
                    admitted,
                    &attached,
                    planned,
                    domain_id,
                    authorisation,
                )
                .await?;
            }
            let original: Vec<&DataflowEndpointInput> = original
                .iter()
                .filter(|selector| attached_or_retained(selector, &persisted))
                .collect();
            let candidate: Vec<&DataflowEndpointInput> = candidate
                .iter()
                .filter(|selector| attached_or_retained(selector, &persisted))
                .collect();
            ranges.extend(
                references::attach_new_ranges(
                    &mut **transaction,
                    &mut authorize,
                    &original,
                    &candidate,
                )
                .await?,
            );
        }
    }
    // One range row is one read dependency, however many selector sets reach it.
    ranges.sort_by_key(|(id, _)| *id);
    ranges.dedup_by(|left, right| left.0 == right.0);
    Ok(AttachedReferences { ranges })
}

/// Replay the recorded range decisions after the last selector, scalar or job
/// write, immediately before the transaction becomes durable.
pub(super) async fn recheck(
    transaction: &mut Transaction<'_, Postgres>,
    attached: &AttachedReferences,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<(), AppError> {
    let mut authorize = template_validation::ReferenceAuthorizer {
        authorisation,
        domain_id: None,
    };
    references::recheck_ranges(&mut **transaction, &mut authorize, &attached.ranges).await
}

fn address_groups(selectors: &[DataflowEndpointInput]) -> BTreeSet<Uuid> {
    selectors
        .iter()
        .filter(|selector| selector.object_type.is_address_group())
        .filter_map(|selector| selector.object_id)
        .collect()
}

/// Whether the range owner may resolve this selector: a group the same commit
/// creates is not locked here, every other selector keeps the canonical
/// existence and lock contract.
fn attached_or_retained(selector: &DataflowEndpointInput, persisted: &BTreeSet<Uuid>) -> bool {
    match selector.object_type {
        EndpointType::AddressGroup => selector.object_id.is_some_and(|id| persisted.contains(&id)),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::super::SourceTimestamps;
    use super::*;
    use crate::contexts::sync::domain::{Provider, ProviderType};
    use crate::contexts::sync::infrastructure::{ProviderRepository, SqlxProviderRepository};

    fn planned(entity: InventoryEntity, id: Uuid) -> PlannedRow {
        PlannedRow {
            entity,
            source_entity: entity.source_key().into(),
            external_id: "1".into(),
            local_id: id,
            source_timestamps: SourceTimestamps::default(),
            columns: Vec::new(),
            reference_targets: Default::default(),
            relations: Vec::new(),
            junctions: Vec::new(),
            selectors: Vec::new(),
        }
    }

    fn is_lock_unavailable(error: &sqlx::Error) -> bool {
        matches!(error, sqlx::Error::Database(database) if database.code().as_deref() == Some("55P03"))
    }

    async fn seed_address_group(pool: &sqlx::PgPool, id: Uuid) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('piping.inventory_origin','native',true)")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO inventory_address_group \
             (id, name, description, comments, owner_id, tenant_id, tags, custom_field_data) \
             VALUES ($1, $2, '', '', NULL, NULL, '{}'::text[], '{}'::jsonb)",
        )
        .bind(id)
        .bind(format!("pip368-order-group-{id}"))
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }

    async fn seed_flow(pool: &sqlx::PgPool, id: Uuid) -> Result<(), sqlx::Error> {
        // 0048 installs a capture trigger that refuses inventory writes without
        // provenance; the fixture declares itself the native origin, exactly as
        // the writer transaction does.
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('piping.inventory_origin','native',true)")
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO inventory_dataflow (id, name) VALUES ($1, $2)")
            .bind(id)
            .bind(format!("pip368-order-flow-{id}"))
            .execute(&mut *tx)
            .await?;
        tx.commit().await
    }

    /// Row cleanup runs through the same capture trigger as a write, so the
    /// fixture declares the native origin here too.
    async fn delete_inventory_row(
        pool: &sqlx::PgPool,
        statement: &'static str,
        id: Uuid,
    ) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('piping.inventory_origin','native',true)")
            .execute(&mut *tx)
            .await?;
        sqlx::query(statement).bind(id).execute(&mut *tx).await?;
        tx.commit().await
    }

    /// One durable domain and the transport that writes it. The two identities
    /// are deliberately distinct: one domain may carry several transports, so a
    /// binding keyed by the transport would not be this domain's binding.
    async fn seed_domain_and_provider(
        pool: &sqlx::PgPool,
        domain: Uuid,
        provider: Uuid,
    ) -> Result<(), AppError> {
        let providers = SqlxProviderRepository::new(pool.clone());
        providers
            .create(Provider {
                id: domain,
                domain_id: domain,
                name: format!("pip368-order-domain-{domain}"),
                provider_type: ProviderType::Netbox,
                config: serde_json::json!({}),
                is_enabled: false,
            })
            .await?;
        providers.delete(domain).await?;
        providers
            .create(Provider {
                id: provider,
                domain_id: domain,
                name: format!("pip368-order-provider-{provider}"),
                provider_type: ProviderType::Netbox,
                config: serde_json::json!({}),
                is_enabled: true,
            })
            .await?;
        Ok(())
    }

    /// The owner row lock this module takes before the preimage read is the
    /// serialization point: another connection's owner mutation is refused while
    /// it is held and completes once it is released.
    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL"]
    async fn owner_row_lock_refuses_a_concurrent_owner_mutation_until_commit()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let pool = sqlx::PgPool::connect(&std::env::var("PIPING_DATABASE__URL")?).await?;
        let group = Uuid::now_v7();
        seed_address_group(&pool, group).await?;

        let mut authority = pool.begin().await?;
        let locked = lock_owners(
            &mut authority,
            &[planned(InventoryEntity::AddressGroup, group)],
            Uuid::now_v7(),
        )
        .await?;
        assert!(
            !locked.is_planned_new(InventoryEntity::AddressGroup, group),
            "a persisted owner is locked, not treated as a plan creation"
        );
        let mut concurrent = pool.begin().await?;
        let refused: Result<Uuid, sqlx::Error> = sqlx::query_scalar(
            "SELECT id FROM inventory_address_group WHERE id=$1 FOR UPDATE NOWAIT",
        )
        .bind(group)
        .fetch_one(&mut *concurrent)
        .await;
        assert!(
            refused.as_ref().err().is_some_and(is_lock_unavailable),
            "the held owner lock must refuse a concurrent owner mutation: {refused:?}"
        );
        concurrent.rollback().await?;

        authority.commit().await?;
        let mut released = pool.begin().await?;
        let acquired: Uuid = sqlx::query_scalar(
            "SELECT id FROM inventory_address_group WHERE id=$1 FOR UPDATE NOWAIT",
        )
        .bind(group)
        .fetch_one(&mut *released)
        .await?;
        assert_eq!(acquired, group, "the released lock admits the mutation");
        released.rollback().await?;

        delete_inventory_row(
            &pool,
            "DELETE FROM inventory_address_group WHERE id=$1",
            group,
        )
        .await?;
        pool.close().await;
        Ok(())
    }

    /// Both selector owner kinds are locked and stay locked until the
    /// transaction ends.
    ///
    /// The kind priority (flow before address group) is a source property, not a
    /// probe here: a bounded attempt to discriminate it through a lock timeout
    /// showed that after the timed-out statement the earlier owner lock was no
    /// longer visible to a `NOWAIT` probe, so such a probe cannot distinguish the
    /// two orders. The priority stays reviewed in the production code; this test
    /// only claims what it observes.
    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL"]
    async fn owner_locks_cover_both_owner_kinds_and_are_held()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let pool = sqlx::PgPool::connect(&std::env::var("PIPING_DATABASE__URL")?).await?;
        let flow = Uuid::now_v7();
        let group = Uuid::now_v7();
        seed_flow(&pool, flow).await?;
        seed_address_group(&pool, group).await?;
        let domain = Uuid::now_v7();
        let owners = [
            planned(InventoryEntity::AddressGroup, group),
            planned(InventoryEntity::Dataflow, flow),
        ];

        let mut holder = pool.begin().await?;
        let locked = lock_owners(&mut holder, &owners, domain).await?;
        assert!(
            !locked.is_planned_new(InventoryEntity::AddressGroup, group)
                && !locked.is_planned_new(InventoryEntity::Dataflow, flow),
            "both owner rows exist, so neither is a plan creation"
        );
        // A refused probe aborts its own block, so each row is inspected in its
        // own transaction.
        let mut flow_probe = pool.begin().await?;
        let flow_busy: Result<Uuid, sqlx::Error> =
            sqlx::query_scalar("SELECT id FROM inventory_dataflow WHERE id=$1 FOR UPDATE NOWAIT")
                .bind(flow)
                .fetch_one(&mut *flow_probe)
                .await;
        assert!(
            flow_busy.as_ref().err().is_some_and(is_lock_unavailable),
            "the flow row is held"
        );
        flow_probe.rollback().await?;
        let mut group_probe = pool.begin().await?;
        let group_busy: Result<Uuid, sqlx::Error> = sqlx::query_scalar(
            "SELECT id FROM inventory_address_group WHERE id=$1 FOR UPDATE NOWAIT",
        )
        .bind(group)
        .fetch_one(&mut *group_probe)
        .await;
        assert!(
            group_busy.as_ref().err().is_some_and(is_lock_unavailable),
            "the group row is held"
        );
        group_probe.rollback().await?;
        holder.rollback().await?;

        delete_inventory_row(&pool, "DELETE FROM inventory_dataflow WHERE id=$1", flow).await?;
        delete_inventory_row(
            &pool,
            "DELETE FROM inventory_address_group WHERE id=$1",
            group,
        )
        .await?;
        pool.close().await;
        Ok(())
    }

    /// A new owner is the plan's own statement, never mere absence: a bound row
    /// that is gone fails closed, and the created set is keyed by entity and id.
    ///
    /// The binding is keyed by the durable domain the batch writes, so the
    /// lookup finds it under that domain only: another domain's binding does not
    /// make this owner bound, and an unbound owner stays a plan creation.
    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL"]
    async fn planned_new_owner_comes_from_the_plan_not_from_absence()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let pool = sqlx::PgPool::connect(&std::env::var("PIPING_DATABASE__URL")?).await?;
        let domain = Uuid::now_v7();
        let provider = Uuid::now_v7();
        let other_domain = Uuid::now_v7();
        let gone = Uuid::now_v7();
        let fresh = Uuid::now_v7();
        let flow = Uuid::now_v7();
        let mut bound = planned(InventoryEntity::AddressGroup, gone);
        seed_domain_and_provider(&pool, domain, provider).await?;
        sqlx::query("INSERT INTO sync_domain (id, name) VALUES ($1, $2)")
            .bind(other_domain)
            .bind(format!("pip368-order-other-domain-{other_domain}"))
            .execute(&pool)
            .await?;
        sqlx::query(
            "INSERT INTO sync_inventory_binding \
             (domain_id, source_entity, external_id, target_entity, local_id) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(domain)
        .bind(&bound.source_entity)
        .bind(&bound.external_id)
        .bind(InventoryEntity::AddressGroup.target_key())
        .bind(gone)
        .execute(&pool)
        .await?;
        bound.external_id = "1".into();

        let mut transaction = pool.begin().await?;
        let refusal = lock_owners(&mut transaction, std::slice::from_ref(&bound), domain).await;
        assert!(
            matches!(&refusal, Err(AppError::Conflict(code)) if code == MISSING_BOUND_OWNER),
            "a bound row that is gone must fail closed"
        );
        transaction.rollback().await?;

        let mut transaction = pool.begin().await?;
        let elsewhere =
            lock_owners(&mut transaction, std::slice::from_ref(&bound), other_domain).await?;
        assert!(
            elsewhere.is_planned_new(InventoryEntity::AddressGroup, gone),
            "a binding stored under another domain does not make this owner bound"
        );
        transaction.rollback().await?;

        let mut transaction = pool.begin().await?;
        let mut fresh_plan = planned(InventoryEntity::AddressGroup, fresh);
        fresh_plan.external_id = "2".into();
        let created = lock_owners(
            &mut transaction,
            &[fresh_plan, planned(InventoryEntity::Dataflow, flow)],
            domain,
        )
        .await?;
        assert!(created.is_planned_new(InventoryEntity::AddressGroup, fresh));
        assert!(created.is_planned_new(InventoryEntity::Dataflow, flow));
        assert!(
            !created.is_planned_new(InventoryEntity::AddressGroup, flow),
            "the created set is keyed by entity, not by a bare UUID value"
        );
        transaction.rollback().await?;

        sqlx::query("DELETE FROM sync_inventory_binding WHERE domain_id=$1 AND local_id=$2")
            .bind(domain)
            .bind(gone)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM sync_provider WHERE id=$1")
            .bind(provider)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM rbac_policy WHERE name=$1")
            .bind(format!("inventory-source-default:{domain}"))
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM service_principal WHERE owner_domain_id=$1")
            .bind(domain)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM sync_domain WHERE id = ANY($1)")
            .bind(&[domain, other_domain][..])
            .execute(&pool)
            .await?;
        pool.close().await;
        Ok(())
    }
}
