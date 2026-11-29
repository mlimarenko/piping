//! Row-level connection-target visibility gate for list and host-scoped detail
//! endpoints.
//!
//! Resolves the caller's policies ONCE and compiles their
//! `Read × CONNECTION_TARGET` grants into a [`VisibilityPredicate`] the read-
//! model applies in SQL, so a list shows only the rows the policy engine would
//! allow. This is the row-level companion to the per-target action
//! gating: the same attribute constraints (site/role/tenant/…) that scope a
//! connect now also scope which hosts appear in a list.

use uuid::Uuid;

use crate::api::access_control_helpers::build_access_control_service;
use crate::api::connection_authz_attributes::ConnectionTargetFacets;
use crate::app::AppState;
use piping_inventory_domain::access_control::application::access_control_service::AccessControlService;
use piping_inventory_domain::access_control::domain::{
    Action, Facet, InventoryVisibilityCompileError, Policy, PolicyDecision, PolicyEffect,
    Principal, ResourceType, RowFacets, VisibilityPredicate, compile_connection_target_visibility,
    compile_host_custom_field_visibility, compile_typed_inventory_visibility_with_attributes,
    evaluate_policies_with_metadata,
};
use piping_inventory_domain::access_control::infrastructure::persistence::{
    SqlxPolicyRepository, SqlxRoleRepository, SqlxUserRepository,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::native::dataflow::{
    DataflowEndpoint, EndpointType,
};
use piping_inventory_domain::inventory::domain::{
    DiscoveryIpAddressParentVisibility, DiscoveryServiceParentVisibility, DiscoveryVisibility,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::{
    ConnectionTargetFilters, ConnectionTargetKind, ConnectionTargetRepository,
};
use piping_inventory_domain::shared::request_context::{PlaybookJobBinding, RequestContext};

type ConcreteAccessControlService =
    AccessControlService<SqlxUserRepository, SqlxRoleRepository, SqlxPolicyRepository>;

/// Compile the Inventory Read decision for host custom-field values and metadata.
/// This does not authorize or filter the containing connection-target list.
pub async fn resolve_host_custom_field_visibility(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<VisibilityPredicate, AppError> {
    let service = build_access_control_service(state);
    let policies = service
        .resolve_policies_for_request(request_context)
        .await?;
    let context =
        service.constraint_context_for_request(request_context, ResourceType::Inventory, None)?;
    let token_patterns = inventory_token_scope_patterns(request_context);
    compile_host_custom_field_visibility(&policies, &context, token_patterns.as_deref())
        .map_err(|_| AppError::Validation("Unsupported custom-field visibility policy".to_owned()))
}

/// The `Read × Inventory` token-scope ceiling of a request, as the raw stored
/// patterns. `None` for a session (no ceiling); `Some` for a personal API token
/// or a playbook job token, where an empty vector denies every row.
///
/// Patterns stay raw on purpose: the visibility compiler treats them as a per-row
/// ceiling, so a token pinned to `inventory:<id>` still narrows the rows it may
/// see instead of failing the whole request at a coarse `None`-resource check.
fn inventory_token_scope_patterns(request_context: &RequestContext) -> Option<Vec<String>> {
    if !matches!(
        request_context.auth_method.as_str(),
        "api_token" | "playbook_job_token"
    ) {
        return None;
    }
    Some(
        request_context
            .api_token_scopes
            .iter()
            .filter(|scope| {
                scope.action == Action::Read.as_str()
                    && scope.resource_type == ResourceType::Inventory.as_str()
            })
            .map(|scope| scope.resource_pattern.clone())
            .collect(),
    )
}

/// The compiled visibility decision for one list request.
pub enum ConnectionTargetVisibility {
    /// The caller may see every row — do not filter.
    All,
    /// The caller may see no row (no applicable read grant). A connection-target-
    /// typed endpoint should turn this into 403; an inventory-typed endpoint into
    /// an empty page.
    None,
    /// The caller sees the rows matching this predicate.
    Restricted(VisibilityPredicate),
}

impl ConnectionTargetVisibility {
    /// Convert to the repository filter value: `None` predicate = no filtering
    /// (All), otherwise the compiled predicate (`Restricted`, or the constant
    /// `Never` for `None`).
    pub fn into_filter(self) -> Option<VisibilityPredicate> {
        match self {
            ConnectionTargetVisibility::All => None,
            ConnectionTargetVisibility::None => Some(VisibilityPredicate::Never),
            ConnectionTargetVisibility::Restricted(predicate) => Some(predicate),
        }
    }
}

/// Resolve and compile the caller's connection-target row visibility for a
/// connection-target-typed (or monitoring-typed) endpoint. Enforces the PAT
/// token-scope ceiling first (a scoped token may only narrow), then compiles
/// the subject's resolved `Read × CONNECTION_TARGET` policies against the
/// request constraint context (so `ip_range`/`time_window` fold once).
pub async fn resolve_connection_target_visibility(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<ConnectionTargetVisibility, AppError> {
    // PAT ceiling: an API token scoped away from `Read × CONNECTION_TARGET` (or a
    // scope pinned to a specific resource, which cannot satisfy a list call) sees
    // nothing here — the same ceiling `ensure_access` applies on per-target calls.
    if !ConcreteAccessControlService::api_token_scope_allows(
        request_context,
        &Action::Read,
        &ResourceType::ConnectionTarget,
        None,
    ) {
        return Ok(ConnectionTargetVisibility::None);
    }
    resolve_policy_visibility(state, request_context).await
}

/// Resolve the connection-target row predicate for an INVENTORY-typed endpoint.
///
/// Skips the `Read × CONNECTION_TARGET` token-scope ceiling: the endpoint's own
/// `Read × Inventory` authorization (which honors the token scope) has already
/// decided access, and a `read:inventory`-scoped PAT keeps browsing exactly the
/// inventory its token scope grants — only the SUBJECT's policies scope the
/// connection-target rows. Applying the CT ceiling here would deny that PAT its
/// inventory browse. Host lists AND this predicate with the typed Inventory
/// predicate; neither resource's rights are merged into the other.
pub async fn resolve_inventory_connection_target_visibility(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<ConnectionTargetVisibility, AppError> {
    resolve_policy_visibility(state, request_context).await
}

/// The Inventory read decision of one request, before a row projection is
/// chosen.
pub enum InventoryReadVisibility {
    /// No applicable `Read × Inventory` grant: a collection endpoint must not
    /// answer with collection metadata, and a detail endpoint must not confirm
    /// that a row exists.
    NoGrant,
    /// The request is authorized; the predicate selects the visible rows.
    Filtered(VisibilityPredicate),
}

/// The compiled discovery read-model visibility for one monitoring preview,
/// coverage or target-rule request.
///
/// Resolution order is the row-level one every host list uses: the subject's
/// resolved policies decide which rows this request may browse, and the exact
/// projection is chosen per discovery kind.
///
/// - Device and virtual-machine rows keep the leg the monitoring host surfaces
///   already applied — the [`resolve_connection_target_visibility`] decision,
///   INCLUDING its token-scope ceiling, so host results of a personal or job
///   token do not change. The inventory-typed
///   [`resolve_inventory_connection_target_visibility`] entry deliberately
///   skips that ceiling for Inventory-browse endpoints; those endpoints are not
///   these monitoring surfaces.
/// - A `service` row needs TWO independent legs: the `ipam.service` object
///   itself (`Read × Inventory`, the same projection the inventory service
///   routes and the object-ref resolver compile) AND the object it is declared
///   on. A device/virtual-machine parent keeps the association-ref parent mask
///   — the typed host Inventory projection ANDed with the connection-target
///   leg — while an `ipam.fhrpgroup` parent, which carries no site/tenant/role/
///   status and is not a connection target, uses its own coarse projection.
/// - An `ip_address` row needs its own `ipam.ipaddress` leg and, when parented,
///   the leg of the object that owns the assignment: the device of a
///   `dcim.interface`, the virtual machine of a
///   `virtualization.vminterface`, or the `ipam.fhrpgroup` itself. A parentless
///   address has no parent leg, so only its own leg decides it.
///
/// The service and address legs are compiled even while no request can name
/// those kinds yet: the shared candidate scan then has one owner for the
/// decision, and enabling a kind cannot silently widen it.
pub async fn resolve_discovery_visibility(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<DiscoveryVisibility, AppError> {
    let read_context = resolve_inventory_read_context(state, request_context).await?;
    // Host rows and a service's device/VM parent keep the decision these
    // monitoring surfaces applied before service rows existed: the
    // connection-target resolver, whose token-scope ceiling is part of it. A
    // token scoped away from `Read × CONNECTION_TARGET` keeps seeing no host
    // here, exactly as `ensure_access` decides per target.
    let connection_visibility = resolve_connection_target_visibility(state, request_context)
        .await?
        .into_filter();
    compose_discovery_visibility(&read_context, connection_visibility)
}

/// The projection composition of [`resolve_discovery_visibility`], separated so
/// it is exercised as one unit over resolved inputs.
///
/// `connection_visibility` is the caller's compiled `Read × CONNECTION_TARGET`
/// row leg (`None` = every row). It stays the WHOLE host leg — the monitoring
/// host surfaces already scope host rows with it — and becomes one half of a
/// device/virtual-machine service parent's mask.
pub(crate) fn compose_discovery_visibility(
    read_context: &InventoryReadPolicyContext,
    connection_visibility: Option<VisibilityPredicate>,
) -> Result<DiscoveryVisibility, AppError> {
    // Host rows keep the connection-target leg alone.
    let hosts = connection_visibility
        .clone()
        .unwrap_or(VisibilityPredicate::Always);
    let typed = |object_type: &str| -> Result<VisibilityPredicate, AppError> {
        let facets = discovery_visibility_facets(object_type);
        Ok(match read_context.compile(object_type, &facets)? {
            InventoryReadVisibility::NoGrant => VisibilityPredicate::Never,
            InventoryReadVisibility::Filtered(predicate) => predicate,
        })
    };
    let host_parent = |object_type: &str| -> Result<VisibilityPredicate, AppError> {
        // A host parent is also a connection target: keep the same mask the
        // association-ref resolution applies to a device/VM reference.
        Ok(combine_inventory_and_connection_visibility(
            typed(object_type)?,
            connection_visibility.clone(),
        )
        .unwrap_or(VisibilityPredicate::Always))
    };
    Ok(DiscoveryVisibility {
        hosts,
        services: typed("ipam.service")?,
        service_parents: DiscoveryServiceParentVisibility {
            device: host_parent("dcim.device")?,
            virtual_machine: host_parent("virtualization.virtualmachine")?,
            // `ipam.fhrpgroup` is not a connection target and has no facet of
            // its own; its typed projection is the whole decision.
            fhrp_group: typed("ipam.fhrpgroup")?,
        },
        ip_addresses: typed("ipam.ipaddress")?,
        ip_address_parents: DiscoveryIpAddressParentVisibility {
            // An interface is not a policy target; the device that owns it is
            // the actual owner of the address, so it keeps the same
            // typed-plus-connection-target mask a device parent gets.
            interface_device: host_parent("dcim.device")?,
            vm_interface: host_parent("virtualization.virtualmachine")?,
            // An FHRP group has no facet of its own and is not a connection
            // target: its coarse typed projection is the whole decision.
            fhrp_group: typed("ipam.fhrpgroup")?,
        },
    })
}

/// The Inventory facets a service-related row projection supplies, taken from
/// the canonical content-type registry: a type that declares no attribute key
/// (an `ipam.service`, an `ipam.fhrpgroup`) contributes no facet comparison.
fn discovery_visibility_facets(object_type: &str) -> Vec<Facet> {
    piping_inventory_domain::inventory::domain::content_type::inventory_type_attribute_keys(
        object_type,
    )
    .unwrap_or_default()
    .iter()
    .filter_map(|key| Facet::from_attribute_key(key))
    .collect()
}

/// A parent grant does not reveal a referenced `ipam.iprange`. Use its typed
/// Inventory predicate; host members also need connection-target visibility.
pub async fn resolve_ip_range_member_read_visibility(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<VisibilityPredicate, AppError> {
    compile_ip_range_member_read_visibility(
        &resolve_inventory_read_context(state, request_context).await?,
    )
}

fn compile_ip_range_member_read_visibility(
    inventory: &InventoryReadPolicyContext,
) -> Result<VisibilityPredicate, AppError> {
    const RANGE_CONTENT_TYPE: &str = "ipam.iprange";
    let facets: Vec<Facet> =
        piping_inventory_domain::inventory::domain::content_type::inventory_type_attribute_keys(
            RANGE_CONTENT_TYPE,
        )
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect();
    Ok(match inventory.compile(RANGE_CONTENT_TYPE, &facets)? {
        InventoryReadVisibility::NoGrant => VisibilityPredicate::Never,
        InventoryReadVisibility::Filtered(predicate) => predicate,
    })
}

/// Distinguish a missing Inventory read grant from a grant that matches no rows.
pub async fn resolve_typed_inventory_read_decision(
    state: &AppState,
    request_context: &RequestContext,
    object_type: &str,
    supported_facets: &[Facet],
) -> Result<InventoryReadVisibility, AppError> {
    resolve_inventory_read_context(state, request_context)
        .await?
        .compile(object_type, supported_facets)
}

/// One request's resolved Inventory policies and token ceiling, reusable across
/// a batch of referenced types without resolving subject policies per object.
pub struct InventoryReadPolicyContext {
    policies: Vec<Policy>,
    context: serde_json::Value,
    token_patterns: Option<Vec<String>>,
    granted: bool,
}

impl InventoryReadPolicyContext {
    pub(crate) fn for_request_policies(
        state: &AppState,
        request: &RequestContext,
        policies: Vec<Policy>,
    ) -> Result<Self, AppError> {
        let token_patterns = inventory_token_scope_patterns(request);
        let granted = policies.iter().any(is_inventory_read_allow)
            && token_patterns
                .as_ref()
                .is_none_or(|patterns| !patterns.is_empty());
        let context = build_access_control_service(state).constraint_context_for_request(
            request,
            ResourceType::Inventory,
            None,
        )?;
        Ok(Self {
            policies,
            context,
            token_patterns,
            granted,
        })
    }

    pub(crate) fn for_resolved_principal(
        policies: Vec<Policy>,
        context: serde_json::Value,
    ) -> Self {
        let granted = policies.iter().any(is_inventory_read_allow);
        Self {
            policies,
            context,
            token_patterns: None,
            granted,
        }
    }
    pub(crate) fn has_grant(&self) -> bool {
        self.granted
    }

    pub(crate) fn policies(&self) -> &[Policy] {
        &self.policies
    }

    pub fn compile(
        &self,
        object_type: &str,
        supported_facets: &[Facet],
    ) -> Result<InventoryReadVisibility, AppError> {
        if !self.granted {
            return Ok(InventoryReadVisibility::NoGrant);
        }
        let attributes: Vec<&str> =
            piping_inventory_domain::inventory::domain::content_type::inventory_type_attribute_keys(
                object_type,
            )
            .unwrap_or_default()
            .iter()
            .copied()
            .filter(|key| {
                Facet::from_attribute_key(key)
                    .is_none_or(|facet| !supported_facets.contains(&facet))
            })
            .collect();
        compile_typed_inventory_visibility_with_attributes(
            &self.policies,
            &self.context,
            self.token_patterns.as_deref(),
            object_type,
            supported_facets,
            &attributes,
        )
        .map(InventoryReadVisibility::Filtered)
        .map_err(typed_inventory_visibility_error)
    }
}

pub async fn resolve_inventory_read_context(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<InventoryReadPolicyContext, AppError> {
    let policies = if request_context.auth_method == "playbook_job_token" {
        vec![job_token_inventory_read_grant()]
    } else {
        build_access_control_service(state)
            .resolve_policies_for_request(request_context)
            .await?
    };
    // A personal token's scope only narrows the subject's grant: it must carry
    // an Inventory read scope to reach any row, and the subject must still hold
    // an Inventory read allow.
    InventoryReadPolicyContext::for_request_policies(state, request_context, policies)
}

fn is_inventory_read_allow(policy: &Policy) -> bool {
    policy.enabled
        && policy.effect == PolicyEffect::Allow
        && policy.actions.contains(&Action::Read)
        && policy.resource_types.contains(&ResourceType::Inventory)
}

/// The subject grant of a playbook job token: `scope_gate` lets the token's
/// `Read × Inventory` scope authorize on its own, so the compiled grant is
/// allow-all and the token-scope ceiling above still decides every row. The id is
/// never rendered into a diagnostic because this grant carries no constraints.
fn job_token_inventory_read_grant() -> Policy {
    Policy {
        id: Uuid::nil(),
        name: "playbook job token inventory read scope".to_string(),
        description: None,
        effect: PolicyEffect::Allow,
        actions: vec![Action::Read],
        resource_types: vec![ResourceType::Inventory],
        constraints: None,
        subjects: Vec::new(),
        resources: vec!["*".to_string()],
        enabled: true,
    }
}

/// A stored policy the typed read projection cannot enforce faithfully denies
/// the read instead of compiling to `Never`, which would silently answer an
/// empty page (or, under a deny negation, admit every row). The ambiguity keeps
/// its policy ids and attribute keys; no constraint value is copied.
fn typed_inventory_visibility_error(error: InventoryVisibilityCompileError) -> AppError {
    match &error {
        InventoryVisibilityCompileError::Ambiguous(_) => {
            AppError::Forbidden(format!("INVENTORY_TYPED_SCOPE_AMBIGUOUS: {error}"))
        }
        InventoryVisibilityCompileError::Unsupported(_) => AppError::Forbidden(
            "INVENTORY_TYPED_SCOPE_UNSUPPORTED: a stored Inventory policy cannot be represented \
             for this row projection"
                .to_string(),
        ),
    }
}

/// AND the typed Inventory row predicate with the connection-target row
/// predicate the host lists already applied. `None` means "every row passes, skip
/// filtering"; `Never` in either leg admits no row.
pub fn combine_inventory_and_connection_visibility(
    inventory: VisibilityPredicate,
    connection_target: Option<VisibilityPredicate>,
) -> Option<VisibilityPredicate> {
    let connection_target = connection_target.filter(|predicate| !predicate.is_always());
    match (inventory.is_always(), connection_target) {
        (true, None) => None,
        (true, Some(connection_target)) => Some(connection_target),
        (false, None) => Some(inventory),
        (false, Some(connection_target)) => {
            Some(VisibilityPredicate::And(vec![inventory, connection_target]))
        }
    }
}

/// Row facets of one persisted host for a typed Inventory predicate. The host
/// predicates are compiled with a known row type, so the row carries its
/// canonical type alongside the facets the policy constraints compare.
pub fn inventory_row_facets(
    id: Uuid,
    object_type: &str,
    facets: &ConnectionTargetFacets,
) -> RowFacets {
    RowFacets {
        object_type: Some(object_type.to_string()),
        ..connection_target_row_facets(id, facets)
    }
}

/// Shared tail: compile the subject's resolved `Read × CONNECTION_TARGET`
/// policies against the request constraint context.
async fn resolve_policy_visibility(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<ConnectionTargetVisibility, AppError> {
    let service = build_access_control_service(state);
    let policies = service
        .resolve_policies_for_request(request_context)
        .await?;
    connection_target_visibility_for_request_policies(state, request_context, &policies)
}

/// Compile the Inventory host leg from the same snapshot as the Inventory leg.
pub(crate) fn connection_target_visibility_for_request_policies(
    state: &AppState,
    request_context: &RequestContext,
    policies: &[Policy],
) -> Result<ConnectionTargetVisibility, AppError> {
    let context = build_access_control_service(state).constraint_context_for_request(
        request_context,
        ResourceType::ConnectionTarget,
        None,
    )?;
    Ok(visibility_from_predicate(
        compile_connection_target_visibility(policies, &context),
    ))
}

/// Classify a compiled predicate into the list decision it represents.
fn visibility_from_predicate(predicate: VisibilityPredicate) -> ConnectionTargetVisibility {
    if predicate.is_always() {
        ConnectionTargetVisibility::All
    } else if predicate.is_never() {
        ConnectionTargetVisibility::None
    } else {
        ConnectionTargetVisibility::Restricted(predicate)
    }
}

pub(crate) struct JobBoundHostRead {
    pub(crate) actor: Principal,
    pub(crate) visibility: ConnectionTargetVisibility,
    inventory: InventoryReadPolicyContext,
}

impl JobBoundHostRead {
    pub(crate) fn ip_range_member_visibility(&self) -> Result<VisibilityPredicate, AppError> {
        compile_ip_range_member_read_visibility(&self.inventory)
    }

    pub(crate) fn permits(
        &self,
        service: &ConcreteAccessControlService,
        request: &RequestContext,
        action: Action,
        resource: ResourceType,
    ) -> Result<bool, AppError> {
        let context = service.constraint_context_for_actor_in_request(
            &self.actor,
            request,
            resource.clone(),
            None,
        )?;
        Ok(evaluate_policies_with_metadata(
            &self.inventory.policies,
            action,
            resource,
            None,
            &context,
        )
        .decision
            == PolicyDecision::Allow)
    }
}

/// This host and its referenced rows use the run owner's live policy in the
/// current request's condition scope, not the generic job-token inventory grant.
pub(crate) async fn resolve_job_bound_host_read(
    state: &AppState,
    request_context: &RequestContext,
    host_type: EndpointType,
    host_id: Uuid,
) -> Result<JobBoundHostRead, AppError> {
    let Some(binding) = request_context.playbook_job_binding.as_ref() else {
        return Err(AppError::Forbidden(
            "Playbook job token binding is unavailable".into(),
        ));
    };
    // Same refusal the snapshot applies, so a job token cannot probe non-host
    // endpoint types the external caller cannot either.
    if !host_type.is_host() {
        return Err(AppError::Validation(
            "host_type must be dcim.device or virtualization.virtualmachine".into(),
        ));
    }

    let initiator = resolve_job_bound_initiator(
        state,
        binding,
        DataflowEndpoint {
            object_type: host_type,
            object_id: host_id,
        },
    )
    .await?;

    let service = build_access_control_service(state);
    let policies = service.resolve_policies_for_principal(&initiator).await?;
    compile_job_bound_host_read(&service, request_context, initiator, policies)
}

pub(crate) fn compile_job_bound_host_read(
    service: &ConcreteAccessControlService,
    request_context: &RequestContext,
    initiator: Principal,
    policies: Vec<Policy>,
) -> Result<JobBoundHostRead, AppError> {
    let inventory_context = service.constraint_context_for_actor_in_request(
        &initiator,
        request_context,
        ResourceType::Inventory,
        None,
    )?;
    let inventory_decision = evaluate_policies_with_metadata(
        &policies,
        Action::Read,
        ResourceType::Inventory,
        None,
        &inventory_context,
    );
    if inventory_decision.decision != PolicyDecision::Allow {
        return Err(AppError::Forbidden("Access denied".into()));
    }
    let context = service.constraint_context_for_actor_in_request(
        &initiator,
        request_context,
        ResourceType::ConnectionTarget,
        None,
    )?;
    Ok(JobBoundHostRead {
        actor: initiator,
        visibility: visibility_from_predicate(compile_connection_target_visibility(
            &policies, &context,
        )),
        inventory: InventoryReadPolicyContext {
            policies,
            context: inventory_context,
            token_patterns: None,
            granted: true,
        },
    })
}

/// Validate the token/run/target binding against the requested concrete host and
/// return the run group's live initiator principal.
///
/// The token is already validated (active, unexpired, attached to a live run) by
/// the authentication middleware; this re-checks the same run and target because
/// the endpoint addresses a host rather than the run, and because the actor must
/// come from the persisted run group, never from request input.
async fn resolve_job_bound_initiator(
    state: &AppState,
    binding: &PlaybookJobBinding,
    requested_host: DataflowEndpoint,
) -> Result<Principal, AppError> {
    if binding.target_kind != "connection_target" {
        return Err(AppError::Forbidden(
            "Playbook job token is not bound to a connection target".into(),
        ));
    }
    let Some(run) = state.services.playbooks.get_run(binding.run_id).await? else {
        return Err(AppError::Forbidden(
            "Playbook job token run is unavailable".into(),
        ));
    };
    if run.target_kind.as_deref() != Some(binding.target_kind.as_str())
        || run.target_id != Some(binding.target_id)
    {
        return Err(AppError::Forbidden(
            "Playbook job token is bound to another run target".into(),
        ));
    }

    // The connection-target union exposes device and VM ids. A token binds only
    // `connection_target`, so an id in both tables cannot identify its host kind.
    // Reject ambiguity even when the initiator may read both hosts.
    let (targets, _) = state
        .repositories
        .connection_targets
        .list(
            2,
            0,
            ConnectionTargetFilters {
                id: Some(binding.target_id),
                ..ConnectionTargetFilters::default()
            },
        )
        .await?;
    let target = match targets.as_slice() {
        [] => {
            return Err(AppError::Forbidden(
                "Playbook job token target is unavailable".into(),
            ));
        }
        [target] => target,
        _ => {
            return Err(AppError::Forbidden(
                "Playbook job token target host kind is ambiguous".into(),
            ));
        }
    };
    let bound_host = match target.target_kind {
        ConnectionTargetKind::Device => target.device_id.map(|id| DataflowEndpoint {
            object_type: EndpointType::Device,
            object_id: id,
        }),
        ConnectionTargetKind::VirtualMachine => target.vm_id.map(|id| DataflowEndpoint {
            object_type: EndpointType::VirtualMachine,
            object_id: id,
        }),
    };
    if bound_host.as_ref() != Some(&requested_host) {
        return Err(AppError::Forbidden(
            "Host is outside the playbook job token's bound target".into(),
        ));
    }

    let Some(detail) = state
        .services
        .playbooks
        .get_run_group_with_runs(run.run_group_id, 1)
        .await?
    else {
        return Err(AppError::Forbidden(
            "Playbook job token run group is unavailable".into(),
        ));
    };
    state
        .services
        .playbooks
        .resolve_run_principal(&detail.run_group)
        .await
}

/// The row-facet view of one already-resolved target, in the exact string forms
/// the policy engine compares (canonical lowercase UUID rendering; status
/// trimmed and dropped when blank, mirroring the enforcement-site attribute
/// map). For per-row detail (deep-link) checks via
/// [`connection_target_row_visible`].
pub fn connection_target_row_facets(id: Uuid, facets: &ConnectionTargetFacets) -> RowFacets {
    RowFacets {
        id: id.to_string(),
        // Connection-target predicates never carry an `object_type` leaf.
        object_type: None,
        role_id: facets.role_id.map(|value| value.to_string()),
        site_id: facets.site_id.map(|value| value.to_string()),
        region_id: facets.region_id.map(|value| value.to_string()),
        tenant_id: facets.tenant_id.map(|value| value.to_string()),
        platform_id: facets.platform_id.map(|value| value.to_string()),
        cluster_id: facets.cluster_id.map(|value| value.to_string()),
        status: facets
            .status
            .as_deref()
            .map(str::trim)
            .filter(|status| !status.is_empty())
            .map(str::to_string),
        // Connection-target enforcement never supplies a JSON row-attribute
        // object; only an Inventory typed projection carries one.
        inventory_attributes: Default::default(),
    }
}

/// Per-row visibility check for INVENTORY detail (deep-link) endpoints: a host
/// the caller's `Read × CONNECTION_TARGET` policies hide from every list must
/// not resolve by direct URL either. Callers map `false` to their endpoint's
/// 404 so hidden and nonexistent ids stay indistinguishable. Uses the
/// inventory-typed resolution (no CT token-scope ceiling) to stay consistent
/// with the corresponding list endpoints.
pub async fn connection_target_row_visible(
    state: &AppState,
    request_context: &RequestContext,
    row: &RowFacets,
) -> Result<bool, AppError> {
    Ok(
        match resolve_inventory_connection_target_visibility(state, request_context).await? {
            ConnectionTargetVisibility::All => true,
            ConnectionTargetVisibility::None => false,
            ConnectionTargetVisibility::Restricted(predicate) => predicate.matches(row),
        },
    )
}

#[cfg(test)]
mod tests {
    use piping_inventory_domain::access_control::domain::compile_typed_inventory_visibility;
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use piping_inventory_domain::access_control::domain::policy::{Policy, PolicyEffect};
    use piping_inventory_domain::shared::request_context::{ApiTokenScopeContext, RequestAuth};

    fn policy(
        effect: PolicyEffect,
        resources: Vec<String>,
        constraints: Option<serde_json::Value>,
    ) -> Policy {
        Policy {
            id: Uuid::now_v7(),
            name: "p".to_string(),
            description: None,
            effect,
            actions: vec![Action::Read],
            resource_types: vec![ResourceType::ConnectionTarget],
            constraints,
            subjects: Vec::new(),
            resources,
            enabled: true,
        }
    }

    #[test]
    fn row_facets_use_canonical_uuid_strings_and_trimmed_status() {
        let id = Uuid::now_v7();
        let site = Uuid::now_v7();
        let facets = ConnectionTargetFacets {
            site_id: Some(site),
            status: Some("  active  ".to_string()),
            ..Default::default()
        };
        let row = connection_target_row_facets(id, &facets);
        // Bare row id — policy `resources` patterns match the BARE id.
        assert_eq!(row.id, id.to_string());
        assert_eq!(row.site_id.as_deref(), Some(site.to_string().as_str()));
        // Trimmed, like the enforcement-site attribute map.
        assert_eq!(row.status.as_deref(), Some("active"));
        assert_eq!(row.role_id, None);
        assert_eq!(row.tenant_id, None);
    }

    #[test]
    fn row_facets_drop_blank_status_like_the_attribute_map() {
        let facets = ConnectionTargetFacets {
            status: Some("   ".to_string()),
            ..Default::default()
        };
        let row = connection_target_row_facets(Uuid::now_v7(), &facets);
        assert_eq!(row.status, None);
    }

    #[test]
    fn row_facets_satisfy_compiled_predicates_like_the_engine() {
        let id = Uuid::now_v7();
        let site = Uuid::now_v7();
        let other_site = Uuid::now_v7();
        let context = json!({"ip": "10.0.0.1", "timestamp": "2026-07-13T12:00:00Z"});
        let row = connection_target_row_facets(
            id,
            &ConnectionTargetFacets {
                site_id: Some(site),
                status: Some("active".to_string()),
                ..Default::default()
            },
        );

        // Site-scoped allow: matches the row's site, not another.
        let matching = compile_connection_target_visibility(
            &[policy(
                PolicyEffect::Allow,
                vec!["*".to_string()],
                Some(json!({"attributes": {"site_id": site.to_string()}})),
            )],
            &context,
        );
        assert!(matching.matches(&row));
        let mismatching = compile_connection_target_visibility(
            &[policy(
                PolicyEffect::Allow,
                vec!["*".to_string()],
                Some(json!({"attributes": {"site_id": other_site.to_string()}})),
            )],
            &context,
        );
        assert!(!mismatching.matches(&row));

        // Bare-id resource grant admits exactly this row.
        let by_id = compile_connection_target_visibility(
            &[policy(PolicyEffect::Allow, vec![id.to_string()], None)],
            &context,
        );
        assert!(by_id.matches(&row));

        // A target that no longer resolves (empty facets) fails closed for
        // attribute-scoped grants but still honors a bare-id grant.
        let unknown = connection_target_row_facets(id, &ConnectionTargetFacets::default());
        assert!(!matching.matches(&unknown));
        assert!(by_id.matches(&unknown));
    }

    fn typed_row(id: Uuid, tenant: Uuid) -> RowFacets {
        inventory_row_facets(
            id,
            "dcim.device",
            &ConnectionTargetFacets {
                tenant_id: Some(tenant),
                status: Some("active".to_string()),
                ..Default::default()
            },
        )
    }

    #[test]
    fn combined_visibility_keeps_both_legs() {
        let id = Uuid::now_v7();
        let tenant = Uuid::now_v7();
        let row = typed_row(id, tenant);
        let inventory = VisibilityPredicate::Eq {
            facet: Facet::TenantId,
            value: tenant.to_string(),
        };
        let connection = VisibilityPredicate::IdMatch {
            pattern: id.to_string(),
        };
        let combined = combine_inventory_and_connection_visibility(
            inventory.clone(),
            Some(connection.clone()),
        )
        .expect("both legs are restrictive");
        assert!(combined.matches(&row));
        assert_eq!(
            combined,
            VisibilityPredicate::And(vec![inventory, connection])
        );

        // A leg that admits nothing still admits nothing once combined.
        let never = combine_inventory_and_connection_visibility(
            VisibilityPredicate::Never,
            Some(VisibilityPredicate::Always),
        )
        .expect("a never leg must stay as a filter");
        assert!(!never.matches(&row));
        // All ∧ All needs no filter at all.
        assert_eq!(
            combine_inventory_and_connection_visibility(
                VisibilityPredicate::Always,
                Some(VisibilityPredicate::Always),
            ),
            None
        );
    }

    #[test]
    fn job_token_grant_compiles_to_its_scope_ceiling() {
        let granted = Uuid::now_v7();
        let other = Uuid::now_v7();
        let tenant = Uuid::now_v7();
        let context = json!({"ip": "10.0.0.1", "timestamp": "2026-07-13T12:00:00Z"});
        let patterns = [format!("inventory:{granted}")];
        let predicate = compile_typed_inventory_visibility(
            &[job_token_inventory_read_grant()],
            &context,
            Some(&patterns),
            "dcim.device",
            &[Facet::TenantId, Facet::Status],
        )
        .expect("job token grant compiles");
        assert!(predicate.matches(&typed_row(granted, tenant)));
        assert!(!predicate.matches(&typed_row(other, tenant)));

        // A token without an inventory scope keeps no row.
        let empty = compile_typed_inventory_visibility(
            &[job_token_inventory_read_grant()],
            &context,
            Some(&[]),
            "dcim.device",
            &[Facet::TenantId, Facet::Status],
        )
        .expect("empty ceiling compiles");
        assert!(empty.is_never());
    }

    #[test]
    fn token_scope_patterns_are_absent_for_a_session_and_raw_for_a_token() {
        let session = RequestContext::new(
            Some(Uuid::now_v7()),
            "session".to_string(),
            None,
            "request".to_string(),
            RequestAuth::default(),
        );
        assert!(inventory_token_scope_patterns(&session).is_none());

        let token = RequestContext::new(
            Some(Uuid::now_v7()),
            "api_token".to_string(),
            None,
            "request".to_string(),
            RequestAuth {
                api_token_scopes: vec![
                    ApiTokenScopeContext {
                        action: "read".to_string(),
                        resource_type: "inventory".to_string(),
                        resource_pattern: "inventory:pinned".to_string(),
                    },
                    ApiTokenScopeContext {
                        action: "connect".to_string(),
                        resource_type: "inventory".to_string(),
                        resource_pattern: "*".to_string(),
                    },
                ],
                ..RequestAuth::default()
            },
        );
        assert_eq!(
            inventory_token_scope_patterns(&token),
            Some(vec!["inventory:pinned".to_string()])
        );
    }

    /// An `Inventory` read allow — the grant a service row needs. No constraint,
    /// so every typed projection it feeds compiles to `Always`.
    fn inventory_read_policy() -> Policy {
        Policy {
            id: Uuid::now_v7(),
            name: "inventory read".to_string(),
            description: None,
            effect: PolicyEffect::Allow,
            actions: vec![Action::Read],
            resource_types: vec![ResourceType::Inventory],
            constraints: None,
            subjects: Vec::new(),
            resources: vec!["*".to_string()],
            enabled: true,
        }
    }

    /// The inventory read context of a subject that holds the Inventory allow.
    fn granted_read_context() -> InventoryReadPolicyContext {
        InventoryReadPolicyContext {
            policies: vec![inventory_read_policy()],
            context: json!({"ip": "10.0.0.1", "timestamp": "2026-07-13T12:00:00Z"}),
            token_patterns: None,
            granted: true,
        }
    }

    fn api_token_context(scopes: Vec<(&str, &str)>) -> RequestContext {
        RequestContext::new(
            Some(Uuid::now_v7()),
            "api_token".to_string(),
            None,
            "request".to_string(),
            RequestAuth {
                api_token_scopes: scopes
                    .into_iter()
                    .map(|(action, resource_type)| ApiTokenScopeContext {
                        action: action.to_string(),
                        resource_type: resource_type.to_string(),
                        resource_pattern: "*".to_string(),
                    })
                    .collect(),
                ..RequestAuth::default()
            },
        )
    }

    /// The monitoring preview/coverage/target-rule endpoints keep the ceiling
    /// their pre-migration call sites had: a personal token scoped to
    /// `read:monitoring` passes the endpoint gate but carries no
    /// `Read × CONNECTION_TARGET` scope, so it sees no discovery host — and an
    /// Inventory read grant must not widen that leg.
    #[test]
    fn monitoring_scoped_pat_keeps_the_connection_target_ceiling() {
        let request_context = api_token_context(vec![("read", "monitoring")]);
        assert!(
            ConcreteAccessControlService::api_token_scope_allows(
                &request_context,
                &Action::Read,
                &ResourceType::Monitoring,
                None,
            ),
            "the monitoring endpoint gate permits this token"
        );
        assert!(
            !ConcreteAccessControlService::api_token_scope_allows(
                &request_context,
                &Action::Read,
                &ResourceType::ConnectionTarget,
                None,
            ),
            "the connection-target ceiling denies this token"
        );

        // The ceiling decision the discovery resolver hands to the composition.
        let ceiling = ConnectionTargetVisibility::None.into_filter();
        assert_eq!(ceiling, Some(VisibilityPredicate::Never));
        let visibility = compose_discovery_visibility(&granted_read_context(), ceiling)
            .expect("composition over resolved inputs");

        assert!(
            visibility.hosts.is_never(),
            "a token without the connection-target scope keeps seeing no host row"
        );
        assert!(
            visibility.service_parents.device.is_never(),
            "a device parent is a connection target, so the ceiling reaches it"
        );
        assert!(
            visibility.service_parents.virtual_machine.is_never(),
            "a virtual-machine parent is a connection target, so the ceiling reaches it"
        );
        assert!(
            visibility.service_parents.fhrp_group.is_always(),
            "an ipam.fhrpgroup is not a connection target: its leg is the coarse typed \
             projection alone and the connection-target ceiling never enters it"
        );
        assert!(
            visibility.services.is_always(),
            "the Inventory leg is compiled separately; it must not widen the host or parent legs"
        );
        assert!(
            visibility.ip_addresses.is_always(),
            "the ipam.ipaddress leg is the Inventory projection alone; the ceiling never enters it"
        );
        assert!(
            visibility.ip_address_parents.interface_device.is_never(),
            "a device that owns an assigned interface is a connection target, so the ceiling reaches it"
        );
        assert!(
            visibility.ip_address_parents.vm_interface.is_never(),
            "a virtual machine that owns an assigned vminterface is a connection target, so the ceiling reaches it"
        );
        assert!(
            visibility.ip_address_parents.fhrp_group.is_always(),
            "an ipam.fhrpgroup parent is not a connection target"
        );
    }

    /// A session (no token ceiling) keeps the unfiltered host leg, and the
    /// service legs it compiles stay separate projections.
    #[test]
    fn unconstrained_session_keeps_the_host_leg_unfiltered() {
        let visibility = compose_discovery_visibility(&granted_read_context(), None)
            .expect("composition over resolved inputs");
        assert!(visibility.hosts.is_always());
        assert!(visibility.service_parents.device.is_always());
        assert!(visibility.service_parents.virtual_machine.is_always());
        assert!(visibility.service_parents.fhrp_group.is_always());
        assert!(visibility.services.is_always());
        assert!(visibility.ip_addresses.is_always());
        assert!(visibility.ip_address_parents.interface_device.is_always());
        assert!(visibility.ip_address_parents.vm_interface.is_always());
        assert!(visibility.ip_address_parents.fhrp_group.is_always());
    }

    /// `hosts_only` is the projection a scan that cannot select services or
    /// addresses keeps: every service and IP leg denies, so neither a service id
    /// nor an address id can be admitted.
    #[test]
    fn hosts_only_projection_denies_every_service_leg() {
        let visibility = DiscoveryVisibility::hosts_only(VisibilityPredicate::Always);
        assert!(visibility.hosts.is_always());
        assert!(visibility.services.is_never());
        assert!(visibility.service_parents.device.is_never());
        assert!(visibility.service_parents.virtual_machine.is_never());
        assert!(visibility.service_parents.fhrp_group.is_never());
        assert!(visibility.ip_addresses.is_never());
        assert!(visibility.ip_address_parents.interface_device.is_never());
        assert!(visibility.ip_address_parents.vm_interface.is_never());
        assert!(visibility.ip_address_parents.fhrp_group.is_never());
    }
}
