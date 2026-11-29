//! Inventory discovery repository.
//!
//! Returns the unified host view (devices + virtual machines, plus `service`
//! rows when a caller explicitly asks for them) used by monitoring and
//! service-discovery endpoints. Keeps the cross-table query inside the
//! inventory context and off the handler layer.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_and, push_visibility_expr};
use crate::access_control::domain::VisibilityPredicate;
use crate::errors::AppError;
use crate::inventory::domain::{
    DiscoveryHostFilters, DiscoveryHostRow, DiscoveryInterfaceAddress, DiscoveryIpAddress,
    DiscoveryIpAddressParent, DiscoveryServiceIdentity, DiscoveryServiceParent,
    DiscoveryVisibility, IP_ADDRESS_DISCOVERY_KIND,
};
use crate::shared::row::col;

/// Facet columns of the discovery `hosts` CTE for the row-visibility predicate.
/// `visibility_site_id` is the row's RAW site (a VM's own
/// `site_id`, no cluster fallback) so the filter decides exactly like the
/// per-target enforcement sites and the device/VM list read-models; the
/// display-oriented `h.site_id` keeps its cluster fallback.
///
/// These are the HOST columns: device and virtual-machine rows always carry
/// them, and a service row carries its parent's values in the same columns, so
/// the same expressions decide a service row's parent.
const DISCOVERY_HOST_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "h.host_id",
    object_type: "CASE h.kind WHEN 'device' THEN 'dcim.device' WHEN 'virtual_machine' THEN 'virtualization.virtualmachine' ELSE NULL END",
    role_id: "h.role_id",
    site_id: "h.visibility_site_id",
    region_id: "(SELECT region_site.region_id FROM dcim_site region_site WHERE region_site.id = h.visibility_site_id)",
    tenant_id: "h.tenant_id",
    platform_id: "h.platform_id",
    cluster_id: "h.cluster_id",
    status: "h.status",
    inventory_attributes: None,
};

/// The same facets read as the parent of a service row: the id is the parent
/// object and the type is its own canonical token, so a policy decided for a
/// device parent compares against `dcim.device`, not against the service.
const DISCOVERY_SERVICE_PARENT_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "h.parent_id",
    object_type: "CASE h.parent_kind WHEN 'device' THEN 'dcim.device' WHEN 'virtual_machine' THEN 'virtualization.virtualmachine' ELSE NULL END",
    ..DISCOVERY_HOST_VISIBILITY_COLUMNS
};

/// An `ipam.fhrpgroup` parent: that type has no site/tenant/role/status facet
/// and no address of its own, so the facet columns stay NULL and the type is a
/// literal. The compiled fhrpgroup projection supplies no facet, and a NULL
/// facet keeps any facet comparison fail-closed.
const DISCOVERY_SERVICE_FHRP_PARENT_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "h.parent_id",
    object_type: "'ipam.fhrpgroup'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// The service object itself: `ipam_service` has no site/tenant/role/status of
/// its own, so those facet columns are NULL and the id is the service's own.
const DISCOVERY_SERVICE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "h.host_id",
    object_type: "'ipam.service'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// An `ip_address` row itself: `ipam_ipaddress` supplies its own tenant and
/// status, and no site/role/platform/cluster facet exists on the row. The JSON
/// attribute projection is absent: a stored attribute constraint the typed
/// compiler cannot evaluate on these columns denies the row instead of matching
/// an inherited value.
const DISCOVERY_IP_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "h.host_id",
    object_type: "'ipam.ipaddress'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "h.tenant_id",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "h.status",
    inventory_attributes: None,
};

/// The assigned object of an `ip_address` row, already resolved to the owner
/// that decides visibility: a `dcim.interface` contributes its device, a
/// `virtualization.vminterface` its virtual machine, and an `ipam.fhrpgroup`
/// itself (with no facet of its own).
const DISCOVERY_IP_PARENT_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "h.ip_parent_id",
    object_type: "CASE h.ip_parent_kind WHEN 'device' THEN 'dcim.device' WHEN 'virtual_machine' THEN 'virtualization.virtualmachine' WHEN 'fhrpgroup' THEN 'ipam.fhrpgroup' END",
    role_id: "h.ip_parent_role_id",
    site_id: "h.ip_parent_site_id",
    region_id: "(SELECT region_site.region_id FROM dcim_site region_site WHERE region_site.id = h.ip_parent_site_id)",
    tenant_id: "h.ip_parent_tenant_id",
    platform_id: "h.ip_parent_platform_id",
    cluster_id: "h.ip_parent_cluster_id",
    status: "h.ip_parent_status",
    inventory_attributes: None,
};

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait DiscoveryRepository: Send + Sync {
    /// List the unified host view. `filters.kinds` selects the kinds: an absent
    /// filter keeps the host-only view, so `service` rows reach only a caller
    /// that names them. `visibility` is the caller's compiled row visibility;
    /// `None` means an unfiltered, trusted-infrastructure read (vmagent HTTP SD,
    /// the list-labels poller, per-target flows already gated by
    /// `Read × CONNECTION_TARGET`). A service row is admitted by its own
    /// `ipam.service` leg AND its parent's leg, never by an inherited facet.
    async fn list_discovery_hosts(
        &self,
        filters: &DiscoveryHostFilters,
        visibility: Option<&DiscoveryVisibility>,
    ) -> Result<Vec<DiscoveryHostRow>, AppError>;

    /// Filter caller-supplied host ids down to the ones `visibility` admits —
    /// the row-level gate for id-keyed batch reads (host labels). Ids that do
    /// not resolve to a device/VM are dropped (fail-closed).
    async fn list_visible_host_ids(
        &self,
        host_ids: &[Uuid],
        visibility: &VisibilityPredicate,
    ) -> Result<Vec<Uuid>, AppError>;
}

#[derive(Clone)]
pub struct SqlxDiscoveryRepository {
    pool: PgPool,
}

impl SqlxDiscoveryRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl DiscoveryRepository for SqlxDiscoveryRepository {
    async fn list_discovery_hosts(
        &self,
        filters: &DiscoveryHostFilters,
        visibility: Option<&DiscoveryVisibility>,
    ) -> Result<Vec<DiscoveryHostRow>, AppError> {
        let mut connection = self
            .pool
            .acquire()
            .await
            .map_err(AppError::DatabaseSource)?;
        Self::list_discovery_hosts_on(&mut connection, filters, visibility).await
    }

    async fn list_visible_host_ids(
        &self,
        host_ids: &[Uuid],
        visibility: &VisibilityPredicate,
    ) -> Result<Vec<Uuid>, AppError> {
        self.list_visible_host_ids_inner(host_ids, visibility).await
    }
}

impl SqlxDiscoveryRepository {
    pub async fn list_discovery_hosts_on(
        connection: &mut PgConnection,
        filters: &DiscoveryHostFilters,
        visibility: Option<&DiscoveryVisibility>,
    ) -> Result<Vec<DiscoveryHostRow>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            WITH host_rows AS (
                SELECT
                    d.id AS host_id,
                    COALESCE(NULLIF(TRIM(d.name), ''), d.id::text) AS host_name,
                    COALESCE(
                        NULLIF(split_part(ip4.address::text, '/', 1), ''),
                        NULLIF(split_part(ip6.address::text, '/', 1), ''),
                        COALESCE(NULLIF(TRIM(d.name), ''), d.id::text)
                    ) AS host_address,
                    'device'::text AS kind,
                    d.site_id AS site_id,
                    d.site_id AS visibility_site_id,
                    d.tenant_id AS tenant_id,
                    d.role_id AS role_id,
                    d.rack_id AS rack_id,
                    d.cluster_id AS cluster_id,
                    d.status AS status,
                    d.platform_id AS platform_id,
                    d.device_type_id AS device_type_id,
                    NULLIF(TRIM(d.serial), '') AS serial,
                    NULLIF(TRIM(d.asset_tag), '') AS asset_tag,
                    NULLIF(TRIM(d.description), '') AS description,
                    NULLIF(TRIM(d.comments), '') AS comments,
                    NULLIF(split_part(ip4.address::text, '/', 1), '') AS primary_ip4,
                    NULLIF(split_part(ip6.address::text, '/', 1), '') AS primary_ip6,
                    d.local_context_data AS local_context_data,
                    d.custom_field_data AS custom_field_data,
                    d.tags AS tags
                FROM dcim_device d
                LEFT JOIN ipam_ipaddress ip4 ON ip4.id = d.primary_ip4_id
                LEFT JOIN ipam_ipaddress ip6 ON ip6.id = d.primary_ip6_id

                UNION ALL

                SELECT
                    vm.id AS host_id,
                    COALESCE(NULLIF(TRIM(vm.name), ''), vm.id::text) AS host_name,
                    COALESCE(
                        NULLIF(split_part(ip4.address::text, '/', 1), ''),
                        NULLIF(split_part(ip6.address::text, '/', 1), ''),
                        COALESCE(NULLIF(TRIM(vm.name), ''), vm.id::text)
                    ) AS host_address,
                    'virtual_machine'::text AS kind,
                    -- A VM's effective site is its own site_id, falling back to
                    -- the denormalized site of its cluster (NetBox scope→site).
                    COALESCE(vm.site_id, vc._site_id) AS site_id,
                    vm.site_id AS visibility_site_id,
                    vm.tenant_id AS tenant_id,
                    vm.role_id AS role_id,
                    NULL::uuid AS rack_id,
                    vm.cluster_id AS cluster_id,
                    vm.status AS status,
                    vm.platform_id AS platform_id,
                    NULL::uuid AS device_type_id,
                    NULLIF(TRIM(vm.serial), '') AS serial,
                    NULL::text AS asset_tag,
                    NULLIF(TRIM(vm.description), '') AS description,
                    NULLIF(TRIM(vm.comments), '') AS comments,
                    NULLIF(split_part(ip4.address::text, '/', 1), '') AS primary_ip4,
                    NULLIF(split_part(ip6.address::text, '/', 1), '') AS primary_ip6,
                    vm.local_context_data AS local_context_data,
                    vm.custom_field_data AS custom_field_data,
                    vm.tags AS tags
                FROM virtualization_virtualmachine vm
                LEFT JOIN ipam_ipaddress ip4 ON ip4.id = vm.primary_ip4_id
                LEFT JOIN ipam_ipaddress ip6 ON ip6.id = vm.primary_ip6_id
                LEFT JOIN virtualization_cluster vc ON vc.id = vm.cluster_id
            ),
            service_targets AS (
                -- A service is a target in its own right: its own identity and
                -- description, its own bindings and tags, and the scope facts
                -- of the object it is declared on. The parent must be the object
                -- the service's real `ipam.service` parent content type names —
                -- a device, a virtual machine, or an FHRP group — and it must
                -- still exist. Anything else (a dangling id, an unknown parent
                -- type) is excluded instead of inventing a facet or an address.
                --
                -- The address stays NULL when there is no usable one: the row
                -- must survive the candidate scan so coverage can explain it,
                -- and the render path never turns an empty address into a
                -- target. `port_mappings` is deliberately absent: listener
                -- ports are not monitoring endpoints.
                SELECT
                    svc.id AS host_id,
                    COALESCE(NULLIF(TRIM(svc.name), ''), svc.id::text) AS host_name,
                    COALESCE(svc_ip.address, svc_host_parent.primary_ip4, svc_host_parent.primary_ip6, '') AS host_address,
                    'service'::text AS kind,
                    svc_host_parent.site_id AS site_id,
                    svc_host_parent.visibility_site_id AS visibility_site_id,
                    svc_host_parent.tenant_id AS tenant_id,
                    svc_host_parent.role_id AS role_id,
                    svc_host_parent.rack_id AS rack_id,
                    svc_host_parent.cluster_id AS cluster_id,
                    svc_host_parent.status AS status,
                    svc_host_parent.platform_id AS platform_id,
                    NULL::uuid AS device_type_id,
                    NULL::text AS serial,
                    NULL::text AS asset_tag,
                    NULLIF(TRIM(svc.description), '') AS description,
                    NULLIF(TRIM(svc.comments), '') AS comments,
                    NULL::text AS primary_ip4,
                    NULL::text AS primary_ip6,
                    NULL::jsonb AS local_context_data,
                    svc.custom_field_data AS custom_field_data,
                    svc.tags AS tags,
                    svc.parent_object_id AS parent_id,
                    COALESCE(
                        svc_host_parent.host_name,
                        NULLIF(TRIM(svc_fhrp_parent.name), ''),
                        svc_fhrp_parent.protocol || ' ' || svc_fhrp_parent.group_id::text
                    ) AS parent_name,
                    COALESCE(svc_host_parent.kind, 'fhrpgroup') AS parent_kind,
                    CASE
                        WHEN svc_ip.address IS NOT NULL THEN 'service_ipaddress'
                        WHEN COALESCE(svc_host_parent.primary_ip4, svc_host_parent.primary_ip6) IS NOT NULL
                            THEN 'parent_address'
                    END AS address_source
                FROM ipam_service svc
                JOIN inventory_content_type pct ON pct.id = svc.parent_object_type_id
                LEFT JOIN host_rows svc_host_parent
                  ON svc_host_parent.host_id = svc.parent_object_id
                 AND svc_host_parent.kind = CASE
                        WHEN pct.app_label = 'dcim' AND pct.model = 'device' THEN 'device'
                        WHEN pct.app_label = 'virtualization' AND pct.model = 'virtualmachine'
                            THEN 'virtual_machine'
                     END
                LEFT JOIN ipam_fhrpgroup svc_fhrp_parent
                  ON svc_fhrp_parent.id = svc.parent_object_id
                 AND pct.app_label = 'ipam'
                 AND pct.model = 'fhrpgroup'
                LEFT JOIN LATERAL (
                    SELECT split_part(ip.address::text, '/', 1) AS address
                    FROM ipam_service_ipaddresses binding
                    JOIN ipam_ipaddress ip ON ip.id = binding.ipaddress_id
                    WHERE binding.service_id = svc.id
                      AND NULLIF(split_part(ip.address::text, '/', 1), '') IS NOT NULL
                    ORDER BY ip.address, binding.id
                    LIMIT 1
                ) svc_ip ON TRUE
                WHERE COALESCE(svc_host_parent.host_id, svc_fhrp_parent.id) IS NOT NULL
            ),
            ip_address_facts AS (
                -- An address is a monitoring candidate only through an
                -- explicitly stored `ip_address` assignment. There is no
                -- global/site/tenant/role automatic arm: a parentless address is
                -- eligible only because an operator selected this exact row, and
                -- a disabled assignment still keeps the candidate so coverage can
                -- explain it truthfully later.
                --
                -- A parented address must resolve through its advertised
                -- polymorphic content type to the object that owns it: a
                -- `dcim.interface` (owned by its device), a
                -- `virtualization.vminterface` (owned by its virtual machine) or
                -- an `ipam.fhrpgroup` itself. A dangling row or an unknown
                -- parent type drops the candidate instead of remapping it onto a
                -- host. The address, DNS name, VRF and tenant are the IP row's
                -- own facts, never the parent's.
                SELECT
                    ip.id AS ip_id,
                    split_part(ip.address::text, '/', 1) AS address,
                    ip.address::text AS cidr,
                    family(ip.address) AS family,
                    ip.dns_name AS dns_name,
                    ip.vrf_id AS vrf_id,
                    vrf.name AS vrf_name,
                    ip.tenant_id AS tenant_id,
                    ip.status AS status,
                    NULLIF(TRIM(ip.description), '') AS description,
                    NULLIF(TRIM(ip.comments), '') AS comments,
                    ip.custom_field_data AS custom_field_data,
                    ip.tags AS tags,
                    parent.parent_id,
                    parent.parent_kind,
                    parent.parent_name,
                    parent.parent_role_id,
                    parent.parent_site_id,
                    parent.parent_tenant_id,
                    parent.parent_status,
                    parent.parent_platform_id,
                    parent.parent_cluster_id
                FROM ipam_ipaddress ip
                LEFT JOIN ipam_vrf vrf ON vrf.id = ip.vrf_id
                LEFT JOIN inventory_content_type pct
                  ON pct.id = ip.assigned_object_type_id
                LEFT JOIN LATERAL (
                    SELECT
                        dev.id AS parent_id,
                        'device'::text AS parent_kind,
                        COALESCE(NULLIF(TRIM(dev.name), ''), dev.id::text)
                            || ' · ' || COALESCE(NULLIF(TRIM(iface.name), ''), iface.id::text)
                            AS parent_name,
                        dev.role_id AS parent_role_id,
                        dev.site_id AS parent_site_id,
                        dev.tenant_id AS parent_tenant_id,
                        dev.status AS parent_status,
                        dev.platform_id AS parent_platform_id,
                        dev.cluster_id AS parent_cluster_id
                    FROM dcim_interface iface
                    JOIN dcim_device dev ON dev.id = iface.device_id
                    WHERE pct.app_label = 'dcim'
                      AND pct.model = 'interface'
                      AND iface.id = ip.assigned_object_id

                    UNION ALL

                    SELECT
                        vm.id,
                        'virtual_machine'::text,
                        COALESCE(NULLIF(TRIM(vm.name), ''), vm.id::text)
                            || ' · ' || COALESCE(NULLIF(TRIM(vif.name), ''), vif.id::text),
                        vm.role_id,
                        vm.site_id,
                        vm.tenant_id,
                        vm.status,
                        vm.platform_id,
                        vm.cluster_id
                    FROM virtualization_vminterface vif
                    JOIN virtualization_virtualmachine vm
                      ON vm.id = vif.virtual_machine_id
                    WHERE pct.app_label = 'virtualization'
                      AND pct.model = 'vminterface'
                      AND vif.id = ip.assigned_object_id

                    UNION ALL

                    SELECT
                        fhrp.id,
                        'fhrpgroup'::text,
                        COALESCE(
                            NULLIF(TRIM(fhrp.name), ''),
                            fhrp.protocol || ' ' || fhrp.group_id::text
                        ),
                        NULL::uuid,
                        NULL::uuid,
                        NULL::uuid,
                        NULL::text,
                        NULL::uuid,
                        NULL::uuid
                    FROM ipam_fhrpgroup fhrp
                    WHERE pct.app_label = 'ipam'
                      AND pct.model = 'fhrpgroup'
                      AND fhrp.id = ip.assigned_object_id
                ) parent ON TRUE
                WHERE (
                    ip.assigned_object_id IS NULL
                    OR parent.parent_id IS NOT NULL
                )
                  AND EXISTS (
                    SELECT 1
                    FROM monitoring_profile_assignment scope
                    WHERE scope.scope_type = 'ip_address'
                      AND scope.scope_id = ip.id
                )
            ),
            hosts AS (
                SELECT
                    host_id, host_name, host_address, kind, site_id, visibility_site_id,
                    tenant_id, role_id, rack_id, cluster_id, status, platform_id,
                    device_type_id, serial, asset_tag, description, comments,
                    primary_ip4, primary_ip6, local_context_data, custom_field_data, tags,
                    NULL::uuid AS parent_id,
                    NULL::text AS parent_name,
                    NULL::text AS parent_kind,
                    NULL::text AS address_source,
                    NULL::text AS ip_cidr,
                    NULL::integer AS ip_family,
                    NULL::text AS ip_dns_name,
                    NULL::uuid AS ip_vrf_id,
                    NULL::text AS ip_vrf_name,
                    NULL::uuid AS ip_parent_id,
                    NULL::text AS ip_parent_kind,
                    NULL::text AS ip_parent_name,
                    NULL::uuid AS ip_parent_role_id,
                    NULL::uuid AS ip_parent_site_id,
                    NULL::uuid AS ip_parent_tenant_id,
                    NULL::text AS ip_parent_status,
                    NULL::uuid AS ip_parent_platform_id,
                    NULL::uuid AS ip_parent_cluster_id
                FROM host_rows

                UNION ALL

                SELECT
                    host_id, host_name, host_address, kind, site_id, visibility_site_id,
                    tenant_id, role_id, rack_id, cluster_id, status, platform_id,
                    device_type_id, serial, asset_tag, description, comments,
                    primary_ip4, primary_ip6, local_context_data, custom_field_data, tags,
                    parent_id, parent_name, parent_kind, address_source,
                    NULL::text AS ip_cidr,
                    NULL::integer AS ip_family,
                    NULL::text AS ip_dns_name,
                    NULL::uuid AS ip_vrf_id,
                    NULL::text AS ip_vrf_name,
                    NULL::uuid AS ip_parent_id,
                    NULL::text AS ip_parent_kind,
                    NULL::text AS ip_parent_name,
                    NULL::uuid AS ip_parent_role_id,
                    NULL::uuid AS ip_parent_site_id,
                    NULL::uuid AS ip_parent_tenant_id,
                    NULL::text AS ip_parent_status,
                    NULL::uuid AS ip_parent_platform_id,
                    NULL::uuid AS ip_parent_cluster_id
                FROM service_targets

                UNION ALL

                SELECT
                    ipf.ip_id AS host_id,
                    -- The row's own DNS name only. An empty value marks "no
                    -- target name"; a parent hostname is never substituted.
                    TRIM(ipf.dns_name) AS host_name,
                    ipf.address AS host_address,
                    'ip_address'::text AS kind,
                    NULL::uuid AS site_id,
                    NULL::uuid AS visibility_site_id,
                    ipf.tenant_id AS tenant_id,
                    NULL::uuid AS role_id,
                    NULL::uuid AS rack_id,
                    NULL::uuid AS cluster_id,
                    ipf.status AS status,
                    NULL::uuid AS platform_id,
                    NULL::uuid AS device_type_id,
                    NULL::text AS serial,
                    NULL::text AS asset_tag,
                    ipf.description AS description,
                    ipf.comments AS comments,
                    NULL::text AS primary_ip4,
                    NULL::text AS primary_ip6,
                    NULL::jsonb AS local_context_data,
                    ipf.custom_field_data AS custom_field_data,
                    ipf.tags AS tags,
                    NULL::uuid AS parent_id,
                    NULL::text AS parent_name,
                    NULL::text AS parent_kind,
                    NULL::text AS address_source,
                    ipf.cidr AS ip_cidr,
                    ipf.family AS ip_family,
                    ipf.dns_name AS ip_dns_name,
                    ipf.vrf_id AS ip_vrf_id,
                    ipf.vrf_name AS ip_vrf_name,
                    ipf.parent_id AS ip_parent_id,
                    ipf.parent_kind AS ip_parent_kind,
                    ipf.parent_name AS ip_parent_name,
                    ipf.parent_role_id AS ip_parent_role_id,
                    ipf.parent_site_id AS ip_parent_site_id,
                    ipf.parent_tenant_id AS ip_parent_tenant_id,
                    ipf.parent_status AS ip_parent_status,
                    ipf.parent_platform_id AS ip_parent_platform_id,
                    ipf.parent_cluster_id AS ip_parent_cluster_id
                FROM ip_address_facts ipf
            )
            SELECT
                h.host_id,
                h.host_name,
                h.host_address,
                h.kind,
                h.parent_id,
                h.parent_name,
                h.parent_kind,
                h.address_source,
                h.ip_cidr,
                h.ip_family,
                h.ip_dns_name,
                h.ip_vrf_id,
                h.ip_vrf_name,
                h.ip_parent_id,
                h.ip_parent_kind,
                h.ip_parent_name,
                h.site_id,
                s.name AS site_name,
                s.slug AS site_slug,
                h.tenant_id,
                t.name AS tenant_name,
                t.slug AS tenant_slug,
                h.role_id,
                r.name AS role_name,
                r.slug AS role_slug,
                NULLIF(lower(trim(h.status)), '') AS status,
                pl.name AS platform_name,
                h.platform_id AS platform_id,
                dt.model AS model,
                mf.name AS manufacturer,
                h.serial,
                h.asset_tag,
                h.primary_ip4,
                h.primary_ip6,
                h.description,
                h.comments,
                NULLIF(TRIM(s.facility), '') AS site_facility,
                NULLIF(TRIM(s.physical_address), '') AS site_address,
                rg.name AS site_region,
                sg.name AS site_group,
                tg.name AS tenant_group,
                rk.name AS rack,
                cl.name AS cluster,
                COALESCE(
                    (
                        SELECT string_agg(iface.name || '=' || iface.ip, ',')
                        FROM (
                            SELECT i.name AS name, split_part(ia.address::text, '/', 1) AS ip
                            FROM dcim_interface i
                            JOIN ipam_ipaddress ia ON ia.assigned_object_id = i.id
                                AND ia.assigned_object_type_id = (
                                    SELECT id FROM inventory_content_type
                                    WHERE app_label = 'dcim' AND model = 'interface'
                                )
                            WHERE h.kind = 'device'
                              AND i.device_id = h.host_id
                              AND i.enabled = TRUE
                            ORDER BY i.name
                            LIMIT 32
                        ) AS iface
                    ),
                    (
                        SELECT string_agg(vif.name || '=' || vif.ip, ',')
                        FROM (
                            SELECT vi.name AS name, split_part(ia.address::text, '/', 1) AS ip
                            FROM virtualization_vminterface vi
                            JOIN ipam_ipaddress ia ON ia.assigned_object_id = vi.id
                                AND ia.assigned_object_type_id = (
                                    SELECT id FROM inventory_content_type
                                    WHERE app_label = 'virtualization' AND model = 'vminterface'
                                )
                            WHERE h.kind = 'virtual_machine'
                              AND vi.virtual_machine_id = h.host_id
                              AND vi.enabled = TRUE
                            ORDER BY vi.name
                            LIMIT 32
                        ) AS vif
                    )
                ) AS interfaces,
                COALESCE(
                    (
                        SELECT jsonb_agg(
                            jsonb_build_object('name', iface.name, 'address', iface.ip)
                            ORDER BY iface.name, iface.ip
                        )
                        FROM (
                            SELECT i.name AS name, split_part(ia.address::text, '/', 1) AS ip
                            FROM dcim_interface i
                            JOIN ipam_ipaddress ia ON ia.assigned_object_id = i.id
                                AND ia.assigned_object_type_id = (
                                    SELECT id FROM inventory_content_type
                                    WHERE app_label = 'dcim' AND model = 'interface'
                                )
                            WHERE h.kind = 'device'
                              AND i.device_id = h.host_id
                              AND i.enabled = TRUE
                              AND NULLIF(split_part(ia.address::text, '/', 1), '') IS NOT NULL
                            ORDER BY i.name, ia.address
                            LIMIT 32
                        ) AS iface
                    ),
                    (
                        SELECT jsonb_agg(
                            jsonb_build_object('name', vif.name, 'address', vif.ip)
                            ORDER BY vif.name, vif.ip
                        )
                        FROM (
                            SELECT vi.name AS name, split_part(ia.address::text, '/', 1) AS ip
                            FROM virtualization_vminterface vi
                            JOIN ipam_ipaddress ia ON ia.assigned_object_id = vi.id
                                AND ia.assigned_object_type_id = (
                                    SELECT id FROM inventory_content_type
                                    WHERE app_label = 'virtualization' AND model = 'vminterface'
                                )
                            WHERE h.kind = 'virtual_machine'
                              AND vi.virtual_machine_id = h.host_id
                              AND vi.enabled = TRUE
                              AND NULLIF(split_part(ia.address::text, '/', 1), '') IS NOT NULL
                            ORDER BY vi.name, ia.address
                            LIMIT 32
                        ) AS vif
                    ),
                    '[]'::jsonb
                ) AS interface_addresses,
                COALESCE(
                    (
                        SELECT jsonb_agg(
                            jsonb_build_object(
                                'name', tun.name,
                                'address', tun.ip,
                                'channel_address', tun.channel_address
                            )
                            ORDER BY tun.name, tun.ip
                        )
                        FROM (
                            -- Channel label comes from the tunnel termination role
                            -- (e.g. main/reserve), so the tunnel name itself is free
                            -- to be a human-readable site label.
                            SELECT
                                tt.role AS name,
                                split_part(ip.address::text, '/', 1) AS ip,
                                (
                                    SELECT split_part(chip.address::text, '/', 1)
                                    FROM ipam_ipaddress chip
                                    WHERE chip.assigned_object_id = i.id
                                      AND chip.assigned_object_type_id = (
                                          SELECT id FROM inventory_content_type
                                          WHERE app_label = 'dcim' AND model = 'interface'
                                      )
                                      AND NULLIF(split_part(chip.address::text, '/', 1), '') IS NOT NULL
                                    ORDER BY chip.address
                                    LIMIT 1
                                ) AS channel_address
                            FROM dcim_interface i
                            JOIN vpn_tunneltermination tt
                                ON tt.termination_id = i.id
                               AND tt.termination_type_id = (
                                    SELECT id FROM inventory_content_type
                                    WHERE app_label = 'dcim' AND model = 'interface'
                                )
                            JOIN ipam_ipaddress ip ON ip.id = tt.outside_ip_id
                            WHERE h.kind = 'device'
                              AND i.device_id = h.host_id
                              AND i.enabled = TRUE
                              AND NULLIF(split_part(ip.address::text, '/', 1), '') IS NOT NULL
                            ORDER BY tt.role, ip.address
                            LIMIT 64
                        ) AS tun
                    ),
                    '[]'::jsonb
                ) AS tunnel_addresses,
                (
                    -- NetBox contacts are polymorphic assignments
                    -- (tenancy_contactassignment) keyed by (object_id, object_type_id)
                    -- where object_type_id -> inventory_content_type. We must match the
                    -- RIGHT object kind, not just any object sharing a UUID, and we
                    -- surface inheritance from the host's site and tenant.
                    SELECT string_agg(
                        formatted,
                        ', '
                        ORDER BY level_rank, contact_label
                    )
                    FROM (
                        SELECT DISTINCT ON (contact_id, role_id, level_rank)
                            level_rank,
                            -- "Name (Role · LEVEL) PHONE <email>"
                            concat_ws(' ',
                                contact_label,
                                CASE WHEN role_label IS NOT NULL
                                     THEN '(' || role_label || ' · ' || level_label || ')'
                                     ELSE '(' || level_label || ')' END,
                                CASE WHEN phone_label IS NOT NULL
                                      AND phone_label <> COALESCE(contact_label, '')
                                     THEN phone_label
                                     ELSE NULL END,
                                CASE WHEN email_label IS NOT NULL
                                     THEN '<' || email_label || '>'
                                     ELSE NULL END
                            ) AS formatted,
                            contact_label
                        FROM (
                            SELECT
                                ca.contact_id AS contact_id,
                                ca.role_id AS role_id,
                                -- device first, then site, then tenant
                                CASE level
                                    WHEN 'device' THEN 0
                                    WHEN 'site' THEN 1
                                    ELSE 2
                                END AS level_rank,
                                CASE level
                                    WHEN 'device' THEN 'устройство'
                                    WHEN 'site' THEN 'площадка'
                                    ELSE 'тенант'
                                END AS level_label,
                                NULLIF(TRIM(c.name), '') AS contact_label,
                                NULLIF(TRIM(cr.name), '') AS role_label,
                                NULLIF(TRIM(c.phone), '') AS phone_label,
                                NULLIF(TRIM(c.email), '') AS email_label
                            FROM (
                                -- DIRECT: device-assigned contacts
                                SELECT ca.contact_id, ca.role_id, 'device'::text AS level
                                FROM tenancy_contactassignment ca
                                JOIN inventory_content_type ct ON ct.id = ca.object_type_id
                                WHERE ct.app_label = 'dcim'
                                  AND ct.model = 'device'
                                  AND h.kind = 'device'
                                  AND ca.object_id = h.host_id

                                UNION ALL

                                -- DIRECT: virtual-machine-assigned contacts
                                SELECT ca.contact_id, ca.role_id, 'device'::text AS level
                                FROM tenancy_contactassignment ca
                                JOIN inventory_content_type ct ON ct.id = ca.object_type_id
                                WHERE ct.app_label = 'virtualization'
                                  AND ct.model = 'virtualmachine'
                                  AND h.kind = 'virtual_machine'
                                  AND ca.object_id = h.host_id

                                UNION ALL

                                -- INHERITED: site-assigned contacts
                                SELECT ca.contact_id, ca.role_id, 'site'::text AS level
                                FROM tenancy_contactassignment ca
                                JOIN inventory_content_type ct ON ct.id = ca.object_type_id
                                WHERE ct.app_label = 'dcim'
                                  AND ct.model = 'site'
                                  AND ca.object_id = h.site_id

                                UNION ALL

                                -- INHERITED: tenant-assigned contacts
                                SELECT ca.contact_id, ca.role_id, 'tenant'::text AS level
                                FROM tenancy_contactassignment ca
                                JOIN inventory_content_type ct ON ct.id = ca.object_type_id
                                WHERE ct.app_label = 'tenancy'
                                  AND ct.model = 'tenant'
                                  AND ca.object_id = h.tenant_id
                            ) ca
                            JOIN tenancy_contact c ON c.id = ca.contact_id
                            JOIN tenancy_contactrole cr ON cr.id = ca.role_id
                            LIMIT 64
                        ) labelled
                        ORDER BY contact_id, role_id, level_rank
                    ) deduped
                ) AS contacts,
                h.tags AS tags,
                h.local_context_data,
                h.custom_field_data
            FROM hosts h
            LEFT JOIN dcim_site s ON s.id = h.site_id
            LEFT JOIN tenancy_tenant t ON t.id = h.tenant_id
            LEFT JOIN dcim_devicerole r ON r.id = h.role_id
            LEFT JOIN dcim_platform pl ON pl.id = h.platform_id
            LEFT JOIN dcim_devicetype dt ON dt.id = h.device_type_id
            LEFT JOIN dcim_manufacturer mf ON mf.id = dt.manufacturer_id
            LEFT JOIN dcim_region rg ON rg.id = s.region_id
            LEFT JOIN dcim_sitegroup sg ON sg.id = s.group_id
            LEFT JOIN tenancy_tenantgroup tg ON tg.id = t.group_id
            LEFT JOIN dcim_rack rk ON rk.id = h.rack_id
            LEFT JOIN virtualization_cluster cl ON cl.id = h.cluster_id
            WHERE TRUE"#,
        );
        // The default read stays host-only; a caller opts into service rows by
        // naming the kinds it accepts.
        let kinds = filters
            .kinds
            .clone()
            .unwrap_or_else(DiscoveryHostFilters::host_kinds);
        builder.push(" AND h.kind = ANY(");
        builder.push_bind(kinds);
        builder.push(")");
        if let Some(site_id) = filters.site_id {
            builder.push(" AND h.site_id = ");
            builder.push_bind(site_id);
        }
        if let Some(tenant_id) = filters.tenant_id {
            builder.push(" AND h.tenant_id = ");
            builder.push_bind(tenant_id);
        }
        if let Some(role_id) = filters.role_id {
            builder.push(" AND h.role_id = ");
            builder.push_bind(role_id);
        }
        // An explicit status filter wins; otherwise the settings-derived
        // allow-list (when present) constrains the set.
        //
        // A device-status allow-list decides host devices, so it can only judge a
        // row that HAS that status facet. A service on an `ipam.fhrpgroup` has no
        // device status at all (the group is not a host), and dropping it here
        // would silently hide a valid endpoint as if its device were inactive.
        // Every other row — device, VM, and a service whose parent is one of them
        // — keeps exactly the previous comparison and therefore the previous
        // policy.
        if let Some(status) = filters.status.as_deref() {
            builder.push(" AND lower(COALESCE(h.status, '')) = lower(");
            builder.push_bind(status);
            builder.push(")");
        } else if let Some(allowed) = &filters.allowed_statuses {
            builder.push(
                " AND (h.kind = 'service' AND h.parent_kind = 'fhrpgroup' OR lower(COALESCE(h.status, '')) = ANY(",
            );
            builder.push_bind(allowed);
            builder.push("))");
        }
        if let Some(search) = filters.search.as_deref() {
            builder.push(" AND (h.host_name ILIKE '%' || ");
            builder.push_bind(search);
            builder.push(" || '%' OR h.host_address ILIKE '%' || ");
            builder.push_bind(search);
            builder.push(" || '%')");
        }
        if let Some(host_id) = filters.host_id {
            builder.push(" AND h.host_id = ");
            builder.push_bind(host_id);
        }
        // Batch id filter. Applied in SQL before ORDER BY/LIMIT so a batch read
        // is a bounded index-shaped query, never a fleet scan narrowed in Rust.
        if let Some(host_ids) = &filters.host_ids {
            builder.push(" AND h.host_id = ANY(");
            builder.push_bind(host_ids.clone());
            builder.push(")");
        }
        if let Some(site_status) = filters.site_status.as_deref() {
            builder.push(" AND lower(COALESCE(s.status, '')) = lower(");
            builder.push_bind(site_status);
            builder.push(")");
        } else if let Some(allowed) = &filters.allowed_site_statuses {
            // Same rule as the device-status allow-list: only a row that HAS a
            // site facet can be judged by a site's status.
            //
            // An `ipam.fhrpgroup` parent has no site, so the status of a site it
            // does not belong to cannot exclude it. An explicitly selected
            // `ip_address` row projects no site either: `site_id` is NULL by
            // construction (the assigned object's site is a separate fact, never
            // inherited onto the address), so the configured allow-list must not
            // drop an operator's selected address as if its site were inactive.
            // A service whose parent is a device or VM inherits that parent's
            // site (and its status) and is filtered by it exactly as the parent
            // would be, and a device or VM keeps its own site comparison.
            //
            // An explicit `site_id`/`site_status` request above stays strict: a
            // row without that site does not satisfy it.
            builder.push(
                " AND ((h.kind = 'ip_address' OR (h.kind = 'service' AND h.parent_kind = 'fhrpgroup')) OR lower(COALESCE(s.status, '')) = ANY(",
            );
            builder.push_bind(allowed);
            builder.push("))");
        }
        if let Some(visibility) = visibility {
            push_discovery_visibility(&mut builder, visibility);
        }
        builder.push(" ORDER BY h.host_name, h.host_id, h.kind LIMIT ");
        builder.push_bind(i64::from(filters.fetch_limit));
        builder.push(" OFFSET ");
        builder.push_bind(i64::from(filters.fetch_offset));

        let rows = builder
            .build()
            .fetch_all(connection)
            .await
            .map_err(AppError::DatabaseSource)?;

        // All three arms are column-aligned (the VM and service arms fill the
        // gaps with typed NULLs), so this is one projection: every read goes
        // through `col` and a drift fails with the column name instead of
        // decaying to silent None.
        rows.into_iter()
            .map(|row| {
                Ok(DiscoveryHostRow {
                    host_id: col(&row, "host_id")?,
                    host_name: col(&row, "host_name")?,
                    host_address: col(&row, "host_address")?,
                    kind: col(&row, "kind")?,
                    service: service_identity(&row)?,
                    ip_address: ip_address_identity(&row)?,
                    site_id: col(&row, "site_id")?,
                    site_name: col(&row, "site_name")?,
                    site_slug: col(&row, "site_slug")?,
                    tenant_id: col(&row, "tenant_id")?,
                    tenant_name: col(&row, "tenant_name")?,
                    tenant_slug: col(&row, "tenant_slug")?,
                    role_id: col(&row, "role_id")?,
                    role_name: col(&row, "role_name")?,
                    role_slug: col(&row, "role_slug")?,
                    status: col(&row, "status")?,
                    platform_name: col(&row, "platform_name")?,
                    platform_id: col(&row, "platform_id")?,
                    model: col(&row, "model")?,
                    manufacturer: col(&row, "manufacturer")?,
                    serial: col(&row, "serial")?,
                    asset_tag: col(&row, "asset_tag")?,
                    primary_ip4: col(&row, "primary_ip4")?,
                    primary_ip6: col(&row, "primary_ip6")?,
                    interfaces: col(&row, "interfaces")?,
                    interface_addresses: parse_interface_addresses(col(
                        &row,
                        "interface_addresses",
                    )?)?,
                    tunnel_addresses: parse_interface_addresses(col(&row, "tunnel_addresses")?)?,
                    contacts: col(&row, "contacts")?,
                    description: col(&row, "description")?,
                    comments: col(&row, "comments")?,
                    site_facility: col(&row, "site_facility")?,
                    site_address: col(&row, "site_address")?,
                    site_region: col(&row, "site_region")?,
                    site_group: col(&row, "site_group")?,
                    tenant_group: col(&row, "tenant_group")?,
                    rack: col(&row, "rack")?,
                    cluster: col(&row, "cluster")?,
                    tags: col(&row, "tags")?,
                    local_context_data: col(&row, "local_context_data")?,
                    custom_field_data: col(&row, "custom_field_data")?,
                })
            })
            .collect::<Result<Vec<_>, AppError>>()
    }

    async fn list_visible_host_ids_inner(
        &self,
        host_ids: &[Uuid],
        visibility: &VisibilityPredicate,
    ) -> Result<Vec<Uuid>, AppError> {
        if host_ids.is_empty() || visibility.is_never() {
            return Ok(Vec::new());
        }
        if visibility.is_always() {
            return Ok(host_ids.to_vec());
        }
        // Lean id+facets projection over the same device/VM union as the full
        // discovery view — one round-trip instead of per-id lookups. The column
        // names deliberately mirror `DISCOVERY_HOST_VISIBILITY_COLUMNS`, and the
        // union stays host-only: an id-keyed batch read never resolves a service
        // id as if it were a host id.
        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            WITH hosts AS (
                SELECT
                    d.id AS host_id,
                    'device'::text AS kind,
                    d.role_id AS role_id,
                    d.site_id AS visibility_site_id,
                    d.tenant_id AS tenant_id,
                    d.platform_id AS platform_id,
                    d.cluster_id AS cluster_id,
                    d.status AS status
                FROM dcim_device d
                UNION ALL
                SELECT
                    vm.id AS host_id,
                    'virtual_machine'::text AS kind,
                    vm.role_id AS role_id,
                    vm.site_id AS visibility_site_id,
                    vm.tenant_id AS tenant_id,
                    vm.platform_id AS platform_id,
                    vm.cluster_id AS cluster_id,
                    vm.status AS status
                FROM virtualization_virtualmachine vm
            )
            SELECT h.host_id FROM hosts h WHERE h.host_id = ANY("#,
        );
        builder.push_bind(host_ids.to_vec());
        builder.push(")");
        push_visibility_and(&mut builder, visibility, &DISCOVERY_HOST_VISIBILITY_COLUMNS);
        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(AppError::DatabaseSource)?;
        rows.into_iter().map(|row| col(&row, "host_id")).collect()
    }
}

/// Append the composed discovery row predicate.
///
/// Device and virtual-machine rows keep exactly the leg the caller already
/// applied. A service row is admitted only when BOTH legs admit it: its own
/// `ipam.service` object leg and the leg of the object it is declared on. The
/// parent leg is chosen by the parent's canonical type — a device or virtual
/// machine parent is decided by the host columns (its own inventory type plus
/// the connection-target facets, which is the association-ref parent mask),
/// while an `ipam.fhrpgroup` uses its own coarse projection.
///
/// An `ip_address` row is admitted by its own `ipam.ipaddress` leg AND, when it
/// is parented, the leg of the object that owns the assignment: the device of a
/// `dcim.interface`, the virtual machine of a `virtualization.vminterface`, or
/// the `ipam.fhrpgroup` itself. A parentless address has no parent leg, so its
/// own leg alone decides it — that is the only way a parentless address can be
/// admitted, and it requires an explicit `ip_address` assignment upstream.
///
/// The whole predicate lives in the WHERE clause, so it is applied before
/// `ORDER BY` / `LIMIT` / `OFFSET`: a hidden row can neither occupy a page slot
/// nor be counted, and no inherited facet is read as the row's own.
fn push_discovery_visibility(
    builder: &mut QueryBuilder<Postgres>,
    visibility: &DiscoveryVisibility,
) {
    let parents = &visibility.service_parents;
    let ip_parents = &visibility.ip_address_parents;
    if visibility.hosts.is_always()
        && visibility.services.is_always()
        && parents.device.is_always()
        && parents.virtual_machine.is_always()
        && parents.fhrp_group.is_always()
        && visibility.ip_addresses.is_always()
        && ip_parents.interface_device.is_always()
        && ip_parents.vm_interface.is_always()
        && ip_parents.fhrp_group.is_always()
    {
        return;
    }
    builder.push(" AND (CASE h.kind WHEN 'service' THEN ");
    push_visibility_expr(
        builder,
        &visibility.services,
        &DISCOVERY_SERVICE_VISIBILITY_COLUMNS,
    );
    builder.push(" AND (CASE h.parent_kind WHEN 'device' THEN ");
    push_visibility_expr(
        builder,
        &parents.device,
        &DISCOVERY_SERVICE_PARENT_VISIBILITY_COLUMNS,
    );
    builder.push(" WHEN 'virtual_machine' THEN ");
    push_visibility_expr(
        builder,
        &parents.virtual_machine,
        &DISCOVERY_SERVICE_PARENT_VISIBILITY_COLUMNS,
    );
    builder.push(" WHEN 'fhrpgroup' THEN ");
    push_visibility_expr(
        builder,
        &parents.fhrp_group,
        &DISCOVERY_SERVICE_FHRP_PARENT_VISIBILITY_COLUMNS,
    );
    builder.push(" ELSE FALSE END) WHEN 'ip_address' THEN ");
    push_visibility_expr(
        builder,
        &visibility.ip_addresses,
        &DISCOVERY_IP_VISIBILITY_COLUMNS,
    );
    builder.push(" AND (h.ip_parent_kind IS NULL OR (CASE h.ip_parent_kind WHEN 'device' THEN ");
    push_visibility_expr(
        builder,
        &ip_parents.interface_device,
        &DISCOVERY_IP_PARENT_VISIBILITY_COLUMNS,
    );
    builder.push(" WHEN 'virtual_machine' THEN ");
    push_visibility_expr(
        builder,
        &ip_parents.vm_interface,
        &DISCOVERY_IP_PARENT_VISIBILITY_COLUMNS,
    );
    builder.push(" WHEN 'fhrpgroup' THEN ");
    push_visibility_expr(
        builder,
        &ip_parents.fhrp_group,
        &DISCOVERY_IP_PARENT_VISIBILITY_COLUMNS,
    );
    builder.push(" ELSE FALSE END)) ELSE ");
    push_visibility_expr(
        builder,
        &visibility.hosts,
        &DISCOVERY_HOST_VISIBILITY_COLUMNS,
    );
    builder.push(" END)");
}

/// Service identity of one projected row, or `None` for a host row.
///
/// A `service` row without complete parent facts is a projection bug, not a
/// row to render without a parent: it fails the read instead of presenting the
/// service as a parentless target.
fn service_identity(row: &PgRow) -> Result<Option<DiscoveryServiceIdentity>, AppError> {
    let kind: String = col(row, "kind")?;
    if kind != "service" {
        return Ok(None);
    }
    let parent_id: Option<Uuid> = col(row, "parent_id")?;
    let parent_name: Option<String> = col(row, "parent_name")?;
    let parent_kind: Option<String> = col(row, "parent_kind")?;
    let (Some(parent_id), Some(parent_name), Some(parent_kind)) =
        (parent_id, parent_name, parent_kind)
    else {
        return Err(AppError::Internal(
            "Service discovery row is missing its parent facts".to_string(),
        ));
    };
    Ok(Some(DiscoveryServiceIdentity {
        parent: DiscoveryServiceParent {
            id: parent_id,
            name: parent_name,
            kind: parent_kind,
        },
        address_source: col(row, "address_source")?,
    }))
}

/// Typed facts of an `ip_address` row, or `None` for every other kind.
///
/// An address row with a partial assigned-parent projection is a projection
/// bug: the row either has no parent (all three columns NULL) or a fully
/// resolved one. Presenting a half-resolved parent would let a consumer name an
/// owner that does not exist.
fn ip_address_identity(row: &PgRow) -> Result<Option<DiscoveryIpAddress>, AppError> {
    let kind: String = col(row, "kind")?;
    if kind != IP_ADDRESS_DISCOVERY_KIND {
        return Ok(None);
    }
    let parent_id: Option<Uuid> = col(row, "ip_parent_id")?;
    let parent_kind: Option<String> = col(row, "ip_parent_kind")?;
    let parent_name: Option<String> = col(row, "ip_parent_name")?;
    let assigned_parent = match (parent_id, parent_kind, parent_name) {
        (None, None, None) => None,
        (Some(id), Some(kind), Some(name)) => Some(DiscoveryIpAddressParent { id, kind, name }),
        _ => {
            return Err(AppError::Internal(
                "IP address discovery row is missing its assigned-parent facts".to_string(),
            ));
        }
    };
    Ok(Some(DiscoveryIpAddress {
        cidr: col(row, "ip_cidr")?,
        family: col(row, "ip_family")?,
        dns_name: col(row, "ip_dns_name")?,
        vrf_id: col(row, "ip_vrf_id")?,
        vrf_name: col(row, "ip_vrf_name")?,
        assigned_parent,
    }))
}

fn parse_interface_addresses(
    value: serde_json::Value,
) -> Result<Vec<DiscoveryInterfaceAddress>, AppError> {
    serde_json::from_value::<Vec<DiscoveryInterfaceAddress>>(value).map_err(|error| {
        AppError::Internal(format!(
            "Invalid discovery interface address aggregate: {error}"
        ))
    })
}
