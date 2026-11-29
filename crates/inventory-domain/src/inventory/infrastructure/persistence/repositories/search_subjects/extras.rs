//! Tag subject. Native Tag rows live in `inventory_tag`, not an `extras_` table
//! (`CONTENT_TYPES` comment at `domain/content_type.rs:995`).
//!
//! The Tag read route compiles its own row predicate with no facets
//! (`api/rest/routes/inventory/extras/tags.rs:42`), and `extras.tag` is the one
//! inventory type whose typed projection carries JSON attributes rather than
//! facet columns (`object_types`). [`VisibilityColumns::inventory_attributes`]
//! therefore has to carry the canonical Tag attribute expression: without it an
//! `InventoryAttributeEq` leaf renders `FALSE`
//! (`repositories/visibility_sql.rs:127-140`), which would drop tag rows from
//! every attribute-scoped read instead of evaluating the policy. The expression
//! is the same constant the object-reference projection uses
//! (`repositories/object_ref_resolver.rs:299-300`).

use crate::custom_fields::domain::ApplicabilitySqlSubject;

use super::super::extras::tag_repository::TAG_POLICY_ATTRIBUTES;
use super::{
    SearchBuiltin, SearchSubjectDef, SearchSubjectExclusion, SubjectProjection, VisibilityColumns,
};

pub(super) const SUBJECTS: &[SearchSubjectDef] = &[SearchSubjectDef {
    token: "extras.tag",
    table: "inventory_tag",
    applicability: ApplicabilitySqlSubject::Other,
    facets: &[],
    columns: VisibilityColumns {
        id: "t.id",
        object_type: "'extras.tag'",
        role_id: "NULL::uuid",
        site_id: "NULL::uuid",
        region_id: "NULL::uuid",
        tenant_id: "NULL::uuid",
        platform_id: "NULL::uuid",
        cluster_id: "NULL::uuid",
        status: "NULL::text",
        inventory_attributes: Some(TAG_POLICY_ATTRIBUTES),
    },
    builtins: &[
        SearchBuiltin::text("name", "t.name", None),
        SearchBuiltin::text("slug", "t.slug", None),
        SearchBuiltin::text("description", "t.description", None),
    ],
    projection: SubjectProjection::Plain,
}];

pub(super) const EXCLUSIONS: &[SearchSubjectExclusion] = &[];
