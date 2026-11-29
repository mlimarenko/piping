import { fireEvent, screen, waitFor } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import { AllPermissions } from "@/test/permissions";
import type * as Api from "./api";
import TargetRulesScreen from "./TargetRulesScreen";

vi.mock("@/shared/hooks/useTablePageSize", () => ({
  useTablePageSize: () => ({ value: 25, setValue: vi.fn(), isLoading: false }),
}));

const api = vi.hoisted(() => ({
  listTargetRules: vi.fn(),
  listAllProfiles: vi.fn(),
  getMonitoringCoverage: vi.fn(),
}));
vi.mock("./api", async (original) => ({ ...(await original<typeof Api>()), ...api }));

const RULE_ID = "11111111-1111-4111-8111-111111111111";
const PROFILE_ID = "22222222-2222-4222-8222-222222222222";
const TAG_ID = "33333333-3333-4333-8333-333333333333";

const rule: Api.TargetRule = {
  id: RULE_ID,
  canonical_match: { kind: ["device"], tag_ids: [TAG_ID] },
  enabled: true,
  profile_ids: [PROFILE_ID],
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
};

const profile: Api.MonitoringProfile = {
  id: PROFILE_ID,
  name: "Baseline",
  slug: "baseline",
  enabled: true,
  item_count: 1,
  assignment_count: 0,
  items: [],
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
      <MemoryRouter>
        <TargetRulesScreen />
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
  api.listTargetRules.mockResolvedValue({ items: [rule], total: 60, limit: 25, offset: 0 });
  api.listAllProfiles.mockResolvedValue([profile]);
  api.getMonitoringCoverage.mockResolvedValue(coverage);
});

describe("target rule list", () => {
  it("requests the exact server page and renders the server total", async () => {
    api.listTargetRules.mockImplementation(({ offset }: { offset: number }) =>
      Promise.resolve({ items: [rule], total: 60, limit: 25, offset }),
    );
    mount();
    expect(await screen.findByText("Rule 11111111")).toBeVisible();
    expect(api.listTargetRules.mock.calls[0]?.[0]).toEqual({ limit: 25, offset: 0 });
    expect(screen.getByText("1–25 of 60")).toBeVisible();
    expect(screen.getByText("Baseline")).toBeVisible();

    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    await waitFor(() =>
      expect(api.listTargetRules).toHaveBeenLastCalledWith({ limit: 25, offset: 25 }),
    );
    expect(await screen.findByText("26–50 of 60")).toBeVisible();
  });

  it("derives rule coverage from one fleet coverage read", async () => {
    mount();
    expect(await screen.findByText("3 hosts · 6 targets")).toBeVisible();
    expect(api.getMonitoringCoverage).toHaveBeenCalledTimes(1);
    expect(api.getMonitoringCoverage).toHaveBeenCalledWith({ limit: 1 });
  });

  it("requests the last valid page when a deletion shrinks an uncached page", async () => {
    let first = true;
    api.listTargetRules.mockImplementation(({ offset }: { offset: number }) => {
      if (offset === 25) {
        return Promise.resolve({ items: [], total: 25, limit: 25, offset: 25 });
      }
      const total = first ? 26 : 25;
      first = false;
      return Promise.resolve({ items: [rule], total, limit: 25, offset: 0 });
    });
    mount();
    await screen.findByText("1–25 of 26");
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    await waitFor(() => expect(api.listTargetRules).toHaveBeenLastCalledWith({ limit: 25, offset: 0 }));
    expect(await screen.findByText("1–25 of 25")).toBeVisible();
    expect(screen.queryByText("No target rules yet.")).toBeNull();
  });

  it("hides the create action without CREATE MONITORING", async () => {
    mount(readOnly);
    expect(await screen.findByText("Rule 11111111")).toBeVisible();
    expect(screen.queryByRole("link", { name: /New target rule/ })).not.toBeInTheDocument();
  });
});
