//! Virtualization subjects other than `virtualization.virtualmachine`, which the
//! existing connection-target projection already owns.
//!
//! Every record here is reached by its own list route, and those routes authorize
//! the collection coarsely (`ensure_access(Action::Read, ResourceType::Inventory)`)
//! without compiling a typed row predicate; the only exception is
//! `virtualization.cluster`, whose tenant facet is part of the current search
//! read-model (`api/rest/routes/inventory/search.rs:68`).

use super::{SearchBuiltin, SearchSubjectDef, SearchSubjectExclusion, SubjectProjection, columns};
use crate::access_control::domain::Facet;
use crate::custom_fields::domain::ApplicabilitySqlSubject;

pub(super) const SUBJECTS: &[SearchSubjectDef] = &[
    SearchSubjectDef {
        token: "virtualization.vminterface",
        table: "virtualization_vminterface",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'virtualization.vminterface'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("mode", "t.mode", None),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "virtualization.cluster",
        table: "virtualization_cluster",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[Facet::TenantId],
        columns: columns(
            "'virtualization.cluster'",
            "t.tenant_id",
            "NULL::uuid",
            "t.status",
        ),
        builtins: &[SearchBuiltin::text("name", "t.name", None)],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "virtualization.clustergroup",
        table: "virtualization_clustergroup",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'virtualization.clustergroup'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[SearchBuiltin::text("name", "t.name", None)],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "virtualization.clustertype",
        table: "virtualization_clustertype",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'virtualization.clustertype'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[SearchBuiltin::text("name", "t.name", None)],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "virtualization.virtualdisk",
        table: "virtualization_virtualdisk",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'virtualization.virtualdisk'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::integer("size", "t.size"),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "virtualization.virtualmachinetype",
        table: "virtualization_virtualmachinetype",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'virtualization.virtualmachinetype'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", None),
        ],
        projection: SubjectProjection::Plain,
    },
];

pub(super) const EXCLUSIONS: &[SearchSubjectExclusion] = &[];
