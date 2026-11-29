//! Inventory SQLx repository modules and their public re-exports.
pub mod circuits;
pub mod dcim;
pub use dcim::cable_bundle_repository::{
    CABLE_BUNDLE_COLUMNS, CableBundleRecord, CableBundleRepository, NewCableBundle,
    SqlxCableBundleRepository, UpdateCableBundle,
};
pub use dcim::module_bay_type_repository::{
    MODULE_BAY_TYPE_COLUMNS, NewModuleBayType, SqlxModuleBayTypeRepository, UpdateModuleBayType,
};
pub use dcim::rack_group_repository::{
    NewRackGroup, NewRackGroupCandidate, RACK_GROUP_COLUMNS, RackGroupRecord, RackGroupRepository,
    SqlxRackGroupRepository, UpdateRackGroup,
};
pub mod extras;
pub mod ipam;
pub use ipam::fhrp_group_assignment_repository::{
    FHRP_GROUP_ASSIGNMENT_COLUMNS, FhrpGroupAssignmentFilter, FhrpGroupAssignmentRepository,
    SqlxFhrpGroupAssignmentRepository,
};
pub use ipam::fhrp_group_repository::{
    FHRP_GROUP_COLUMNS, FhrpGroupFilter, FhrpGroupRepository, SqlxFhrpGroupRepository,
};
pub mod native;
pub mod tenancy;
pub mod virtualization;
pub mod vpn;

pub mod bulk_insert;
pub mod bulk_resource_repository;
pub mod content_type_lookup;
pub mod custom_field_data_repository;
pub mod delete_guard;
pub mod native_removal;
pub mod object_ref_resolver;
pub use native::collected_facts_repository::{
    CollectedDiskFacts, CollectedFactsIngestRequest, CollectedFactsIngestResponse,
    CollectedFactsInventoryKind, CollectedFactsWritePolicy, CollectedHardwareFacts,
    CollectedInterfaceFacts, CollectedPlatformFacts, PreparedCollectedFactsIngest,
    SqlxCollectedFactsRepository,
};
pub use native::connection_target_repository::{
    CONNECTION_TARGET_COLUMNS, ConnectionTarget, ConnectionTargetFilters, ConnectionTargetKind,
    ConnectionTargetKindFilter, ConnectionTargetRepository, SqlxConnectionTargetRepository,
};
pub use native::owner_group_repository::{
    OWNER_GROUP_COLUMNS, OwnerGroupRepository, SqlxOwnerGroupRepository,
};
pub use native::owner_repository::{
    OWNER_COLUMNS, OwnerChanges, OwnerFilter, OwnerRepository, SqlxOwnerRepository,
};
pub mod helpers;
pub use dcim::module_type_profile_repository::{
    MODULE_TYPE_PROFILE_COLUMNS, SqlxModuleTypeProfileRepository,
};
pub mod repository;
pub use extras::tag_repository::{SqlxTagRepository, TAG_COLUMNS};
pub(crate) mod related_site_fields;
pub mod search_repository;
pub mod search_subjects;
pub mod visibility_sql;
pub mod write_transaction;

pub use bulk_insert::BulkCreateResult;
pub use bulk_resource_repository::{
    BulkColumn, BulkResourceRepository, SqlxBulkResourceRepository,
};
pub use circuits::circuit_group_repository::{
    CIRCUIT_GROUP_COLUMNS, CIRCUIT_GROUP_CONTENT_TYPE, CIRCUIT_GROUP_TENANT_CONTENT_TYPE,
    CircuitGroupListParams, CircuitGroupRepository, CircuitGroupWrite, SqlxCircuitGroupRepository,
};
pub use circuits::circuit_repository::{
    BulkCircuitResult, CIRCUIT_COLUMNS, CIRCUIT_CONTENT_TYPE, CIRCUIT_TENANT_CONTENT_TYPE,
    CircuitLabelVisibility, CircuitListItem, CircuitListParams, CircuitRecord, CircuitRepository,
    NewCircuit, SqlxCircuitRepository, UpdateCircuit,
};
pub use circuits::circuit_termination_repository::{
    ALLOWED_CIRCUIT_TERMINATION_TARGET_TYPES, CIRCUIT_TERMINATION_COLUMNS,
    CIRCUIT_TERMINATION_CONTENT_TYPE, CircuitTerminationListParams, CircuitTerminationRepository,
    NewCircuitTermination, SqlxCircuitTerminationRepository, UpdateCircuitTermination,
    validate_circuit_termination_target,
};
pub use circuits::circuit_type_repository::{
    CIRCUIT_TYPE_COLUMNS, CIRCUIT_TYPE_CONTENT_TYPE, CircuitTypeCustomFieldMerge,
    CircuitTypeListParams, CircuitTypeRecord, CircuitTypeRepository, MergedCustomFields,
    NewCircuitType, SqlxCircuitTypeRepository, UpdateCircuitType,
};
pub use circuits::provider_account_repository::{
    PROVIDER_ACCOUNT_COLUMNS, PROVIDER_ACCOUNT_CONTENT_TYPE,
    PROVIDER_ACCOUNT_PROVIDER_CONTENT_TYPE, ProviderAccountListItem, ProviderAccountListParams,
    ProviderAccountRepository, ProviderAccountWrite, SqlxProviderAccountRepository,
};
pub use circuits::provider_network_repository::{
    NewProviderNetwork, PROVIDER_NETWORK_COLUMNS, PROVIDER_NETWORK_CONTENT_TYPE,
    PROVIDER_NETWORK_PROVIDER_CONTENT_TYPE, ProviderNetworkListItem, ProviderNetworkListParams,
    ProviderNetworkRecord, ProviderNetworkRepository, SqlxProviderNetworkRepository,
    UpdateProviderNetwork,
};
pub use circuits::provider_repository::{
    PROVIDER_COLUMNS, PROVIDER_CONTENT_TYPE, ProviderListParams, ProviderRepository, ProviderWrite,
    SqlxProviderRepository,
};
pub use circuits::virtual_circuit_repository::{
    SqlxVirtualCircuitRepository, VIRTUAL_CIRCUIT_COLUMNS, VIRTUAL_CIRCUIT_CONTENT_TYPE,
    VIRTUAL_CIRCUIT_PROVIDER_ACCOUNT_CONTENT_TYPE, VIRTUAL_CIRCUIT_PROVIDER_NETWORK_CONTENT_TYPE,
    VIRTUAL_CIRCUIT_TENANT_CONTENT_TYPE, VIRTUAL_CIRCUIT_TYPE_CONTENT_TYPE,
    VirtualCircuitLabelVisibility, VirtualCircuitListItem, VirtualCircuitListParams,
    VirtualCircuitRepository, VirtualCircuitWrite,
};
pub use circuits::virtual_circuit_type_repository::{
    SqlxVirtualCircuitTypeRepository, VIRTUAL_CIRCUIT_TYPE_COLUMNS, VirtualCircuitTypeRepository,
};
pub use content_type_lookup::{
    ContentTypeRow, list_content_types, lookup_content_type_id, lookup_content_type_id_tx,
};
pub use dcim::cable_repository::{
    BulkCableResult, CABLE_COLUMNS, CableFilter, CableRecord, CableRepository, NewCable,
    SqlxCableRepository, UpdateCable,
};
pub use dcim::cabling_repository::{
    CableEndpointKind, CablingCableSummary, CablingEndpointFilter, CablingEndpointItem,
    CablingEndpointRef, CablingIssueCode, CablingLinkState, CablingLocation, CablingRepository,
    CablingResourceLink, CablingTrace, CablingTraceIssue, CablingTraceSegment, CablingTraceState,
    CablingTraceSummary, CablingTraversal, SqlxCablingRepository,
};
pub use dcim::console_port_repository::{
    BulkConsolePortResult, CONSOLE_PORT_COLUMNS, ConsolePortFilter, ConsolePortRecord,
    ConsolePortRepository, NewConsolePort, SqlxConsolePortRepository, UpdateConsolePort,
};
pub use dcim::console_server_port_repository::{
    BulkConsoleServerPortResult, CONSOLE_SERVER_PORT_COLUMNS, ConsoleServerPortFilter,
    ConsoleServerPortRecord, ConsoleServerPortRepository, NewConsoleServerPort,
    SqlxConsoleServerPortRepository, UpdateConsoleServerPort,
};
pub use dcim::device_bay_repository::{
    BulkDeviceBayResult, DEVICE_BAY_COLUMNS, DeviceBayFilter, DeviceBayRecord, DeviceBayRepository,
    NewDeviceBay, SqlxDeviceBayRepository, UpdateDeviceBay,
};
pub use dcim::device_repository::{DEVICE_COLUMNS, SqlxDeviceRepository};
pub use dcim::device_role_repository::SqlxDeviceRoleRepository;
pub use dcim::device_type_repository::{DEVICE_TYPE_COLUMNS, SqlxDeviceTypeRepository};
pub use dcim::front_port_repository::{
    BulkFrontPortResult, FRONT_PORT_COLUMNS, FrontPortFilter, FrontPortRecord, FrontPortRepository,
    NewFrontPort, SqlxFrontPortRepository, UpdateFrontPort,
};
pub use dcim::interface_repository::{
    BulkInterfaceResult, INTERFACE_COLUMNS, InterfaceRecord, InterfaceRepository, NewInterface,
    SqlxInterfaceRepository, UpdateInterface,
};
pub use dcim::inventory_item_repository::{
    BulkInventoryItemResult, INVENTORY_ITEM_COLUMNS, InventoryItemFilter, InventoryItemRecord,
    InventoryItemRepository, NewInventoryItem, SqlxInventoryItemRepository, UpdateInventoryItem,
};
pub use dcim::inventory_item_role_repository::{
    BulkInventoryItemRoleResult, INVENTORY_ITEM_ROLE_COLUMNS, InventoryItemRoleRecord,
    InventoryItemRoleRepository, NewInventoryItemRole, SqlxInventoryItemRoleRepository,
    UpdateInventoryItemRole,
};
pub use dcim::location_repository::{
    BulkLocationResult, LocationFilter, LocationListItem, LocationRecord, LocationRepository,
    NewLocation, SqlxLocationRepository, UpdateLocation,
};
pub use dcim::mac_address_repository::{
    MAC_ADDRESS_COLUMNS, MacAddressFilter, MacAddressRepository, SqlxMacAddressRepository,
};
pub use dcim::manufacturer_repository::{MANUFACTURER_COLUMNS, SqlxManufacturerRepository};
pub use dcim::module_bay_repository::{
    BulkModuleBayResult, MODULE_BAY_COLUMNS, ModuleBayFilter, ModuleBayRecord, ModuleBayRepository,
    NewModuleBay, SqlxModuleBayRepository, UpdateModuleBay,
};
pub use dcim::module_repository::{
    BulkModuleResult, MODULE_COLUMNS, ModuleRecord, ModuleRepository, NewModule,
    SqlxModuleRepository, UpdateModule,
};
pub use dcim::module_type_repository::{
    MODULE_TYPE_COLUMNS, ModuleTypeRepository, SqlxModuleTypeRepository,
};
pub use dcim::platform_repository::{
    NewPlatform, PLATFORM_COLUMNS, PlatformListItem, PlatformRecord, PlatformRepository,
    SqlxPlatformRepository, UpdatePlatform,
};
pub use dcim::power_feed_repository::{
    POWER_FEED_COLUMNS, PowerFeedRepository, SqlxPowerFeedRepository,
};
pub use dcim::power_outlet_repository::{
    BulkPowerOutletResult, NewPowerOutlet, POWER_OUTLET_COLUMNS, PowerOutletFilter,
    PowerOutletRecord, PowerOutletRepository, SqlxPowerOutletRepository, UpdatePowerOutlet,
};
pub use dcim::power_panel_repository::{
    POWER_PANEL_COLUMNS, PowerPanelRepository, SqlxPowerPanelRepository,
};
pub use dcim::power_port_repository::{
    BulkPowerPortResult, NewPowerPort, POWER_PORT_COLUMNS, PowerPortFilter, PowerPortRecord,
    PowerPortRepository, SqlxPowerPortRepository, UpdatePowerPort,
};
pub use dcim::rack_repository::{
    BulkRackResult, NewRack, RACK_COLUMNS, RACK_CONTENT_TYPE, RACK_GROUP_LABEL_CONTENT_TYPE,
    RACK_ROLE_LABEL_CONTENT_TYPE, RACK_SITE_LABEL_CONTENT_TYPE, RACK_TENANT_LABEL_CONTENT_TYPE,
    RackFilter, RackLabelVisibility, RackListItem, RackRecord, RackRepository, SqlxRackRepository,
    UpdateRack,
};
pub use dcim::rack_reservation_repository::{
    RACK_RESERVATION_COLUMNS, RackReservationRepository, SqlxRackReservationRepository,
};
pub use dcim::rack_role_repository::{
    NewRackRole, NewRackRoleCandidate, RackRoleRecord, RackRoleRepository, SqlxRackRoleRepository,
    UpdateRackRole,
};
pub use dcim::rack_type_repository::{
    NewRackType, RackTypeFilter, RackTypeListItem, RackTypeRecord, RackTypeRepository,
    SqlxRackTypeRepository, UpdateRackType,
};
pub use dcim::rear_port_repository::{
    BulkRearPortResult, NewRearPort, REAR_PORT_COLUMNS, RearPortFilter, RearPortRecord,
    RearPortRepository, SqlxRearPortRepository, UpdateRearPort,
};
pub use dcim::region_repository::{REGION_COLUMNS, SqlxRegionRepository};
pub use dcim::site_group_repository::SqlxSiteGroupRepository;
pub use dcim::site_repository::{SITE_COLUMNS, SqlxSiteRepository};
pub use dcim::virtual_chassis_repository::{
    BulkVirtualChassisResult, NewVirtualChassis, SqlxVirtualChassisRepository,
    UpdateVirtualChassis, VIRTUAL_CHASSIS_COLUMNS, VirtualChassisRecord, VirtualChassisRepository,
};
pub use extras::config_context_repository::{
    CONFIG_CONTEXT_COLUMNS, ConfigContextBindingListFilters, ConfigContextRepository,
    SqlxConfigContextRepository,
};
pub use helpers::derive_slug;
pub use ipam::aggregate_repository::{
    AGGREGATE_COLUMNS, AggregateListItem, AggregateRecord, AggregateRepository, NewAggregate,
    SqlxAggregateRepository, UpdateAggregate,
};
pub use ipam::asn_range_repository::{
    ASN_RANGE_COLUMNS, AsnRangeRecord, AsnRangeRepository, NewAsnRange, SqlxAsnRangeRepository,
    UpdateAsnRange,
};
pub use ipam::asn_repository::{
    ASN_COLUMNS, AsnListItem, AsnRecord, AsnRepository, NewAsn, SqlxAsnRepository, UpdateAsn,
};
pub use ipam::ip_range_repository::{
    IP_RANGE_COLUMNS, IpRangeLabelVisibility, IpRangeListItem, IpRangeListParams, IpRangeRecord,
    IpRangeRepository, NewIpRange, SqlxIpRangeRepository, UpdateIpRange,
};
pub use ipam::ipam_role_repository::{
    IPAM_ROLE_COLUMNS, IPAM_ROLE_CONTENT_TYPE, IpamRoleListParams, IpamRoleRecord,
    IpamRoleRepository, NewIpamRole, SqlxIpamRoleRepository, UpdateIpamRole,
};
pub use ipam::prefix_repository::{
    BulkPrefixResult, NewPrefix, PREFIX_COLUMNS, PrefixFilter, PrefixListItem,
    PrefixPlanningPreview, PrefixRecord, PrefixRepository, PrefixTreeFilter, PrefixTreeNode,
    PrefixTreeReadModel, SqlxPrefixRepository, UpdatePrefix,
};
pub use ipam::rir_repository::{
    NewRir, RIR_COLUMNS, RIR_CONTENT_TYPE, RirRecord, RirRepository, SqlxRirRepository, UpdateRir,
};
pub use ipam::route_target_repository::{
    NewRouteTarget, ROUTE_TARGET_COLUMNS, RouteTargetListItem, RouteTargetRecord,
    RouteTargetRepository, SqlxRouteTargetRepository, UpdateRouteTarget,
};
pub use ipam::service_repository::{
    NewService, SERVICE_COLUMNS, ServiceRecord, ServiceRepository, SqlxServiceRepository,
    UpdateService,
};
pub use ipam::service_template_repository::{
    SERVICE_TEMPLATE_COLUMNS, ServiceTemplateFilter, ServiceTemplateRepository,
    SqlxServiceTemplateRepository,
};
pub use ipam::vlan_group_repository::{
    NewVlanGroup, SqlxVlanGroupRepository, UpdateVlanGroup, VLAN_GROUP_COLUMNS, VlanGroupFilter,
    VlanGroupRecord, VlanGroupRepository,
};
pub use ipam::vlan_repository::{
    NewVlan, SqlxVlanRepository, UpdateVlan, VLAN_COLUMNS, VlanLabelVisibility, VlanListItem,
    VlanListParams, VlanRecord, VlanRepository,
};
pub use ipam::vrf_repository::{
    NewVrf, SqlxVrfRepository, UpdateVrf, VRF_COLUMNS, VrfListItem, VrfRecord, VrfRepository,
};
pub use native::discovery_repository::{DiscoveryRepository, SqlxDiscoveryRepository};
pub use native::ipam_repository::{
    IP_ADDRESS_COLUMNS, IpAddressListFilter, IpAddressRecord, IpAddressRepository, NewIpAddress,
    SqlxIpAddressRepository, UpdateIpAddress, normalize_cidr,
};
pub use native::layout_repository::{LayoutRepository, SqlxLayoutRepository, SystemLayoutRow};
pub use native::template_repository::{
    INVENTORY_TEMPLATE_COLUMNS, PreparedTemplateStep, PreparedTemplateVariable,
    SqlxTemplateRepository, StepOutcome, StepOutcomeProducer, StepResourceExecutor,
    TemplateHeaderRow, TemplateIdRow, TemplateInsertRow, TemplateRepository, TemplateRunInput,
    TemplateRunListFilter, TemplateRunRow, TemplateRunStepRow, TemplateSnapshot, TemplateStepRow,
    TemplateUpdateRow, TemplateVariableRow, extract_step_key, parse_step_dependencies,
    resolve_step_payload, resolve_step_preview, resolve_step_previews, resolve_template_value,
    run_status_for, summarize_run,
};
pub use native::template_step_resource_repository::{
    SUPPORTED_RESOURCE_TYPES, SqlxTemplateStepResourceRepository, is_supported_resource_type,
    supported_resource_types_csv,
};
pub use object_ref_resolver::SqlxObjectRefResolver;
pub use repository::{
    ClusterFilter, ClusterGroupRepository, ClusterLabelVisibility, ClusterRepository,
    ClusterTypeRepository, DeviceFilter, DeviceListProjection, DeviceRepository,
    DeviceRoleRepository, DeviceTypeRepository, ManufacturerRepository, RegionFilter,
    RegionRepository, SiteFilter, SiteGroupFilter, SiteGroupRepository, SiteRepository,
    TenantGroupRepository, TenantRepository, VirtualMachineFilter, VirtualMachineListProjection,
    VirtualMachineRepository,
};
pub use tenancy::contact_assignment_repository::{
    BulkContactAssignmentResult, CONTACT_ASSIGNMENT_COLUMNS, ContactAssignmentFilter,
    ContactAssignmentRecord, ContactAssignmentRepository, NewContactAssignment,
    SqlxContactAssignmentRepository, UpdateContactAssignment,
};
pub use tenancy::contact_group_repository::{
    BulkContactGroupResult, CONTACT_GROUP_COLUMNS, ContactGroupListFilter, ContactGroupRecord,
    ContactGroupRepository, NewContactGroup, SqlxContactGroupRepository, UpdateContactGroup,
};
pub use tenancy::contact_repository::{
    CONTACT_COLUMNS, ContactListFilter, ContactRecord, ContactRepository, NewContact,
    SqlxContactRepository, UpdateContact,
};
pub use tenancy::contact_role_repository::{
    CONTACT_ROLE_COLUMNS, ContactRoleListFilter, ContactRoleRecord, ContactRoleRepository,
    NewContactRole, SqlxContactRoleRepository, UpdateContactRole,
};
pub use tenancy::tenant_group_repository::SqlxTenantGroupRepository;
pub use tenancy::tenant_repository::{SqlxTenantRepository, TENANT_COLUMNS};
pub use virtualization::cluster_group_repository::SqlxClusterGroupRepository;
pub use virtualization::cluster_repository::{
    CLUSTER_COLUMNS, CLUSTER_CONTENT_TYPE, SqlxClusterRepository,
};
pub use virtualization::cluster_type_repository::SqlxClusterTypeRepository;
pub use virtualization::virtual_device_context_repository::{
    SqlxVirtualDeviceContextRepository, VDC_CONTENT_TYPE, VIRTUAL_DEVICE_CONTEXT_COLUMNS,
    VirtualDeviceContextFilter, VirtualDeviceContextRepository,
};
pub use virtualization::virtual_disk_repository::{
    BulkVirtualDiskResult, NewVirtualDisk, SqlxVirtualDiskRepository, UpdateVirtualDisk,
    VIRTUAL_DISK_COLUMNS, VirtualDiskFilter, VirtualDiskRecord, VirtualDiskRepository,
};
pub use virtualization::virtual_machine_repository::{
    SqlxVirtualMachineRepository, VIRTUAL_MACHINE_COLUMNS,
};
pub use virtualization::virtual_machine_type_repository::{
    SqlxVirtualMachineTypeRepository, VIRTUAL_MACHINE_TYPE_COLUMNS, VirtualMachineTypeChanges,
    VirtualMachineTypeFilter, VirtualMachineTypeRepository,
};
pub use virtualization::vm_interface_repository::{
    BulkVmInterfaceResult, NewVmInterface, SqlxVmInterfaceRepository, UpdateVmInterface,
    VM_INTERFACE_COLUMNS, VmInterfaceRecord, VmInterfaceRepository,
};
pub use vpn::vpn_ike_policy_repository::{
    SqlxVpnIkePolicyRepository, VPN_IKE_POLICY_COLUMNS, VpnIkePolicyFilter, VpnIkePolicyRepository,
};
pub use vpn::vpn_ike_proposal_repository::{
    SqlxVpnIkeProposalRepository, VPN_IKE_PROPOSAL_COLUMNS, VpnIkeProposalFilter,
    VpnIkeProposalRepository,
};
pub use vpn::vpn_ipsec_policy_repository::{
    SqlxVpnIpsecPolicyRepository, VPN_IPSEC_POLICY_COLUMNS, VpnIpsecPolicyFilter,
    VpnIpsecPolicyRepository,
};
pub use vpn::vpn_ipsec_profile_repository::{
    SqlxVpnIpsecProfileRepository, VPN_IPSEC_PROFILE_COLUMNS, VpnIpsecProfileFilter,
    VpnIpsecProfileRepository,
};
pub use vpn::vpn_ipsec_proposal_repository::{
    SqlxVpnIpsecProposalRepository, VPN_IPSEC_PROPOSAL_COLUMNS, VpnIpsecProposalFilter,
    VpnIpsecProposalRepository,
};
pub use vpn::vpn_tunnel_group_repository::{
    SqlxVpnTunnelGroupRepository, VPN_TUNNEL_GROUP_COLUMNS, VpnTunnelGroupRepository,
};
pub use vpn::vpn_tunnel_repository::{
    SqlxVpnTunnelRepository, VPN_TUNNEL_COLUMNS, VpnTunnelFilter, VpnTunnelRepository,
};
pub use vpn::vpn_tunnel_termination_repository::{
    SqlxVpnTunnelTerminationRepository, VPN_TUNNEL_TERMINATION_COLUMNS, VpnTunnelTerminationFilter,
    VpnTunnelTerminationRepository,
};
pub mod wireless;
