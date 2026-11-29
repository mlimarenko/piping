import { describe, expect, it, vi, beforeEach } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import DnsRecordsSection from "./DnsRecordsSection";
import { validateDnsRecordDraft } from "../../dnsInventory";
import type { Resource } from "@/shared/api/types";

const listDnsRecordsMock = vi.fn();
const listDnsZonesMock = vi.fn();
const createDnsRecordMock = vi.fn();

vi.mock("../../dnsInventory", async (importOriginal) => {
  const actual = await importOriginal<Record<string, unknown>>();
  return {
    ...actual,
    listDnsRecords: (...args: unknown[]) => listDnsRecordsMock(...args),
    listDnsZones: (...args: unknown[]) => listDnsZonesMock(...args),
    createDnsRecord: (...args: unknown[]) => createDnsRecordMock(...args),
    deleteDnsRecord: vi.fn(),
  };
});

vi.mock("@/shared/auth/permissionsContext", () => ({
  usePermissions: () => ({
    can: () => true,
  }),
}));

const ipResource: Resource = {
  id: "11111111-1111-4111-8111-111111111111",
  name: "192.0.2.10/24",
  type: "ip-address",
  status: "active",
  description: "",
};

function renderSection() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={queryClient}>
      <DnsRecordsSection resource={ipResource} />
    </QueryClientProvider>,
  );
}

describe("dnsInventory validator", () => {
  it("rejects IPv4/IPv6 family mismatch and out-of-range TTL", () => {
    expect(
      validateDnsRecordDraft({
        zone_id: "z1",
        name: "www",
        record_type: "A",
        value: "2001:db8::1",
        ttl: "300",
        description: "",
      }),
    ).toMatch(/IPv4/i);

    expect(
      validateDnsRecordDraft({
        zone_id: "z1",
        name: "www",
        record_type: "A",
        value: "192.0.2.10",
        ttl: "10",
        description: "",
      }),
    ).toMatch(/TTL/i);

    expect(
      validateDnsRecordDraft({
        zone_id: "z1",
        name: "www",
        record_type: "A",
        value: "192.0.2.10",
        ttl: "300",
        description: "",
      }),
    ).toBeNull();
  });
});

describe("DnsRecordsSection", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    listDnsRecordsMock.mockResolvedValue([
      {
        id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
        zone_id: "22222222-2222-4222-8222-222222222222",
        name: "edge-01",
        fqdn: "edge-01.example.com",
        record_type: "A",
        value: "192.0.2.10",
        normalized_value: "192.0.2.10",
        ip_address_id: ipResource.id,
        ttl: 300,
        status: "active",
        description: "",
        created_at: "2026-11-22T00:00:00Z",
        updated_at: "2026-11-22T00:00:00Z",
      },
    ]);
    listDnsZonesMock.mockResolvedValue([
      {
        id: "22222222-2222-4222-8222-222222222222",
        view_id: "33333333-3333-4333-8333-333333333333",
        name: "example.com",
        normalized_name: "example.com",
        status: "active",
        default_ttl: 3600,
        description: "",
        comments: "",
        created_at: "2026-11-22T00:00:00Z",
        updated_at: "2026-11-22T00:00:00Z",
      },
    ]);
    createDnsRecordMock.mockResolvedValue({
      id: "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
      zone_id: "22222222-2222-4222-8222-222222222222",
      name: "api",
      fqdn: "api.example.com",
      record_type: "A",
      value: "192.0.2.10",
      normalized_value: "192.0.2.10",
      ip_address_id: ipResource.id,
      ttl: 300,
      status: "active",
      description: "",
      created_at: "2026-11-22T00:00:00Z",
      updated_at: "2026-11-22T00:00:00Z",
    });
  });

  it("renders linked DNS records and creates a new A record", async () => {
    renderSection();

    expect(await screen.findByText("edge-01.example.com")).toBeInTheDocument();
    expect(screen.getByText("TTL 300s")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Add DNS record" }));
    await screen.findByText("example.com");

    fireEvent.change(screen.getByLabelText("DNS Zone"), {
      target: { value: "22222222-2222-4222-8222-222222222222" },
    });
    fireEvent.change(screen.getByPlaceholderText("e.g. www or @"), {
      target: { value: "api" },
    });
    fireEvent.change(screen.getByPlaceholderText("60..86400"), {
      target: { value: "300" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Create record" }));

    await waitFor(() => {
      expect(createDnsRecordMock).toHaveBeenCalledWith(
        expect.objectContaining({
          zone_id: "22222222-2222-4222-8222-222222222222",
          name: "api",
          record_type: "A",
          value: "192.0.2.10",
          ip_address_id: ipResource.id,
          ttl: 300,
        }),
      );
    });
  });
});
