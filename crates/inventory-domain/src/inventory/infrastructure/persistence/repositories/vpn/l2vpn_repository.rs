//! L2VPN (`vpn.l2vpn`) persistence.
//!
//! Reads carry the caller's typed Inventory row predicate, so the page, its
//! total, an empty page and the detail all describe one visible set. The tenant
//! label is decided by the `tenancy.tenant` class's own predicate: a tenant the
//! caller may not read keeps its structural `tenant_id` and the L2VPN row stays
//! visible, but `tenant_name` is `NULL` and no search or ordering expression
//! reads the joined name. `owner_id` is a foreign key to the admin-owned
//! `users_owner` model, which is not an Inventory policy class, so `owner_name`
//! follows the readable L2VPN row instead of synthesizing an owner gate.
//!
//! Route-target memberships are exposed as their stored id arrays; that label is
//! not projected by this surface, so no route-target class scope is needed here.
//!
//! Writers take the canonical transaction-bound `InventoryMutationAuthorizer`: the
//! object decision runs on the locked row (or the create candidate) through the
//! closed `object_type` projection of this coarse class, and it is replayed before
//! commit so authority committed while the writer waited is observed. Only a
//! reference the payload actually changes needs a fresh `Read`; a reference row is
//! locked `FOR SHARE` and reaches the evaluator as its own closed registered
//! projection, which for the admin-owned `users.owner` label model is the
//! discriminator alone — its existing coarse Inventory `Read` is preserved.
//! Custom fields merge against the locked stored document through the
//! custom-field owner's capability, after the `Update` decision. The response is
//! read back from stored state with the same projection as the detail read.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::{
    closed_reference_projection, current_reference_read,
};
use crate::inventory::domain::ObjectRef;
use crate::inventory::domain::native::dataflow::{DataflowEndpoint, EndpointType};
use crate::inventory::domain::object_ref::ObjectRefInput;
use crate::inventory::domain::vpn::{
    l2vpn::{CONTENT_TYPE as L2VPN_CONTENT_TYPE, L2Vpn, is_point_to_point},
    l2vpn_termination::{
        CONTENT_TYPE as L2VPN_TERMINATION_CONTENT_TYPE, L2VpnTermination, validate_endpoint,
    },
};
use crate::inventory::domain::content_type;
use crate::secrets::application::{
    ApplySecretFieldIntentInput, SecretFieldIntentService, INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE,
};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::errors::{AppError, classify_sqlx_error_owned};

use super::super::{
    content_type_lookup::lookup_content_type_id_tx,
    object_ref_resolver::{SqlxObjectRefResolver, object_ref_visibility_columns},
    visibility_sql::{VisibilityColumns, push_visibility_expr},
};

macro_rules! term_select { () => { "SELECT r.id,r.l2vpn_id,v.name AS l2vpn_name,r.assigned_object_type_id,r.assigned_object_id,r.tags,r.custom_field_data AS custom_fields,r.created,r.last_updated FROM vpn_l2vpntermination r JOIN vpn_l2vpn v ON v.id=r.l2vpn_id" }; }

pub const L2VPN_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "v.name", "inventory.resources.fields.name"),
    ListColumn::sortable("slug", "v.slug", "inventory.resources.fields.slug"),
    ListColumn::sortable("type", "v.type", "inventory.resources.fields.type"),
    ListColumn::sortable("status", "v.status", "inventory.resources.fields.status"),
    ListColumn::sortable(
        "identifier",
        "v.identifier",
        "inventory.resources.fields.identifier",
    ),
    ListColumn::sortable(
        "description",
        "v.description",
        "inventory.resources.fields.description",
    ),
    ListColumn::sortable("created", "v.created", "inventory.resources.fields.created"),
    ListColumn::sortable(
        "last_updated",
        "v.last_updated",
        "inventory.resources.fields.last_updated",
    ),
];
/// Ordering names the candidate projection's aliases, so a sort key can only read
/// a value the projection already decided — never a joined name of a reference
/// the caller may not read.
pub const L2VPN_TERMINATION_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("l2vpn_id", "q.l2vpn_id", "inventory.resources.fields.l2vpn"),
    ListColumn::sortable(
        "l2vpn_name",
        "q.l2vpn_name",
        "inventory.resources.fields.l2vpn",
    ),
    ListColumn::sortable("created", "q.created", "inventory.resources.fields.created"),
    ListColumn::sortable(
        "last_updated",
        "q.last_updated",
        "inventory.resources.fields.last_updated",
    ),
];

#[derive(Debug, Default)]
pub struct L2VpnFilter {
    pub search: Option<String>,
    pub name: Vec<String>,
    pub vpn_type: Vec<String>,
    pub status: Vec<String>,
    pub tenant_id: Vec<Uuid>,
    pub owner_id: Vec<Uuid>,
    pub identifier: Option<i64>,
    pub sort: Option<SortSpec>,
}

/// Canonical content type of the required `tenancy.tenant` label.
pub const L2VPN_TENANT_CONTENT_TYPE: &str = "tenancy.tenant";

/// Canonical content type of the parent L2VPN label of one termination.
pub const L2VPN_TERMINATION_PARENT_CONTENT_TYPE: &str = "vpn.l2vpn";

/// The three endpoint classes a termination may reference. A Device-hosted
/// interface and a VM-hosted virtual interface each additionally need their
/// host's Inventory `Read` plus the `Read × CONNECTION_TARGET` ceiling; a VLAN has
/// no host at all.
pub const L2VPN_TERMINATION_INTERFACE_CONTENT_TYPE: &str = "dcim.interface";
pub const L2VPN_TERMINATION_VMINTERFACE_CONTENT_TYPE: &str = "virtualization.vminterface";
pub const L2VPN_TERMINATION_VLAN_CONTENT_TYPE: &str = "ipam.vlan";
pub const L2VPN_TERMINATION_INTERFACE_HOST_CONTENT_TYPE: &str = "dcim.device";
pub const L2VPN_TERMINATION_VMINTERFACE_HOST_CONTENT_TYPE: &str = "virtualization.virtualmachine";

/// The caller's read scope for one L2VPN read.
///
/// `row` is the typed Inventory row predicate: a hidden row is missing from the
/// page, its total and the detail. `tenant_label` is the `tenancy.tenant` class
/// predicate of the same request: a hidden tenant contributes no name while the
/// row and the structural `tenant_id` stay visible.
#[derive(Debug, Clone, Copy, Default)]
pub struct L2VpnReadScope<'a> {
    pub row: Option<&'a VisibilityPredicate>,
    pub tenant_label: Option<&'a VisibilityPredicate>,
}

#[derive(Debug, Default)]
pub struct L2VpnTerminationFilter {
    pub search: Option<String>,
    pub l2vpn_id: Vec<Uuid>,
    pub assigned_object_type: Vec<String>,
    pub assigned_object_id: Vec<Uuid>,
    pub sort: Option<SortSpec>,
}

/// The custom fields an update merges into the locked stored document.
pub struct MergedL2VpnCustomFields {
    /// The sanitized non-secret map the row persists; stored keys the payload
    /// does not name are already carried over.
    pub custom_fields: serde_json::Value,
    /// The validated secret intents, keyed to the entity and applied in the same
    /// transaction.
    pub secret_intents: Vec<ApplySecretFieldIntentInput>,
}

/// The custom-field owner's merge, lent to the writer inside its transaction
/// after the locked preimage and the `Update` decision: an unauthorized caller
/// can never reach a validation error that reflects stored state. Validation,
/// required-field completeness, defaults, explicit clears and secret routing
/// stay with the custom-field service; this trait only names the capability.
pub trait L2VpnCustomFieldMerge: Send + Sync {
    fn merge<'a>(
        &'a self,
        id: Uuid,
        stored: &'a serde_json::Value,
        incoming: serde_json::Value,
    ) -> BoxFuture<'a, Result<MergedL2VpnCustomFields, AppError>>;
}

#[derive(Debug, Default)]
pub struct L2VpnChanges {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub vpn_type: Option<String>,
    pub status: Option<String>,
    pub identifier: Option<Option<i64>>,
    pub tenant_id: Option<Option<Uuid>>,
    pub owner_id: Option<Option<Uuid>>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub import_targets: Option<Vec<Uuid>>,
    pub export_targets: Option<Vec<Uuid>>,
    pub tags: Option<Vec<String>>,
}

impl L2VpnChanges {
    fn apply(&self, item: &mut L2Vpn) {
        if let Some(value) = &self.name {
            item.name = value.clone();
        }
        if let Some(value) = &self.slug {
            item.slug = value.clone();
        }
        if let Some(value) = &self.vpn_type {
            item.vpn_type = value.clone();
        }
        if let Some(value) = &self.status {
            item.status = value.clone();
        }
        if let Some(value) = self.identifier {
            item.identifier = value;
        }
        if let Some(value) = self.tenant_id {
            item.tenant_id = value;
        }
        if let Some(value) = self.owner_id {
            item.owner_id = value;
        }
        if let Some(value) = &self.description {
            item.description = value.clone();
        }
        if let Some(value) = &self.comments {
            item.comments = value.clone();
        }
        if let Some(value) = &self.import_targets {
            item.import_targets = value.clone();
        }
        if let Some(value) = &self.export_targets {
            item.export_targets = value.clone();
        }
        if let Some(value) = &self.tags {
            item.tags = value.clone();
        }
    }
}

/// The separate read scopes of one L2VPN-termination request.
///
/// Nothing is inherited from the termination rows: the row predicate decides
/// which terminations exist, the parent label is decided by `vpn.l2vpn`, and each
/// endpoint label by its own class. `*_host` is the endpoint's host ceiling — the
/// host's Inventory `Read` combined with `Read × CONNECTION_TARGET` — applied only
/// where the endpoint actually carries a host. `None` means "every row of that
/// class passes"; a missing grant stays the constant `Never`, which withholds the
/// label.
#[derive(Debug, Clone, Copy, Default)]
pub struct L2VpnTerminationReadScope<'a> {
    /// The termination row predicate; a hidden row is absent from the page, the
    /// total and the detail.
    pub visibility: Option<&'a VisibilityPredicate>,
    pub l2vpn: Option<&'a VisibilityPredicate>,
    pub interface: Option<&'a VisibilityPredicate>,
    pub interface_host: Option<&'a VisibilityPredicate>,
    pub vminterface: Option<&'a VisibilityPredicate>,
    pub vminterface_host: Option<&'a VisibilityPredicate>,
    pub vlan: Option<&'a VisibilityPredicate>,
}

#[derive(Debug, Default)]
pub struct L2VpnTerminationChanges {
    pub l2vpn_id: Option<Uuid>,
    pub assigned_object: Option<ObjectRefInput>,
    pub tags: Option<Vec<String>>,
}

#[derive(Debug)]
pub struct NewL2VpnTermination {
    pub id: Uuid,
    pub l2vpn_id: Uuid,
    pub assigned_object: ObjectRefInput,
    pub tags: Vec<String>,
    pub custom_fields: serde_json::Value,
}

#[derive(sqlx::FromRow)]
struct TerminationRow {
    id: Uuid,
    l2vpn_id: Uuid,
    l2vpn_name: String,
    assigned_object_type_id: Uuid,
    assigned_object_id: Uuid,
    tags: Vec<String>,
    custom_fields: serde_json::Value,
    created: Option<DateTime<Utc>>,
    last_updated: Option<DateTime<Utc>>,
}

/// The scoped read projection of one termination row: the stored columns plus the
/// two label decisions the SQL projection already made.
#[derive(sqlx::FromRow)]
struct TerminationReadRow {
    id: Uuid,
    l2vpn_id: Uuid,
    l2vpn_name: Option<String>,
    assigned_object_type_id: Uuid,
    assigned_object_id: Uuid,
    assigned_label: Option<String>,
    tags: Vec<String>,
    custom_fields: serde_json::Value,
    created: Option<DateTime<Utc>>,
    last_updated: Option<DateTime<Utc>>,
}

#[derive(Clone)]
pub struct SqlxL2VpnRepository {
    pool: PgPool,
}
#[derive(Clone)]
pub struct SqlxL2VpnTerminationRepository {
    pool: PgPool,
}

/// Render the L2VPN row predicate against the row alias's declared columns.
///
/// The registry classifies `vpn.l2vpn` as a coarse public type with no declared
/// attribute keys today, so only the `object_type` discriminator and its id
/// patterns can reach SQL. The facet columns are still named rather than set to
/// `NULL`, so adopting a key later cannot silently compare against an absent
/// column. Writes in this file are unchanged by this projection.
fn vpn_visibility_columns() -> VisibilityColumns {
    VisibilityColumns {
        inventory_attributes: None,
        id: "v.id",
        object_type: "'vpn.l2vpn'",
        role_id: "NULL::text",
        site_id: "NULL::text",
        region_id: "NULL::text",
        tenant_id: "v.tenant_id",
        platform_id: "NULL::text",
        cluster_id: "NULL::text",
        status: "v.status",
    }
}

/// The tenant label under the `tenancy.tenant` class's own scope. A tenant the
/// caller may not read renders `NULL` while `tenant_id` stays structural; the
/// alias is the only expression ordering and search can reach.
fn push_tenant_label(
    builder: &mut QueryBuilder<Postgres>,
    visibility: Option<&VisibilityPredicate>,
) -> Result<(), AppError> {
    let Some(predicate) = visibility else {
        builder.push("tt.name::text AS tenant_name");
        return Ok(());
    };
    let definition = content_type::by_token(L2VPN_TENANT_CONTENT_TYPE).ok_or_else(|| {
        AppError::Internal(format!(
            "unregistered reference type: {L2VPN_TENANT_CONTENT_TYPE}"
        ))
    })?;
    builder.push("CASE WHEN EXISTS (SELECT 1 FROM tenancy_tenant t WHERE t.id = v.tenant_id AND ");
    push_visibility_expr(
        builder,
        predicate,
        &object_ref_visibility_columns(definition),
    );
    builder.push(") THEN tt.name::text ELSE NULL END AS tenant_name");
    Ok(())
}

/// The one read projection of an `vpn_l2vpn` row: the stored scalar columns,
/// both route-target id arrays and the two reference labels. The page, the
/// detail and the empty page all select through this projection, so they cannot
/// disagree about a label.
fn push_vpn_read_select(
    builder: &mut QueryBuilder<Postgres>,
    tenant_label: Option<&VisibilityPredicate>,
) -> Result<(), AppError> {
    builder.push("SELECT v.id,v.name,v.slug,v.type,v.status,v.identifier,v.tenant_id, ");
    push_tenant_label(builder, tenant_label)?;
    builder.push(
        ", v.owner_id,o.name AS owner_name,v.description,v.comments,v.tags,\
         v.custom_field_data AS custom_fields,v.created,v.last_updated,\
         ARRAY(SELECT routetarget_id FROM vpn_l2vpn_import_targets WHERE l2vpn_id=v.id ORDER BY routetarget_id) AS import_targets,\
         ARRAY(SELECT routetarget_id FROM vpn_l2vpn_export_targets WHERE l2vpn_id=v.id ORDER BY routetarget_id) AS export_targets",
    );
    builder.push(" FROM vpn_l2vpn v LEFT JOIN tenancy_tenant tt ON tt.id=v.tenant_id");
    builder.push(" LEFT JOIN users_owner o ON o.id=v.owner_id");
    Ok(())
}

/// The selection of one L2VPN candidate set: the free-text search, the declared
/// filters and the caller's row predicate. The page and its total both apply
/// this, so a hidden row can neither appear nor be counted.
fn push_vpn_filters(
    query: &mut QueryBuilder<Postgres>,
    state: &mut WhereState,
    filter: &L2VpnFilter,
    scope: &L2VpnReadScope<'_>,
) {
    push_search_ilike(
        query,
        state,
        &[
            "v.name",
            "v.slug",
            "v.description",
            "v.comments",
            "v.identifier::text",
        ],
        filter.search.as_deref(),
    );
    push_string_in(query, state, "v.name", &filter.name);
    push_string_in(query, state, "v.type", &filter.vpn_type);
    push_string_in(query, state, "v.status", &filter.status);
    push_uuid_in(query, state, "v.tenant_id", &filter.tenant_id);
    push_uuid_in(query, state, "v.owner_id", &filter.owner_id);
    if let Some(value) = filter.identifier {
        state.and(query);
        query.push("v.identifier = ").push_bind(value);
    }
    if let Some(predicate) = scope.row {
        state.and(query);
        push_visibility_expr(query, predicate, &vpn_visibility_columns());
    }
}

/// One registered content type, or this projection's invariant failure.
fn registered_type(
    token: &'static str,
    what: &str,
) -> Result<&'static content_type::ContentTypeDef, AppError> {
    content_type::by_token(token)
        .ok_or_else(|| AppError::Internal(format!("{what} content type is not registered")))
}

/// The termination row predicate as a correlated `EXISTS` over the same table,
/// so the shared visibility columns render under the canonical `t` alias while
/// the candidate query keeps its `r` alias. A hidden row is absent from the page,
/// its total and the detail.
fn push_termination_row_visibility(
    builder: &mut QueryBuilder<Postgres>,
    predicate: &VisibilityPredicate,
) -> Result<(), AppError> {
    let definition = registered_type(L2VPN_TERMINATION_CONTENT_TYPE, "L2VPN termination")?;
    builder.push("EXISTS (SELECT 1 FROM ");
    builder.push(definition.table);
    builder.push(" t WHERE t.id = r.id AND ");
    push_visibility_expr(
        builder,
        predicate,
        &object_ref_visibility_columns(definition),
    );
    builder.push(")");
    Ok(())
}

/// The parent L2VPN label under that class's own scope. A parent the caller may
/// not read contributes `NULL` while `l2vpn_id` and the termination row stay
/// visible.
fn push_termination_parent_label(
    builder: &mut QueryBuilder<Postgres>,
    visibility: Option<&VisibilityPredicate>,
) -> Result<(), AppError> {
    let Some(predicate) = visibility else {
        builder.push("v.name::text AS l2vpn_name");
        return Ok(());
    };
    let definition = registered_type(L2VPN_TERMINATION_PARENT_CONTENT_TYPE, "L2VPN parent")?;
    builder.push("CASE WHEN EXISTS (SELECT 1 FROM ");
    builder.push(definition.table);
    builder.push(" t WHERE t.id = r.l2vpn_id AND ");
    push_visibility_expr(
        builder,
        predicate,
        &object_ref_visibility_columns(definition),
    );
    builder.push(") THEN v.name::text ELSE NULL END AS l2vpn_name");
    Ok(())
}

/// The endpoint label of the row's persisted type, under that type's own class
/// read and — for a host-carrying interface — its host's combined Inventory and
/// connection-target scope.
///
/// The type comes from the row's `assigned_object_type_id`, never from a guessed
/// id space. A device-less interface carries no host, so its own class read is the
/// whole decision and no host gate is invented. A missing or unreadable target
/// yields `NULL`; the structural type and id are projected separately.
fn push_termination_endpoint_label(
    builder: &mut QueryBuilder<Postgres>,
    scope: &L2VpnTerminationReadScope<'_>,
) -> Result<(), AppError> {
    builder.push("CASE");
    // dcim.interface
    let interface = registered_type(L2VPN_TERMINATION_INTERFACE_CONTENT_TYPE, "Interface")?;
    builder.push(" WHEN ct.app_label = 'dcim' AND ct.model = 'interface' THEN CASE WHEN EXISTS (SELECT 1 FROM ");
    builder.push(interface.table);
    builder.push(" t WHERE t.id = r.assigned_object_id");
    if let Some(predicate) = scope.interface {
        builder.push(" AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(interface),
        );
    }
    builder.push(")");
    if let Some(predicate) = scope.interface_host {
        let host = registered_type(L2VPN_TERMINATION_INTERFACE_HOST_CONTENT_TYPE, "Device host")?;
        builder
            .push(" AND ((SELECT t.device_id FROM dcim_interface t WHERE t.id = r.assigned_object_id) IS NULL OR EXISTS (SELECT 1 FROM ");
        builder.push(host.table);
        builder.push(" t WHERE t.id = (SELECT i.device_id FROM dcim_interface i WHERE i.id = r.assigned_object_id) AND ");
        push_visibility_expr(builder, predicate, &object_ref_visibility_columns(host));
        builder.push("))");
    }
    builder.push(" THEN (SELECT i.name::text FROM dcim_interface i WHERE i.id = r.assigned_object_id) ELSE NULL END");
    // virtualization.vminterface
    let vminterface = registered_type(L2VPN_TERMINATION_VMINTERFACE_CONTENT_TYPE, "VMInterface")?;
    builder.push(" WHEN ct.app_label = 'virtualization' AND ct.model = 'vminterface' THEN CASE WHEN EXISTS (SELECT 1 FROM ");
    builder.push(vminterface.table);
    builder.push(" t WHERE t.id = r.assigned_object_id");
    if let Some(predicate) = scope.vminterface {
        builder.push(" AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(vminterface),
        );
    }
    builder.push(")");
    if let Some(predicate) = scope.vminterface_host {
        let host = registered_type(
            L2VPN_TERMINATION_VMINTERFACE_HOST_CONTENT_TYPE,
            "VirtualMachine host",
        )?;
        builder.push(" AND ((SELECT t.virtual_machine_id FROM virtualization_vminterface t WHERE t.id = r.assigned_object_id) IS NULL OR EXISTS (SELECT 1 FROM ");
        builder.push(host.table);
        builder.push(" t WHERE t.id = (SELECT vi.virtual_machine_id FROM virtualization_vminterface vi WHERE vi.id = r.assigned_object_id) AND ");
        push_visibility_expr(builder, predicate, &object_ref_visibility_columns(host));
        builder.push("))");
    }
    builder.push(" THEN (SELECT vi.name::text FROM virtualization_vminterface vi WHERE vi.id = r.assigned_object_id) ELSE NULL END");
    // ipam.vlan — no host and no connection-target ceiling.
    let vlan = registered_type(L2VPN_TERMINATION_VLAN_CONTENT_TYPE, "VLAN")?;
    builder.push(
        " WHEN ct.app_label = 'ipam' AND ct.model = 'vlan' THEN CASE WHEN EXISTS (SELECT 1 FROM ",
    );
    builder.push(vlan.table);
    builder.push(" t WHERE t.id = r.assigned_object_id");
    if let Some(predicate) = scope.vlan {
        builder.push(" AND ");
        push_visibility_expr(builder, predicate, &object_ref_visibility_columns(vlan));
    }
    builder.push(") THEN (SELECT vl.name::text FROM ipam_vlan vl WHERE vl.id = r.assigned_object_id) ELSE NULL END");
    builder.push(" ELSE NULL END AS assigned_label");
    Ok(())
}

/// The one read projection of a termination: the stored columns, the parent label
/// and the endpoint label. The page, its total, the detail and the label-aware
/// search all read through it.
fn push_termination_read_select(
    builder: &mut QueryBuilder<Postgres>,
    scope: &L2VpnTerminationReadScope<'_>,
) -> Result<(), AppError> {
    builder.push("SELECT r.id,r.l2vpn_id, ");
    push_termination_parent_label(builder, scope.l2vpn)?;
    builder.push(", r.assigned_object_type_id,r.assigned_object_id, ");
    push_termination_endpoint_label(builder, scope)?;
    builder.push(", r.tags,r.custom_field_data AS custom_fields,r.created,r.last_updated");
    builder.push(" FROM vpn_l2vpntermination r JOIN vpn_l2vpn v ON v.id=r.l2vpn_id");
    builder.push(" LEFT JOIN inventory_content_type ct ON ct.id=r.assigned_object_type_id");
    Ok(())
}

/// The non-search selection of one termination candidate set.
fn push_termination_filters(
    builder: &mut QueryBuilder<Postgres>,
    state: &mut WhereState,
    filter: &L2VpnTerminationFilter,
) {
    push_uuid_in(builder, state, "r.l2vpn_id", &filter.l2vpn_id);
    push_uuid_in(
        builder,
        state,
        "r.assigned_object_id",
        &filter.assigned_object_id,
    );
    if !filter.assigned_object_type.is_empty() {
        state.and(builder);
        builder.push("r.assigned_object_type_id IN (SELECT id FROM inventory_content_type WHERE ");
        builder
            .push("app_label || '.' || model = ANY(")
            .push_bind(filter.assigned_object_type.clone())
            .push("::text[]))");
    }
}

/// The free-text search runs over the projected row and label aliases only, so it
/// can neither count nor match a label the caller may not read. The structural
/// endpoint id keeps matching as before.
fn push_termination_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
    let mut state = WhereState::new();
    push_search_ilike(
        builder,
        &mut state,
        &[
            "q.l2vpn_name",
            "q.assigned_label",
            "q.assigned_object_id::text",
        ],
        search,
    );
}

/// The one candidate set: the read projection, the declared filters and the
/// caller's row predicate. The page, its total and an empty offset share it.
fn push_termination_candidates(
    builder: &mut QueryBuilder<Postgres>,
    filter: &L2VpnTerminationFilter,
    scope: &L2VpnTerminationReadScope<'_>,
) -> Result<(), AppError> {
    push_termination_read_select(builder, scope)?;
    let mut state = WhereState::new();
    push_termination_filters(builder, &mut state, filter);
    if let Some(predicate) = scope.visibility {
        state.and(builder);
        push_termination_row_visibility(builder, predicate)?;
    }
    Ok(())
}

/// Authorize one reference row for `action` on its persisted identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. The canonical registry names the table and the declared keys, so
/// the evaluator receives the row's closed projection; the raw row is returned
/// for the business checks that need persisted fields (the parent type).
async fn authorize_reference(
    tx: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &str,
    field: &str,
    action: Action,
    id: Uuid,
) -> Result<serde_json::Value, AppError> {
    let def = content_type::by_token(token)
        .ok_or_else(|| AppError::Validation(format!("unregistered reference type: {token}")))?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(def.table)
        .push(" t WHERE id=")
        .push_bind(id)
        .push(" FOR SHARE");
    let row: Option<serde_json::Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let row = row.ok_or_else(|| AppError::Validation(format!("{field} does not exist")))?;
    authorize
        .authorize(
            tx.as_mut(),
            action,
            id,
            closed_reference_projection(token, &row)?,
        )
        .await?;
    Ok(row)
}

/// The CURRENT `Read` decision of one Tenant label on the writer's own
/// connection, taken after the last replay and immediately before the stored echo
/// is read.
///
/// The route's label predicate is resolved before the transaction and can be
/// stale: a Tenant `Read` revoked while the writer waited on its locks must
/// withhold the name, even though an unchanged Tenant is not a mutation
/// prerequisite and the update itself stays authorized. Only a refusal withholds
/// the label; an absent Tenant row is an absent label rather than a new write
/// blocker, and any other failure propagates.
async fn tenant_label_is_readable(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    tenant_id: Option<Uuid>,
) -> Result<bool, AppError> {
    let Some(id) = tenant_id else {
        return Ok(false);
    };
    let definition = content_type::by_token(L2VPN_TENANT_CONTENT_TYPE).ok_or_else(|| {
        AppError::Internal(format!(
            "unregistered reference type: {L2VPN_TENANT_CONTENT_TYPE}"
        ))
    })?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE id=")
        .push_bind(id);
    let row: Option<serde_json::Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let Some(row) = row else {
        return Ok(false);
    };
    match authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            id,
            closed_reference_projection(L2VPN_TENANT_CONTENT_TYPE, &row)?,
        )
        .await
    {
        Ok(()) => Ok(true),
        Err(AppError::Forbidden(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The owners, tenant and route-target memberships of one L2VPN row.
///
/// Each reference keeps its own `Read` decision: `users.owner` under the coarse
/// admin-model projection, the tenant under `tenancy.tenant`, and every distinct
/// route target under `ipam.routetarget`. Route-target ids are the memberships
/// themselves, so their canonical ascending, de-duplicated order is what the
/// authorizer sees.
async fn authorize_vpn_references(
    tx: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    owner: Option<Uuid>,
    tenant: Option<Uuid>,
    import_targets: &[Uuid],
    export_targets: &[Uuid],
) -> Result<(), AppError> {
    if let Some(id) = owner {
        authorize_reference(tx, authorize, "users.owner", "owner_id", Action::Read, id).await?;
    }
    if let Some(id) = tenant {
        authorize_reference(
            tx,
            authorize,
            "tenancy.tenant",
            "tenant_id",
            Action::Read,
            id,
        )
        .await?;
    }
    let mut targets: Vec<Uuid> = import_targets
        .iter()
        .chain(export_targets)
        .copied()
        .collect();
    targets.sort_unstable();
    targets.dedup();
    for id in targets {
        authorize_reference(
            tx,
            authorize,
            "ipam.routetarget",
            "route target",
            Action::Read,
            id,
        )
        .await?;
    }
    Ok(())
}

/// The `Read` decisions of the references an update actually changes. An
/// unchanged reference keeps its row and needs no new read right; a removed
/// membership attaches nothing.
async fn authorize_changed_references(
    tx: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    original: &L2Vpn,
    candidate: &L2Vpn,
) -> Result<(), AppError> {
    if candidate.owner_id != original.owner_id {
        if let Some(id) = candidate.owner_id {
            authorize_reference(tx, authorize, "users.owner", "owner_id", Action::Read, id).await?;
        }
    }
    if candidate.tenant_id != original.tenant_id {
        if let Some(id) = candidate.tenant_id {
            authorize_reference(
                tx,
                authorize,
                "tenancy.tenant",
                "tenant_id",
                Action::Read,
                id,
            )
            .await?;
        }
    }
    let original_members: std::collections::BTreeSet<Uuid> = original
        .import_targets
        .iter()
        .chain(original.export_targets.iter())
        .copied()
        .collect();
    let mut added: Vec<Uuid> = candidate
        .import_targets
        .iter()
        .chain(candidate.export_targets.iter())
        .copied()
        .filter(|id| !original_members.contains(id))
        .collect();
    added.sort_unstable();
    added.dedup();
    for id in added {
        authorize_reference(
            tx,
            authorize,
            "ipam.routetarget",
            "route target",
            Action::Read,
            id,
        )
        .await?;
    }
    Ok(())
}

async fn check_cap(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    vpn_type: &str,
    excluding: Option<Uuid>,
    adding: bool,
) -> Result<(), AppError> {
    if is_point_to_point(vpn_type) {
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM vpn_l2vpntermination WHERE l2vpn_id=$1 AND ($2::uuid IS NULL OR id<>$2)")
            .bind(id).bind(excluding).fetch_one(&mut **tx).await.map_err(classify_sqlx_error_owned)?;
        if count + i64::from(adding) > 2 {
            return Err(AppError::Validation(
                "point-to-point L2VPNs cannot have more than two terminations".into(),
            ));
        }
    }
    Ok(())
}

async fn replace_targets(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    import: bool,
    targets: &[Uuid],
) -> Result<(), AppError> {
    let (delete, insert) = if import {
        (
            "DELETE FROM vpn_l2vpn_import_targets WHERE l2vpn_id=$1",
            "INSERT INTO vpn_l2vpn_import_targets (l2vpn_id,routetarget_id) SELECT $1, target FROM (SELECT DISTINCT unnest($2::uuid[]) AS target) targets",
        )
    } else {
        (
            "DELETE FROM vpn_l2vpn_export_targets WHERE l2vpn_id=$1",
            "INSERT INTO vpn_l2vpn_export_targets (l2vpn_id,routetarget_id) SELECT $1, target FROM (SELECT DISTINCT unnest($2::uuid[]) AS target) targets",
        )
    };
    sqlx::query(delete)
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?;
    sqlx::query(insert)
        .bind(id)
        .bind(targets)
        .execute(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?;
    Ok(())
}

async fn apply_secrets(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    inputs: Vec<ApplySecretFieldIntentInput>,
) -> Result<(), AppError> {
    SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(pool.clone())))
        .apply_intents_in_transaction(tx, inputs)
        .await?;
    Ok(())
}

impl SqlxL2VpnRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The one L2VPN detail read. `scope.row` is the caller's typed Inventory
    /// predicate, so a hidden row reads as missing instead of confirming that it
    /// exists; `scope.tenant_label` decides the tenant name of a visible row.
    pub async fn get_by_id(
        &self,
        id: Uuid,
        scope: L2VpnReadScope<'_>,
    ) -> Result<Option<L2Vpn>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("");
        push_vpn_read_select(&mut query, scope.tenant_label)?;
        query.push(" WHERE v.id=").push_bind(id);
        if let Some(predicate) = scope.row {
            query.push(" AND ");
            push_visibility_expr(&mut query, predicate, &vpn_visibility_columns());
        }
        query
            .build_query_as()
            .fetch_optional(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)
    }

    pub async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: L2VpnFilter,
        scope: L2VpnReadScope<'_>,
    ) -> Result<(Vec<L2Vpn>, i64), AppError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let mut count = QueryBuilder::new("SELECT COUNT(*) FROM vpn_l2vpn v");
        let mut count_state = WhereState::new();
        push_vpn_filters(&mut count, &mut count_state, &filter, &scope);
        let total = count
            .build_query_scalar::<i64>()
            .fetch_one(&mut *tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
        let mut query = QueryBuilder::new("");
        push_vpn_read_select(&mut query, scope.tenant_label)?;
        let mut state = WhereState::new();
        push_vpn_filters(&mut query, &mut state, &filter, &scope);
        push_order_by(
            &mut query,
            L2VPN_COLUMNS,
            filter.sort.as_ref(),
            "v.name ASC",
        );
        query
            .push(", v.id ASC LIMIT ")
            .push_bind(i64::from(clamp_limit(limit)))
            .push(" OFFSET ")
            .push_bind(i64::from(clamp_offset(offset)));
        let items = query
            .build_query_as()
            .fetch_all(&mut *tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
        tx.commit().await.map_err(classify_sqlx_error_owned)?;
        Ok((items, total))
    }

    /// The exact policy projection of one L2VPN row: the class is a registered
    /// coarse public type, so its closed projection is the `object_type`
    /// discriminator and the registry declares no additional attribute keys.
    /// The mutation adapter refuses a projection that omits a declared key, so a
    /// future typed key cannot be silently dropped here.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": L2VPN_CONTENT_TYPE })
    }

    /// The one canonical L2VPN write transaction: READ COMMITTED and the shared
    /// membership → hardware-graph → field-catalog lock order every native
    /// Inventory writer takes, before the owner advisory and the row.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which values and references the request actually
    /// changes; its labels are not part of the decision and stay unprojected.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<L2Vpn>, AppError> {
        sqlx::query_as::<_, L2Vpn>(
            "SELECT v.id,v.name,v.slug,v.type,v.status,v.identifier,v.tenant_id,\
             NULL::text AS tenant_name,v.owner_id,NULL::text AS owner_name,v.description,\
             v.comments,v.tags,v.custom_field_data AS custom_fields,v.created,v.last_updated,\
             ARRAY(SELECT routetarget_id FROM vpn_l2vpn_import_targets WHERE l2vpn_id=v.id \
                   ORDER BY routetarget_id) AS import_targets,\
             ARRAY(SELECT routetarget_id FROM vpn_l2vpn_export_targets WHERE l2vpn_id=v.id \
                   ORDER BY routetarget_id) AS export_targets \
             FROM vpn_l2vpn v WHERE v.id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)
    }

    /// The post-mutation read-back: the same projection and tenant label scope as
    /// the detail read, without the row predicate — the mutation decision is the
    /// writer's authority and is not restated or claimed here.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
        scope: &L2VpnReadScope<'_>,
    ) -> Result<L2Vpn, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        push_vpn_read_select(&mut builder, scope.tenant_label)?;
        builder.push(" WHERE v.id = ").push_bind(id);
        builder
            .build_query_as()
            .fetch_one(&mut *connection)
            .await
            .map_err(classify_sqlx_error_owned)
    }

    pub async fn create_with_secret_intents(
        &self,
        item: &L2Vpn,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<L2Vpn, AppError> {
        item.validate()?;
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        // The candidate identity is the object the request creates; the create
        // decision never depends on stored state.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                Self::projection(),
            )
            .await?;
        authorize_vpn_references(
            &mut transaction,
            authorize,
            item.owner_id,
            item.tenant_id,
            &item.import_targets,
            &item.export_targets,
        )
        .await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        sqlx::query("INSERT INTO vpn_l2vpn (id,name,slug,type,status,identifier,tenant_id,owner_id,description,comments,tags,custom_field_data,created,last_updated) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,NOW(),NOW())")
            .bind(item.id).bind(&item.name).bind(&item.slug).bind(&item.vpn_type).bind(&item.status).bind(item.identifier).bind(item.tenant_id).bind(item.owner_id).bind(&item.description).bind(&item.comments).bind(&item.tags).bind(&item.custom_fields)
            .execute(&mut *transaction).await.map_err(classify_sqlx_error_owned)?;
        replace_targets(&mut transaction, item.id, true, &item.import_targets).await?;
        replace_targets(&mut transaction, item.id, false, &item.export_targets).await?;
        apply_secrets(&self.pool, &mut transaction, inputs).await?;
        // The insert and its intent waits can outlive the first decisions; replay
        // the stored identity and every attached reference before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                Self::projection(),
            )
            .await?;
        authorize_vpn_references(
            &mut transaction,
            authorize,
            item.owner_id,
            item.tenant_id,
            &item.import_targets,
            &item.export_targets,
        )
        .await?;
        // The stored echo's label follows the authority current at commit, not
        // the preflight predicate the route resolved before this transaction.
        let withheld = VisibilityPredicate::Never;
        let label_readable =
            tenant_label_is_readable(&mut transaction, authorize, item.tenant_id).await?;
        let echo_scope = L2VpnReadScope {
            row: None,
            tenant_label: if label_readable {
                None
            } else {
                Some(&withheld)
            },
        };
        let result = Self::stored_row(&mut *transaction, item.id, &echo_scope).await?;
        transaction.commit().await?;
        Ok(result)
    }

    pub async fn update_with_secret_intents(
        &self,
        id: Uuid,
        changes: &L2VpnChanges,
        custom_fields: Option<serde_json::Value>,
        merge: &dyn L2VpnCustomFieldMerge,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<L2Vpn>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The canonical secret-field contract takes the consumer's owner-scope
        // advisory lock before the consumer row; the intent batch lock later
        // re-enters the same transaction-scoped locks.
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .lock_field_owners_in_transaction(
                &mut transaction,
                &[(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE, id)],
            )
            .await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before any
        // stored-state-dependent guard or validation error.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        let mut candidate = original.clone();
        changes.apply(&mut candidate);
        candidate.validate()?;
        check_cap(&mut transaction, id, &candidate.vpn_type, None, false).await?;
        // Only a reference the payload actually changes is newly attached; an
        // unchanged reference keeps its row and needs no new read right.
        authorize_changed_references(&mut transaction, authorize, &original, &candidate).await?;
        let mut inputs = Vec::new();
        if let Some(incoming) = custom_fields {
            // The merge of the payload into the locked document, with required
            // completeness, defaults, explicit clears and secret routing, stays
            // the custom-field owner's. The row lock and the field-catalog share
            // lock are already held, so no stale-base re-check is needed.
            let merged = merge.merge(id, &original.custom_fields, incoming).await?;
            inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(
                merged.secret_intents,
            )?;
            if !inputs.is_empty() {
                lock_field_intent_batch(&mut transaction, &inputs).await?;
            }
            candidate.custom_fields = merged.custom_fields;
        }
        sqlx::query("UPDATE vpn_l2vpn SET name=$2,slug=$3,type=$4,status=$5,identifier=$6,tenant_id=$7,owner_id=$8,description=$9,comments=$10,tags=$11,custom_field_data=$12,last_updated=NOW() WHERE id=$1")
            .bind(id).bind(&candidate.name).bind(&candidate.slug).bind(&candidate.vpn_type).bind(&candidate.status).bind(candidate.identifier).bind(candidate.tenant_id).bind(candidate.owner_id).bind(&candidate.description).bind(&candidate.comments).bind(&candidate.tags).bind(&candidate.custom_fields)
            .execute(&mut *transaction).await.map_err(classify_sqlx_error_owned)?;
        if let Some(targets) = &changes.import_targets {
            replace_targets(&mut transaction, id, true, targets).await?;
        }
        if let Some(targets) = &changes.export_targets {
            replace_targets(&mut transaction, id, false, targets).await?;
        }
        apply_secrets(&self.pool, &mut transaction, inputs).await?;
        // Replay immediately before commit; the write may have waited on a row
        // lock, a trigger or the unique index.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        authorize_changed_references(&mut transaction, authorize, &original, &candidate).await?;
        // The unchanged Tenant is not a mutation prerequisite, but its label in
        // the stored echo is a `Read` and must use the authority current at
        // commit: a revoke that landed while the writer waited withholds it.
        let withheld = VisibilityPredicate::Never;
        let label_readable =
            tenant_label_is_readable(&mut transaction, authorize, candidate.tenant_id).await?;
        let echo_scope = L2VpnReadScope {
            row: None,
            tenant_label: if label_readable {
                None
            } else {
                Some(&withheld)
            },
        };
        let result = Self::stored_row(&mut *transaction, id, &echo_scope).await?;
        transaction.commit().await?;
        Ok(Some(result))
    }

    pub async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        if super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "vpn_l2vpn",
            id,
        )
        .await?
            == 0
        {
            return Err(AppError::NotFound("L2VPN not found".into()));
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl SqlxL2VpnTerminationRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn hydrate(&self, rows: Vec<TerminationRow>) -> Result<Vec<L2VpnTermination>, AppError> {
        let pairs: Vec<_> = rows
            .iter()
            .map(|r| (r.assigned_object_type_id, r.assigned_object_id))
            .collect();
        let refs = SqlxObjectRefResolver::new(self.pool.clone())
            .resolve(&pairs)
            .await?;
        rows.into_iter()
            .map(|row| {
                let assigned_object = refs
                    .get(&(row.assigned_object_type_id, row.assigned_object_id))
                    .cloned()
                    .ok_or_else(|| {
                        AppError::Database(
                            "L2VPN termination has an unregistered endpoint type".into(),
                        )
                    })?;
                Ok(L2VpnTermination {
                    id: row.id,
                    l2vpn_id: row.l2vpn_id,
                    l2vpn_name: Some(row.l2vpn_name),
                    assigned_object,
                    tags: row.tags,
                    custom_fields: row.custom_fields,
                    created: row.created,
                    last_updated: row.last_updated,
                })
            })
            .collect()
    }

    /// Hydrate the scoped read rows: the persisted type token and id come from the
    /// canonical reference resolver, while every label is the one the SQL
    /// projection already decided under its own class and host scopes. The empty
    /// visibility map withholds the resolver's own labels instead of adding a
    /// second, unscoped label read.
    async fn hydrate_read(
        &self,
        rows: Vec<TerminationReadRow>,
    ) -> Result<Vec<L2VpnTermination>, AppError> {
        let pairs: Vec<_> = rows
            .iter()
            .map(|r| (r.assigned_object_type_id, r.assigned_object_id))
            .collect();
        let refs = SqlxObjectRefResolver::new(self.pool.clone())
            .resolve_visible(&pairs, &std::collections::HashMap::new())
            .await?;
        rows.into_iter()
            .map(|row| {
                let mut assigned_object = refs
                    .get(&(row.assigned_object_type_id, row.assigned_object_id))
                    .cloned()
                    .ok_or_else(|| {
                        AppError::Database(
                            "L2VPN termination has an unregistered endpoint type".into(),
                        )
                    })?;
                assigned_object.label = row.assigned_label;
                Ok(L2VpnTermination {
                    id: row.id,
                    l2vpn_id: row.l2vpn_id,
                    l2vpn_name: row.l2vpn_name,
                    assigned_object,
                    tags: row.tags,
                    custom_fields: row.custom_fields,
                    created: row.created,
                    last_updated: row.last_updated,
                })
            })
            .collect()
    }

    /// The one termination detail read. `scope.visibility` is the caller's typed
    /// Inventory row predicate, so a hidden row reads as missing; both labels are
    /// projected under their own scopes.
    pub async fn get_by_id(
        &self,
        id: Uuid,
        scope: &L2VpnTerminationReadScope<'_>,
    ) -> Result<Option<L2VpnTermination>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("");
        push_termination_read_select(&mut query, scope)?;
        query.push(" WHERE r.id = ").push_bind(id);
        if let Some(predicate) = scope.visibility {
            query.push(" AND ");
            push_termination_row_visibility(&mut query, predicate)?;
        }
        let rows = query
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(self.hydrate_read(rows).await?.pop())
    }

    pub async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: L2VpnTerminationFilter,
        scope: &L2VpnTerminationReadScope<'_>,
    ) -> Result<(Vec<L2VpnTermination>, i64), AppError> {
        if filter.assigned_object_type.iter().any(|token| {
            !crate::inventory::domain::vpn::l2vpn_termination::ENDPOINT_TYPES
                .contains(&token.as_str())
        }) {
            return Err(AppError::Validation(
                "unsupported assigned_object_type filter".into(),
            ));
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        // The total counts the candidate set the page is drawn from, including the
        // label-aware search: a hidden label can neither be counted nor matched.
        let mut count = QueryBuilder::new("SELECT COUNT(*) FROM (");
        push_termination_candidates(&mut count, &filter, scope)?;
        count.push(") q");
        push_termination_search(&mut count, filter.search.as_deref());
        let total = count
            .build_query_scalar::<i64>()
            .fetch_one(&mut *tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
        let mut query = QueryBuilder::new("SELECT q.* FROM (");
        push_termination_candidates(&mut query, &filter, scope)?;
        query.push(") q");
        push_termination_search(&mut query, filter.search.as_deref());
        push_order_by(
            &mut query,
            L2VPN_TERMINATION_COLUMNS,
            filter.sort.as_ref(),
            "q.l2vpn_name ASC",
        );
        query
            .push(", q.id ASC LIMIT ")
            .push_bind(i64::from(clamp_limit(limit)))
            .push(" OFFSET ")
            .push_bind(i64::from(clamp_offset(offset)));
        let rows = query
            .build_query_as()
            .fetch_all(&mut *tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
        tx.commit().await.map_err(classify_sqlx_error_owned)?;
        Ok((self.hydrate_read(rows).await?, total))
    }

    /// The exact policy projection of one termination: a registered coarse public
    /// type, so its closed projection is the `object_type` discriminator.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": L2VPN_TERMINATION_CONTENT_TYPE })
    }

    /// The one canonical termination write transaction: READ COMMITTED and the
    /// shared membership → hardware-graph → field-catalog lock order.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// Lock the persisted row the payload replaces; its labels stay unprojected.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<TerminationRow>, AppError> {
        sqlx::query_as::<_, TerminationRow>(concat!(
            term_select!(),
            " WHERE r.id=$1 FOR UPDATE OF r"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)
    }

    /// Authorize one endpoint reference for `Read` on its persisted identity and,
    /// for a host-carrying endpoint, its real host's Inventory read plus the
    /// connection-target ceiling.
    ///
    /// A `dcim.interface` needs the Device only when it really carries one; a
    /// `virtualization.vminterface` always carries its VirtualMachine (NOT NULL in
    /// the schema) and never borrows a Device; an `ipam.vlan` has no host. The
    /// endpoint type is the row's own, never a guessed id space. Returns the
    /// endpoint's content-type id.
    async fn authorize_endpoint(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        endpoint: &ObjectRefInput,
    ) -> Result<Uuid, AppError> {
        validate_endpoint(endpoint)?;
        let row = authorize_reference(
            transaction,
            authorize,
            &endpoint.object_type,
            "assigned_object_id",
            Action::Read,
            endpoint.object_id,
        )
        .await?;
        let token = endpoint.object_type.as_str();
        if token == L2VPN_TERMINATION_INTERFACE_CONTENT_TYPE {
            if let Some(device_id) = row["device_id"]
                .as_str()
                .and_then(|raw| Uuid::parse_str(raw).ok())
            {
                authorize_reference(
                    transaction,
                    authorize,
                    L2VPN_TERMINATION_INTERFACE_HOST_CONTENT_TYPE,
                    "interface device",
                    Action::Read,
                    device_id,
                )
                .await?;
                authorize
                    .authorize_connection_target(
                        transaction.as_mut(),
                        Action::Read,
                        DataflowEndpoint {
                            object_type: EndpointType::Device,
                            object_id: device_id,
                        },
                    )
                    .await?;
            }
        } else if token == L2VPN_TERMINATION_VMINTERFACE_CONTENT_TYPE {
            let virtual_machine_id = row["virtual_machine_id"]
                .as_str()
                .and_then(|raw| Uuid::parse_str(raw).ok())
                .ok_or_else(|| {
                    AppError::Validation("virtualization.vminterface has no VirtualMachine".into())
                })?;
            authorize_reference(
                transaction,
                authorize,
                L2VPN_TERMINATION_VMINTERFACE_HOST_CONTENT_TYPE,
                "vminterface virtual machine",
                Action::Read,
                virtual_machine_id,
            )
            .await?;
            authorize
                .authorize_connection_target(
                    transaction.as_mut(),
                    Action::Read,
                    DataflowEndpoint {
                        object_type: EndpointType::VirtualMachine,
                        object_id: virtual_machine_id,
                    },
                )
                .await?;
        }
        let def = content_type::by_token(&endpoint.object_type)
            .ok_or_else(|| AppError::Validation("unregistered endpoint type".into()))?;
        lookup_content_type_id_tx(transaction, def.app_label, def.model)
            .await?
            .ok_or_else(|| AppError::Validation("endpoint content type is not registered".into()))
    }

    /// The current labels of one stored termination on the writer's own
    /// connection, taken after the final replay: the parent L2VPN name and the
    /// endpoint label under that endpoint's own class read (plus its real host's
    /// Inventory read and connection-target ceiling). Only a refusal withholds a
    /// label, an absent row is an absent label, and other failures propagate.
    async fn stored_labels(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        row: &TerminationRow,
    ) -> Result<(Option<String>, Option<String>), AppError> {
        let l2vpn_name = current_reference_read(
            transaction.as_mut(),
            authorize,
            L2VPN_TERMINATION_PARENT_CONTENT_TYPE,
            row.l2vpn_id,
        )
        .await?
        .and_then(|reference| reference["name"].as_str().map(str::to_owned));
        let Some((app_label, model)) =
            Self::endpoint_token(&mut *transaction, row.assigned_object_type_id).await?
        else {
            return Ok((l2vpn_name, None));
        };
        let token = format!("{app_label}.{model}");
        let Some(endpoint) = current_reference_read(
            transaction.as_mut(),
            authorize,
            &token,
            row.assigned_object_id,
        )
        .await?
        else {
            return Ok((l2vpn_name, None));
        };
        if token == L2VPN_TERMINATION_INTERFACE_CONTENT_TYPE {
            if let Some(device_id) = endpoint["device_id"]
                .as_str()
                .and_then(|raw| Uuid::parse_str(raw).ok())
            {
                if current_reference_read(
                    transaction.as_mut(),
                    authorize,
                    L2VPN_TERMINATION_INTERFACE_HOST_CONTENT_TYPE,
                    device_id,
                )
                .await?
                .is_none()
                {
                    return Ok((l2vpn_name, None));
                }
                match authorize
                    .authorize_connection_target(
                        transaction.as_mut(),
                        Action::Read,
                        DataflowEndpoint {
                            object_type: EndpointType::Device,
                            object_id: device_id,
                        },
                    )
                    .await
                {
                    Ok(()) => {}
                    Err(AppError::Forbidden(_)) => return Ok((l2vpn_name, None)),
                    Err(error) => return Err(error),
                }
            }
        } else if token == L2VPN_TERMINATION_VMINTERFACE_CONTENT_TYPE {
            let Some(virtual_machine_id) = endpoint["virtual_machine_id"]
                .as_str()
                .and_then(|raw| Uuid::parse_str(raw).ok())
            else {
                return Ok((l2vpn_name, None));
            };
            if current_reference_read(
                transaction.as_mut(),
                authorize,
                L2VPN_TERMINATION_VMINTERFACE_HOST_CONTENT_TYPE,
                virtual_machine_id,
            )
            .await?
            .is_none()
            {
                return Ok((l2vpn_name, None));
            }
            match authorize
                .authorize_connection_target(
                    transaction.as_mut(),
                    Action::Read,
                    DataflowEndpoint {
                        object_type: EndpointType::VirtualMachine,
                        object_id: virtual_machine_id,
                    },
                )
                .await
            {
                Ok(()) => {}
                Err(AppError::Forbidden(_)) => return Ok((l2vpn_name, None)),
                Err(error) => return Err(error),
            }
        } else if token != L2VPN_TERMINATION_VLAN_CONTENT_TYPE {
            return Ok((l2vpn_name, None));
        }
        Ok((l2vpn_name, endpoint["name"].as_str().map(str::to_owned)))
    }

    async fn endpoint_token(
        connection: &mut PgConnection,
        type_id: Uuid,
    ) -> Result<Option<(String, String)>, AppError> {
        Ok(sqlx::query_as::<_, (String, String)>(
            "SELECT app_label, model FROM inventory_content_type WHERE id = $1",
        )
        .bind(type_id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?)
    }

    /// The post-mutation read-back: the stored row plus the current label
    /// decisions above, read on the writer's own transaction.
    async fn stored_echo(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<L2VpnTermination, AppError> {
        let row = sqlx::query_as::<_, TerminationRow>(concat!(term_select!(), " WHERE r.id=$1"))
            .bind(id)
            .fetch_one(&mut **transaction)
            .await
            .map_err(classify_sqlx_error_owned)?;
        let (l2vpn_name, endpoint_label) =
            Self::stored_labels(transaction, authorize, &row).await?;
        let object_type = Self::endpoint_token(&mut *transaction, row.assigned_object_type_id)
            .await?
            .map(|(app_label, model)| format!("{app_label}.{model}"))
            .unwrap_or_default();
        Ok(L2VpnTermination {
            id: row.id,
            l2vpn_id: row.l2vpn_id,
            l2vpn_name,
            assigned_object: ObjectRef {
                object_type,
                object_id: row.assigned_object_id,
                label: endpoint_label,
            },
            tags: row.tags,
            custom_fields: row.custom_fields,
            created: row.created,
            last_updated: row.last_updated,
        })
    }

    pub async fn create_with_secret_intents(
        &self,
        item: &NewL2VpnTermination,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<L2VpnTermination, AppError> {
        let NewL2VpnTermination {
            id,
            l2vpn_id,
            assigned_object: endpoint,
            tags,
            custom_fields,
        } = item;
        let (id, l2vpn_id) = (*id, *l2vpn_id);
        validate_endpoint(endpoint)?;
        if !custom_fields.is_object() {
            return Err(AppError::Validation(
                "custom_fields must be an object".into(),
            ));
        }
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        // The candidate identity is the object the request creates; the create
        // decision precedes every reference read.
        authorize
            .authorize(transaction.as_mut(), Action::Create, id, Self::projection())
            .await?;
        let parent = authorize_reference(
            &mut transaction,
            authorize,
            L2VPN_TERMINATION_PARENT_CONTENT_TYPE,
            "l2vpn_id",
            Action::Read,
            l2vpn_id,
        )
        .await?;
        check_cap(
            &mut transaction,
            l2vpn_id,
            parent["type"]
                .as_str()
                .ok_or_else(|| AppError::Database("L2VPN type is missing".into()))?,
            None,
            true,
        )
        .await?;
        let type_id = Self::authorize_endpoint(&mut transaction, authorize, endpoint).await?;
        check_endpoint_unique(&mut transaction, type_id, endpoint.object_id, id).await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        sqlx::query("INSERT INTO vpn_l2vpntermination (id,l2vpn_id,assigned_object_type_id,assigned_object_id,tags,custom_field_data,created,last_updated) VALUES ($1,$2,$3,$4,$5,$6,NOW(),NOW())")
            .bind(id).bind(l2vpn_id).bind(type_id).bind(endpoint.object_id).bind(tags).bind(custom_fields).execute(&mut *transaction).await.map_err(classify_sqlx_error_owned)?;
        apply_secrets(&self.pool, &mut transaction, inputs).await?;
        // The insert and its intent waits can outlive the first decisions; replay
        // the stored identity, the parent and the endpoint chain before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Create, id, Self::projection())
            .await?;
        let parent = authorize_reference(
            &mut transaction,
            authorize,
            L2VPN_TERMINATION_PARENT_CONTENT_TYPE,
            "l2vpn_id",
            Action::Read,
            l2vpn_id,
        )
        .await?;
        // This row now exists, so the replay counts the other terminations and
        // adds this one instead of counting it twice.
        check_cap(
            &mut transaction,
            l2vpn_id,
            parent["type"]
                .as_str()
                .ok_or_else(|| AppError::Database("L2VPN type is missing".into()))?,
            Some(id),
            true,
        )
        .await?;
        Self::authorize_endpoint(&mut transaction, authorize, endpoint).await?;
        let result = Self::stored_echo(&mut transaction, id, authorize).await?;
        transaction.commit().await?;
        Ok(result)
    }

    pub async fn update_with_secret_intents(
        &self,
        id: Uuid,
        changes: &L2VpnTerminationChanges,
        custom_fields: Option<serde_json::Value>,
        merge: &dyn L2VpnCustomFieldMerge,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<L2VpnTermination>, AppError> {
        if let Some(endpoint) = &changes.assigned_object {
            validate_endpoint(endpoint)?;
        }
        if custom_fields
            .as_ref()
            .is_some_and(|value| !value.is_object())
        {
            return Err(AppError::Validation(
                "custom_fields must be an object".into(),
            ));
        }
        let mut transaction = self.begin_mutation().await?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .lock_field_owners_in_transaction(
                &mut transaction,
                &[(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE, id)],
            )
            .await?;
        let Some(mut candidate) = Self::locked_original(&mut *transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before any
        // stored-state-dependent guard or validation error.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        let original_token =
            Self::endpoint_token(&mut *transaction, candidate.assigned_object_type_id).await?;
        let original_token =
            original_token.map(|(app_label, model)| format!("{app_label}.{model}"));
        let parent_changed = changes
            .l2vpn_id
            .is_some_and(|value| value != candidate.l2vpn_id);
        let endpoint_changed = changes.assigned_object.as_ref().is_some_and(|endpoint| {
            endpoint.object_id != candidate.assigned_object_id
                || Some(endpoint.object_type.as_str()) != original_token.as_deref()
        });
        if let Some(parent_id) = changes.l2vpn_id {
            candidate.l2vpn_id = parent_id;
        }
        // Only a reference the payload actually changes is newly attached; an
        // unchanged endpoint keeps its row and needs no new read right.
        if let Some(endpoint) = changes
            .assigned_object
            .as_ref()
            .filter(|_| endpoint_changed)
        {
            let type_id = Self::authorize_endpoint(&mut transaction, authorize, endpoint).await?;
            candidate.assigned_object_id = endpoint.object_id;
            candidate.assigned_object_type_id = type_id;
            check_endpoint_unique(
                &mut transaction,
                candidate.assigned_object_type_id,
                candidate.assigned_object_id,
                id,
            )
            .await?;
        }
        if parent_changed {
            let parent = authorize_reference(
                &mut transaction,
                authorize,
                L2VPN_TERMINATION_PARENT_CONTENT_TYPE,
                "l2vpn_id",
                Action::Read,
                candidate.l2vpn_id,
            )
            .await?;
            check_cap(
                &mut transaction,
                candidate.l2vpn_id,
                parent["type"]
                    .as_str()
                    .ok_or_else(|| AppError::Database("L2VPN type is missing".into()))?,
                Some(id),
                true,
            )
            .await?;
        }
        if let Some(tags) = &changes.tags {
            candidate.tags = tags.clone();
        }
        let stored_custom_fields = candidate.custom_fields.clone();
        let mut inputs = Vec::new();
        if let Some(incoming) = custom_fields {
            // The merge against the LOCKED document, with required completeness,
            // defaults, explicit clears and secret routing, stays the custom-field
            // owner's. The row lock and the field-catalog share lock are held.
            let merged = merge.merge(id, &stored_custom_fields, incoming).await?;
            inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(
                merged.secret_intents,
            )?;
            if !inputs.is_empty() {
                lock_field_intent_batch(&mut transaction, &inputs).await?;
            }
            candidate.custom_fields = merged.custom_fields;
        }
        sqlx::query("UPDATE vpn_l2vpntermination SET l2vpn_id=$2,assigned_object_type_id=$3,assigned_object_id=$4,tags=$5,custom_field_data=$6,last_updated=NOW() WHERE id=$1")
            .bind(id).bind(candidate.l2vpn_id).bind(candidate.assigned_object_type_id).bind(candidate.assigned_object_id).bind(&candidate.tags).bind(&candidate.custom_fields).execute(&mut *transaction).await.map_err(classify_sqlx_error_owned)?;
        apply_secrets(&self.pool, &mut transaction, inputs).await?;
        // Replay the object and only the references this payload changed.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        if parent_changed {
            authorize_reference(
                &mut transaction,
                authorize,
                L2VPN_TERMINATION_PARENT_CONTENT_TYPE,
                "l2vpn_id",
                Action::Read,
                candidate.l2vpn_id,
            )
            .await?;
        }
        if endpoint_changed {
            let endpoint = ObjectRefInput {
                object_type: Self::endpoint_token(
                    &mut *transaction,
                    candidate.assigned_object_type_id,
                )
                .await?
                .map(|(app_label, model)| format!("{app_label}.{model}"))
                .unwrap_or_default(),
                object_id: candidate.assigned_object_id,
            };
            Self::authorize_endpoint(&mut transaction, authorize, &endpoint).await?;
        }
        let result = Self::stored_echo(&mut transaction, id, authorize).await?;
        transaction.commit().await?;
        Ok(Some(result))
    }

    pub async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        if super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "vpn_l2vpntermination",
            id,
        )
        .await?
            == 0
        {
            return Err(AppError::NotFound("L2VPN termination not found".into()));
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

async fn check_endpoint_unique(
    tx: &mut Transaction<'_, Postgres>,
    type_id: Uuid,
    object_id: Uuid,
    excluding: Uuid,
) -> Result<(), AppError> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM vpn_l2vpntermination WHERE assigned_object_type_id=$1 AND assigned_object_id=$2 AND id<>$3)")
        .bind(type_id).bind(object_id).bind(excluding).fetch_one(&mut **tx).await.map_err(classify_sqlx_error_owned)?;
    if exists {
        return Err(AppError::Conflict(
            "endpoint is already assigned to an L2VPN termination".into(),
        ));
    }
    Ok(())
}
