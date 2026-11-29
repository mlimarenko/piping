//! Row-level visibility predicate for connection targets.
//!
//! A LIST endpoint that returns connection-target rows (devices / virtual
//! machines) must show a caller only the rows their `Read × CONNECTION_TARGET`
//! policies allow — attribute-constrained visibility of ROWS, not an all-or-
//! nothing gate on the whole list. This module compiles a subject's resolved
//! `Read × CONNECTION_TARGET` policy set into one boolean predicate over a row's
//! inventory facets, with two faithful renderings:
//!
//! * [`VisibilityPredicate::matches`] — pure in-memory evaluation, used to prove
//!   fidelity against the real policy engine and as a fallback.
//! * an SQL rendering (in the inventory infrastructure layer) that walks the
//!   same AST — so the database filters rows exactly as the engine would decide.
//!
//! Semantics mirror [`crate::access_control::domain::policy_evaluation`]:
//! deny-override, default-deny. Visibility =
//! `OR(allow legs) AND NOT OR(deny legs)`, where each leg is
//! `resource-id match AND constraint match`. Request-scoped conditions
//! (`ip_range` / `time_window`) are pre-evaluated ONCE against the request
//! context (they are identical for every row); object-attribute conditions
//! become per-row column comparisons.
//!
//! Faithfulness note (the reason the two renderings can diverge): a negated
//! equality over a NULL column is three-valued in SQL. The SQL renderer must
//! push negation to the leaves (De Morgan) and emit `col IS DISTINCT FROM $`
//! for a negated equality, never `NOT (col = $)`. This module's `matches` is
//! two-valued and is the reference; the DB-backed fidelity test pins the two
//! together.
//!
//! Typed Inventory projections: [`compile_typed_inventory_visibility`] compiles
//! the same predicate for rows that all carry one canonical public content type.
//! There, an `attributes.object_type` constraint is a constant comparison with
//! that type instead of an unconditional non-match, and an attribute the
//! projection does not supply is *unrepresentable* ([`UnsupportedHostVisibility`])
//! rather than `Never`: a `Never` deny branch would be negated into "every row
//! allowed".
//!
//! [`compile_typed_inventory_visibility_with_attributes`] extends that projection
//! with declared JSON row attributes (component-template parents, a tag's
//! `object_types`). Those become [`VisibilityPredicate::InventoryAttributeEq`]
//! and reproduce the engine's exact `serde_json::Value` equality, including
//! absence-vs-null and array order. Only the Inventory compiler produces that
//! leaf; connection-target and custom-field projections never carry row JSON.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::access_control::domain::action::Action;
use crate::access_control::domain::conditions::{
    Condition, ConditionExpression, evaluate_constraints, parse_constraints,
};
use crate::access_control::domain::policy::{Policy, PolicyEffect};
use crate::access_control::domain::resource::{
    ResourceType, matches_resource_pattern, resource_pattern_is_valid,
};
use crate::access_control::domain::vocabulary::{
    ATTR_CLUSTER_ID, ATTR_OBJECT_TYPE, ATTR_PLATFORM_ID, ATTR_REGION_ID, ATTR_ROLE_ID,
    ATTR_SITE_ID, ATTR_STATUS, ATTR_TENANT_ID, InventoryAttributeScopingAmbiguity,
    classify_inventory_attribute_scoping_with,
};
use crate::inventory::domain::content_type;

/// A connection-target facet a policy constraint may scope on. Maps 1:1 to a row
/// column in every read-model (both UNION branches expose these). `protocol` is
/// intentionally NOT a facet: a list row has no protocol, so a protocol-keyed
/// attribute constraint can never match a row (fail-closed, like the per-target
/// enforcement site treats an absent facet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Facet {
    RoleId,
    SiteId,
    /// The row's site's direct region — not a physical row column; the SQL
    /// rendering resolves it via a scalar subquery over `dcim_site`.
    RegionId,
    TenantId,
    PlatformId,
    ClusterId,
    Status,
}

impl Facet {
    pub fn from_attribute_key(key: &str) -> Option<Self> {
        match key {
            ATTR_ROLE_ID => Some(Facet::RoleId),
            ATTR_SITE_ID => Some(Facet::SiteId),
            ATTR_REGION_ID => Some(Facet::RegionId),
            ATTR_TENANT_ID => Some(Facet::TenantId),
            ATTR_PLATFORM_ID => Some(Facet::PlatformId),
            ATTR_CLUSTER_ID => Some(Facet::ClusterId),
            ATTR_STATUS => Some(Facet::Status),
            // `protocol` and any unknown key have no row column → never matches.
            _ => None,
        }
    }
}

/// The facet values of a single row, as the STRING forms a policy constraint
/// compares against (UUIDs as their canonical lowercase string, status as its
/// raw text) — exactly what the enforcement-site attribute map carries, so
/// `matches` reproduces the engine's `==` on the evaluation context.
#[derive(Debug, Clone, Default)]
pub struct RowFacets {
    pub id: String,
    pub role_id: Option<String>,
    pub site_id: Option<String>,
    pub region_id: Option<String>,
    pub tenant_id: Option<String>,
    pub platform_id: Option<String>,
    pub cluster_id: Option<String>,
    pub status: Option<String>,
    /// The row's canonical inventory content type (`dcim.device`,
    /// `virtualization.virtualmachine`, `dcim.site`, …). `None` when the row
    /// carries no inventory type; an `object_type` constraint then never matches.
    pub object_type: Option<String>,
    /// The row's JSON attribute object exactly as the typed enforcement site
    /// passes it to the policy engine (`to_jsonb(row)` for component templates,
    /// the serialized tag scope for `extras.tag`). Only keys a typed projection
    /// explicitly declares participate; an absent key stays distinguishable from
    /// a key present with JSON null, because the engine compares
    /// `serde_json::Value` exactly.
    pub inventory_attributes: BTreeMap<String, Value>,
}

impl RowFacets {
    fn facet(&self, facet: Facet) -> Option<&str> {
        match facet {
            Facet::RoleId => self.role_id.as_deref(),
            Facet::SiteId => self.site_id.as_deref(),
            Facet::RegionId => self.region_id.as_deref(),
            Facet::TenantId => self.tenant_id.as_deref(),
            Facet::PlatformId => self.platform_id.as_deref(),
            Facet::ClusterId => self.cluster_id.as_deref(),
            Facet::Status => self.status.as_deref(),
        }
    }
}

/// A compiled visibility predicate. Public so the infrastructure SQL renderer can
/// walk it; construct only via [`compile_connection_target_visibility`].
#[derive(Debug, Clone, PartialEq)]
pub enum VisibilityPredicate {
    /// Every row is visible — the caller should skip filtering entirely.
    Always,
    /// No row is visible — the caller should return an empty result (or 403 on a
    /// connection-target-typed endpoint, where zero read grants means no access).
    Never,
    /// `facet == value` (value is the constraint's string form).
    Eq {
        facet: Facet,
        value: String,
    },
    /// The attribute is present with JSON null, represented by a NULL column.
    IsNull {
        facet: Facet,
    },
    /// The row's canonical inventory content type equals `value`, compared to
    /// the row's actual `object_type` value. Used by a mixed-row Inventory
    /// projection (hosts, connection targets, search subjects) where every row
    /// carries its own type instead of a compile-time constant.
    ObjectTypeEq {
        value: String,
    },
    /// Exact `serde_json::Value` equality between one declared Inventory row
    /// attribute and the policy constraint value. This is the row-level form of
    /// the engine's `context_value == value`: a JSON null only matches a key
    /// that is present with null, and an array compares element by element in
    /// order. Only an Inventory typed projection that explicitly supplies the
    /// key can produce this leaf; the connection-target compiler never does.
    InventoryAttributeEq {
        key: String,
        value: Value,
    },
    /// Resource pattern matched against `connection_target:<id>`. The canonical
    /// matcher still evaluates an unqualified pattern against the bare row id.
    IdMatch {
        pattern: String,
    },
    /// Resource pattern matched against the canonical `inventory:<id>` request.
    InventoryIdMatch {
        pattern: String,
    },
    /// Exact equality against the canonical request's `resource_id` attribute.
    InventoryIdEq {
        value: String,
    },
    And(Vec<VisibilityPredicate>),
    Or(Vec<VisibilityPredicate>),
    Not(Box<VisibilityPredicate>),
}

impl VisibilityPredicate {
    /// True when the predicate admits every row — the caller can skip filtering.
    pub fn is_always(&self) -> bool {
        matches!(self, VisibilityPredicate::Always)
    }

    /// True when the predicate admits no row — the caller can short-circuit.
    pub fn is_never(&self) -> bool {
        matches!(self, VisibilityPredicate::Never)
    }

    /// Two-valued reference evaluation of the predicate against a row. This is the
    /// authority the SQL rendering must reproduce.
    pub fn matches(&self, row: &RowFacets) -> bool {
        match self {
            VisibilityPredicate::Always => true,
            VisibilityPredicate::Never => false,
            VisibilityPredicate::Eq { facet, value } => row.facet(*facet) == Some(value.as_str()),
            VisibilityPredicate::ObjectTypeEq { value } => {
                row.object_type.as_deref() == Some(value.as_str())
            }
            VisibilityPredicate::InventoryAttributeEq { key, value } => {
                row.inventory_attributes.get(key) == Some(value)
            }
            VisibilityPredicate::IsNull { facet } => row.facet(*facet).is_none(),
            VisibilityPredicate::IdMatch { pattern } => {
                matches_resource_pattern(pattern, &format!("connection_target:{}", row.id))
            }
            VisibilityPredicate::InventoryIdMatch { pattern } => {
                matches_resource_pattern(pattern, &format!("inventory:{}", row.id))
            }
            VisibilityPredicate::InventoryIdEq { value } => {
                *value == format!("inventory:{}", row.id)
            }
            VisibilityPredicate::And(items) => items.iter().all(|item| item.matches(row)),
            VisibilityPredicate::Or(items) => items.iter().any(|item| item.matches(row)),
            VisibilityPredicate::Not(inner) => !inner.matches(row),
        }
    }
}

/// Compile a subject's resolved policies into a connection-target row-visibility
/// predicate. Only `Read × CONNECTION_TARGET` allow/deny policies participate;
/// the caller is responsible for having resolved the policy set for the subject
/// (subject → policy resolution is done in SQL). `context` supplies the request-
/// scoped constraint inputs (`ip` / `timestamp`) used to pre-evaluate
/// `ip_range` / `time_window` conditions.
pub fn compile_connection_target_visibility(
    policies: &[Policy],
    context: &Value,
) -> VisibilityPredicate {
    let mut allow_legs = Vec::new();
    let mut deny_legs = Vec::new();

    for policy in policies {
        if !policy.enabled
            || !policy.actions.contains(&Action::Read)
            || !policy
                .resource_types
                .contains(&ResourceType::ConnectionTarget)
        {
            continue;
        }
        let leg = simplify(VisibilityPredicate::And(vec![
            resource_predicate(&policy.resources),
            constraint_predicate(policy.constraints.as_ref(), context),
        ]));
        match policy.effect {
            PolicyEffect::Allow => allow_legs.push(leg),
            PolicyEffect::Deny => deny_legs.push(leg),
        }
    }

    let allow = simplify(VisibilityPredicate::Or(allow_legs));
    if deny_legs.is_empty() {
        return allow;
    }
    let deny = simplify(VisibilityPredicate::Or(deny_legs));
    simplify(VisibilityPredicate::And(vec![
        allow,
        simplify(VisibilityPredicate::Not(Box::new(deny))),
    ]))
}

/// A policy or token pattern cannot be represented faithfully by the SQL renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedHostVisibility;

// Keep unsupported expressions until boolean constants have been folded: an
// impossible branch must not reject an otherwise representable policy.
enum HostExpression {
    Predicate(VisibilityPredicate),
    Unsupported,
}

fn host_join(items: Vec<HostExpression>, and: bool) -> HostExpression {
    let mut predicates = Vec::new();
    let mut unsupported = false;
    for item in items {
        match item {
            HostExpression::Unsupported => unsupported = true,
            HostExpression::Predicate(predicate) => match simplify(predicate) {
                VisibilityPredicate::Never if and => {
                    return HostExpression::Predicate(VisibilityPredicate::Never);
                }
                VisibilityPredicate::Always if !and => {
                    return HostExpression::Predicate(VisibilityPredicate::Always);
                }
                VisibilityPredicate::Always if and => {}
                VisibilityPredicate::Never if !and => {}
                other => predicates.push(other),
            },
        }
    }
    if unsupported {
        return HostExpression::Unsupported;
    }
    HostExpression::Predicate(simplify(if and {
        VisibilityPredicate::And(predicates)
    } else {
        VisibilityPredicate::Or(predicates)
    }))
}

fn host_not(item: HostExpression) -> HostExpression {
    match item {
        HostExpression::Unsupported => HostExpression::Unsupported,
        HostExpression::Predicate(predicate) => {
            HostExpression::Predicate(simplify(VisibilityPredicate::Not(Box::new(predicate))))
        }
    }
}

fn host_pattern(pattern: &str) -> HostExpression {
    // Inventory patterns are matched against the canonical `inventory:<id>`
    // resource. The exact global literal therefore admits every Inventory row,
    // exactly like `*`; folding it to `Always` keeps an unrestricted grant
    // recognisable (and lets callers skip the per-row filter) without changing
    // any row decision. Other globs stay per-row and `re:` stays unsupported.
    let predicate = if pattern == "*" || pattern == "inventory:*" {
        VisibilityPredicate::Always
    } else if !resource_pattern_is_valid(pattern) {
        VisibilityPredicate::Never
    } else if pattern.starts_with("re:") {
        return HostExpression::Unsupported;
    } else {
        VisibilityPredicate::InventoryIdMatch {
            pattern: pattern.to_owned(),
        }
    };
    HostExpression::Predicate(predicate)
}

fn inventory_constraints(
    expression: &ConditionExpression,
    context: &Value,
    supported_facets: &[Facet],
    supported_attributes: &[&str],
    row_type: InventoryRowType<'_>,
) -> HostExpression {
    match expression {
        ConditionExpression::And(items) | ConditionExpression::Or(items) => host_join(
            items
                .iter()
                .map(|item| {
                    inventory_constraints(
                        item,
                        context,
                        supported_facets,
                        supported_attributes,
                        row_type,
                    )
                })
                .collect(),
            matches!(expression, ConditionExpression::And(_)),
        ),
        ConditionExpression::Condition(Condition::Attributes { attributes }) => host_join(
            attributes
                .iter()
                .map(|(key, value)| {
                    if key == ATTR_OBJECT_TYPE {
                        // A known row type is a constant test. A mixed
                        // projection carries each row's own canonical type, so
                        // compare against the actual row value; a non-string
                        // constraint value can never equal it.
                        return match row_type {
                            InventoryRowType::Known(object_type) => {
                                HostExpression::Predicate(if value.as_str() == Some(object_type) {
                                    VisibilityPredicate::Always
                                } else {
                                    VisibilityPredicate::Never
                                })
                            }
                            InventoryRowType::Mixed(object_types) => {
                                HostExpression::Predicate(match value.as_str() {
                                    Some(value) if object_types.contains(&value) => {
                                        VisibilityPredicate::ObjectTypeEq {
                                            value: value.to_owned(),
                                        }
                                    }
                                    _ => VisibilityPredicate::Never,
                                })
                            }
                        };
                    }
                    if key == "resource_id" {
                        return HostExpression::Predicate(match value.as_str() {
                            Some(value) => VisibilityPredicate::InventoryIdEq {
                                value: value.to_owned(),
                            },
                            None => VisibilityPredicate::Never,
                        });
                    }
                    if matches!(key.as_str(), "subject_id" | "resource_type") {
                        return HostExpression::Predicate(
                            if context
                                .get("attributes")
                                .and_then(Value::as_object)
                                .and_then(|attrs| attrs.get(key))
                                == Some(value)
                            {
                                VisibilityPredicate::Always
                            } else {
                                VisibilityPredicate::Never
                            },
                        );
                    }
                    if supported_attributes.contains(&key.as_str()) {
                        // The typed projection declares this JSON attribute and
                        // supplies it with the same value the enforcement site
                        // passes to the engine. This takes precedence over the
                        // facet column: a caller that lists `role_id`, say, has
                        // promised the JSON projection carries it. The engine
                        // compares `serde_json::Value` exactly, so keep the
                        // constraint value untouched: a set-membership reading
                        // of an array would widen an accepted policy.
                        return HostExpression::Predicate(
                            VisibilityPredicate::InventoryAttributeEq {
                                key: key.clone(),
                                value: value.clone(),
                            },
                        );
                    }
                    let facet = Facet::from_attribute_key(key)
                        .filter(|facet| supported_facets.contains(facet));
                    if let Some(facet) = facet {
                        return HostExpression::Predicate(match value {
                            Value::Null => VisibilityPredicate::IsNull { facet },
                            Value::String(value) => VisibilityPredicate::Eq {
                                facet,
                                value: value.clone(),
                            },
                            _ => VisibilityPredicate::Never,
                        });
                    }
                    if Facet::from_attribute_key(key).is_some() {
                        // A known row facet the projection does not expose is
                        // absent on every row here, exactly as the engine sees
                        // an attribute the enforcement site never supplied.
                        return HostExpression::Predicate(VisibilityPredicate::Never);
                    }
                    // A declared Inventory attribute the projection does not
                    // supply (for example a template-only key on a host route)
                    // or an undeclared key: the projection cannot evaluate it.
                    // Fail closed as unrepresentable instead of `Never`, which
                    // under the deny negation would admit every row.
                    HostExpression::Unsupported
                })
                .collect(),
            true,
        ),
        ConditionExpression::Condition(condition) => HostExpression::Predicate(
            if evaluate_constraints(&ConditionExpression::Condition(condition.clone()), context) {
                VisibilityPredicate::Always
            } else {
                VisibilityPredicate::Never
            },
        ),
    }
}

/// Compile Inventory Read access to Device/VM custom fields. The context must be
/// built for Inventory without a resource id or caller-supplied object attributes.
/// `token_patterns` is `None` for sessions and `Some` for a token ceiling; an
/// empty slice denies every row. Host identifiers are canonical UUID strings.
///
/// The projection spans Device and VirtualMachine rows, so it has no single
/// canonical `object_type`; an `object_type` constraint compiles to
/// [`VisibilityPredicate::ObjectTypeEq`] and compares against each row's actual
/// type (`RowFacets::object_type` / `VisibilityColumns::object_type`). A branch
/// naming another type cannot match this projection, even if its other keys
/// are not available on host rows.
pub fn compile_host_custom_field_visibility(
    policies: &[Policy],
    context: &Value,
    token_patterns: Option<&[String]>,
) -> Result<VisibilityPredicate, UnsupportedHostVisibility> {
    compile_inventory_visibility_core(
        policies,
        context,
        token_patterns,
        InventoryRowType::Mixed(&["dcim.device", "virtualization.virtualmachine"]),
        &[Facet::SiteId, Facet::RoleId, Facet::TenantId, Facet::Status],
        &[],
    )
}

/// Why a typed Inventory visibility compile could not produce a faithful row
/// predicate.
///
/// The ambiguity variant carries policy ids and attribute-key branches only; it
/// never copies constraint values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InventoryVisibilityCompileError {
    /// The policy set or the row projection cannot be represented faithfully.
    Unsupported(UnsupportedHostVisibility),
    /// Enabled Inventory Read policies carry an attribute branch without a
    /// supported `object_type` discriminator, so that branch would explain
    /// neither a grant nor a deny. The named policy ids identify the policies.
    Ambiguous(InventoryAttributeScopingAmbiguity),
}

impl std::fmt::Display for InventoryVisibilityCompileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(_) => {
                write!(
                    formatter,
                    "inventory visibility projection is not representable"
                )
            }
            Self::Ambiguous(ambiguity) => write!(formatter, "{ambiguity}"),
        }
    }
}

impl std::error::Error for InventoryVisibilityCompileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unsupported(_) => None,
            Self::Ambiguous(ambiguity) => Some(ambiguity),
        }
    }
}

impl From<UnsupportedHostVisibility> for InventoryVisibilityCompileError {
    fn from(reason: UnsupportedHostVisibility) -> Self {
        Self::Unsupported(reason)
    }
}

/// Compile Inventory Read for a projection whose every row is `object_type`.
///
/// `object_type` must be a registered public type from the canonical
/// content-type registry; an unknown token fails closed. Before compiling, the
/// canonical ambiguity classifier runs over the enabled Inventory Read legs: a
/// stored policy whose attribute branch has no supported `object_type`
/// discriminator is reported with its policy ids instead of silently compiling
/// to a non-matching branch. The `object_type` attribute constraint itself
/// becomes a constant comparison against this row type instead of the previous
/// unconditional non-match. The same compiled predicate drives list, count,
/// detail and object-reference reads.
pub fn compile_typed_inventory_visibility(
    policies: &[Policy],
    context: &Value,
    token_patterns: Option<&[String]>,
    object_type: &str,
    supported_facets: &[Facet],
) -> Result<VisibilityPredicate, InventoryVisibilityCompileError> {
    compile_typed_inventory_visibility_with_attributes(
        policies,
        context,
        token_patterns,
        object_type,
        supported_facets,
        &[],
    )
}

/// Compile Inventory Read for a projection that also supplies JSON row
/// attributes, such as a component template's `to_jsonb(t)` or a tag's
/// `object_types` array.
///
/// `supported_attributes` must name exactly the attribute keys the row
/// projection carries in addition to the facet columns. Every key is checked
/// against the canonical content-type registry for `object_type`; an undeclared
/// key fails closed as [`UnsupportedHostVisibility`]. A policy constraint on a
/// supplied key becomes [`VisibilityPredicate::InventoryAttributeEq`], which
/// compares the row's JSON value with **exact** `serde_json::Value` equality:
/// absent differs from JSON null, and an array compares in order. A listed key
/// is read from the JSON projection even when it also names a [`Facet`]; do not
/// list a facet key unless the projection truly carries it. An unlisted facet
/// key still uses the facet column and `supported_facets`.
///
/// The same keys must feed the SQL projection in
/// `VisibilityColumns::inventory_attributes`; the values must be produced by the
/// same construction as the typed enforcement site passes to the policy engine.
/// An omitted key stays unrepresentable instead of silently defaulting, because
/// a never-matching deny leg would be negated into access.
pub fn compile_typed_inventory_visibility_with_attributes(
    policies: &[Policy],
    context: &Value,
    token_patterns: Option<&[String]>,
    object_type: &str,
    supported_facets: &[Facet],
    supported_attributes: &[&str],
) -> Result<VisibilityPredicate, InventoryVisibilityCompileError> {
    let Some(declared_attributes) = content_type::inventory_type_attribute_keys(object_type) else {
        return Err(UnsupportedHostVisibility.into());
    };
    if supported_attributes
        .iter()
        .any(|key| !declared_attributes.contains(key))
    {
        return Err(UnsupportedHostVisibility.into());
    }
    // Any registered canonical type is an explainable discriminator at compile
    // time even before its typed authoring is adopted.
    classify_inventory_attribute_scoping_with(policies, &[Action::Read], &|token| {
        content_type::inventory_type_policy(token).is_some()
    })
    .map_err(InventoryVisibilityCompileError::Ambiguous)?;
    compile_inventory_visibility_core(
        policies,
        context,
        token_patterns,
        InventoryRowType::Known(object_type),
        supported_facets,
        supported_attributes,
    )
    .map_err(InventoryVisibilityCompileError::Unsupported)
}

/// The row-type context of an Inventory visibility compile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InventoryRowType<'a> {
    /// Every row carries this canonical public type.
    Known(&'a str),
    /// Every row belongs to one of these canonical public types.
    Mixed(&'a [&'a str]),
}

fn compile_inventory_visibility_core(
    policies: &[Policy],
    context: &Value,
    token_patterns: Option<&[String]>,
    row_type: InventoryRowType<'_>,
    supported_facets: &[Facet],
    supported_attributes: &[&str],
) -> Result<VisibilityPredicate, UnsupportedHostVisibility> {
    let mut allows = Vec::new();
    let mut denies = Vec::new();
    for policy in policies.iter().filter(|policy| {
        policy.enabled
            && policy.actions.contains(&Action::Read)
            && policy.resource_types.contains(&ResourceType::Inventory)
    }) {
        let resources = if policy.resources.is_empty() {
            HostExpression::Predicate(VisibilityPredicate::Always)
        } else {
            host_join(
                policy.resources.iter().map(|p| host_pattern(p)).collect(),
                false,
            )
        };
        let constraints = policy.constraints.as_ref().map_or(
            HostExpression::Predicate(VisibilityPredicate::Always),
            |value| {
                inventory_constraints(
                    &parse_constraints(value),
                    context,
                    supported_facets,
                    supported_attributes,
                    row_type,
                )
            },
        );
        let leg = host_join(vec![resources, constraints], true);
        match policy.effect {
            PolicyEffect::Allow => allows.push(leg),
            PolicyEffect::Deny => denies.push(leg),
        }
    }
    let ceiling = match token_patterns {
        None => HostExpression::Predicate(VisibilityPredicate::Always),
        Some(patterns) => host_join(
            patterns
                .iter()
                .map(|p| {
                    let pattern = p.trim();
                    host_pattern(if pattern.is_empty() { "*" } else { pattern })
                })
                .collect(),
            false,
        ),
    };
    let result = host_join(
        vec![
            ceiling,
            host_join(allows, false),
            host_not(host_join(denies, false)),
        ],
        true,
    );
    match result {
        HostExpression::Predicate(predicate) => Ok(predicate),
        HostExpression::Unsupported => Err(UnsupportedHostVisibility),
    }
}

/// Translate a policy's `resources` list into a row-id predicate. Empty or a `*`
/// entry means "all rows" (the common attribute-scoped case); otherwise the row
/// id must match at least one pattern.
fn resource_predicate(resources: &[String]) -> VisibilityPredicate {
    if resources.is_empty() || resources.iter().any(|pattern| pattern == "*") {
        return VisibilityPredicate::Always;
    }
    VisibilityPredicate::Or(
        resources
            .iter()
            .map(|pattern| {
                // A pattern the engine's matcher cannot compile (a `re:` regex
                // the Rust `regex` crate rejects) matches NOTHING in the engine
                // (`matches_resource_pattern` → `unwrap_or(false)`). Reproduce
                // that as `Never` so the SQL rendering never emits a Postgres
                // regex for a pattern the engine would reject — otherwise the
                // two dialects could disagree and disclose a row the engine
                // denies.
                if resource_pattern_is_valid(pattern) {
                    VisibilityPredicate::IdMatch {
                        pattern: pattern.clone(),
                    }
                } else {
                    VisibilityPredicate::Never
                }
            })
            .collect(),
    )
}

/// Translate a policy's `constraints` JSON into a predicate. Request-scoped
/// conditions are pre-evaluated to a constant; attribute conditions become
/// per-facet equality; unknown leaves are fail-closed to `Never`.
fn constraint_predicate(constraints: Option<&Value>, context: &Value) -> VisibilityPredicate {
    let Some(constraints) = constraints else {
        return VisibilityPredicate::Always;
    };
    walk_condition(&parse_constraints(constraints), context)
}

fn walk_condition(expression: &ConditionExpression, context: &Value) -> VisibilityPredicate {
    match expression {
        ConditionExpression::And(items) => VisibilityPredicate::And(
            items
                .iter()
                .map(|item| walk_condition(item, context))
                .collect(),
        ),
        ConditionExpression::Or(items) => VisibilityPredicate::Or(
            items
                .iter()
                .map(|item| walk_condition(item, context))
                .collect(),
        ),
        ConditionExpression::Condition(Condition::Attributes { attributes }) => {
            VisibilityPredicate::And(
                attributes
                    .iter()
                    .map(|(key, value)| attribute_equality(key, value))
                    .collect(),
            )
        }
        // `ip_range` / `time_window` / `sync_domain_id` are identical for every
        // row — fold to a constant using the SAME evaluator the engine uses, so a
        // currently-out-of-window policy contributes nothing (allow) / does not
        // fire (deny). The list compiler has no domain facet: the request context
        // either carries the domain or it does not, and a missing one folds to
        // `Never`, which keeps a domain-scoped allow from disclosing rows.
        ConditionExpression::Condition(
            condition @ (Condition::IpRange { .. }
            | Condition::TimeWindow { .. }
            | Condition::SyncDomain { .. }),
        ) => {
            if evaluate_constraints(&ConditionExpression::Condition(condition.clone()), context) {
                VisibilityPredicate::Always
            } else {
                VisibilityPredicate::Never
            }
        }
        // Unknown leaves are rejected at write time; if one is somehow stored,
        // fail closed (grant nothing on an allow leg; De Morgan turns this into
        // "does not fire" on a deny leg).
        ConditionExpression::Condition(Condition::Unknown(_)) => VisibilityPredicate::Never,
    }
}

fn attribute_equality(key: &str, value: &Value) -> VisibilityPredicate {
    match (Facet::from_attribute_key(key), value.as_str()) {
        (Some(facet), Some(value)) => VisibilityPredicate::Eq {
            facet,
            value: value.to_string(),
        },
        // No such row facet (e.g. `protocol`), or a non-string constraint value
        // the engine's exact `==` could never match against a string context
        // value → this leg never matches.
        _ => VisibilityPredicate::Never,
    }
}

/// Fold `Always`/`Never` constants so the common unconstrained-allow case
/// collapses to `Always` (predicate skipped) and an empty allow set to `Never`.
/// Behaviour-preserving with respect to `matches`.
fn simplify(predicate: VisibilityPredicate) -> VisibilityPredicate {
    match predicate {
        VisibilityPredicate::And(items) => simplify_and(items),
        VisibilityPredicate::Or(items) => simplify_or(items),
        VisibilityPredicate::Not(inner) => match simplify(*inner) {
            VisibilityPredicate::Always => VisibilityPredicate::Never,
            VisibilityPredicate::Never => VisibilityPredicate::Always,
            other => VisibilityPredicate::Not(Box::new(other)),
        },
        leaf => leaf,
    }
}

/// Fold an `And`: a `Never` conjunct short-circuits to `Never`, `Always`
/// conjuncts drop out, and the residue collapses when it has 0 or 1 members.
fn simplify_and(items: Vec<VisibilityPredicate>) -> VisibilityPredicate {
    let mut folded = Vec::new();
    for item in items {
        match simplify(item) {
            VisibilityPredicate::Never => return VisibilityPredicate::Never,
            VisibilityPredicate::Always => {}
            other => folded.push(other),
        }
    }
    match folded.len() {
        0 => VisibilityPredicate::Always,
        1 => folded.pop().unwrap_or(VisibilityPredicate::Always),
        _ => VisibilityPredicate::And(folded),
    }
}

/// Fold an `Or`: an `Always` disjunct short-circuits to `Always`, `Never`
/// disjuncts drop out, and the residue collapses when it has 0 or 1 members.
fn simplify_or(items: Vec<VisibilityPredicate>) -> VisibilityPredicate {
    let mut folded = Vec::new();
    for item in items {
        match simplify(item) {
            VisibilityPredicate::Always => return VisibilityPredicate::Always,
            VisibilityPredicate::Never => {}
            other => folded.push(other),
        }
    }
    match folded.len() {
        0 => VisibilityPredicate::Never,
        1 => folded.pop().unwrap_or(VisibilityPredicate::Never),
        _ => VisibilityPredicate::Or(folded),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access_control::domain::policy_evaluation::{
        PolicyDecision, evaluate_policies_with_metadata,
    };
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn nullable_facet_matches_null_and_its_negation() {
        let predicate = VisibilityPredicate::IsNull {
            facet: Facet::TenantId,
        };
        let null_row = RowFacets::default();
        let value_row = RowFacets {
            tenant_id: Some("tenant".to_string()),
            ..RowFacets::default()
        };
        assert!(predicate.matches(&null_row));
        assert!(!predicate.matches(&value_row));
        let inverse = VisibilityPredicate::Not(Box::new(predicate));
        assert!(!inverse.matches(&null_row));
        assert!(inverse.matches(&value_row));
    }

    fn policy(effect: PolicyEffect, resources: Vec<&str>, constraints: Option<Value>) -> Policy {
        Policy {
            id: Uuid::now_v7(),
            name: "p".to_string(),
            description: None,
            effect,
            actions: vec![Action::Read],
            resource_types: vec![ResourceType::ConnectionTarget],
            constraints,
            subjects: Vec::new(),
            resources: resources.into_iter().map(str::to_string).collect(),
            enabled: true,
        }
    }

    fn request_context() -> Value {
        json!({"ip": "10.1.2.3", "timestamp": "2026-07-13T12:00:00Z"})
    }

    /// Build the per-row evaluation context the engine would see for a row, so we
    /// can compare the compiled predicate against the real engine decision.
    fn row_context(row: &RowFacets) -> Value {
        let mut attributes = serde_json::Map::new();
        let mut put = |key: &str, value: &Option<String>| {
            if let Some(value) = value {
                attributes.insert(key.to_string(), Value::String(value.clone()));
            }
        };
        put(ATTR_ROLE_ID, &row.role_id);
        put(ATTR_SITE_ID, &row.site_id);
        put(ATTR_TENANT_ID, &row.tenant_id);
        put(ATTR_PLATFORM_ID, &row.platform_id);
        put(ATTR_CLUSTER_ID, &row.cluster_id);
        put(ATTR_STATUS, &row.status);
        json!({
            "ip": "10.1.2.3",
            "timestamp": "2026-07-13T12:00:00Z",
            "attributes": attributes,
        })
    }

    fn engine_decision(policies: &[Policy], row: &RowFacets) -> bool {
        evaluate_policies_with_metadata(
            policies,
            Action::Read,
            ResourceType::ConnectionTarget,
            Some(&format!("connection_target:{}", row.id)),
            &row_context(row),
        )
        .decision
            == PolicyDecision::Allow
    }

    fn row(id: &str, site: Option<&str>, role: Option<&str>, status: Option<&str>) -> RowFacets {
        RowFacets {
            id: id.to_string(),
            site_id: site.map(str::to_string),
            role_id: role.map(str::to_string),
            status: status.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn unconstrained_allow_is_always() {
        let policies = vec![policy(PolicyEffect::Allow, vec!["*"], None)];
        let predicate = compile_connection_target_visibility(&policies, &request_context());
        assert!(predicate.is_always());
    }

    #[test]
    fn no_read_grant_is_never() {
        let predicate = compile_connection_target_visibility(&[], &request_context());
        assert!(predicate.is_never());
    }

    #[test]
    fn site_scoped_allow_matches_only_that_site() {
        let policies = vec![policy(
            PolicyEffect::Allow,
            vec!["*"],
            Some(json!({"attributes": {"site_id": "site-a"}})),
        )];
        let predicate = compile_connection_target_visibility(&policies, &request_context());
        assert!(predicate.matches(&row("d1", Some("site-a"), Some("ru1"), None)));
        assert!(!predicate.matches(&row("d2", Some("site-b"), Some("ru1"), None)));
        // A row with a NULL site never matches a positive site equality.
        assert!(!predicate.matches(&row("d3", None, Some("ru1"), None)));
    }

    #[test]
    fn deny_overrides_allow_and_null_facet_is_not_hidden_by_a_deny() {
        // Unconstrained allow + deny on site-a. The engine hides site-a rows,
        // shows everything else INCLUDING rows whose site is NULL (a positive
        // site equality is false on NULL, so its deny does not fire).
        let policies = vec![
            policy(PolicyEffect::Allow, vec!["*"], None),
            policy(
                PolicyEffect::Deny,
                vec!["*"],
                Some(json!({"attributes": {"site_id": "site-a"}})),
            ),
        ];
        let predicate = compile_connection_target_visibility(&policies, &request_context());
        assert!(!predicate.matches(&row("d1", Some("site-a"), None, None)));
        assert!(predicate.matches(&row("d2", Some("site-b"), None, None)));
        // The NULL-site row must remain visible — this is the exact case the SQL
        // `IS DISTINCT FROM` rendering has to preserve.
        assert!(predicate.matches(&row("d3", None, None, None)));
    }

    /// Extension tripwire (see the vocabulary module's extension guide): every
    /// attribute key declared for `CONNECTION_TARGET` must compile to a row
    /// facet — except `protocol`, which is DOCUMENTED as list-inapplicable (a
    /// list row has no protocol; a protocol-keyed constraint fails closed on
    /// lists by design). If this test is red after adding a key, add the
    /// `Facet` variant + `RowFacets` field + `from_attribute_key` arm here and
    /// the `VisibilityColumns` expression in all four read-model column sets.
    #[test]
    fn every_declared_key_compiles_to_a_row_facet_except_protocol() {
        use crate::access_control::domain::vocabulary::{ATTR_PROTOCOL, constraint_attribute_keys};
        for key in constraint_attribute_keys(ResourceType::ConnectionTarget) {
            if *key == ATTR_PROTOCOL {
                assert!(Facet::from_attribute_key(key).is_none());
                continue;
            }
            assert!(
                Facet::from_attribute_key(key).is_some(),
                "declared attribute key `{key}` has no row facet — row-level \
                 visibility would silently never match it; wire it through \
                 Facet/RowFacets/VisibilityColumns (see the extension guide)"
            );
        }
    }

    #[test]
    fn region_scoped_allow_matches_only_rows_with_that_region_facet() {
        let policies = vec![policy(
            PolicyEffect::Allow,
            vec!["*"],
            Some(json!({"attributes": {"region_id": "region-r1"}})),
        )];
        let predicate = compile_connection_target_visibility(&policies, &request_context());
        let mut in_region = row("d1", Some("site-a"), None, None);
        in_region.region_id = Some("region-r1".to_string());
        assert!(predicate.matches(&in_region));
        // A row whose site has no region (or no site at all) carries no
        // region facet → a positive region equality never matches it.
        assert!(!predicate.matches(&row("d2", Some("site-b"), None, None)));
        assert!(!predicate.matches(&row("d3", None, None, None)));
    }

    #[test]
    fn protocol_keyed_constraint_never_matches_a_list_row() {
        let policies = vec![policy(
            PolicyEffect::Allow,
            vec!["*"],
            Some(json!({"attributes": {"protocol": "vnc"}})),
        )];
        let predicate = compile_connection_target_visibility(&policies, &request_context());
        assert!(predicate.is_never());
    }

    #[test]
    fn ip_range_out_of_window_drops_the_allow_leg() {
        let policies = vec![policy(
            PolicyEffect::Allow,
            vec!["*"],
            Some(
                json!({"and": [{"ip_range": "192.168.0.0/16"}, {"attributes": {"site_id": "site-a"}}]}),
            ),
        )];
        // Request ip 10.1.2.3 is outside 192.168/16 → the AND leg folds to Never.
        let predicate = compile_connection_target_visibility(&policies, &request_context());
        assert!(predicate.is_never());
    }

    #[test]
    fn ip_range_in_window_keeps_the_attribute_leg() {
        let context = json!({"ip": "192.168.5.5", "timestamp": "2026-07-13T12:00:00Z"});
        let policies = vec![policy(
            PolicyEffect::Allow,
            vec!["*"],
            Some(
                json!({"and": [{"ip_range": "192.168.0.0/16"}, {"attributes": {"site_id": "site-a"}}]}),
            ),
        )];
        let predicate = compile_connection_target_visibility(&policies, &context);
        assert!(predicate.matches(&RowFacets {
            id: "d1".to_string(),
            site_id: Some("site-a".to_string()),
            ..Default::default()
        }));
    }

    #[test]
    fn re_pattern_the_rust_engine_rejects_is_fail_closed() {
        // Lookahead is unsupported by the Rust `regex` crate, so the engine's
        // matcher returns false for every row. The compiler must reproduce that
        // as `Never` (not emit a Postgres regex that could match), matching the
        // engine and never disclosing a row.
        for bad in ["re:(?=.*c1$).+", "re:(", "re:.*\\1"] {
            let policies = vec![policy(PolicyEffect::Allow, vec![bad], None)];
            let predicate = compile_connection_target_visibility(&policies, &request_context());
            assert!(
                predicate.is_never(),
                "invalid re: pattern {bad:?} must compile to Never (fail-closed)"
            );
            // The engine agrees: this policy grants nothing on any row.
            assert!(!engine_decision(
                &policies,
                &row("d1", Some("site-a"), None, None)
            ));
        }
    }

    #[test]
    fn valid_re_pattern_still_matches() {
        let policies = vec![policy(
            PolicyEffect::Allow,
            vec!["re:connection_target:dev-.*"],
            None,
        )];
        let predicate = compile_connection_target_visibility(&policies, &request_context());
        assert!(predicate.matches(&row("dev-1", Some("site-a"), None, None)));
        assert!(!predicate.matches(&row("host-1", Some("site-a"), None, None)));
    }

    #[test]
    fn resource_id_scoped_allow_matches_only_that_id() {
        let policies = vec![policy(PolicyEffect::Allow, vec!["dev-1"], None)];
        let predicate = compile_connection_target_visibility(&policies, &request_context());
        assert!(predicate.matches(&row("dev-1", Some("site-a"), None, None)));
        assert!(!predicate.matches(&row("dev-2", Some("site-a"), None, None)));
    }

    /// Fidelity harness: for a matrix of policy sets × rows, the compiled
    /// predicate's `matches` must equal the real engine decision. This is the
    /// two-valued reference the SQL rendering is then tested against separately.
    #[test]
    fn compiled_predicate_matches_engine_across_matrix() {
        let sets: Vec<Vec<Policy>> = vec![
            vec![policy(PolicyEffect::Allow, vec!["*"], None)],
            vec![policy(
                PolicyEffect::Allow,
                vec!["*"],
                Some(json!({"attributes": {"site_id": "site-a"}})),
            )],
            vec![
                policy(PolicyEffect::Allow, vec!["*"], None),
                policy(
                    PolicyEffect::Deny,
                    vec!["*"],
                    Some(
                        json!({"or": [{"attributes": {"role_id": "ru1"}}, {"attributes": {"role_id": "ru2"}}]}),
                    ),
                ),
            ],
            vec![policy(
                PolicyEffect::Allow,
                vec!["*"],
                Some(json!({"and": [
                    {"or": [{"attributes": {"role_id": "ru3"}}, {"attributes": {"role_id": "ru4"}}]},
                    {"or": [{"attributes": {"site_id": "site-a"}}, {"attributes": {"site_id": "site-b"}}]}
                ]})),
            )],
            vec![
                policy(
                    PolicyEffect::Allow,
                    vec!["*"],
                    Some(json!({"attributes": {"site_id": "site-a"}})),
                ),
                policy(
                    PolicyEffect::Deny,
                    vec!["*"],
                    Some(json!({"attributes": {"status": "decommissioning"}})),
                ),
            ],
        ];
        let rows = vec![
            row("d1", Some("site-a"), Some("ru1"), Some("active")),
            row("d2", Some("site-b"), Some("ru3"), Some("active")),
            row("d3", Some("site-a"), Some("ru4"), Some("decommissioning")),
            row("d4", None, None, None),
            row("d5", Some("site-c"), Some("ru2"), Some("active")),
        ];
        for policies in &sets {
            let predicate = compile_connection_target_visibility(policies, &request_context());
            for row in &rows {
                assert_eq!(
                    predicate.matches(row),
                    engine_decision(policies, row),
                    "predicate/engine disagree for row {} under policy set",
                    row.id
                );
            }
        }
    }

    /// The named future-adoption types already declare their attribute keys in
    /// the content-type registry; every such key must have a row facet, or the
    /// typed compiler cannot evaluate it without a new SQL column set.
    #[test]
    fn future_typed_adoption_keys_have_row_facets() {
        use crate::inventory::domain::content_type::inventory_type_attribute_keys;
        for token in [
            "dcim.device",
            "virtualization.virtualmachine",
            "dcim.site",
            "ipam.prefix",
            "ipam.ipaddress",
            "tenancy.tenant",
            "dcim.region",
            "virtualization.cluster",
        ] {
            for key in inventory_type_attribute_keys(token).expect("registered public type") {
                assert!(
                    Facet::from_attribute_key(key).is_some(),
                    "{token} declares `{key}` but it has no row facet"
                );
            }
        }
        // A tag's `object_types` is a content-type set, not a scalar equality:
        // it needs an array-membership facet and a `VisibilityColumns`
        // projection before the typed compiler can evaluate it.
        assert!(
            Facet::from_attribute_key(crate::access_control::domain::vocabulary::ATTR_OBJECT_TYPES)
                .is_none()
        );
    }

    fn inventory_policy(effect: PolicyEffect, constraints: Option<Value>) -> Policy {
        Policy {
            id: Uuid::now_v7(),
            name: "inventory".to_string(),
            description: None,
            effect,
            actions: vec![Action::Read],
            resource_types: vec![ResourceType::Inventory],
            constraints,
            subjects: Vec::new(),
            resources: vec!["*".to_string()],
            enabled: true,
        }
    }

    fn inventory_policy_with_resources(
        effect: PolicyEffect,
        resources: Vec<&str>,
        constraints: Option<Value>,
    ) -> Policy {
        let mut policy = inventory_policy(effect, constraints);
        policy.resources = resources.into_iter().map(str::to_string).collect();
        policy
    }

    /// The evaluation context a typed inventory route supplies: the row's
    /// canonical content type plus its facets.
    fn typed_row_context(row: &RowFacets, object_type: &str) -> Value {
        let mut context = row_context(row);
        if let Some(attributes) = context.get_mut("attributes").and_then(Value::as_object_mut) {
            attributes.insert(
                ATTR_OBJECT_TYPE.to_string(),
                Value::String(object_type.to_string()),
            );
        }
        context
    }

    fn engine_inventory_decision(policies: &[Policy], object_type: &str, row: &RowFacets) -> bool {
        evaluate_policies_with_metadata(
            policies,
            Action::Read,
            ResourceType::Inventory,
            Some(&row.id),
            &typed_row_context(row, object_type),
        )
        .decision
            == PolicyDecision::Allow
    }

    fn facet_row(id: &str, tenant: Option<&str>, status: Option<&str>) -> RowFacets {
        RowFacets {
            id: id.to_string(),
            tenant_id: tenant.map(str::to_string),
            status: status.map(str::to_string),
            ..Default::default()
        }
    }

    /// RED-shaped against the old compiler: it rendered `object_type` as
    /// `Never`, so the typed allow below admitted no prefix row while the real
    /// engine admitted tenant `t1` rows.
    #[test]
    fn typed_prefix_and_tenant_rows_compile_like_the_engine() {
        let policies = vec![
            inventory_policy(
                PolicyEffect::Allow,
                Some(json!({"attributes": {"object_type": "ipam.prefix", "tenant_id": "t1"}})),
            ),
            inventory_policy(
                PolicyEffect::Deny,
                Some(json!({"and": [
                    {"attributes": {"object_type": "ipam.prefix"}},
                    {"attributes": {"status": "reserved"}}
                ]})),
            ),
        ];
        let prefix_facets = [Facet::TenantId, Facet::Status];
        let prefix = compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            None,
            "ipam.prefix",
            &prefix_facets,
        )
        .expect("typed prefix projection is representable");
        let tenant = compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            None,
            "tenancy.tenant",
            &[],
        )
        .expect("typed tenant projection is representable");

        let rows = [
            ("p1", "ipam.prefix", Some("t1"), Some("active")),
            ("p2", "ipam.prefix", Some("t2"), Some("active")),
            ("p3", "ipam.prefix", Some("t1"), Some("reserved")),
            ("t1", "tenancy.tenant", Some("t1"), Some("active")),
        ];
        for (id, object_type, tenant_id, status) in rows {
            let row = facet_row(id, tenant_id, status);
            let predicate = if object_type == "ipam.prefix" {
                &prefix
            } else {
                &tenant
            };
            assert_eq!(
                predicate.matches(&row),
                engine_inventory_decision(&policies, object_type, &row),
                "compiler/engine disagree on {id} ({object_type})"
            );
        }

        // The allow matches tenant `t1` prefix rows only, the deny hides the
        // reserved one, and a tenant row is not a prefix.
        assert!(prefix.matches(&facet_row("p1", Some("t1"), Some("active"))));
        assert!(!prefix.matches(&facet_row("p2", Some("t2"), Some("active"))));
        assert!(!prefix.matches(&facet_row("p3", Some("t1"), Some("reserved"))));
        assert!(!tenant.matches(&facet_row("t1", Some("t1"), Some("active"))));
    }

    #[test]
    fn typed_object_type_leaf_matches_only_its_own_type() {
        let policies = vec![inventory_policy(
            PolicyEffect::Allow,
            Some(json!({"attributes": {"object_type": "ipam.prefix"}})),
        )];
        let prefix = compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            None,
            "ipam.prefix",
            &[],
        )
        .expect("known type");
        assert!(prefix.matches(&facet_row("p1", Some("t1"), None)));
        assert!(prefix.is_always());

        let tenant = compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            None,
            "tenancy.tenant",
            &[],
        )
        .expect("known type");
        assert!(tenant.is_never(), "another typed row must not inherit it");
    }

    #[test]
    fn unknown_typed_object_type_fails_closed() {
        let policies = vec![inventory_policy(PolicyEffect::Allow, None)];
        for token in ["dcim.not-a-type", "", "dcim.sites"] {
            assert_eq!(
                compile_typed_inventory_visibility(&policies, &request_context(), None, token, &[],),
                Err(InventoryVisibilityCompileError::Unsupported(
                    UnsupportedHostVisibility
                )),
                "typed compilation must refuse {token:?}"
            );
        }
    }

    #[test]
    fn registered_type_without_an_explicit_projection_still_compiles() {
        // Matrix coverage derives from the object-ref registry; a registered
        // coarse type is known to the compiler even before its typed authoring
        // is adopted.
        let policies = vec![inventory_policy(PolicyEffect::Allow, None)];
        let predicate = compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            None,
            "dcim.rack",
            &[],
        )
        .expect("registered public type");
        assert!(predicate.is_always());
    }

    #[test]
    fn unrepresentable_attribute_in_a_deny_is_not_negated_into_access() {
        // `device_type_id` is a declared Inventory attribute with no row facet.
        // Rendering it `Never` would make the deny non-firing, so the negation
        // would admit every row the unconstrained allow covers.
        let policies = vec![
            inventory_policy(PolicyEffect::Allow, None),
            inventory_policy(
                PolicyEffect::Deny,
                Some(json!({"attributes": {
                    "object_type": "ipam.prefix",
                    "device_type_id": "d1"
                }})),
            ),
        ];
        assert_eq!(
            compile_typed_inventory_visibility(
                &policies,
                &request_context(),
                None,
                "ipam.prefix",
                &[Facet::TenantId, Facet::Status],
            ),
            Err(InventoryVisibilityCompileError::Unsupported(
                UnsupportedHostVisibility
            ))
        );
    }

    #[test]
    fn unrelated_or_unknown_attribute_is_unrepresentable_in_typed_mode() {
        let policies = vec![inventory_policy(
            PolicyEffect::Allow,
            Some(json!({"attributes": {"object_type": "ipam.prefix", "no_such_key": "x"}})),
        )];
        assert_eq!(
            compile_typed_inventory_visibility(
                &policies,
                &request_context(),
                None,
                "ipam.prefix",
                &[],
            ),
            Err(InventoryVisibilityCompileError::Unsupported(
                UnsupportedHostVisibility
            ))
        );
    }

    #[test]
    fn typed_compilation_preserves_pinned_ids_and_the_token_ceiling() {
        let policies = vec![inventory_policy(PolicyEffect::Allow, None)];
        let pinned_id = "11111111-1111-1111-1111-111111111111";
        let row = RowFacets {
            id: pinned_id.to_string(),
            ..Default::default()
        };
        let other = RowFacets {
            id: "22222222-2222-2222-2222-222222222222".to_string(),
            ..Default::default()
        };

        let unconstrained = compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            None,
            "ipam.prefix",
            &[],
        )
        .expect("known type");
        assert!(unconstrained.matches(&row) && unconstrained.matches(&other));

        let ceiling = vec![format!("inventory:{pinned_id}")];
        let narrowed = compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            Some(&ceiling),
            "ipam.prefix",
            &[],
        )
        .expect("known type");
        assert!(narrowed.matches(&row));
        assert!(!narrowed.matches(&other));

        let empty: Vec<String> = Vec::new();
        let denied = compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            Some(&empty),
            "ipam.prefix",
            &[],
        )
        .expect("known type");
        assert!(denied.is_never());
    }

    /// The engine matches Inventory policy resources against the canonical
    /// `inventory:<id>` string, so both global literals must decide every row
    /// the same way and compile to an unrestricted predicate.
    fn engine_inventory_resource_decision(
        policies: &[Policy],
        object_type: &str,
        row: &RowFacets,
    ) -> bool {
        let resource = format!("inventory:{}", row.id);
        evaluate_policies_with_metadata(
            policies,
            Action::Read,
            ResourceType::Inventory,
            Some(&resource),
            &typed_row_context(row, object_type),
        )
        .decision
            == PolicyDecision::Allow
    }

    #[test]
    fn canonical_inventory_glob_is_unrestricted_like_the_engine() {
        let object_type = "ipam.prefix";
        let rows = [
            facet_row(
                "11111111-1111-1111-1111-111111111111",
                Some("t1"),
                Some("active"),
            ),
            facet_row("22222222-2222-2222-2222-222222222222", None, None),
        ];
        for pattern in ["*", "inventory:*"] {
            let policies = vec![inventory_policy_with_resources(
                PolicyEffect::Allow,
                vec![pattern],
                None,
            )];
            let predicate = compile_typed_inventory_visibility(
                &policies,
                &request_context(),
                None,
                object_type,
                &[],
            )
            .expect("global inventory pattern compiles");
            assert!(
                predicate.is_always(),
                "the global Inventory pattern {pattern:?} must stay unrestricted"
            );
            for row in &rows {
                assert!(predicate.matches(row));
                assert!(
                    engine_inventory_resource_decision(&policies, object_type, row),
                    "engine must admit {pattern:?} for {}",
                    row.id
                );
            }
        }
        // Only the exact canonical literal folds; other patterns retain the
        // engine's matching semantics instead of becoming global grants.
        let near = vec![inventory_policy_with_resources(
            PolicyEffect::Allow,
            vec!["inventory*"],
            None,
        )];
        let near_predicate =
            compile_typed_inventory_visibility(&near, &request_context(), None, object_type, &[])
                .expect("near-glob compiles");
        assert!(!near_predicate.is_always());
        for row in &rows {
            assert_eq!(
                near_predicate.matches(row),
                engine_inventory_resource_decision(&near, object_type, row)
            );
        }
    }

    #[test]
    fn pinned_token_ceiling_stays_restricted_under_the_global_glob() {
        let object_type = "ipam.prefix";
        let pinned = "11111111-1111-1111-1111-111111111111";
        let other = "22222222-2222-2222-2222-222222222222";
        let policies = vec![inventory_policy_with_resources(
            PolicyEffect::Allow,
            vec!["inventory:*"],
            None,
        )];
        let ceiling = [format!("inventory:{pinned}")];
        let predicate = compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            Some(&ceiling),
            object_type,
            &[],
        )
        .expect("pinned ceiling compiles");
        assert!(!predicate.is_always());
        assert!(predicate.matches(&facet_row(pinned, None, None)));
        assert!(!predicate.matches(&facet_row(other, None, None)));
        // The engine's token ceiling is a separate AND over the same canonical
        // resource; the pinned id must be the only admitted row there too.
        for id in [pinned, other] {
            let resource = format!("inventory:{id}");
            let ceiling_allows = ceiling
                .iter()
                .any(|pattern| matches_resource_pattern(pattern, &resource));
            assert_eq!(
                predicate.matches(&facet_row(id, None, None)),
                ceiling_allows
            );
        }
    }

    #[test]
    fn coarse_unconstrained_visibility_is_unchanged_by_typing() {
        // No attribute constraints: typing only adds the row's object_type, so
        // every coarse decision (allow, resource-pattern deny, default deny)
        // must be identical.
        let policies = vec![
            inventory_policy(PolicyEffect::Allow, None),
            inventory_policy_with_resources(
                PolicyEffect::Deny,
                vec!["inventory:not-a-row-id"],
                None,
            ),
        ];
        let typed = compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            None,
            "ipam.prefix",
            &[],
        )
        .expect("known type");
        let untyped = compile_host_custom_field_visibility(&policies, &request_context(), None)
            .expect("coarse projection");
        for row in [
            facet_row("p1", Some("t1"), Some("active")),
            facet_row("p2", Some("t2"), None),
        ] {
            assert_eq!(
                typed.matches(&row),
                untyped.matches(&row),
                "typing changed a coarse policy for row {}",
                row.id
            );
            assert_eq!(
                typed.matches(&row),
                engine_inventory_decision(&policies, "ipam.prefix", &row)
            );
        }
        assert_eq!(
            compile_host_custom_field_visibility(&[], &request_context(), None)
                .expect("coarse projection")
                .is_never(),
            compile_typed_inventory_visibility(&[], &request_context(), None, "ipam.prefix", &[])
                .expect("known type")
                .is_never()
        );
    }

    /// Class C: a stored Inventory Read branch without a supported
    /// `object_type` discriminator is named by policy id, not silently compiled
    /// to a branch that can neither grant nor deny.
    #[test]
    fn typed_compile_names_ambiguous_legacy_policies() {
        let ambiguous = inventory_policy(
            PolicyEffect::Deny,
            Some(json!({"attributes": {"status": "CANARY-status-value"}})),
        );
        let policy_id = ambiguous.id;
        let policies = vec![inventory_policy(PolicyEffect::Allow, None), ambiguous];
        match compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            None,
            "ipam.prefix",
            &[Facet::Status],
        ) {
            Err(InventoryVisibilityCompileError::Ambiguous(ambiguity)) => {
                assert_eq!(ambiguity.policy_ids, vec![policy_id]);
                assert_eq!(ambiguity.branches, vec![vec!["status".to_string()]]);
                let rendered = InventoryVisibilityCompileError::Ambiguous(ambiguity).to_string();
                assert!(rendered.contains(&policy_id.to_string()));
                assert!(!rendered.contains("CANARY-status-value"));
            }
            other => panic!("expected a named ambiguity, got {other:?}"),
        }
    }

    #[test]
    fn typed_compile_names_a_missing_or_unknown_discriminator() {
        for value in [
            serde_json::json!("dcim.not-a-type"),
            serde_json::json!(null),
        ] {
            let policy = inventory_policy(
                PolicyEffect::Allow,
                Some(json!({"attributes": {"object_type": value, "role_id": "r1"}})),
            );
            let policy_id = policy.id;
            match compile_typed_inventory_visibility(
                &[policy],
                &request_context(),
                None,
                "ipam.prefix",
                &[],
            ) {
                Err(InventoryVisibilityCompileError::Ambiguous(ambiguity)) => {
                    assert_eq!(ambiguity.policy_ids, vec![policy_id]);
                }
                other => panic!("expected a named ambiguity, got {other:?}"),
            }
        }
    }

    #[test]
    fn typed_compile_ignores_disabled_and_unrelated_policies() {
        let constraints = Some(json!({"attributes": {"status": "reserved"}}));
        let mut disabled = inventory_policy(PolicyEffect::Deny, constraints.clone());
        disabled.enabled = false;
        let mut update_only = inventory_policy(PolicyEffect::Deny, constraints.clone());
        update_only.actions = vec![Action::Update];
        let mut outside_inventory = inventory_policy(PolicyEffect::Deny, constraints);
        outside_inventory.resource_types = vec![ResourceType::ConnectionTarget];

        let policies = vec![
            inventory_policy(PolicyEffect::Allow, None),
            disabled,
            update_only,
            outside_inventory,
        ];
        let predicate = compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            None,
            "ipam.prefix",
            &[Facet::Status],
        )
        .expect("disabled and unrelated policies must not block the compile");
        assert!(predicate.is_always());
    }

    fn mixed_row(id: &str, object_type: Option<&str>, tenant: Option<&str>) -> RowFacets {
        RowFacets {
            id: id.to_string(),
            object_type: object_type.map(str::to_string),
            tenant_id: tenant.map(str::to_string),
            ..Default::default()
        }
    }

    /// The mixed host projection (device + VM rows) evaluates the discriminator
    /// against each row's ACTUAL type. Same id and tenant make the type the only
    /// differing input.
    #[test]
    fn mixed_object_type_grants_a_device_but_not_a_vm_with_the_same_id() {
        let policies = vec![inventory_policy(
            PolicyEffect::Allow,
            Some(json!({"attributes": {"object_type": "dcim.device", "tenant_id": "t1"}})),
        )];
        let predicate = compile_host_custom_field_visibility(&policies, &request_context(), None)
            .expect("mixed projection");
        let device = mixed_row("same-id", Some("dcim.device"), Some("t1"));
        let vm = mixed_row("same-id", Some("virtualization.virtualmachine"), Some("t1"));
        let untyped = mixed_row("same-id", None, Some("t1"));
        assert!(predicate.matches(&device));
        assert!(!predicate.matches(&vm));
        assert!(!predicate.matches(&untyped));
        assert_eq!(
            predicate.matches(&device),
            engine_inventory_decision(&policies, "dcim.device", &device)
        );
        assert_eq!(
            predicate.matches(&vm),
            engine_inventory_decision(&policies, "virtualization.virtualmachine", &vm)
        );
    }

    #[test]
    fn mixed_typed_deny_does_not_hide_devices_or_untyped_rows() {
        let policies = vec![
            inventory_policy(PolicyEffect::Allow, None),
            inventory_policy(
                PolicyEffect::Deny,
                Some(json!({"attributes": {"object_type": "virtualization.virtualmachine"}})),
            ),
        ];
        let predicate = compile_host_custom_field_visibility(&policies, &request_context(), None)
            .expect("mixed projection");
        let device = mixed_row("d1", Some("dcim.device"), Some("t1"));
        let vm = mixed_row("v1", Some("virtualization.virtualmachine"), Some("t1"));
        // `Not(ObjectTypeEq)` over a NULL type must stay TRUE, matching the
        // engine context that carries no object_type attribute.
        let untyped = mixed_row("u1", None, Some("t1"));
        assert!(predicate.matches(&device));
        assert!(!predicate.matches(&vm));
        assert!(predicate.matches(&untyped));
        assert_eq!(
            predicate.matches(&device),
            engine_inventory_decision(&policies, "dcim.device", &device)
        );
        assert_eq!(
            predicate.matches(&vm),
            engine_inventory_decision(&policies, "virtualization.virtualmachine", &vm)
        );
    }

    #[test]
    fn foreign_typed_attributes_do_not_remove_host_custom_fields() {
        for attributes in [
            json!({"object_type": "ipam.fhrpgroup", "protocol": "vrrp"}),
            json!({"object_type": "dcim.interfacetemplate", "device_type_id": "dt1"}),
        ] {
            for effect in [PolicyEffect::Allow, PolicyEffect::Deny] {
                let policies = vec![
                    inventory_policy(PolicyEffect::Allow, None),
                    inventory_policy(effect, Some(json!({"attributes": attributes}))),
                ];
                let predicate =
                    compile_host_custom_field_visibility(&policies, &request_context(), None)
                        .expect("a foreign type cannot constrain the bounded host projection");
                for object_type in ["dcim.device", "virtualization.virtualmachine"] {
                    let row = mixed_row("host-id", Some(object_type), None);
                    assert!(predicate.matches(&row));
                    assert_eq!(
                        predicate.matches(&row),
                        engine_inventory_decision(&policies, object_type, &row)
                    );
                }
            }
        }
    }

    /// Connection-target predicates have no `object_type` attribute in their
    /// enforcement map; the Inventory discriminator must not activate on them.
    #[test]
    fn connection_target_object_type_constraint_stays_inert() {
        let deny = policy(
            PolicyEffect::Deny,
            vec!["*"],
            Some(json!({"attributes": {"object_type": "extras.tag"}})),
        );
        let allow_only = policy(
            PolicyEffect::Allow,
            vec!["*"],
            Some(json!({"attributes": {"object_type": "extras.tag"}})),
        );
        let rows = [
            row("d1", Some("site-a"), Some("ru1"), Some("active")),
            row("d2", None, None, None),
        ];
        let denied = compile_connection_target_visibility(&[allow_only], &request_context());
        assert!(denied.is_never(), "an unknown CT attribute grants nothing");
        let not_hidden = compile_connection_target_visibility(
            &[policy(PolicyEffect::Allow, vec!["*"], None), deny],
            &request_context(),
        );
        for row in &rows {
            assert!(
                not_hidden.matches(row),
                "a CT deny keyed on object_type must not fire"
            );
        }
    }

    fn attribute_row(id: &str, object_type: &str, attributes: Value) -> RowFacets {
        let inventory_attributes = attributes
            .as_object()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        RowFacets {
            id: id.to_string(),
            object_type: Some(object_type.to_string()),
            inventory_attributes,
            ..Default::default()
        }
    }

    /// The typed enforcement site passes the persisted row JSON plus its
    /// canonical `object_type`; reproduce that for the real engine.
    fn engine_attribute_decision(policies: &[Policy], object_type: &str, row: &RowFacets) -> bool {
        let mut context = typed_row_context(row, object_type);
        if let Some(attributes) = context.get_mut("attributes").and_then(Value::as_object_mut) {
            for (key, value) in &row.inventory_attributes {
                attributes.insert(key.clone(), value.clone());
            }
        }
        evaluate_policies_with_metadata(
            policies,
            Action::Read,
            ResourceType::Inventory,
            Some(&row.id),
            &context,
        )
        .decision
            == PolicyDecision::Allow
    }

    /// Component-template parents are scalar UUID strings. The predicate must
    /// preserve exact `serde_json::Value` equality: a key present with null is
    /// not an absent key, and a deny on either value hides only the matching row.
    #[test]
    fn typed_component_template_attributes_compile_like_the_engine() {
        let object_type = "dcim.consoleporttemplate";
        let policies = vec![
            inventory_policy(
                PolicyEffect::Allow,
                Some(json!({"attributes": {
                    "object_type": object_type,
                    "device_type_id": "dt-1"
                }})),
            ),
            inventory_policy(
                PolicyEffect::Deny,
                Some(json!({"attributes": {
                    "object_type": object_type,
                    "module_type_id": null
                }})),
            ),
        ];
        let predicate = compile_typed_inventory_visibility_with_attributes(
            &policies,
            &request_context(),
            None,
            object_type,
            &[],
            &["device_type_id", "module_type_id"],
        )
        .expect("declared template attributes are representable");

        let rows = [
            attribute_row(
                "r1",
                object_type,
                json!({"device_type_id": "dt-1", "module_type_id": null}),
            ),
            attribute_row("r2", object_type, json!({"device_type_id": "dt-1"})),
            attribute_row(
                "r3",
                object_type,
                json!({"device_type_id": "dt-2", "module_type_id": null}),
            ),
            attribute_row(
                "r4",
                object_type,
                json!({"device_type_id": "dt-1", "module_type_id": "mt-1"}),
            ),
        ];
        for row in &rows {
            assert_eq!(
                predicate.matches(row),
                engine_attribute_decision(&policies, object_type, row),
                "compiler/engine disagree on {}",
                row.id
            );
        }
        // The allow grants dt-1, the null-module deny removes r1, the absent
        // module on r2 does not satisfy a JSON null constraint, and r4's module
        // value is not null.
        assert!(!predicate.matches(&rows[0]));
        assert!(predicate.matches(&rows[1]));
        assert!(!predicate.matches(&rows[2]));
        assert!(predicate.matches(&rows[3]));
    }

    /// A tag's `object_types` is a JSON array compared element by element. Set
    /// membership or order-insensitive matching would widen an accepted policy.
    #[test]
    fn typed_tag_object_types_array_equality_is_exact_and_ordered() {
        let object_type = "extras.tag";
        let allow_values = json!(["dcim.device", "extras.tag"]);
        let policies = vec![
            inventory_policy(
                PolicyEffect::Allow,
                Some(json!({"attributes": {
                    "object_type": object_type,
                    "object_types": allow_values
                }})),
            ),
            inventory_policy(
                PolicyEffect::Deny,
                Some(json!({"attributes": {
                    "object_type": object_type,
                    "object_types": ["extras.tag", "dcim.device"]
                }})),
            ),
        ];
        let predicate = compile_typed_inventory_visibility_with_attributes(
            &policies,
            &request_context(),
            None,
            object_type,
            &[],
            &["object_types"],
        )
        .expect("declared tag scope is representable");

        let rows = [
            attribute_row(
                "ordered",
                object_type,
                json!({"object_types": ["dcim.device", "extras.tag"]}),
            ),
            attribute_row(
                "reversed",
                object_type,
                json!({"object_types": ["extras.tag", "dcim.device"]}),
            ),
            attribute_row(
                "subset",
                object_type,
                json!({"object_types": ["dcim.device"]}),
            ),
            attribute_row("empty", object_type, json!({"object_types": []})),
            attribute_row("null", object_type, json!({"object_types": null})),
            attribute_row("missing", object_type, json!({})),
        ];
        for row in &rows {
            assert_eq!(
                predicate.matches(row),
                engine_attribute_decision(&policies, object_type, row),
                "compiler/engine disagree on {}",
                row.id
            );
        }
        assert!(predicate.matches(&rows[0]));
        // The reversed-order row fails the allow but matches the deny, so it is
        // hidden either way; order is part of equality in both directions.
        assert!(!predicate.matches(&rows[1]));
        assert!(!predicate.matches(&rows[2]));
        assert!(!predicate.matches(&rows[3]));
        // A present null and an absent key are distinct from an array.
        assert!(!predicate.matches(&rows[4]));
        assert!(!predicate.matches(&rows[5]));
    }

    #[test]
    fn typed_attribute_projection_rejects_an_undeclared_key() {
        let policies = vec![inventory_policy(PolicyEffect::Allow, None)];
        assert_eq!(
            compile_typed_inventory_visibility_with_attributes(
                &policies,
                &request_context(),
                None,
                "dcim.consoleporttemplate",
                &[],
                &["site_id"],
            ),
            Err(InventoryVisibilityCompileError::Unsupported(
                UnsupportedHostVisibility
            ))
        );
    }

    #[test]
    fn declared_template_key_without_a_projection_is_not_negated_into_access() {
        // The deny names a declared template key, but this call does not declare
        // the JSON projection. Failing closed is required: treating the deny as
        // false would admit every row the unconstrained allow covers.
        let policies = vec![
            inventory_policy(PolicyEffect::Allow, None),
            inventory_policy(
                PolicyEffect::Deny,
                Some(json!({"attributes": {
                    "object_type": "dcim.consoleporttemplate",
                    "device_type_id": "dt-1"
                }})),
            ),
        ];
        assert_eq!(
            compile_typed_inventory_visibility(
                &policies,
                &request_context(),
                None,
                "dcim.consoleporttemplate",
                &[],
            ),
            Err(InventoryVisibilityCompileError::Unsupported(
                UnsupportedHostVisibility
            ))
        );
    }

    /// `role_id` is both a declared template attribute and a known facet. A
    /// projection that carries it in JSON must be able to say so; the facet
    /// branch must not silently degrade it when no facet column is supplied.
    #[test]
    fn listed_facet_key_reads_the_json_projection_instead_of_a_missing_facet() {
        let object_type = "dcim.inventoryitemtemplate";
        let policies = vec![inventory_policy(
            PolicyEffect::Allow,
            Some(json!({"attributes": {
                "object_type": object_type,
                "role_id": "role-1"
            }})),
        )];
        let predicate = compile_typed_inventory_visibility_with_attributes(
            &policies,
            &request_context(),
            None,
            object_type,
            &[],
            &["role_id"],
        )
        .expect("a declared facet key in the JSON projection is representable");
        let row = attribute_row("r1", object_type, json!({"role_id": "role-1"}));
        assert!(predicate.matches(&row));
        assert_eq!(
            predicate.matches(&row),
            engine_attribute_decision(&policies, object_type, &row)
        );
        let null_role = attribute_row("r2", object_type, json!({"role_id": null}));
        assert!(!predicate.matches(&null_role));
        assert_eq!(
            predicate.matches(&null_role),
            engine_attribute_decision(&policies, object_type, &null_role)
        );
        // A caller that lists neither the JSON projection nor a facet treats
        // the key as absent; it never guesses a value.
        let absent = compile_typed_inventory_visibility(
            &policies,
            &request_context(),
            None,
            object_type,
            &[],
        )
        .expect("an absent declared facet still compiles to a closed test");
        assert!(!absent.matches(&row));
    }
}
