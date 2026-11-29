import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";

export type DnsViewEntry = components["schemas"]["DnsViewEntry"];
export type DnsZoneEntry = components["schemas"]["DnsZoneEntry"];
export type DnsRecordEntry = components["schemas"]["DnsRecordEntry"];
export type DnsRecordType = "A" | "AAAA" | "CNAME" | "PTR";

export interface DnsRecordDraft {
  zone_id: string;
  name: string;
  record_type: DnsRecordType;
  value: string;
  ttl: string;
  description: string;
}

const IPV4_REGEX =
  /^(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}$/;
const DNS_HOSTNAME_REGEX =
  /^[a-z0-9_](?:[a-z0-9_-]{0,61}[a-z0-9_])?(?:\.[a-z0-9_](?:[a-z0-9_-]{0,61}[a-z0-9_])?)*\.?$/i;

export function validateDnsRecordDraft(draft: DnsRecordDraft): string | null {
  if (!draft.zone_id.trim()) {
    return "Select a DNS zone.";
  }
  if (!draft.name.trim()) {
    return "Record owner name is required (use @ for zone apex).";
  }
  const value = draft.value.trim();
  if (!value) {
    return "Record value is required.";
  }
  if (draft.record_type === "A" && !IPV4_REGEX.test(value)) {
    return "A record value must be a valid IPv4 address.";
  }
  if (draft.record_type === "AAAA" && !value.includes(":")) {
    return "AAAA record value must be a valid IPv6 address.";
  }
  if (
    (draft.record_type === "CNAME" || draft.record_type === "PTR") &&
    !DNS_HOSTNAME_REGEX.test(value)
  ) {
    return `${draft.record_type} value must be a valid DNS hostname.`;
  }
  if (draft.ttl.trim()) {
    const parsed = Number(draft.ttl.trim());
    if (!Number.isInteger(parsed) || parsed < 60 || parsed > 86400) {
      return "TTL must be an integer between 60 and 86400 seconds.";
    }
  }
  return null;
}

export async function listDnsZones(): Promise<DnsZoneEntry[]> {
  const res = unwrap(await apiClient.GET("/api/v1/inventory/dns/zones"));
  return res.items;
}

export async function listDnsRecords(query: {
  zone_id?: string;
  record_type?: DnsRecordType;
  ip_address_id?: string;
}): Promise<DnsRecordEntry[]> {
  const res = unwrap(
    await apiClient.GET("/api/v1/inventory/dns/records", {
      params: { query },
    }),
  );
  return res.items;
}

export async function createDnsRecord(body: {
  zone_id: string;
  name: string;
  record_type: DnsRecordType;
  value: string;
  ip_address_id?: string | null;
  ttl?: number | null;
  description?: string;
}): Promise<DnsRecordEntry> {
  return unwrap(
    await apiClient.POST("/api/v1/inventory/dns/records", {
      body,
    }),
  );
}

export async function deleteDnsRecord(id: string): Promise<void> {
  unwrap(
    await apiClient.DELETE("/api/v1/inventory/dns/records/{id}", {
      params: { path: { id } },
    }),
  );
}
