//! Access-control vocabulary registry — the single source of truth for the
//! permission dictionary (Action × ResourceType).
//!
//! Everything that needs to know which permissions exist, which are grantable to
//! a human API token, and which resource types are actually enforced derives
//! from [`resource_governance`] rather than hand-maintaining a parallel list.
//! Historically the same dictionary was hand-copied across the PAT scope catalog
//! (a 106-pair literal), the bootstrap full-access policy, the policy editor, the
//! token picker, i18n label maps and the docs — and it drifted three separate
//! times (the Monitoring `TOKEN_SCOPE_DENIED` incident, the policy-UI resource
//! gap, the docs missing `OBSERVE`).
//!
//! Anti-drift contract:
//! - [`resource_governance`] is a wildcard-free `match` over every
//!   [`ResourceType`] variant, so adding a variant fails to compile until it is
//!   described here (status + PAT-grantable actions).
//! - [`ResourceType`]/[`Action`] derive `strum::EnumIter`; the parity tests below
//!   force `ALL` completeness and `parse` round-trips off that iterator, so a new
//!   variant cannot silently drop out of the capability grid or the wire parser.
//!
//! The two governance axes are independent:
//! - `pat_grantable_actions` — the human-PAT grant surface. Empty means "never
//!   grantable via an API token" (a machine identity such as
//!   [`ResourceType::ServicePrincipal`] is still fully enforced via
//!   session RBAC — it just cannot be minted through a token, a
//!   privilege-escalation channel we deliberately keep session-only).
//! - `status` — whether a first-party endpoint actually enforces the resource
//!   today. `Enforced` is machine-assertable (a gate can confirm an
//!   `ensure_*_access` fires); `Reserved` is CURATED — declared but not yet
//!   reachable, reviewed by a human rather than proven by a test.
//!
//! # Extension guide — adding a NEW PERMISSIONED ENTITY (ResourceType)
//!
//! The system is designed so a new entity is added by describing it, not by
//! rewriting call sites. Every step below is guarded by a gate that goes red
//! when skipped — do them in order and the gates walk you through:
//!
//! 1. Add the variant to [`ResourceType`] (`domain/resource.rs`).
//!    → the wildcard-free `match` in [`resource_governance`] STOPS COMPILING
//!    until you describe status + PAT-grantable actions here.
//! 2. If the entity needs a new verb, add it to [`Action`] the same way.
//! 3. Regenerate the OpenAPI contract (`REGEN_OPENAPI=1 cargo test
//!    openapi_yaml_matches_apidoc`) and the web schema (`pnpm run codegen`).
//!    → `contract_enums_match_the_rust_vocabulary` (this file) is red until
//!    the contract carries the new enum value.
//! 4. Add i18n label + description (EN + RU) under
//!    `accessControl.policies.{resourceTypes,resourceDescriptions}` in
//!    `apps/web/src/shared/i18n/locales/{en,ru}.ts`.
//!    → the web parity gate `src/shared/i18n/__tests__/vocabulary-coverage.spec.ts`
//!    is red until both locales cover every contract enum value.
//! 5. Regenerate the docs matrix (`REGEN_ACCESS_MATRIX=1 cargo test -p
//!    piping-backend --lib access_matrix`).
//!    → `access_matrix_doc_is_fresh` is red until the matrix matches.
//! 6. Wire the actual enforcement (`ensure_access(action, resource, …)` at the
//!    new endpoints), then flip the registry entry to `Enforced`.
//!
//! Nothing else needs touching: the PAT scope catalog, the bootstrap
//! full-access policy, the policy-editor picker, the token-scope picker and
//! the docs matrix all DERIVE from this registry at runtime or regen time.
//!
//! # Extension guide — adding a NEW OBJECT-ATTRIBUTE KEY (hierarchy facet)
//!
//! Attribute keys are what "scope by site / region / device role" is made of:
//! the policy editor's inventory-hierarchy tabs write `attributes` constraints
//! keyed by these names, the per-target enforcement sites feed the same keys
//! into the evaluation context, and the list read-models compile them into
//! row-visibility SQL. To add one (say `rack_id`), follow the `region_id`
//! commit as the reference implementation:
//!
//! 1. Declare `ATTR_RACK_ID` below and list it in [`constraint_attribute_keys`]
//!    for every resource type whose enforcement site will feed it.
//!    → write-time policy validation and the editor's tab gating derive from
//!    this list; an undeclared key is rejected at policy save.
//! 2. Per-target checks: add the field to `ConnectionTargetFacets`
//!    and populate it (`api/connection_authz_attributes.rs`). If the value is
//!    not a column on the device/VM row itself (like region), resolve it in
//!    `enrich_facets_with_region`-style enrichment so deep-link gates and the
//!    engine see the same value the SQL resolves.
//!    → the struct literal `From` impls STOP COMPILING until the field is set;
//!    `attribute_map_covers_every_declared_connection_target_key` (tests
//!    there) is red if the key never lands in the evaluation map.
//! 3. Row visibility: add a `Facet` variant + `RowFacets` field +
//!    `from_attribute_key` arm (`domain/visibility.rs`), a `VisibilityColumns`
//!    field (`…/repositories/visibility_sql.rs`) and its SQL expression in all
//!    four read-model column sets (connections / devices / VMs / discovery).
//!    A derived value is a scalar subquery — see the `region_id` expressions.
//!    → `RowFacets::facet` and `VisibilityColumns::column` are wildcard-free
//!    matches and the column-set literals are exhaustive struct literals, so
//!    each of these sites STOPS COMPILING until handled;
//!    `every_declared_id_key_compiles_to_a_row_facet` (visibility tests) is
//!    red if the key silently falls out of predicate compilation; extend the
//!    DB fidelity suite (`tests/integration_connection_target_visibility_sql.rs`)
//!    with the new facet's NULL semantics.
//! 4. Frontend: register the key in
//!    `apps/web/src/features/access-control/hierarchyScope.ts` (entity source +
//!    tab definition) and add `constraintKeyLabels.<key>` to both locales.
//!    → `hierarchyScope.spec.ts` is red until the key has an entity source and
//!    RU+EN labels.

use strum::IntoEnumIterator;

use super::action::Action;
use super::conditions::unguarded_attribute_branches;
use super::policy::Policy;
use super::resource::ResourceType;

/// Whether a resource type is reachable by a first-party enforcement check today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnforcementStatus {
    /// A first-party endpoint gates on this resource via an `ensure_*_access`
    /// call. Machine-checkable.
    Enforced,
    /// Declared in the vocabulary but not yet reachable by any enforcement check.
    /// Curated (human-reviewed), not test-proven.
    Reserved,
}

/// Governance facts for one resource type. The only constructor is
/// [`resource_governance`]; keeping the struct here (not per call site) is what
/// makes the registry the single source of truth.
#[derive(Debug, Clone, Copy)]
pub struct ResourceGovernance {
    pub status: EnforcementStatus,
    /// Actions a human API token may be granted on this resource, in a stable
    /// display order. Empty = never grantable via PAT.
    pub pat_grantable_actions: &'static [Action],
}

/// The single source of truth for per-resource governance.
///
/// Wildcard-free on purpose: a new [`ResourceType`] variant will not compile
/// until its governance is declared here.
pub fn resource_governance(resource: ResourceType) -> ResourceGovernance {
    use Action::*;
    use EnforcementStatus::*;
    use ResourceType::*;

    match resource {
        ConnectionTarget => ResourceGovernance {
            status: Enforced,
            // `DeviceUsers` is the neutral on-device account plane (video
            // recorders and Linux hosts), governed on the connection target.
            pat_grantable_actions: &[
                Read,
                Connect,
                Observe,
                Execute,
                Update,
                Secret,
                DeviceUsers,
                DelegateCredentials,
            ],
        },
        ConnectionSession => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Observe, Update, Delete],
        },
        ConnectionFilterPreset => ResourceGovernance {
            status: Enforced,
            // Admin curation of shared presets; personal presets are unscoped.
            pat_grantable_actions: &[Update, Delete],
        },
        User => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete],
        },
        Group => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete],
        },
        Role => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete, ManageRoles],
        },
        Policy => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete, ManagePolicies],
        },
        Inventory => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete, Execute, Secret],
        },
        ConfigContext => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete, DelegateCredentials],
        },
        SecretVariable => ResourceGovernance {
            status: Enforced,
            // `Secret` = reveal a value in the UI; `Execute` = export a secret into
            // a playbook run env (gate C3) WITHOUT being able to read it; the CRUD
            // trio manages the named secret identity/metadata (value set/clear stays
            // on the write-only `Secret` route).
            pat_grantable_actions: &[
                Secret,
                Update,
                Read,
                Create,
                Delete,
                Execute,
                DelegateCredentials,
            ],
        },
        AuditEvent => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, ViewAudit],
        },
        Keycloak => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Update],
        },
        Webhook => ResourceGovernance {
            status: Enforced,
            // The subscription routes guard the whole collection with
            // `Read`/`Create`/`Update`/`Delete`; a token may express each of
            // those already-enforced actions, still capped by the issuer's own
            // capability ceiling.
            pat_grantable_actions: &[Read, Create, Update, Delete],
        },
        Assistant => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Update, Execute, ViewAudit],
        },
        AssistantConversation => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[ViewAudit],
        },
        PlaybookProjectRevision => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create],
        },
        PlaybookAssignment => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete],
        },
        PlaybookTargetSet => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete],
        },
        PlaybookRunGroup => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update],
        },
        PlaybookRun => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Update],
        },
        PlaybookSchedule => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete],
        },
        PlaybookArtifact => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read],
        },
        // Machine identities: fully enforced via session RBAC, but deliberately
        // NOT grantable through a human PAT — a token must not mint/revoke machine
        // identities (privilege-escalation channel). Locked by the compliance pin
        // `playbooks_service_principal_security`.
        ServicePrincipal => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[],
        },
        PlaybookExecutionEnvironment => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete],
        },
        PlaybookProject => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete, ExecuteNative],
        },
        PlaybookJobTemplate => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete, Execute, ExecuteNative],
        },
        License => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Update],
        },
        Settings => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Update],
        },
        Branding => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Update],
        },
        ProxyNode => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete],
        },
        Monitoring => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Create, Update, Delete],
        },
        Backup => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[Read, Update],
        },
        // CCTV permissions are intentionally namespaced on the wire as
        // `cctv:<operation>` and scoped per connection target.
        Cctv => ResourceGovernance {
            status: Enforced,
            pat_grantable_actions: &[CctvView, CctvRecordings, CctvExport, CctvSettings, CctvPtz],
        },
    }
}

// ── Constraint attribute vocabulary (ABAC) ──────────────────────────────────
//
// The keys an `attributes` policy constraint may reference, and the resource
// types whose enforcement sites actually populate them. Defining them here (the
// single source of truth) lets: the enforcement site build the same keys, the
// policy write path REJECT an unknown key (so a `role` vs `role_id` typo fails
// loudly instead of silently never matching), and the UI offer the exact set.

pub const ATTR_ROLE_ID: &str = "role_id";
pub const ATTR_SITE_ID: &str = "site_id";
/// The target's site's DIRECT region (`dcim_site.region_id`). Exact-id match:
/// a policy scoped to a parent region does NOT cover sites attached to its
/// child regions — scope on the child region (or on the sites) instead.
pub const ATTR_REGION_ID: &str = "region_id";
pub const ATTR_TENANT_ID: &str = "tenant_id";
pub const ATTR_PLATFORM_ID: &str = "platform_id";
pub const ATTR_CLUSTER_ID: &str = "cluster_id";
pub const ATTR_STATUS: &str = "status";
pub const ATTR_PROTOCOL: &str = "protocol";
/// The canonical content-type token of the resolved inventory row, e.g.
/// `dcim.consoleporttemplate` or `dcim.devicetype` for a parent reference.
pub const ATTR_OBJECT_TYPE: &str = "object_type";
/// Native Tag attachment scope, enforced only for `extras.tag`.
pub const ATTR_OBJECT_TYPES: &str = "object_types";
/// The template row's device-type parent (or the device type of a referenced
/// template). Absent for module-scoped templates and module-only references.
pub const ATTR_DEVICE_TYPE_ID: &str = "device_type_id";
/// The template row's module-type parent. Absent for device-scoped templates
/// and device-only models.
pub const ATTR_MODULE_TYPE_ID: &str = "module_type_id";
/// The persisted inventory-item template parent.
pub const ATTR_PARENT_ID: &str = "parent_id";
/// The manufacturer persisted on an inventory-item template, or on a resolved
/// device-type reference.
pub const ATTR_MANUFACTURER_ID: &str = "manufacturer_id";
/// The power port persisted on a power-outlet template.
pub const ATTR_POWER_PORT_ID: &str = "power_port_id";
/// The bridge interface persisted on an interface template.
pub const ATTR_BRIDGE_ID: &str = "bridge_id";

/// The object-attribute keys a policy constraint may scope on for a resource
/// type — i.e. the keys the enforcement site for that resource actually feeds
/// into the evaluation context. An empty set means attribute scoping is not
/// wired for that resource yet, so an `attributes` constraint there is rejected
/// at write time rather than silently never matching.
///
/// The wildcard default is safe: a resource type with no declared attribute keys
/// simply cannot carry object-attribute constraints (fail-closed), so a newly
/// added resource does not open a gap by omission — it just cannot be
/// attribute-scoped until its enforcement site is wired and it is listed here.
pub fn constraint_attribute_keys(resource: ResourceType) -> &'static [&'static str] {
    use ResourceType::*;
    match resource {
        // Wired by the connect enforcement site. The CCTV
        // write gate feeds the same connection-target attributes into its
        // evaluation context, so cctv policies may scope on the same keys.
        ConnectionTarget | Cctv => &[
            ATTR_ROLE_ID,
            ATTR_SITE_ID,
            ATTR_REGION_ID,
            ATTR_TENANT_ID,
            ATTR_PLATFORM_ID,
            ATTR_CLUSTER_ID,
            ATTR_STATUS,
            ATTR_PROTOCOL,
        ],
        // Wired by the native DCIM component-template and Tag routes. The Tag
        // scope key is restricted to Tag-discriminated branches at policy input.
        //
        // An Inventory attribute constraint MUST include `object_type`
        // (`inventory_attribute_constraints_are_discriminated` enforces it on
        // the policy write path). Without that discriminator a constraint on a
        // class-specific key would silently skip every other Inventory row
        // (whose enforcement sites pass no attributes): an allow would simply
        // not grant, but a deny would silently not fire. Requiring
        // `object_type` keeps a deny scoped to the object class it names.
        Inventory => &[
            ATTR_OBJECT_TYPE,
            ATTR_SITE_ID,
            ATTR_REGION_ID,
            ATTR_TENANT_ID,
            ATTR_STATUS,
            ATTR_OBJECT_TYPES,
            ATTR_DEVICE_TYPE_ID,
            ATTR_MODULE_TYPE_ID,
            ATTR_PARENT_ID,
            ATTR_MANUFACTURER_ID,
            ATTR_ROLE_ID,
            ATTR_POWER_PORT_ID,
            ATTR_BRIDGE_ID,
            // Supplied by native FHRP group and custom-field authorization.
            ATTR_PROTOCOL,
        ],
        _ => &[],
    }
}

/// Whether a typed attribute key may be authored for an adopted content type.
///
/// `object_type` is always allowed. Other keys come from the type's declared
/// typed projection, so a coarse type advertises no attribute authoring even
/// though its intended keys are declared in the registry.
#[must_use]
pub fn inventory_typed_attribute_is_supported(token: &str, key: &str) -> bool {
    inventory_attribute_object_type_is_enforced(token)
        && (key == ATTR_OBJECT_TYPE
            || crate::inventory::domain::content_type::inventory_type_attribute_keys(token)
                .is_some_and(|keys| keys.contains(&key)))
}

/// Inventory attribute constraints must name the resolved object class.
///
/// Component-template, Tag and FHRP-group enforcement supply Inventory
/// attributes. A constraint without `object_type` cannot distinguish a
/// console-port template from any other inventory row on a legacy route, so it
/// is rejected at policy write time instead of becoming an ambiguous or
/// silently-inert deny.
#[must_use]
pub fn inventory_attribute_constraints_are_discriminated(keys: &[String]) -> bool {
    keys.iter().any(|key| key.as_str() == ATTR_OBJECT_TYPE)
}

/// Inventory object class used by native FHRP group and custom-field authorization.
pub const INVENTORY_OBJECT_TYPE_FHRP_GROUP: &str = "ipam.fhrpgroup";

/// The Inventory object types whose own read/write enforcement sites pass
/// object attributes into the policy evaluator.
///
/// The declaration lives with the content-type registry
/// ([`crate::inventory::domain::content_type::INVENTORY_TYPE_POLICIES`]);
/// this function exposes the adopted subset to the policy write path so the
/// vocabulary and the registry cannot drift.
///
/// Component-template entries resolve and forward the row's attributes on item
/// reads, writes and collection filtering. The Tag entry is enforced by its
/// catalogue and membership boundaries. A token declared `Coarse` is a known
/// public entity whose routes supply no row attributes yet: an `object_type`
/// constraint naming it would read as a deny but silently never match, so the
/// write path rejects it until that route is adopted.
#[must_use]
pub fn inventory_attribute_object_types() -> Vec<&'static str> {
    crate::inventory::domain::content_type::INVENTORY_TYPE_POLICIES
        .iter()
        .filter(|policy| {
            policy.scoping == crate::inventory::domain::content_type::TypedScoping::Adopted
        })
        .map(|policy| policy.token)
        .collect()
}

/// True when a policy's `attributes.object_type` value names an Inventory class
/// whose enforcement sites actually supply attributes.
#[must_use]
pub fn inventory_attribute_object_type_is_enforced(value: &str) -> bool {
    crate::inventory::domain::content_type::inventory_typed_scoping_is_adopted(value)
}

/// Whether the public inventory routes expose `action` for this canonical type.
///
/// Unknown types and actions are `false`. A type never inherits `secret` or
/// `execute` from the coarse Inventory resource type.
#[must_use]
pub fn inventory_type_supports_action(token: &str, action: &Action) -> bool {
    crate::inventory::domain::content_type::inventory_type_allows_coarse_action(
        token,
        action.as_str(),
    )
}

#[must_use]
pub fn inventory_type_supports_typed_action(token: &str, action: &Action) -> bool {
    crate::inventory::domain::content_type::inventory_type_policy(token)
        .is_some_and(|policy| policy.typed_actions().contains(&action.as_str()))
}

/// An enabled Inventory policy whose attribute constraints cannot be evaluated
/// faithfully by a typed row projection.
///
/// Only policy ids and attribute-key branches are retained: constraint VALUES
/// are never copied into the diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryAttributeScopingAmbiguity {
    /// Policies with at least one unguarded attribute branch, ascending.
    pub policy_ids: Vec<uuid::Uuid>,
    /// Unguarded attribute-key branches, sorted and deduplicated.
    pub branches: Vec<Vec<String>>,
}

impl std::fmt::Display for InventoryAttributeScopingAmbiguity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ids = self
            .policy_ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let branches = self
            .branches
            .iter()
            .map(|keys| format!("[{}]", keys.join(", ")))
            .collect::<Vec<_>>()
            .join(" ");
        write!(
            formatter,
            "inventory attribute constraints are ambiguous for policies {ids}: {branches} \
             (each attribute branch needs its own supported `object_type` discriminator)"
        )
    }
}

impl std::error::Error for InventoryAttributeScopingAmbiguity {}

/// Classify the enabled Inventory legs a typed projection is about to enforce.
///
/// A leg is ambiguous when it is enabled, applies to [`ResourceType::Inventory`],
/// carries one of `relevant_actions`, and contains an attribute branch without a
/// supported `object_type` discriminator (the same grammar the policy write path
/// rejects). Disabled policies, policies outside `relevant_actions`, policies
/// without Inventory in `resource_types`, and branches made only of request
/// context keys (`subject_id`, `resource_type`, `resource_id`) are ignored: they
/// are not ambiguous Inventory object attributes.
///
/// This overload applies the authoring contract: only a type whose typed scoping
/// is adopted counts as a supported discriminator.
///
/// This is a pure preflight; it reads no storage and rewrites nothing.
pub fn classify_inventory_attribute_scoping(
    policies: &[Policy],
    relevant_actions: &[Action],
) -> Result<(), InventoryAttributeScopingAmbiguity> {
    classify_inventory_attribute_scoping_with(policies, relevant_actions, &|token| {
        inventory_attribute_object_type_is_enforced(token)
    })
}

/// Classify with an explicit discriminator predicate.
///
/// A compiler that knows the canonical row types can pass the registry-known
/// predicate: a branch guarded by any declared public content type is
/// explainable even before its typed authoring is adopted.
pub fn classify_inventory_attribute_scoping_with(
    policies: &[Policy],
    relevant_actions: &[Action],
    is_supported_object_type: &dyn Fn(&str) -> bool,
) -> Result<(), InventoryAttributeScopingAmbiguity> {
    use std::collections::BTreeSet;

    let mut policy_ids = BTreeSet::new();
    let mut branches = BTreeSet::new();
    for policy in policies {
        if !policy.enabled
            || !policy.resource_types.contains(&ResourceType::Inventory)
            || !policy
                .actions
                .iter()
                .any(|action| relevant_actions.contains(action))
        {
            continue;
        }
        let Some(constraints) = policy.constraints.as_ref() else {
            continue;
        };
        let unguarded = unguarded_attribute_branches(constraints, is_supported_object_type);
        let unguarded: Vec<Vec<String>> = unguarded
            .into_iter()
            .filter(|keys| !request_context_branch(keys))
            .collect();
        if unguarded.is_empty() {
            continue;
        }
        policy_ids.insert(policy.id);
        for keys in unguarded {
            branches.insert(keys);
        }
    }
    if policy_ids.is_empty() {
        return Ok(());
    }
    Err(InventoryAttributeScopingAmbiguity {
        policy_ids: policy_ids.into_iter().collect(),
        branches: branches.into_iter().collect(),
    })
}

/// A branch whose every key is resolved from the request or row id context, not
/// from inventory object attributes; it needs no `object_type` discriminator.
fn request_context_branch(keys: &[String]) -> bool {
    keys.iter()
        .all(|key| matches!(key.as_str(), "subject_id" | "resource_type" | "resource_id"))
}

/// The union of attribute keys valid for a policy spanning these resource types.
pub fn allowed_constraint_attribute_keys(
    resource_types: &[ResourceType],
) -> std::collections::HashSet<&'static str> {
    resource_types
        .iter()
        .flat_map(|resource| constraint_attribute_keys(resource.clone()))
        .copied()
        .collect()
}

/// The PAT scope catalog, derived from the registry. Iterates resources in
/// declaration order (`EnumIter`) and expands each resource's grantable actions,
/// so a resource whose governance changes automatically updates the catalog.
pub fn pat_grantable_pairs() -> Vec<(Action, ResourceType)> {
    let mut pairs = Vec::new();
    for resource in ResourceType::iter() {
        let governance = resource_governance(resource.clone());
        for action in governance.pat_grantable_actions {
            pairs.push((action.clone(), resource.clone()));
        }
    }
    pairs
}

/// Canonical PAT scope value. CCTV reverses the generic order intentionally:
/// `cctv:<operation>`; all other resources remain `<action>:<resource>`.
#[must_use]
pub fn pat_scope_wire_value(action: &Action, resource: &ResourceType) -> String {
    if resource == &ResourceType::Cctv && action.is_cctv_permission() {
        format!("cctv:{}", action.as_str())
    } else {
        format!("{}:{}", action.as_str(), resource.as_str())
    }
}

/// Whether an Action may be paired with this ResourceType.
#[must_use]
pub fn is_valid_permission_pair(action: &Action, resource: &ResourceType) -> bool {
    action.is_cctv_permission() == (resource == &ResourceType::Cctv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Public PAT grant contract. Intentional grant changes update this fixture
    /// in the same reviewed diff; the registry must reproduce the complete set.
    const PINNED_PAT_CATALOG: &[(Action, ResourceType)] = &[
        (Action::Read, ResourceType::ConnectionTarget),
        (Action::Connect, ResourceType::ConnectionTarget),
        (Action::Observe, ResourceType::ConnectionTarget),
        (Action::Execute, ResourceType::ConnectionTarget),
        (Action::Update, ResourceType::ConnectionTarget),
        (Action::Secret, ResourceType::ConnectionTarget),
        (Action::DeviceUsers, ResourceType::ConnectionTarget),
        (Action::Read, ResourceType::ConnectionSession),
        (Action::Observe, ResourceType::ConnectionSession),
        (Action::Create, ResourceType::ConnectionSession),
        (Action::Update, ResourceType::ConnectionSession),
        (Action::Delete, ResourceType::ConnectionSession),
        (Action::Read, ResourceType::Inventory),
        (Action::Create, ResourceType::Inventory),
        (Action::Update, ResourceType::Inventory),
        (Action::Delete, ResourceType::Inventory),
        (Action::Execute, ResourceType::Inventory),
        (Action::Secret, ResourceType::Inventory),
        (Action::Read, ResourceType::ConfigContext),
        (Action::Create, ResourceType::ConfigContext),
        (Action::Update, ResourceType::ConfigContext),
        (Action::Delete, ResourceType::ConfigContext),
        (Action::Read, ResourceType::User),
        (Action::Create, ResourceType::User),
        (Action::Update, ResourceType::User),
        (Action::Delete, ResourceType::User),
        (Action::Read, ResourceType::Group),
        (Action::Create, ResourceType::Group),
        (Action::Update, ResourceType::Group),
        (Action::Delete, ResourceType::Group),
        (Action::Read, ResourceType::Role),
        (Action::Create, ResourceType::Role),
        (Action::Update, ResourceType::Role),
        (Action::Delete, ResourceType::Role),
        (Action::ManageRoles, ResourceType::Role),
        (Action::Read, ResourceType::Policy),
        (Action::Create, ResourceType::Policy),
        (Action::Update, ResourceType::Policy),
        (Action::Delete, ResourceType::Policy),
        (Action::ManagePolicies, ResourceType::Policy),
        (Action::Read, ResourceType::AuditEvent),
        (Action::ViewAudit, ResourceType::AuditEvent),
        (Action::Read, ResourceType::Keycloak),
        (Action::Update, ResourceType::Keycloak),
        (Action::Secret, ResourceType::SecretVariable),
        (Action::Update, ResourceType::SecretVariable),
        (Action::Read, ResourceType::SecretVariable),
        (Action::Create, ResourceType::SecretVariable),
        (Action::Delete, ResourceType::SecretVariable),
        (Action::Execute, ResourceType::SecretVariable),
        (Action::Read, ResourceType::Webhook),
        (Action::Create, ResourceType::Webhook),
        (Action::Update, ResourceType::Webhook),
        (Action::Delete, ResourceType::Webhook),
        (Action::Read, ResourceType::PlaybookProjectRevision),
        (Action::Create, ResourceType::PlaybookProjectRevision),
        (Action::Read, ResourceType::PlaybookAssignment),
        (Action::Create, ResourceType::PlaybookAssignment),
        (Action::Update, ResourceType::PlaybookAssignment),
        (Action::Delete, ResourceType::PlaybookAssignment),
        (Action::Read, ResourceType::PlaybookTargetSet),
        (Action::Create, ResourceType::PlaybookTargetSet),
        (Action::Update, ResourceType::PlaybookTargetSet),
        (Action::Delete, ResourceType::PlaybookTargetSet),
        (Action::Read, ResourceType::PlaybookRunGroup),
        (Action::Create, ResourceType::PlaybookRunGroup),
        (Action::Update, ResourceType::PlaybookRunGroup),
        (Action::Read, ResourceType::PlaybookRun),
        (Action::Update, ResourceType::PlaybookRun),
        (Action::Read, ResourceType::PlaybookSchedule),
        (Action::Create, ResourceType::PlaybookSchedule),
        (Action::Update, ResourceType::PlaybookSchedule),
        (Action::Delete, ResourceType::PlaybookSchedule),
        (Action::Read, ResourceType::PlaybookArtifact),
        (Action::Read, ResourceType::PlaybookExecutionEnvironment),
        (Action::Create, ResourceType::PlaybookExecutionEnvironment),
        (Action::Update, ResourceType::PlaybookExecutionEnvironment),
        (Action::Delete, ResourceType::PlaybookExecutionEnvironment),
        (Action::Read, ResourceType::PlaybookProject),
        (Action::Create, ResourceType::PlaybookProject),
        (Action::Update, ResourceType::PlaybookProject),
        (Action::Delete, ResourceType::PlaybookProject),
        (Action::Read, ResourceType::PlaybookJobTemplate),
        (Action::Create, ResourceType::PlaybookJobTemplate),
        (Action::Update, ResourceType::PlaybookJobTemplate),
        (Action::Delete, ResourceType::PlaybookJobTemplate),
        (Action::Execute, ResourceType::PlaybookJobTemplate),
        (Action::ExecuteNative, ResourceType::PlaybookJobTemplate),
        (Action::ExecuteNative, ResourceType::PlaybookProject),
        (Action::DelegateCredentials, ResourceType::ConnectionTarget),
        (Action::DelegateCredentials, ResourceType::ConfigContext),
        (Action::DelegateCredentials, ResourceType::SecretVariable),
        (Action::Read, ResourceType::Monitoring),
        (Action::Create, ResourceType::Monitoring),
        (Action::Update, ResourceType::Monitoring),
        (Action::Delete, ResourceType::Monitoring),
        (Action::Read, ResourceType::ProxyNode),
        (Action::Create, ResourceType::ProxyNode),
        (Action::Update, ResourceType::ProxyNode),
        (Action::Delete, ResourceType::ProxyNode),
        (Action::Read, ResourceType::Settings),
        (Action::Update, ResourceType::Settings),
        (Action::Update, ResourceType::Branding),
        (Action::Read, ResourceType::License),
        (Action::Update, ResourceType::License),
        (Action::Read, ResourceType::Backup),
        (Action::Update, ResourceType::Backup),
        (Action::Read, ResourceType::Assistant),
        (Action::Update, ResourceType::Assistant),
        (Action::Execute, ResourceType::Assistant),
        (Action::ViewAudit, ResourceType::Assistant),
        (Action::ViewAudit, ResourceType::AssistantConversation),
        (Action::Update, ResourceType::ConnectionFilterPreset),
        (Action::Delete, ResourceType::ConnectionFilterPreset),
        (Action::CctvView, ResourceType::Cctv),
        (Action::CctvRecordings, ResourceType::Cctv),
        (Action::CctvExport, ResourceType::Cctv),
        (Action::CctvSettings, ResourceType::Cctv),
        (Action::CctvPtz, ResourceType::Cctv),
    ];

    #[test]
    fn derived_catalog_reproduces_the_pinned_pat_catalog_exactly() {
        let derived: HashSet<(Action, ResourceType)> = pat_grantable_pairs().into_iter().collect();
        let pinned: HashSet<(Action, ResourceType)> = PINNED_PAT_CATALOG.iter().cloned().collect();
        assert_eq!(
            PINNED_PAT_CATALOG.len(),
            pinned.len(),
            "the pinned catalog must include the five canonical cctv:* scopes \
             plus device_users:connection_target and secret:inventory"
        );
        assert_eq!(
            derived, pinned,
            "registry-derived PAT catalog diverged from the pinned set"
        );
    }

    #[test]
    fn cctv_pat_catalog_uses_only_namespaced_operations() {
        let cctv_actions = pat_grantable_pairs()
            .into_iter()
            .filter_map(|(action, resource)| (resource == ResourceType::Cctv).then_some(action))
            .collect::<Vec<_>>();
        assert_eq!(
            cctv_actions,
            vec![
                Action::CctvView,
                Action::CctvRecordings,
                Action::CctvExport,
                Action::CctvSettings,
                Action::CctvPtz,
            ]
        );
        assert_eq!(
            pat_scope_wire_value(&Action::CctvExport, &ResourceType::Cctv),
            "cctv:export"
        );
        // The neutral device-users grant rides the connection target, not CCTV.
        assert_eq!(
            pat_scope_wire_value(&Action::DeviceUsers, &ResourceType::ConnectionTarget),
            "device_users:connection_target"
        );
        assert!(is_valid_permission_pair(
            &Action::DeviceUsers,
            &ResourceType::ConnectionTarget
        ));
        assert!(!is_valid_permission_pair(
            &Action::CctvExport,
            &ResourceType::ConnectionTarget
        ));
        assert!(!is_valid_permission_pair(
            &Action::Read,
            &ResourceType::Cctv
        ));
    }

    #[test]
    fn no_pat_scope_targets_a_reserved_resource() {
        for (action, resource) in pat_grantable_pairs() {
            assert_eq!(
                resource_governance(resource.clone()).status,
                EnforcementStatus::Enforced,
                "reserved resource {resource:?} must not be PAT-grantable (action {action:?})"
            );
        }
    }

    #[test]
    fn resource_all_matches_enum_iter() {
        assert_eq!(
            ResourceType::ALL.to_vec(),
            ResourceType::iter().collect::<Vec<_>>(),
            "ResourceType::ALL drifted from the enum; regenerate it from the variants"
        );
    }

    #[test]
    fn action_all_matches_enum_iter() {
        assert_eq!(
            Action::ALL.to_vec(),
            Action::iter().collect::<Vec<_>>(),
            "Action::ALL drifted from the enum; regenerate it from the variants"
        );
    }

    #[test]
    fn resource_parse_roundtrips_every_variant() {
        for resource in ResourceType::iter() {
            assert_eq!(
                ResourceType::parse(resource.as_str()),
                Some(resource.clone()),
                "parse() has no arm for {resource:?} (as_str = {})",
                resource.as_str()
            );
        }
    }

    /// Extract a top-level component-schema string enum's values from the
    /// OpenAPI yaml (the `    <Name>:` block's `enum:` list). Whitespace-based,
    /// matching the two-space component indentation utoipa emits.
    fn contract_enum_values(yaml: &str, schema_name: &str) -> Vec<String> {
        let header = format!("\n    {schema_name}:\n");
        let start = yaml
            .find(&header)
            .unwrap_or_else(|| panic!("schema `{schema_name}` not found in contract"));
        let after = &yaml[start + header.len()..];
        let enum_at = after
            .find("      enum:\n")
            .unwrap_or_else(|| panic!("schema `{schema_name}` has no enum block"));
        let mut values = Vec::new();
        for line in after[enum_at + "      enum:\n".len()..].lines() {
            if let Some(value) = line.strip_prefix("      - ") {
                values.push(value.trim().to_string());
            } else {
                break;
            }
        }
        values
    }

    fn wire_form<T: serde::Serialize>(value: &T) -> String {
        serde_json::to_string(value)
            .expect("serialize")
            .trim_matches('"')
            .to_string()
    }

    /// Anti-drift gate: the OpenAPI contract's Action/ResourceType enums must
    /// exactly match the Rust enums. Adding a variant compiles (the registry
    /// match forces that), but if `dump-openapi` was not re-run the contract —
    /// and every consumer generated from it (frontend types, the policy editor,
    /// docs) — silently drifts. This fails loudly until the contract is
    /// regenerated.
    #[test]
    fn contract_enums_match_the_rust_vocabulary() {
        let yaml = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../apps/api/contracts/piping.openapi.yaml"
        ))
        .expect("read openapi contract");

        let contract_resources: HashSet<String> = contract_enum_values(&yaml, "ResourceType")
            .into_iter()
            .collect();
        let rust_resources: HashSet<String> = ResourceType::iter().map(|r| wire_form(&r)).collect();
        assert_eq!(
            contract_resources, rust_resources,
            "ResourceType contract enum drifted from the Rust enum — re-run \
             `cargo run --bin dump-openapi > contracts/piping.openapi.yaml`"
        );

        let contract_actions: HashSet<String> =
            contract_enum_values(&yaml, "Action").into_iter().collect();
        let rust_actions: HashSet<String> = Action::iter().map(|a| wire_form(&a)).collect();
        assert_eq!(
            contract_actions, rust_actions,
            "Action contract enum drifted from the Rust enum — re-run \
             `cargo run --bin dump-openapi > contracts/piping.openapi.yaml`"
        );
    }
}

#[cfg(test)]
mod attribute_vocabulary_tests {
    use super::*;
    use crate::access_control::domain::policy::PolicyEffect;

    #[test]
    fn connection_target_and_inventory_are_attribute_scopable() {
        assert!(constraint_attribute_keys(ResourceType::ConnectionTarget).contains(&ATTR_ROLE_ID));
        assert!(constraint_attribute_keys(ResourceType::ConnectionTarget).contains(&ATTR_PROTOCOL));
        // Component-template routes resolve these keys; the object_type
        // discriminator is mandatory on the policy write path.
        let inventory = constraint_attribute_keys(ResourceType::Inventory);
        for key in [
            ATTR_OBJECT_TYPE,
            ATTR_DEVICE_TYPE_ID,
            ATTR_MODULE_TYPE_ID,
            ATTR_PARENT_ID,
            ATTR_MANUFACTURER_ID,
            ATTR_ROLE_ID,
            ATTR_POWER_PORT_ID,
            ATTR_BRIDGE_ID,
            ATTR_PROTOCOL,
        ] {
            assert!(inventory.contains(&key), "missing inventory key {key}");
        }
        assert!(inventory.contains(&ATTR_SITE_ID));
        // The FHRP group site forwards its stored facets, so its class is a
        // supported discriminator rather than an inert one.
        assert!(inventory_attribute_object_type_is_enforced(
            INVENTORY_OBJECT_TYPE_FHRP_GROUP
        ));
        // Not wired at other enforcement sites → no attribute scoping.
        assert!(constraint_attribute_keys(ResourceType::PlaybookJobTemplate).is_empty());
    }

    #[test]
    fn inventory_attribute_constraints_require_the_object_type_discriminator() {
        assert!(!inventory_attribute_constraints_are_discriminated(&[
            ATTR_DEVICE_TYPE_ID.to_string(),
        ]));
        assert!(inventory_attribute_constraints_are_discriminated(&[
            ATTR_DEVICE_TYPE_ID.to_string(),
            ATTR_OBJECT_TYPE.to_string(),
        ]));
    }

    #[test]
    fn adopted_inventory_object_types_accept_typed_constraints() {
        let adopted = inventory_attribute_object_types();
        assert!(
            adopted.contains(&"dcim.interfacetemplate"),
            "component templates must accept a typed object_type"
        );
        assert!(
            adopted.contains(&"extras.tag"),
            "the native Tag scope must accept a typed object_type"
        );
        for token in adopted {
            assert!(
                inventory_attribute_object_type_is_enforced(token),
                "declared token {token} must be enforced"
            );
        }
    }

    #[test]
    fn known_public_types_without_a_typed_projection_stay_coarse() {
        // These known types still have no adopted typed row projection.
        for token in ["dcim.devicetype", "dcim.manufacturer", "dcim.rack"] {
            assert!(
                !inventory_attribute_object_type_is_enforced(token),
                "{token} has no adopted typed row projection yet"
            );
        }
        assert!(!inventory_attribute_object_type_is_enforced(""));
        assert!(!inventory_attribute_object_type_is_enforced(
            "dcim.not-a-type"
        ));
    }

    #[test]
    fn inventory_actions_never_inherit_from_the_coarse_resource_type() {
        assert!(inventory_type_supports_action("dcim.device", &Action::Read));
        assert!(inventory_type_supports_action(
            "tenancy.tenant",
            &Action::Read
        ));
        for action in [Action::Secret, Action::Execute] {
            assert!(
                !inventory_type_supports_action("dcim.device", &action),
                "{action:?} must not be declared for a content type"
            );
        }
        assert!(!inventory_type_supports_action(
            "dcim.not-a-type",
            &Action::Read
        ));
        // Registered but undeclared: coverage derives from the registry.
        assert!(inventory_type_supports_action("dcim.rack", &Action::Read));
        assert!(!inventory_type_supports_action("", &Action::Read));
    }

    #[test]
    fn adopted_types_advertise_only_their_declared_attribute_keys() {
        assert!(inventory_typed_attribute_is_supported(
            "dcim.consoleporttemplate",
            ATTR_OBJECT_TYPE
        ));
        assert!(inventory_typed_attribute_is_supported(
            "dcim.consoleporttemplate",
            ATTR_DEVICE_TYPE_ID
        ));
        assert!(!inventory_typed_attribute_is_supported(
            "dcim.consoleporttemplate",
            ATTR_BRIDGE_ID
        ));
        assert!(inventory_typed_attribute_is_supported(
            "extras.tag",
            ATTR_OBJECT_TYPES
        ));
        for key in [ATTR_OBJECT_TYPE, ATTR_SITE_ID] {
            assert!(inventory_typed_attribute_is_supported("dcim.device", key));
        }
        assert!(inventory_type_supports_typed_action(
            "dcim.device",
            &Action::Read
        ));
        assert!(!inventory_type_supports_typed_action(
            "dcim.device",
            &Action::Update
        ));
        assert!(!inventory_typed_attribute_is_supported(
            "dcim.not-a-type",
            ATTR_OBJECT_TYPE
        ));
    }

    #[test]
    fn compile_classifier_accepts_registered_discriminators() {
        let policy = ambiguity_policy(
            9,
            vec![Action::Read],
            vec![ResourceType::Inventory],
            Some(serde_json::json!({
                "attributes": {"object_type": "dcim.device", "role_id": "r1"}
            })),
        );
        // Read authoring and the compiler agree on the adopted discriminator.
        assert!(
            classify_inventory_attribute_scoping(std::slice::from_ref(&policy), &[Action::Read])
                .is_ok()
        );
        assert!(
            classify_inventory_attribute_scoping_with(
                std::slice::from_ref(&policy),
                &[Action::Read],
                &|token| crate::inventory::domain::content_type::inventory_type_policy(token)
                    .is_some(),
            )
            .is_ok()
        );
    }

    #[test]
    fn every_adopted_type_key_is_authorable_for_inventory() {
        let union = constraint_attribute_keys(ResourceType::Inventory);
        for policy in crate::inventory::domain::content_type::INVENTORY_TYPE_POLICIES {
            if policy.scoping != crate::inventory::domain::content_type::TypedScoping::Adopted {
                continue;
            }
            for key in policy.attribute_keys {
                assert!(
                    union.contains(key),
                    "adopted type {} declares key {key}, but the Inventory authoring \
                     vocabulary does not accept it",
                    policy.token
                );
            }
        }
    }

    fn ambiguity_policy(
        id: u128,
        actions: Vec<Action>,
        resource_types: Vec<ResourceType>,
        constraints: Option<serde_json::Value>,
    ) -> Policy {
        Policy {
            id: uuid::Uuid::from_u128(id),
            name: "ambiguous".to_string(),
            description: None,
            effect: PolicyEffect::Allow,
            actions,
            resource_types,
            constraints,
            subjects: Vec::new(),
            resources: vec!["*".to_string()],
            enabled: true,
        }
    }

    #[test]
    fn ambiguous_inventory_branch_names_the_policy_without_its_values() {
        let policy = ambiguity_policy(
            7,
            vec![Action::Read],
            vec![ResourceType::Inventory],
            Some(serde_json::json!({
                "attributes": {"role_id": "CANARY-constraint-value"}
            })),
        );
        let error = classify_inventory_attribute_scoping(&[policy], &[Action::Read]).unwrap_err();
        assert_eq!(error.policy_ids, vec![uuid::Uuid::from_u128(7)]);
        assert_eq!(error.branches, vec![vec!["role_id".to_string()]]);
        let rendered = error.to_string();
        assert!(rendered.contains(&uuid::Uuid::from_u128(7).to_string()));
        assert!(
            !rendered.contains("CANARY-constraint-value"),
            "the diagnostic must not copy constraint values"
        );
    }

    #[test]
    fn disabled_and_unrelated_inventory_policies_are_ignored() {
        let constraints = Some(serde_json::json!({"attributes": {"role_id": "r1"}}));
        let mut disabled = ambiguity_policy(
            1,
            vec![Action::Read],
            vec![ResourceType::Inventory],
            constraints.clone(),
        );
        disabled.enabled = false;
        let mismatched_action = ambiguity_policy(
            2,
            vec![Action::Update],
            vec![ResourceType::Inventory],
            constraints.clone(),
        );
        let outside_inventory = ambiguity_policy(
            3,
            vec![Action::Read],
            vec![ResourceType::ConnectionTarget],
            constraints,
        );
        assert!(
            classify_inventory_attribute_scoping(
                &[disabled, mismatched_action, outside_inventory],
                &[Action::Read],
            )
            .is_ok(),
            "disabled, action-mismatched and non-Inventory policies stay untouched"
        );
    }

    #[test]
    fn request_context_branches_are_not_inventory_object_attributes() {
        let request_context = ambiguity_policy(
            4,
            vec![Action::Read],
            vec![ResourceType::Inventory],
            Some(serde_json::json!({
                "attributes": {"subject_id": "s1", "resource_type": "inventory", "resource_id": "inventory:1"}
            })),
        );
        assert!(classify_inventory_attribute_scoping(&[request_context], &[Action::Read]).is_ok());
    }

    #[test]
    fn guarded_branches_pass_and_one_unguarded_or_branch_is_named() {
        let guarded = ambiguity_policy(
            5,
            vec![Action::Read],
            vec![ResourceType::Inventory],
            Some(serde_json::json!({
                "attributes": {
                    "object_type": "dcim.interfacetemplate",
                    "device_type_id": "d1"
                }
            })),
        );
        assert!(classify_inventory_attribute_scoping(&[guarded], &[Action::Read]).is_ok());

        let split = ambiguity_policy(
            6,
            vec![Action::Read],
            vec![ResourceType::Inventory],
            Some(serde_json::json!({"or": [
                {"attributes": {
                    "object_type": "dcim.interfacetemplate",
                    "device_type_id": "d1"
                }},
                {"attributes": {"role_id": "r1"}}
            ]})),
        );
        let error = classify_inventory_attribute_scoping(&[split], &[Action::Read]).unwrap_err();
        assert_eq!(error.policy_ids, vec![uuid::Uuid::from_u128(6)]);
        assert_eq!(error.branches, vec![vec!["role_id".to_string()]]);
    }

    #[test]
    fn a_coarse_public_type_is_not_a_supported_discriminator() {
        // `dcim.rack` is a known public type, but its typed projection is not
        // adopted, so a constraint naming it is still ambiguous.
        let policy = ambiguity_policy(
            8,
            vec![Action::Read],
            vec![ResourceType::Inventory],
            Some(serde_json::json!({
                "attributes": {"object_type": "dcim.rack", "role_id": "r1"}
            })),
        );
        let error = classify_inventory_attribute_scoping(&[policy], &[Action::Read]).unwrap_err();
        assert_eq!(error.policy_ids, vec![uuid::Uuid::from_u128(8)]);
    }

    #[test]
    fn allowed_keys_is_the_union_over_resource_types() {
        let allowed = allowed_constraint_attribute_keys(&[
            ResourceType::ConnectionTarget,
            ResourceType::PlaybookJobTemplate,
        ]);
        assert!(allowed.contains(ATTR_SITE_ID));
        assert!(allowed.contains(ATTR_PROTOCOL));
        let none = allowed_constraint_attribute_keys(&[ResourceType::PlaybookJobTemplate]);
        assert!(none.is_empty());
    }
}
