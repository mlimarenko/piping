import { act, cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { StrictMode, useState } from "react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, useLocation, useNavigate } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import type * as ConnectionsApiModule from "@/features/connections/api";
import type * as PlaybooksApiModule from "@/features/playbooks/api";
import type * as SettingsModule from "@/shared/settings";
import type * as InventoryApiModule from "@/features/inventory/api";
import type * as PermissionsContextModule from "@/shared/auth/permissionsContext";
import { DEFAULT_TREE_CONFIG } from "@/shared/settings/treeConfig";
import type * as SessionViewportModule from "./hooks/useSessionViewport";
import type * as ReactVirtualModule from "@tanstack/react-virtual";
import type { ComponentProps } from "react";
import type { HostLabelEntry, HostMetricSelection } from "@/features/observability/api";
import type ConnectionsFilters from "@/features/connections/components/connections/ConnectionsFilters";
import {
  CONNECTIONS_MONITORING_PRESENTATION_SETTING,
  CONNECTIONS_MONITORING_SHOW_NO_DATA_SETTING,
  CONNECTIONS_MONITORING_SUMMARY_METRICS_SETTING,
} from "@/shared/settings/registry";

import ConnectionsWorkspace, { type LiveSession } from "./ConnectionsWorkspace";
import { CONNECTION_TARGETS_QUERY_KEY } from "./api";
import { serializeConnectionsGroupIdentity } from "./workspaceLinks";
import { TooltipProvider } from "@/shared/ui-primitives/tooltip";
import { DEFAULT_DEBOUNCE_MS } from "@/shared/hooks/useDebouncedValue";

const mocks = vi.hoisted(() => ({
  listConnectionTargets: vi.fn(),
  listConnectionTargetPage: vi.fn(),
  listInventoryFields: vi.fn(),
  openSession: vi.fn(),
  closeSession: vi.fn(),
  getConnectionLaunchOptions: vi.fn(),
  listPublicConnectionFilterPresets: vi.fn(),
  getTargetPlaybookAssignments: vi.fn(),
  launchJobTemplate: vi.fn(),
  notify: vi.fn(),
  createPublicConnectionFilterPreset: vi.fn(),
  realFilters: false,
  listPlaybooks: vi.fn(),
  useSetting: vi.fn(),
  workspaceFilters: ((): Record<string, string[]> => ({}))(),
  mobileSession: false,
  mobile: false,
  sessionTabs: [] as LiveSession[],
  viewMode: "tree",
  canInventory: true,
  canReadInventory: true,
  mapSites: vi.fn(),
  desktop: false,
  desktopInvoke: vi.fn(),
  setTreeConfig: vi.fn(),
  treeOrder: null as string[] | null,
  treeConfigLoading: false,
  treeConfigConfirmed: true,
  deviceOffset: { x: null as number | null, y: null as number | null },
  hiddenTableColumns: new Set<string>(),
  demo: false,
  hostLabels: new Map<string, HostLabelEntry>(),
  labelRequests: vi.fn(),
  selectionRequests: vi.fn(),
  hostSelections: new Map<string, HostMetricSelection>(),
  selectionFailureHost: "",
}));

vi.mock("@/demo/env", () => ({ get IS_DEMO() { return mocks.demo; } }));
vi.mock("@tanstack/react-virtual", async importOriginal => {
  const actual = await importOriginal<typeof ReactVirtualModule>();
  return {
    ...actual,
    useVirtualizer: (options: Parameters<typeof actual.useVirtualizer>[0]) => actual.useVirtualizer({
      ...options,
      initialRect: { width: 1000, height: 800 },
      observeElementRect: (_instance, measure) => {
        measure({ width: 1000, height: 800 });
        return () => {};
      },
    }),
  };
});

vi.mock("@/features/inventory/api", async importOriginal => ({ ...await importOriginal<typeof InventoryApiModule>(), listAllResources: mocks.mapSites }));
vi.mock("@/features/inventory/list-fields-api", () => ({ listInventoryFields: mocks.listInventoryFields }));
vi.mock("@/shared/ui-shared/useTableColumnVisibility", () => ({
  useTableColumnVisibility: () => ({
    hiddenColumns: mocks.hiddenTableColumns,
    setHidden: vi.fn(),
    reset: vi.fn(),
    source: "default",
  }),
}));
vi.mock("@/shared/auth/permissionsContext", async importOriginal => ({
  ...await importOriginal<typeof PermissionsContextModule>(),
  usePermissions: () => ({ can: (action: string) => action === "READ" ? mocks.canReadInventory : mocks.canInventory }),
}));

vi.mock("@/features/connections/api", async () => {
  const actual = await vi.importActual<typeof ConnectionsApiModule>(
    "@/features/connections/api",
  );
  return { ...actual, listConnectionTargets: mocks.listConnectionTargets, listConnectionTargetPage: mocks.listConnectionTargetPage, openSession: mocks.openSession, closeSession: mocks.closeSession, getConnectionLaunchOptions: mocks.getConnectionLaunchOptions };
});

vi.mock("@/features/connections/filter-presets-api", () => ({
  listPublicConnectionFilterPresets: mocks.listPublicConnectionFilterPresets,
  createPublicConnectionFilterPreset: mocks.createPublicConnectionFilterPreset,
  deletePublicConnectionFilterPreset: vi.fn(),
}));

vi.mock("@/features/playbooks/api", async () => {
  const actual = await vi.importActual<typeof PlaybooksApiModule>(
    "@/features/playbooks/api",
  );
  return {
    ...actual,
    getTargetPlaybookAssignments: mocks.getTargetPlaybookAssignments,
    launchJobTemplate: mocks.launchJobTemplate,
    getPlaybookRunGroup: vi.fn(),
  };
});

vi.mock("@/shared/lib/notifications", () => ({ notify: mocks.notify }));

vi.mock("@/shared/settings", async () => {
  const actual = await vi.importActual<typeof SettingsModule>("@/shared/settings");
  return {
    ...actual,
    useSetting: mocks.useSetting,
    readSessionSetting: (key: string, fallback: unknown) => key === "connections.workspace.sessionTabs" ? mocks.sessionTabs : fallback,
    readRetiredSessionJson: () => null,
    removeSessionSetting: vi.fn(),
    writeSessionSetting: vi.fn(),
    readBrowserLocalSetting: (_key: string, fallback: unknown) => fallback,
    writeBrowserLocalSetting: vi.fn(),
  };
});

vi.mock("@/shared/hooks/use-mobile", () => ({ useIsMobile: () => mocks.mobile }));

vi.mock("@/features/connections/hooks/useSessionViewport", async (importOriginal) => ({
  ...await importOriginal<typeof SessionViewportModule>(),
  useSessionTouchLayout: () => mocks.mobileSession,
}));
vi.mock("@/features/connections/components/connections/LiveSessionViewer", () => ({
  default: ({ sessionId, onReconnect }: { sessionId: string; onReconnect?: () => void }) => <div data-testid={`viewer-${sessionId}`}><input aria-label="Preserved SSH viewer" defaultValue="scrollback" /><button onClick={onReconnect}>Retry {sessionId}</button></div>,
}));
vi.mock("@/features/connections/components/connections/SessionHealthBar", () => ({ default: () => null }));

vi.mock("@/app/desktop/runtime", () => ({
  getTauriInvoke: () => mocks.desktop ? mocks.desktopInvoke : null,
  isPipingDesktopShell: () => mocks.desktop,
}));
vi.mock("@/shared/settings/useConnectionWindowDevice", () => ({
  useConnectionWindowDevice: () => ({ userId: "user-1", value: { layout: { rows: 2, columns: 3 }, monitorId: "display-1", ...mocks.deviceOffset } }),
}));

vi.mock("@/shared/settings/useTreeConfig", () => ({
  useTreeConfig: () => ({
    config: mocks.treeOrder ? { ...DEFAULT_TREE_CONFIG, mode: "custom", order: mocks.treeOrder } : DEFAULT_TREE_CONFIG,
    setConfig: mocks.setTreeConfig,
    resetConfig: vi.fn(),
    isLoading: mocks.treeConfigLoading,
    isConfirmed: mocks.treeConfigConfirmed && !mocks.treeConfigLoading,
  }),
}));

vi.mock("@/features/observability/useHostLabels", () => ({
  useHostLabels: (ids: string[], { retainPrevious = true, inspectedHostId }: { retainPrevious?: boolean; inspectedHostId?: string } = {}) => {
    const requested = inspectedHostId && !ids.includes(inspectedHostId) ? [...ids, inspectedHostId] : ids;
    mocks.labelRequests(requested);
    return {
      byHost: retainPrevious ? mocks.hostLabels : new Map([...mocks.hostLabels].filter(([id]) => requested.includes(id))),
      isLoading: false,
    };
  },
}));
vi.mock("@/features/observability/useHostMetricSelections", () => ({
  useHostMetricSelections: (ids: string[], inspectedHostId?: string) => {
    const requested = inspectedHostId && !ids.includes(inspectedHostId) ? [...ids, inspectedHostId] : ids;
    mocks.selectionRequests(requested);
    return { byHost: mocks.hostSelections, isLoading: false, isError: requested.includes(mocks.selectionFailureHost) };
  },
}));

vi.mock("@/features/connections/components/connections/ConnectionsFilters", async (importOriginal) => {
  const actual = await importOriginal<{ default: typeof ConnectionsFilters }>();
  return { default: (props: ComponentProps<typeof ConnectionsFilters>) => mocks.realFilters
    ? <actual.default {...props} /> : <div data-testid="connections-filters" /> };
});

vi.mock("@/features/playbooks/PlaybookRunsDock", () => ({ default: () => null }));
vi.mock("@/features/playbooks/PlaybookLaunchDialog", () => ({ default: () => null }));
const clients = new Set<QueryClient>();

afterEach(async () => {
  cleanup();
  await act(async () => {
    await Promise.all([...clients].map((client) => client.cancelQueries()));
    clients.forEach((client) => client.clear());
    clients.clear();
  });
  vi.useRealTimers();
});

function renderWorkspace(
  filters: Record<string, string[]> = {},
  visible = true,
  initialEntry = "/connections",
  configureClient?: (client: QueryClient) => void,
) {
  mocks.workspaceFilters = filters;
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  configureClient?.(client);
  clients.add(client);
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[initialEntry]}>
        <TooltipProvider>
        <ConnectionsWorkspace visible={visible} />
        </TooltipProvider>
      </MemoryRouter>
    </QueryClientProvider>,
  );
  return { ...view, client };
}

describe("ConnectionsWorkspace filter toggle accessibility", () => {
  beforeEach(() => {
    mocks.listInventoryFields.mockReset().mockImplementation((_, options) => Promise.resolve({
      context: "connections",
      ordering: options?.ordering === undefined ? [{ field: "name", direction: "asc" }] : JSON.parse(options.ordering),
      fields: ["name", "role", "site", "region", "tenant", "deviceType", "platform", "cluster", "primaryIp", "status", "targetKind"].map(field => ({ field, label_key: field, label: null, value_type: "text", category_entity: null, sortable: true, filterable: false, searchable: false })),
    }));
    mocks.listConnectionTargets.mockReset();
    mocks.listConnectionTargetPage.mockReset().mockImplementation((query, signal) => mocks.listConnectionTargets.getMockImplementation()?.(query, signal).then((page: { items: unknown[]; total: number }) => ({ ...page, items: page.items.slice(query.offset, query.offset + query.limit), offset: query.offset, limit: query.limit })));
    mocks.openSession.mockReset();
    mocks.closeSession.mockReset();
    mocks.getConnectionLaunchOptions.mockReset();
    mocks.closeSession.mockResolvedValue(undefined);
    mocks.listPublicConnectionFilterPresets.mockReset();
    mocks.getTargetPlaybookAssignments.mockReset();
    mocks.getTargetPlaybookAssignments.mockResolvedValue({ items: [] });
    mocks.launchJobTemplate.mockReset();
    mocks.notify.mockReset();
    mocks.createPublicConnectionFilterPreset.mockReset();
    mocks.realFilters = false;
    mocks.listPlaybooks.mockReset();
    mocks.useSetting.mockReset();
    mocks.mobileSession = false;
    mocks.desktop = false;
    mocks.desktopInvoke.mockReset();
    mocks.setTreeConfig.mockReset();
    mocks.deviceOffset = { x: null, y: null };
    mocks.mobile = false;
    mocks.sessionTabs = [];
    mocks.viewMode = "tree";
    mocks.treeOrder = null;
    mocks.treeConfigLoading = false;
    mocks.treeConfigConfirmed = true;
    mocks.hiddenTableColumns = new Set<string>();
    mocks.demo = false;
    mocks.hostLabels = new Map();
    mocks.labelRequests.mockReset();
    mocks.hostSelections = new Map();
    mocks.selectionRequests.mockReset();
    mocks.selectionFailureHost = "";
    mocks.canInventory = true;
    mocks.canReadInventory = true;
    mocks.listConnectionTargets.mockResolvedValue({ items: [], total: 0, limit: 0, offset: 0 });
    mocks.listPublicConnectionFilterPresets.mockResolvedValue([]);
    mocks.useSetting.mockImplementation((key: string, fallback: unknown) => ({
      value:
        key === "connections.workspace.filters"
          ? { viewMode: mocks.viewMode, filters: mocks.workspaceFilters }
          : fallback,
      setValue: vi.fn(),
      isLoading: false,
    }));
  });

  it("dismisses mobile details with the canonical sheet Escape", async () => {
    mocks.mobile = true;
    mocks.viewMode = "cards";
    mocks.listConnectionTargets.mockResolvedValue({ items: [{ id: "router-fixture", name: "router-1", targetKind: "device" }], total: 1, limit: 100, offset: 0 });
    renderSearchNavigation(["/connections?host=router-fixture"]);
    const inspector = await screen.findByRole("dialog", { name: "router-1" });
    await waitFor(() => expect(inspector).toHaveFocus());
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    expect(screen.getByTestId("search-url")).toHaveTextContent("host=router-fixture");
    fireEvent.keyDown(inspector, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "router-1" })).not.toBeInTheDocument());
    expect(screen.getByTestId("search-url")).not.toHaveTextContent("host=");
  }, 20000);

  it("restores the loaded inspector width and saves a keyboard resize", async () => {
    mocks.viewMode = "cards";
    mocks.listConnectionTargets.mockResolvedValue({ items: [{ id: "router-fixture", name: "router-1", targetKind: "device" }], total: 1, limit: 100, offset: 0 });
    const defaultSetting = mocks.useSetting.getMockImplementation()!;
    const persist = vi.fn();
    let resolveWidth: (width: number) => void = () => {
      throw new Error("Inspector has not read its saved width");
    };
    mocks.useSetting.mockImplementation(function useTestSetting(key: string, fallback: unknown) {
      const [width, setWidth] = useState(320);
      if (key !== "connections.workspace.inspector_width") return defaultSetting(key, fallback);
      resolveWidth = setWidth;
      return {
        value: width,
        setValue: (next: number) => {
          persist(next);
          setWidth(next);
        },
        isLoading: false,
      };
    });
    renderWorkspace({}, true, "/connections?host=router-fixture");
    const handle = await screen.findByRole("slider");
    expect(handle).toHaveAttribute("aria-valuenow", "320");

    act(() => resolveWidth(400));
    expect(handle).toHaveAttribute("aria-valuenow", "400");
    fireEvent.keyDown(handle, { key: "ArrowLeft" });
    expect(handle).toHaveAttribute("aria-valuenow", "420");
    expect(persist).toHaveBeenCalledWith(420);
  }, 20000);

  it("closes the inspector on route exit without remounting the workspace", async () => {
    mocks.mobile = true;
    mocks.viewMode = "cards";
    mocks.sessionTabs = [{ id: "session-fixture", hostId: "router-fixture", hostName: "router-1", protocol: "ssh", status: "connected", websocketUrl: "/api/v1/ws/ssh/session-fixture" }];
    mocks.listConnectionTargets.mockResolvedValue({ items: [{ id: "router-fixture", name: "router-1", targetKind: "device" }], total: 1, limit: 100, offset: 0 });
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    clients.add(client);
    function Fixture() {
      const location = useLocation();
      const navigate = useNavigate();
      return <>
        <button onClick={() => void navigate("/connections?view=cards")}>Change view query</button>
        <button onClick={() => void navigate("/observability")}>Leave workspace</button>
        <button onClick={() => void navigate("/connections")}>Return workspace</button>
        <button onClick={() => void navigate("/connections?host=router-fixture")}>Open deep link</button>
        <ConnectionsWorkspace visible={location.pathname === "/connections"} />
      </>;
    }
    render(<QueryClientProvider client={client}><MemoryRouter initialEntries={["/connections?host=router-fixture"]}>
      <TooltipProvider><Fixture /></TooltipProvider>
    </MemoryRouter></QueryClientProvider>);
    await screen.findByRole("dialog", { name: "router-1" });
    const viewer = await screen.findByTestId("viewer-session-fixture");
    fireEvent.click(screen.getByText("Change view query"));
    expect(screen.getByRole("dialog", { name: "router-1" })).toBeInTheDocument();
    fireEvent.click(screen.getByText("Leave workspace"));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "router-1" })).not.toBeInTheDocument());
    expect(screen.getByTestId("viewer-session-fixture")).toBe(viewer);
    fireEvent.click(screen.getByText("Return workspace"));
    expect(screen.queryByRole("dialog", { name: "router-1" })).not.toBeInTheDocument();
    expect(screen.getByTestId("viewer-session-fixture")).toBe(viewer);
    fireEvent.click(screen.getByText("Open deep link"));
    expect(await screen.findByRole("dialog", { name: "router-1" })).toBeInTheDocument();
  }, 20000);

  it("polls only rendered table rows so an offscreen selection failure cannot hide monitoring", async () => {
    mocks.viewMode = "table";
    const setting = mocks.useSetting.getMockImplementation()!;
    mocks.useSetting.mockImplementation((key: string, fallback: unknown) =>
      key === "table.page_size" ? { value: 200, setValue: vi.fn(), isLoading: false } : setting(key, fallback));
    const rows = Array.from({ length: 150 }, (_, i) => ({
      id: `host-${i}`, name: `target-${String(i).padStart(3, "0")}`, targetKind: "device", status: "active",
    }));
    mocks.listConnectionTargets.mockResolvedValue({ items: rows, total: rows.length, limit: rows.length, offset: 0 });
    mocks.selectionFailureHost = "host-149";
    mocks.hostSelections = new Map([["host-0", {
      host_id: "host-0", configured: true, resolved_source_types: ["prometheus"],
      metrics: [{ name: "Load", label: "Load", query: "node_load1", query_type: "promql", source_type: "prometheus", unit: null, value_type: null, widget_type: "stat", options: {}, list_render: "value", show_in_list: true, category: null, semantic: null }],
    }]]);
    renderWorkspace();
    expect(await screen.findByRole("columnheader", { name: "Monitoring" })).toBeInTheDocument();
    await waitFor(() => expect(mocks.selectionRequests.mock.calls.some(([ids]) => ids.includes("host-0"))).toBe(true));
    expect(mocks.selectionRequests.mock.calls.every(([ids]) => !ids.includes("host-149"))).toBe(true);
    expect(mocks.labelRequests.mock.calls.every(([ids]) => !ids.includes("host-149"))).toBe(true);
    expect(screen.queryByText("target-149")).not.toBeInTheDocument();
  }, 20000);

  it.each(["availability", "summary"] as const)("keeps the inspected host's alerts while paging the %s table away from its row", async (mode) => {
    mocks.viewMode = "table";
    const rows = Array.from({ length: 51 }, (_, i) => ({
      id: `host-${i}`, name: `node-${String(i).padStart(2, "0")}`, targetKind: "device", status: "active",
    }));
    mocks.listConnectionTargets.mockResolvedValue({ items: rows, total: rows.length, limit: rows.length, offset: 0 });
    const ping = {
      metric_query_id: "host-probe", query: "host_ping", label: "Ping", value_type: "state",
      query_type: "promql", source_type: "prometheus", options: {}, list_render: "value", semantic: "availability",
    };
    const selected = mode === "availability" ? ping
      : { ...ping, metric_query_id: "host-cpu", query: "cpu", label: "CPU busy", value_type: "percent", semantic: null };
    mocks.hostSelections.set("host-0", {
      host_id: "host-0", configured: true, resolved_source_types: ["prometheus"],
      metrics: [{ ...selected, name: "Ping", show_in_list: true }],
    });
    mocks.hostLabels.set("host-0", {
      host_id: "host-0", metrics: [{ ...selected, value: mode === "availability" ? true : 0 }], stale: false,
      alerts: [{ name: "Synthetic disk alert", severity: "critical" }],
      alerts_stale: false, alerts_updated_at: null,
    });
    renderWorkspace({}, true, "/connections", (client) => {
      const keys = [CONNECTIONS_MONITORING_PRESENTATION_SETTING, CONNECTIONS_MONITORING_SHOW_NO_DATA_SETTING, CONNECTIONS_MONITORING_SUMMARY_METRICS_SETTING];
      const values = [mode === "availability" ? "availability" : "profile", true,
        mode === "summary" ? [{ metric_query_id: "host-cpu", label: "CPU" }] : null];
      client.setQueryData(["settings", "effective", keys], keys.map((key, index) => ({
        key, instance_value: values[index],
      })));
    });

    const target = await screen.findByText("node-00");
    const firstRow = target.closest("tr")!;
    if (mode === "availability") {
      expect(await within(firstRow).findByRole("img", { name: "Host reachable" })).toBeInTheDocument();
      expect(screen.queryByRole("columnheader", { name: "Monitoring" })).not.toBeInTheDocument();
    } else {
      expect(await within(firstRow).findByLabelText("CPU: 0%")).toBeInTheDocument();
      expect(screen.getByRole("columnheader", { name: "Monitoring" })).toBeInTheDocument();
    }
    expect(within(firstRow).queryByLabelText("1 alert")).not.toBeInTheDocument();
    fireEvent.click(target);
    const metrics = await screen.findByRole("button", { name: "Selected metrics" });
    if (metrics.getAttribute("aria-expanded") !== "true") fireEvent.click(metrics);
    expect(await screen.findByText("Synthetic disk alert")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: /^Next( page)?$/ }));
    expect(await screen.findByText("node-50")).toBeInTheDocument();
    expect(within(screen.getByRole("table")).queryByText("node-00")).not.toBeInTheDocument();
    await waitFor(() => {
      expect(mocks.labelRequests).toHaveBeenLastCalledWith(expect.arrayContaining(["host-50", "host-0"]));
      expect(mocks.selectionRequests).toHaveBeenLastCalledWith(expect.arrayContaining(["host-50", "host-0"]));
    });
    expect(screen.getByText("Synthetic disk alert")).toBeInTheDocument();
  }, 20000);

  it("sorts and filters demo metrics across the complete catalogue before pagination", async () => {
    mocks.demo = true;
    mocks.viewMode = "table";
    const rows = Array.from({ length: 51 }, (_, i) => ({
      id: `host-${i}`, name: `target-${String(i).padStart(2, "0")}`, targetKind: "device", status: "active",
    }));
    mocks.listConnectionTargets.mockResolvedValue({ items: rows, total: rows.length, limit: rows.length, offset: 0 });
    mocks.hostLabels = new Map(rows.map((row, i) => [row.id, {
      host_id: row.id,
      metrics: [{ metric_query_id: "latency", query: "latency", label: "Latency", unit: "ms", value: 50 - i, options: {}, list_render: "value" }],
      stale: false, alerts: [], alerts_stale: false, alerts_updated_at: null,
    }]));
    renderWorkspace();
    const sort = await screen.findByRole("button", { name: "Latency" });
    expect(mocks.labelRequests.mock.calls.some(([ids]) => ids.length === 51 && ids.includes("host-50"))).toBe(true);
    expect(screen.queryByText("target-50")).not.toBeInTheDocument();
    fireEvent.click(sort);
    expect(await screen.findByText("target-50")).toBeInTheDocument();
    expect(screen.queryByText("target-00")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /filter: latency/i }));
    fireEvent.click(screen.getByRole("button", { name: "0s1" }));
    expect(await screen.findByText("target-50")).toBeInTheDocument();
    expect(screen.queryByText("target-49")).not.toBeInTheDocument();
  }, 20000);

  const targetA = { id: "host-a", name: "router-a", targetKind: "device" };
  const targetB = { id: "host-b", name: "router-b", targetKind: "device" };

  it("keeps ranked search inside the tree: ancestors are visible and the name is not repeated", async () => {
    const matching = { ...targetA, name: "netbox-host", region: "Europe", site: "Moscow", role: "server", searchHit: {
      object: { object_type: "dcim.device", object_id: targetA.id, label: "netbox-host" },
      path: [{ object_type: "dcim.region", object_id: "europe", label: "Europe" }, { object_type: "dcim.site", object_id: "moscow", label: "Moscow" }],
      matches: [{ field: "name", label_key: "name", label: "Name", value: "netbox-host", match_kind: "whole_field", source: "builtin" }],
      connection_target_id: targetA.id,
    } };
    const unrelated = { ...targetB, name: "unrelated-host", region: "Asia", site: "Singapore", role: "server" };
    mocks.listConnectionTargets.mockResolvedValue({ items: [matching, unrelated], total: 2, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [matching], total: 1, limit: 50, offset: 0 });
    renderWorkspace({}, true, "/connections?q=netbox");
    const hostRow = () => Array.from(document.querySelectorAll(".connection-tree-row"))
      .find((row) => row.textContent?.includes("netbox-host"));
    await waitFor(() => expect(hostRow()).toBeTruthy());
    // The site and region that lead to the match are visible above it; the match
    // reason is not repeated as "Name: netbox-host" inside its own row.
    expect(screen.getByText("Moscow")).toBeInTheDocument();
    expect(screen.getByText("Europe")).toBeInTheDocument();
    expect(hostRow()?.textContent).not.toContain("Name:");
    expect(screen.queryByRole("button", { name: "Collapse Moscow" })).not.toBeInTheDocument();
    expect(screen.queryByText("unrelated-host")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Show in connections" })).not.toBeInTheDocument();
    expect(await screen.findByRole("status")).toHaveTextContent('1 target matching "netbox"');
  });

  it("preserves a URL-selected tree while searching and keeps a draft when changing views", async () => {
    mocks.viewMode = "cards";
    const matching = { ...targetA, name: "netbox-host", site: "Moscow" };
    mocks.listConnectionTargets.mockResolvedValue({ items: [matching], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [matching], total: 1, limit: 50, offset: 0 });
    renderWorkspace({}, true, "/connections?view=tree&q=netbox");
    const treeRow = () => Array.from(document.querySelectorAll(".connection-tree-row"))
      .find((row) => row.textContent?.includes("netbox-host"));
    await waitFor(() => expect(treeRow()).toBeTruthy());
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "committed" } });
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenCalledWith(expect.objectContaining({ search: "committed" }), expect.any(AbortSignal)));
    expect(treeRow()).toBeTruthy();
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "draft" } });
    fireEvent.click(screen.getByRole("button", { name: "Cards" }));
    expect(screen.getByRole("textbox")).toHaveValue("draft");
    expect(await screen.findByRole("button", { name: "Select target netbox-host" })).toBeInTheDocument();
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenCalledWith(expect.objectContaining({ search: "draft" }), expect.any(AbortSignal)));
  });

  function renderSearchNavigation(initialEntries: string[]) {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    clients.add(client);
    function Navigation() {
      const navigate = useNavigate();
      const location = useLocation();
      return <><button onClick={() => void navigate(-1)}>Back</button><output data-testid="search-url">{location.search}</output><ConnectionsWorkspace /></>;
    }
    render(<QueryClientProvider client={client}><MemoryRouter initialEntries={initialEntries}><TooltipProvider><Navigation /></TooltipProvider></MemoryRouter></QueryClientProvider>);
  }

  it("debounces workspace network requests, flushes Enter and clears immediately", async () => {
    let resolveEntered!: (value: { items: typeof targetA[]; total: number; limit: number; offset: number }) => void;
    mocks.listConnectionTargetPage.mockImplementation((query) => query.search === "entered"
      ? new Promise(resolve => { resolveEntered = resolve; })
      : Promise.resolve({ items: [], total: 0, limit: 50, offset: 0 }));
    renderSearchNavigation(["/connections"]);
    await waitFor(() => expect(mocks.listConnectionTargets).toHaveBeenCalled());
    vi.useFakeTimers();
    await act(async () => { await vi.advanceTimersByTimeAsync(0); });
    const input = screen.getByRole("textbox");
    for (const value of ["s", "se", "serial"]) fireEvent.change(input, { target: { value } });
    expect(input).toHaveValue("serial");
    expect(mocks.listConnectionTargetPage).not.toHaveBeenCalled();
    expect(screen.getByTestId("search-url")).not.toHaveTextContent("q=");
    await act(async () => { await vi.advanceTimersByTimeAsync(249); });
    expect(mocks.listConnectionTargetPage).not.toHaveBeenCalled();
    await act(async () => { await vi.advanceTimersByTimeAsync(1); });
    expect(mocks.listConnectionTargetPage).toHaveBeenCalledTimes(1);
    expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ search: "serial" }), expect.any(AbortSignal));
    expect(screen.getByTestId("search-url")).toHaveTextContent("q=serial");

    fireEvent.change(input, { target: { value: "entered" } });
    expect(mocks.listConnectionTargetPage).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(input, { key: "Enter" });
    await act(async () => { await vi.advanceTimersByTimeAsync(0); });
    expect(mocks.listConnectionTargetPage).toHaveBeenCalledTimes(2);
    expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ search: "entered" }), expect.any(AbortSignal));
    const enteredSignal = mocks.listConnectionTargetPage.mock.calls.at(-1)?.[1] as AbortSignal;
    fireEvent.change(input, { target: { value: "discarded" } });
    fireEvent.click(screen.getByRole("button", { name: "Clear search" }));
    expect(input).toHaveValue("");
    expect(screen.getByTestId("search-url")).not.toHaveTextContent("q=");
    expect(enteredSignal.aborted).toBe(true);
    await act(async () => {
      resolveEntered({ items: [{ ...targetA, name: "late-entered-result" }], total: 1, limit: 50, offset: 0 });
      await vi.advanceTimersByTimeAsync(500);
    });
    expect(mocks.listConnectionTargetPage).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole("button", { name: "late-entered-result" })).not.toBeInTheDocument();
  });

  it("discards a pending draft on Back without delayed URL writes or stale requests", async () => {
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [], total: 0, limit: 50, offset: 0 });
    renderSearchNavigation(["/connections?q=restored", "/connections?q=current"]);
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenCalledWith(expect.objectContaining({ search: "current" }), expect.any(AbortSignal)));
    vi.useFakeTimers();
    await act(async () => { await vi.advanceTimersByTimeAsync(0); });
    mocks.listConnectionTargetPage.mockClear();
    const input = screen.getByRole("textbox");
    fireEvent.change(input, { target: { value: "discarded-after-back" } });
    expect(input).toHaveValue("discarded-after-back");
    expect(mocks.listConnectionTargetPage).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    expect(input).toHaveValue("restored");
    expect(screen.getByTestId("search-url")).toHaveTextContent("q=restored");
    await act(async () => { await vi.advanceTimersByTimeAsync(0); });
    expect(mocks.listConnectionTargetPage).toHaveBeenCalledTimes(1);
    expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ search: "restored" }), expect.any(AbortSignal));
    await act(async () => { await vi.advanceTimersByTimeAsync(500); });
    expect(mocks.listConnectionTargetPage).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("search-url")).toHaveTextContent("q=restored");
    expect(input).toHaveValue("restored");
  });

  it.each(["tree", "cards", "table", "map"])("uses ranked paged search in the %s view", async (view) => {
    mocks.viewMode = view;
    mocks.mapSites.mockResolvedValue([]);
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA, targetB], total: 2, limit: 100, offset: 0 });
    const hit = (value: string, match_kind: string) => ({ object: { object_type: "dcim.device", object_id: value, label: value }, path: [{ object_type: "dcim.site", object_id: "s", label: "West" }], matches: [{ field: "serial", label_key: "serial", label: "Serial", value, match_kind, source: "builtin" }], connection_target_id: value });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [{ ...targetB, searchHit: hit("serial", "whole_field") }, { ...targetA, searchHit: hit("serial-prefix", "prefix") }], total: 2, limit: 25, offset: 0 });
    renderWorkspace();
    const input = screen.getByRole("textbox");
    fireEvent.change(input, { target: { value: "serial" } });
    if (view === "map") fireEvent.click(await screen.findByRole("button", { name: "Unplaced targets (2)" }));
    await waitFor(() => expect(document.body.textContent).toContain("serial-prefix"));
    expect(mocks.listConnectionTargetPage).toHaveBeenCalledWith(expect.objectContaining({ search: "serial", offset: 0 }), expect.anything());
    expect(mocks.listConnectionTargets.mock.calls.every(([query]) => !query.search)).toBe(true);
    const names = [...new Set(screen.getAllByText(/^router-[ab]$/).map(element => element.textContent))];
    if (view === "map") expect(new Set(names)).toEqual(new Set(["router-b", "router-a"]));
    else expect(names).toEqual(["router-b", "router-a"]);
    if (view === "cards") expect(screen.getByRole("button", { name: "Select target router-a" })).toBeInTheDocument();
    if (view === "table") expect(screen.getByRole("table")).toBeInTheDocument();
    await waitFor(() => expect(document.body.textContent).toContain("Serial:"));
  });

  it("keeps the saved cards view when clearing search without saving a view override", async () => {
    mocks.viewMode = "cards";
    const save = vi.fn();
    mocks.useSetting.mockImplementation((key: string, fallback: unknown) => ({ value: key === "connections.workspace.filters" ? { viewMode: "cards", filters: {} } : fallback, setValue: key === "connections.workspace.filters" ? save : vi.fn(), isLoading: false }));
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [targetA], total: 1, limit: 25, offset: 0 });
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    clients.add(client);
    function Fixture() {
      const navigate = useNavigate();
      const location = useLocation();
      return <><button onClick={() => void navigate(-1)}>Back</button><output data-testid="url">{location.search}</output><ConnectionsWorkspace /></>;
    }
    render(<QueryClientProvider client={client}><MemoryRouter initialEntries={["/connections?q=serial&ordering=%5B%5D"]}><TooltipProvider><Fixture /></TooltipProvider></MemoryRouter></QueryClientProvider>);
    expect(await screen.findByRole("button", { name: "Select target router-a" })).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Clear search" }));
    await waitFor(() => expect(screen.getByRole("textbox")).toHaveValue(""));
    expect(screen.getByTestId("url")).not.toHaveTextContent("q=");
    expect(screen.getByRole("button", { name: "Select target router-a" })).toBeInTheDocument();
    expect(save).not.toHaveBeenCalled();
  });

  it.each(["tree", "cards", "table", "map"])("shows the same related site reason in the %s view", async (view) => {
    mocks.viewMode = view;
    mocks.mapSites.mockResolvedValue([]);
    const siteId = "20000000-0000-0000-0000-000000000001";
    const host = { ...targetA, site: "West", siteId };
    const searchHit = { object: { object_type: "dcim.device", object_id: "device" }, path: [], connection_target_id: host.id, matches: [{ field: "site.cf_code", label_key: "code", label: "Code", value: "123", match_kind: "whole_field", source: "custom_field", related_object: { object_type: "dcim.site", object_id: siteId, label: "West" } }] };
    mocks.listConnectionTargets.mockResolvedValue({ items: [host], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [{ ...host, searchHit }], total: 1, limit: 25, offset: 0 });
    renderSearchNavigation(["/connections?q=123"]);
    if (view === "map") fireEvent.click(await screen.findByRole("button", { name: "Unplaced targets (1)" }));
    await waitFor(() => expect(document.body.textContent).toContain("West / Code: 123"));
    expect(screen.queryByRole("button", { name: /Show in connections/ })).not.toBeInTheDocument();
  });

  it("keeps a related site reason visible without a same-page jump", async () => {
    const host = { ...targetA, site: "West", siteId: "20000000-0000-0000-0000-000000000001" };
    const searchHit = { object: { object_type: "dcim.device", object_id: "device" }, path: [], connection_target_id: host.id, matches: [{ field: "site.cf_code", label_key: "code", label: "Code", value: "123", match_kind: "whole_field", source: "custom_field", related_object: { object_type: "dcim.site", object_id: host.siteId, label: "West" } }] };
    mocks.listConnectionTargets.mockResolvedValue({ items: [host], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [{ ...host, searchHit }], total: 1, limit: 25, offset: 0 });
    renderSearchNavigation(["/connections?q=123"]);
    await waitFor(() => expect(document.body.textContent).toContain("West / Code: 123"));
    // The match explains itself; the workspace row already owns selection and
    // connection actions, so no "Show in connections" jump is offered here.
    expect(screen.queryByRole("button", { name: /Show in connections/ })).not.toBeInTheDocument();
    expect(screen.getByTestId("search-url")).not.toHaveTextContent("group=");
    expect(mocks.setTreeConfig).not.toHaveBeenCalled();
  });

  it("does not offer a parent branch when the search match omits its related object", async () => {
    const host = { ...targetA, site: "West", siteId: "20000000-0000-0000-0000-000000000001" };
    const searchHit = { object: { object_type: "dcim.device", object_id: "device" }, path: [], connection_target_id: host.id, matches: [{ field: "description", label_key: "description", label: "Description", value: "123", match_kind: "whole_field", source: "builtin" }] };
    mocks.listConnectionTargets.mockResolvedValue({ items: [host], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [{ ...host, searchHit }], total: 1, limit: 25, offset: 0 });
    renderSearchNavigation(["/connections?q=123"]);
    await waitFor(() => expect(document.body.textContent).toContain("Description: 123"));
    expect(screen.queryByRole("button", { name: /Show in connections:/ })).not.toBeInTheDocument();
  });

  it("does not reveal a related site belonging to a different target", async () => {
    const host = { ...targetA, site: "West", siteId: "20000000-0000-0000-0000-000000000001" };
    const searchHit = { object: { object_type: "dcim.device", object_id: "device" }, path: [], connection_target_id: host.id, matches: [{ field: "site.name", label_key: "name", label: "Name", value: "East", match_kind: "whole_field", source: "builtin", related_object: { object_type: "dcim.site", object_id: "20000000-0000-0000-0000-000000000002", label: "East" } }] };
    mocks.listConnectionTargets.mockResolvedValue({ items: [host], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [{ ...host, searchHit }], total: 1, limit: 25, offset: 0 });
    renderSearchNavigation(["/connections?q=East"]);
    await waitFor(() => expect(document.body.textContent).toContain("East / Name: East"));
    expect(screen.queryByRole("button", { name: /Show in connections:/ })).not.toBeInTheDocument();
  });

  it("renders only server-provided custom and latest snippets as escaped text", async () => {
    mocks.viewMode = "cards";
    const makeHit = (source: string, field: string, value: string) => ({ object: { object_type: "dcim.device", object_id: field }, path: [{ object_type: "dcim.site", object_id: "s", label: "<site>" }], matches: [{ field, label_key: "unused", label: field, value, match_kind: "substring", source }], connection_target_id: "host-a" });
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [{ ...targetA, searchHit: { ...makeHit("custom_field", "asset_tag", "<script>custom</script>"), matches: [...makeHit("custom_field", "asset_tag", "<script>custom</script>").matches, ...makeHit("monitoring", "latest", "CPU 87%").matches] } }, targetB], total: 2, limit: 50, offset: 0 });
    const { container } = renderWorkspace({}, true, "/connections?q=custom");
    await waitFor(() => expect(document.body.textContent).toContain("asset_tag:"));
    expect(container.textContent).toContain("<script>custom</script>");
    expect(screen.getByText("CPU 87%")).toBeInTheDocument();
    expect(container.querySelector("script")).toBeNull();
    // The object path belongs to the inventory search entry point; the workspace
    // shows the target's own site instead of repeating the hit path.
    expect(container.textContent).not.toContain("<site>");
    const restricted = Array.from(document.querySelectorAll("[role=button]"))
      .find((element) => element.textContent?.includes("router-b"));
    expect(restricted?.textContent ?? "").not.toContain("asset_tag");
    expect(restricted?.textContent ?? "").not.toContain("CPU 87%");
  });

  it("renders an address match through the visible address cell instead of a repeated reason", async () => {
    mocks.viewMode = "table";
    const host = { ...targetA, primaryIp: "192.0.2.11" };
    const searchHit = { object: { object_type: "dcim.device", object_id: "device" }, path: [], connection_target_id: host.id, matches: [{ field: "address", label_key: "inventory.resources.fields.address", label: null, value: "192.0.2.11", match_kind: "whole_field", source: "builtin" }] };
    mocks.listConnectionTargets.mockResolvedValue({ items: [host], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [{ ...host, searchHit }], total: 1, limit: 25, offset: 0 });
    renderSearchNavigation(["/connections?q=192.0.2.11"]);
    await screen.findByText("router-a");
    expect(screen.queryByText(/Address:/)).not.toBeInTheDocument();
    expect(Array.from(document.querySelectorAll("mark")).map((mark) => mark.textContent)).toContain("192.0.2.11");
  });

  it("keeps the address reason when the address column is hidden", async () => {
    mocks.viewMode = "table";
    mocks.hiddenTableColumns = new Set(["primaryIp"]);
    const host = { ...targetA, primaryIp: "192.0.2.11" };
    const searchHit = { object: { object_type: "dcim.device", object_id: "device" }, path: [], connection_target_id: host.id, matches: [{ field: "address", label_key: "inventory.resources.fields.address", label: null, value: "192.0.2.11", match_kind: "whole_field", source: "builtin" }] };
    mocks.listConnectionTargets.mockResolvedValue({ items: [host], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [{ ...host, searchHit }], total: 1, limit: 25, offset: 0 });
    renderSearchNavigation(["/connections?q=192.0.2.11"]);
    await screen.findByText("router-a");
    expect(await screen.findByText(/Address:/)).toBeInTheDocument();
  });

  it("highlights the visible card address instead of repeating it as a reason", async () => {
    mocks.viewMode = "cards";
    const host = { ...targetA, primaryIp: "192.0.2.11" };
    const searchHit = { object: { object_type: "dcim.device", object_id: "device" }, path: [], connection_target_id: host.id, matches: [{ field: "address", label_key: "inventory.resources.fields.address", label: null, value: "192.0.2.11", match_kind: "whole_field", source: "builtin" }, { field: "site.cf_code", label_key: "code", label: "Code", value: "K-11", match_kind: "whole_field", source: "custom_field", related_object: { object_type: "dcim.site", object_id: "site-1", label: "West" } }] };
    mocks.listConnectionTargets.mockResolvedValue({ items: [host], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [{ ...host, searchHit }], total: 1, limit: 25, offset: 0 });
    renderSearchNavigation(["/connections?q=192.0.2.11"]);
    await waitFor(() => expect(document.body.textContent).toContain("West / Code: K-11"));
    expect(screen.queryByText(/Address:/)).not.toBeInTheDocument();
    expect(Array.from(document.querySelectorAll("mark")).map((mark) => mark.textContent)).toContain("192.0.2.11");
  });

  it("resets ranked pagination on filter and query changes", async () => {
    mocks.realFilters = true;
    const host = { ...targetA, status: "active" };
    mocks.listConnectionTargets.mockResolvedValue({ items: [host], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockImplementation((query) => Promise.resolve({ items: [host], total: 101, limit: query.limit, offset: query.offset }));
    renderWorkspace({}, true, "/connections?q=serial");
    await screen.findByText("router-a");
    fireEvent.click(screen.getByRole("button", { name: "Next" }));
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ search: "serial", offset: 50 }), expect.any(AbortSignal)));
    fireEvent.click(screen.getByRole("button", { name: "Filters" }));
    fireEvent.click(screen.getByRole("button", { name: "active" }));
    fireEvent.click(screen.getByRole("button", { name: "Apply" }));
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ search: "serial", offset: 0, facets: expect.objectContaining({ status: ["active"] }) }), expect.any(AbortSignal)));
    await waitFor(() => expect(screen.getByRole("button", { name: "Next" })).toBeEnabled());
    fireEvent.click(screen.getByRole("button", { name: "Next" }));
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ offset: 50 }), expect.any(AbortSignal)));
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "latest" } });
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ search: "latest", offset: 0, facets: expect.objectContaining({ status: ["active"] }) }), expect.any(AbortSignal)));
  });

  it("applies table column filters to search and bulk only in table view", async () => {
    mocks.viewMode = "table";
    const host = { ...targetA, status: "active" };
    mocks.listConnectionTargets.mockResolvedValue({ items: [host], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockImplementation((query) => Promise.resolve({ items: [host], total: query.limit === 50000 ? 1 : 101, limit: query.limit, offset: query.offset }));
    const { client } = renderWorkspace();
    await screen.findByText("router-a");
    fireEvent.click(screen.getByRole("button", { name: /filter.*status/i }));
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: /active/i }));
    fireEvent.keyDown(document, { key: "Escape" });
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "serial" } });
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ search: "serial", offset: 0, filters: { status: ["active"] } }), expect.any(AbortSignal)));
    fireEvent.click(await screen.findByRole("button", { name: /^Next( page)?$/ }));
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ search: "serial", offset: 50, filters: { status: ["active"] } }), expect.any(AbortSignal)));
    fireEvent.click(screen.getByRole("button", { name: /cards/i }));
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ search: "serial", offset: 0, filters: undefined }), expect.any(AbortSignal)));
    fireEvent.click(screen.getByRole("button", { name: /tree/i }));
    fireEvent.pointerDown(screen.getByRole("button", { name: "Catalogue view and actions" }), { button: 0, ctrlKey: false });
    fireEvent.click(await screen.findByRole("menuitem", { name: "Select hosts for job launch" }));
    fireEvent.click(screen.getByRole("button", { name: "Select visible" }));
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenCalledWith(expect.objectContaining({ search: "serial", limit: 50000, filters: undefined })));
    await screen.findByText("1 selected");
    fireEvent.click(screen.getByRole("button", { name: /table/i }));
    await act(async () => { await client.invalidateQueries({ queryKey: [...CONNECTION_TARGETS_QUERY_KEY, "ranked-search"] }); });
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ search: "serial", offset: 0, filters: { status: ["active"] } }), expect.any(AbortSignal)));
  });

  it("ignores a late search page after the query changes", async () => {
    let resolveOld!: (page: { items: typeof targetA[]; total: number; limit: number; offset: number }) => void;
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA, targetB], total: 2, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockImplementation((query) => query.search === "old" ? new Promise(resolve => { resolveOld = resolve; }) : Promise.resolve({ items: [targetB], total: 1, limit: 50, offset: 0 }));
    renderWorkspace({}, true, "/connections?q=old");
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenCalledWith(expect.objectContaining({ search: "old" }), expect.any(AbortSignal)));
    const signal = mocks.listConnectionTargetPage.mock.calls[0]?.[1] as AbortSignal;
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "new" } });
    expect(await screen.findByText("router-b")).toBeInTheDocument();
    expect(signal.aborted).toBe(true);
    await act(async () => { resolveOld({ items: [targetA], total: 1, limit: 50, offset: 0 }); await Promise.resolve(); });
    expect(screen.queryByText("router-a")).not.toBeInTheDocument();
    expect(screen.getByText("router-b")).toBeInTheDocument();
  });

  it("keeps the session viewer mounted and opens the inspector from a ranked hit", async () => {
    mocks.viewMode = "cards";
    mocks.mobile = true;
    mocks.sessionTabs = [{ id: "session-fixture", hostId: "host-a", hostName: "router-a", protocol: "ssh", status: "connected", websocketUrl: "/api/v1/ws/ssh/session-fixture" }];
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA], total: 1, limit: 100, offset: 0 });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [targetA], total: 1, limit: 50, offset: 0 });
    renderWorkspace({}, true, "/connections?q=serial");
    const viewer = await screen.findByRole("textbox", { name: "Preserved SSH viewer" });
    fireEvent.click(await screen.findByRole("button", { name: "Select target router-a" }));
    expect(await screen.findByRole("dialog", { name: "router-a" })).toBeInTheDocument();
    expect(screen.getByTestId("viewer-session-fixture")).toContainElement(viewer);
    expect(mocks.openSession).not.toHaveBeenCalled();
  });

  it("dispatches catalogue requests directly with groupOrder without a blocking list-fields round-trip", async () => {
    const save = vi.fn();
    mocks.useSetting.mockImplementation((key: string, fallback: unknown) => ({ value: fallback, setValue: key === "inventory.display.ordering" ? save : vi.fn(), isLoading: false }));
    mocks.listConnectionTargets.mockResolvedValue({
      items: [targetA],
      total: 1,
      limit: 1,
      offset: 0,
      ordering: [{ field: "site.cf_code", direction: "desc" }, { field: "name", direction: "asc" }],
    });
    renderWorkspace();
    await waitFor(() => expect(mocks.listConnectionTargets).toHaveBeenCalled());
    expect(mocks.listInventoryFields).not.toHaveBeenCalled();
    expect(mocks.listConnectionTargets).toHaveBeenCalledWith(
      expect.objectContaining({
        ordering: undefined,
        groupOrder: ["region", "site", "role", "deviceType"],
      }),
      expect.any(AbortSignal),
    );
    expect(save).not.toHaveBeenCalled();
  });

  it("defers the full-catalogue fetch in table view until a consumer requests it", async () => {
    mocks.viewMode = "table";
    mocks.listConnectionTargetPage.mockResolvedValue({
      items: [targetA],
      total: 1,
      limit: 50,
      offset: 0,
      ordering: [{ field: "name", direction: "asc" }],
    });
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA, targetB], total: 2, limit: 2, offset: 0 });
    renderWorkspace();
    expect(await screen.findByText("router-a")).toBeInTheDocument();
    expect(mocks.listInventoryFields).not.toHaveBeenCalled();
    expect(mocks.listConnectionTargetPage).toHaveBeenCalledTimes(1);
    expect(mocks.listConnectionTargets).not.toHaveBeenCalled();

    // Opening a column filter popover triggers full-catalogue hydration.
    fireEvent.click(screen.getByRole("button", { name: /filter.*status/i }));
    await waitFor(() => expect(mocks.listConnectionTargets).toHaveBeenCalledTimes(1));
  });

  it("uses URL ordering across view changes and includes it in the query identity", async () => {
    const ordering = [{ field: "role", direction: "desc", category_value_ids: ["00000000-0000-0000-0000-000000000001"] }];
    mocks.useSetting.mockImplementation((key: string, fallback: unknown) => ({
      value: key === "inventory.display.ordering" ? { contexts: { connections: [{ field: "name", direction: "desc" }] } } : key === "connections.workspace.filters" ? { viewMode: "tree", filters: {} } : fallback,
      setValue: vi.fn(), isLoading: false,
    }));
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA], total: 1, limit: 1, offset: 0, ordering });
    mocks.listConnectionTargetPage.mockResolvedValue({ items: [targetA], total: 1, limit: 50, offset: 0, ordering });
    const { client } = renderWorkspace({}, true, `/connections?ordering=${encodeURIComponent(JSON.stringify(ordering))}`);
    await waitFor(() => expect(mocks.listConnectionTargets).toHaveBeenCalled());
    expect(mocks.listInventoryFields).not.toHaveBeenCalled();
    expect(mocks.listConnectionTargets.mock.calls[0]?.[0]).toEqual(expect.objectContaining({
      ordering,
      groupOrder: ["region", "site", "role", "deviceType"],
    }));
    const expectedIdentity = JSON.stringify({ ordering, groupOrder: ["region", "site", "role", "deviceType"] });
    expect(client.getQueryCache().findAll({ queryKey: CONNECTION_TARGETS_QUERY_KEY }).some(query => query.queryKey.some(part => JSON.stringify(part) === JSON.stringify({ ordering: expectedIdentity })))).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: /cards/i }));
    fireEvent.click(screen.getByRole("button", { name: /table/i }));
    expect(mocks.listConnectionTargets.mock.calls.every(([query]) => JSON.stringify(query.ordering) === JSON.stringify(ordering))).toBe(true);
  });

  it("keeps an explicit empty URL ordering instead of applying the saved default", async () => {
    mocks.useSetting.mockImplementation((key: string, fallback: unknown) => ({ value: key === "inventory.display.ordering" ? { contexts: { connections: [{ field: "name", direction: "desc" }] } } : key === "connections.workspace.filters" ? { viewMode: "tree", filters: {} } : fallback, setValue: vi.fn(), isLoading: false }));
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA], total: 1, limit: 1, offset: 0, ordering: [] });
    renderWorkspace({}, true, "/connections?ordering=%5B%5D");
    await waitFor(() => expect(mocks.listConnectionTargets).toHaveBeenCalled());
    expect(mocks.listInventoryFields).not.toHaveBeenCalled();
    expect(mocks.listConnectionTargets.mock.calls[0]?.[0]).toEqual(expect.objectContaining({
      ordering: [],
      groupOrder: ["region", "site", "role", "deviceType"],
    }));
  });

  it("reveals URL hosts after loading and on back/forward without chasing refreshes", async () => {
    const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
    const result = { items: [targetA, targetB], total: 2, limit: 100, offset: 0 };
    let resolveHosts!: (value: typeof result) => void;
    const pendingHosts = new Promise<typeof result>(resolve => { resolveHosts = resolve; });
    mocks.listConnectionTargets.mockReturnValue(pendingHosts);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    clients.add(client);
    function Fixture() {
      const navigate = useNavigate();
      return <>
        <button onClick={() => void navigate("/connections?host=host-b")}>Other host</button>
        <button onClick={() => void navigate("/connections?host=host-b", { replace: true })}>Same host link</button>
        <button onClick={() => void navigate(-1)}>Previous link</button>
        <button onClick={() => void navigate(1)}>Next link</button>
        <ConnectionsWorkspace />
      </>;
    }
    render(<QueryClientProvider client={client}><MemoryRouter initialEntries={["/connections?host=host-a"]}><TooltipProvider><Fixture /></TooltipProvider></MemoryRouter></QueryClientProvider>);
    expect(scroll).not.toHaveBeenCalled();
    const revealed = () => {
      const element = scroll.mock.contexts.at(-1);
      return element instanceof Element ? element.textContent : null;
    };
    await act(async () => { resolveHosts(result); await pendingHosts; });
    await waitFor(() => expect(revealed()).toContain("router-a"));
    const other = screen.getByRole("button", { name: "Other host" });
    fireEvent.click(other);
    await waitFor(() => expect(revealed()).toContain("router-b"));
    const beforeSameLink = scroll.mock.calls.length;
    fireEvent.click(screen.getByRole("button", { name: "Same host link" }));
    await waitFor(() => expect(scroll).toHaveBeenCalledTimes(beforeSameLink + 1));
    fireEvent.click(screen.getByRole("button", { name: "Previous link" }));
    await waitFor(() => expect(revealed()).toContain("router-a"));
    fireEvent.click(screen.getByRole("button", { name: "Next link" }));
    await waitFor(() => expect(revealed()).toContain("router-b"));
    const calls = scroll.mock.calls.length;
    mocks.listConnectionTargets.mockResolvedValue({ ...result, items: [targetA, { ...targetB, primaryIp: "192.0.2.8" }] });
    await act(async () => { await client.invalidateQueries({ queryKey: CONNECTION_TARGETS_QUERY_KEY }); });
    expect(scroll).toHaveBeenCalledTimes(calls);
    scroll.mockRestore();
  }, 20000);

  it.each(["tenant", "site", "missing"] as const)("waits for saved tree configuration before resolving a %s group deep link", async type => {
    mocks.mobile = true;
    mocks.treeConfigLoading = true;
    const tenantId = "20000000-0000-0000-0000-000000000002";
    const siteId = "20000000-0000-0000-0000-000000000001";
    const host = { ...targetA, tenant: "Tenant A", tenantId, site: "Site A", siteId };
    mocks.listConnectionTargets.mockResolvedValue({ items: [host], total: 1, limit: 100, offset: 0 });
    const identity = serializeConnectionsGroupIdentity({
      type: type === "missing" ? "tenant" : type, path: type === "site" ? "site=Site A|" : "tenant=Tenant A|", anchor: host.id,
      entityId: type === "missing" ? "20000000-0000-0000-0000-000000000003" : type === "tenant" ? tenantId : siteId,
    });
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    clients.add(client);
    function Fixture() {
      const [, setSettled] = useState(false);
      return <><button onClick={() => { mocks.treeOrder = ["tenant"]; mocks.treeConfigLoading = false; setSettled(true); }}>Resolve tree configuration</button><ConnectionsWorkspace /></>;
    }
    render(<QueryClientProvider client={client}><MemoryRouter initialEntries={[`/connections?group=${encodeURIComponent(identity)}`]}><TooltipProvider><Fixture /></TooltipProvider></MemoryRouter></QueryClientProvider>);
    await waitFor(() => expect(mocks.listConnectionTargets).toHaveBeenCalled());
    await act(async () => { await new Promise<void>(resolve => requestAnimationFrame(() => resolve())); });
    await act(async () => { await new Promise<void>(resolve => requestAnimationFrame(() => resolve())); });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Resolve tree configuration" }));
    if (type === "missing") {
      await act(async () => { await new Promise<void>(resolve => requestAnimationFrame(() => resolve())); });
      mocks.listConnectionTargets.mockResolvedValue({ items: [{ ...host, tenantId: "20000000-0000-0000-0000-000000000003" }], total: 1, limit: 100, offset: 0 });
      await act(async () => { await client.invalidateQueries({ queryKey: CONNECTION_TARGETS_QUERY_KEY }); });
      await act(async () => { await new Promise<void>(resolve => requestAnimationFrame(() => resolve())); });
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    } else {
      expect(await screen.findByRole("dialog", { name: type === "tenant" ? "Tenant A" : "router-a" })).toBeInTheDocument();
    }
  });

  it("opens a host deep link without waiting for saved tree configuration", async () => {
    mocks.mobile = true;
    mocks.treeConfigLoading = true;
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA], total: 1, limit: 100, offset: 0 });
    renderWorkspace({}, true, "/connections?host=host-a");
    expect(await screen.findByRole("dialog", { name: "router-a" })).toBeInTheDocument();
  });

  it("restores a renamed group by UUID after editor return and refresh, but not an ordinary return", async () => {
    mocks.mobile = true;
    mocks.workspaceFilters = { site: ["DC-1"] };
    const siteId = "20000000-0000-0000-0000-000000000001";
    const targets = (site: string) => ({ items: [{ ...targetA, site, siteId }], total: 1, limit: 100, offset: 0 });
    let currentSite = "DC-1";
    mocks.listConnectionTargets.mockImplementation((query: { facets?: { site?: string[] } }) => {
      const matches = !query.facets?.site?.length || query.facets.site.includes(currentSite);
      return Promise.resolve(matches ? targets(currentSite) : { items: [], total: 0, limit: 100, offset: 0 });
    });
    const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
    clients.add(client);
    function Fixture() {
      const location = useLocation();
      const navigate = useNavigate();
      const visible = location.pathname === "/connections";
      const returnTo = new URLSearchParams(location.search).get("return") ?? "/connections";
      return <>
        <output data-testid="lifecycle-url">{location.pathname}{location.search}</output>
        <button onClick={() => void navigate("/other")}>Leave workspace</button>
        <button onClick={() => void navigate("/connections")}>Ordinary return</button>
        <button onClick={() => void navigate("/connections?group=invalid")}>Invalid identity</button>
        <button onClick={() => void navigate("/connections?host=missing")}>Missing identity</button>
        <button onClick={() => void navigate(`/editor?return=${encodeURIComponent(location.pathname + location.search)}`)}>Open editor</button>
        <button onClick={() => void navigate(returnTo)}>Save or cancel</button>
        <ConnectionsWorkspace visible={visible} />
      </>;
    }
    const mount = (entry: string) => render(<QueryClientProvider client={client}><MemoryRouter initialEntries={[entry]}><TooltipProvider><Fixture /></TooltipProvider></MemoryRouter></QueryClientProvider>);
    const view = mount("/connections?fixture=kept");
    fireEvent.click(await screen.findByRole("button", { name: /^DC-1/ }));
    expect(mocks.listConnectionTargets).toHaveBeenCalledWith(expect.objectContaining({ facets: expect.objectContaining({ site: ["DC-1"] }) }), expect.any(AbortSignal));
    await screen.findByRole("dialog", { name: "DC-1" });
    const source = screen.getByTestId("lifecycle-url").textContent ?? "";
    expect(source).toContain("fixture=kept");
    expect(new URL(source, "http://localhost").searchParams.get("group")).toBeTruthy();
    fireEvent.click(screen.getByText("Ordinary return"));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "DC-1" })).not.toBeInTheDocument());
    expect(screen.getByTestId("lifecycle-url")).toHaveTextContent("/connections");
    fireEvent.click(await screen.findByRole("button", { name: /^DC-1/ }));
    await screen.findByRole("dialog", { name: "DC-1" });
    fireEvent.click(screen.getByText("Invalid identity"));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "DC-1" })).not.toBeInTheDocument());
    fireEvent.click(await screen.findByRole("button", { name: /^DC-1/ }));
    await screen.findByRole("dialog", { name: "DC-1" });
    fireEvent.click(screen.getByText("Missing identity"));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "DC-1" })).not.toBeInTheDocument());
    fireEvent.click(await screen.findByRole("button", { name: /^DC-1/ }));
    await screen.findByRole("dialog", { name: "DC-1" });
    fireEvent.click(screen.getByText("Open editor"));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "DC-1" })).not.toBeInTheDocument());
    currentSite = "DC-renamed";
    mocks.listConnectionTargets.mockClear();
    await act(async () => { await client.invalidateQueries({ queryKey: CONNECTION_TARGETS_QUERY_KEY }); });
    expect(mocks.listConnectionTargets).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Save or cancel" }));
    await screen.findByRole("dialog", { name: "DC-renamed" });
    expect(mocks.listConnectionTargets.mock.calls.some(([query]) => query.facets === undefined)).toBe(true);
    expect(mocks.listConnectionTargets).toHaveBeenCalledWith(expect.objectContaining({ facets: expect.objectContaining({ site: ["DC-1"] }) }), expect.any(AbortSignal));
    expect(await screen.findByText("No targets match your search or filters")).toBeInTheDocument();
    fireEvent.click(screen.getByText("Leave workspace"));
    fireEvent.click(screen.getByRole("button", { name: "Ordinary return" }));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "DC-renamed" })).not.toBeInTheDocument());
    view.unmount();
    mocks.listConnectionTargets.mockResolvedValue(targets("DC-renamed"));
    mount(source);
    await screen.findByRole("dialog", { name: "DC-renamed" });
  }, 20000);
  const sessionA: LiveSession = { id: "session-a", hostId: "host-a", hostName: "router-a", protocol: "ssh", status: "connected", websocketUrl: "/api/v1/ws/ssh/session-a" };
  const sessionB: LiveSession = { ...sessionA, id: "session-b", hostId: "host-b", hostName: "router-b", websocketUrl: "/api/v1/ws/ssh/session-b" };
  function configureInspector(sessions: LiveSession[] = [], preferences: Record<string, unknown> = {}) {
    mocks.viewMode = "table";
    mocks.mobile = true;
    mocks.sessionTabs = sessions;
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA, targetB], total: 2, limit: 100, offset: 0 });
    mocks.useSetting.mockImplementation(function useReactiveSetting(key: string, fallback: unknown) {
      const initial = Object.hasOwn(preferences, key) ? preferences[key]
        : key === "connections.workspace.filters" ? { viewMode: "table", filters: {} }
        : key === "connections.workspace.panel" && sessions.length ? { showPanel: true, expanded: true, dockPosition: "bottom", sizes: { bottom: 320, right: 640 }, activeSession: { sessionId: sessions[0]!.id, hostId: sessions[0]!.hostId, protocol: sessions[0]!.protocol } }
          : fallback;
      const [value, setValue] = useState(initial);
      return { value, setValue, isLoading: false };
    });
  }
  it("uses configured geometry for grouped desktop detach and keeps tabs until the shell opens it", async () => {
    configureInspector([sessionA, sessionB]);
    mocks.desktop = true;
    let finish!: () => void;
    mocks.desktopInvoke.mockReturnValue(new Promise<void>(resolve => { finish = resolve; }));
    renderWorkspace();
    await screen.findByTestId("viewer-session-a");
    fireEvent.pointerDown(screen.getByRole("button", { name: "Session and panel actions" }), { button: 0, ctrlKey: false });
    fireEvent.click(screen.getByRole("menuitem", { name: "Open all tabs in a new window" }));
    expect(mocks.desktopInvoke).toHaveBeenCalledWith("open_detached_window", expect.objectContaining({
      path: "/connections/detached-group?ids=session-a,session-b", handoff: null,
      size: { width: 1280, height: 800 }, layout: { rows: 2, columns: 3 }, userScope: "user-1", monitorId: "display-1",
    }));
    expect(screen.getByTestId("viewer-session-a")).toBeInTheDocument();
    await act(async () => { finish(); await Promise.resolve(); });
    await waitFor(() => expect(screen.queryByTestId("viewer-session-a")).not.toBeInTheDocument());
  });
  it("keeps grouped sessions when desktop window creation fails", async () => {
    configureInspector([sessionA, sessionB]);
    mocks.desktop = true;
    mocks.desktopInvoke.mockRejectedValue(new Error("window unavailable"));
    renderWorkspace();
    await screen.findByTestId("viewer-session-a");
    fireEvent.pointerDown(screen.getByRole("button", { name: "Session and panel actions" }), { button: 0, ctrlKey: false });
    fireEvent.click(screen.getByRole("menuitem", { name: "Open all tabs in a new window" }));
    await waitFor(() => expect(mocks.notify).toHaveBeenCalledWith("error", expect.anything(), expect.objectContaining({ description: "window unavailable" })));
    expect(screen.getByTestId("viewer-session-a")).toBeInTheDocument();
  });
  it("applies configured geometry to grouped browser windows", async () => {
    configureInspector([sessionA, sessionB]);
    const popup = {} as Window;
    const open = vi.spyOn(window, "open").mockReturnValue(popup);
    try {
      renderWorkspace();
      await screen.findByTestId("viewer-session-a");
      fireEvent.pointerDown(screen.getByRole("button", { name: "Session and panel actions" }), { button: 0, ctrlKey: false });
      fireEvent.click(screen.getByRole("menuitem", { name: "Open all tabs in a new window" }));
      expect(open).toHaveBeenCalledWith("/connections/detached-group?ids=session-a,session-b", "_blank", expect.stringMatching(/^popup=yes,width=\d+,height=\d+$/));
      expect(popup.__PIPING_DETACHED_GROUP_HANDOFF__).toHaveLength(2);
      await waitFor(() => expect(screen.queryByTestId("viewer-session-a")).not.toBeInTheDocument());
    } finally {
      open.mockRestore();
    }
  });
  it("closes a host card on same-path navigation without closing its live viewer", async () => {
    configureInspector([sessionA]);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
    clients.add(client);
    function Fixture() {
      const navigate = useNavigate();
      return <><button onClick={() => void navigate("/connections")}>Sidebar Connections</button><ConnectionsWorkspace /></>;
    }
    render(<QueryClientProvider client={client}><MemoryRouter initialEntries={["/connections?host=host-a"]}><TooltipProvider><Fixture /></TooltipProvider></MemoryRouter></QueryClientProvider>);
    const viewer = await screen.findByTestId("viewer-session-a");
    await screen.findByRole("dialog", { name: "router-a" });
    fireEvent.click(screen.getByText("Sidebar Connections"));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "router-a" })).not.toBeInTheDocument());
    expect(screen.getByTestId("viewer-session-a")).toBe(viewer);
    expect(mocks.closeSession).not.toHaveBeenCalled();
  });
  async function openConnectionSection() {
    const dialog = await screen.findByRole("dialog", { name: "router-a" });
    const toggle = within(dialog).getByRole("button", { name: "Connections" });
    if (toggle.getAttribute("aria-expanded") === "false") fireEvent.click(toggle);
    return dialog;
  }

  it("warms table connection actions on row intent before opening the inspector", async () => {
    configureInspector();
    renderWorkspace();
    const name = await screen.findByText("router-a", { selector: "td *" });
    expect(mocks.getConnectionLaunchOptions).not.toHaveBeenCalled();
    fireEvent.pointerEnter(name.closest("tr")!);
    await waitFor(() => expect(mocks.getConnectionLaunchOptions).toHaveBeenCalledOnce());
    expect(screen.queryByRole("dialog", { name: "router-a" })).not.toBeInTheDocument();
    expect(mocks.openSession).not.toHaveBeenCalled();
  });

  it("launches the inspected host once and reports an out-of-set rejection without fallback", async () => {
    configureInspector();
    const hostId = "11111111-1111-4111-8111-111111111111";
    mocks.listConnectionTargets.mockResolvedValue({ items: [{ ...targetA, id: hostId }], total: 1, limit: 100, offset: 0 });
    mocks.getTargetPlaybookAssignments.mockResolvedValue({ items: [{ assignment: { id: "assignment", name: "Collect", job_template_id: "job", enabled: true, executable: true }, job_template: { id: "job", enabled: true, name: "Collect", options: { extra_vars: {} }, inventory: { kind: "managed", target_set_id: "set" } } }] });
    const { ApiError } = await import("@/shared/api/client");
    mocks.launchJobTemplate.mockRejectedValue(new ApiError({ status: 422, code: "VALIDATION_ERROR", message: "outside inventory" }));
    renderWorkspace({}, true, `/connections?host=${hostId}`);
    const dialog = await screen.findByRole("dialog", { name: "router-a" });
    const section = await within(dialog).findByRole("button", { name: "Playbooks" });
    expect(section).toHaveAttribute("aria-expanded", "false");
    expect(mocks.getTargetPlaybookAssignments).not.toHaveBeenCalled();
    fireEvent.click(section);
    fireEvent.click(await within(dialog).findByRole("button", { name: "Collect" }));
    await waitFor(() => expect(mocks.launchJobTemplate).toHaveBeenCalledOnce());
    expect(mocks.launchJobTemplate).toHaveBeenCalledWith("job", { target_ids: [hostId], metadata: { source: "connections.host_assignment", target_count: 1 } });
    await waitFor(() => expect(mocks.notify).toHaveBeenCalledWith("error", expect.stringMatching(/selected|inventory/i), { source: "playbooks" }));
    expect(mocks.launchJobTemplate).toHaveBeenCalledOnce();
  }, 15000);

  it("closes details after a new session succeeds, retains the selected row and preserves existing viewers", async () => {
    configureInspector([sessionB]);
    mocks.getConnectionLaunchOptions.mockResolvedValue({ protocols: [{ protocol: "ssh", accounts: [{ entryId: "saved", kind: "shared", label: "Operator", username: "qa", requiresInput: false }] }] });
    mocks.openSession.mockResolvedValue({ session: { id: "session-new", hostId: "host-a", protocol: "ssh" }, proxy: { websocketUrl: "/api/v1/ws/ssh/session-new" } });
    renderWorkspace({}, true, "/connections?host=host-a");
    const existingViewer = await screen.findByTestId("viewer-session-b");
    const dialog = await openConnectionSection();
    fireEvent.click(await within(dialog).findByRole("button", { name: "SSH Operator" }));
    await screen.findByTestId("viewer-session-new");
    expect(screen.queryByRole("dialog", { name: "router-a" })).not.toBeInTheDocument();
    expect(screen.getByTestId("viewer-session-b")).toBe(existingViewer);
    expect(screen.getByText("router-a", { selector: "td *" }).closest("tr")).toHaveClass("bg-primary/6");
  }, 15000);

  function configurePreferredLaunch(ssh: boolean) {
    configureInspector([], {
      "connections.open_in_new_tab": { enabled: false, protocols: { ssh, rdp: false, vnc: false } },
      "connections.window.width": 777,
      "connections.window.height": 555,
    });
    mocks.getConnectionLaunchOptions.mockResolvedValue({ protocols: [{ protocol: "ssh", accounts: [{ entryId: "saved", kind: "shared", label: "Operator", username: "qa", requiresInput: false }] }] });
    mocks.openSession.mockResolvedValue({ session: { id: "session-new", hostId: "host-a", protocol: "ssh" }, proxy: { websocketUrl: "/api/v1/ws/ssh/session-new" } });
  }

  async function launchPreferredSsh() {
    renderWorkspace({}, true, "/connections?host=host-a");
    const dialog = await openConnectionSection();
    fireEvent.click(await within(dialog).findByRole("button", { name: "SSH Operator" }));
    await waitFor(() => expect(mocks.openSession).toHaveBeenCalledWith({ hostId: "host-a", protocol: "ssh", entryId: "saved" }));
  }

  it("preferred detached launch uses the SSH override and custom browser geometry", async () => {
    configurePreferredLaunch(true);
    const popup = { closed: false, document: { title: "" }, location: { href: "" }, opener: null } as unknown as Window;
    const open = vi.spyOn(window, "open").mockReturnValue(popup);
    const width = vi.spyOn(window.screen, "availWidth", "get").mockReturnValue(1920);
    const height = vi.spyOn(window.screen, "availHeight", "get").mockReturnValue(1080);
    try {
      await launchPreferredSsh();
      await waitFor(() => expect(popup.location.href).toBe("/connections/detached/session-new"));
      expect(open).toHaveBeenCalledOnce();
      expect(open).toHaveBeenCalledWith("about:blank", "_blank", "popup=yes,width=777,height=555");
      expect(screen.queryByTestId("viewer-session-new")).not.toBeInTheDocument();
    } finally { open.mockRestore(); width.mockRestore(); height.mockRestore(); }
  }, 15000);

  it("preferred detached launch stays inline with inherited disabled flags", async () => {
    configurePreferredLaunch(false);
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    try {
      await launchPreferredSsh();
      expect(await screen.findByTestId("viewer-session-new")).toBeInTheDocument();
      expect(open).not.toHaveBeenCalled();
    } finally { open.mockRestore(); }
  }, 15000);

  it("preferred detached launch passes custom size and device placement to desktop", async () => {
    configurePreferredLaunch(true);
    mocks.desktop = true;
    mocks.deviceOffset = { x: 31, y: 47 };
    mocks.desktopInvoke.mockResolvedValue(undefined);
    await launchPreferredSsh();
    await waitFor(() => expect(mocks.desktopInvoke).toHaveBeenCalledWith("open_detached_window", expect.objectContaining({
      path: "/connections/detached/session-new",
      size: { width: 777, height: 555 },
      layout: { rows: 2, columns: 3 },
      userScope: "user-1",
      monitorId: "display-1",
      offset: { x: 31, y: 47 },
    })));
    expect(screen.queryByTestId("viewer-session-new")).not.toBeInTheDocument();
  }, 15000);

  it("launches an unplaced map target directly without opening details or replacing an existing viewer", async () => {
    mocks.viewMode = "map";
    mocks.sessionTabs = [sessionB];
    mocks.mapSites.mockResolvedValue([]);
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA, targetB], total: 2, limit: 100, offset: 0 });
    mocks.getConnectionLaunchOptions.mockResolvedValue({ protocols: [{ protocol: "ssh", accounts: [{ entryId: "saved", kind: "shared", label: "Operator", username: "qa", requiresInput: false }] }] });
    mocks.openSession.mockResolvedValue({ session: { id: "session-new", hostId: "host-a", protocol: "ssh" }, proxy: { websocketUrl: "/api/v1/ws/ssh/session-new" } });
    renderWorkspace();
    fireEvent.click(await screen.findByRole("button", { name: "Unplaced targets (2)" }));
    expect(screen.queryByTestId("quick-access-host-a")).not.toBeInTheDocument();
    fireEvent.pointerEnter(screen.getByRole("button", { name: /router-a/ }).closest("li")!);
    const action = await screen.findByTestId("quick-access-host-a");
    fireEvent.pointerDown(action, { button: 0, ctrlKey: false });
    fireEvent.click(await screen.findByRole("menuitem", { name: /SSH.*Operator/ }));
    expect(screen.queryByRole("complementary", { name: "router-a" })).not.toBeInTheDocument();
    expect(screen.queryByRole("dialog", { name: "router-a" })).not.toBeInTheDocument();
    await screen.findByTestId("viewer-session-new");
    expect(mocks.openSession).toHaveBeenCalled();
    expect(mocks.closeSession).not.toHaveBeenCalled();
  }, 15000);

  it("offers the same connection-button placement setting from the table view", async () => {
    mocks.viewMode = "table";
    renderWorkspace();
    const actions = await screen.findByRole("button", { name: "Catalogue view and actions" });
    fireEvent.pointerDown(actions, { button: 0, ctrlKey: false });
    fireEvent.click(await screen.findByRole("menuitem", { name: "Host list settings" }));

    const dialog = await screen.findByRole("dialog", { name: "Host list settings" });
    expect(within(dialog).getByRole("button", { name: "In the list on hover" })).toHaveAttribute("aria-pressed", "true");
    expect(within(dialog).getByRole("button", { name: "Only in the host card" })).toBeInTheDocument();
  });

  it("loads the table but does not offer quick connections while placement preferences are unresolved", async () => {
    mocks.viewMode = "table";
    mocks.treeConfigLoading = true;
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA], total: 1, limit: 50, offset: 0 });
    renderWorkspace();

    const row = (await screen.findByText(targetA.name)).closest("tr")!;
    expect(row).toBeInTheDocument();
    fireEvent.pointerEnter(row);

    expect(mocks.getConnectionLaunchOptions).not.toHaveBeenCalled();
    expect(screen.queryByTestId("quick-access-host-a")).not.toBeInTheDocument();
  });

  it("keeps host inspection available but disables quick actions and settings after a cold preference failure", async () => {
    mocks.viewMode = "table";
    mocks.treeConfigConfirmed = false;
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA], total: 1, limit: 50, offset: 0 });
    renderWorkspace();
    const row = (await screen.findByText(targetA.name)).closest("tr")!;
    fireEvent.pointerEnter(row);
    expect(screen.queryByTestId("quick-access-host-a")).not.toBeInTheDocument();
    expect(mocks.getConnectionLaunchOptions).not.toHaveBeenCalled();
    fireEvent.pointerDown(screen.getByRole("button", { name: "Catalogue view and actions" }), { button: 0, ctrlKey: false });
    expect(await screen.findByRole("menuitem", { name: "Host list settings" })).toHaveAttribute("data-disabled");
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    fireEvent.click(within(row).getByText(targetA.name));
    expect(await screen.findByRole("complementary", { name: targetA.name })).toBeInTheDocument();
  });

  it("foregrounds an existing tab and hides details without disconnecting", async () => {
    configureInspector([sessionA, sessionB]);
    mocks.mobile = false;
    renderWorkspace({}, true, "/connections?host=host-a");
    await screen.findByRole("complementary", { name: "router-a" });
    const viewer = screen.getByTestId("viewer-session-b");
    fireEvent.click(screen.getByRole("tab", { name: /router-b/ }));
    await waitFor(() => expect(screen.queryByRole("complementary", { name: "router-a" })).not.toBeInTheDocument());
    expect(screen.getByTestId("viewer-session-b")).toBe(viewer);
    expect(mocks.openSession).not.toHaveBeenCalled();
    expect(mocks.closeSession).not.toHaveBeenCalled();
  });

  it("preserves existing sessions when options fail and launches the authoritative account after retry", async () => {
    configureInspector([sessionA, sessionB]);
    mocks.getConnectionLaunchOptions.mockRejectedValue(new Error("launch options unavailable"));
    mocks.openSession.mockResolvedValue({ session: { id: "session-new", hostId: "host-a", protocol: "ssh" }, proxy: { websocketUrl: "/api/v1/ws/ssh/session-new" } });
    renderWorkspace({}, true, "/connections?host=host-a");
    const viewer = await screen.findByTestId("viewer-session-a");
    const otherViewer = screen.getByTestId("viewer-session-b");
    const dialog = await openConnectionSection();
    expect(await within(dialog).findByRole("alert")).toHaveTextContent("Unable to load connection options.");
    expect(within(dialog).queryByRole("button", { name: /^SSH/ })).not.toBeInTheDocument();
    expect(mocks.openSession).not.toHaveBeenCalled();
    expect(mocks.closeSession).not.toHaveBeenCalled();
    expect(screen.getByTestId("viewer-session-a")).toBe(viewer);
    expect(screen.getByTestId("viewer-session-b")).toBe(otherViewer);

    mocks.getConnectionLaunchOptions.mockResolvedValue({ protocols: [{ protocol: "ssh", accounts: [{ entryId: "saved", kind: "shared", label: "Operator", username: "qa", requiresInput: false }] }] });
    fireEvent.click(within(dialog).getByRole("button", { name: "Retry" }));
    fireEvent.click(await within(dialog).findByRole("button", { name: "SSH Operator" }));
    await screen.findByTestId("viewer-session-new");
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "router-a" })).not.toBeInTheDocument());
    expect(screen.getByTestId("viewer-session-a")).toBe(viewer);
    expect(screen.getByTestId("viewer-session-b")).toBe(otherViewer);
    expect(mocks.openSession).toHaveBeenCalledOnce();
    expect(mocks.openSession).toHaveBeenCalledWith({ hostId: "host-a", protocol: "ssh", entryId: "saved" });
    expect(mocks.closeSession).not.toHaveBeenCalled();
  }, 15000);

  it("opens the active session's target instead of a different selected catalogue row", async () => {
    configureInspector([sessionB]);
    renderWorkspace({}, true, "/connections?host=host-a");
    const dialog = await screen.findByRole("dialog", { name: "router-a" });
    fireEvent.click(within(dialog).getByRole("button", { name: "Close" }));
    fireEvent.pointerDown(within(screen.getByTestId("session-workspace")).getByRole("button", { name: "Session and panel actions" }), { button: 0, ctrlKey: false });
    fireEvent.click(screen.getByRole("menuitem", { name: "Details" }));
    expect(await screen.findByRole("dialog", { name: "router-b" })).toBeInTheDocument();
    expect(mocks.closeSession).not.toHaveBeenCalled();
  });

  it("keeps selection after close and does not reopen a consumed deep link on a catalogue refresh", async () => {
    configureInspector();
    const { client } = renderWorkspace({}, true, "/connections?host=host-a");
    const dialog = await screen.findByRole("dialog", { name: "router-a" });
    expect(screen.getByText("router-a", { selector: "td *" }).closest("tr")).toHaveClass("bg-primary/6");
    fireEvent.click(within(dialog).getByRole("button", { name: "Close" }));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "router-a" })).not.toBeInTheDocument());
    await act(async () => { await client.invalidateQueries({ queryKey: CONNECTION_TARGETS_QUERY_KEY }); });
    expect(screen.queryByRole("dialog", { name: "router-a" })).not.toBeInTheDocument();
    expect(screen.getByText("router-a", { selector: "td *" }).closest("tr")).toHaveClass("bg-primary/6");
  });

  it("selection lifecycle refreshes the closed selection without focus or reveal and clears removed hosts", async () => {
    configureInspector();
    const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
    const { client } = renderWorkspace({}, true, "/connections?host=host-a&view=table");
    const dialog = await screen.findByRole("dialog", { name: "router-a" });
    fireEvent.click(within(dialog).getByRole("button", { name: "Close" }));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "router-a" })).not.toBeInTheDocument());
    const focus = screen.getByRole("textbox");
    focus.focus();
    const scrollCount = scroll.mock.calls.length;
    mocks.listConnectionTargets.mockResolvedValue({ items: [{ ...targetA, name: "router-renamed" }, targetB], total: 2, limit: 100, offset: 0 });
    await act(async () => { await client.invalidateQueries({ queryKey: CONNECTION_TARGETS_QUERY_KEY }); });
    expect((await screen.findByText("router-renamed", { selector: "td *" })).closest("tr")).toHaveClass("bg-primary/6");
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(focus).toHaveFocus();
    expect(scroll).toHaveBeenCalledTimes(scrollCount);
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetB], total: 1, limit: 100, offset: 0 });
    await act(async () => { await client.invalidateQueries({ queryKey: CONNECTION_TARGETS_QUERY_KEY }); });
    await waitFor(() => expect(screen.queryByText("router-renamed", { selector: "td *" })).not.toBeInTheDocument());
    expect(screen.getByText("router-b", { selector: "td *" }).closest("tr")).not.toHaveClass("bg-primary/6");
    mocks.listConnectionTargets.mockResolvedValue({ items: [targetA, targetB], total: 2, limit: 100, offset: 0 });
    await act(async () => { await client.invalidateQueries({ queryKey: CONNECTION_TARGETS_QUERY_KEY }); });
    expect((await screen.findByText("router-a", { selector: "td *" })).closest("tr")).not.toHaveClass("bg-primary/6");
    scroll.mockRestore();
  });

  it("selection lifecycle treats revisited dismissal entries and ordinary navigation as new locations", async () => {
    configureInspector();
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    clients.add(client);
    function Navigation() {
      const navigate = useNavigate();
      const location = useLocation();
      const [visible, setVisible] = useState(true);
      return <>
        <button onClick={() => void navigate("/connections?host=host-b&view=table")}>Go B</button>
        <button onClick={() => void navigate("/connections?host=host-a&view=table")}>Go A</button>
        <button onClick={() => void navigate("/connections?host=missing&view=table")}>Missing host</button>
        <button onClick={() => void navigate("/connections?group=invalid&view=table")}>Invalid group</button>
        <button onClick={() => void navigate("/connections?view=table")}>Ordinary</button>
        <button onClick={() => void navigate(-1)}>Back selection</button>
        <button onClick={() => void navigate(1)}>Forward selection</button>
        <button onClick={() => setVisible(!visible)}>Toggle workspace</button>
        <output data-testid="selection-url">{location.search}</output>
        <output data-testid="selection-state">{(location.state as { retained?: string } | null)?.retained}</output>
        <ConnectionsWorkspace visible={visible} />
      </>;
    }
    render(<QueryClientProvider client={client}><MemoryRouter initialEntries={[{ pathname: "/connections", search: "?host=host-a&view=table", state: { retained: "context" } }]}><TooltipProvider><Navigation /></TooltipProvider></MemoryRouter></QueryClientProvider>);
    const row = (name: string) => screen.getByText(name, { selector: "td *" }).closest("tr");
    const close = async (name: string) => {
      const dialog = await screen.findByRole("dialog", { name });
      fireEvent.click(within(dialog).getByRole("button", { name: "Close" }));
      await waitFor(() => expect(screen.queryByRole("dialog", { name })).not.toBeInTheDocument());
    };
    await close("router-a");
    expect(screen.getByTestId("selection-url")).toHaveTextContent("view=table");
    expect(screen.getByTestId("selection-url")).not.toHaveTextContent("host=");
    expect(screen.getByTestId("selection-state")).toHaveTextContent("context");
    expect(row("router-a")).toHaveClass("bg-primary/6");
    fireEvent.click(screen.getByRole("button", { name: "Go B" }));
    await close("router-b");
    expect(row("router-b")).toHaveClass("bg-primary/6");
    fireEvent.click(screen.getByRole("button", { name: "Back selection" }));
    await waitFor(() => expect(row("router-b")).not.toHaveClass("bg-primary/6"));
    expect(row("router-a")).not.toHaveClass("bg-primary/6");
    fireEvent.click(screen.getByRole("button", { name: "Forward selection" }));
    await waitFor(() => expect(row("router-b")).not.toHaveClass("bg-primary/6"));
    fireEvent.click(screen.getByRole("button", { name: "Go B" }));
    await close("router-b");
    fireEvent.click(screen.getByRole("button", { name: "Ordinary" }));
    await waitFor(() => expect(row("router-b")).not.toHaveClass("bg-primary/6"));
    fireEvent.click(screen.getByRole("button", { name: "Go B" }));
    await close("router-b");
    fireEvent.click(screen.getByRole("button", { name: "Toggle workspace" }));
    fireEvent.click(screen.getByRole("button", { name: "Toggle workspace" }));
    await waitFor(() => expect(row("router-b")).not.toHaveClass("bg-primary/6"));
  });

  it.each(["/connections?host=missing", "/connections?group=invalid"])("selection lifecycle clears on invalid destination %s", async destination => {
    configureInspector();
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    clients.add(client);
    function Navigation() {
      const navigate = useNavigate();
      return <><button onClick={() => void navigate(destination)}>Navigate invalid</button><ConnectionsWorkspace /></>;
    }
    render(<QueryClientProvider client={client}><MemoryRouter initialEntries={["/connections?host=host-a"]}><TooltipProvider><Navigation /></TooltipProvider></MemoryRouter></QueryClientProvider>);
    const navigate = screen.getByRole("button", { name: "Navigate invalid" });
    await screen.findByRole("dialog", { name: "router-a" });
    fireEvent.click(navigate);
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "router-a" })).not.toBeInTheDocument());
    expect(screen.getByText("router-a", { selector: "td *" }).closest("tr")).not.toHaveClass("bg-primary/6");
  });

  it.each([
    ["object", { retained: "context" }],
    ["array", ["context", 2]],
    ["string", "context"],
    ["number", 42],
    ["null", null],
    ["caller field", { connectionsDismissal: "caller", retained: true }],
  ])("selection lifecycle preserves %s router state, query and hash on close", async (_name, state) => {
    configureInspector();
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    clients.add(client);
    function Navigation() {
      const location = useLocation();
      return <><output data-testid="location-state">{JSON.stringify(location.state)}</output><output data-testid="location-url">{location.search}{location.hash}</output><ConnectionsWorkspace /></>;
    }
    render(<QueryClientProvider client={client}><MemoryRouter initialEntries={[{ pathname: "/connections", search: "?host=host-a&view=table", hash: "#retained", state }]}><TooltipProvider><Navigation /></TooltipProvider></MemoryRouter></QueryClientProvider>);
    const dialog = await screen.findByRole("dialog", { name: "router-a" });
    fireEvent.click(within(dialog).getByRole("button", { name: "Close" }));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "router-a" })).not.toBeInTheDocument());
    expect(screen.getByTestId("location-state").textContent).toBe(JSON.stringify(state));
    expect(screen.getByTestId("location-url").textContent).toBe("?view=table#retained");
    expect(screen.getByText("router-a", { selector: "td *" }).closest("tr")).toHaveClass("bg-primary/6");
  });

  it("selection lifecycle lets an intervening navigation win before the pending frame", async () => {
    configureInspector();
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    clients.add(client);
    function Navigation() {
      const navigate = useNavigate();
      return <><button onClick={() => void navigate("/connections?host=host-b")}>Go B</button><button onClick={() => void navigate("/connections?view=table")}>Go ordinary</button><ConnectionsWorkspace /></>;
    }
    render(<QueryClientProvider client={client}><MemoryRouter initialEntries={["/connections?host=host-a"]}><TooltipProvider><Navigation /></TooltipProvider></MemoryRouter></QueryClientProvider>);
    const goB = screen.getByRole("button", { name: "Go B" });
    const ordinary = screen.getByRole("button", { name: "Go ordinary" });
    await screen.findByRole("dialog", { name: "router-a" });
    fireEvent.click(goB);
    fireEvent.click(ordinary);
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    expect(screen.getByText("router-a", { selector: "td *" }).closest("tr")).not.toHaveClass("bg-primary/6");
    expect(screen.getByText("router-b", { selector: "td *" }).closest("tr")).not.toHaveClass("bg-primary/6");
  });

  it("selection lifecycle restores A and B on real back and forward", async () => {
    configureInspector();
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    clients.add(client);
    function Navigation() {
      const navigate = useNavigate();
      return <>
        <button onClick={() => void navigate("/connections?host=host-b")}>Go B</button>
        <button onClick={() => void navigate(-1)}>Back</button>
        <button onClick={() => void navigate(1)}>Forward</button>
        <ConnectionsWorkspace />
      </>;
    }
    render(<QueryClientProvider client={client}><MemoryRouter initialEntries={["/connections?host=host-a"]}><TooltipProvider><Navigation /></TooltipProvider></MemoryRouter></QueryClientProvider>);
    const goB = screen.getByRole("button", { name: "Go B" });
    const back = screen.getByRole("button", { name: "Back" });
    const forward = screen.getByRole("button", { name: "Forward" });
    await screen.findByRole("dialog", { name: "router-a" });
    fireEvent.click(goB);
    await screen.findByRole("dialog", { name: "router-b" });
    fireEvent.click(back);
    await screen.findByRole("dialog", { name: "router-a" });
    fireEvent.click(forward);
    await screen.findByRole("dialog", { name: "router-b" });
  });

  it("selection lifecycle opens a deep link after StrictMode effect replay", async () => {
    configureInspector();
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    clients.add(client);
    render(<StrictMode><QueryClientProvider client={client}><MemoryRouter initialEntries={["/connections?host=host-a"]}><TooltipProvider><ConnectionsWorkspace /></TooltipProvider></MemoryRouter></QueryClientProvider></StrictMode>);
    expect(await screen.findByRole("dialog", { name: "router-a" })).toBeInTheDocument();
    expect(screen.getByText("router-a", { selector: "td *" }).closest("tr")).toHaveClass("bg-primary/6");
  });

  it("leaves details open when a credential prompt is canceled or a connection fails", async () => {
    configureInspector();
    mocks.getConnectionLaunchOptions.mockResolvedValue({ protocols: [{ protocol: "ssh", accounts: [{ entryId: "input", kind: "shared", label: "Operator", username: "qa", requiresInput: true }] }] });
    mocks.openSession.mockRejectedValue(new Error("connection failed"));
    renderWorkspace({}, true, "/connections?host=host-a");
    const inspector = await openConnectionSection();
    fireEvent.click(await within(inspector).findByRole("button", { name: "SSH Operator" }));
    const password = await screen.findByLabelText(/Password/);
    const prompt = password.closest('[role="dialog"]')!;
    fireEvent.click(within(prompt as HTMLElement).getByRole("button", { name: "Cancel" }));
    expect(await screen.findByRole("dialog", { name: "router-a" })).toBeInTheDocument();
    fireEvent.click(within(screen.getByRole("dialog", { name: "router-a" })).getByRole("button", { name: "SSH Operator" }));
    const nextPassword = await screen.findByLabelText(/Password/);
    fireEvent.change(nextPassword, { target: { value: "test-input" } });
    fireEvent.click(within(nextPassword.closest('[role="dialog"]') as HTMLElement).getByRole("button", { name: /Connect/ }));
    await waitFor(() => expect(mocks.openSession).toHaveBeenCalledOnce());
    expect(await within(nextPassword.closest('[role="dialog"]') as HTMLElement).findByRole("alert")).toBeInTheDocument();
    expect(inspector).toBeInTheDocument();
  }, 15000);

  it.each(["tree", "cards", "table"])("owns one shared canvas for ordinary %s browsing and retains its search across view changes", async mode => {
    mocks.viewMode = mode;
    const { container } = renderWorkspace();
    const search = screen.getByRole("textbox");
    expect(search.closest('[data-slot="page-layout"]')).not.toBeNull();
    expect(container.querySelectorAll('[data-slot="page-layout"]')).toHaveLength(1);
    fireEvent.change(search, { target: { value: "retained query" } });
    fireEvent.click(screen.getByRole("button", { name: mode === "cards" ? "Table" : "Cards" }));
    expect(screen.getByRole("textbox")).toHaveValue("retained query");
    expect(container.querySelectorAll('[data-slot="page-layout"]')).toHaveLength(1);
    await screen.findByText("No targets match your search or filters");
  });

  it("reports whether the filter panel is collapsed or expanded", () => {
    renderWorkspace();

    const toggle = screen.getByRole("button", { name: "Filters" });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByTestId("connections-filters")).toBeNull();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByTestId("connections-filters")).toBeInTheDocument();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByTestId("connections-filters")).toBeNull();
  });

  it("keeps a failed public preset save retryable through the workspace callback", async () => {
    mocks.realFilters = true;
    mocks.listConnectionTargets.mockResolvedValue({ items: [{ id: "host-a", name: "router-a", targetKind: "device", status: "active" }], total: 1, limit: 100, offset: 0 });
    mocks.createPublicConnectionFilterPreset.mockRejectedValueOnce(new Error("server failure")).mockResolvedValueOnce({});
    renderWorkspace();
    await screen.findByText("router-a");
    fireEvent.click(screen.getByRole("button", { name: "Filters" }));
    fireEvent.click(screen.getByRole("button", { name: "active" }));
    fireEvent.click(screen.getByRole("button", { name: "Save filter" }));
    const dialog = screen.getByRole("dialog", { name: "Save filter" });
    fireEvent.change(within(dialog).getByLabelText(/Filter name/), { target: { value: "Team" } });
    fireEvent.click(within(dialog).getByLabelText("Public"));
    fireEvent.click(within(dialog).getByRole("button", { name: "Save filter" }));
    expect(await within(dialog).findByRole("alert")).toHaveTextContent("Could not save filter");
    expect(within(dialog).getByLabelText(/Filter name/)).toHaveValue("Team");
    expect(within(dialog).getByLabelText("Public")).toBeChecked();
    expect(within(dialog).getByText("1 selected")).toBeInTheDocument();
    fireEvent.click(within(dialog).getByRole("button", { name: "Save filter" }));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Save filter" })).not.toBeInTheDocument());
    expect(mocks.createPublicConnectionFilterPreset).toHaveBeenCalledTimes(2);
    expect(mocks.createPublicConnectionFilterPreset.mock.calls[1]![0]).toEqual({ name: "Team", filters: expect.objectContaining({ status: ["active"] }) });
  }, 20000);

  it("opens a visible table row without an outside-filter warning or full catalogue", async () => {
    mocks.viewMode = "table";
    const host = { id: "host-a", name: "router-a", targetKind: "device" };
    mocks.listConnectionTargetPage.mockImplementation((query) => Promise.resolve({
      items: query.offset === 0 ? [host] : [{ id: "host-b", name: "router-b", targetKind: "device" }],
      total: 51, limit: 50, offset: query.offset,
    }));
    renderWorkspace();
    fireEvent.click(await screen.findByText("router-a"));
    expect(await screen.findByRole("complementary", { name: "router-a" })).toBeInTheDocument();
    expect(screen.queryByText("The selected item is outside the current filters.")).not.toBeInTheDocument();
    expect(mocks.listConnectionTargets).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    await screen.findByText("router-b");
    expect(mocks.listConnectionTargetPage).toHaveBeenCalledWith(expect.objectContaining({ offset: 50 }), expect.any(AbortSignal));
    expect(screen.queryByText("The selected item is outside the current filters.")).not.toBeInTheDocument();
  }, 20000);

  it("paginates the filtered table through the shared table controls", async () => {
    mocks.viewMode = "table";
    const items = Array.from({ length: 51 }, (_, index) => ({ id: `host-${index}`, name: `host-${index}`, targetKind: "device" }));
    mocks.listConnectionTargets.mockResolvedValue({ items, total: items.length, limit: 100, offset: 0 });
    renderWorkspace();
    expect(await screen.findByText("host-0")).toBeInTheDocument();
    expect(screen.queryByText("host-50")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    expect(await screen.findByText("host-50")).toBeInTheDocument();
    expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ limit: 50, offset: 50 }), expect.any(AbortSignal));
    expect(screen.queryByText("host-0")).toBeNull();
  });

  it("uses the saved page size and persists a change across remounts", async () => {
    mocks.viewMode = "table";
    let savedPageSize = 100;
    mocks.useSetting.mockImplementation(function useReactiveSetting(key: string, fallback: unknown) {
      const [pageSize, setPageSize] = useState(savedPageSize);
      if (key === "table.page_size") {
        return {
          value: pageSize,
          setValue: (value: number) => { savedPageSize = value; setPageSize(value); },
          isLoading: false,
        };
      }
      return {
        value: key === "connections.workspace.filters"
          ? { viewMode: mocks.viewMode, filters: mocks.workspaceFilters }
          : fallback,
        setValue: vi.fn(),
        isLoading: false,
      };
    });
    const items = Array.from({ length: 101 }, (_, index) => ({ id: `host-${index}`, name: `host-${index}`, targetKind: "device" }));
    mocks.listConnectionTargets.mockResolvedValue({ items, total: items.length, limit: 101, offset: 0 });

    const first = renderWorkspace();
    expect(await screen.findByText("1–100 of 101")).toBeInTheDocument();
    expect(screen.getByRole("combobox", { name: "Rows per page" })).toHaveValue("100");
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    expect(await screen.findByText("101–101 of 101")).toBeInTheDocument();
    fireEvent.change(screen.getByRole("combobox", { name: "Rows per page" }), { target: { value: "50" } });
    expect(await screen.findByText("1–50 of 101")).toBeInTheDocument();
    first.unmount();

    renderWorkspace();
    expect(await screen.findByText("1–50 of 101")).toBeInTheDocument();
    expect(screen.getByRole("combobox", { name: "Rows per page" })).toHaveValue("50");
  });

  it("retains bulk checks across pages and selects all filtered results, not only the page", async () => {
    mocks.viewMode = "table";
    const items = Array.from({ length: 70 }, (_, index) => ({ id: `host-${index}`, name: `${index < 60 ? "match" : "other"}-${index}`, targetKind: "device" }));
    mocks.listConnectionTargets.mockImplementation((params?: { search?: string }) => {
      const search = params?.search;
      const result = search ? items.filter((item) => item.name.includes(search)) : items;
      return Promise.resolve({ items: result, total: result.length, limit: 100, offset: 0 });
    });
    renderWorkspace();
    await screen.findByText("match-0");
    fireEvent.pointerDown(screen.getByRole("button", { name: "Catalogue view and actions" }), { button: 0, ctrlKey: false });
    fireEvent.click(await screen.findByRole("menuitem", { name: "Select hosts for job launch" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "Select row host-0" }));
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    fireEvent.click(await screen.findByRole("checkbox", { name: "Select row host-50" }));
    expect(screen.getByText("2 selected")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Previous page" }));
    expect(await screen.findByRole("checkbox", { name: "Select row host-0" })).toBeChecked();
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "match" } });
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenCalledWith(expect.objectContaining({ search: "match", offset: 0 }), expect.any(AbortSignal)));
    await screen.findByText("1–50 of 60");
    fireEvent.click(screen.getByRole("button", { name: "Select visible" }));
    expect(await screen.findByText("60 selected")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    expect(await screen.findByRole("checkbox", { name: "Select row host-59" })).toBeChecked();
  }, 20000);

  it("requests each server-sorted page without sorting or slicing it locally", async () => {
    mocks.viewMode = "table";
    const items = Array.from({ length: 51 }, (_, index) => ({ id: `host-${index}`, name: `host-${String(index).padStart(2, "0")}`, targetKind: "device" }));
    mocks.listConnectionTargets.mockImplementation((params?: { ordering?: { field: string; direction: string }[] }) => Promise.resolve({ items: params?.ordering?.some((key) => key.field === "name" && key.direction === "desc") ? [...items].reverse() : items, total: items.length, limit: 100, offset: 0 }));
    renderWorkspace();
    await screen.findByText("host-00");
    fireEvent.click(screen.getByRole("button", { name: /Name/i }));
    await waitFor(() => expect(mocks.listConnectionTargetPage).toHaveBeenCalledWith(expect.objectContaining({ ordering: expect.arrayContaining([{ field: "name", direction: "desc" }]) }), expect.any(AbortSignal)));
    expect(await screen.findByText("host-50")).toBeInTheDocument();
    expect(screen.queryByText("host-00")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    expect(await screen.findByText("host-00")).toBeInTheDocument();
  });

  it("does not mount or fetch the persisted map without Inventory read permission", async () => {
    mocks.viewMode = "map";
    mocks.canReadInventory = false;
    mocks.mapSites.mockClear();
    mocks.listConnectionTargets.mockResolvedValue({ items: [{ id: "router-fixture", name: "router-1", targetKind: "device" }], total: 1, limit: 100, offset: 0 });
    renderWorkspace();
    expect(await screen.findByText(/Map requires read access to Inventory/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Map" })).toBeNull();
    expect(mocks.mapSites).not.toHaveBeenCalled();
    expect(screen.getByRole("textbox").closest('[data-slot="page-layout"]')).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Cards" }));
    expect(screen.getByRole("button", { name: "Cards" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByRole("textbox").closest('[data-slot="page-layout"]')).not.toBeNull();
  });

  it.each(["tree", "cards", "table"])("shows a safe target-query error and retries the failed catalogue source in %s", async mode => {
    mocks.viewMode = mode;
    const activeQuery = mode === "table" ? mocks.listConnectionTargetPage : mocks.listConnectionTargets;
    activeQuery.mockRejectedValueOnce(new Error("private backend detail"));
    renderWorkspace();
    expect(await screen.findByRole("alert")).toHaveTextContent("Could not load connection targets");
    expect(screen.queryByText("private backend detail")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("No connection targets available")).toBeInTheDocument();
    expect(activeQuery).toHaveBeenCalledTimes(2);
  });

  it.each(["tree", "cards", "table"])("announces initial loading without showing empty setup in %s", async mode => {
    mocks.viewMode = mode;
    mocks.listConnectionTargets.mockImplementation(() => new Promise(() => {}));
    renderWorkspace();
    expect(await screen.findByRole("status")).toHaveTextContent("Loading connection targets");
    expect(screen.queryByText("No connection targets available")).toBeNull();
  });

  it.each(["tree", "cards", "table"])("offers the existing device and VM editors when empty in %s", async mode => {
    mocks.viewMode = mode;
    renderWorkspace();
    expect(await screen.findByRole("link", { name: "Add device" })).toHaveAttribute("href", expect.stringContaining("return=%2Fconnections"));
    expect(screen.getByRole("link", { name: "Add virtual machine" })).toHaveAttribute("href", expect.stringContaining("Virtual%20Machines"));
  });

  it.each(["tree", "cards", "table"])("normalizes whitespace search without hiding accessible targets in %s", async mode => {
    const height = vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(600);
    const width = vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockReturnValue(900);
    const clientWidth = vi.spyOn(Element.prototype, "clientWidth", "get").mockReturnValue(900);
    const clientHeight = vi.spyOn(Element.prototype, "clientHeight", "get").mockReturnValue(600);
    mocks.viewMode = mode;
    mocks.listConnectionTargets.mockResolvedValue({ items: [{ id: "router-fixture", name: "router-1", targetKind: "device" }], total: 1, limit: 100, offset: 0 });
    const { client } = renderWorkspace();
    expect((await screen.findAllByText("router-1")).length).toBeGreaterThan(0);
    const initialRequests = mocks.listConnectionTargets.mock.calls.length;
    const search = screen.getByRole("textbox");
    vi.useFakeTimers();
    try {
      for (const value of [" ", " router-1 "]) {
        fireEvent.change(search, { target: { value } });
        await act(async () => { await vi.advanceTimersByTimeAsync(DEFAULT_DEBOUNCE_MS + 1); });
        await act(async () => { await vi.advanceTimersByTimeAsync(1); });
        expect(screen.getAllByText("router-1").length).toBeGreaterThan(0);
        expect(search).toHaveValue(value);
        expect(screen.queryByText("No connection targets available")).toBeNull();
        expect(screen.queryByRole("link", { name: "Add device" })).toBeNull();
        expect(screen.queryByText("No targets match your search or filters")).toBeNull();
        if (value === " ") expect(mocks.listConnectionTargets).toHaveBeenCalledTimes(initialRequests);
      }
      if (mode === "table") {
        expect(mocks.listConnectionTargetPage).toHaveBeenLastCalledWith(expect.objectContaining({ search: "router-1" }), expect.any(AbortSignal));
        const query = client.getQueryCache().findAll({ queryKey: [...CONNECTION_TARGETS_QUERY_KEY, "ranked-search"] })
          .find(item => item.state.status === "success" && String(item.queryKey[3]).includes("router-1"));
        expect(query).toBeDefined();
      }
    } finally {
      vi.useRealTimers();
      height.mockRestore();
      width.mockRestore();
      clientWidth.mockRestore();
      clientHeight.mockRestore();
    }
  });

  it.each(["READ", "CREATE"])("explains missing inventory %s permission without inactive create controls", async action => {
    if (action === "READ") mocks.canReadInventory = false;
    else mocks.canInventory = false;
    renderWorkspace();
    expect(await screen.findByText(/You need permission to read and create/)).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: "Add device" })).toBeNull();
  });

  it("recognizes facet-only no matches and resets facets with search focus", async () => {
    renderWorkspace({ status: ["offline"] });
    expect(await screen.findByText("No targets match your search or filters")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Reset search and filters" }));
    expect(await screen.findByText("No connection targets available")).toBeInTheDocument();
    expect(screen.getByRole("textbox")).toHaveFocus();
    expect(screen.getByRole("button", { name: "Filters" })).toBeInTheDocument();
  });

  it("retains the mounted viewer during a failed background catalogue refresh", async () => {
    mocks.viewMode = "table";
    mocks.listConnectionTargets.mockResolvedValue({ items: [{ id: "host-fixture", name: "Cached target", targetKind: "device" }], total: 1, limit: 100, offset: 0 });
    mocks.sessionTabs = [{ id: "session-fixture", hostId: "host-fixture", hostName: "Fixture host",
      protocol: "ssh", status: "connected", websocketUrl: "/api/v1/ws/ssh/session-fixture" }];
    const { client } = renderWorkspace();
    const viewer = await screen.findByRole("textbox", { name: "Preserved SSH viewer" });
    expect(viewer.closest('[data-slot="page-layout"]')).toBeNull();
    await screen.findByText("Cached target");
    mocks.listConnectionTargets.mockRejectedValue(new Error("private stale failure"));
    await act(async () => { await client.invalidateQueries({ queryKey: CONNECTION_TARGETS_QUERY_KEY }); });
    expect(await screen.findByRole("alert")).toHaveTextContent("Previously loaded targets are shown");
    expect(screen.queryByText("No connection targets available")).toBeNull();
    expect(screen.getByText("Cached target")).toBeInTheDocument();
    expect(screen.getByRole("textbox", { name: "Preserved SSH viewer" })).toBe(viewer);
    expect(screen.queryByText("private stale failure")).toBeNull();
  });

  it("retries the failed filtered table source without refetching a successful base query", async () => {
    mocks.viewMode = "table";
    const { client } = renderWorkspace();
    await screen.findByText("No connection targets available");
    mocks.listConnectionTargetPage.mockRejectedValueOnce(new Error("filtered table denied"))
      .mockResolvedValue({ items: [], total: 0, limit: 0, offset: 0 });
    const search = screen.getByRole("textbox");
    fireEvent.change(search, { target: { value: "absent" } });
    expect(await screen.findByRole("alert")).toHaveTextContent("Could not load connection targets");
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("No targets match your search or filters")).toBeInTheDocument();
    expect(mocks.listConnectionTargets).not.toHaveBeenCalled();
    expect(mocks.listConnectionTargetPage).toHaveBeenCalledTimes(3);
    expect(mocks.listConnectionTargetPage.mock.calls[2]?.[0]).toEqual(expect.objectContaining({ search: "absent" }));
    expect(client.getQueryCache().findAll({ queryKey: CONNECTION_TARGETS_QUERY_KEY }).some((query) => query.state.status === "success")).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Reset search and filters" }));
    expect(search).toHaveFocus();
    expect(search).toHaveValue("");
  });

  it.each([true, false])("canonical workspace title registers only while visible=%s", visible => {
    renderWorkspace({}, visible);
    const title = within(screen.getByRole("banner")).queryByRole("heading", { level: 1, name: "Connections Workspace" });
    if (visible) expect(title).toBeInTheDocument();
    else expect(title).not.toBeInTheDocument();
  });

  it("returns from mobile SSH to targets and resumes the same viewer", async () => {
    mocks.mobileSession = true;
    mocks.sessionTabs = [{ id: "session-fixture", hostId: "host-fixture", hostName: "Fixture host",
      protocol: "ssh", status: "connected", websocketUrl: "/api/v1/ws/ssh/session-fixture" }];
    const panel = { showPanel: true, expanded: true, dockPosition: "bottom",
      sizes: { bottom: 140, right: 320 },
      activeSession: { sessionId: "session-fixture", hostId: "host-fixture", protocol: "ssh" } };
    mocks.useSetting.mockImplementation((key: string, fallback: unknown) => ({
      value: key === "connections.workspace.panel" ? panel : fallback,
      setValue: vi.fn(), isLoading: false,
    }));
    renderWorkspace();
    const viewer = await screen.findByRole("textbox", { name: "Preserved SSH viewer" });
    const workspace = screen.getByTestId("session-workspace");
    expect(workspace).not.toHaveClass("hidden");
    fireEvent.click(screen.getByRole("button", { name: "Back to connections" }));
    expect(workspace).toHaveClass("hidden");
    fireEvent.click(screen.getByRole("button", { name: /^(Show )?1 open tab$/ }));
    expect(workspace).not.toHaveClass("hidden");
    expect(screen.getByRole("textbox", { name: "Preserved SSH viewer" })).toBe(viewer);
  });

  it("Retry collects fresh credentials, cancels without mutation, and replaces only the original pane and tab", async () => {
    const a = { id: "session-a", hostId: "host-a", hostName: "SSH A", protocol: "ssh" as const, status: "failed" as const, websocketUrl: "/ssh/a" };
    const b = { ...a, id: "session-b", hostId: "host-b", hostName: "SSH B", status: "connected" as const };
    const vnc = { ...b, id: "session-vnc", hostId: "host-vnc", hostName: "VNC", protocol: "vnc" as const };
    mocks.sessionTabs = [a, b, vnc];
    const panel = { showPanel: true, expanded: true, dockPosition: "right", sizes: { bottom: 320, right: 640 }, activeSession: { sessionId: b.id, hostId: b.hostId, protocol: b.protocol },
      paneLayout: { root: { kind: "split", id: "split-2", direction: "horizontal", ratio: 0.4,
        first: { kind: "pane", id: "pane-1", sessionId: a.id }, second: { kind: "pane", id: "pane-2", sessionId: b.id } }, focusedPaneId: "pane-2", maximizedPaneId: null } };
    mocks.useSetting.mockImplementation(function useReactiveSetting(key: string, fallback: unknown) {
      const [value, setValue] = useState(key === "connections.workspace.panel" ? panel : fallback);
      return { value, setValue, isLoading: false };
    });
    mocks.getConnectionLaunchOptions.mockResolvedValue({ protocols: [{ protocol: "ssh", accounts: [{ entryId: "current-entry", kind: "shared", label: "Operator", username: "qa", requiresInput: true }] }] });
    mocks.openSession.mockResolvedValue({ session: { id: "session-new", hostId: a.hostId, protocol: "ssh" }, proxy: { websocketUrl: "/ssh/new" } });
    renderWorkspace();
    const viewerB = await screen.findByTestId("viewer-session-b");
    const viewerVnc = screen.getByTestId("viewer-session-vnc");
    fireEvent.click(screen.getByRole("button", { name: "Retry session-a" }));
    await screen.findByLabelText(/Password/);
    const firstDialog = screen.getByRole("dialog");
    expect(mocks.openSession).not.toHaveBeenCalled();
    expect(mocks.closeSession).not.toHaveBeenCalled();
    fireEvent.click(within(firstDialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    expect(screen.getByTestId("viewer-session-a")).toBeInTheDocument();
    expect(mocks.closeSession).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Retry session-a" }));
    await screen.findByLabelText(/Password/);
    const dialog = screen.getByRole("dialog");
    const password = crypto.randomUUID().slice(0, 8);
    fireEvent.change(within(dialog).getByLabelText(/Password/), { target: { value: password } });
    fireEvent.click(within(dialog).getByRole("button", { name: /Connect/ }));
    await screen.findByTestId("viewer-session-new");
    const request = mocks.openSession.mock.calls[0]?.[0] as { entryId?: string; credentials?: { password?: string } };
    expect(request.entryId).toBe("current-entry");
    expect(request.credentials?.password === password).toBe(true);
    expect(mocks.closeSession).toHaveBeenCalledExactlyOnceWith(a.id);
    expect(screen.getByRole("combobox", { name: "Session in pane 1" })).toHaveValue("session-new");
    expect(screen.getByRole("combobox", { name: "Session in pane 2" })).toHaveValue(b.id);
    expect(screen.getByTestId("viewer-session-b")).toBe(viewerB);
    expect(screen.getByTestId("viewer-session-vnc")).toBe(viewerVnc);
    const tabs = screen.getAllByRole("tab");
    expect(tabs).toHaveLength(2);
    expect(tabs[0]).toHaveAccessibleName("Work group · 2");
    expect(tabs[1]).toHaveAccessibleName(/VNC/);
    const paneOne = screen.getByRole("combobox", { name: "Session in pane 1" });
    expect(within(paneOne).getAllByRole("option").map(option => (option as HTMLOptionElement).value)).toEqual(["", "session-new", b.id, vnc.id]);
    mocks.getConnectionLaunchOptions.mockResolvedValue({ protocols: [{ protocol: "ssh", accounts: [{ entryId: "saved-entry", kind: "shared", label: "Operator", username: "qa", requiresInput: false }] }] });
    let resolveOpen!: (value: unknown) => void;
    mocks.openSession.mockReturnValueOnce(new Promise(resolve => { resolveOpen = resolve; }));
    fireEvent.click(screen.getByRole("button", { name: "Retry session-new" }));
    await waitFor(() => expect(mocks.openSession).toHaveBeenCalledTimes(2));
    fireEvent.change(screen.getByRole("combobox", { name: "Session in pane 1", hidden: true }), { target: { value: "" } });
    const tab = screen.getByRole("tab", { name: /SSH A/, hidden: true });
    fireEvent.click(within(tab.parentElement!).getByRole("button", { name: "Close session", hidden: true }));
    await act(async () => { resolveOpen({ session: { id: "orphan", hostId: a.hostId, protocol: "ssh" }, proxy: { websocketUrl: "/ssh/orphan" } }); await Promise.resolve(); });
    await waitFor(() => expect(mocks.closeSession).toHaveBeenCalledWith("orphan"));
    expect(screen.queryByTestId("viewer-orphan")).not.toBeInTheDocument();
    expect(screen.queryByTestId("viewer-session-new")).not.toBeInTheDocument();
    expect(screen.getByTestId("viewer-session-b")).toBe(viewerB);
  }, 15_000);

  it("does not restore a preferred session over an empty work group", async () => {
    mocks.sessionTabs = [{ id: "session-fixture", hostId: "host-fixture", hostName: "Fixture host",
      protocol: "ssh", status: "connected", websocketUrl: "/api/v1/ws/ssh/session-fixture" }];
    const panel = { showPanel: true, expanded: true, dockPosition: "right", sizes: { bottom: 320, right: 480 }, activeSession: null,
      paneLayout: { root: { kind: "split", id: "split-2", direction: "horizontal", ratio: 0.4,
        first: { kind: "pane", id: "pane-1", sessionId: null }, second: { kind: "pane", id: "pane-2", sessionId: null } },
        focusedPaneId: "pane-2", maximizedPaneId: null } };
    mocks.useSetting.mockImplementation((key: string, fallback: unknown) => ({
      value: key === "connections.workspace.panel" ? panel : fallback, setValue: vi.fn(), isLoading: false,
    }));
    renderWorkspace();
    expect(await screen.findByRole("tab", { name: "Work group · 0" })).toHaveAttribute("aria-selected", "true");
    expect(screen.getByRole("combobox", { name: "Session in pane 1" })).toHaveValue("");
    expect(screen.getByRole("combobox", { name: "Session in pane 2" })).toHaveValue("");
  });

  it("announces the active-filter count as part of the toggle purpose", () => {
    renderWorkspace({ status: ["online"], site: ["dc-1"] });

    const toggle = screen.getByRole("button", { name: "Filters (2 active)" });
    expect(screen.queryByRole("button", { name: "2" })).toBeNull();
    expect(within(toggle).getByText("2")).toHaveAttribute("aria-hidden", "true");
  });

  it("caps only the visual badge while announcing the exact active-filter count", () => {
    renderWorkspace({ status: Array.from({ length: 101 }, (_, index) => `status-${index}`) });

    const toggle = screen.getByRole("button", { name: "Filters (101 active)" });
    expect(within(toggle).getByText("99+")).toHaveAttribute("aria-hidden", "true");
  });
});
