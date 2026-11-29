import { screen, waitFor } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import { beforeEach, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import { buildPermissions, PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import { ApiError } from "@/shared/api/client";
import type { CurrentUser } from "@/features/auth/api";
import ConnectionConfigDetail from "./ConnectionConfigDetail";
import type { ConnConfRecord } from "./api";
import type * as ConfigApi from "./api";

const api = vi.hoisted(() => ({ listRecords: vi.fn(), getRecord: vi.fn(), deleteRecord: vi.fn(), revealRecordCredentials: vi.fn() }));
vi.mock("./api", async original => ({
  ...await original<typeof ConfigApi>(),
  listRecords: api.listRecords,
  getRecord: api.getRecord,
  deleteRecord: api.deleteRecord,
  revealRecordCredentials: api.revealRecordCredentials,
}));

const fixture: ConnConfRecord = {
  id: "cc-0000-0000-0000-000000000002",
  name: "Windows RDP",
  description: "Domain workstations",
  protocol: "rdp",
  enabled: true,
  created_at: "2026-10-05T00:00:00Z",
  updated_at: "2026-10-05T00:00:00Z",
  custom_field_data: {},
  params: { host: "{{primary_ip4}}" },
};

/** A principal that may read the config surface and nothing else. */
const CONFIG_READER: CurrentUser = {
  id: "config-reader",
  username: "reader",
  email: "reader@example.test",
  roles: ["viewer"],
  capabilities: [{ action: "READ", resourceType: "CONFIG_CONTEXT" }],
};

function renderDetail(id: string, permissions: PermissionsValue = buildPermissions(CONFIG_READER)) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
  render(<QueryClientProvider client={client}>
    <PermissionsContext.Provider value={permissions}>
      <MemoryRouter initialEntries={[`/connections/config/${id}`]}><Routes>
        <Route path="/connections/config/:id" element={<ConnectionConfigDetail />} />
      </Routes></MemoryRouter>
    </PermissionsContext.Provider>
  </QueryClientProvider>);
}

beforeEach(async () => {
  await i18n.changeLanguage("en");
  vi.clearAllMocks();
  api.getRecord.mockResolvedValue(fixture);
});

it("reads the addressed profile with one bounded call and never the list", async () => {
  // The row could be anywhere in the list; the route id is the only input.
  renderDetail(fixture.id);
  expect(await screen.findByRole("heading", { name: "Windows RDP" })).toBeInTheDocument();
  expect(api.getRecord).toHaveBeenCalledWith(fixture.id);
  expect(api.getRecord).toHaveBeenCalledTimes(1);
  expect(api.listRecords).not.toHaveBeenCalled();
  // The description lives in the page-info popover, so its accessible name is
  // the exact profile description.
  expect(screen.getByRole("button", { name: "Domain workstations" })).toBeInTheDocument();
});

it("resolves only the records this profile names, still without the list", async () => {
  const baseId = "cc-0000-0000-0000-000000000001";
  const hopId = "cc-0000-0000-0000-000000000003";
  api.getRecord.mockImplementation((recordId: string) => Promise.resolve(recordId === fixture.id
    ? { ...fixture, protocol: "ssh", base_record_id: baseId, params: { jump: [{ connconf_record_id: hopId }] } }
    : { ...fixture, id: recordId, name: recordId === baseId ? "Linux base" : "Bastion hop" }));
  renderDetail(fixture.id);
  expect(await screen.findByRole("link", { name: "Linux base" })).toHaveAttribute("href", `/connections/config/${baseId}`);
  expect(await screen.findByRole("link", { name: "Bastion hop" })).toHaveAttribute("href", `/connections/config/${hopId}`);
  expect(api.getRecord.mock.calls.map(([recordId]) => recordId).sort()).toEqual([fixture.id, baseId, hopId].sort());
  expect(api.listRecords).not.toHaveBeenCalled();
});

it("keeps a denied profile generic instead of opening another record", async () => {
  api.getRecord.mockRejectedValue(new ApiError({ status: 403, message: "private backend detail" }));
  renderDetail(fixture.id);
  expect(await screen.findByText(i18n.t("connectionConfig.loadFailed"))).toBeInTheDocument();
  expect(screen.queryByText("private backend detail")).toBeNull();
  expect(screen.queryByRole("heading", { name: "Windows RDP" })).toBeNull();
  expect(screen.queryByText("Assignments for " + fixture.id)).toBeNull();
  expect(screen.queryByRole("link", { name: "Edit" })).toBeNull();
  expect(api.listRecords).not.toHaveBeenCalled();
});

it("treats a deleted profile as that record's own not-found state", async () => {
  api.getRecord.mockRejectedValue(new ApiError({ status: 404, message: "connconf_record not found" }));
  renderDetail(fixture.id);
  await screen.findByText(i18n.t("connectionConfig.notFound"));
  expect(screen.queryByRole("heading", { name: "Windows RDP" })).toBeNull();
  expect(screen.getAllByRole("heading", { level: 1 })).toHaveLength(1);
  expect(screen.getByRole("link", { name: i18n.t("connectionConfig.backToList") })).toHaveAttribute("href", "/connections/config");
});

it("reports a non-404 failure with a retry and keeps the page navigable", async () => {
  api.getRecord.mockRejectedValue(new ApiError({ status: 500, message: "local fixture unavailable" }));
  renderDetail(fixture.id);
  expect(await screen.findByRole("button", { name: i18n.t("retry") })).toBeInTheDocument();
  expect(screen.queryByText("local fixture unavailable")).toBeNull();
  expect(screen.getAllByRole("heading", { level: 1 })).toHaveLength(1);
});

it("shows no mutation or credential action to a config-context reader", async () => {
  renderDetail(fixture.id);
  await screen.findByRole("heading", { name: "Windows RDP" });
  expect(screen.queryByRole("link", { name: "Edit" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Delete" })).toBeNull();
  expect(screen.queryByRole("button", { name: /^Actions:/ })).toBeNull();
  await waitFor(() => expect(api.getRecord).toHaveBeenCalledWith(fixture.id));
  expect(api.listRecords).not.toHaveBeenCalled();
  expect(api.deleteRecord).not.toHaveBeenCalled();
  expect(api.revealRecordCredentials).not.toHaveBeenCalled();
});

it("offers the existing edit action only when the principal may update", async () => {
  renderDetail(fixture.id, buildPermissions({
    ...CONFIG_READER,
    capabilities: [{ action: "READ", resourceType: "CONFIG_CONTEXT" }, { action: "UPDATE", resourceType: "CONFIG_CONTEXT" }],
  }));
  await screen.findByRole("heading", { name: "Windows RDP" });
  expect(screen.getByRole("link", { name: "Edit" })).toHaveAttribute("href", `/connections/config/${fixture.id}/edit`);
  expect(screen.queryByRole("button", { name: "Delete" })).toBeNull();
});
