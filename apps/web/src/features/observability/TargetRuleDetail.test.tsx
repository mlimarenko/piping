import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import { AllPermissions } from "@/test/permissions";
import type * as Api from "./api";
import type * as InventoryApi from "@/features/inventory/api";
import TargetRuleDetail from "./TargetRuleDetail";

const api = vi.hoisted(() => ({
  getTargetRule: vi.fn(),
  listAllProfiles: vi.fn(),
  getMonitoringCoverage: vi.fn(),
  deleteTargetRule: vi.fn(),
}));
vi.mock("./api", async (original) => ({ ...(await original<typeof Api>()), ...api }));

const inventory = vi.hoisted(() => ({ getResource: vi.fn() }));
vi.mock("@/features/inventory/api", async (original) => ({
  ...(await original<typeof InventoryApi>()),
  ...inventory,
}));
vi.mock("@/shared/lib/notifications", () => ({ notify: vi.fn() }));

const RULE_ID = "11111111-1111-4111-8111-111111111111";
const PROFILE_ID = "22222222-2222-4222-8222-222222222222";
const TAG_ID = "33333333-3333-4333-8333-333333333333";

const rule: Api.TargetRule = {
  id: RULE_ID,
  canonical_match: { tag_ids: [TAG_ID], kind: ["device"] },
  enabled: true,
  profile_ids: [PROFILE_ID],
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
};

const coverage: Api.MonitoringCoverageResponse = {
  hosts: [],
  totals: { hosts_total: 0, covered: 0, no_scrape: 0, duplicate: 0, filtered: 0 },
  assignments: [
    {
      assignment_id: "77777777-7777-4777-8777-777777777777",
      name: "Baseline",
      profile_slug: "baseline",
      scope_type: "rule",
      scope_id: RULE_ID,
      matched_hosts: 3,
      targets: 6,
      duplicates: 0,
    },
  ],
  duplicates: [],
  total: 0,
  limit: 1,
  offset: 0,
};

function mount(permissions?: PermissionsValue) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  const tree = (
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[`/observability/rules/${RULE_ID}`]}>
        <Routes>
          <Route path="/observability/rules/:id" element={<TargetRuleDetail />} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  );
  render(
    permissions ? (
      <PermissionsContext.Provider value={permissions}>{tree}</PermissionsContext.Provider>
    ) : (
      <AllPermissions>{tree}</AllPermissions>
    ),
  );
}

const readOnly: PermissionsValue = {
  roles: [],
  isAdmin: false,
  can: (action) => action === "READ",
  canAny: () => false,
  hasRole: () => false,
  userId: null,
  scopeKey: "test:read-only",
};

beforeEach(async () => {
  await i18n.changeLanguage("en");
  vi.clearAllMocks();
  api.getTargetRule.mockResolvedValue(rule);
  api.listAllProfiles.mockResolvedValue([
    {
      id: PROFILE_ID,
      name: "Baseline",
      slug: "baseline",
      enabled: true,
      item_count: 1,
      assignment_count: 0,
      items: [],
      created_at: "2026-01-01T00:00:00Z",
      updated_at: "2026-01-01T00:00:00Z",
    },
  ]);
  api.getMonitoringCoverage.mockResolvedValue(coverage);
  api.deleteTargetRule.mockResolvedValue(undefined);
  inventory.getResource.mockResolvedValue({ id: TAG_ID, name: "docker" });
});

describe("target rule detail", () => {
  it("shows canonical chips with real names, the profile and rule coverage", async () => {
    mount();
    expect(await screen.findByText("Rule 11111111")).toBeVisible();
    expect(await screen.findByText("docker")).toBeVisible();
    expect(screen.getByText("Device")).toBeVisible();
    expect(screen.getByText("Baseline")).toBeVisible();
    expect(await screen.findByText("3 hosts · 6 targets")).toBeVisible();
    expect(screen.getByText(RULE_ID)).toBeVisible();
  });

  it("omits edit and delete without UPDATE and DELETE MONITORING", async () => {
    mount(readOnly);
    expect(await screen.findByText("Rule 11111111")).toBeVisible();
    expect(screen.queryByRole("link", { name: "Edit" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Delete" })).not.toBeInTheDocument();
  });

  it("deletes through the rule endpoint after the shared confirmation", async () => {
    mount();
    const edit = await screen.findByRole("link", { name: "Edit" });
    expect(edit).toHaveAttribute("href", `/observability/rules/${RULE_ID}/edit`);

    fireEvent.click(screen.getByRole("button", { name: "Delete" }));
    const dialog = await screen.findByRole("alertdialog");
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(api.deleteTargetRule).toHaveBeenCalledWith(RULE_ID));
  });
});
