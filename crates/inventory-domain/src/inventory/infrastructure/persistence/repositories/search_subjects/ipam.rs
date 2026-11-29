//! IPAM search subjects.
//!
//! Every record here has a public list route whose only authorization is a
//! coarse `ensure_access(Action::Read, ResourceType::Inventory)` (for example
//! `apps/api/src/api/rest/routes/inventory/ipam/vlans.rs:193`), so no facet list
//! is guaranteed and `facets` stays empty. The searchable fields are the list
//! owner's `push_search_ilike` columns over the subject alias `t`. Related-table
//! labels the list owners search (site, tenant, RIR, translation policy) are not
//! registered: a plain subject has no guarded related projection, so a parent
//! the caller cannot read would contribute match and snippet text.
//!
//! Record identity is `ContentTypeDef::label_expression` and is never restated
//! here. `ipam.ipaddress` and `ipam.prefix` are registered in `existing`.

use crate::custom_fields::domain::ApplicabilitySqlSubject;

use super::{SearchBuiltin, SearchSubjectDef, SearchSubjectExclusion, SubjectProjection, columns};

pub(super) const SUBJECTS: &[SearchSubjectDef] = &[
    SearchSubjectDef {
        token: "ipam.vlan",
        table: "ipam_vlan",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'ipam.vlan'", "t.tenant_id", "t.site_id", "t.status"),
        builtins: &[
            SearchBuiltin::integer("vid", "t.vid"),
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("status", "t.status", None),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.vlangroup",
        table: "ipam_vlangroup",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'ipam.vlangroup'",
            "t.tenant_id",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::integer("external_id", "t.external_id"),
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::text("vid_ranges", "t.vid_ranges::text", Some("VLAN ID ranges")),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("tags", "t.tags::text", Some("Tags")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.vrf",
        table: "ipam_vrf",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'ipam.vrf'", "t.tenant_id", "NULL::uuid", "NULL::text"),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("rd", "t.rd", Some("Route distinguisher")),
            SearchBuiltin::text(
                "enforce_unique",
                "t.enforce_unique::text",
                Some("Enforce unique"),
            ),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.routetarget",
        table: "ipam_routetarget",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'ipam.routetarget'",
            "t.tenant_id",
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
        token: "ipam.rir",
        table: "ipam_rir",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'ipam.rir'", "NULL::uuid", "NULL::uuid", "NULL::text"),
        builtins: &[
            SearchBuiltin::integer("external_id", "t.external_id"),
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::text("is_private", "t.is_private::text", Some("Private")),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("tags", "t.tags::text", Some("Tags")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.asn",
        table: "ipam_asn",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'ipam.asn'", "t.tenant_id", "NULL::uuid", "NULL::text"),
        builtins: &[
            SearchBuiltin::integer("asn", "t.asn"),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.asnrange",
        table: "ipam_asnrange",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'ipam.asnrange'", "t.tenant_id", "NULL::uuid", "NULL::text"),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::integer("start", "t.start"),
            SearchBuiltin::integer("end", "t.\"end\""),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.iprange",
        table: "ipam_iprange",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'ipam.iprange'", "t.tenant_id", "NULL::uuid", "t.status"),
        builtins: &[
            SearchBuiltin::text(
                "start_address",
                "t.start_address::text",
                Some("Start address"),
            ),
            SearchBuiltin::text("end_address", "t.end_address::text", Some("End address")),
            SearchBuiltin::integer("size", "t.size"),
            SearchBuiltin::text("status", "t.status", None),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.aggregate",
        table: "ipam_aggregate",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'ipam.aggregate'",
            "t.tenant_id",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("prefix", "t.prefix::text", Some("Prefix")),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.service",
        table: "ipam_service",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'ipam.service'", "NULL::uuid", "NULL::uuid", "NULL::text"),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text(
                "port_mappings",
                "t.port_mappings::text",
                Some("Port mappings"),
            ),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.servicetemplate",
        table: "ipam_servicetemplate",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'ipam.servicetemplate'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text(
                "port_mappings",
                "t.port_mappings::text",
                Some("Port mappings"),
            ),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.role",
        table: "ipam_role",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'ipam.role'", "NULL::uuid", "NULL::uuid", "NULL::text"),
        builtins: &[
            SearchBuiltin::integer("external_id", "t.external_id"),
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::integer("weight", "t.weight"),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("tags", "t.tags::text", Some("Tags")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.fhrpgroup",
        table: "ipam_fhrpgroup",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'ipam.fhrpgroup'", "NULL::uuid", "NULL::uuid", "NULL::text"),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("protocol", "t.protocol", Some("Protocol")),
            SearchBuiltin::integer("group_id", "t.group_id"),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.vlantranslationpolicy",
        table: "ipam_vlantranslationpolicy",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'ipam.vlantranslationpolicy'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.vlantranslationrule",
        table: "ipam_vlantranslationrule",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'ipam.vlantranslationrule'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::integer("local_vid", "t.local_vid"),
            SearchBuiltin::integer("remote_vid", "t.remote_vid"),
        ],
        projection: SubjectProjection::Plain,
    },
];

pub(super) const EXCLUSIONS: &[SearchSubjectExclusion] = &[];
