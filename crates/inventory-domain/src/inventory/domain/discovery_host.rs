//! Canonical discovery host row.
//!
//! Data-carrying shape returned by the inventory discovery repository. It unifies
//! rows from `dcim_device` and `virtualization_virtualmachine` — plus, for
//! callers that ask for it explicitly, `ipam_service` rows carrying their own
//! identity and the facts of the device/VM/FHRP-group they are declared on,
//! and `ipam_ipaddress` rows selected by an explicit `ip_address` assignment —
//! with joined scope/tenant/role attributes, leaving monitoring-specific
//! decoration (monitoring overrides, tag materialization) to the service layer.

use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::access_control::domain::VisibilityPredicate;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DiscoveryInterfaceAddress {
    pub name: String,
    pub address: String,
    pub channel_address: Option<String>,
}

/// The object a `service` discovery row is declared on.
///
/// `kind` is the discovery kind of that object (`device`, `virtual_machine` or
/// `fhrpgroup`), never the service's own kind, and `id` belongs to the parent
/// inventory row — a service id is never presented as a host id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryServiceParent {
    pub id: Uuid,
    pub name: String,
    pub kind: String,
}

/// Service identity carried by a `service` discovery row.
///
/// `[DiscoveryHostRow::host_id]` stays the service's own inventory id: that is
/// the discovery target's identity. The parent is a separate fact here so no
/// consumer can mistake one for the other, and `address_source` records where
/// the row's base address came from (`service_ipaddress` when a bound service
/// IP won, `parent_address` when the parent host's primary IP did) or `None`
/// when the row has no usable address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryServiceIdentity {
    pub parent: DiscoveryServiceParent,
    pub address_source: Option<String>,
}

/// The object an `ip_address` discovery row is assigned to.
///
/// `kind` is the owner's canonical discovery kind (`device` when the address is
/// on a `dcim.interface`, `virtual_machine` when it is on a
/// `virtualization.vminterface`, or `fhrpgroup`), and `id` belongs to that
/// owner. An address is never presented as a host id, and a dangling or
/// unknown assigned object is not a parent at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryIpAddressParent {
    pub id: Uuid,
    pub kind: String,
    pub name: String,
}

/// Typed facts of an `ip_address` discovery row.
///
/// The row IS the `ipam_ipaddress` record: [`DiscoveryHostRow::host_id`] is its
/// own id, `host_address` is its own address with the CIDR suffix removed, and
/// `host_name` is its own `dns_name` (empty when the row declares none — a
/// parent hostname is never substituted). `assigned_parent` is `None` only for
/// a parentless address selected directly by an `ip_address` assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryIpAddress {
    /// The stored address with its prefix length (`192.0.2.10/24`,
    /// `2001:db8::5/64`).
    pub cidr: String,
    /// Address family as derived from the `inet` value: 4 or 6.
    pub family: i32,
    /// The IP row's own DNS name; empty when it declares none.
    pub dns_name: String,
    /// VRF of this address. `None` is the global table.
    pub vrf_id: Option<Uuid>,
    pub vrf_name: Option<String>,
    /// The object the address is assigned to, or `None` when parentless.
    pub assigned_parent: Option<DiscoveryIpAddressParent>,
}

#[derive(Debug, Clone)]
pub struct DiscoveryHostRow {
    pub host_id: Uuid,
    pub host_name: String,
    /// Base address of this discovery target: the device/VM address (whose last
    /// resort is the row's own name) or a service's resolved address.
    ///
    /// A `service` row with no usable address — no bound service IP and no
    /// usable parent-host IP — carries an EMPTY address. That is the absence
    /// marker for a service row: it stays a candidate so coverage can explain
    /// it, and the render path never turns it into a target. Device and
    /// virtual-machine rows always carry a non-empty address.
    pub host_address: String,
    pub kind: String,
    /// Parent of a `service` row. `None` for device and virtual-machine rows.
    pub service: Option<DiscoveryServiceIdentity>,
    /// Typed facts of an `ip_address` row. `None` for every other kind.
    pub ip_address: Option<DiscoveryIpAddress>,
    pub site_id: Option<Uuid>,
    pub site_name: Option<String>,
    pub site_slug: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub tenant_name: Option<String>,
    pub tenant_slug: Option<String>,
    pub role_id: Option<Uuid>,
    pub role_name: Option<String>,
    pub role_slug: Option<String>,
    pub status: Option<String>,
    // Hardware metadata.
    pub platform_name: Option<String>,
    /// Typed platform identity, kept beside the display name so a monitoring
    /// target rule can compare identities instead of names.
    pub platform_id: Option<Uuid>,
    pub model: Option<String>,
    pub manufacturer: Option<String>,
    pub serial: Option<String>,
    pub asset_tag: Option<String>,
    // Network metadata.
    pub primary_ip4: Option<String>,
    pub primary_ip6: Option<String>,
    pub interfaces: Option<String>,
    pub interface_addresses: Vec<DiscoveryInterfaceAddress>,
    pub tunnel_addresses: Vec<DiscoveryInterfaceAddress>,
    // Contacts (comma-joined "Role:Name <email>" entries).
    pub contacts: Option<String>,
    // Description / comments.
    pub description: Option<String>,
    pub comments: Option<String>,
    // Site geo.
    pub site_facility: Option<String>,
    pub site_address: Option<String>,
    pub site_region: Option<String>,
    pub site_group: Option<String>,
    pub tenant_group: Option<String>,
    pub rack: Option<String>,
    pub cluster: Option<String>,
    /// Canonical tag membership read from the same device/VM row
    /// (`tags text[]` of canonical UUID strings), including the synced
    /// membership. Batched with the host, never a per-host lookup.
    pub tags: Vec<String>,
    pub local_context_data: Option<Value>,
    pub custom_field_data: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct DiscoveryHostFilters {
    pub host_id: Option<Uuid>,
    /// Batch id filter: read exactly these discovery ids in one statement.
    ///
    /// `None` leaves the read unrestricted by id, so every caller that pages a
    /// fleet keeps its behaviour. An empty list matches no row. Applied as
    /// `h.host_id = ANY(...)` beside [`Self::host_id`], never instead of it, so
    /// a caller may still pin one id with the single-value filter.
    pub host_ids: Option<Vec<Uuid>>,
    /// Discovery kinds to include. `None` keeps the host-only view (devices +
    /// virtual machines), which is the fail-closed default for every caller that
    /// has not stated which kinds it can handle; `Some` selects exactly the
    /// listed kinds. A service-aware caller passes
    /// [`DiscoveryHostFilters::all_kinds`] (the canonical targetable set,
    /// services and explicitly assigned addresses included) or the single kind a
    /// request selected. An `ip_address` row is never in the host-only set: the
    /// discovery SQL arm admits an address only through a stored `ip_address`
    /// assignment, so naming its kind selects the operator's explicit choices,
    /// never the inventory's addresses.
    pub kinds: Option<Vec<String>>,
    pub site_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub status: Option<String>,
    pub site_status: Option<String>,
    pub allowed_statuses: Option<Vec<String>>,
    /// Configured site-status allow-list (`None` = the settings did not narrow
    /// the fleet). It judges a row by the status of the site the row projects;
    /// a row that projects no site at all — a selected `ip_address`, or a
    /// service on an `ipam.fhrpgroup` — has no facet to judge and is kept.
    /// An explicit [`Self::site_status`] or [`Self::site_id`] request stays
    /// strict: a row without that site never satisfies it.
    pub allowed_site_statuses: Option<Vec<String>>,
    pub search: Option<String>,
    pub fetch_limit: u32,
    pub fetch_offset: u32,
}

/// Kinds of the host-only discovery view.
pub const HOST_DISCOVERY_KINDS: [&str; 2] = ["device", "virtual_machine"];

/// Kinds of the service-aware discovery view: every inventory object that can be
/// a monitoring target in its own right.
///
/// This is the one owner of the targetable candidate set: the two host kinds,
/// services, and the `ip_address` kind whose rows the discovery SQL arm admits
/// only through a stored `ip_address` assignment. Poller, discovery report,
/// metric queries and the per-target config read keep their host-only pin; only
/// a caller that can render a service or address target names this list.
pub const TARGET_DISCOVERY_KINDS: [&str; 4] = [
    "device",
    "virtual_machine",
    "service",
    IP_ADDRESS_DISCOVERY_KIND,
];

/// Discovery kind of an explicitly selected `ipam_ipaddress` row.
///
/// Deliberately absent from [`HOST_DISCOVERY_KINDS`]: an address is not a host,
/// and a host-bound consumer must never receive one. It is part of
/// [`TARGET_DISCOVERY_KINDS`], because the public default view publishes the
/// addresses an operator explicitly assigned, and the discovery SQL arm applies
/// the same assignment gate to every request that names this kind.
pub const IP_ADDRESS_DISCOVERY_KIND: &str = "ip_address";

impl DiscoveryHostFilters {
    /// Host kinds as owned values for the SQL kind predicate.
    pub fn host_kinds() -> Vec<String> {
        HOST_DISCOVERY_KINDS
            .iter()
            .map(|kind| (*kind).to_string())
            .collect()
    }

    /// Service-inclusive kinds as owned values for the SQL kind predicate.
    pub fn all_kinds() -> Vec<String> {
        TARGET_DISCOVERY_KINDS
            .iter()
            .map(|kind| (*kind).to_string())
            .collect()
    }

    /// Filters pinned to the host-only view (devices + virtual machines).
    /// Host-bound consumers start from this so a service or address row can
    /// never reach them, even while service discovery is being wired.
    pub fn host_only() -> Self {
        Self {
            kinds: Some(Self::host_kinds()),
            ..Self::default()
        }
    }
}

/// Visibility of a service row's parent, per canonical parent type.
///
/// A service row is admitted only when its own parent is visible under THAT
/// type's projection, so each arm is compiled exactly as the owner of that type
/// compiles it: device and virtual-machine parents keep the association-ref
/// parent mask (typed host Inventory read AND the connection-target leg), while
/// an `ipam.fhrpgroup` has neither connection-target facets nor a site/tenant/
/// role/status of its own and is decided by its coarse type projection alone.
#[derive(Debug, Clone)]
pub struct DiscoveryServiceParentVisibility {
    pub device: VisibilityPredicate,
    pub virtual_machine: VisibilityPredicate,
    pub fhrp_group: VisibilityPredicate,
}

impl DiscoveryServiceParentVisibility {
    /// A projection that admits no service row: the safe default for a caller
    /// that has not compiled the service legs (a rule/scan that cannot select
    /// services yet).
    pub fn never() -> Self {
        Self {
            device: VisibilityPredicate::Never,
            virtual_machine: VisibilityPredicate::Never,
            fhrp_group: VisibilityPredicate::Never,
        }
    }
}

/// Visibility of an `ip_address` row's assigned object, per canonical parent
/// type.
///
/// The row's parent is a `dcim.interface`, a `virtualization.vminterface` or an
/// `ipam.fhrpgroup`. An interface is not a policy target, so its leg is the
/// projection of the object that actually owns it: the device for a
/// `dcim.interface`, the virtual machine for a
/// `virtualization.vminterface`. An `ipam.fhrpgroup` has no facets of its own
/// and is not a connection target, so its coarse type projection is the whole
/// decision. No leg reads an inherited facet as if it were the address's own.
#[derive(Debug, Clone)]
pub struct DiscoveryIpAddressParentVisibility {
    /// Owner of a `dcim.interface` parent.
    pub interface_device: VisibilityPredicate,
    /// Owner of a `virtualization.vminterface` parent.
    pub vm_interface: VisibilityPredicate,
    /// The `ipam.fhrpgroup` object of an FHRP-group parent.
    pub fhrp_group: VisibilityPredicate,
}

impl DiscoveryIpAddressParentVisibility {
    /// A projection that admits no parented address: the safe default for a
    /// caller that has not compiled the IP legs.
    pub fn never() -> Self {
        Self {
            interface_device: VisibilityPredicate::Never,
            vm_interface: VisibilityPredicate::Never,
            fhrp_group: VisibilityPredicate::Never,
        }
    }
}

/// Row visibility for the unified discovery read model.
///
/// The access-control domain compiles the predicates; this type only says WHICH
/// canonical projection decides each discovery kind, so the read model can AND
/// them inside the same SQL predicate — before `LIMIT`/`OFFSET`, so a hidden
/// row can neither consume a page slot nor be counted.
///
/// Service rows need both legs: the service object itself (`Read × Inventory`
/// for `ipam.service`) AND the parent object it is declared on. Neither leg is
/// derived from the other, and an inherited parent facet on the row is never
/// read as if it were the service's own.
#[derive(Debug, Clone)]
pub struct DiscoveryVisibility {
    /// Device and virtual-machine rows: the leg the host consumers already
    /// apply to the discovery read model.
    pub hosts: VisibilityPredicate,
    /// The `ipam.service` object of a service row.
    pub services: VisibilityPredicate,
    /// The parent object of a service row.
    pub service_parents: DiscoveryServiceParentVisibility,
    /// The `ipam.ipaddress` object of an `ip_address` row.
    pub ip_addresses: VisibilityPredicate,
    /// The assigned object of a parented `ip_address` row. A parentless address
    /// has no parent leg to satisfy; its own leg decides it.
    pub ip_address_parents: DiscoveryIpAddressParentVisibility,
}

impl DiscoveryVisibility {
    /// Host-only projection: service and IP rows are unreachable (their legs
    /// deny), which is what a scan that cannot select them must keep.
    pub fn hosts_only(hosts: VisibilityPredicate) -> Self {
        Self {
            hosts,
            services: VisibilityPredicate::Never,
            service_parents: DiscoveryServiceParentVisibility::never(),
            ip_addresses: VisibilityPredicate::Never,
            ip_address_parents: DiscoveryIpAddressParentVisibility::never(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DiscoveryHostFilters, HOST_DISCOVERY_KINDS, IP_ADDRESS_DISCOVERY_KIND,
        TARGET_DISCOVERY_KINDS,
    };

    /// The two candidate sets have one owner each: the host-bound pin admits
    /// exactly the two host kinds, and the targetable set is the host set plus
    /// `service` plus the canonical `ip_address` token.
    #[test]
    fn host_only_and_all_kinds_stay_distinct() {
        let host_kinds = DiscoveryHostFilters::host_kinds();
        let all_kinds = DiscoveryHostFilters::all_kinds();

        assert_eq!(host_kinds, HOST_DISCOVERY_KINDS.map(str::to_string));
        assert_eq!(
            host_kinds,
            vec!["device".to_string(), "virtual_machine".to_string()],
            "the host-bound set keeps exactly its two kinds"
        );
        assert_eq!(all_kinds, TARGET_DISCOVERY_KINDS.map(str::to_string));
        assert!(!host_kinds.iter().any(|kind| kind == "service"));
        assert!(all_kinds.iter().any(|kind| kind == "service"));
        assert!(
            host_kinds
                .iter()
                .all(|kind| all_kinds.iter().any(|all| all == kind))
        );
        assert!(
            all_kinds
                .iter()
                .any(|kind| kind == IP_ADDRESS_DISCOVERY_KIND),
            "the public default publishes the explicitly assigned addresses"
        );
        assert!(
            !host_kinds
                .iter()
                .any(|kind| kind == IP_ADDRESS_DISCOVERY_KIND),
            "a host-bound consumer never receives an address row"
        );

        assert_eq!(
            DiscoveryHostFilters::host_only().kinds,
            Some(host_kinds),
            "a host-bound consumer stays pinned to devices and virtual machines"
        );
    }

    /// An absent kind filter remains the fail-closed default: a caller that has
    /// not stated its kinds gets the host-only SQL predicate, never the
    /// service-aware one.
    #[test]
    fn absent_kinds_keep_the_host_only_default() {
        assert_eq!(DiscoveryHostFilters::default().kinds, None);
    }
}
