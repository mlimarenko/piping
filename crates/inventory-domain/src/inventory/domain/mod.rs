//! Inventory domain models and their public re-exports.
pub mod circuits;
pub mod dcim;
pub mod extras;
pub mod ipam;
pub mod native;
pub mod tenancy;
pub mod virtualization;
pub mod vpn;
pub mod wireless;

pub mod collected_presence;
pub mod content_type;
pub mod decimal;
pub mod discovery_host;
pub mod object_ref;
pub mod search;

pub use circuits::circuit::Circuit;
pub use circuits::circuit_group::CircuitGroup;
pub use circuits::circuit_termination::CircuitTermination;
pub use circuits::provider::Provider;
pub use circuits::provider_account::ProviderAccount;
pub use circuits::virtual_circuit::VirtualCircuit;
pub use circuits::virtual_circuit_type::VirtualCircuitType;
pub use content_type::{ContentTypeDef, ParentJoin};
pub use dcim::cable::{Cable, CableStatus, CableType};
pub use dcim::cable_bundle::CableBundle;
pub use dcim::console_port::ConsolePort;
pub use dcim::console_server_port::ConsoleServerPort;
pub use dcim::device::{Device, DeviceListView};
pub use dcim::device_role::DeviceRole;
pub use dcim::device_type::{DeviceType, DeviceTypeListView};
pub use dcim::front_port::FrontPort;
pub use dcim::interface::{InterfaceNetworking, InterfaceNetworkingPatch};
pub use dcim::location::Location;
pub use dcim::mac_address::MacAddress;
pub use dcim::manufacturer::Manufacturer;
pub use dcim::module::Module;
pub use dcim::module_bay_type::ModuleBayType;
pub use dcim::module_type::ModuleType;
pub use dcim::module_type_profile::ModuleTypeProfile;
pub use dcim::platform::Platform;
pub use dcim::power_feed::PowerFeed;
pub use dcim::power_outlet::PowerOutlet;
pub use dcim::power_panel::PowerPanel;
pub use dcim::power_port::PowerPort;
pub use dcim::rack::{Rack, RackStatus, RackType};
pub use dcim::rack_group::RackGroup;
pub use dcim::rack_reservation::RackReservation;
pub use dcim::rear_port::RearPort;
pub use dcim::region::{Region, RegionListView};
pub use dcim::site::{Site, SiteListView};
pub use dcim::site_group::SiteGroup;
pub use discovery_host::{
    DiscoveryHostFilters, DiscoveryHostRow, DiscoveryInterfaceAddress, DiscoveryIpAddress,
    DiscoveryIpAddressParent, DiscoveryIpAddressParentVisibility, DiscoveryServiceIdentity,
    DiscoveryServiceParent, DiscoveryServiceParentVisibility, DiscoveryVisibility,
    IP_ADDRESS_DISCOVERY_KIND,
};
pub use extras::config_context::{
    ConfigContext, ResolvedContextEntry, SecretPresence, SourceAttribution,
};
pub use extras::config_context_binding::ConfigContextBinding;
pub use extras::tag::Tag;
pub use ipam::aggregate::Aggregate;
pub use ipam::fhrp_group::FhrpGroup;
pub use ipam::fhrp_group_assignment::FhrpGroupAssignment;
pub use ipam::ip_range::IpRange;
pub use ipam::prefix::{Prefix, PrefixStatus};
pub use ipam::service::Service;
pub use ipam::service_template::ServiceTemplate;
pub use native::owner::Owner;
pub use native::owner_group::OwnerGroup;
pub use object_ref::ObjectRef;
pub use tenancy::contact::Contact;
pub use tenancy::contact_assignment::ContactAssignment;
pub use tenancy::contact_group::ContactGroup;
pub use tenancy::contact_role::ContactRole;
pub use tenancy::tenant::{Tenant, TenantListView};
pub use tenancy::tenant_group::TenantGroup;
pub use virtualization::cluster::{Cluster, ClusterListView};
pub use virtualization::cluster_group::ClusterGroup;
pub use virtualization::cluster_type::ClusterType;
pub use virtualization::virtual_device_context::VirtualDeviceContext;
pub use virtualization::virtual_disk::VirtualDisk;
pub use virtualization::virtual_machine::{VirtualMachine, VirtualMachineListView};
pub use virtualization::virtual_machine_type::VirtualMachineType;
pub use vpn::vpn_ike_policy::VpnIkePolicy;
pub use vpn::vpn_ike_proposal::VpnIkeProposal;
pub use vpn::vpn_ipsec_policy::VpnIpsecPolicy;
pub use vpn::vpn_ipsec_profile::VpnIpsecProfile;
pub use vpn::vpn_ipsec_proposal::VpnIpsecProposal;
pub use vpn::vpn_tunnel::VpnTunnel;
pub use vpn::vpn_tunnel_group::VpnTunnelGroup;
pub use vpn::vpn_tunnel_termination::VpnTunnelTermination;
pub use wireless::{WirelessLan, WirelessLanGroup, WirelessLink};
