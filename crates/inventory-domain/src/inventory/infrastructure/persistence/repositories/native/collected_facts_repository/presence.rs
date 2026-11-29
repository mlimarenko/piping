//! Reversible child observations in the existing collected-field provenance owner.

use super::*;
use crate::inventory::application::child_scan_authority::ChildScanSubject;

#[derive(Clone, Copy)]
pub(super) enum ChildKind {
    Interface,
    VirtualDisk,
}

impl ChildKind {
    fn token(self) -> &'static str {
        match self {
            Self::Interface => "interface",
            Self::VirtualDisk => "virtual_disk",
        }
    }

    fn group(self) -> &'static str {
        match self {
            Self::Interface => "interfaces",
            Self::VirtualDisk => "virtual_disks",
        }
    }

    fn table(self, kind: CollectedFactsInventoryKind) -> Option<(&'static str, &'static str)> {
        match (self, kind) {
            (Self::Interface, CollectedFactsInventoryKind::Device) => {
                Some(("dcim_interface", "device_id"))
            }
            (Self::Interface, CollectedFactsInventoryKind::VirtualMachine) => {
                Some(("virtualization_vminterface", "virtual_machine_id"))
            }
            (Self::VirtualDisk, CollectedFactsInventoryKind::VirtualMachine) => {
                Some(("virtualization_virtualdisk", "virtual_machine_id"))
            }
            _ => None,
        }
    }
}

pub(super) struct ResolvedChild {
    pub(super) id: Uuid,
    pub(super) created: bool,
    pub(super) before: Option<Value>,
}

pub(super) struct ChildWrites {
    pub(super) seen: HashSet<Uuid>,
    pub(super) eligible: bool,
}

impl ChildWrites {
    pub(super) fn new() -> Self {
        Self {
            seen: HashSet::new(),
            eligible: true,
        }
    }
}

pub(super) fn complete_child_group(request: &CollectedFactsIngestRequest, group: &str) -> bool {
    request.observed_at.is_some()
        && request.collection.get(group).is_some_and(|outcome| {
            outcome.status == CollectedFactsCollectionStatus::Complete && outcome.reason.is_none()
        })
}

impl SqlxCollectedFactsRepository {
    /// A token's playbook_run source is resolved through that run's actual frozen
    /// launch and host identity. Another run UUID is not automatically foreign,
    /// and the source-kind string alone is never a certificate. The playbook
    /// catalog owner performs that evaluation inside this transaction.
    pub(super) async fn certified_run(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        run_id: Uuid,
        request: &CollectedFactsIngestRequest,
        child: ChildKind,
    ) -> Result<bool, AppError> {
        if self.approved_runtime_digests.is_empty() {
            return Ok(false);
        }
        let subject = ChildScanSubject {
            run_id,
            source_kind: request.inventory_kind.as_token(),
            source_id: request.inventory_id,
            request_run_id: request.run_id,
            connection_target_id: request.connection_target_id,
            group: child.group(),
        };
        self.child_scan_authority
            .certifies_child_scan(tx, subject, &self.approved_runtime_digests)
            .await
    }

    /// Exclude only database bookkeeping. A changed value, custom field or link
    /// invalidates this row observation rather than adopting a manual edit.
    pub(super) async fn child_row(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
        child: ChildKind,
        id: Uuid,
    ) -> Result<Option<Value>, AppError> {
        let Some((table, parent)) = child.table(kind) else {
            return Ok(None);
        };
        let mut query = QueryBuilder::<Postgres>::new(
            "SELECT to_jsonb(child) - 'created' - 'last_updated' FROM ",
        );
        query
            .push(table)
            .push(" child WHERE child.id = ")
            .push_bind(id)
            .push(" AND child.")
            .push(parent)
            .push(" = ")
            .push_bind(inventory_id)
            .push(" FOR UPDATE");
        Ok(query.build_query_scalar().fetch_optional(&mut **tx).await?)
    }

    pub(super) async fn record_child_present(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        request: &CollectedFactsIngestRequest,
        observation: &FieldObservation,
        child: ChildKind,
        resolved: &ResolvedChild,
    ) -> Result<(), AppError> {
        let key = collected_field_key(child.token(), resolved.id, "presence");
        let previous = Self::presence_record(tx, request, &key).await?;
        if let Some((source_kind, source_id, at, recorded)) = previous {
            if source_kind != "playbook_run"
                || observation.observed_at <= at
                || resolved.before.as_ref() != Some(&recorded)
                || !self.certified_run(tx, source_id, request, child).await?
            {
                return Ok(());
            }
        } else if !resolved.created {
            // An update of a manual or imported row never establishes ownership.
            return Ok(());
        }
        if let Some(current) = Self::child_row(
            tx,
            request.inventory_kind,
            request.inventory_id,
            child,
            resolved.id,
        )
        .await?
        {
            Self::record_field(
                tx,
                request.inventory_kind,
                request.inventory_id,
                &key,
                observation,
                &current,
                false,
            )
            .await?;
        }
        Ok(())
    }

    async fn presence_record(
        tx: &mut Transaction<'_, Postgres>,
        request: &CollectedFactsIngestRequest,
        key: &str,
    ) -> Result<Option<(String, Uuid, DateTime<Utc>, Value)>, AppError> {
        Ok(sqlx::query_as(
            "SELECT source_kind, source_id, observed_at, observed_value
             FROM inventory_collected_field WHERE inventory_kind = $1 AND inventory_id = $2 AND field_key = $3 AND observed_value IS NOT NULL FOR UPDATE",
        ).bind(request.inventory_kind.as_token()).bind(request.inventory_id).bind(key).fetch_optional(&mut **tx).await?)
    }

    /// Called only inside the same child-write savepoint after an eligible full
    /// traversal. Presence changes never mutate the child row or its relations.
    pub(super) async fn reconcile_children(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        request: &CollectedFactsIngestRequest,
        observation: &FieldObservation,
        child: ChildKind,
        seen: &HashSet<Uuid>,
    ) -> Result<(), AppError> {
        let prefix = format!("{}.", child.token());
        let records: Vec<(String, String, Uuid, DateTime<Utc>, Option<Value>)> = sqlx::query_as(
            "SELECT field_key, source_kind, source_id, observed_at, observed_value
             FROM inventory_collected_field WHERE inventory_kind = $1 AND inventory_id = $2 AND starts_with(field_key, $3) AND right(field_key, 9) = '.presence' FOR UPDATE",
        ).bind(request.inventory_kind.as_token()).bind(request.inventory_id).bind(&prefix).fetch_all(&mut **tx).await?;
        for (key, source_kind, source_id, at, recorded) in records {
            let Some(id) = key
                .strip_prefix(&prefix)
                .and_then(|key| key.strip_suffix(".presence"))
                .and_then(|key| Uuid::parse_str(key).ok())
            else {
                continue;
            };
            let Some(recorded) = recorded else {
                continue;
            };
            if seen.contains(&id) || source_kind != "playbook_run" || observation.observed_at <= at
            {
                continue;
            }
            let current =
                Self::child_row(tx, request.inventory_kind, request.inventory_id, child, id)
                    .await?;
            if current.as_ref() != Some(&recorded)
                || !self.certified_run(tx, source_id, request, child).await?
            {
                continue;
            }
            // Keep the last PRESENT value even while advancing absence provenance.
            Self::record_field(
                tx,
                request.inventory_kind,
                request.inventory_id,
                &key,
                observation,
                &recorded,
                true,
            )
            .await?;
        }
        Ok(())
    }
}
