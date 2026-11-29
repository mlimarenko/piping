import { screen, waitFor } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { Link, MemoryRouter, Route, Routes } from "react-router";
import { beforeEach, expect, it, vi } from "vitest";
import "@/shared/i18n";
import type { Resource } from "@/shared/api/types";
import { AllPermissions } from "@/test/permissions";
import ProfileDetail from "./ProfileDetail";
import ProfileAssignmentDetail from "./ProfileAssignmentDetail";
import type * as Api from "./api";

const api = vi.hoisted(() => ({
  getProfile: vi.fn(),
  listAllProfileAssignments: vi.fn(),
  listAllResources: vi.fn(),
}));
const relations = vi.hoisted(() => ({
  requests: [] as Array<{ entity: string; id: string }>,
  enabled: false,
  resources: new Map<string, Resource>(),
}));
vi.mock("./api", async original => ({
  ...await original<typeof Api>(),
  getProfile: api.getProfile,
  listAllProfileAssignments: api.listAllProfileAssignments,
}));
vi.mock("@/features/inventory/api", () => ({ listAllResources: api.listAllResources }));
vi.mock("@/features/inventory/relationLabels", () => ({
  inventoryRelationKey: (entity: string, id: string) => `${entity}:${id}`,
  useInventoryRelations: (refs: Array<{ entity: string; id: string }>, enabled: boolean) => {
    relations.requests = refs;
    relations.enabled = enabled;
    return relations.resources;
  },
}));
vi.mock("@/features/connections/api", () => ({
  CONNECTION_TARGETS_QUERY_KEY: ["connections", "targets"],
  listConnectionTargets: () => Promise.resolve({ items: [] }),
}));

const now = "2026-01-01T00:00:00Z";
const ipAddress = (id: string, address: string, vrf: string): Resource => ({
  id,
  name: address,
  type: "ip_address",
  dnsName: "db.example",
  primaryIp: address,
  site: "ams",
  vrf,
  vrfName: vrf,
});
const assignment = (id: string, scope_type: string, scope_id: string): Api.ProfileAssignment => ({
  id,
  profile_id: "profile-1",
  profile_name: "Node exporter",
  profile_slug: "node",
  scope_type,
  scope_id,
  enabled: true,
  weight: 0,
  mode: "include",
  priority: 0,
  target: null,
  created_at: now,
  updated_at: now,
});

beforeEach(() => {
  relations.requests = [];
  relations.enabled = false;
  relations.resources = new Map();
  api.getProfile.mockResolvedValue({ id: "profile-1", name: "Node exporter", slug: "node", enabled: true, items: [], item_count: 0, assignment_count: 1, created_at: now, updated_at: now });
  api.listAllResources.mockImplementation((entity: string) => Promise.resolve(entity === "Sites" ? [{ id: "site-1", name: "Site One", type: "site" }] : []));
});

function renderAt(path: string, route: string, element: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(<QueryClientProvider client={client}><AllPermissions><MemoryRouter initialEntries={[path]}><Routes>
    <Route path={route} element={element} />
    <Route path="/observability" element={<Link to="/observability">Return to observability</Link>} />
  </Routes></MemoryRouter></AllPermissions></QueryClientProvider>);
  return client;
}

it("labels readable referenced IPs on the profile assignment list without loading the IP catalogue", async () => {
  relations.resources.set("IP Addresses:ip-blue", ipAddress("ip-blue", "192.0.2.10/24", "vrf-blue"));
  api.listAllProfileAssignments.mockResolvedValue([
    assignment("assignment-ip", "ip_address", "ip-blue"),
    assignment("assignment-ip-copy", "ip_address", "ip-blue"),
    assignment("assignment-site", "site", "site-1"),
  ]);
  renderAt("/observability/profiles/profile-1", "/observability/profiles/:id", <ProfileDetail />);

  const ipLinks = await screen.findAllByRole("link", { name: /192\.0\.2\.10\/24/ });
  expect(ipLinks).toHaveLength(2);
  expect(ipLinks[0]).toHaveTextContent("db.example");
  expect(ipLinks[0]).toHaveTextContent("vrf-blue");
  expect(ipLinks[0]).toHaveTextContent(/enabled/i);
  // Two rows referencing the same IP ask for one detail read.
  await waitFor(() => expect(relations.requests).toEqual([{ entity: "IP Addresses", id: "ip-blue" }]));
  expect(relations.enabled).toBe(true);
  // The dictionary-backed site row keeps its existing label.
  expect(await screen.findByRole("link", { name: /Site One/ })).toHaveTextContent("Site One");
  expect(api.listAllResources.mock.calls.map(([entity]) => entity)).not.toContain("IP Addresses");
});

it("labels the referenced IP on assignment detail from the same bounded read", async () => {
  relations.resources.set("IP Addresses:ip-blue", ipAddress("ip-blue", "192.0.2.10/24", "vrf-blue"));
  api.listAllProfileAssignments.mockResolvedValue([
    assignment("assignment-ip", "ip_address", "ip-blue"),
    assignment("assignment-other", "ip_address", "ip-other"),
  ]);
  renderAt("/observability/profile-assignments/assignment-ip", "/observability/profile-assignments/:id", <ProfileAssignmentDetail />);

  const label = await screen.findByText(/192\.0\.2\.10\/24/);
  expect(label).toHaveTextContent("vrf-blue");
  expect(relations.requests).toEqual([{ entity: "IP Addresses", id: "ip-blue" }]);
});

it("keeps the explicit unavailable fallback for a deleted IP reference on detail", async () => {
  api.listAllProfileAssignments.mockResolvedValue([assignment("assignment-gone", "ip_address", "ip-deleted")]);
  renderAt("/observability/profile-assignments/assignment-gone", "/observability/profile-assignments/:id", <ProfileAssignmentDetail />);

  expect(await screen.findByText("Name unavailable")).toBeVisible();
  expect(screen.queryByText(/ip-deleted/)).not.toBeInTheDocument();
  expect(relations.requests).toEqual([{ entity: "IP Addresses", id: "ip-deleted" }]);
});
