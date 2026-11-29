//! Native inventory catalog records: the dataflow automation layer, which has no
//! inventory rail but does have public list routes.
//!
//! `inventory.application` and `inventory.application_role` are listed by
//! `api/rest/routes/inventory/native/catalog.rs:433` and `:204`,
//! `inventory.dataflow_group` by `:781`, `inventory.address_group` by `:1169`, and
//! `inventory.dataflow` by `api/rest/routes/inventory/native/dataflows.rs:391`.
//! Every one of those handlers authorizes the collection coarsely
//! (`ensure_inventory_collection_access(Action::Read)`), so no record declares a
//! visibility facet.
//!
//! Searchable fields are exactly the list owners' `push_search_ilike` sets
//! (`native/catalog_repository.rs:437-504`, `native/dataflow_repository.rs:799-805`).
//! Dataflow endpoint selectors, resolved addresses and transport payloads are not
//! part of that set and are not added here: the projection carries the record's
//! own descriptive text and nothing that could leak a credential or an endpoint.

use super::{SearchBuiltin, SearchSubjectDef, SearchSubjectExclusion, SubjectProjection, columns};
use crate::custom_fields::domain::ApplicabilitySqlSubject;

pub(super) const SUBJECTS: &[SearchSubjectDef] = &[
    SearchSubjectDef {
        token: "inventory.application",
        table: "inventory_application",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'inventory.application'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "inventory.applicationrole",
        table: "inventory_application_role",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'inventory.applicationrole'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "inventory.dataflow",
        table: "inventory_dataflow",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'inventory.dataflow'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "inventory.dataflowgroup",
        table: "inventory_dataflow_group",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'inventory.dataflowgroup'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "inventory.addressgroup",
        table: "inventory_address_group",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'inventory.addressgroup'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
];

pub(super) const EXCLUSIONS: &[SearchSubjectExclusion] = &[];
