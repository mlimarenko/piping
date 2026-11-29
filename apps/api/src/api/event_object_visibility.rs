//! Event history and native dispatch require Inventory Read on the event image
//! and on the current row if it still exists. For Device and VM, also apply the
//! connection-target predicate used by inventory detail. Historical host region
//! is not recorded, so a region-dependent predicate cannot authorize the event.
//! Unsupported types or incomplete projections cannot establish access.

use std::collections::{BTreeSet, HashMap};

use serde_json::Value;
use uuid::Uuid;

use crate::api::access_control_helpers::build_access_control_service;
use crate::api::connection_target_visibility::{
    InventoryReadPolicyContext, InventoryReadVisibility, inventory_row_facets,
    resolve_inventory_connection_target_visibility, resolve_inventory_read_context,
};
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{
    Facet, Policy, Principal, ResourceType, RowFacets, VisibilityPredicate,
    compile_connection_target_visibility,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::application::connection_target_authorization::resolve_typed_connection_target_authorization_facets;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::domain::native::dataflow::{
    DataflowEndpoint, EndpointType,
};
use piping_inventory_domain::shared::request_context::RequestContext;

/// The concrete loader and projection normalisation of one supported type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum EventObjectKind {
    Device,
    VirtualMachine,
    Site,
    Prefix,
    IpAddress,
    Rack,
    Circuit,
    Vlan,
    Asn,
    Interface,
}

/// One event source object type and the row facets the route projection
/// enforces for it. The second tuple element is the canonical table column the
/// typed preimage/postchange projection carries verbatim.
struct SupportedEventObject {
    token: &'static str,
    kind: EventObjectKind,
    facets: &'static [(Facet, &'static str)],
}

/// The event-source registry: exactly the trigger tables of
/// `0061_object_history_and_journal`, with the facets their canonical inventory
/// route enforces. Extending the trigger allowlist requires extending this list
/// in the same change; an unlisted type is denied by [`EventObjectVisibility`].
const SUPPORTED_EVENT_OBJECTS: &[SupportedEventObject] = &[
    SupportedEventObject {
        token: "dcim.device",
        kind: EventObjectKind::Device,
        facets: &[
            (Facet::SiteId, "site_id"),
            (Facet::RoleId, "role_id"),
            (Facet::TenantId, "tenant_id"),
            (Facet::Status, "status"),
            (Facet::PlatformId, "platform_id"),
            (Facet::ClusterId, "cluster_id"),
        ],
    },
    SupportedEventObject {
        token: "virtualization.virtualmachine",
        kind: EventObjectKind::VirtualMachine,
        facets: &[
            (Facet::SiteId, "site_id"),
            (Facet::RoleId, "role_id"),
            (Facet::TenantId, "tenant_id"),
            (Facet::Status, "status"),
            (Facet::PlatformId, "platform_id"),
            (Facet::ClusterId, "cluster_id"),
        ],
    },
    SupportedEventObject {
        token: "dcim.site",
        kind: EventObjectKind::Site,
        facets: &[
            (Facet::RegionId, "region_id"),
            (Facet::TenantId, "tenant_id"),
            (Facet::Status, "status"),
        ],
    },
    SupportedEventObject {
        token: "ipam.prefix",
        kind: EventObjectKind::Prefix,
        facets: &[(Facet::TenantId, "tenant_id"), (Facet::Status, "status")],
    },
    SupportedEventObject {
        token: "ipam.ipaddress",
        kind: EventObjectKind::IpAddress,
        facets: &[(Facet::TenantId, "tenant_id"), (Facet::Status, "status")],
    },
    SupportedEventObject {
        token: "dcim.rack",
        kind: EventObjectKind::Rack,
        facets: &[],
    },
    SupportedEventObject {
        token: "circuits.circuit",
        kind: EventObjectKind::Circuit,
        facets: &[],
    },
    SupportedEventObject {
        token: "ipam.vlan",
        kind: EventObjectKind::Vlan,
        facets: &[],
    },
    SupportedEventObject {
        token: "ipam.asn",
        kind: EventObjectKind::Asn,
        facets: &[],
    },
    SupportedEventObject {
        token: "dcim.interface",
        kind: EventObjectKind::Interface,
        facets: &[],
    },
];

fn supported_event_object(object_type: &str) -> Option<&'static SupportedEventObject> {
    SUPPORTED_EVENT_OBJECTS
        .iter()
        .find(|object| object.token == object_type)
}

/// Whether this gate can evaluate every attribute the type's canonical row
/// projection declares. A declared key that is not one of the entry's facets
/// would compile to an `InventoryAttributeEq` leaf this helper cannot supply,
/// and under a deny negation that leaf would widen access. Such a type is not
/// supported: its events are denied rather than guessed.
fn has_complete_facet_projection(object: &SupportedEventObject) -> bool {
    let Some(declared) = content_type::inventory_type_attribute_keys(object.token) else {
        return false;
    };
    declared.iter().all(|key| {
        object
            .facets
            .iter()
            .any(|(facet, _)| Facet::from_attribute_key(*key) == Some(*facet))
    })
}

/// The resolved row-visibility decision for one subject, reused across a page of
/// events. Construct with [`Self::for_request`] (REST inspection, including the
/// token-scope ceiling) or [`Self::for_principal`] (a rule author or a worker's
/// active playbook/source service principal).
pub struct EventObjectVisibility {
    read: InventoryReadPolicyContext,
    host: VisibilityPredicate,
    compiled: HashMap<&'static str, VisibilityPredicate>,
}

pub(crate) struct EventSourceImages {
    object: &'static SupportedEventObject,
    object_id: Uuid,
    event: RowFacets,
    current: Option<RowFacets>,
}

impl EventSourceImages {
    fn from_projection(
        object_type: &str,
        object_id: Uuid,
        action: &str,
        projection: Option<&Value>,
    ) -> Option<Self> {
        let object = supported_event_object(object_type).filter(|object| {
            has_complete_facet_projection(*object) && EventObjectVisibility::supports_action(action)
        })?;
        Some(Self {
            object,
            object_id,
            event: projected_row(object, object_id, projection?)?,
            current: None,
        })
    }

    async fn load_current(
        &mut self,
        connection: &mut sqlx::PgConnection,
        lock_row: bool,
    ) -> Result<bool, AppError> {
        match current_row_facets(connection, self.object, self.object_id, lock_row).await? {
            Some(None) => Ok(false),
            Some(Some(current)) => {
                self.current = Some(current);
                Ok(true)
            }
            None => Ok(true),
        }
    }

    pub(crate) async fn lock(
        connection: &mut sqlx::PgConnection,
        object_type: &str,
        object_id: Uuid,
        action: &str,
        projection: Option<&Value>,
    ) -> Result<Option<Self>, AppError> {
        let Some(mut source) = Self::from_projection(object_type, object_id, action, projection)
        else {
            return Ok(None);
        };
        Ok(source
            .load_current(connection, true)
            .await?
            .then_some(source))
    }
}

impl EventObjectVisibility {
    /// Visibility for one authenticated request, using the same resolved
    /// policies, request condition context and `Read × Inventory` token ceiling
    /// as the inventory reads.
    pub async fn for_request(state: &AppState, request: &RequestContext) -> Result<Self, AppError> {
        Ok(Self {
            read: resolve_inventory_read_context(state, request).await?,
            host: resolve_inventory_connection_target_visibility(state, request)
                .await?
                .into_filter()
                .unwrap_or(VisibilityPredicate::Always),
            compiled: HashMap::new(),
        })
    }

    /// Visibility for an already-resolved principal. The principal must come
    /// from the canonical authority/loader that proved it active; this helper
    /// does not mint identity from an id. Time windows use the current time;
    /// request-IP conditions cannot match.
    pub async fn for_principal(state: &AppState, principal: &Principal) -> Result<Self, AppError> {
        let service = build_access_control_service(state);
        let policies = service.resolve_policies_for_principal(principal).await?;
        let inventory_context =
            service.constraint_context_for_principal(principal, ResourceType::Inventory, None)?;
        let host_context = service.constraint_context_for_principal(
            principal,
            ResourceType::ConnectionTarget,
            None,
        )?;
        Ok(Self::for_resolved_principal(
            policies,
            inventory_context,
            host_context,
        ))
    }

    pub(crate) fn for_resolved_principal(
        policies: Vec<Policy>,
        inventory_context: Value,
        host_context: Value,
    ) -> Self {
        let host = compile_connection_target_visibility(&policies, &host_context);
        Self {
            read: InventoryReadPolicyContext::for_resolved_principal(policies, inventory_context),
            host,
            compiled: HashMap::new(),
        }
    }

    pub(crate) fn has_read_grant(&self) -> bool {
        self.read.has_grant()
    }

    /// Whether this gate can decide events for `object_type` at all. Activation
    /// must reject an unsupported selector instead of storing a rule that can
    /// never match. A listed type whose registry projection declares an
    /// attribute key this gate does not evaluate is reported unsupported.
    pub fn supports(object_type: &str) -> bool {
        supported_event_object(object_type).is_some_and(has_complete_facet_projection)
    }

    /// Whether the event action is one the outbox can emit and this gate can
    /// evaluate. `delete` is supported because the trigger stores the typed
    /// preimage; a specific delete event is still denied when its stored
    /// projection is absent or cannot prove the declared facets.
    pub fn supports_action(action: &str) -> bool {
        matches!(action, "create" | "update" | "delete")
    }

    /// Whether the subject may inspect one event about `(object_type, object_id)`.
    ///
    /// `projection` is the event's trusted typed row projection: the trigger's
    /// postchange image for `create`/`update` or prechange image for `delete`.
    /// It is validated and never used to supply the object id or the type.
    /// `false` means hidden: the caller must not count, paginate into, or render
    /// the event's payload.
    pub async fn allows(
        &mut self,
        state: &AppState,
        object_type: &str,
        object_id: Uuid,
        action: &str,
        projection: Option<&Value>,
    ) -> Result<bool, AppError> {
        let Some(mut source) =
            EventSourceImages::from_projection(object_type, object_id, action, projection)
        else {
            return Ok(false);
        };
        if !self.allows_image(source.object, &source.event, true)? {
            return Ok(false);
        }
        let mut connection = state.db_pool.acquire().await?;
        if !source.load_current(&mut connection, false).await? {
            return Ok(false);
        }
        self.allows_current(&source)
    }

    /// Whether the subject may read the current typed object.
    ///
    /// Hosts use the current inventory projection, including their site's
    /// region. The historical event path cannot infer a region from today's site.
    pub async fn allows_current_object(
        &mut self,
        state: &AppState,
        object_type: &str,
        object_id: Uuid,
    ) -> Result<bool, AppError> {
        let Some(object) = supported_event_object(object_type)
            .filter(|object| has_complete_facet_projection(*object))
        else {
            return Ok(false);
        };
        let mut connection = state.db_pool.acquire().await?;
        let host_type = match object.kind {
            EventObjectKind::Device => Some(EndpointType::Device),
            EventObjectKind::VirtualMachine => Some(EndpointType::VirtualMachine),
            _ => None,
        };
        let row = if let Some(object_type) = host_type {
            let host = DataflowEndpoint {
                object_type,
                object_id,
            };
            let facets = resolve_typed_connection_target_authorization_facets(
                &mut connection,
                &BTreeSet::from([host.clone()]),
            )
            .await?;
            let Some(facets) = facets.get(&host) else {
                return Ok(false);
            };
            inventory_row_facets(object_id, object.token, facets)
        } else {
            let Some(Some(row)) =
                current_row_facets(&mut connection, object, object_id, false).await?
            else {
                return Ok(false);
            };
            row
        };
        self.allows_image(object, &row, false)
    }

    pub(crate) fn allows_locked_source(
        &mut self,
        source: &EventSourceImages,
    ) -> Result<bool, AppError> {
        Ok(
            self.allows_image(source.object, &source.event, true)?
                && self.allows_current(source)?,
        )
    }

    fn allows_current(&mut self, source: &EventSourceImages) -> Result<bool, AppError> {
        match &source.current {
            Some(row) => self.allows_image(source.object, row, false),
            None => Ok(true),
        }
    }

    fn allows_image(
        &mut self,
        object: &'static SupportedEventObject,
        row: &RowFacets,
        historical: bool,
    ) -> Result<bool, AppError> {
        Ok(self.predicate(object)?.matches(row)
            && (!is_host(object)
                || (!(historical && uses_region(&self.host)) && self.host.matches(row))))
    }

    fn predicate(
        &mut self,
        object: &'static SupportedEventObject,
    ) -> Result<VisibilityPredicate, AppError> {
        if let Some(predicate) = self.compiled.get(object.token) {
            return Ok(predicate.clone());
        }
        let declared =
            content_type::inventory_type_attribute_keys(object.token).unwrap_or_default();
        let facets: Vec<Facet> = object
            .facets
            .iter()
            .filter(|(facet, _)| {
                declared
                    .iter()
                    .any(|key| Facet::from_attribute_key(key) == Some(*facet))
            })
            .map(|(facet, _)| *facet)
            .collect();
        let predicate = match self.read.compile(object.token, &facets)? {
            InventoryReadVisibility::NoGrant => VisibilityPredicate::Never,
            InventoryReadVisibility::Filtered(predicate) => predicate,
        };
        self.compiled.insert(object.token, predicate.clone());
        Ok(predicate)
    }
}

fn coarse_row(object: &SupportedEventObject, object_id: Uuid) -> RowFacets {
    RowFacets {
        id: object_id.to_string(),
        object_type: Some(object.token.to_owned()),
        ..RowFacets::default()
    }
}

fn is_host(object: &SupportedEventObject) -> bool {
    matches!(
        object.kind,
        EventObjectKind::Device | EventObjectKind::VirtualMachine
    )
}

fn uses_region(predicate: &VisibilityPredicate) -> bool {
    match predicate {
        VisibilityPredicate::Eq {
            facet: Facet::RegionId,
            ..
        }
        | VisibilityPredicate::IsNull {
            facet: Facet::RegionId,
        } => true,
        VisibilityPredicate::And(parts) | VisibilityPredicate::Or(parts) => {
            parts.iter().any(uses_region)
        }
        VisibilityPredicate::Not(part) => uses_region(part),
        _ => false,
    }
}

/// The only dynamic identifiers come from this static registry and its facet columns.
/// The nested option distinguishes an absent row from an unprovable row.
async fn current_row_facets(
    connection: &mut sqlx::PgConnection,
    object: &SupportedEventObject,
    object_id: Uuid,
    lock_row: bool,
) -> Result<Option<Option<RowFacets>>, AppError> {
    let table = content_type::by_token(object.token)
        .ok_or_else(|| AppError::Internal("Event object type is not registered".into()))?
        .table;
    let mut columns = vec!["'id', id".to_string()];
    columns.extend(
        object
            .facets
            .iter()
            .map(|(_, column)| format!("'{column}', {column}")),
    );
    let lock = if lock_row { " FOR SHARE" } else { "" };
    let sql = format!(
        "SELECT jsonb_build_object({}) FROM public.{table} WHERE id = $1{lock}",
        columns.join(", "),
    );
    let projection: Option<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(object_id)
        .fetch_optional(&mut *connection)
        .await?;
    Ok(projection.map(|value| projected_row(object, object_id, &value)))
}

/// Build the row facets a trusted typed projection proves. `None` means the
/// projection is absent, not an object, lacks a declared facet column, or
/// carries a value the canonical row type cannot produce; all deny.
fn projected_row(
    object: &SupportedEventObject,
    object_id: Uuid,
    projection: &Value,
) -> Option<RowFacets> {
    let fields = projection.as_object()?;
    if Uuid::parse_str(fields.get("id")?.as_str()?).ok()? != object_id {
        return None;
    }
    let mut row = coarse_row(object, object_id);
    for (facet, key) in object.facets {
        let value = fields.get(*key)?;
        set_facet(
            &mut row,
            *facet,
            projected_facet(object.kind, *facet, value)?,
        );
    }
    Some(row)
}

/// The canonical string form of one projected facet, or `None` when the value
/// cannot be proven. The outer `None` is "unprovable" (deny); the inner `None`
/// is JSON null, which a nullable column renders as an absent facet.
fn projected_facet(kind: EventObjectKind, facet: Facet, value: &Value) -> Option<Option<String>> {
    if facet == Facet::Status {
        return match value {
            Value::Null => Some(None),
            Value::String(raw) => Some(match kind {
                // Host rows trim and drop a blank status in
                // `connection_target_row_facets`.
                EventObjectKind::Device | EventObjectKind::VirtualMachine => {
                    trimmed_status(Some(raw.as_str()))
                }
                // Site, prefix and IP address routes pass the stored status
                // through unchanged.
                _ => Some(raw.clone()),
            }),
            _ => None,
        };
    }
    match value {
        Value::Null => Some(None),
        Value::String(raw) => Uuid::parse_str(raw)
            .ok()
            .map(|value| Some(value.to_string())),
        _ => None,
    }
}

fn trimmed_status(status: Option<&str>) -> Option<String> {
    status
        .map(str::trim)
        .filter(|status| !status.is_empty())
        .map(str::to_owned)
}

fn set_facet(row: &mut RowFacets, facet: Facet, value: Option<String>) {
    match facet {
        Facet::RoleId => row.role_id = value,
        Facet::SiteId => row.site_id = value,
        Facet::RegionId => row.region_id = value,
        Facet::TenantId => row.tenant_id = value,
        Facet::PlatformId => row.platform_id = value,
        Facet::ClusterId => row.cluster_id = value,
        Facet::Status => row.status = value,
    }
}
