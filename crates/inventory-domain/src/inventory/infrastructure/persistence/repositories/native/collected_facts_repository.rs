use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{Acquire, PgPool, Postgres, QueryBuilder, Transaction};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::errors::AppError;
use crate::inventory::application::child_scan_authority::ChildScanAuthority;

use super::super::content_type_lookup::lookup_content_type_id_tx;
use super::super::helpers::derive_slug;
use super::ipam_repository::normalize_cidr;

mod presence;
#[cfg(test)]
mod unowned_fixture;
#[cfg(test)]
mod unowned_tests;
use presence::{ChildKind, ChildWrites, ResolvedChild, complete_child_group};

const PLATFORM_CREATION_LOCK_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('piping.dcim_platform.tree_id', 0))";
const PLATFORM_INSERT_SQL: &str = r#"
    INSERT INTO dcim_platform (
        id, custom_field_data, name, slug, description, manufacturer_id,
        level, lft, rght, tree_id, comments
    )
    VALUES (
        uuidv7(), '{}'::jsonb, $1, $2, '', NULL,
        0, 1, 2, (SELECT COALESCE(MAX(tree_id), 0) + 1 FROM dcim_platform), ''
    )
    ON CONFLICT DO NOTHING
    RETURNING id
    "#;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CollectedFactsInventoryKind {
    Device,
    VirtualMachine,
}

impl CollectedFactsInventoryKind {
    pub fn as_token(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::VirtualMachine => "virtual_machine",
        }
    }

    fn interface_content_type(self) -> (&'static str, &'static str) {
        match self {
            Self::Device => ("dcim", "interface"),
            Self::VirtualMachine => ("virtualization", "vminterface"),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema, Default)]
pub struct CollectedPlatformFacts {
    pub name: Option<String>,
    pub slug: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema, Default)]
pub struct CollectedHardwareFacts {
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub product_uuid: Option<String>,
    pub cpu_count: Option<i32>,
    pub memory_mb: Option<i32>,
    pub disk_mb: Option<i32>,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema, Default)]
pub struct CollectedInterfaceFacts {
    pub name: String,
    pub label: Option<String>,
    pub description: Option<String>,
    pub interface_type: Option<String>,
    pub enabled: Option<bool>,
    pub mtu: Option<i32>,
    pub mac: Option<String>,
    /// Every observed interface address as one CIDR per entry, IPv4 and IPv6 in
    /// the same list. The request boundary validates and canonicalizes them; an
    /// empty list is an absent observation, never an observed empty set.
    #[serde(default)]
    pub addresses: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema, Default)]
pub struct CollectedDiskFacts {
    pub name: String,
    pub size_mb: Option<i32>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct CollectedFactsWritePolicy {
    #[serde(default = "default_true")]
    pub write_platform: bool,
    #[serde(default = "default_true")]
    pub write_device_type: bool,
    #[serde(default = "default_true")]
    pub write_serial: bool,
    #[serde(default = "default_true")]
    pub write_resources: bool,
    #[serde(default = "default_true")]
    pub write_interfaces: bool,
    #[serde(default = "default_true")]
    pub write_ip_addresses: bool,
    #[serde(default = "default_true")]
    pub write_mac_addresses: bool,
    #[serde(default = "default_true")]
    pub write_virtual_disks: bool,
    #[serde(default = "default_true")]
    pub write_ansible_custom_fields: bool,
}

impl Default for CollectedFactsWritePolicy {
    fn default() -> Self {
        Self {
            write_platform: true,
            write_device_type: true,
            write_serial: true,
            write_resources: true,
            write_interfaces: true,
            write_ip_addresses: true,
            write_mac_addresses: true,
            write_virtual_disks: true,
            write_ansible_custom_fields: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct CollectedFactsIngestRequest {
    pub run_group_id: Uuid,
    pub run_id: Uuid,
    pub connection_target_id: Uuid,
    pub inventory_kind: CollectedFactsInventoryKind,
    pub inventory_id: Uuid,
    pub target_name: Option<String>,
    pub platform: Option<CollectedPlatformFacts>,
    pub hardware: Option<CollectedHardwareFacts>,
    /// Omitted means unobserved; an explicit empty list is an observed empty set.
    #[serde(default)]
    pub interfaces: Option<Vec<CollectedInterfaceFacts>>,
    /// Mounted-filesystem/Windows-volume observations, with the same presence rule.
    #[serde(default)]
    pub virtual_disks: Option<Vec<CollectedDiskFacts>>,
    #[serde(default)]
    pub write_policy: CollectedFactsWritePolicy,
    /// Optional producer observations, keyed by the existing result group names.
    /// These are descriptive only and never grant authority to reconcile absence.
    #[serde(default)]
    pub collection: HashMap<String, CollectedFactsCollectionOutcome>,
    /// When the source observed these facts. Defaults to the ingest time.
    #[serde(default)]
    pub observed_at: Option<DateTime<Utc>>,
    pub raw_facts: Option<Value>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CollectedFactsGroupStatus {
    Success,
    Skipped,
    Error,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, ToSchema, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CollectedFactsCollectionStatus {
    #[default]
    Unreported,
    Complete,
    Partial,
    Skipped,
    Error,
}

/// Bounded producer reasons; no provider output or secrets are accepted here.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CollectedFactsCollectionReason {
    Disabled,
    ProviderUnavailable,
    PermissionDenied,
    IncompleteObservation,
    ProjectionLoss,
    InvalidRecord,
    AmbiguousRecord,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CollectedFactsCollectionOutcome {
    pub status: CollectedFactsCollectionStatus,
    pub reason: Option<CollectedFactsCollectionReason>,
}

/// Actual write outcome, independent of collection completeness.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct CollectedFactsWriteOutcome {
    pub status: CollectedFactsGroupStatus,
    pub reason: Option<String>,
    pub updated: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct CollectedFactsGroupOutcome {
    pub group: String,
    pub collection: CollectedFactsCollectionOutcome,
    pub write: CollectedFactsWriteOutcome,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct CollectedFactsIngestResponse {
    pub ingested: bool,
    pub inventory_kind: CollectedFactsInventoryKind,
    pub inventory_id: Uuid,
    pub platform_id: Option<Uuid>,
    pub device_type_id: Option<Uuid>,
    pub interface_count: usize,
    pub ip_address_count: usize,
    pub mac_address_count: usize,
    pub disk_count: usize,
    pub conflict_count: usize,
    pub skipped_count: usize,
    /// Effective observation time stored with the accepted fields.
    pub observed_at: DateTime<Utc>,
    /// Outcome per write group: success, skipped or error, with a reason.
    pub groups: Vec<CollectedFactsGroupOutcome>,
}

#[derive(Clone)]
pub struct SqlxCollectedFactsRepository {
    pool: PgPool,
    approved_runtime_digests: Vec<String>,
    child_scan_authority: Arc<dyn ChildScanAuthority>,
}

/// A request that passed pre-transaction validation and normalization.
///
/// The caller's `observed_at` stays untouched: absence there still means "no
/// caller-supplied timestamp" for the child-presence guard. The resolved
/// observation time is carried separately and used for the stored observation
/// and the response.
pub struct PreparedCollectedFactsIngest {
    request: CollectedFactsIngestRequest,
    observed_at: DateTime<Utc>,
}

#[derive(Default)]
struct IngestCounters {
    interface_count: usize,
    ip_address_count: usize,
    mac_address_count: usize,
    disk_count: usize,
    conflict_count: usize,
    source_conflict_count: usize,
    skipped_count: usize,
    ip_skipped_count: usize,
    ip_skip_reason: Option<&'static str>,
}

/// Stored values of one interface row on a host.
struct StoredInterface {
    label: String,
    description: String,
    interface_type: String,
    enabled: bool,
    mtu: Option<i32>,
}

/// What a read-only MAC lookup would attach: an existing row of this
/// interface, one free row, a new row, or an ambiguity that must not be merged.
enum MacCandidate {
    Attached(Uuid),
    Unassigned(Uuid),
    Missing,
    Ambiguous,
}

/// One typed assignment for the dynamic interface update.
enum InterfaceFieldValue {
    Text(String),
    Bool(bool),
    Integer(Option<i32>),
}

#[derive(Default)]
struct PrimaryIpv4Candidate {
    id: Option<Uuid>,
    ambiguous: bool,
}

impl PrimaryIpv4Candidate {
    fn consider(&mut self, id: Uuid) {
        match self.id {
            None => self.id = Some(id),
            Some(existing) if existing != id => self.ambiguous = true,
            Some(_) => {}
        }
    }

    fn into_unambiguous(self) -> Option<Uuid> {
        (!self.ambiguous).then_some(self.id).flatten()
    }
}

/// Identifies the interface row and ingest run an interface's IPs belong to.
struct InterfaceIpTarget {
    kind: CollectedFactsInventoryKind,
    inventory_id: Uuid,
    content_type_id: Uuid,
    interface_id: Uuid,
    run_group_id: Uuid,
}

/// Source and time attached to every accepted field observation.
#[derive(Debug, Clone)]
struct FieldObservation {
    source_kind: String,
    source_id: Uuid,
    observed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldDecision {
    Apply,
    ManualOverride,
    Stale,
}

/// A field decision plus whether another source disagreed about the value.
struct FieldOutcome {
    decision: FieldDecision,
    source_conflict: bool,
}

/// What a single group did. `Skipped` carries a stable reason token.
enum GroupApply {
    Applied { updated: usize, skipped: usize },
    Skipped(&'static str),
    Conflict(&'static str),
}

/// Current stored values of the object-level fields this path owns.
struct ObjectFields {
    platform_id: Value,
    device_type_id: Value,
    serial: Value,
    vcpus: Value,
    memory: Value,
    disk: Value,
    ansible: Value,
}

impl SqlxCollectedFactsRepository {
    pub fn new(pool: PgPool, child_scan_authority: Arc<dyn ChildScanAuthority>) -> Self {
        Self {
            pool,
            approved_runtime_digests: Vec::new(),
            child_scan_authority,
        }
    }

    pub fn with_approved_inventory_runtime_digests(mut self, digests: &[String]) -> Self {
        self.approved_runtime_digests = digests.to_vec();
        self
    }

    /// Validate and normalize a request before any transaction opens.
    pub fn prepare_ingest(
        mut request: CollectedFactsIngestRequest,
    ) -> Result<PreparedCollectedFactsIngest, AppError> {
        let observed_at = request.observed_at.unwrap_or_else(Utc::now);
        validate_observed_at(observed_at, Utc::now())?;
        validate_collection(&request.collection)?;
        normalize_request_addresses(&mut request)?;
        Ok(PreparedCollectedFactsIngest {
            request,
            observed_at,
        })
    }

    /// Ingest one prepared request in its own transaction without a job token.
    pub async fn ingest(
        &self,
        request: CollectedFactsIngestRequest,
    ) -> Result<CollectedFactsIngestResponse, AppError> {
        let prepared = Self::prepare_ingest(request)?;
        let mut tx = super::super::write_transaction::begin(&self.pool).await?;
        let response = self.ingest_in_tx(&mut tx, prepared, false).await?;
        tx.commit().await?;
        Ok(response)
    }

    /// Ingest one prepared request inside the caller's transaction.
    ///
    /// The job-token binding, the ingest receipt and the commit belong to the
    /// caller; this function owns the inventory writes exactly once.
    pub async fn ingest_in_tx(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        prepared: PreparedCollectedFactsIngest,
        job_token_bound: bool,
    ) -> Result<CollectedFactsIngestResponse, AppError> {
        let PreparedCollectedFactsIngest {
            request,
            observed_at,
        } = prepared;
        let (source_kind, source_id) = if job_token_bound {
            ("playbook_run".to_string(), request.run_id)
        } else {
            ("run_group".to_string(), request.run_group_id)
        };
        let observation = FieldObservation {
            source_kind,
            source_id,
            observed_at,
        };
        Self::ensure_inventory_object_exists(tx, &request).await?;
        let trusted_interfaces = job_token_bound
            && self
                .certified_run(tx, request.run_id, &request, ChildKind::Interface)
                .await?;
        let trusted_disks = job_token_bound
            && request.inventory_kind == CollectedFactsInventoryKind::VirtualMachine
            && self
                .certified_run(tx, request.run_id, &request, ChildKind::VirtualDisk)
                .await?;

        super::super::dcim::hardware_graph::lock_hardware_graph(tx).await?;

        let mut groups = Vec::new();
        let mut counters = IngestCounters::default();
        let mut platform_id = None;
        let mut device_type_id = None;

        groups.push(if !request.write_policy.write_platform {
            group_outcome(
                "platform",
                CollectedFactsGroupStatus::Skipped,
                Some("write_policy_disabled"),
                0,
                0,
            )
        } else if request
            .platform
            .as_ref()
            .and_then(|value| clean_optional(value.name.as_deref()))
            .is_none()
        {
            group_outcome(
                "platform",
                CollectedFactsGroupStatus::Skipped,
                Some("no_data"),
                0,
                0,
            )
        } else {
            let mut savepoint = tx.begin().await?;
            match Self::apply_platform(&mut savepoint, &request, &observation).await {
                Ok((apply, resolved)) => {
                    savepoint.commit().await?;
                    platform_id = resolved;
                    apply_outcome("platform", apply)
                }
                Err(error) => {
                    savepoint.rollback().await?;
                    tracing::warn!(target: "piping_backend::contexts::inventory::infrastructure::persistence::repositories::native::collected_facts_repository", group = "platform", error = %error, "collected facts group failed");
                    group_outcome(
                        "platform",
                        CollectedFactsGroupStatus::Error,
                        Some("write_failed"),
                        0,
                        0,
                    )
                }
            }
        });

        groups.push(if request.inventory_kind != CollectedFactsInventoryKind::Device {
            group_outcome(
                "device_type",
                CollectedFactsGroupStatus::Skipped,
                Some("not_applicable"),
                0,
                0,
            )
        } else if !request.write_policy.write_device_type {
            group_outcome(
                "device_type",
                CollectedFactsGroupStatus::Skipped,
                Some("write_policy_disabled"),
                0,
                0,
            )
        } else if device_type_identity(request.hardware.as_ref()).is_none() {
            group_outcome(
                "device_type",
                CollectedFactsGroupStatus::Skipped,
                Some("no_data"),
                0,
                0,
            )
        } else {
            let mut savepoint = tx.begin().await?;
            match Self::apply_device_type(&mut savepoint, &request, &observation).await {
                Ok((apply, resolved)) => {
                    savepoint.commit().await?;
                    device_type_id = resolved;
                    apply_outcome("device_type", apply)
                }
                Err(error) => {
                    savepoint.rollback().await?;
                    tracing::warn!(target: "piping_backend::contexts::inventory::infrastructure::persistence::repositories::native::collected_facts_repository", group = "device_type", error = %error, "collected facts group failed");
                    group_outcome(
                        "device_type",
                        CollectedFactsGroupStatus::Error,
                        Some("write_failed"),
                        0,
                        0,
                    )
                }
            }
        });

        groups.push(if !request.write_policy.write_serial {
            group_outcome(
                "serial",
                CollectedFactsGroupStatus::Skipped,
                Some("write_policy_disabled"),
                0,
                0,
            )
        } else if collected_serial(&request).is_none() {
            group_outcome(
                "serial",
                CollectedFactsGroupStatus::Skipped,
                Some("no_data"),
                0,
                0,
            )
        } else {
            let mut savepoint = tx.begin().await?;
            match Self::apply_serial(&mut savepoint, &request, &observation).await {
                Ok(apply) => {
                    savepoint.commit().await?;
                    if matches!(apply, GroupApply::Conflict(_)) {
                        counters.conflict_count += 1;
                    }
                    apply_outcome("serial", apply)
                }
                Err(error) => {
                    savepoint.rollback().await?;
                    tracing::warn!(target: "piping_backend::contexts::inventory::infrastructure::persistence::repositories::native::collected_facts_repository", group = "serial", error = %error, "collected facts group failed");
                    group_outcome(
                        "serial",
                        CollectedFactsGroupStatus::Error,
                        Some("write_failed"),
                        0,
                        0,
                    )
                }
            }
        });

        groups.push(if request.inventory_kind != CollectedFactsInventoryKind::VirtualMachine {
            group_outcome(
                "resources",
                CollectedFactsGroupStatus::Skipped,
                Some("not_applicable"),
                0,
                0,
            )
        } else if !request.write_policy.write_resources {
            group_outcome(
                "resources",
                CollectedFactsGroupStatus::Skipped,
                Some("write_policy_disabled"),
                0,
                0,
            )
        } else if !has_resource_facts(request.hardware.as_ref()) {
            group_outcome(
                "resources",
                CollectedFactsGroupStatus::Skipped,
                Some("no_data"),
                0,
                0,
            )
        } else {
            let mut savepoint = tx.begin().await?;
            match Self::apply_resources(&mut savepoint, &request, &observation).await {
                Ok(apply) => {
                    savepoint.commit().await?;
                    apply_outcome("resources", apply)
                }
                Err(error) => {
                    savepoint.rollback().await?;
                    tracing::warn!(target: "piping_backend::contexts::inventory::infrastructure::persistence::repositories::native::collected_facts_repository", group = "resources", error = %error, "collected facts group failed");
                    group_outcome(
                        "resources",
                        CollectedFactsGroupStatus::Error,
                        Some("write_failed"),
                        0,
                        0,
                    )
                }
            }
        });

        groups.push(if !request.write_policy.write_ansible_custom_fields {
            group_outcome(
                "ansible",
                CollectedFactsGroupStatus::Skipped,
                Some("write_policy_disabled"),
                0,
                0,
            )
        } else {
            let mut savepoint = tx.begin().await?;
            match Self::apply_ansible(&mut savepoint, &request, &observation).await {
                Ok(apply) => {
                    savepoint.commit().await?;
                    apply_outcome("ansible", apply)
                }
                Err(error) => {
                    savepoint.rollback().await?;
                    tracing::warn!(target: "piping_backend::contexts::inventory::infrastructure::persistence::repositories::native::collected_facts_repository", group = "ansible", error = %error, "collected facts group failed");
                    group_outcome(
                        "ansible",
                        CollectedFactsGroupStatus::Error,
                        Some("write_failed"),
                        0,
                        0,
                    )
                }
            }
        });

        let interfaces_failed;
        groups.push(if !request.write_policy.write_interfaces {
            interfaces_failed = false;
            group_outcome(
                "interfaces",
                CollectedFactsGroupStatus::Skipped,
                Some("write_policy_disabled"),
                0,
                0,
            )
        } else if request.interfaces.is_none() {
            interfaces_failed = false;
            group_outcome(
                "interfaces",
                CollectedFactsGroupStatus::Skipped,
                Some("no_data"),
                0,
                0,
            )
        } else {
            let before_interface = counters.interface_count;
            let before_ip = counters.ip_address_count;
            let before_mac = counters.mac_address_count;
            let before_skipped = counters.skipped_count;
            let before_conflict = counters.conflict_count;
            let before_source_conflict = counters.source_conflict_count;
            let before_ip_skipped = counters.ip_skipped_count;
            let before_ip_reason = counters.ip_skip_reason;
            let mut savepoint = tx.begin().await?;
            let applied = async {
                let writes = self.upsert_interfaces(&mut savepoint, &request, &observation, &mut counters, trusted_interfaces).await?;
                    if trusted_interfaces && writes.eligible && complete_child_group(&request, "interfaces") {
                        self.reconcile_children(&mut savepoint, &request, &observation, ChildKind::Interface, &writes.seen).await?;
                    }
                Ok::<(), AppError>(())
            }.await;
            match applied {
                Ok(()) => {
                    savepoint.commit().await?;
                    interfaces_failed = false;
                    let reason = if counters.source_conflict_count > before_source_conflict {
                        Some("source_conflict")
                    } else if counters.conflict_count > before_conflict {
                        Some("conflict")
                    } else {
                        None
                    };
                    group_outcome(
                        "interfaces",
                        CollectedFactsGroupStatus::Success,
                        reason,
                        counters.interface_count,
                        counters.skipped_count,
                    )
                }
                Err(error) => {
                    savepoint.rollback().await?;
                    counters.interface_count = before_interface;
                    counters.ip_address_count = before_ip;
                    counters.mac_address_count = before_mac;
                    counters.skipped_count = before_skipped;
                    counters.conflict_count = before_conflict;
                    counters.source_conflict_count = before_source_conflict;
                    counters.ip_skipped_count = before_ip_skipped;
                    counters.ip_skip_reason = before_ip_reason;
                    tracing::warn!(target: "piping_backend::contexts::inventory::infrastructure::persistence::repositories::native::collected_facts_repository", group = "interfaces", error = %error, "collected facts group failed");
                    interfaces_failed = true;
                    group_outcome(
                        "interfaces",
                        CollectedFactsGroupStatus::Error,
                        Some("write_failed"),
                        0,
                        0,
                    )
                }
            }
        });

        groups.push(group_outcome(
            "ip_addresses",
            if !request.write_policy.write_ip_addresses {
                CollectedFactsGroupStatus::Skipped
            } else if !request.write_policy.write_interfaces {
                CollectedFactsGroupStatus::Skipped
            } else if interfaces_failed {
                CollectedFactsGroupStatus::Error
            } else if !has_interface_addresses(&request, true) {
                CollectedFactsGroupStatus::Skipped
            } else if counters.ip_address_count == 0 && counters.ip_skipped_count > 0 {
                CollectedFactsGroupStatus::Skipped
            } else {
                CollectedFactsGroupStatus::Success
            },
            if !request.write_policy.write_ip_addresses {
                Some("write_policy_disabled")
            } else if !request.write_policy.write_interfaces {
                Some("interfaces_disabled")
            } else if interfaces_failed {
                Some("write_failed")
            } else if !has_interface_addresses(&request, true) {
                Some("no_data")
            } else {
                counters.ip_skip_reason
            },
            counters.ip_address_count,
            counters.ip_skipped_count,
        ));

        groups.push(group_outcome(
            "mac_addresses",
            if !request.write_policy.write_mac_addresses {
                CollectedFactsGroupStatus::Skipped
            } else if !request.write_policy.write_interfaces {
                CollectedFactsGroupStatus::Skipped
            } else if interfaces_failed {
                CollectedFactsGroupStatus::Error
            } else if !has_interface_addresses(&request, false) {
                CollectedFactsGroupStatus::Skipped
            } else {
                CollectedFactsGroupStatus::Success
            },
            if !request.write_policy.write_mac_addresses {
                Some("write_policy_disabled")
            } else if !request.write_policy.write_interfaces {
                Some("interfaces_disabled")
            } else if interfaces_failed {
                Some("write_failed")
            } else if !has_interface_addresses(&request, false) {
                Some("no_data")
            } else {
                None
            },
            counters.mac_address_count,
            0,
        ));

        groups.push(if request.inventory_kind != CollectedFactsInventoryKind::VirtualMachine {
            group_outcome(
                "virtual_disks",
                CollectedFactsGroupStatus::Skipped,
                Some("not_applicable"),
                0,
                0,
            )
        } else if !request.write_policy.write_virtual_disks {
            group_outcome(
                "virtual_disks",
                CollectedFactsGroupStatus::Skipped,
                Some("write_policy_disabled"),
                0,
                0,
            )
        } else if request.virtual_disks.is_none() {
            group_outcome(
                "virtual_disks",
                CollectedFactsGroupStatus::Skipped,
                Some("no_data"),
                0,
                0,
            )
        } else {
            let before_disk = counters.disk_count;
            let before_skipped = counters.skipped_count;
            let mut savepoint = tx.begin().await?;
            let applied = async {
                let writes = self.upsert_virtual_disks(&mut savepoint, &request, &observation, &mut counters, trusted_disks).await?;
                    if trusted_disks && writes.eligible && complete_child_group(&request, "virtual_disks") {
                        self.reconcile_children(&mut savepoint, &request, &observation, ChildKind::VirtualDisk, &writes.seen).await?;
                    }
                Ok::<(), AppError>(())
            }.await;
            match applied {
                Ok(()) => {
                    savepoint.commit().await?;
                    group_outcome(
                        "virtual_disks",
                        CollectedFactsGroupStatus::Success,
                        None,
                        counters.disk_count,
                        counters.skipped_count,
                    )
                }
                Err(error) => {
                    savepoint.rollback().await?;
                    counters.disk_count = before_disk;
                    counters.skipped_count = before_skipped;
                    tracing::warn!(target: "piping_backend::contexts::inventory::infrastructure::persistence::repositories::native::collected_facts_repository", group = "virtual_disks", error = %error, "collected facts group failed");
                    group_outcome(
                        "virtual_disks",
                        CollectedFactsGroupStatus::Error,
                        Some("write_failed"),
                        0,
                        0,
                    )
                }
            }
        });

        for group in &mut groups {
            group.collection = request
                .collection
                .get(&group.group)
                .cloned()
                .unwrap_or_default();
        }
        let response = CollectedFactsIngestResponse {
            ingested: true,
            inventory_kind: request.inventory_kind,
            inventory_id: request.inventory_id,
            platform_id,
            device_type_id,
            interface_count: counters.interface_count,
            ip_address_count: counters.ip_address_count,
            mac_address_count: counters.mac_address_count,
            disk_count: counters.disk_count,
            conflict_count: counters.conflict_count,
            skipped_count: counters.skipped_count,
            observed_at,
            groups,
        };
        Ok(response)
    }

    async fn ensure_inventory_object_exists(
        tx: &mut Transaction<'_, Postgres>,
        request: &CollectedFactsIngestRequest,
    ) -> Result<(), AppError> {
        let exists = match request.inventory_kind {
            CollectedFactsInventoryKind::Device => {
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM dcim_device WHERE id = $1)",
                )
                .bind(request.inventory_id)
                .fetch_one(&mut **tx)
                .await?
            }
            CollectedFactsInventoryKind::VirtualMachine => {
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM virtualization_virtualmachine WHERE id = $1)",
                )
                .bind(request.inventory_id)
                .fetch_one(&mut **tx)
                .await?
            }
        };
        if exists {
            Ok(())
        } else {
            Err(AppError::NotFound(format!(
                "{} {} was not found",
                request.inventory_kind.as_token(),
                request.inventory_id
            )))
        }
    }

    async fn resolve_platform(
        tx: &mut Transaction<'_, Postgres>,
        platform: Option<&CollectedPlatformFacts>,
    ) -> Result<Option<Uuid>, AppError> {
        let Some(name) = platform
            .and_then(|value| clean_optional(value.name.as_deref()))
            .filter(|value| !is_placeholder(value))
        else {
            return Ok(None);
        };
        let slug = platform
            .and_then(|value| clean_optional(value.slug.as_deref()))
            .unwrap_or_else(|| bounded_slug(&name, 100));
        if let Some(id) = Self::find_platform(tx, &slug, &name).await? {
            return Ok(Some(id));
        }

        // Root tree IDs are allocated with MAX()+1 because the imported NetBox
        // schema has no sequence for them. Serialize only the rare creation path;
        // the second lookup avoids inserting after another creator wins the lock.
        sqlx::query(PLATFORM_CREATION_LOCK_SQL)
            .execute(&mut **tx)
            .await?;
        if let Some(id) = Self::find_platform(tx, &slug, &name).await? {
            return Ok(Some(id));
        }

        let inserted_id = sqlx::query_scalar::<_, Uuid>(PLATFORM_INSERT_SQL)
            .bind(bounded(&name, 100))
            .bind(bounded(&slug, 100))
            .fetch_optional(&mut **tx)
            .await?;
        if let Some(id) = inserted_id {
            return Ok(Some(id));
        }

        Self::find_platform(tx, &slug, &name)
            .await?
            .map(Some)
            .ok_or_else(|| {
                AppError::Database(
                    "platform insert conflicted without a matching platform".to_string(),
                )
            })
    }

    async fn find_platform(
        tx: &mut Transaction<'_, Postgres>,
        slug: &str,
        name: &str,
    ) -> Result<Option<Uuid>, AppError> {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM dcim_platform WHERE lower(slug) = lower($1) OR lower(name) = lower($2) ORDER BY id LIMIT 1",
        )
        .bind(slug)
        .bind(name)
        .fetch_optional(&mut **tx)
        .await
        .map_err(Into::into)
    }

    async fn resolve_device_type(
        tx: &mut Transaction<'_, Postgres>,
        hardware: Option<&CollectedHardwareFacts>,
    ) -> Result<Option<Uuid>, AppError> {
        let Some((manufacturer_name, model)) = device_type_identity(hardware) else {
            return Ok(None);
        };
        let manufacturer_id = Self::resolve_manufacturer(tx, &manufacturer_name).await?;
        let slug = bounded_slug(&model, 100);
        if let Some(id) = sqlx::query_scalar::<_, Uuid>(
            r#"
            SELECT id
            FROM dcim_devicetype
            WHERE manufacturer_id = $1
              AND (lower(slug) = lower($2) OR lower(model) = lower($3))
            ORDER BY id
            LIMIT 1
            "#,
        )
        .bind(manufacturer_id)
        .bind(&slug)
        .bind(&model)
        .fetch_optional(&mut **tx)
        .await?
        {
            return Ok(Some(id));
        }
        let id = sqlx::query_scalar::<_, Uuid>(
            r#"
            INSERT INTO dcim_devicetype (
                id, custom_field_data, model, slug, part_number, u_height,
                is_full_depth, front_image, rear_image, comments, manufacturer_id,
                description, console_port_template_count, console_server_port_template_count,
                power_port_template_count, power_outlet_template_count,
                interface_template_count, front_port_template_count, rear_port_template_count,
                device_bay_template_count, module_bay_template_count,
                inventory_item_template_count, exclude_from_utilization, device_count
            )
            VALUES (
                uuidv7(), '{}'::jsonb, $1, $2, '', 1.0,
                false, '', '', '', $3,
                '', 0, 0,
                0, 0,
                0, 0, 0,
                0, 0,
                0, false, 0
            )
            ON CONFLICT ON CONSTRAINT dcim_devicetype_unique_manufacturer_slug
            DO UPDATE SET model = EXCLUDED.model
            RETURNING id
            "#,
        )
        .bind(bounded(&model, 100))
        .bind(bounded(&slug, 100))
        .bind(manufacturer_id)
        .fetch_one(&mut **tx)
        .await?;
        Ok(Some(id))
    }

    async fn resolve_manufacturer(
        tx: &mut Transaction<'_, Postgres>,
        name: &str,
    ) -> Result<Uuid, AppError> {
        let slug = bounded_slug(name, 100);
        if let Some(id) = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM dcim_manufacturer WHERE lower(slug) = lower($1) OR lower(name) = lower($2) ORDER BY id LIMIT 1",
        )
        .bind(&slug)
        .bind(name)
        .fetch_optional(&mut **tx)
        .await?
        {
            return Ok(id);
        }
        let id = sqlx::query_scalar::<_, Uuid>(
            r#"
            INSERT INTO dcim_manufacturer (
                id, custom_field_data, name, slug, description, comments
            )
            VALUES (uuidv7(), '{}'::jsonb, $1, $2, '', '')
            ON CONFLICT ON CONSTRAINT dcim_manufacturer_slug_key
            DO UPDATE SET name = EXCLUDED.name
            RETURNING id
            "#,
        )
        .bind(bounded(name, 100))
        .bind(bounded(&slug, 100))
        .fetch_one(&mut **tx)
        .await?;
        Ok(id)
    }

    async fn apply_platform(
        tx: &mut Transaction<'_, Postgres>,
        request: &CollectedFactsIngestRequest,
        observation: &FieldObservation,
    ) -> Result<(GroupApply, Option<Uuid>), AppError> {
        let current =
            Self::read_object_fields(tx, request.inventory_kind, request.inventory_id).await?;
        match Self::decide_field(
            tx,
            request.inventory_kind,
            request.inventory_id,
            "platform_id",
            &current.platform_id,
            observation,
        )
        .await?
        {
            FieldDecision::ManualOverride => {
                return Ok((GroupApply::Skipped("manual_override"), None));
            }
            FieldDecision::Stale => return Ok((GroupApply::Skipped("stale"), None)),
            FieldDecision::Apply => {}
        }
        let Some(platform_id) = Self::resolve_platform(tx, request.platform.as_ref()).await? else {
            return Ok((GroupApply::Skipped("no_data"), None));
        };
        Self::write_object_uuid(
            tx,
            request.inventory_kind,
            request.inventory_id,
            "platform_id",
            platform_id,
        )
        .await?;
        Self::record_field(
            tx,
            request.inventory_kind,
            request.inventory_id,
            "platform_id",
            observation,
            &json!(platform_id),
            false,
        )
        .await?;
        Ok((
            GroupApply::Applied {
                updated: 1,
                skipped: 0,
            },
            Some(platform_id),
        ))
    }

    async fn apply_device_type(
        tx: &mut Transaction<'_, Postgres>,
        request: &CollectedFactsIngestRequest,
        observation: &FieldObservation,
    ) -> Result<(GroupApply, Option<Uuid>), AppError> {
        let current =
            Self::read_object_fields(tx, request.inventory_kind, request.inventory_id).await?;
        match Self::decide_field(
            tx,
            request.inventory_kind,
            request.inventory_id,
            "device_type_id",
            &current.device_type_id,
            observation,
        )
        .await?
        {
            FieldDecision::ManualOverride => {
                return Ok((GroupApply::Skipped("manual_override"), None));
            }
            FieldDecision::Stale => return Ok((GroupApply::Skipped("stale"), None)),
            FieldDecision::Apply => {}
        }
        let Some(device_type_id) = Self::resolve_device_type(tx, request.hardware.as_ref()).await?
        else {
            return Ok((GroupApply::Skipped("no_data"), None));
        };
        Self::write_object_uuid(
            tx,
            request.inventory_kind,
            request.inventory_id,
            "device_type_id",
            device_type_id,
        )
        .await?;
        Self::record_field(
            tx,
            request.inventory_kind,
            request.inventory_id,
            "device_type_id",
            observation,
            &json!(device_type_id),
            false,
        )
        .await?;
        Ok((
            GroupApply::Applied {
                updated: 1,
                skipped: 0,
            },
            Some(device_type_id),
        ))
    }

    async fn apply_serial(
        tx: &mut Transaction<'_, Postgres>,
        request: &CollectedFactsIngestRequest,
        observation: &FieldObservation,
    ) -> Result<GroupApply, AppError> {
        let current =
            Self::read_object_fields(tx, request.inventory_kind, request.inventory_id).await?;
        let Some(serial) = collected_serial(request) else {
            return Ok(GroupApply::Skipped("no_data"));
        };
        match Self::decide_field(
            tx,
            request.inventory_kind,
            request.inventory_id,
            "serial",
            &current.serial,
            observation,
        )
        .await?
        {
            FieldDecision::ManualOverride => return Ok(GroupApply::Skipped("manual_override")),
            FieldDecision::Stale => return Ok(GroupApply::Skipped("stale")),
            FieldDecision::Apply => {}
        }
        // Ownership and freshness must be established before interpreting a
        // changed serial as replacement hardware.
        if !current.serial.is_null()
            && current.serial.as_str() != Some("")
            && !json_equivalent(&current.serial, &json!(serial))
        {
            return Ok(GroupApply::Conflict("serial_conflict"));
        }
        let sql = match request.inventory_kind {
            CollectedFactsInventoryKind::Device => {
                "UPDATE dcim_device SET serial = $2 WHERE id = $1"
            }
            CollectedFactsInventoryKind::VirtualMachine => {
                "UPDATE virtualization_virtualmachine SET serial = $2 WHERE id = $1"
            }
        };
        sqlx::query(sql)
            .bind(request.inventory_id)
            .bind(&serial)
            .execute(&mut **tx)
            .await?;
        Self::record_field(
            tx,
            request.inventory_kind,
            request.inventory_id,
            "serial",
            observation,
            &json!(serial),
            false,
        )
        .await?;
        Ok(GroupApply::Applied {
            updated: 1,
            skipped: 0,
        })
    }

    async fn apply_resources(
        tx: &mut Transaction<'_, Postgres>,
        request: &CollectedFactsIngestRequest,
        observation: &FieldObservation,
    ) -> Result<GroupApply, AppError> {
        let current =
            Self::read_object_fields(tx, request.inventory_kind, request.inventory_id).await?;
        let hardware = request.hardware.as_ref();
        let incoming = [
            (
                "resources.vcpus",
                "vcpus",
                hardware
                    .and_then(|value| positive_i32(value.cpu_count))
                    .map(|value| json!(value)),
                &current.vcpus,
            ),
            (
                "resources.memory",
                "memory",
                hardware
                    .and_then(|value| positive_i32(value.memory_mb))
                    .map(|value| json!(value)),
                &current.memory,
            ),
            (
                "resources.disk",
                "disk",
                hardware
                    .and_then(|value| positive_i32(value.disk_mb))
                    .map(|mb| json!(mb_to_gb(mb))),
                &current.disk,
            ),
        ];
        let mut updated = 0;
        let mut skipped = 0;
        let mut reason = None;
        for (field_key, column, value, current_value) in incoming {
            let Some(value) = value else { continue };
            match Self::decide_field(
                tx,
                request.inventory_kind,
                request.inventory_id,
                field_key,
                current_value,
                observation,
            )
            .await?
            {
                FieldDecision::Apply => {
                    Self::write_resource_field(tx, request.inventory_id, column, &value).await?;
                    Self::record_field(
                        tx,
                        request.inventory_kind,
                        request.inventory_id,
                        field_key,
                        observation,
                        &value,
                        false,
                    )
                    .await?;
                    updated += 1;
                }
                FieldDecision::ManualOverride => {
                    skipped += 1;
                    reason.get_or_insert("manual_override");
                }
                FieldDecision::Stale => {
                    skipped += 1;
                    reason.get_or_insert("stale");
                }
            }
        }
        if updated == 0 {
            Ok(GroupApply::Skipped(reason.unwrap_or("no_data")))
        } else {
            Ok(GroupApply::Applied { updated, skipped })
        }
    }

    async fn apply_ansible(
        tx: &mut Transaction<'_, Postgres>,
        request: &CollectedFactsIngestRequest,
        observation: &FieldObservation,
    ) -> Result<GroupApply, AppError> {
        let current =
            Self::read_object_fields(tx, request.inventory_kind, request.inventory_id).await?;
        match Self::decide_field(
            tx,
            request.inventory_kind,
            request.inventory_id,
            "ansible",
            &current.ansible,
            observation,
        )
        .await?
        {
            FieldDecision::ManualOverride => return Ok(GroupApply::Skipped("manual_override")),
            FieldDecision::Stale => return Ok(GroupApply::Skipped("stale")),
            FieldDecision::Apply => {}
        }
        let context = Self::build_ansible_context(request);
        let sql = match request.inventory_kind {
            CollectedFactsInventoryKind::Device => {
                r#"
                UPDATE dcim_device
                SET local_context_data = jsonb_set(
                    COALESCE(local_context_data, '{}'::jsonb), '{ansible}', $2, true
                )
                WHERE id = $1
                "#
            }
            CollectedFactsInventoryKind::VirtualMachine => {
                r#"
                UPDATE virtualization_virtualmachine
                SET local_context_data = jsonb_set(
                    COALESCE(local_context_data, '{}'::jsonb), '{ansible}', $2, true
                )
                WHERE id = $1
                "#
            }
        };
        sqlx::query(sql)
            .bind(request.inventory_id)
            .bind(&context)
            .execute(&mut **tx)
            .await?;
        Self::record_field(
            tx,
            request.inventory_kind,
            request.inventory_id,
            "ansible",
            observation,
            &context,
            false,
        )
        .await?;
        Ok(GroupApply::Applied {
            updated: 1,
            skipped: 0,
        })
    }

    async fn read_object_fields(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
    ) -> Result<ObjectFields, AppError> {
        match kind {
            CollectedFactsInventoryKind::Device => {
                let (platform_id, device_type_id, serial, ansible) =
                    sqlx::query_as::<_, (Value, Value, Value, Value)>(
                        r#"
                        SELECT COALESCE(to_jsonb(platform_id), 'null'::jsonb),
                               COALESCE(to_jsonb(device_type_id), 'null'::jsonb),
                               COALESCE(to_jsonb(serial), 'null'::jsonb),
                               COALESCE(local_context_data->'ansible', 'null'::jsonb)
                        FROM dcim_device
                        WHERE id = $1
                        "#,
                    )
                    .bind(inventory_id)
                    .fetch_one(&mut **tx)
                    .await?;
                Ok(ObjectFields {
                    platform_id,
                    device_type_id,
                    serial,
                    vcpus: Value::Null,
                    memory: Value::Null,
                    disk: Value::Null,
                    ansible,
                })
            }
            CollectedFactsInventoryKind::VirtualMachine => {
                let (platform_id, serial, vcpus, memory, disk, ansible) =
                    sqlx::query_as::<_, (Value, Value, Value, Value, Value, Value)>(
                        r#"
                        SELECT COALESCE(to_jsonb(platform_id), 'null'::jsonb),
                               COALESCE(to_jsonb(serial), 'null'::jsonb),
                               COALESCE(to_jsonb(vcpus), 'null'::jsonb),
                               COALESCE(to_jsonb(memory), 'null'::jsonb),
                               COALESCE(to_jsonb(disk), 'null'::jsonb),
                               COALESCE(local_context_data->'ansible', 'null'::jsonb)
                        FROM virtualization_virtualmachine
                        WHERE id = $1
                        "#,
                    )
                    .bind(inventory_id)
                    .fetch_one(&mut **tx)
                    .await?;
                Ok(ObjectFields {
                    platform_id,
                    device_type_id: Value::Null,
                    serial,
                    vcpus,
                    memory,
                    disk,
                    ansible,
                })
            }
        }
    }

    async fn write_object_uuid(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
        column: &str,
        value: Uuid,
    ) -> Result<(), AppError> {
        let sql = match (kind, column) {
            (CollectedFactsInventoryKind::Device, "platform_id") => {
                "UPDATE dcim_device SET platform_id = $2 WHERE id = $1"
            }
            (CollectedFactsInventoryKind::Device, "device_type_id") => {
                "UPDATE dcim_device SET device_type_id = $2 WHERE id = $1"
            }
            (CollectedFactsInventoryKind::VirtualMachine, "platform_id") => {
                "UPDATE virtualization_virtualmachine SET platform_id = $2 WHERE id = $1"
            }
            _ => {
                return Err(AppError::Validation(format!(
                    "unsupported collected-facts column {column}"
                )));
            }
        };
        sqlx::query(sql)
            .bind(inventory_id)
            .bind(value)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    async fn write_resource_field(
        tx: &mut Transaction<'_, Postgres>,
        inventory_id: Uuid,
        column: &str,
        value: &Value,
    ) -> Result<(), AppError> {
        let sql = match column {
            "vcpus" => "UPDATE virtualization_virtualmachine SET vcpus = $2 WHERE id = $1",
            "memory" => "UPDATE virtualization_virtualmachine SET memory = $2 WHERE id = $1",
            "disk" => "UPDATE virtualization_virtualmachine SET disk = $2 WHERE id = $1",
            _ => {
                return Err(AppError::Validation(format!(
                    "unsupported collected-facts resource column {column}"
                )));
            }
        };
        let number = value.as_i64().ok_or_else(|| {
            AppError::Validation("collected resource value is not an integer".to_string())
        })?;
        sqlx::query(sql)
            .bind(inventory_id)
            .bind(number as i32)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    async fn decide_field(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
        field_key: &str,
        current: &Value,
        observation: &FieldObservation,
    ) -> Result<FieldDecision, AppError> {
        let is_empty = current.is_null()
            || current.as_str() == Some("")
            || (field_key == "ansible"
                && current.as_object().is_some_and(|value| value.is_empty()));
        Ok(Self::collected_field_decision(
            tx,
            kind,
            inventory_id,
            field_key,
            current,
            current,
            observation,
            is_empty,
        )
        .await?
        .decision)
    }

    async fn record_field(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
        field_key: &str,
        observation: &FieldObservation,
        value: &Value,
        absent: bool,
    ) -> Result<(), AppError> {
        let observed: Option<Value> = Some(value.clone());
        sqlx::query(
            r#"
            INSERT INTO inventory_collected_field (
                inventory_kind, inventory_id, field_key, source_kind, source_id,
                observed_at, observed_value, absent
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            ON CONFLICT (inventory_kind, inventory_id, field_key)
            DO UPDATE SET
                source_kind = EXCLUDED.source_kind,
                source_id = EXCLUDED.source_id,
                observed_at = EXCLUDED.observed_at,
                observed_value = EXCLUDED.observed_value,
                absent = EXCLUDED.absent,
                updated_at = now()
            "#,
        )
        .bind(kind.as_token())
        .bind(inventory_id)
        .bind(field_key)
        .bind(&observation.source_kind)
        .bind(observation.source_id)
        .bind(observation.observed_at)
        .bind(observed)
        .bind(absent)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    fn build_ansible_context(request: &CollectedFactsIngestRequest) -> Value {
        // Curated metadata is the ingest contract, not arbitrary Ansible facts:
        // accepting environment or nested provider output would persist secrets.
        let mut object = Map::new();
        if let Some(Value::Object(facts)) = &request.raw_facts {
            for key in [
                "connection_family",
                "transport",
                "shell_type",
                "system",
                "kernel",
                "distribution",
                "distribution_version",
                "architecture",
                "hostname",
                "fqdn",
                "domain",
                "bios_version",
                "python_version",
                "os_product_type",
                "os_installation_type",
                "virtualization_type",
                "virtualization_role",
            ] {
                if let Some(value) = facts
                    .get(key)
                    .and_then(Value::as_str)
                    .and_then(|value| clean_optional(Some(value)))
                {
                    object.insert(key.to_string(), json!(bounded(&value, 512)));
                }
            }
        }
        object.insert(
            "collector".to_string(),
            json!("system-auto-update-inventory"),
        );
        object.insert("run_group_id".to_string(), json!(request.run_group_id));
        object.insert("run_id".to_string(), json!(request.run_id));
        object.insert(
            "connection_target_id".to_string(),
            json!(request.connection_target_id),
        );
        object.insert(
            "interface_count".to_string(),
            json!(request.interfaces.as_ref().map_or(0, Vec::len)),
        );
        object.insert(
            "disk_count".to_string(),
            json!(request.virtual_disks.as_ref().map_or(0, Vec::len)),
        );
        Value::Object(object)
    }

    async fn upsert_interfaces(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        request: &CollectedFactsIngestRequest,
        observation: &FieldObservation,
        counters: &mut IngestCounters,
        trusted: bool,
    ) -> Result<ChildWrites, AppError> {
        let mut writes = ChildWrites::new();
        let initial_skipped = counters.skipped_count;
        let initial_conflicts = counters.conflict_count;
        let mut names = HashMap::<&str, usize>::new();
        let (app_label, model) = request.inventory_kind.interface_content_type();
        let interface_content_type_id = lookup_content_type_id_tx(tx, app_label, model)
            .await?
            .ok_or_else(|| {
                AppError::Validation(format!("unknown content type {app_label}.{model}"))
            })?;

        let mut observed_names_by_mac: HashMap<String, HashSet<String>> = HashMap::new();
        for item in request.interfaces.iter().flatten() {
            let count = names.entry(item.name.trim()).or_default();
            *count += 1;
            if !valid_interface_record(item) || *count > 1 {
                writes.eligible = false;
            }
            let Some(name) = clean_optional(Some(item.name.as_str())) else {
                continue;
            };
            if name == "lo" {
                continue;
            }
            let Some(mac) = item.mac.as_deref().and_then(canonical_mac) else {
                continue;
            };
            observed_names_by_mac
                .entry(mac)
                .or_default()
                .insert(bounded(&name, 64));
        }
        // One payload reporting one MAC for two different names is ambiguity:
        // neither item may win by position, so both are reported and skipped
        // before any mutation. Identical duplicates stay a single observation.
        let ambiguous_macs: HashSet<String> = observed_names_by_mac
            .into_iter()
            .filter(|(_, names)| names.len() > 1)
            .map(|(mac, _)| mac)
            .collect();

        let observed_ipv4: HashSet<&str> = request
            .interfaces
            .iter()
            .flatten()
            .filter(|item| clean_optional(Some(&item.name)).is_some_and(|name| name != "lo"))
            .flat_map(|item| item.addresses.iter())
            .filter(|address| is_ipv4_cidr(address))
            .filter_map(|address| address.split_once('/').map(|(host, _)| host))
            .collect();
        let mut target_primary_ipv4 = PrimaryIpv4Candidate::default();
        for item in request.interfaces.iter().flatten() {
            let before_skipped = counters.skipped_count;
            let before_conflicts = counters.conflict_count;
            let Some(name) = clean_optional(Some(item.name.as_str())) else {
                counters.skipped_count += 1;
                continue;
            };
            if name == "lo" {
                counters.skipped_count += 1;
                continue;
            }
            let mac = validated_mac(item.mac.as_deref(), counters);
            if mac
                .as_deref()
                .is_some_and(|mac| ambiguous_macs.contains(mac))
            {
                counters.conflict_count += 1;
                continue;
            }
            let Some(resolved) = Self::resolve_interface(
                tx,
                request.inventory_kind,
                request.inventory_id,
                interface_content_type_id,
                &name,
                mac.as_deref(),
                observation,
                counters,
            )
            .await?
            else {
                continue;
            };
            let interface_id = resolved.id;
            writes.seen.insert(interface_id);
            counters.interface_count += 1;

            Self::apply_interface_fields(
                tx,
                request.inventory_kind,
                request.inventory_id,
                interface_id,
                item,
                observation,
                counters,
            )
            .await?;

            if request.write_policy.write_mac_addresses {
                if let Some(mac) = mac.as_deref() {
                    Self::record_interface_mac(
                        tx,
                        request.inventory_kind,
                        request.inventory_id,
                        interface_content_type_id,
                        interface_id,
                        mac,
                        observation,
                        counters,
                    )
                    .await?;
                }
            }

            if request.write_policy.write_ip_addresses {
                Self::record_interface_ips(
                    tx,
                    InterfaceIpTarget {
                        kind: request.inventory_kind,
                        inventory_id: request.inventory_id,
                        content_type_id: interface_content_type_id,
                        interface_id,
                        run_group_id: request.run_group_id,
                    },
                    item,
                    observation,
                    counters,
                    &mut target_primary_ipv4,
                )
                .await?;
            }
            if trusted
                && names.get(item.name.trim()) == Some(&1)
                && valid_interface_record(item)
                && counters.skipped_count == before_skipped
                && counters.conflict_count == before_conflicts
            {
                self.record_child_present(
                    tx,
                    request,
                    observation,
                    ChildKind::Interface,
                    &resolved,
                )
                .await?;
            }
        }
        if observed_ipv4.len() == 1
            && let Some(ip_id) = target_primary_ipv4.into_unambiguous()
        {
            Self::set_primary_ipv4(tx, request.inventory_kind, request.inventory_id, ip_id).await?;
        }
        writes.eligible &= counters.skipped_count == initial_skipped
            && counters.conflict_count == initial_conflicts;
        Ok(writes)
    }

    /// Returns the interface row an observation belongs to.
    ///
    /// The name is the fast path. When the name is unknown, the observed MAC
    /// resolves a renamed interface inside the same host; a host is never
    /// searched by MAC alone, so a duplicated MAC in another host cannot adopt
    /// this observation. More than one candidate is ambiguity, not a guess. The
    /// same block protects an interface the collector does not own: a rename is
    /// applied only to a name the collector recorded itself.
    async fn resolve_interface(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
        content_type_id: Uuid,
        name: &str,
        mac: Option<&str>,
        observation: &FieldObservation,
        counters: &mut IngestCounters,
    ) -> Result<Option<ResolvedChild>, AppError> {
        let stored_name = bounded(name, 64);
        if let Some(id) = Self::find_interface_by_name(tx, kind, inventory_id, &stored_name).await?
        {
            // An unchanged name is still an observation: advance the recorded
            // time when the collector owns the name, so a later out-of-order
            // payload cannot rename the interface back. An unowned (manual or
            // imported) name is not claimed and gains no provenance.
            let name_key = collected_field_key("interface", id, "name");
            let outcome = Self::collected_field_decision(
                tx,
                kind,
                inventory_id,
                &name_key,
                &json!(stored_name),
                &json!(stored_name),
                observation,
                false,
            )
            .await?;
            if outcome.decision == FieldDecision::Apply {
                Self::record_field(
                    tx,
                    kind,
                    inventory_id,
                    &name_key,
                    observation,
                    &json!(stored_name),
                    false,
                )
                .await?;
            }
            return Ok(Some(ResolvedChild {
                id,
                created: false,
                before: Self::child_row(tx, kind, inventory_id, ChildKind::Interface, id).await?,
            }));
        }
        if let Some(mac) = mac {
            let candidates =
                Self::find_interfaces_by_mac(tx, kind, inventory_id, content_type_id, mac).await?;
            match candidates.len() {
                0 => {}
                1 => {
                    let (id, current_name) = candidates.into_iter().next().expect("one candidate");
                    let before =
                        Self::child_row(tx, kind, inventory_id, ChildKind::Interface, id).await?;
                    if current_name == stored_name {
                        return Ok(Some(ResolvedChild {
                            id,
                            created: false,
                            before,
                        }));
                    }
                    let outcome = Self::collected_field_decision(
                        tx,
                        kind,
                        inventory_id,
                        &collected_field_key("interface", id, "name"),
                        &json!(current_name),
                        &json!(stored_name),
                        observation,
                        false,
                    )
                    .await?;
                    return match outcome.decision {
                        FieldDecision::Apply if !outcome.source_conflict => {
                            Self::rename_interface(tx, kind, id, &stored_name).await?;
                            Self::record_field(
                                tx,
                                kind,
                                inventory_id,
                                &collected_field_key("interface", id, "name"),
                                observation,
                                &json!(stored_name),
                                false,
                            )
                            .await?;
                            Ok(Some(ResolvedChild {
                                id,
                                created: false,
                                before,
                            }))
                        }
                        FieldDecision::Apply => {
                            counters.conflict_count += 1;
                            counters.source_conflict_count += 1;
                            Ok(None)
                        }
                        FieldDecision::ManualOverride => {
                            counters.conflict_count += 1;
                            Ok(None)
                        }
                        FieldDecision::Stale => {
                            counters.skipped_count += 1;
                            Ok(None)
                        }
                    };
                }
                _ => {
                    counters.conflict_count += 1;
                    return Ok(None);
                }
            }
        }
        let id = Self::insert_interface(tx, kind, inventory_id, &stored_name).await?;
        Self::record_field(
            tx,
            kind,
            inventory_id,
            &collected_field_key("interface", id, "name"),
            observation,
            &json!(stored_name),
            false,
        )
        .await?;
        Ok(Some(ResolvedChild {
            id,
            created: true,
            before: None,
        }))
    }

    async fn find_interface_by_name(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
        name: &str,
    ) -> Result<Option<Uuid>, AppError> {
        let sql = match kind {
            CollectedFactsInventoryKind::Device => {
                "SELECT id FROM dcim_interface WHERE device_id = $1 AND name = $2"
            }
            CollectedFactsInventoryKind::VirtualMachine => {
                "SELECT id FROM virtualization_vminterface WHERE virtual_machine_id = $1 AND name = $2"
            }
        };
        sqlx::query_scalar::<_, Uuid>(sql)
            .bind(inventory_id)
            .bind(name)
            .fetch_optional(&mut **tx)
            .await
            .map_err(AppError::from)
    }

    /// Interfaces of this host whose MAC row carries the observed address.
    async fn find_interfaces_by_mac(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
        content_type_id: Uuid,
        mac: &str,
    ) -> Result<Vec<(Uuid, String)>, AppError> {
        let sql = match kind {
            CollectedFactsInventoryKind::Device => {
                r#"
                SELECT i.id, i.name
                FROM dcim_interface i
                JOIN dcim_macaddress m
                  ON m.assigned_object_type_id = $2 AND m.assigned_object_id = i.id
                WHERE i.device_id = $1 AND m.mac_address = $3::macaddr
                GROUP BY i.id, i.name
                "#
            }
            CollectedFactsInventoryKind::VirtualMachine => {
                r#"
                SELECT i.id, i.name
                FROM virtualization_vminterface i
                JOIN dcim_macaddress m
                  ON m.assigned_object_type_id = $2 AND m.assigned_object_id = i.id
                WHERE i.virtual_machine_id = $1 AND m.mac_address = $3::macaddr
                GROUP BY i.id, i.name
                "#
            }
        };
        sqlx::query_as::<_, (Uuid, String)>(sql)
            .bind(inventory_id)
            .bind(content_type_id)
            .bind(mac)
            .fetch_all(&mut **tx)
            .await
            .map_err(AppError::from)
    }

    async fn insert_interface(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
        name: &str,
    ) -> Result<Uuid, AppError> {
        let inserted = match kind {
            CollectedFactsInventoryKind::Device => {
                sqlx::query_scalar::<_, Uuid>(
                    r#"
                    INSERT INTO dcim_interface (
                        id, custom_field_data, name, label, description,
                        mark_connected, enabled, _name, type, mgmt_only, device_id, mtu
                    )
                    VALUES (
                        uuidv7(), '{}'::jsonb, $1, '', '',
                        false, true, $1, 'other', false, $2, NULL
                    )
                    ON CONFLICT ON CONSTRAINT dcim_interface_unique_device_name DO NOTHING
                    RETURNING id
                    "#,
                )
                .bind(name)
                .bind(inventory_id)
                .fetch_optional(&mut **tx)
                .await?
            }
            CollectedFactsInventoryKind::VirtualMachine => {
                sqlx::query_scalar::<_, Uuid>(
                    r#"
                    INSERT INTO virtualization_vminterface (
                        id, custom_field_data, enabled, mtu, name, _name,
                        description, virtual_machine_id
                    )
                    VALUES (uuidv7(), '{}'::jsonb, true, NULL, $1, $1, '', $2)
                    ON CONFLICT ON CONSTRAINT virtualization_vminterface_unique_virtual_machine_name DO NOTHING
                    RETURNING id
                    "#,
                )
                .bind(name)
                .bind(inventory_id)
                .fetch_optional(&mut **tx)
                .await?
            }
        };
        match inserted {
            Some(id) => Ok(id),
            None => Self::find_interface_by_name(tx, kind, inventory_id, name)
                .await?
                .ok_or_else(|| {
                    AppError::Conflict("interface identity was not resolved".to_string())
                }),
        }
    }

    async fn rename_interface(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        interface_id: Uuid,
        name: &str,
    ) -> Result<(), AppError> {
        let sql = match kind {
            CollectedFactsInventoryKind::Device => {
                "UPDATE dcim_interface SET name = $2, _name = $2 WHERE id = $1"
            }
            CollectedFactsInventoryKind::VirtualMachine => {
                "UPDATE virtualization_vminterface SET name = $2, _name = $2 WHERE id = $1"
            }
        };
        sqlx::query(sql)
            .bind(interface_id)
            .bind(name)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    /// Applies the mutable interface fields the observation reported.
    ///
    /// A field the collector recorded is written only while it still equals
    /// that recorded value and the observation is newer. A field it never
    /// recorded is written only while the stored value is the model default, so
    /// an imported or hand-edited interface keeps its values. An absent
    /// observation never becomes an empty string, `other` or `true`.
    async fn apply_interface_fields(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
        interface_id: Uuid,
        item: &CollectedInterfaceFacts,
        observation: &FieldObservation,
        counters: &mut IngestCounters,
    ) -> Result<(), AppError> {
        struct Candidate {
            field: &'static str,
            column: &'static str,
            current: Value,
            observed: Value,
            value: InterfaceFieldValue,
            is_default: bool,
        }

        let Some(stored) = Self::read_interface(tx, kind, interface_id).await? else {
            return Ok(());
        };
        let mut candidates: Vec<Candidate> = Vec::new();
        if kind == CollectedFactsInventoryKind::Device {
            if let Some(label) = clean_optional(item.label.as_deref()) {
                let label = bounded(&label, 64);
                candidates.push(Candidate {
                    field: "label",
                    column: "label",
                    current: json!(stored.label),
                    observed: json!(label),
                    value: InterfaceFieldValue::Text(label),
                    is_default: stored.label.is_empty(),
                });
            }
            if let Some(interface_type) = clean_optional(item.interface_type.as_deref()) {
                let interface_type = bounded(&interface_type, 50);
                candidates.push(Candidate {
                    field: "type",
                    column: "type",
                    current: json!(stored.interface_type),
                    observed: json!(interface_type),
                    value: InterfaceFieldValue::Text(interface_type),
                    is_default: stored.interface_type == "other",
                });
            }
        }
        if let Some(description) = clean_optional(item.description.as_deref()) {
            let description = bounded(&description, 200);
            candidates.push(Candidate {
                field: "description",
                column: "description",
                current: json!(stored.description),
                observed: json!(description),
                value: InterfaceFieldValue::Text(description),
                is_default: stored.description.is_empty(),
            });
        }
        if let Some(enabled) = item.enabled {
            candidates.push(Candidate {
                field: "enabled",
                column: "enabled",
                current: json!(stored.enabled),
                observed: json!(enabled),
                value: InterfaceFieldValue::Bool(enabled),
                is_default: stored.enabled,
            });
        }
        if let Some(mtu) = item.mtu.filter(|value| *value >= 0) {
            candidates.push(Candidate {
                field: "mtu",
                column: "mtu",
                current: json!(stored.mtu),
                observed: json!(mtu),
                value: InterfaceFieldValue::Integer(Some(mtu)),
                is_default: stored.mtu.is_none(),
            });
        }

        let mut writes: Vec<(&'static str, InterfaceFieldValue)> = Vec::new();
        let mut records: Vec<(&'static str, Value)> = Vec::new();
        for candidate in candidates {
            let outcome = Self::collected_field_decision(
                tx,
                kind,
                inventory_id,
                &collected_field_key("interface", interface_id, candidate.field),
                &candidate.current,
                &candidate.observed,
                observation,
                candidate.is_default,
            )
            .await?;
            match outcome.decision {
                FieldDecision::Apply => {
                    writes.push((candidate.column, candidate.value));
                    records.push((candidate.field, candidate.observed));
                }
                FieldDecision::ManualOverride | FieldDecision::Stale => {
                    counters.skipped_count += 1;
                }
            }
            if outcome.source_conflict {
                counters.conflict_count += 1;
                counters.source_conflict_count += 1;
            }
        }
        if writes.is_empty() {
            return Ok(());
        }
        let mut query = QueryBuilder::<Postgres>::new(match kind {
            CollectedFactsInventoryKind::Device => "UPDATE dcim_interface SET ",
            CollectedFactsInventoryKind::VirtualMachine => "UPDATE virtualization_vminterface SET ",
        });
        {
            let mut separated = query.separated(", ");
            for (column, value) in writes {
                separated.push(column);
                separated.push_unseparated(" = ");
                match value {
                    InterfaceFieldValue::Text(value) => separated.push_bind_unseparated(value),
                    InterfaceFieldValue::Bool(value) => separated.push_bind_unseparated(value),
                    InterfaceFieldValue::Integer(value) => separated.push_bind_unseparated(value),
                };
            }
        }
        query.push(" WHERE id = ").push_bind(interface_id);
        query.build().execute(&mut **tx).await?;
        for (field, value) in records {
            Self::record_field(
                tx,
                kind,
                inventory_id,
                &collected_field_key("interface", interface_id, field),
                observation,
                &value,
                false,
            )
            .await?;
        }
        Ok(())
    }

    async fn read_interface(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        interface_id: Uuid,
    ) -> Result<Option<StoredInterface>, AppError> {
        let row = match kind {
            CollectedFactsInventoryKind::Device => {
                sqlx::query_as::<_, (String, String, String, bool, Option<i32>)>(
                    r#"
                    SELECT label, description, type, enabled, mtu
                    FROM dcim_interface
                    WHERE id = $1
                    "#,
                )
                .bind(interface_id)
                .fetch_optional(&mut **tx)
                .await?
            }
            CollectedFactsInventoryKind::VirtualMachine => {
                sqlx::query_as::<_, (String, String, String, bool, Option<i32>)>(
                    r#"
                    SELECT ''::text, description, ''::text, enabled, mtu
                    FROM virtualization_vminterface
                    WHERE id = $1
                    "#,
                )
                .bind(interface_id)
                .fetch_optional(&mut **tx)
                .await?
            }
        };
        Ok(row.map(
            |(label, description, interface_type, enabled, mtu)| StoredInterface {
                label,
                description,
                interface_type,
                enabled,
                mtu,
            },
        ))
    }

    /// Ownership decision for one collected field of an entity.
    ///
    /// Same ledger rule as the object fields, plus two facts: an unrecorded
    /// field is writable only while it holds the model default (a manually
    /// filled value is not overwritten), and a newer observation from a
    /// different authorized source class applies but is reported as a source
    /// conflict instead of being applied silently. The source class is
    /// `source_kind` (`playbook_run` for an authenticated run token,
    /// `run_group` for an internal call) — 551's canonical owner. A repeated
    /// observation from another run of the same class is not a conflict:
    /// `source_id` identifies the observing run, not a stable collector.
    async fn collected_field_decision(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
        field_key: &str,
        current: &Value,
        observed: &Value,
        observation: &FieldObservation,
        is_default: bool,
    ) -> Result<FieldOutcome, AppError> {
        let existing = sqlx::query_as::<_, (String, Uuid, Option<Value>, DateTime<Utc>)>(
            r#"
            SELECT source_kind, source_id, observed_value, observed_at
            FROM inventory_collected_field
            WHERE inventory_kind = $1 AND inventory_id = $2 AND field_key = $3
            "#,
        )
        .bind(kind.as_token())
        .bind(inventory_id)
        .bind(field_key)
        .fetch_optional(&mut **tx)
        .await?;
        let unowned = || FieldOutcome {
            decision: if is_default {
                FieldDecision::Apply
            } else {
                FieldDecision::ManualOverride
            },
            source_conflict: false,
        };
        let Some((source_kind, source_id, observed_value, observed_at)) = existing else {
            return Ok(unowned());
        };
        let Some(recorded) = observed_value.filter(|value| !value.is_null()) else {
            return Ok(unowned());
        };
        if !json_equivalent(current, &recorded) {
            return Ok(FieldOutcome {
                decision: FieldDecision::ManualOverride,
                source_conflict: false,
            });
        }
        let source_exists = match source_kind.as_str() {
            "playbook_run" => {
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM playbook_run pr \
                 JOIN playbook_run_group pg ON pg.id = pr.run_group_id \
                 WHERE pr.id = $1 AND pr.source_kind = $2 AND pr.source_id = $3)",
                )
                .bind(source_id)
                .bind(kind.as_token())
                .bind(inventory_id)
                .fetch_one(&mut **tx)
                .await?
            }
            "run_group" => {
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM playbook_run_group pg \
                 JOIN playbook_run pr ON pr.run_group_id = pg.id \
                 WHERE pg.id = $1 AND pr.source_kind = $2 AND pr.source_id = $3)",
                )
                .bind(source_id)
                .bind(kind.as_token())
                .bind(inventory_id)
                .fetch_one(&mut **tx)
                .await?
            }
            _ => false,
        };
        if !source_exists {
            return Ok(unowned());
        }
        if observation.observed_at <= observed_at {
            return Ok(FieldOutcome {
                decision: FieldDecision::Stale,
                source_conflict: false,
            });
        }
        Ok(FieldOutcome {
            decision: FieldDecision::Apply,
            source_conflict: source_kind != observation.source_kind
                && !json_equivalent(observed, current),
        })
    }

    /// Records the observed primary MAC only when the field decision allows it.
    ///
    /// The MAC object is resolved read-only first; a rejected observation
    /// (manual primary, stale run) mutates nothing and does not attach a global
    /// MAC that later identity matching could pick up. Assignment and the
    /// primary reference happen together after the decision.
    async fn record_interface_mac(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
        content_type_id: Uuid,
        interface_id: Uuid,
        mac: &str,
        observation: &FieldObservation,
        counters: &mut IngestCounters,
    ) -> Result<(), AppError> {
        let field_key = collected_field_key("interface", interface_id, "primary_mac");
        let current_mac = Self::read_primary_mac(tx, kind, interface_id).await?;
        let outcome = Self::collected_field_decision(
            tx,
            kind,
            inventory_id,
            &field_key,
            &json!(current_mac),
            &json!(mac),
            observation,
            current_mac.is_none(),
        )
        .await?;
        match outcome.decision {
            FieldDecision::Apply => {}
            FieldDecision::ManualOverride => {
                counters.conflict_count += 1;
                return Ok(());
            }
            FieldDecision::Stale => {
                counters.skipped_count += 1;
                return Ok(());
            }
        }

        let candidate = Self::resolve_mac_candidate(tx, content_type_id, interface_id, mac).await?;
        let mac_id = match candidate {
            MacCandidate::Attached(id) => id,
            MacCandidate::Unassigned(id) => {
                sqlx::query(
                    r#"
                    UPDATE dcim_macaddress
                    SET assigned_object_type_id = $2, assigned_object_id = $3
                    WHERE id = $1 AND assigned_object_id IS NULL
                    "#,
                )
                .bind(id)
                .bind(content_type_id)
                .bind(interface_id)
                .execute(&mut **tx)
                .await?;
                id
            }
            MacCandidate::Missing => {
                sqlx::query_scalar::<_, Uuid>(
                    r#"
                    INSERT INTO dcim_macaddress (
                        id, custom_field_data, mac_address, assigned_object_type_id,
                        assigned_object_id, description, comments
                    )
                    VALUES (uuidv7(), '{}'::jsonb, $1::macaddr, $2, $3, '', '')
                    RETURNING id
                    "#,
                )
                .bind(mac)
                .bind(content_type_id)
                .bind(interface_id)
                .fetch_one(&mut **tx)
                .await?
            }
            MacCandidate::Ambiguous => {
                counters.conflict_count += 1;
                return Ok(());
            }
        };
        if current_mac.as_deref() != Some(mac) {
            Self::set_interface_primary_mac(tx, kind, interface_id, mac_id).await?;
        }
        Self::record_field(
            tx,
            kind,
            inventory_id,
            &field_key,
            observation,
            &json!(mac),
            false,
        )
        .await?;
        if outcome.source_conflict {
            counters.conflict_count += 1;
            counters.source_conflict_count += 1;
        }
        counters.mac_address_count += 1;
        Ok(())
    }

    async fn read_primary_mac(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        interface_id: Uuid,
    ) -> Result<Option<String>, AppError> {
        let sql = match kind {
            CollectedFactsInventoryKind::Device => {
                r#"
                SELECT m.mac_address::text
                FROM dcim_interface i
                JOIN dcim_macaddress m ON m.id = i.primary_mac_address_id
                WHERE i.id = $1
                "#
            }
            CollectedFactsInventoryKind::VirtualMachine => {
                r#"
                SELECT m.mac_address::text
                FROM virtualization_vminterface i
                JOIN dcim_macaddress m ON m.id = i.primary_mac_address_id
                WHERE i.id = $1
                "#
            }
        };
        sqlx::query_scalar::<_, String>(sql)
            .bind(interface_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(AppError::from)
    }

    /// Read-only classification of the MAC object an observation would use.
    async fn resolve_mac_candidate(
        tx: &mut Transaction<'_, Postgres>,
        content_type_id: Uuid,
        interface_id: Uuid,
        mac: &str,
    ) -> Result<MacCandidate, AppError> {
        let ours = sqlx::query_scalar::<_, Uuid>(
            r#"
            SELECT id
            FROM dcim_macaddress
            WHERE mac_address = $1::macaddr
              AND assigned_object_type_id = $2
              AND assigned_object_id = $3
            LIMIT 2
            "#,
        )
        .bind(mac)
        .bind(content_type_id)
        .bind(interface_id)
        .fetch_all(&mut **tx)
        .await?;
        if ours.len() > 1 {
            return Ok(MacCandidate::Ambiguous);
        }
        if let Some(id) = ours.into_iter().next() {
            return Ok(MacCandidate::Attached(id));
        }
        let rows = sqlx::query_as::<_, (Uuid, Option<Uuid>)>(
            r#"
            SELECT id, assigned_object_id
            FROM dcim_macaddress
            WHERE mac_address = $1::macaddr
            LIMIT 2
            "#,
        )
        .bind(mac)
        .fetch_all(&mut **tx)
        .await?;
        match rows.as_slice() {
            [] => Ok(MacCandidate::Missing),
            [(id, None)] => Ok(MacCandidate::Unassigned(*id)),
            _ => Ok(MacCandidate::Ambiguous),
        }
    }

    async fn record_interface_ips(
        tx: &mut Transaction<'_, Postgres>,
        target: InterfaceIpTarget,
        item: &CollectedInterfaceFacts,
        observation: &FieldObservation,
        counters: &mut IngestCounters,
        primary_ipv4: &mut PrimaryIpv4Candidate,
    ) -> Result<(), AppError> {
        let InterfaceIpTarget {
            kind,
            inventory_id,
            content_type_id,
            interface_id,
            run_group_id,
        } = target;
        for address in &item.addresses {
            let Some((id, stored, created, unassigned)) =
                Self::attach_ip_address(tx, content_type_id, interface_id, address, run_group_id)
                    .await?
            else {
                counters.conflict_count += 1;
                counters.ip_skipped_count += 1;
                counters.ip_skip_reason.get_or_insert("conflict");
                continue;
            };
            let field_key = collected_field_key("ip", id, "address");
            let outcome = Self::collected_field_decision(
                tx,
                kind,
                inventory_id,
                &field_key,
                &json!(stored),
                &json!(address),
                observation,
                created,
            )
            .await?;
            match outcome.decision {
                FieldDecision::Apply => {
                    if unassigned {
                        sqlx::query(
                            "UPDATE ipam_ipaddress SET assigned_object_type_id = $2, assigned_object_id = $3, status = 'active', description = CASE WHEN description = '' THEN $4 ELSE description END WHERE id = $1 AND assigned_object_id IS NULL",
                        )
                        .bind(id)
                        .bind(content_type_id)
                        .bind(interface_id)
                        .bind(format!("Collected by Piping run {run_group_id}"))
                        .execute(&mut **tx)
                        .await?;
                    }
                    if stored != *address {
                        sqlx::query("UPDATE ipam_ipaddress SET address = $2::inet WHERE id = $1")
                            .bind(id)
                            .bind(address)
                            .execute(&mut **tx)
                            .await?;
                    }
                    Self::record_field(
                        tx,
                        kind,
                        inventory_id,
                        &field_key,
                        observation,
                        &json!(address),
                        false,
                    )
                    .await?;
                    counters.ip_address_count += 1;
                }
                FieldDecision::ManualOverride => {
                    counters.ip_skipped_count += 1;
                    counters.ip_skip_reason.get_or_insert("manual_override");
                    if stored == address.as_str() {
                        counters.skipped_count += 1;
                    } else {
                        counters.conflict_count += 1;
                    }
                }
                FieldDecision::Stale => {
                    counters.skipped_count += 1;
                    counters.ip_skipped_count += 1;
                    counters.ip_skip_reason.get_or_insert("stale");
                }
            }
            if outcome.source_conflict {
                counters.conflict_count += 1;
                counters.source_conflict_count += 1;
            }
            if is_ipv4_cidr(address) && (!unassigned || outcome.decision == FieldDecision::Apply) {
                primary_ipv4.consider(id);
            }
        }
        Ok(())
    }

    /// Attaches the observed IP address to this interface.
    ///
    /// The identity is the host part of the address, so the same address with
    /// another prefix is one observation. A row is claimed only when the
    /// observation is unambiguous: a single row already assigned to this
    /// interface, or a single unassigned row. Several rows for one address are
    /// ambiguity and a row assigned to another object is not stolen; both are
    /// reported as a conflict.
    async fn attach_ip_address(
        tx: &mut Transaction<'_, Postgres>,
        content_type_id: Uuid,
        interface_id: Uuid,
        address: &str,
        run_group_id: Uuid,
    ) -> Result<Option<(Uuid, String, bool, bool)>, AppError> {
        let ours = sqlx::query_as::<_, (Uuid, String)>(
            r#"
            SELECT id, address::text
            FROM ipam_ipaddress
            WHERE host(address) = host($1::inet)
              AND assigned_object_type_id = $2
              AND assigned_object_id = $3
            LIMIT 2
            "#,
        )
        .bind(address)
        .bind(content_type_id)
        .bind(interface_id)
        .fetch_all(&mut **tx)
        .await?;
        if ours.len() > 1 {
            return Ok(None);
        }
        if let Some((id, stored)) = ours.into_iter().next() {
            return Ok(Some((id, stored, false, false)));
        }

        let rows = sqlx::query_as::<_, (Uuid, String, Option<Uuid>)>(
            r#"
            SELECT id, address::text, assigned_object_id
            FROM ipam_ipaddress
            WHERE host(address) = host($1::inet)
            LIMIT 2
            "#,
        )
        .bind(address)
        .fetch_all(&mut **tx)
        .await?;
        match rows.as_slice() {
            [] => {
                let row = sqlx::query_as::<_, (Uuid, String)>(
                    r#"
                    INSERT INTO ipam_ipaddress (
                        id, custom_field_data, address, status, role,
                        assigned_object_id, dns_name, description,
                        assigned_object_type_id, comments
                    )
                    VALUES (uuidv7(), '{}'::jsonb, $1::inet, 'active', NULL,
                            $3, '', $4, $2, '')
                    RETURNING id, address::text
                    "#,
                )
                .bind(address)
                .bind(content_type_id)
                .bind(interface_id)
                .bind(format!("Collected by Piping run {run_group_id}"))
                .fetch_one(&mut **tx)
                .await?;
                Ok(Some((row.0, row.1, true, false)))
            }
            [(id, stored, None)] => Ok(Some((*id, stored.clone(), false, true))),
            _ => Ok(None),
        }
    }

    /// Attaches the observed MAC to this interface.
    ///
    /// Same rule as the address: a global MAC object is claimed only when the
    /// observation is unambiguous (one row for this interface or one unassigned
    /// row). A duplicate MAC or a row assigned to another object is reported as
    /// a conflict, never picked by order.
    async fn set_interface_primary_mac(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        interface_id: Uuid,
        mac_id: Uuid,
    ) -> Result<(), AppError> {
        let sql = match kind {
            CollectedFactsInventoryKind::Device => {
                "UPDATE dcim_interface SET primary_mac_address_id = $2 WHERE id = $1"
            }
            CollectedFactsInventoryKind::VirtualMachine => {
                "UPDATE virtualization_vminterface SET primary_mac_address_id = $2 WHERE id = $1"
            }
        };
        sqlx::query(sql)
            .bind(interface_id)
            .bind(mac_id)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    async fn set_primary_ipv4(
        tx: &mut Transaction<'_, Postgres>,
        kind: CollectedFactsInventoryKind,
        inventory_id: Uuid,
        ip_id: Uuid,
    ) -> Result<(), AppError> {
        let sql = primary_ipv4_update_sql(kind);
        sqlx::query(sql)
            .bind(inventory_id)
            .bind(ip_id)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    async fn upsert_virtual_disks(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        request: &CollectedFactsIngestRequest,
        observation: &FieldObservation,
        counters: &mut IngestCounters,
        trusted: bool,
    ) -> Result<ChildWrites, AppError> {
        let mut writes = ChildWrites::new();
        let initial_skipped = counters.skipped_count;
        let names = request.virtual_disks.iter().flatten().fold(
            HashMap::<&str, usize>::new(),
            |mut names, disk| {
                *names.entry(disk.name.trim()).or_default() += 1;
                names
            },
        );
        writes.eligible &= names.values().all(|count| *count == 1);
        for disk in request.virtual_disks.iter().flatten() {
            let before_skipped = counters.skipped_count;
            let valid = valid_child_name(&disk.name)
                && names.get(disk.name.trim()) == Some(&1)
                && !disk.size_mb.is_some_and(|size| size <= 0)
                && !disk
                    .description
                    .as_ref()
                    .is_some_and(|value| value.chars().count() > 200);
            if !valid {
                writes.eligible = false;
            }
            let Some(name) = clean_optional(Some(disk.name.as_str())) else {
                counters.skipped_count += 1;
                continue;
            };
            let stored_name = bounded(&name, 64);
            let observed_description =
                clean_optional(disk.description.as_deref()).map(|value| bounded(&value, 200));
            let size_key = format!("virtual_disk.{stored_name}.size");
            let description_key = format!("virtual_disk.{stored_name}.description");
            let current: Option<(Uuid, i32, String)> = sqlx::query_as(
                "SELECT id, size, description FROM virtualization_virtualdisk WHERE virtual_machine_id = $1 AND name = $2",
            )
            .bind(request.inventory_id)
            .bind(&stored_name)
            .fetch_optional(&mut **tx)
            .await?;
            let before = if let Some((id, _, _)) = &current {
                Self::child_row(
                    tx,
                    request.inventory_kind,
                    request.inventory_id,
                    ChildKind::VirtualDisk,
                    *id,
                )
                .await?
            } else {
                None
            };
            let existed = current.is_some();

            // Payload megabytes are converted to the model's gigabytes; an
            // absent, non-positive or sub-gigabyte size is not an observed zero
            // in a GB column, so it must not overwrite a known size.
            let observed_gb = disk
                .size_mb
                .filter(|value| *value > 0)
                .map(mb_to_gb)
                .filter(|gigabytes| *gigabytes > 0);
            let mut write_size = observed_gb;
            let mut record = None;
            let mut insert_description = observed_description.clone().unwrap_or_default();
            let mut update_description = false;
            let mut record_description = None;
            if let Some((_, current_size, current_description)) = current {
                let current_json = json!(current_size);
                match observed_gb {
                    Some(gigabytes) => {
                        match Self::decide_field(
                            tx,
                            CollectedFactsInventoryKind::VirtualMachine,
                            request.inventory_id,
                            &size_key,
                            &current_json,
                            observation,
                        )
                        .await?
                        {
                            FieldDecision::Apply => {
                                record = Some((json!(gigabytes), false));
                            }
                            FieldDecision::ManualOverride | FieldDecision::Stale => {
                                write_size = None;
                                counters.skipped_count += 1;
                            }
                        }
                    }
                    None => {
                        write_size = None;
                        match Self::decide_field(
                            tx,
                            CollectedFactsInventoryKind::VirtualMachine,
                            request.inventory_id,
                            &size_key,
                            &current_json,
                            observation,
                        )
                        .await?
                        {
                            FieldDecision::Apply => {
                                record = Some((current_json.clone(), true));
                            }
                            FieldDecision::ManualOverride | FieldDecision::Stale => {
                                counters.skipped_count += 1;
                            }
                        }
                    }
                }
                insert_description = current_description.clone();
                if let Some(description) = observed_description.clone() {
                    match Self::decide_field(
                        tx,
                        CollectedFactsInventoryKind::VirtualMachine,
                        request.inventory_id,
                        &description_key,
                        &json!(current_description),
                        observation,
                    )
                    .await?
                    {
                        FieldDecision::Apply => {
                            insert_description = description.clone();
                            update_description = true;
                            record_description = Some(json!(description));
                        }
                        FieldDecision::ManualOverride | FieldDecision::Stale => {
                            counters.skipped_count += 1;
                        }
                    }
                }
            } else {
                record = Some(match observed_gb {
                    Some(value) => (json!(value), false),
                    None => (json!(0), true),
                });
                record_description = observed_description.map(|value| json!(value));
            }

            let mut query = build_virtual_disk_upsert_query(
                stored_name,
                insert_description,
                update_description,
                write_size,
                request.inventory_id,
            );
            query.push(" RETURNING id, (xmax = 0) AS inserted");
            let (id, inserted): (Uuid, bool) = query.build_query_as().fetch_one(&mut **tx).await?;
            writes.seen.insert(id);
            if !existed && !inserted {
                writes.eligible = false;
            }
            if let Some((value, absent)) = record {
                Self::record_field(
                    tx,
                    CollectedFactsInventoryKind::VirtualMachine,
                    request.inventory_id,
                    &size_key,
                    observation,
                    &value,
                    absent,
                )
                .await?;
            }
            if let Some(value) = record_description {
                Self::record_field(
                    tx,
                    CollectedFactsInventoryKind::VirtualMachine,
                    request.inventory_id,
                    &description_key,
                    observation,
                    &value,
                    false,
                )
                .await?;
            }
            counters.disk_count += 1;
            if trusted && valid && counters.skipped_count == before_skipped {
                self.record_child_present(
                    tx,
                    request,
                    observation,
                    ChildKind::VirtualDisk,
                    &ResolvedChild {
                        id,
                        created: inserted && !existed,
                        before,
                    },
                )
                .await?;
            }
        }
        writes.eligible &= counters.skipped_count == initial_skipped;
        Ok(writes)
    }
}

fn primary_ipv4_update_sql(kind: CollectedFactsInventoryKind) -> &'static str {
    match kind {
        CollectedFactsInventoryKind::Device => {
            "UPDATE dcim_device SET primary_ip4_id = $2 WHERE id = $1 AND primary_ip4_id IS NULL"
        }
        CollectedFactsInventoryKind::VirtualMachine => {
            "UPDATE virtualization_virtualmachine SET primary_ip4_id = $2 WHERE id = $1 AND primary_ip4_id IS NULL"
        }
    }
}

fn default_true() -> bool {
    true
}

fn clean_optional(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn device_type_identity(hardware: Option<&CollectedHardwareFacts>) -> Option<(String, String)> {
    let model = hardware
        .and_then(|value| clean_optional(value.model.as_deref()))
        .filter(|value| !is_placeholder(value))?;
    let manufacturer = hardware
        .and_then(|value| clean_optional(value.manufacturer.as_deref()))
        .filter(|value| !is_placeholder(value))
        .unwrap_or_else(|| "Unknown".to_string());
    Some((manufacturer, model))
}

/// Canonical colon-separated lower-case MAC.
///
/// Windows collectors report `AA-BB-CC-DD-EE-FF`; both separators describe the
/// same address, so the stored form is chosen once here instead of at every
/// comparison site.
fn canonical_mac(value: &str) -> Option<String> {
    let value = value.trim().replace('-', ":");
    is_valid_mac(&value).then(|| value.to_ascii_lowercase())
}

fn validated_mac(value: Option<&str>, counters: &mut IngestCounters) -> Option<String> {
    let mac = clean_optional(value)?;
    match canonical_mac(&mac) {
        Some(mac) => Some(mac),
        None => {
            counters.skipped_count += 1;
            None
        }
    }
}

fn build_virtual_disk_upsert_query(
    name: String,
    description: String,
    update_description: bool,
    size_mb: Option<i32>,
    virtual_machine_id: Uuid,
) -> QueryBuilder<Postgres> {
    let mut query = QueryBuilder::new(
        r#"
        INSERT INTO virtualization_virtualdisk (
            id, custom_field_data, name, description, size, virtual_machine_id
        )
        VALUES (uuidv7(), '{}'::jsonb, "#,
    );
    query
        .push_bind(name)
        .push(", ")
        .push_bind(description)
        .push(", ");
    if let Some(size_mb) = size_mb {
        query.push_bind(size_mb);
    } else {
        query.push("0");
    }
    query.push(", ").push_bind(virtual_machine_id).push(
        r#")
        ON CONFLICT ON CONSTRAINT virtualization_virtualdisk_unique_virtual_machine_name
        DO UPDATE SET "#,
    );
    let mut first = true;
    if update_description {
        query.push("description = EXCLUDED.description");
        first = false;
    }
    if size_mb.is_some() {
        if !first {
            query.push(", ");
        }
        query.push("size = EXCLUDED.size");
        first = false;
    }
    if first {
        // Nothing to update: a replay of an unchanged observation still
        // touches the row so the statement stays a single upsert.
        query.push("name = EXCLUDED.name");
    }
    query
}

fn bounded(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

fn valid_child_name(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && name.chars().count() <= 64
        && !name.chars().any(char::is_control)
}

fn valid_interface_record(item: &CollectedInterfaceFacts) -> bool {
    valid_child_name(&item.name)
        && !item.mtu.is_some_and(|mtu| mtu < 0)
        && !item
            .label
            .as_ref()
            .is_some_and(|value| value.chars().count() > 64)
        && !item
            .description
            .as_ref()
            .is_some_and(|value| value.chars().count() > 200)
        && !item
            .interface_type
            .as_ref()
            .is_some_and(|value| value.chars().count() > 50)
}

/// Ledger key for one field of one collected entity.
///
/// The ledger's `inventory_kind`/`inventory_id` stay the owning host, and the
/// entity row id names the field scope, so a rename keeps its provenance and a
/// second interface, address or MAC cannot inherit it.
fn collected_field_key(entity: &str, id: Uuid, field: &str) -> String {
    format!("{entity}.{id}.{field}")
}

fn bounded_slug(value: &str, max: usize) -> String {
    let slug = derive_slug(value);
    let slug = slug
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() {
        "unknown".to_string()
    } else {
        slug
    };
    bounded(&slug, max)
}

fn is_placeholder(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "none"
            | "null"
            | "unknown"
            | "default string"
            | "to be filled by o.e.m."
            | "to be filled by oem"
            | "system serial number"
            | "not specified"
            | "not available"
    )
}

fn positive_i32(value: Option<i32>) -> Option<i32> {
    value.filter(|value| *value > 0)
}

/// Model `disk` and virtual-disk `size` are gigabytes; the payload is megabytes.
fn mb_to_gb(megabytes: i32) -> i32 {
    megabytes / 1024
}

/// A small forward skew is allowed for clock drift; a future observation time
/// beyond it would let a caller pin ownership and reject later real runs.
const OBSERVATION_FUTURE_SKEW_SECONDS: i64 = 300;

fn validate_observed_at(observed_at: DateTime<Utc>, now: DateTime<Utc>) -> Result<(), AppError> {
    if observed_at > now + chrono::Duration::seconds(OBSERVATION_FUTURE_SKEW_SECONDS) {
        return Err(AppError::Validation(
            "collected facts observed_at is in the future".to_string(),
        ));
    }
    Ok(())
}

fn json_equivalent(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        _ => left == right,
    }
}

fn collected_serial(request: &CollectedFactsIngestRequest) -> Option<String> {
    let hardware = request.hardware.as_ref()?;
    hardware
        .serial
        .as_deref()
        .and_then(|value| clean_optional(Some(value)))
        .or_else(|| {
            hardware
                .product_uuid
                .as_deref()
                .and_then(|value| clean_optional(Some(value)))
        })
        .filter(|value| !is_placeholder(value))
        .map(|value| bounded(&value, 50))
}

fn has_resource_facts(hardware: Option<&CollectedHardwareFacts>) -> bool {
    let Some(hardware) = hardware else {
        return false;
    };
    positive_i32(hardware.cpu_count).is_some()
        || positive_i32(hardware.memory_mb).is_some()
        || positive_i32(hardware.disk_mb).is_some()
}

fn has_interface_addresses(request: &CollectedFactsIngestRequest, ip: bool) -> bool {
    request.interfaces.iter().flatten().any(|item| {
        if ip {
            !item.addresses.is_empty()
        } else {
            item.mac
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
        }
    })
}

fn group_outcome(
    group: &str,
    status: CollectedFactsGroupStatus,
    reason: Option<&str>,
    updated: usize,
    skipped: usize,
) -> CollectedFactsGroupOutcome {
    CollectedFactsGroupOutcome {
        group: group.to_string(),
        collection: CollectedFactsCollectionOutcome::default(),
        write: CollectedFactsWriteOutcome {
            status,
            reason: reason.map(ToOwned::to_owned),
            updated,
            skipped,
        },
    }
}

fn validate_collection(
    collection: &HashMap<String, CollectedFactsCollectionOutcome>,
) -> Result<(), AppError> {
    const GROUPS: &[&str] = &[
        "platform",
        "device_type",
        "serial",
        "resources",
        "ansible",
        "interfaces",
        "ip_addresses",
        "mac_addresses",
        "virtual_disks",
    ];
    for (group, outcome) in collection {
        let valid_reason = match outcome.status {
            CollectedFactsCollectionStatus::Complete
            | CollectedFactsCollectionStatus::Unreported => outcome.reason.is_none(),
            CollectedFactsCollectionStatus::Skipped => {
                outcome.reason == Some(CollectedFactsCollectionReason::Disabled)
            }
            CollectedFactsCollectionStatus::Partial | CollectedFactsCollectionStatus::Error => {
                matches!(
                    outcome.reason,
                    Some(
                        CollectedFactsCollectionReason::ProviderUnavailable
                            | CollectedFactsCollectionReason::PermissionDenied
                            | CollectedFactsCollectionReason::IncompleteObservation
                            | CollectedFactsCollectionReason::ProjectionLoss
                            | CollectedFactsCollectionReason::InvalidRecord
                            | CollectedFactsCollectionReason::AmbiguousRecord
                    )
                )
            }
        };
        if !GROUPS.contains(&group.as_str()) || !valid_reason {
            return Err(AppError::Validation(
                "invalid collection group or outcome".to_string(),
            ));
        }
    }
    Ok(())
}

fn apply_outcome(group: &str, apply: GroupApply) -> CollectedFactsGroupOutcome {
    match apply {
        GroupApply::Applied { updated, skipped } => group_outcome(
            group,
            CollectedFactsGroupStatus::Success,
            None,
            updated,
            skipped,
        ),
        GroupApply::Skipped(reason) => group_outcome(
            group,
            CollectedFactsGroupStatus::Skipped,
            Some(reason),
            0,
            0,
        ),
        GroupApply::Conflict(reason) => group_outcome(
            group,
            CollectedFactsGroupStatus::Skipped,
            Some(reason),
            0,
            0,
        ),
    }
}

/// Validate every observed interface address at the request boundary and keep
/// one canonical CIDR per interface, in observation order. The parser, the
/// family and the prefix range come from the IPAM owner
/// (`ipam_repository::normalize_cidr`); an invalid address rejects the whole
/// request before any group write.
fn normalize_request_addresses(request: &mut CollectedFactsIngestRequest) -> Result<(), AppError> {
    let mut observed: HashMap<(String, String), String> = HashMap::new();
    for interface in request.interfaces.iter_mut().flatten() {
        let interface_name = clean_optional(Some(&interface.name)).map(|name| bounded(&name, 64));
        let mut canonical: Vec<String> = Vec::with_capacity(interface.addresses.len());
        for address in std::mem::take(&mut interface.addresses) {
            let value = normalize_cidr(&address)?;
            if let (Some(name), Some((host, _))) = (&interface_name, value.split_once('/')) {
                let key = (name.clone(), host.to_string());
                if let Some(previous) = observed.get(&key) {
                    if previous != &value {
                        return Err(AppError::Validation(format!(
                            "Conflicting CIDR prefixes for interface address {host}"
                        )));
                    }
                } else {
                    observed.insert(key, value.clone());
                }
            }
            if !canonical.contains(&value) {
                canonical.push(value);
            }
        }
        interface.addresses = canonical;
    }
    Ok(())
}

/// A canonical CIDR string carries a parsed address; read the family back
/// through the standard parser instead of a second address grammar.
fn is_ipv4_cidr(value: &str) -> bool {
    value
        .split_once('/')
        .and_then(|(address, _)| address.parse::<IpAddr>().ok())
        .is_some_and(|address| address.is_ipv4())
}

fn is_valid_mac(value: &str) -> bool {
    let parts = value.split(':').collect::<Vec<_>>();
    parts.len() == 6
        && parts
            .iter()
            .all(|part| part.len() == 2 && part.chars().all(|ch| ch.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_metadata_rejects_unknown_groups_and_inconsistent_reasons() {
        let mut metadata = HashMap::new();
        metadata.insert(
            "serial".to_string(),
            CollectedFactsCollectionOutcome {
                status: CollectedFactsCollectionStatus::Partial,
                reason: Some(CollectedFactsCollectionReason::PermissionDenied),
            },
        );
        assert!(validate_collection(&metadata).is_ok());
        metadata.get_mut("serial").unwrap().reason = None;
        assert!(validate_collection(&metadata).is_err());
        metadata.clear();
        metadata.insert(
            "unknown".to_string(),
            CollectedFactsCollectionOutcome::default(),
        );
        assert!(validate_collection(&metadata).is_err());
    }

    #[test]
    fn primary_ipv4_candidate_rejects_ambiguous_interface_order() {
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);

        let mut single = PrimaryIpv4Candidate::default();
        single.consider(first);
        assert_eq!(single.into_unambiguous(), Some(first));

        for addresses in [[first, second], [second, first]] {
            let mut candidate = PrimaryIpv4Candidate::default();
            for address in addresses {
                candidate.consider(address);
            }
            assert_eq!(candidate.into_unambiguous(), None);
        }
    }

    #[test]
    fn placeholder_model_does_not_resolve_to_a_device_type() {
        let hardware = CollectedHardwareFacts {
            manufacturer: Some("Hikvision".to_string()),
            model: Some("To Be Filled By O.E.M.".to_string()),
            ..CollectedHardwareFacts::default()
        };

        assert_eq!(device_type_identity(Some(&hardware)), None);
    }

    #[test]
    fn invalid_mac_is_distinguishable_from_missing_mac() {
        let mut missing_mac_counters = IngestCounters::default();
        let mut invalid_mac_counters = IngestCounters::default();

        assert_eq!(validated_mac(None, &mut missing_mac_counters), None);
        assert_eq!(missing_mac_counters.skipped_count, 0);
        assert_eq!(
            validated_mac(Some("00-50-56-AD-6C"), &mut invalid_mac_counters),
            None
        );
        assert_eq!(invalid_mac_counters.skipped_count, 1);
    }

    #[test]
    fn unknown_virtual_disk_size_is_omitted_from_conflict_update() {
        let unknown_size_query = build_virtual_disk_upsert_query(
            "data".to_string(),
            String::new(),
            false,
            None,
            Uuid::nil(),
        );
        let known_size_query = build_virtual_disk_upsert_query(
            "data".to_string(),
            String::new(),
            true,
            Some(512_000),
            Uuid::nil(),
        );

        assert!(
            !unknown_size_query
                .sql()
                .as_str()
                .contains("size = EXCLUDED.size")
        );
        assert!(
            known_size_query
                .sql()
                .as_str()
                .contains("size = EXCLUDED.size")
        );
        let known_size_without_description = build_virtual_disk_upsert_query(
            "data".to_string(),
            String::new(),
            false,
            Some(512_000),
            Uuid::nil(),
        );
        assert!(
            !known_size_without_description
                .sql()
                .as_str()
                .contains("EXCLUDED.sizename"),
            "assignment clauses need a separator in every branch"
        );
    }

    #[test]
    fn payload_megabytes_are_converted_to_model_gigabytes() {
        assert_eq!(mb_to_gb(102_400), 100);
        assert_eq!(mb_to_gb(1024), 1);
        assert_eq!(mb_to_gb(512), 0);
    }

    #[test]
    fn future_observation_times_are_rejected() {
        let now = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).expect("fixed timestamp");
        assert!(validate_observed_at(now, now).is_ok());
        assert!(
            validate_observed_at(now + chrono::Duration::seconds(60), now).is_ok(),
            "a small clock skew is accepted"
        );
        assert!(
            validate_observed_at(now + chrono::Duration::seconds(3600), now).is_err(),
            "a future observation must not pin ownership"
        );
    }

    #[test]
    fn numeric_representations_compare_equal() {
        assert!(json_equivalent(&json!(4), &json!(4.00)));
        assert!(json_equivalent(&json!("SER-1"), &json!("SER-1")));
        assert!(!json_equivalent(&json!("SER-1"), &json!("SER-2")));
        assert!(!json_equivalent(&json!(4), &Value::Null));
    }

    #[test]
    fn observed_macs_are_canonicalized() {
        assert_eq!(
            canonical_mac("00-50-56-AD-6C-1D").as_deref(),
            Some("00:50:56:ad:6c:1d")
        );
        assert_eq!(canonical_mac("00:50:56:AD:6C"), None);
    }

    #[test]
    fn canonical_addresses_deduplicate_within_interface_without_cross_interface_rejection() {
        let mut request = CollectedFactsIngestRequest {
            run_group_id: Uuid::now_v7(),
            run_id: Uuid::now_v7(),
            connection_target_id: Uuid::now_v7(),
            inventory_kind: CollectedFactsInventoryKind::Device,
            inventory_id: Uuid::now_v7(),
            target_name: None,
            platform: None,
            hardware: None,
            interfaces: Some(vec![CollectedInterfaceFacts {
                name: "eth0".to_string(),
                label: Some("eth0".to_string()),
                description: None,
                interface_type: None,
                enabled: Some(true),
                mtu: Some(1500),
                mac: Some("02:00:00:00:00:10".to_string()),
                addresses: [
                    "10.0.0.5/024",
                    "10.0.0.5/24",
                    "2001:DB8::1/64",
                    "2001:db8::1/64",
                ]
                .into_iter()
                .map(str::to_string)
                .collect(),
            }]),
            virtual_disks: None,
            write_policy: CollectedFactsWritePolicy::default(),
            collection: HashMap::new(),
            observed_at: None,
            raw_facts: None,
        };
        let mut other = request.interfaces.as_ref().unwrap()[0].clone();
        other.name = "eth1".into();
        other.addresses = vec!["10.0.0.5/32".into()];
        request.interfaces.as_mut().unwrap().push(other);
        normalize_request_addresses(&mut request).expect("distinct interfaces are separate scopes");
        assert_eq!(
            request.interfaces.as_ref().unwrap()[0].addresses,
            vec!["10.0.0.5/24", "2001:db8::1/64"]
        );
        assert_eq!(
            request.interfaces.as_ref().unwrap()[1].addresses,
            vec!["10.0.0.5/32"]
        );
    }
}
