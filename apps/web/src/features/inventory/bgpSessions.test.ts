import { beforeEach, describe, expect, it, vi } from "vitest";

// Mirrors the generated client surface: the inventory router registers GET,
// POST, PUT and DELETE only. A PATCH call is therefore a transport error, not
// an alternative update path.
const client = vi.hoisted(() => ({
  DELETE: vi.fn(),
  GET: vi.fn(),
  POST: vi.fn(),
  PUT: vi.fn(),
}));

vi.mock("@/shared/api/client", () => ({
  apiClient: client,
  unwrap: (response: { data?: unknown }) => {
    if (response.data === undefined) throw new Error("Empty response body");
    return response.data;
  },
}));

import { updateBgpSession, type BgpSessionPayload } from "./bgpSessions";

const storedSession = {
  id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
  name: "upstream-static-v4",
  status: "active",
  mode: "listen_prefix",
  address_family: "ipv4_unicast",
  local_device_id: "11111111-1111-4111-8111-111111111111",
  local_vm_id: null,
  local_asn_id: "22222222-2222-4222-8222-222222222222",
  remote_asn_id: "33333333-3333-4333-8333-333333333333",
  local_ip_id: "44444444-4444-4444-8444-444444444444",
  remote_ip_id: null,
  remote_prefix_id: "99999999-9999-4999-8999-999999999999",
  description: "Primary transit",
  comments: "",
  created_at: "2026-11-22T00:00:00Z",
  updated_at: "2026-11-22T00:00:00Z",
};

const switchPayload: BgpSessionPayload = {
  name: "upstream-static-v4",
  status: "active",
  mode: "listen_prefix",
  address_family: "ipv4_unicast",
  local_device_id: "11111111-1111-4111-8111-111111111111",
  local_vm_id: null,
  local_asn_id: "22222222-2222-4222-8222-222222222222",
  remote_asn_id: "33333333-3333-4333-8333-333333333333",
  local_ip_id: "44444444-4444-4444-8444-444444444444",
  remote_ip_id: null,
  remote_prefix_id: "99999999-9999-4999-8999-999999999999",
  description: "Primary transit",
  comments: "",
};

beforeEach(() => {
  Object.values(client).forEach((mock) => mock.mockReset());
});

describe("bgp session update transport", () => {
  it("saves a static -> listen_prefix transition with the registered PUT and the whole payload", async () => {
    client.PUT.mockResolvedValue({ data: storedSession });

    const updated = await updateBgpSession(storedSession.id, switchPayload);

    expect(client.PUT).toHaveBeenCalledTimes(1);
    expect(client.PUT).toHaveBeenCalledWith(
      "/api/v1/inventory/bgp-sessions/{id}",
      {
        params: { path: { id: storedSession.id } },
        body: switchPayload,
      },
    );
    expect(updated).toEqual(storedSession);
  });

  it("returns the updated session so the section can reread the stored mode", async () => {
    client.PUT.mockResolvedValue({
      data: {
        ...storedSession,
        mode: "static",
        remote_ip_id: "55555555-5555-4555-8555-555555555555",
        remote_prefix_id: null,
      },
    });

    const updated = await updateBgpSession(storedSession.id, {
      ...switchPayload,
      mode: "static",
      remote_ip_id: "55555555-5555-4555-8555-555555555555",
      remote_prefix_id: null,
    });

    expect(updated.mode).toBe("static");
    expect(updated.remote_prefix_id).toBeNull();
  });
});
