import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";
import type { InventoryEntityKey } from "@/shared/api/types";

export type BgpSessionEntry = components["schemas"]["BgpSessionEntry"];
export type BgpSessionPayload = components["schemas"]["BgpSessionPayload"];
export type BgpSessionMode = "static" | "listen_prefix";
export type BgpSessionStatus = "draft" | "active" | "disabled";
export type BgpAddressFamily = "ipv4_unicast" | "ipv6_unicast";

export interface BgpSessionListQuery {
  mode?: BgpSessionMode;
  status?: BgpSessionStatus;
  address_family?: BgpAddressFamily;
  local_device_id?: string;
  local_vm_id?: string;
  asn_id?: string;
  ip_id?: string;
  remote_prefix_id?: string;
}

export interface BgpSessionDraft {
  name: string;
  status: BgpSessionStatus;
  mode: BgpSessionMode;
  address_family: BgpAddressFamily;
  local_device_id: string;
  local_vm_id: string;
  local_asn_id: string;
  remote_asn_id: string;
  local_ip_id: string;
  remote_ip_id: string;
  remote_prefix_id: string;
  description: string;
  comments: string;
}

const BGP_SESSION_ENTITIES: ReadonlySet<InventoryEntityKey> = new Set([
  "Devices",
  "Virtual Machines",
  "ASNs",
  "IP Addresses",
  "Prefixes",
]);

export function entitySupportsBgpSessions(entity: InventoryEntityKey): boolean {
  return BGP_SESSION_ENTITIES.has(entity);
}

export function bgpSessionQueryForResource(
  entity: InventoryEntityKey,
  resourceId: string,
): BgpSessionListQuery {
  switch (entity) {
    case "Devices":
      return { local_device_id: resourceId };
    case "Virtual Machines":
      return { local_vm_id: resourceId };
    case "ASNs":
      return { asn_id: resourceId };
    case "IP Addresses":
      return { ip_id: resourceId };
    case "Prefixes":
      return { remote_prefix_id: resourceId };
    default:
      return {};
  }
}

export function emptyBgpSessionDraft(
  entity: InventoryEntityKey,
  resourceId: string,
): BgpSessionDraft {
  return {
    name: "",
    status: "active",
    mode: entity === "Prefixes" ? "listen_prefix" : "static",
    address_family: "ipv4_unicast",
    local_device_id: entity === "Devices" ? resourceId : "",
    local_vm_id: entity === "Virtual Machines" ? resourceId : "",
    local_asn_id: entity === "ASNs" ? resourceId : "",
    remote_asn_id: "",
    local_ip_id: entity === "IP Addresses" ? resourceId : "",
    remote_ip_id: "",
    remote_prefix_id: entity === "Prefixes" ? resourceId : "",
    description: "",
    comments: "",
  };
}

export function draftFromBgpSession(entry: BgpSessionEntry): BgpSessionDraft {
  const mode: BgpSessionMode =
    entry.mode === "listen_prefix" ? "listen_prefix" : "static";
  const status: BgpSessionStatus =
    entry.status === "draft" || entry.status === "disabled"
      ? entry.status
      : "active";
  const addressFamily: BgpAddressFamily =
    entry.address_family === "ipv6_unicast" ? "ipv6_unicast" : "ipv4_unicast";
  return {
    name: entry.name,
    status,
    mode,
    address_family: addressFamily,
    local_device_id: entry.local_device_id ?? "",
    local_vm_id: entry.local_vm_id ?? "",
    local_asn_id: entry.local_asn_id,
    remote_asn_id: entry.remote_asn_id,
    local_ip_id: entry.local_ip_id,
    remote_ip_id: entry.remote_ip_id ?? "",
    remote_prefix_id: entry.remote_prefix_id ?? "",
    description: entry.description,
    comments: entry.comments,
  };
}

/**
 * Explicit static <-> listen_prefix transition: clears the mutually exclusive
 * remote endpoint while preserving all unrelated session fields.
 */
export function switchBgpSessionMode(
  draft: BgpSessionDraft,
  nextMode: BgpSessionMode,
): BgpSessionDraft {
  if (draft.mode === nextMode) return draft;
  return nextMode === "static"
    ? { ...draft, mode: "static", remote_prefix_id: "" }
    : { ...draft, mode: "listen_prefix", remote_ip_id: "" };
}

export function validateBgpSessionDraft(draft: BgpSessionDraft): string | null {
  if (!draft.name.trim()) {
    return "Session name is required.";
  }
  const hasDevice = draft.local_device_id.trim().length > 0;
  const hasVm = draft.local_vm_id.trim().length > 0;
  if (hasDevice === hasVm) {
    return "Select exactly one local host: either a Device or a Virtual Machine.";
  }
  if (!draft.local_asn_id.trim() || !draft.remote_asn_id.trim()) {
    return "Both local ASN and remote ASN are required.";
  }
  if (!draft.local_ip_id.trim()) {
    return "Local IP address is required.";
  }
  const hasRemoteIp = draft.remote_ip_id.trim().length > 0;
  const hasRemotePrefix = draft.remote_prefix_id.trim().length > 0;
  if (draft.mode === "static") {
    if (!hasRemoteIp || hasRemotePrefix) {
      return "Static mode requires a remote IP address and forbids a remote prefix.";
    }
  } else if (!hasRemotePrefix || hasRemoteIp) {
    return "Listen-prefix mode requires a remote prefix and forbids a remote IP address.";
  }
  return null;
}

export function bgpSessionPayloadFromDraft(
  draft: BgpSessionDraft,
): BgpSessionPayload {
  const localDeviceId = draft.local_device_id.trim();
  const localVmId = draft.local_vm_id.trim();
  const remoteIpId = draft.remote_ip_id.trim();
  const remotePrefixId = draft.remote_prefix_id.trim();
  return {
    name: draft.name.trim(),
    status: draft.status,
    mode: draft.mode,
    address_family: draft.address_family,
    local_device_id: localDeviceId || null,
    local_vm_id: localVmId || null,
    local_asn_id: draft.local_asn_id.trim(),
    remote_asn_id: draft.remote_asn_id.trim(),
    local_ip_id: draft.local_ip_id.trim(),
    remote_ip_id: draft.mode === "static" ? remoteIpId || null : null,
    remote_prefix_id:
      draft.mode === "listen_prefix" ? remotePrefixId || null : null,
    description: draft.description.trim(),
    comments: draft.comments.trim(),
  };
}

export async function listBgpSessions(
  query: BgpSessionListQuery = {},
): Promise<BgpSessionEntry[]> {
  const res = unwrap(
    await apiClient.GET("/api/v1/inventory/bgp-sessions", {
      params: { query },
    }),
  );
  return res.items;
}

export async function createBgpSession(
  payload: BgpSessionPayload,
): Promise<BgpSessionEntry> {
  return unwrap(
    await apiClient.POST("/api/v1/inventory/bgp-sessions", {
      body: payload,
    }),
  );
}

export async function updateBgpSession(
  id: string,
  payload: BgpSessionPayload,
): Promise<BgpSessionEntry> {
  return unwrap(
    await apiClient.PUT("/api/v1/inventory/bgp-sessions/{id}", {
      params: { path: { id } },
      body: payload,
    }),
  );
}

export async function deleteBgpSession(id: string): Promise<void> {
  unwrap(
    await apiClient.DELETE("/api/v1/inventory/bgp-sessions/{id}", {
      params: { path: { id } },
    }),
  );
}
