//! Canonical searchable-subject registry for inventory search.
//!
//! One descriptor per public inventory record: its table, canonical label,
//! visibility facet columns, searchable scalar fields and projection variant.
//! The table and label are owned by [`CONTENT_TYPES`]; this module only adds the
//! search projection that is missing there. Every SQL fragment is a
//! `&'static str` literal written by the repository owner, never user input.
//!
//! The subject table is aliased `t` in the search dataset so
//! [`ContentTypeDef::label_expression`] is reused verbatim. Each family module
//! owns its records; [`SUBJECT_FAMILIES`] is the single registration list.
//!
//! Invariant (enforced in the tests below): every token in [`CONTENT_TYPES`] is
//! either a subject in a family's `SUBJECTS` or a declared exclusion in
//! [`EXCLUSION_FAMILIES`]. Nothing is silently missing.

use crate::access_control::domain::Facet;
use crate::custom_fields::domain::ApplicabilitySqlSubject;
use crate::inventory::domain::content_type::{ContentTypeDef, by_token};
use crate::shared::list_query::ListValueType;

use super::visibility_sql::VisibilityColumns;

mod circuits;
mod dcim;
mod existing;
mod extras;
mod inventory;
mod ipam;
mod native;
mod tenancy;
mod virtualization;
mod vpn;
mod wireless;

/// One searchable scalar field of a subject.
///
/// `expression` is a trusted SQL expression over the subject alias `t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchBuiltin {
    pub key: &'static str,
    pub expression: &'static str,
    pub value_type: ListValueType,
    /// Explicit display label when no shared `label_key` exists for the key.
    pub label: Option<&'static str>,
}

impl SearchBuiltin {
    pub(super) const fn text(
        key: &'static str,
        expression: &'static str,
        label: Option<&'static str>,
    ) -> Self {
        Self {
            key,
            expression,
            value_type: ListValueType::Text,
            label,
        }
    }

    pub(super) const fn number(key: &'static str, expression: &'static str) -> Self {
        Self {
            key,
            expression,
            value_type: ListValueType::Decimal,
            label: None,
        }
    }

    pub(super) const fn integer(key: &'static str, expression: &'static str) -> Self {
        Self {
            key,
            expression,
            value_type: ListValueType::Integer,
            label: None,
        }
    }
}

/// Visibility columns over alias `t` for a record whose visibility predicate
/// only tests a tenant, a site and a status facet. Records that declare role,
/// region, platform or cluster facets write the full struct instead.
pub(super) const fn columns(
    object_type: &'static str,
    tenant_id: &'static str,
    site_id: &'static str,
    status: &'static str,
) -> VisibilityColumns {
    VisibilityColumns {
        id: "t.id",
        object_type,
        role_id: "NULL::uuid",
        site_id,
        region_id: "NULL::uuid",
        tenant_id,
        platform_id: "NULL::uuid",
        cluster_id: "NULL::uuid",
        status,
        inventory_attributes: None,
    }
}

/// How the search dataset authorizes a subject's rows.
///
/// Row predicates are the default and the only general form. The collection mode
/// exists for the two admin-model records whose list owner has no row predicate:
/// it reuses that owner's own collection gate instead of inventing a policy row
/// or widening a row predicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchAccessMode {
    /// Per-row visibility predicate compiled from the caller's policies against
    /// the subject's declared facets.
    RowPredicate,
    /// One Inventory collection read, exactly the gate the record's list handler
    /// applies (`ensure_inventory_collection_access(Read)`). Search queries this
    /// subject only after that same gate succeeds for the current
    /// principal/token; a rejection contributes no rows and no count.
    InventoryCollectionRead,
}

/// The complete set of subjects that use [`SearchAccessMode::InventoryCollectionRead`].
///
/// Both are public inventory records (`Owners`, `Owner Groups` rails) whose list
/// handlers authorize a collection read and expose no row predicate. The mode is
/// not an alternative access path for any other token.
pub const INVENTORY_COLLECTION_ACCESS_SUBJECTS: &[&str] = &["users.owner", "users.ownergroup"];

/// Access mode of a registered subject token.
///
/// An unregistered token is never searched, so the collection set is the only
/// non-default arm.
#[must_use]
pub fn access_mode(token: &str) -> SearchAccessMode {
    if INVENTORY_COLLECTION_ACCESS_SUBJECTS.contains(&token) {
        SearchAccessMode::InventoryCollectionRead
    } else {
        SearchAccessMode::RowPredicate
    }
}

/// How the dataset projects a subject row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubjectProjection {
    /// Every subject row is one search object with its own fields.
    Plain,
    /// A connection target: adds the path to its site, the connection-target id,
    /// related-object fields, site custom fields and monitoring facts.
    Host { target_kind: &'static str },
}

/// The single static definition of one searchable inventory record.
#[derive(Debug, Clone, Copy)]
pub struct SearchSubjectDef {
    /// Canonical `app_label.model` token; also the search `object_type`.
    pub token: &'static str,
    /// Backing table. Must equal the [`CONTENT_TYPES`] table for this token.
    pub table: &'static str,
    /// Custom-field applicability subject for this record's rows.
    pub applicability: ApplicabilitySqlSubject,
    /// Facets the caller's visibility predicate may test on this record. This is
    /// the list its read projection guarantees; a scoped policy that needs a
    /// facet absent here stays unevaluable and must deny its rows.
    pub facets: &'static [Facet],
    /// Visibility columns over alias `t`.
    pub columns: VisibilityColumns,
    /// Searchable scalar fields. Every subject carries at least its identity
    /// column; empty would mean the record is reachable only through filters.
    pub builtins: &'static [SearchBuiltin],
    pub projection: SubjectProjection,
}

impl SearchSubjectDef {
    /// Canonical label expression from the content-type owner, over alias `t`.
    ///
    /// For a junction or termination row this may be a bare id or role. The
    /// search dataset uses [`Self::composed_label`] where one exists; this method
    /// stays the unguarded projection for callers that cannot apply a visibility
    /// predicate.
    #[must_use]
    pub fn label(&self) -> &'static str {
        definition(self.token).label_expression()
    }

    /// Guarded composed identity for a record whose content-type label is not an
    /// identity.
    #[must_use]
    pub fn composed_label(&self) -> Option<ComposedLabel> {
        composed_label(self.token)
    }
}

/// A parent label that may qualify a subject's display identity.
///
/// The dataset must render it only behind the parent's own compiled visibility
/// predicate:
///
/// ```sql
/// COALESCE(
///   (SELECT p.<column> FROM <parent_table> p
///     WHERE p.id = t.<fk> AND <parent visibility predicate over alias p>),
///   <canonical label expression over t>)
/// ```
///
/// The `COALESCE` fallback is the subject's own column or id, so a hidden parent
/// contributes no text to the result, its matches or its snippets. `parent_token`
/// names the registry entry whose `facets` the guard compiles with; every parent
/// used here declares no facet, so the guard predicate can only test the row id
/// and object type.
#[derive(Debug, Clone, Copy)]
pub struct ComposedLabel {
    pub parent_token: &'static str,
    pub parent_table: &'static str,
    /// Parent `object_type` literal, e.g. `'circuits.circuit'`.
    pub parent_object_type: &'static str,
    /// Parent foreign key on the subject row, e.g. `circuit_id`.
    pub fk: &'static str,
    /// Parent column that names the row, e.g. `cid`.
    pub column: &'static str,
}

/// Parent identity for records whose content-type label is not an identity
/// (`t.member_id::text`, `t.role`, `t.object_id::text`, `term_side || id`).
///
/// A polymorphic member (a circuit group assignment's member, an L2VPN
/// termination's assigned object) is deliberately not resolved: its visibility
/// cannot be compiled from one token, so the subject keeps its own canonical
/// label expression instead of projecting an unguarded label.
fn composed_label(token: &str) -> Option<ComposedLabel> {
    let label = match token {
        "circuits.circuittermination" => ComposedLabel {
            parent_token: "circuits.circuit",
            parent_table: "circuits_circuit",
            parent_object_type: "'circuits.circuit'",
            fk: "circuit_id",
            column: "cid",
        },
        "circuits.virtualcircuittermination" => ComposedLabel {
            parent_token: "circuits.virtualcircuit",
            parent_table: "circuits_virtualcircuit",
            parent_object_type: "'circuits.virtualcircuit'",
            fk: "virtual_circuit_id",
            column: "cid",
        },
        "circuits.circuitgroupassignment" => ComposedLabel {
            parent_token: "circuits.circuitgroup",
            parent_table: "circuits_circuitgroup",
            parent_object_type: "'circuits.circuitgroup'",
            fk: "group_id",
            column: "name",
        },
        "vpn.l2vpntermination" => ComposedLabel {
            parent_token: "vpn.l2vpn",
            parent_table: "vpn_l2vpn",
            parent_object_type: "'vpn.l2vpn'",
            fk: "l2vpn_id",
            column: "name",
        },
        "vpn.tunneltermination" => ComposedLabel {
            parent_token: "vpn.tunnel",
            parent_table: "vpn_tunnel",
            parent_object_type: "'vpn.tunnel'",
            fk: "tunnel_id",
            column: "name",
        },
        "tenancy.contactassignment" => ComposedLabel {
            parent_token: "tenancy.contact",
            parent_table: "tenancy_contact",
            parent_object_type: "'tenancy.contact'",
            fk: "contact_id",
            column: "name",
        },
        _ => return None,
    };
    Some(label)
}

/// Resolve the content-type definition of a registered subject token.
///
/// Presence for every descriptor is asserted by the module tests, so a miss here
/// is a build-time contract violation rather than request input.
#[must_use]
pub fn definition(token: &'static str) -> &'static ContentTypeDef {
    by_token(token).expect("search subject token must be registered in CONTENT_TYPES")
}

/// One registered content type that is deliberately not a search subject.
#[derive(Debug, Clone, Copy)]
pub struct SearchSubjectExclusion {
    pub token: &'static str,
    /// Concrete boundary, not a deferral.
    pub reason: &'static str,
}

/// Family registration list. This is the single place subjects are registered.
pub(super) const SUBJECT_FAMILIES: &[&[SearchSubjectDef]] = &[
    existing::SUBJECTS,
    dcim::SUBJECTS,
    ipam::SUBJECTS,
    circuits::SUBJECTS,
    vpn::SUBJECTS,
    wireless::SUBJECTS,
    virtualization::SUBJECTS,
    tenancy::SUBJECTS,
    extras::SUBJECTS,
    inventory::SUBJECTS,
    native::SUBJECTS,
];

/// Every registered search subject, in family order.
pub fn subjects() -> impl Iterator<Item = &'static SearchSubjectDef> {
    SUBJECT_FAMILIES.iter().flat_map(|family| family.iter())
}

/// Resolve one subject by its canonical token.
#[must_use]
pub fn search_subject(token: &str) -> Option<&'static SearchSubjectDef> {
    subjects().find(|subject| subject.token == token)
}

/// Resolve every subject matching one of `tokens`, preserving registry order.
/// An empty token list means every subject.
#[must_use]
pub fn selected(tokens: &[&str]) -> Vec<&'static SearchSubjectDef> {
    subjects()
        .filter(|subject| tokens.is_empty() || tokens.contains(&subject.token))
        .collect()
}

/// Declared non-subject content types, per family. A token here is still a
/// navigable record of some kind; it carries no search identity of its own.
pub(super) const EXCLUSION_FAMILIES: &[&[SearchSubjectExclusion]] = &[
    existing::EXCLUSIONS,
    dcim::EXCLUSIONS,
    ipam::EXCLUSIONS,
    circuits::EXCLUSIONS,
    vpn::EXCLUSIONS,
    wireless::EXCLUSIONS,
    virtualization::EXCLUSIONS,
    tenancy::EXCLUSIONS,
    extras::EXCLUSIONS,
    inventory::EXCLUSIONS,
    native::EXCLUSIONS,
];

/// Every declared exclusion, in family order.
pub fn exclusions() -> impl Iterator<Item = &'static SearchSubjectExclusion> {
    EXCLUSION_FAMILIES.iter().flat_map(|family| family.iter())
}

/// Tokens whose search visibility was compiled before the registry existed.
///
/// They keep their existing failure mode: an unevaluable scoped policy rejects
/// the request. Tokens added by this registry instead resolve to
/// `VisibilityPredicate::Never`, so an absent facet denies their rows without
/// failing the whole search.
pub const STRICT_VISIBILITY_TOKENS: &[&str] = &[
    "dcim.device",
    "virtualization.virtualmachine",
    "dcim.site",
    "ipam.ipaddress",
    "ipam.prefix",
    "tenancy.tenant",
    "dcim.region",
    "dcim.devicerole",
    "dcim.platform",
    "dcim.devicetype",
    "dcim.manufacturer",
    "virtualization.cluster",
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::inventory::domain::content_type::CONTENT_TYPES;

    use super::*;

    #[test]
    fn every_registered_content_type_is_a_subject_or_a_declared_exclusion() {
        let mut seen = HashSet::new();
        for subject in subjects() {
            assert!(
                seen.insert(subject.token),
                "duplicate search subject {}",
                subject.token
            );
            let definition = by_token(subject.token);
            assert!(
                definition.is_some(),
                "subject token {} is not registered in CONTENT_TYPES",
                subject.token
            );
        }
        let mut excluded = HashSet::new();
        for exclusion in exclusions() {
            assert!(
                by_token(exclusion.token).is_some(),
                "excluded token {} is not registered in CONTENT_TYPES",
                exclusion.token
            );
            assert!(
                !exclusion.reason.trim().is_empty(),
                "excluded token {} needs a concrete reason",
                exclusion.token
            );
            assert!(
                excluded.insert(exclusion.token),
                "duplicate exclusion {}",
                exclusion.token
            );
        }
        for definition in CONTENT_TYPES {
            let token = definition.token();
            assert!(
                seen.contains(token.as_str()) || excluded.contains(token.as_str()),
                "content type {token} is neither a search subject nor a declared exclusion"
            );
        }
        let duplicates = seen.intersection(&excluded).copied().collect::<Vec<_>>();
        assert!(
            duplicates.is_empty(),
            "tokens cannot be both subject and exclusion: {duplicates:?}"
        );
    }

    #[test]
    fn collection_access_subjects_are_public_records_with_no_row_predicate() {
        let mut gated = Vec::new();
        for token in INVENTORY_COLLECTION_ACCESS_SUBJECTS {
            let subject = search_subject(token)
                .unwrap_or_else(|| panic!("collection-access token {token} is not a subject"));
            assert!(
                subject.facets.is_empty(),
                "{token} uses the collection gate, so it must declare no facet"
            );
            assert!(
                !subject.builtins.is_empty(),
                "{token} must stay searchable by its identity column"
            );
            assert_eq!(
                subject.table,
                definition(subject.token).table,
                "{token} table drifted from CONTENT_TYPES"
            );
            gated.push(subject.token);
        }
        let from_registry = subjects()
            .filter(|subject| {
                access_mode(subject.token) == SearchAccessMode::InventoryCollectionRead
            })
            .map(|subject| subject.token)
            .collect::<Vec<_>>();
        assert_eq!(
            from_registry, gated,
            "the collection-access set must equal the registry's gated subjects"
        );
        assert_eq!(
            from_registry.len(),
            2,
            "the collection mode is a two-record exception, not a general access path"
        );
    }

    #[test]
    fn composed_labels_are_guarded_parent_identities() {
        let mut seen = HashSet::new();
        for subject in subjects() {
            let Some(composed) = subject.composed_label() else {
                continue;
            };
            assert!(
                seen.insert(subject.token),
                "duplicate composed label for {}",
                subject.token
            );
            let parent = search_subject(composed.parent_token)
                .unwrap_or_else(|| panic!("{} parent is not a subject", subject.token));
            assert_eq!(
                parent.table, composed.parent_table,
                "{} guard table must be the parent's registry table",
                subject.token
            );
            assert_eq!(
                parent.columns.object_type, composed.parent_object_type,
                "{} guard object_type must be the parent's canonical literal",
                subject.token
            );
            assert!(
                parent.facets.is_empty(),
                "{} guard parent {} declares facets, so the guard cannot render them",
                subject.token,
                composed.parent_token
            );
            assert_ne!(
                composed.column, "id",
                "{} composed label must name the parent, not its id",
                subject.token
            );
            assert_ne!(
                subject.label(),
                parent.label(),
                "{} composed label must resolve a different record than the subject",
                subject.token
            );
        }
        assert_eq!(seen.len(), 6, "expected six composed junction labels");
    }

    #[test]
    fn no_subject_projects_a_cross_table_value_without_a_guard() {
        for subject in subjects() {
            for builtin in subject.builtins {
                assert!(
                    !builtin.expression.to_ascii_lowercase().contains("select"),
                    "{} field {} reads another table; a plain subject has no guarded related projection",
                    subject.token,
                    builtin.key
                );
            }
        }
    }

    #[test]
    fn subject_table_and_visibility_columns_match_the_content_type_owner() {
        for subject in subjects() {
            let definition = definition(subject.token);
            assert_eq!(
                subject.table, definition.table,
                "{} table drifted from CONTENT_TYPES",
                subject.token
            );
            let expected_object_type = format!("'{}'", subject.token);
            assert_eq!(
                subject.columns.object_type, expected_object_type,
                "{} visibility object_type must be its canonical token literal",
                subject.token
            );
            assert_eq!(
                subject.columns.id, "t.id",
                "{} visibility id must use the subject alias",
                subject.token
            );
            for builtin in subject.builtins {
                assert!(
                    builtin.expression.contains("t.") || builtin.expression.contains("'"),
                    "{} field {} must be a trusted expression, not a bare column",
                    subject.token,
                    builtin.key
                );
            }
        }
    }
}
