import { beforeEach, describe, expect, it, vi } from "vitest";

const apiMocks = vi.hoisted(() => ({
  DELETE: vi.fn(),
  GET: vi.fn(),
  POST: vi.fn(),
  PUT: vi.fn(),
}));

vi.mock("@/shared/api/client", () => ({
  apiClient: apiMocks,
  unwrap: (result: { data?: unknown; error?: unknown }) => {
    if (result.error) {
      if (result.error instanceof Error) throw result.error;
      throw new Error(typeof result.error === "string" ? result.error : "API mock error");
    }
    return result.data;
  },
}));

import { buildConnectionTableParams, getConnectionLaunchOptions, listActiveSessions, listConnectionTargetPage, listConnectionTargets, openSession } from "./api";
import { saveSessionViewSettings } from "./sessionViewPreferences";
import type { OpenSessionRequest } from "@/shared/api/types";
import { launchConnectionAccount, presentLaunchAccounts } from "./components/connections/launchPresentation";

beforeEach(() => {
  Object.values(apiMocks).forEach((mock) => mock.mockReset());
  window.localStorage.clear();
});

it("preserves distinct SSH selectors and personal choices sharing an effective default username", async () => {
  const accounts = [
    { entry_id: "config:connconf:ssh:0", kind: "shared", label: "SSH :22", is_default: false },
    { entry_id: "config:connconf:ssh:1", kind: "shared", label: "SSH :2222", is_default: false },
    { entry_id: "user:connconf:ssh:0:00000000-0000-7000-8000-000000000001", kind: "personal", label: "Saved SSH", is_default: true },
  ].map((account) => ({ ...account, source: {}, username: "operator", requires_input: false, username_only: false }));
  apiMocks.GET.mockResolvedValueOnce({ data: { host_id: "host", protocols: [{ protocol: "ssh", render: "buttons", accounts }] } });
  const options = await getConnectionLaunchOptions("host");
  const choices = presentLaunchAccounts(options.protocols[0]!);
  expect(choices.map((choice) => choice.entryId)).toEqual(accounts.map((account) => account.entry_id));
  const connect = vi.fn();
  const host = { id: "host", name: "target" } as Parameters<typeof launchConnectionAccount>[0];
  for (const choice of choices) await launchConnectionAccount(host, "ssh", choice, connect);
  expect(connect.mock.calls.map((call) => call[2])).toEqual(accounts.map((account) => account.entry_id));
});

it("validates username-only readiness at the API boundary", async () => {
  const account = { entry_id: "config:connconf:ssh:0", kind: "shared", label: "SSH", source: {}, is_default: false, requires_input: true, username_only: true };
  const response = (value: unknown) => ({ data: { host_id: "host", protocols: [{ protocol: "ssh", render: "buttons", accounts: [value] }] } });
  apiMocks.GET.mockResolvedValueOnce(response(account));
  const options = await getConnectionLaunchOptions("host");
  expect(options.protocols[0]?.accounts[0]).toMatchObject({ entryId: account.entry_id, usernameOnly: true, requiresInput: true });
  apiMocks.GET.mockResolvedValueOnce(response({ ...account, kind: "personal", entry_id: "user:connconf:ssh:0:personal" }));
  const personal = await getConnectionLaunchOptions("host");
  expect(personal.protocols[0]?.accounts[0]).toMatchObject({ kind: "personal", usernameOnly: true, requiresInput: true });
  for (const invalid of [{ ...account, username_only: "true" }, { ...account, requires_input: false }, { ...account, kind: "unknown" }]) {
    apiMocks.GET.mockResolvedValueOnce(response(invalid));
    await expect(getConnectionLaunchOptions("host")).rejects.toThrow("Invalid connection launch readiness");
  }
  apiMocks.GET.mockResolvedValueOnce({ data: { host_id: "host", protocols: [{ protocol: "rdp", render: "buttons", accounts: [account] }] } });
  await expect(getConnectionLaunchOptions("host")).rejects.toThrow("Invalid connection launch readiness");
});

describe("buildConnectionTableParams", () => {
  it("distinguishes an empty group order from an omitted order", () => {
    expect(buildConnectionTableParams({ limit: 10, offset: 0, groupOrder: [] })).toEqual({ limit: 10, offset: 0, group_order: "" });
    expect(buildConnectionTableParams({ limit: 10, offset: 0 })).toEqual({ limit: 10, offset: 0 });
    expect(buildConnectionTableParams({ limit: 10, offset: 0, groupOrder: ["site", "role"] })).toEqual({ limit: 10, offset: 0, group_order: "site,role" });
  });

  it("serializes ordered keys and preserves an explicit empty override", () => {
    const ordering = [{ field: "role", direction: "desc" as const, category_value_ids: ["00000000-0000-0000-0000-000000000001"] }, { field: "name", direction: "asc" as const }];
    expect(buildConnectionTableParams({ limit: 10, offset: 0, ordering })).toEqual({ limit: 10, offset: 0, ordering: JSON.stringify(ordering) });
    expect(buildConnectionTableParams({ limit: 10, offset: 0, ordering: [] })).toEqual({ limit: 10, offset: 0, ordering: "[]" });
  });

  it("forwards search, ordering, and comma-joined FK filters", () => {
    expect(
      buildConnectionTableParams({
        limit: 1000,
        offset: 0,
        search: "  cashier  ",
        ordering: [{ field: "platform", direction: "asc" }],
        filters: {
          region_id: ["region-1"],
          tenant_id: ["tenant-1", "tenant-2"],
          platform_id: [],
        },
      }),
    ).toEqual({
      limit: 1000,
      offset: 0,
      search: "cashier",
      ordering: JSON.stringify([{ field: "platform", direction: "asc" }]),
      region_id: "region-1",
      tenant_id: "tenant-1,tenant-2",
    });
  });
});

describe("listConnectionTargets", () => {
  it("validates related match objects without changing the target identity", async () => {
    const hit = { object: { object_type: "dcim.device", object_id: "device" }, path: [], connection_target_id: "target", matches: [{ field: "site.cf_code", label_key: "code", value: "123", match_kind: "whole_field", source: "custom_field", related_object: { object_type: "dcim.site", object_id: "site", label: "West" } }] };
    const malformed = { ...hit, matches: [{ ...hit.matches[0], related_object: { object_type: "dcim.site", object_id: 123 } }] };
    apiMocks.GET.mockResolvedValue({ data: { items: [{ id: "target", name: "a", target_kind: "device", search_hit: hit }, { id: "b", name: "b", target_kind: "device", search_hit: malformed }], total: 2, limit: 25, offset: 0 } });
    const page = await listConnectionTargetPage({ limit: 25, offset: 0 });
    expect(page.items[0]?.searchHit).toEqual(hit);
    expect(page.items[1]?.searchHit).toBeUndefined();
  });
  it("maps validated search enrichment and rejects malformed hits", async () => {
    const hit = { object: { object_type: "dcim.device", object_id: "d", label: "device" }, path: [], matches: [{ field: "serial", label_key: "serial", value: "abc", match_kind: "whole_field", source: "builtin" }], connection_target_id: "a" };
    apiMocks.GET.mockResolvedValue({ data: { items: [{ id: "a", name: "a", target_kind: "device", search_hit: hit }, { id: "b", name: "b", target_kind: "device", search_hit: { ...hit, matches: [{}] } }], total: 2, limit: 25, offset: 0 } });
    const page = await listConnectionTargetPage({ limit: 25, offset: 0, search: "abc" });
    expect(page.items[0]?.searchHit).toEqual(hit);
    expect(page.items[1]?.searchHit).toBeUndefined();
  });
  it("accepts omitted optional hit fields and leaves unsearched targets unchanged", async () => {
    const hit = { object: { object_type: "dcim.device", object_id: "d" }, path: [{ object_type: "dcim.site", object_id: "s" }], matches: [{ field: "temperature", label_key: "temperature", value: 42, match_kind: "prefix", source: "monitoring" }] };
    apiMocks.GET.mockResolvedValue({ data: { items: [{ id: "a", name: "a", target_kind: "device", search_hit: hit }, { id: "b", name: "b", target_kind: "device" }], total: 2, limit: 25, offset: 0 } });
    const page = await listConnectionTargetPage({ limit: 25, offset: 0 });
    expect(page.items[0]?.searchHit).toEqual(hit);
    expect(page.items[1]).not.toHaveProperty("searchHit");
  });
  it("uses the same exact facet and ordering contract for a page and all matching targets", async () => {
    apiMocks.GET.mockResolvedValue({ data: { items: [], total: 0, limit: 25, offset: 25 } });
    const facets = { hostName: ["Router, west"], ipFamily: ["ipv4"], addressBinding: ["unbound"], cluster: ["Cluster 2"] };
    const ordering = [{ field: "name", direction: "asc" as const }];
    const controller = new AbortController();
    await listConnectionTargetPage({ limit: 25, offset: 25, facets, ordering }, controller.signal);
    await listConnectionTargets({ facets, ordering }, controller.signal);
    const pageQuery = apiMocks.GET.mock.calls[0]?.[1].params.query;
    const bulkQuery = apiMocks.GET.mock.calls[1]?.[1].params.query;
    expect(pageQuery).toMatchObject({ limit: 25, offset: 25, facets: JSON.stringify(facets), ordering: JSON.stringify(ordering) });
    expect(bulkQuery).toMatchObject({ offset: 0, facets: pageQuery.facets, ordering: pageQuery.ordering });
    expect(apiMocks.GET.mock.calls[0]?.[1].signal).toBe(controller.signal);
  });

  it("sends search plus all standardized FK filters to the targets endpoint", async () => {
    apiMocks.GET.mockResolvedValue({
      data: {
        items: [],
        total: 0,
        limit: 1000,
        offset: 0,
      },
    });

    await listConnectionTargets({
      search: "ares",
      ordering: [{ field: "deviceType", direction: "desc" }],
      filters: {
        status: ["active"],
        target_kind: ["device"],
        region_id: ["region-1"],
        site_id: ["site-1"],
        tenant_id: ["tenant-1"],
        role_id: ["role-1"],
        platform_id: ["platform-1"],
        device_type_id: ["dtype-1"],
      },
    });

    expect(apiMocks.GET).toHaveBeenCalledWith("/api/v1/connections/targets", {
      params: {
        query: {
          limit: 50_000,
          offset: 0,
          search: "ares",
          ordering: JSON.stringify([{ field: "deviceType", direction: "desc" }]),
          status: "active",
          target_kind: "device",
          region_id: "region-1",
          site_id: "site-1",
          tenant_id: "tenant-1",
          role_id: "role-1",
          platform_id: "platform-1",
          device_type_id: "dtype-1",
        },
      },
    });
  });
});

describe("listConnectionTargetPage", () => {
  it("uses only the safe role icon projection and rejects active image formats", async () => {
    apiMocks.GET.mockResolvedValue({ data: {
      items: [
        { id: "host-1", name: "Host 1", target_kind: "device", role_icon: { name: "router", data_url: "data:image/png;base64,YQ==" } },
        { id: "host-2", name: "Host 2", target_kind: "device", role_icon: { name: "unknown-icon", data_url: "data:image/svg+xml;base64,YQ==" } },
        { id: "host-3", name: "Host 3", target_kind: "device", role_icon: null },
      ], total: 3, limit: 10, offset: 0,
    } });
    const page = await listConnectionTargetPage({ limit: 10, offset: 0 });
    expect(page.items[0]).toMatchObject({ roleIconName: "router", roleIconDataUrl: "data:image/png;base64,YQ==" });
    expect(page.items[1]?.roleIconName).toBeUndefined();
    expect(page.items[1]?.roleIconDataUrl).toBeUndefined();
    expect(page.items[2]?.roleIconName).toBeUndefined();
  });

  it("sends the requested page and search and maps the envelope", async () => {
    apiMocks.GET.mockResolvedValue({
      data: {
        items: [{
          id: "11111111-1111-1111-1111-111111111111",
          name: "edge-250",
          target_kind: "device",
          address: "10.0.0.250",
          address_bound: true,
        }],
        total: 120,
        limit: 50,
        offset: 100,
      },
    });

    const result = await listConnectionTargetPage({ limit: 50, offset: 100, search: "edge" });

    expect(apiMocks.GET).toHaveBeenCalledWith("/api/v1/connections/targets", {
      params: { query: { limit: 50, offset: 100, search: "edge" } },
    });
    expect(result.total).toBe(120);
    expect(result.items[0]).toMatchObject({
      id: "11111111-1111-1111-1111-111111111111",
      name: "edge-250",
      primaryIp: "10.0.0.250",
      addressBound: true,
    });
  });
});

describe("listActiveSessions presence", () => {
  it("normalizes untrusted presence and rejects malformed observe capabilities", async () => {
    apiMocks.GET.mockResolvedValue({ data: {
      items: [{ id: "session-1", user_id: "user-1", target_id: "target-1", protocol: "ssh", status: "active", started_at: "now", last_activity: "now", presence: { state: "unexpected", observer_count: -1, operator_attached: "yes" }, observe: { allowed: true, transport: "unexpected" } }],
      total: 1, limit: 10, offset: 0,
    } });
    const result = await listActiveSessions();
    expect(result.items[0]?.presence).toMatchObject({ state: "unknown", observer_count: null, operator_attached: null });
    expect(result.items[0]?.observe).toBeNull();
  });
});

describe("openSession transient credentials", () => {
  it.each(["ssh", "rdp", "vnc"] as const)("does not send local window geometry in the %s session DTO", async protocol => {
    apiMocks.POST.mockResolvedValue({
      data: {
        session: { id: "session-geometry", target_id: "target-geometry", protocol, status: "active" },
        proxy: { connection_id: "session-geometry", websocket_url: "wss://example.test/session" },
      },
    });

    await openSession({ hostId: "target-geometry", protocol });

    expect(apiMocks.POST).toHaveBeenCalledWith("/api/v1/connections/sessions", {
      body: { target_id: "target-geometry", protocol },
    });
  });

  it("sends an inline VNC password without saving credentials or copying them into session metadata", async () => {
    const password = crypto.randomUUID().replaceAll("-", "").slice(0, 8);
    const input: OpenSessionRequest = {
      hostId: "target-1",
      protocol: "vnc",
      credentials: { password },
    };
    let sent: { target_id: string; protocol: string; params?: { credentials?: Record<string, string> }; metadata?: unknown } | undefined;
    apiMocks.POST.mockImplementation((_path: string, init: { body: unknown }) => {
      sent = JSON.parse(JSON.stringify(init.body));
      return Promise.resolve({
        data: {
          session: { id: "session-1", target_id: input.hostId, protocol: "vnc", status: "active" },
          proxy: { connection_id: "session-1", websocket_url: "wss://example.test/vnc/session-1" },
        },
      });
    });

    const result = await openSession(input);

    expect(apiMocks.POST).toHaveBeenCalledTimes(1);
    expect(apiMocks.POST.mock.calls[0]?.[0]).toBe("/api/v1/connections/sessions");
    expect(sent?.params?.credentials?.password === password).toBe(true);
    expect(Boolean(sent?.params?.credentials?.password)).toBe(true);
    expect(sent?.target_id).toBe(input.hostId);
    expect(sent?.protocol).toBe("vnc");
    expect(sent?.metadata).toBeUndefined();
    expect(JSON.stringify(result.session).includes(password)).toBe(false);
    expect(apiMocks.PUT).not.toHaveBeenCalled();
  });

  it("adds a saved VNC quality preset to launch params without touching credentials", async () => {
    saveSessionViewSettings("target-quality", "vnc", { quality: "data_saver" });
    let sent: { params?: { options?: Record<string, unknown> } } | undefined;
    apiMocks.POST.mockImplementation((_path: string, init: { body: unknown }) => {
      sent = JSON.parse(JSON.stringify(init.body));
      return Promise.resolve({
        data: {
          session: { id: "session-2", target_id: "target-quality", protocol: "vnc", status: "active" },
          proxy: { connection_id: "session-2", websocket_url: "wss://example.test/vnc/session-2" },
        },
      });
    });

    await openSession({ hostId: "target-quality", protocol: "vnc" });

    expect(sent?.params?.options).toEqual({ color_depth: 8, force_lossless: false });
  });

  it("keeps the connection defaults when only the display mode is overridden", async () => {
    saveSessionViewSettings("target-display", "vnc", { displayMode: "actual" });
    let sent: { params?: unknown } | undefined;
    apiMocks.POST.mockImplementation((_path: string, init: { body: unknown }) => {
      sent = JSON.parse(JSON.stringify(init.body));
      return Promise.resolve({
        data: {
          session: { id: "session-3", target_id: "target-display", protocol: "vnc", status: "active" },
          proxy: { connection_id: "session-3", websocket_url: "wss://example.test/vnc/session-3" },
        },
      });
    });

    await openSession({ hostId: "target-display", protocol: "vnc" });

    expect(sent?.params).toBeUndefined();
  });
});
