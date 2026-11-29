//! Tenancy subjects other than `tenancy.tenant`, which the existing projection
//! already carries.
//!
//! All five records are served by their own list routes under
//! `api/rest/routes/inventory/tenancy/`, and each of those handlers authorizes
//! the collection with a coarse `ensure_access(Action::Read,
//! ResourceType::Inventory)` instead of compiling a typed row predicate, so none
//! of them declares a visibility facet.
//!
//! `tenancy.contactassignment` has no `name` column: its canonical label is the
//! target object id (`ContentTypeDef::label_expression`). The registry carries
//! the composed identity as a guarded parent projection
//! (`SearchSubjectDef::composed_label`, parent `tenancy.contact`), not as a
//! searchable field: a plain subject has no guarded related-field projection, so
//! a correlated subquery here would leak a contact name to a caller who cannot
//! read that contact.

use super::{SearchBuiltin, SearchSubjectDef, SearchSubjectExclusion, SubjectProjection, columns};
use crate::custom_fields::domain::ApplicabilitySqlSubject;

pub(super) const SUBJECTS: &[SearchSubjectDef] = &[
    SearchSubjectDef {
        token: "tenancy.tenantgroup",
        table: "tenancy_tenantgroup",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'tenancy.tenantgroup'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[SearchBuiltin::text("name", "t.name", None)],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "tenancy.contact",
        table: "tenancy_contact",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'tenancy.contact'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("email", "t.email", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "tenancy.contactrole",
        table: "tenancy_contactrole",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'tenancy.contactrole'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "tenancy.contactgroup",
        table: "tenancy_contactgroup",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'tenancy.contactgroup'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "tenancy.contactassignment",
        table: "tenancy_contactassignment",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'tenancy.contactassignment'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("object_id", "t.object_id::text", Some("Target object")),
            SearchBuiltin::text("priority", "t.priority", Some("Priority")),
        ],
        projection: SubjectProjection::Plain,
    },
];

pub(super) const EXCLUSIONS: &[SearchSubjectExclusion] = &[];
