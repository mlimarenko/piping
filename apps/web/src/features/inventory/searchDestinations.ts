import type { InventoryEntityKey } from "@/shared/api/types";
import type { InventorySearchTypeOption } from "@/shared/api/searchTypes";
import { dataflowCatalogEditPath, dataflowCatalogLabelKey, type DataflowCatalogSection } from "./dataflowCatalogRoutes";
import { inventoryResourceDetailHref } from "./resourceLinks";

/**
 * Canonical inventory search-destination matrix.
 *
 * One entry per `SearchSubjectDef.token` registered in
 * `apps/api/src/contexts/inventory/infrastructure/persistence/repositories/search_subjects/*.rs`
 * (115 tokens). The token list is a backend contract; the entity keys are the
 * frontend registry from `components/inventory/inventoryTypes.ts` (`tabConfig`),
 * and the detail href stays owned by `resourceLinks.ts`.
 *
 * Four catalog subjects resolve to their own existing editor routes under
 * `DATAFLOW_CATALOG_ROUTES`. Every other token resolves to the persisted
 * read-only detail route of the registered inventory entity, including the
 * seven component ports and the three catalogue kinds that have no rail tab.
 * Nothing falls back to a generic Devices list and no token is silently
 * dropped; an unknown token yields `null`.
 */

export type InventorySearchDestination =
  | { readonly kind: "resource"; readonly entity: InventoryEntityKey }
  | { readonly kind: "editor"; readonly editor: DataflowCatalogSection };

/**
 * Every content-type token a search result can name, with its only canonical
 * destination. Adding a subject token on the backend without a row here makes
 * the coverage test in `searchDestinations.test.ts` fail.
 */
export const INVENTORY_SEARCH_DESTINATIONS = {
  "circuits.circuit": { kind: "resource", entity: "Circuits" },
  "circuits.circuitgroup": { kind: "resource", entity: "Circuit Groups" },
  "circuits.circuitgroupassignment": { kind: "resource", entity: "Circuit Group Assignments" },
  "circuits.circuittermination": { kind: "resource", entity: "Circuit Terminations" },
  "circuits.circuittype": { kind: "resource", entity: "Circuit Types" },
  "circuits.provider": { kind: "resource", entity: "Providers" },
  "circuits.provideraccount": { kind: "resource", entity: "Provider Accounts" },
  "circuits.providernetwork": { kind: "resource", entity: "Provider Networks" },
  "circuits.virtualcircuit": { kind: "resource", entity: "Virtual Circuits" },
  "circuits.virtualcircuittermination": { kind: "resource", entity: "Virtual Circuit Terminations" },
  "circuits.virtualcircuittype": { kind: "resource", entity: "Virtual Circuit Types" },
  "dcim.cable": { kind: "resource", entity: "Cables" },
  "dcim.cablebundle": { kind: "resource", entity: "Cable Bundles" },
  "dcim.consoleport": { kind: "resource", entity: "Console Ports" },
  "dcim.consoleporttemplate": { kind: "resource", entity: "Console Port Templates" },
  "dcim.consoleserverport": { kind: "resource", entity: "Console Server Ports" },
  "dcim.consoleserverporttemplate": { kind: "resource", entity: "Console Server Port Templates" },
  "dcim.coolingfeed": { kind: "resource", entity: "Cooling Feeds" },
  "dcim.coolingintake": { kind: "resource", entity: "Cooling Intakes" },
  "dcim.coolingintaketemplate": { kind: "resource", entity: "Cooling Intake Templates" },
  "dcim.coolingoutflow": { kind: "resource", entity: "Cooling Outflows" },
  "dcim.coolingoutflowtemplate": { kind: "resource", entity: "Cooling Outflow Templates" },
  "dcim.coolingsource": { kind: "resource", entity: "Cooling Sources" },
  "dcim.device": { kind: "resource", entity: "Devices" },
  "dcim.devicebay": { kind: "resource", entity: "Device Bays" },
  "dcim.devicebaytemplate": { kind: "resource", entity: "Device Bay Templates" },
  "dcim.devicerole": { kind: "resource", entity: "Device Roles" },
  "dcim.devicetype": { kind: "resource", entity: "Device Types" },
  "dcim.frontport": { kind: "resource", entity: "Front Ports" },
  "dcim.frontporttemplate": { kind: "resource", entity: "Front Port Templates" },
  "dcim.interface": { kind: "resource", entity: "Interfaces" },
  "dcim.interfacetemplate": { kind: "resource", entity: "Interface Templates" },
  "dcim.inventoryitem": { kind: "resource", entity: "Inventory Items" },
  "dcim.inventoryitemrole": { kind: "resource", entity: "Inventory Item Roles" },
  "dcim.inventoryitemtemplate": { kind: "resource", entity: "Inventory Item Templates" },
  "dcim.location": { kind: "resource", entity: "Locations" },
  "dcim.macaddress": { kind: "resource", entity: "MAC Addresses" },
  "dcim.manufacturer": { kind: "resource", entity: "Manufacturers" },
  "dcim.module": { kind: "resource", entity: "Modules" },
  "dcim.modulebay": { kind: "resource", entity: "Module Bays" },
  "dcim.modulebaytemplate": { kind: "resource", entity: "Module Bay Templates" },
  "dcim.modulebaytype": { kind: "resource", entity: "Module Bay Types" },
  "dcim.moduletype": { kind: "resource", entity: "Module Types" },
  "dcim.moduletypeprofile": { kind: "resource", entity: "Module Type Profiles" },
  "dcim.platform": { kind: "resource", entity: "Platforms" },
  "dcim.powerfeed": { kind: "resource", entity: "Power Feeds" },
  "dcim.poweroutlet": { kind: "resource", entity: "Power Outlets" },
  "dcim.poweroutlettemplate": { kind: "resource", entity: "Power Outlet Templates" },
  "dcim.powerpanel": { kind: "resource", entity: "Power Panels" },
  "dcim.powerport": { kind: "resource", entity: "Power Ports" },
  "dcim.powerporttemplate": { kind: "resource", entity: "Power Port Templates" },
  "dcim.rack": { kind: "resource", entity: "Racks" },
  "dcim.rackgroup": { kind: "resource", entity: "Rack Groups" },
  "dcim.rackreservation": { kind: "resource", entity: "Rack Reservations" },
  "dcim.rackrole": { kind: "resource", entity: "Rack Roles" },
  "dcim.racktype": { kind: "resource", entity: "Rack Types" },
  "dcim.rearport": { kind: "resource", entity: "Rear Ports" },
  "dcim.rearporttemplate": { kind: "resource", entity: "Rear Port Templates" },
  "dcim.region": { kind: "resource", entity: "Regions" },
  "dcim.site": { kind: "resource", entity: "Sites" },
  "dcim.sitegroup": { kind: "resource", entity: "Site Groups" },
  "dcim.sitetype": { kind: "resource", entity: "Site Types" },
  "dcim.virtualchassis": { kind: "resource", entity: "Virtual Chassis" },
  "dcim.virtualdevicecontext": { kind: "resource", entity: "Virtual Device Contexts" },
  "extras.tag": { kind: "resource", entity: "Tags" },
  "inventory.addressgroup": { kind: "editor", editor: "addressGroups" },
  "inventory.application": { kind: "editor", editor: "applications" },
  "inventory.applicationrole": { kind: "resource", entity: "Application Roles" },
  "inventory.dataflow": { kind: "editor", editor: "flows" },
  "inventory.dataflowgroup": { kind: "editor", editor: "groups" },
  "ipam.aggregate": { kind: "resource", entity: "Aggregates" },
  "ipam.asn": { kind: "resource", entity: "ASNs" },
  "ipam.asnrange": { kind: "resource", entity: "ASN Ranges" },
  "ipam.fhrpgroup": { kind: "resource", entity: "FHRP Groups" },
  "ipam.ipaddress": { kind: "resource", entity: "IP Addresses" },
  "ipam.iprange": { kind: "resource", entity: "IP Ranges" },
  "ipam.prefix": { kind: "resource", entity: "Prefixes" },
  "ipam.rir": { kind: "resource", entity: "RIRs" },
  "ipam.role": { kind: "resource", entity: "IPAM Roles" },
  "ipam.routetarget": { kind: "resource", entity: "Route Targets" },
  "ipam.service": { kind: "resource", entity: "Services" },
  "ipam.servicetemplate": { kind: "resource", entity: "Service Templates" },
  "ipam.vlan": { kind: "resource", entity: "VLANs" },
  "ipam.vlangroup": { kind: "resource", entity: "VLAN Groups" },
  "ipam.vlantranslationpolicy": { kind: "resource", entity: "VLAN Translation Policies" },
  "ipam.vlantranslationrule": { kind: "resource", entity: "VLAN Translation Rules" },
  "ipam.vrf": { kind: "resource", entity: "VRFs" },
  "tenancy.contact": { kind: "resource", entity: "Contacts" },
  "tenancy.contactassignment": { kind: "resource", entity: "Contact Assignments" },
  "tenancy.contactgroup": { kind: "resource", entity: "Contact Groups" },
  "tenancy.contactrole": { kind: "resource", entity: "Contact Roles" },
  "tenancy.tenant": { kind: "resource", entity: "Tenants" },
  "tenancy.tenantgroup": { kind: "resource", entity: "Tenant Groups" },
  "users.owner": { kind: "resource", entity: "Owners" },
  "users.ownergroup": { kind: "resource", entity: "Owner Groups" },
  "virtualization.cluster": { kind: "resource", entity: "Clusters" },
  "virtualization.clustergroup": { kind: "resource", entity: "Cluster Groups" },
  "virtualization.clustertype": { kind: "resource", entity: "Cluster Types" },
  "virtualization.virtualdisk": { kind: "resource", entity: "Virtual Disks" },
  "virtualization.virtualmachine": { kind: "resource", entity: "Virtual Machines" },
  "virtualization.virtualmachinetype": { kind: "resource", entity: "Virtual Machine Types" },
  "virtualization.vminterface": { kind: "resource", entity: "VM Interfaces" },
  "vpn.ikepolicy": { kind: "resource", entity: "IKE Policies" },
  "vpn.ikeproposal": { kind: "resource", entity: "IKE Proposals" },
  "vpn.ipsecpolicy": { kind: "resource", entity: "IPsec Policies" },
  "vpn.ipsecprofile": { kind: "resource", entity: "IPsec Profiles" },
  "vpn.ipsecproposal": { kind: "resource", entity: "IPsec Proposals" },
  "vpn.l2vpn": { kind: "resource", entity: "L2VPNs" },
  "vpn.l2vpntermination": { kind: "resource", entity: "L2VPN Terminations" },
  "vpn.tunnel": { kind: "resource", entity: "Tunnels" },
  "vpn.tunnelgroup": { kind: "resource", entity: "Tunnel Groups" },
  "vpn.tunneltermination": { kind: "resource", entity: "Tunnel Terminations" },
  "wireless.wirelesslan": { kind: "resource", entity: "Wireless LANs" },
  "wireless.wirelesslangroup": { kind: "resource", entity: "Wireless LAN Groups" },
  "wireless.wirelesslink": { kind: "resource", entity: "Wireless Links" },
} as const satisfies Record<string, InventorySearchDestination>;

/** Every subject token the matrix covers, in table order. */
export const INVENTORY_SEARCH_TOKENS: readonly string[] = Object.keys(INVENTORY_SEARCH_DESTINATIONS);

/**
 * Type options for the inventory search surface.
 *
 * Derived from the same 115-token matrix owner: a rail resource keeps that
 * entity's canonical display-name key, and a catalog-editor destination keeps
 * the Dataflow catalog navigation key. Every known token therefore has a human
 * label; no option falls back to the raw content-type token. An unknown payload
 * token is not in this list and consequently stays uncaptioned.
 */
export const INVENTORY_SEARCH_TYPE_OPTIONS: readonly InventorySearchTypeOption[] =
  INVENTORY_SEARCH_TOKENS.map((token) => {
    const destination = inventorySearchDestination(token);
    switch (destination?.kind) {
      case "resource":
        return { token, labelKey: `inventory.resources.entities.${destination.entity}.other` };
      case "editor":
        return { token, labelKey: dataflowCatalogLabelKey(destination.editor) };
      default:
        throw new Error(`Inventory search token "${token}" has no canonical destination`);
    }
  });

/** Resolve a content-type token; `null` for a token the matrix does not know. */
export function inventorySearchDestination(
  token: string | null | undefined,
): InventorySearchDestination | null {
  if (!token || !Object.hasOwn(INVENTORY_SEARCH_DESTINATIONS, token)) return null;
  return INVENTORY_SEARCH_DESTINATIONS[token as keyof typeof INVENTORY_SEARCH_DESTINATIONS];
}

/**
 * The canonical content-type token for one inventory entity.
 *
 * The matrix names each resource entity once, so a caller holding an entity key
 * gets the same token the search surface sends. A catalog-editor destination is
 * not an entity and yields `null`, as does an entity the matrix does not list.
 */
export function inventorySearchTokenForEntity(entity: InventoryEntityKey): string | null {
  for (const [token, destination] of Object.entries(INVENTORY_SEARCH_DESTINATIONS)) {
    if (destination.kind === "resource" && destination.entity === entity) return token;
  }
  return null;
}

/**
 * Canonical href for one inventory search result.
 *
 * `returnTo` is the dialog's own location and is supported only by the
 * read-only detail route; the catalog editor destinations ignore it.
 */
export function inventorySearchDestinationHref(
  token: string | null | undefined,
  resourceId: string | null | undefined,
  returnTo?: string,
): string | null {
  const destination = inventorySearchDestination(token);
  if (!destination) return null;
  switch (destination.kind) {
    case "resource":
      return inventoryResourceDetailHref(destination.entity, resourceId, returnTo);
    case "editor":
      return resourceId ? dataflowCatalogEditPath(destination.editor, resourceId) : null;
  }
}
