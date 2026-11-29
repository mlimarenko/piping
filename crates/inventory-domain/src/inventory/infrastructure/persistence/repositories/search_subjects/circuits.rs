//! Circuits search subjects.
//!
//! Every record here has a public list route whose only authorization is a
//! coarse `ensure_access`/`ensure_inventory_collection_access` collection gate
//! (for example `apps/api/src/api/rest/routes/inventory/circuits/circuit.rs:223`),
//! so no facet list is guaranteed and `facets` stays empty. The searchable fields
//! are the list owner's `push_search_ilike` columns over the subject alias `t`.
//! Related labels the list owners search (provider, type, tenant, group,
//! interface, member) are not registered: a plain subject has no guarded related
//! projection.
//!
//! Three junction records have no identity in `label_expression`. The registry
//! supplies their display identity through `SearchSubjectDef::composed_label`,
//! a guarded parent projection: a circuit termination shows the circuit `cid`,
//! a virtual-circuit termination the virtual-circuit `cid`, and a group
//! assignment the group name. The member of a group assignment is polymorphic,
//! so it is not resolved.

use crate::custom_fields::domain::ApplicabilitySqlSubject;

use super::{SearchBuiltin, SearchSubjectDef, SearchSubjectExclusion, SubjectProjection, columns};

pub(super) const SUBJECTS: &[SearchSubjectDef] = &[
    SearchSubjectDef {
        token: "circuits.provider",
        table: "circuits_provider",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'circuits.provider'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "circuits.circuit",
        table: "circuits_circuit",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'circuits.circuit'",
            "t.tenant_id",
            "NULL::uuid",
            "t.status",
        ),
        builtins: &[
            SearchBuiltin::text("cid", "t.cid::text", Some("Circuit ID")),
            SearchBuiltin::text("status", "t.status", None),
            SearchBuiltin::text("install_date", "t.install_date::text", Some("Install date")),
            SearchBuiltin::text(
                "termination_date",
                "t.termination_date::text",
                Some("Termination date"),
            ),
            SearchBuiltin::integer("commit_rate", "t.commit_rate"),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
            SearchBuiltin::number("distance", "t.distance"),
            SearchBuiltin::text("distance_unit", "t.distance_unit", Some("Distance unit")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "circuits.circuittype",
        table: "circuits_circuittype",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'circuits.circuittype'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::text("color", "t.color", Some("Color")),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "circuits.circuitgroup",
        table: "circuits_circuitgroup",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'circuits.circuitgroup'",
            "t.tenant_id",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "circuits.circuitgroupassignment",
        table: "circuits_circuitgroupassignment",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'circuits.circuitgroupassignment'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[SearchBuiltin::text(
            "priority",
            "t.priority",
            Some("Priority"),
        )],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "circuits.provideraccount",
        table: "circuits_provideraccount",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'circuits.provideraccount'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("account", "t.account", Some("Account")),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "circuits.providernetwork",
        table: "circuits_providernetwork",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'circuits.providernetwork'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("service_id", "t.service_id", Some("Service ID")),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "circuits.circuittermination",
        table: "circuits_circuittermination",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'circuits.circuittermination'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("term_side", "t.term_side", Some("Termination side")),
            SearchBuiltin::text("xconnect_id", "t.xconnect_id", Some("Cross-connect ID")),
            SearchBuiltin::text("pp_info", "t.pp_info", Some("Patch panel info")),
            SearchBuiltin::integer("port_speed", "t.port_speed"),
            SearchBuiltin::integer("upstream_speed", "t.upstream_speed"),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "circuits.virtualcircuit",
        table: "circuits_virtualcircuit",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'circuits.virtualcircuit'",
            "t.tenant_id",
            "NULL::uuid",
            "t.status",
        ),
        builtins: &[
            SearchBuiltin::text("cid", "t.cid::text", Some("Circuit ID")),
            SearchBuiltin::text("status", "t.status", None),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "circuits.virtualcircuittype",
        table: "circuits_virtualcircuittype",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'circuits.virtualcircuittype'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::text("color", "t.color", Some("Color")),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "circuits.virtualcircuittermination",
        table: "circuits_virtualcircuittermination",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'circuits.virtualcircuittermination'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("role", "t.role", Some("Role")),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
];

pub(super) const EXCLUSIONS: &[SearchSubjectExclusion] = &[];
