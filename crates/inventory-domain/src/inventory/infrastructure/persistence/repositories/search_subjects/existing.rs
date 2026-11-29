//! The six inventory records that already had a search projection before the
//! registry existed. Their tables, labels, search fields and visibility columns
//! are carried over unchanged from `search_repository::subject`; `Device` and
//! `VirtualMachine` keep the connection-target projection.

use crate::access_control::domain::Facet;
use crate::custom_fields::domain::ApplicabilitySqlSubject;

use super::{
    SearchBuiltin, SearchSubjectDef, SearchSubjectExclusion, SubjectProjection, VisibilityColumns,
    columns,
};

pub(super) const SUBJECTS: &[SearchSubjectDef] = &[
    SearchSubjectDef {
        token: "dcim.device",
        table: "dcim_device",
        applicability: ApplicabilitySqlSubject::Device,
        facets: &[Facet::SiteId, Facet::RoleId, Facet::TenantId, Facet::Status],
        columns: device_columns(),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("serial", "t.serial", None),
            SearchBuiltin::text("asset_tag", "t.asset_tag", None),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("status", "t.status", None),
        ],
        projection: SubjectProjection::Host {
            target_kind: "device",
        },
    },
    SearchSubjectDef {
        token: "virtualization.virtualmachine",
        table: "virtualization_virtualmachine",
        applicability: ApplicabilitySqlSubject::VirtualMachine,
        facets: &[Facet::SiteId, Facet::RoleId, Facet::TenantId, Facet::Status],
        columns: host_columns("'virtualization.virtualmachine'"),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("serial", "t.serial", None),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("status", "t.status", None),
            SearchBuiltin::number("vcpus", "t.vcpus"),
            SearchBuiltin::integer("memory", "t.memory"),
            SearchBuiltin::integer("disk", "t.disk"),
        ],
        projection: SubjectProjection::Host {
            target_kind: "virtual_machine",
        },
    },
    SearchSubjectDef {
        token: "dcim.site",
        table: "dcim_site",
        applicability: ApplicabilitySqlSubject::Site,
        facets: &[Facet::TenantId, Facet::Status],
        columns: columns("'dcim.site'", "t.tenant_id", "NULL::uuid", "t.status"),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("status", "t.status", None),
            SearchBuiltin::text("facility", "t.facility", None),
            SearchBuiltin::number("latitude", "t.latitude"),
            SearchBuiltin::number("longitude", "t.longitude"),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.ipaddress",
        table: "ipam_ipaddress",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[Facet::TenantId, Facet::Status],
        columns: columns("'ipam.ipaddress'", "t.tenant_id", "NULL::uuid", "t.status"),
        builtins: &[
            SearchBuiltin::text("address", "t.address::text", None),
            SearchBuiltin::text("dns_name", "t.dns_name", None),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("status", "t.status", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "ipam.prefix",
        table: "ipam_prefix",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[Facet::TenantId, Facet::Status],
        columns: columns("'ipam.prefix'", "t.tenant_id", "NULL::uuid", "t.status"),
        builtins: &[
            SearchBuiltin::text("prefix", "t.prefix::text", None),
            SearchBuiltin::text("description", "t.description", None),
            SearchBuiltin::text("status", "t.status", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "tenancy.tenant",
        table: "tenancy_tenant",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'tenancy.tenant'", "NULL::uuid", "NULL::uuid", "NULL::text"),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("slug", "t.slug", None),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
];

pub(super) const EXCLUSIONS: &[SearchSubjectExclusion] = &[];

const fn device_columns() -> VisibilityColumns {
    host_columns("'dcim.device'")
}

/// Connection-target columns: role, site, platform and cluster facets plus the
/// row's site-region subquery. `object_type` is the subject's canonical literal.
const fn host_columns(object_type: &'static str) -> VisibilityColumns {
    VisibilityColumns {
        id: "t.id",
        object_type,
        role_id: "t.role_id",
        site_id: "t.site_id",
        region_id: "(SELECT region_id FROM dcim_site WHERE id=t.site_id)",
        tenant_id: "t.tenant_id",
        platform_id: "t.platform_id",
        cluster_id: "t.cluster_id",
        status: "t.status",
        inventory_attributes: None,
    }
}
