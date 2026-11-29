import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import { beforeEach, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { PermissionsContext, buildPermissions } from "@/shared/auth/permissionsContext";
import type { AccessAction, Capability, CurrentUser } from "@/features/auth/api";
import MonitoringSection from "./MonitoringSection";
import { collectorTargetsOf } from "./coverage";
import { targetRuleEditorHref } from "./observabilityRoutes";
import type * as Api from "./api";
import type * as InventoryApi from "@/features/inventory/api";
import type { MonitoringCoverageResponse, TargetRule } from "./api";

async function findRuleLink(id: string) {
  return waitFor(() => {
    const link = screen.getAllByRole("link").find(
      item => item.getAttribute("href") === targetRuleEditorHref(id),
    );
    if (!link) throw new Error(`Rule link ${id} not rendered`);
    return link;
  });
}

const api = vi.hoisted(() => ({
  getMonitoringCoverage: vi.fn(),
  listAllProfiles: vi.fn(),
  listAllTargetRules: vi.fn(),
  getTargetRule: vi.fn(),
  createProfileAssignment: vi.fn(),
  deleteProfileAssignment: vi.fn(),
}));
vi.mock("./api", async (original) => ({ ...(await original<typeof Api>()), ...api }));
const inventory = vi.hoisted(() => ({ getResource: vi.fn() }));
vi.mock("@/features/inventory/api", async (original) => ({
  ...(await original<typeof InventoryApi>()),
  getResource: inventory.getResource,
}));

const coverage: MonitoringCoverageResponse = {
  hosts: [
    {
      host_id: "host-1",
      host_name: "db-01",
      kind: "device",
      status: "active",
      state: "covered" as const,
      reason: null,
      scrapes: 1,
      targets: [
        {
          assignment_id: "assignment-1",
          assignment_name: "Node Exporter — Linux servers",
          exporter_slug: "node",
          assignment_scope_type: "role",
          assignment_scope_id: "role-1",
          job: "node",
          target: "10.0.0.10:9100",
          labels: { __scheme__: "http", __metrics_path__: "/metrics", piping_job: "node" },
        },
      ],
    },
    {
      host_id: "host-2",
      host_name: "router-01",
      kind: "device",
      status: "active",
      state: "no_scrape" as const,
      reason: "disabled_assignment" as const,
      scrapes: 0,
      targets: [],
    },
  ],
  totals: { hosts_total: 2, covered: 1, no_scrape: 1, duplicate: 0, filtered: 0 },
  assignments: [
    {
      assignment_id: "assignment-1",
      name: "Node Exporter — Linux servers",
      profile_slug: "node",
      scope_type: "role",
      scope_id: "role-1",
      matched_hosts: 1,
      targets: 1,
      duplicates: 0,
    },
  ],
  duplicates: [],
  total: 2,
  limit: 200,
  offset: 0,
};

const targetRule: TargetRule = {
  id: "rule-1",
  enabled: true,
  canonical_match: { kind: ["device"], status: ["active"] },
  profile_ids: ["profile-1"],
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
};

const ruleCoverage: MonitoringCoverageResponse = {
  ...coverage,
  hosts: [
    {
      host_id: "host-1",
      host_name: "db-01",
      kind: "device",
      status: "active",
      state: "covered",
      reason: null,
      scrapes: 1,
      targets: [
        {
          assignment_id: "child-1",
          assignment_name: "Linux baseline",
          exporter_slug: "node",
          assignment_scope_type: "rule",
          assignment_scope_id: "rule-1",
          job: "node",
          target: "10.0.0.10:9100",
          labels: {},
        },
      ],
    },
    {
      host_id: "host-2",
      host_name: "db-02",
      kind: "device",
      status: "active",
      state: "covered",
      reason: null,
      scrapes: 1,
      targets: [
        {
          assignment_id: "child-2",
          assignment_name: "Linux baseline",
          exporter_slug: "node",
          assignment_scope_type: "rule",
          assignment_scope_id: "rule-1",
          job: "node",
          target: "10.0.0.20:9100",
          labels: {},
        },
      ],
    },
  ],
  assignments: [
    {
      assignment_id: "child-1",
      name: "Linux baseline",
      profile_slug: "linux-baseline",
      scope_type: "rule",
      scope_id: "rule-1",
      matched_hosts: 1,
      targets: 1,
      duplicates: 0,
    },
    {
      assignment_id: "child-2",
      name: "Linux baseline",
      profile_slug: "linux-baseline",
      scope_type: "rule",
      scope_id: "rule-1",
      matched_hosts: 1,
      targets: 1,
      duplicates: 0,
    },
    {
      assignment_id: "child-9",
      name: "Unmatched",
      profile_slug: "unmatched",
      scope_type: "rule",
      scope_id: "rule-2",
      matched_hosts: 0,
      targets: 0,
      duplicates: 0,
    },
  ],
  totals: { hosts_total: 2, covered: 2, no_scrape: 0, duplicate: 0, filtered: 0 },
};

function mount(canWrite = true) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  const can = (action: string) =>
    action === "READ" ? true : canWrite && ["CREATE", "DELETE", "UPDATE"].includes(action);
  return render(
    <QueryClientProvider client={client}>
      <PermissionsContext.Provider
        value={{ roles: [], isAdmin: false, can, canAny: () => false, hasRole: () => false, userId: null, scopeKey: `test:monitoring-section:${canWrite}` }}
      >
        <MemoryRouter>
          <MonitoringSection subject={{ kind: "role", id: "role-1", label: "Linux servers" }} />
        </MemoryRouter>
      </PermissionsContext.Provider>
    </QueryClientProvider>,
  );
}

beforeEach(() => {
  vi.clearAllMocks();
  api.getMonitoringCoverage.mockResolvedValue(coverage);
  api.listAllTargetRules.mockResolvedValue([]);
  api.getTargetRule.mockResolvedValue(undefined);
  api.listAllProfiles.mockResolvedValue([
      {
        id: "exporter-1",
        name: "Node Exporter",
        slug: "node",
        exporter_type: "node",
        default_job: "node",
        default_scheme: "http",
        default_port: 9100,
        default_metrics_path: "/metrics",
        default_target_source: "primary_ip",
        labels: {},
        enabled: true,
      },
  ]);
  api.createProfileAssignment.mockResolvedValue({ id: "assignment-2" });
  api.deleteProfileAssignment.mockResolvedValue(undefined);
});

it("shows effective scrapes with the assignment that produced each target", async () => {
  mount();

  expect(await screen.findByText("db-01")).toBeVisible();
  expect(screen.getByText("node · 10.0.0.10:9100 · Node Exporter — Linux servers")).toBeVisible();
  expect(screen.getByText("router-01")).toBeVisible();
  expect(screen.getByText(/matching assignment is disabled/i)).toBeVisible();
});

it("shows the profile slug when an assignment has no name", async () => {
  api.getMonitoringCoverage.mockResolvedValue({
    ...coverage,
    assignments: [{ ...coverage.assignments[0], name: null, profile_slug: "linux-profile" }],
  });
  mount();

  expect(await screen.findByText("linux-profile")).toBeVisible();
});

it("states how many hosts the bounded page shows when the scope has more", async () => {
  api.getMonitoringCoverage.mockResolvedValue({ ...coverage, total: 250, limit: 200 });
  mount();

  expect(await screen.findByText("Showing 2 of 250 matching hosts.")).toBeVisible();
});

it("creates an assignment at the object scope from the exporter catalog", async () => {
  mount();

  fireEvent.click(await screen.findByRole("button", { name: /add scrape/i }));
  const dialog = await screen.findByRole("dialog");
  fireEvent.click(within(dialog).getByRole("combobox"));
  fireEvent.click(await screen.findByRole("option", { name: /node exporter/i }));
  fireEvent.click(within(dialog).getByRole("button", { name: /^add scrape$/i }));

  await waitFor(() => expect(api.createProfileAssignment).toHaveBeenCalledTimes(1));
  expect(api.createProfileAssignment).toHaveBeenCalledWith(
    expect.objectContaining({
      profile_id: "exporter-1",
      scope_type: "role",
      scope_id: "role-1",
      enabled: true,
    }),
  );
}, 15000);

it("removes an assignment after confirmation", async () => {
  mount();

  fireEvent.click(await screen.findByRole("button", { name: /^delete$/i }));
  const dialog = await screen.findByRole("alertdialog");
  fireEvent.click(within(dialog).getByRole("button", { name: /^delete$/i }));

  await waitFor(() => expect(api.deleteProfileAssignment).toHaveBeenCalledWith("assignment-1"));
});

it("offers an enabled profile beyond the first server page", async () => {
  api.listAllProfiles.mockResolvedValue(Array.from({length:51},(_,index)=>({id:`profile-${index}`,name:`Profile ${index}`,slug:`profile-${index}`,enabled:true,items:[],item_count:1,assignment_count:0})));
  mount();
  fireEvent.click(await screen.findByRole("button",{name:/add scrape/i}));
  const dialog=await screen.findByRole("dialog");
  fireEvent.click(within(dialog).getByRole("combobox"));
  fireEvent.click(await screen.findByRole("option",{name:"Profile 50"}));
  fireEvent.click(within(dialog).getByRole("button",{name:/^add scrape$/i}));
  await waitFor(()=>expect(api.createProfileAssignment).toHaveBeenCalledWith(expect.objectContaining({profile_id:"profile-50"})));
  expect(api.listAllProfiles).toHaveBeenCalledWith({enabled:"true"});
});

it("hides add and remove when the operator cannot write monitoring configuration", async () => {
  mount(false);

  expect(await screen.findByText("db-01")).toBeVisible();
  expect(screen.queryByRole("button", { name: /add scrape/i })).toBeNull();
  expect(screen.queryByRole("button", { name: /^delete$/i })).toBeNull();
});

function mountWithEntries(entryActions: AccessAction[]) {
  const allActions: AccessAction[] = ["READ", "CREATE", "UPDATE", "DELETE"];
  const capability = (action: AccessAction): Capability => ({ action, resourceType: "MONITORING" });
  const user: CurrentUser = {
    id: "user-1",
    username: "operator",
    email: "operator@example.test",
    roles: [],
    // Any-object availability must not stand in for the server entry decision.
    capabilities: allActions.map(capability),
    uiCapabilities: entryActions.map(capability),
  };
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <PermissionsContext.Provider value={buildPermissions(user)}>
        <MemoryRouter>
          <MonitoringSection subject={{ kind: "role", id: "role-1", label: "Linux servers" }} />
        </MemoryRouter>
      </PermissionsContext.Provider>
    </QueryClientProvider>,
  );
}

it("does not treat any-object monitoring writes as entry launchers", async () => {
  mountWithEntries(["READ"]);

  expect(await screen.findByText("db-01")).toBeVisible();
  expect(screen.queryByRole("button", { name: /add scrape/i })).toBeNull();
  expect(screen.queryByRole("button", { name: /^delete$/i })).toBeNull();
});

it("shows config launchers for entitled entry actions", async () => {
  mountWithEntries(["READ", "CREATE", "DELETE"]);

  expect(await screen.findByRole("button", { name: /add scrape/i })).toBeVisible();
  expect(await screen.findByRole("button", { name: /^delete$/i })).toBeVisible();
});

it("offers the collector artifact for the resolved targets", async () => {
  expect(collectorTargetsOf(coverage)).toHaveLength(1);
  mount();

  expect(await screen.findByRole("heading", { name: /collector configuration/i })).toBeVisible();
  expect(screen.getByText(/relabel_configs/)).toBeVisible();
}, 15000);

it("renders the rule -> profile -> scrape chain and links to the rule editor", async () => {
  api.getMonitoringCoverage.mockResolvedValue(ruleCoverage);
  api.listAllTargetRules.mockResolvedValue([targetRule]);
  mount();

  const link = await findRuleLink("rule-1");
  expect(link).toHaveAttribute("href", targetRuleEditorHref("rule-1"));
  expect(link.getAttribute("href")).not.toContain("child-1");
  expect(screen.getAllByRole("link").some(item => item.getAttribute("href") === targetRuleEditorHref("rule-2"))).toBe(false);
  expect(screen.getAllByText(/Linux baseline/).length).toBeGreaterThan(0);
  expect(screen.getAllByText(/10\.0\.0\.10:9100/).length).toBeGreaterThan(0);
});

it("reads the shared rule list once for several hosts instead of per host", async () => {
  api.getMonitoringCoverage.mockResolvedValue(ruleCoverage);
  api.listAllTargetRules.mockResolvedValue([targetRule]);
  mount();

  await findRuleLink("rule-1");
  expect(api.listAllTargetRules).toHaveBeenCalledTimes(1);
  expect(api.getTargetRule).not.toHaveBeenCalled();
  expect(screen.getByText("db-02")).toBeVisible();
});

it("loads rule metadata from matched scope summaries outside the returned host page", async () => {
  api.getMonitoringCoverage.mockResolvedValue({ ...ruleCoverage, hosts: [] });
  api.listAllTargetRules.mockResolvedValue([targetRule]);
  mount();
  await findRuleLink("rule-1");
  expect(api.listAllTargetRules).toHaveBeenCalledTimes(1);
  expect(screen.queryByText(/no longer available/i)).toBeNull();
  expect(screen.getAllByRole("link").some(link => link.getAttribute("href") === targetRuleEditorHref("rule-2"))).toBe(false);
});

it("uses the shared inventory name resolver for rule chips across hosts", async () => {
  const tag = "018f0f2a-0000-7000-8000-0000000000aa";
  api.getMonitoringCoverage.mockResolvedValue(ruleCoverage);
  api.listAllTargetRules.mockResolvedValue([{ ...targetRule, canonical_match: { tag_ids: [tag] } }]);
  inventory.getResource.mockResolvedValue({ id: tag, name: "docker" });
  mount();
  const link = await findRuleLink("rule-1");
  await waitFor(() => expect(link).toHaveAccessibleName(/Tags:\s*docker/));
  expect(inventory.getResource).toHaveBeenCalledTimes(1);
  expect(api.listAllTargetRules).toHaveBeenCalledTimes(1);
});

it("keeps rule children read-only and never deletes a rule association", async () => {
  api.getMonitoringCoverage.mockResolvedValue(ruleCoverage);
  api.listAllTargetRules.mockResolvedValue([targetRule]);
  mount();

  await findRuleLink("rule-1");
  expect(screen.queryByRole("button", { name: /^delete$/i })).toBeNull();
  expect(api.deleteProfileAssignment).not.toHaveBeenCalled();
});

it("shows the actual rule id and keeps the profile chain when the rule is unavailable", async () => {
  api.getMonitoringCoverage.mockResolvedValue(ruleCoverage);
  api.listAllTargetRules.mockResolvedValue([]);
  mount();

  const ruleIds = await screen.findAllByText("rule-1");
  expect(ruleIds.length).toBeGreaterThan(0);
  expect(screen.getAllByText(/Linux baseline/).length).toBeGreaterThan(0);
  expect(screen.getAllByText(/10\.0\.0\.10:9100/).length).toBeGreaterThan(0);
});

it("keeps existing host coverage when the rule list fails", async () => {
  api.getMonitoringCoverage.mockResolvedValue(ruleCoverage);
  api.listAllTargetRules.mockRejectedValue(new Error("rules unavailable"));
  mount();

  expect(await screen.findByText("db-01")).toBeVisible();
  expect(await screen.findByRole("alert")).toBeVisible();
  expect((await screen.findAllByText("rule-1")).length).toBeGreaterThan(0);
});
