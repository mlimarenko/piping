//! VPN search subjects.
//!
//! Every record here has a public list route whose only authorization is a
//! coarse `ensure_access`/`ensure_inventory_collection_access` collection gate
//! (for example `apps/api/src/api/rest/routes/inventory/vpn/tunnels.rs:102`), so
//! no facet list is guaranteed and `facets` stays empty. The searchable fields
//! are the list owner's `push_search_ilike` columns over the subject alias `t`.
//! A related-table label the list owner searches (the L2VPN name) is not
//! registered: a plain subject has no guarded related projection, so the
//! descriptor would expose a hidden parent's text.
//!
//! No key material is a search source. `vpn_ikepolicy.preshared_key` is a
//! column the IKE policy list deliberately does not search, and it stays out of
//! this registry.

use crate::custom_fields::domain::ApplicabilitySqlSubject;

use super::{SearchBuiltin, SearchSubjectDef, SearchSubjectExclusion, SubjectProjection, columns};

pub(super) const SUBJECTS: &[SearchSubjectDef] = &[
    SearchSubjectDef {
        token: "vpn.tunnel",
        table: "vpn_tunnel",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'vpn.tunnel'", "t.tenant_id", "NULL::uuid", "t.status"),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("status", "t.status", None),
            SearchBuiltin::text("encapsulation", "t.encapsulation", Some("Encapsulation")),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
            SearchBuiltin::integer("tunnel_id", "t.tunnel_id"),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "vpn.tunnelgroup",
        table: "vpn_tunnelgroup",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'vpn.tunnelgroup'",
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
        token: "vpn.tunneltermination",
        table: "vpn_tunneltermination",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'vpn.tunneltermination'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("role", "t.role", Some("Role")),
            SearchBuiltin::text("tunnel_id", "t.tunnel_id::text", Some("Tunnel")),
            SearchBuiltin::text(
                "termination_type_id",
                "t.termination_type_id::text",
                Some("Termination type"),
            ),
            SearchBuiltin::text(
                "termination_id",
                "t.termination_id::text",
                Some("Termination"),
            ),
            SearchBuiltin::text("outside_ip_id", "t.outside_ip_id::text", Some("Outside IP")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "vpn.l2vpn",
        table: "vpn_l2vpn",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'vpn.l2vpn'", "t.tenant_id", "NULL::uuid", "t.status"),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
            SearchBuiltin::integer("identifier", "t.identifier"),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "vpn.l2vpntermination",
        table: "vpn_l2vpntermination",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'vpn.l2vpntermination'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[SearchBuiltin::text(
            "assigned_object_id",
            "t.assigned_object_id::text",
            Some("Assigned object"),
        )],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "vpn.ikepolicy",
        table: "vpn_ikepolicy",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'vpn.ikepolicy'", "NULL::uuid", "NULL::uuid", "NULL::text"),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::integer("version", "t.version"),
            SearchBuiltin::text("mode", "t.mode", Some("Mode")),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "vpn.ikeproposal",
        table: "vpn_ikeproposal",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'vpn.ikeproposal'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text(
                "authentication_method",
                "t.authentication_method",
                Some("Authentication method"),
            ),
            SearchBuiltin::text(
                "encryption_algorithm",
                "t.encryption_algorithm",
                Some("Encryption algorithm"),
            ),
            SearchBuiltin::text(
                "authentication_algorithm",
                "t.authentication_algorithm",
                Some("Authentication algorithm"),
            ),
            SearchBuiltin::integer("group", "t.\"group\""),
            SearchBuiltin::integer("sa_lifetime", "t.sa_lifetime"),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "vpn.ipsecpolicy",
        table: "vpn_ipsecpolicy",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'vpn.ipsecpolicy'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::integer("pfs_group", "t.pfs_group"),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "vpn.ipsecproposal",
        table: "vpn_ipsecproposal",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'vpn.ipsecproposal'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text(
                "encryption_algorithm",
                "t.encryption_algorithm",
                Some("Encryption algorithm"),
            ),
            SearchBuiltin::text(
                "authentication_algorithm",
                "t.authentication_algorithm",
                Some("Authentication algorithm"),
            ),
            SearchBuiltin::integer("sa_lifetime_seconds", "t.sa_lifetime_seconds"),
            SearchBuiltin::integer("sa_lifetime_data", "t.sa_lifetime_data"),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "vpn.ipsecprofile",
        table: "vpn_ipsecprofile",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'vpn.ipsecprofile'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("mode", "t.mode", Some("Mode")),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("comments", "t.comments", Some("Comments")),
        ],
        projection: SubjectProjection::Plain,
    },
];

pub(super) const EXCLUSIONS: &[SearchSubjectExclusion] = &[];
