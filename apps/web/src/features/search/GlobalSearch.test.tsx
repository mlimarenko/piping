import { useEffect, useRef } from "react";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter, Route, Routes, useLocation, useNavigate } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { components } from "@/shared/api/schema.gen";
import { RECORD_TYPE_LABEL_KEYS, resolveGlobalSearchDestination } from "@/app/search/destinations";
import { PermissionsProvider } from "@/shared/auth/permissions";
import type { CurrentUser } from "@/features/auth/api";
import i18n from "@/shared/i18n";
import { SETTING_DEFINITIONS } from "@/shared/settings/registry";
import { AllPermissions } from "@/test/permissions";
import { GlobalSearch } from "./GlobalSearch";
import { GlobalSearchDialog, type GlobalSearchDialogContract } from "./GlobalSearchDialog";
import type * as NavigationModule from "./navigation";
import type { SearchMetadataEntry } from "./navigation";
import type { ResolveSearchDestination } from "./types";

const mocks = vi.hoisted(() => ({
  fetch: vi.fn(),
  fields: vi.fn(),
  /** Metadata rows a test injects through the producer seam. */
  metadata: [] as SearchMetadataEntry[],
}));
vi.mock("@/shared/api/client", () => ({ API_BASE_URL: "", fetchWithSession: mocks.fetch }));
// The dialog reads its metadata from the producer; a test that needs an entry the
// current producer does not emit yet appends it here instead of mocking the dialog.
vi.mock("./navigation", async (importOriginal) => {
  const actual = await importOriginal<typeof NavigationModule>();
  return {
    ...actual,
    buildSearchMetadata: (input: Parameters<typeof actual.buildSearchMetadata>[0]) => [
      ...actual.buildSearchMetadata(input),
      ...mocks.metadata,
    ],
  };
});

type SearchResponse = components["schemas"]["SearchResponse"];
type SearchResult = components["schemas"]["SearchResult"];

function Controls() {
  const navigate = useNavigate();
  const location = useLocation();
  return <><button onClick={() => void navigate(-1)}>Back</button><output data-testid="url">{location.pathname}{location.search}</output></>;
}

/**
 * Stands in for a destination page that reveals its `?setting=` target and owns
 * focus afterwards, the way the settings catalog focuses the revealed control.
 */
function SettingsReveal() {
  const target = useRef<HTMLDivElement>(null);
  useEffect(() => { target.current?.focus(); }, []);
  return <div ref={target} tabIndex={-1} data-testid="revealed-setting" />;
}

const toDetail: ResolveSearchDestination = (result) =>
  result.identity.kind === "inventory"
    ? `/inventory/resources/Devices/${result.identity.object.object_id}`
    : `/access-control?tab=directory&section=users&search=${encodeURIComponent(result.identity.label)}`;

const typeOptions = [
  { token: "dcim.device", labelKey: "inventory.resources.entities.Devices.other" },
  { token: "dcim.site", labelKey: "inventory.resources.entities.Sites.other" },
  { token: "dcim.interface", labelKey: "inventory.resources.entities.Interfaces.other" },
  { token: "inventory.dataflow", labelKey: "dataflows.catalogFlows" },
  { token: "inventory.application", labelKey: "dataflows.catalogApplications" },
];

function dialogFor(resolve: ResolveSearchDestination) {
  return function TestGlobalSearchDialog(props: GlobalSearchDialogContract) {
    return <GlobalSearchDialog {...props} resolveDestination={resolve} inventoryTypeOptions={typeOptions} loadInventoryFields={mocks.fields} connectionsHref={(targetId) => `/connections?host=${encodeURIComponent(targetId)}`} recordKindLabels={RECORD_TYPE_LABEL_KEYS} />;
  };
}

const ScopedDialog = dialogFor(toDetail);

function mount(resolve: ResolveSearchDestination = toDetail, path = "/inventory/resources?entity=Devices") {
  render(<MemoryRouter initialEntries={[path]}><AllPermissions><Controls /><GlobalSearch dialogComponent={dialogFor(resolve)} /></AllPermissions></MemoryRouter>);
}

// Two principals with identical roles and no admin flag: the second one lost
// `READ:ACCESS` and is a different user, so only the canonical scope key can
// tell their authorization apart.
const SCOPE_A: CurrentUser = {
  id: "user-scope-a",
  username: "scope-a",
  email: "scope-a@example.test",
  roles: ["viewer"],
  capabilities: [
    { action: "READ", resourceType: "INVENTORY" },
    { action: "READ", resourceType: "USER" },
  ],
};

const SCOPE_B: CurrentUser = {
  id: "user-scope-b",
  username: "scope-b",
  email: "scope-b@example.test",
  roles: ["viewer"],
  capabilities: [{ action: "READ", resourceType: "INVENTORY" }],
};

const SCOPE_PATH = "/?entity=Devices&globalSearchOpen=1&globalSearch=router";

function mountWithScope(user: CurrentUser, path = SCOPE_PATH) {
  const tree = (next: CurrentUser) => (
    <MemoryRouter initialEntries={[path]}>
      <PermissionsProvider user={next}>
        <Controls />
        <GlobalSearch dialogComponent={ScopedDialog} />
      </PermissionsProvider>
    </MemoryRouter>
  );
  const view = render(tree(user));
  return { rerender: (next: CurrentUser) => view.rerender(tree(next)) };
}

function openSearch() {
  fireEvent.click(screen.getByRole("button", { name: "Search portal" }));
  return screen.getByRole("combobox", { name: "Search portal" });
}

/** The inventory filters live behind one disclosure; every filter check opens it. */
function expandFilters() {
  fireEvent.click(screen.getByRole("button", { name: i18n.t("globalSearch.filters") }));
}

function inventoryHit(name: string, id: string, target: string | null = null, objectType = "dcim.device"): SearchResult {
  return {
    category: "inventory",
    identity: { kind: "inventory", object: { object_type: objectType, object_id: id, label: name }, path: [{ object_type: "dcim.site", object_id: "site", label: "<Site>" }], connection_target_id: target },
    destination: { kind: "inventory_resource", entity: objectType },
    matches: [{ field: "name", label_key: "inventoryOrdering.fields.name", label: null, value: `<${name}>`, match_kind: "substring", source: "builtin", observed_at: null }],
  };
}

function recordHit(recordType: string, name: string, id: string, section: string | null = null): SearchResult {
  return {
    category: recordType.startsWith("access.") ? "access" : recordType.startsWith("integrations.") ? "integrations" : "automation",
    identity: { kind: "record", record_type: recordType, record_id: id, label: name },
    destination: { kind: "section", section, focus: name },
    matches: [{ field: "name", label_key: "", label: null, value: name, match_kind: "substring", source: "builtin" }],
  };
}

function accessHit(name: string): SearchResult {
  return {
    category: "access",
    identity: { kind: "record", record_type: "access.user", record_id: `user-${name}`, label: name },
    destination: { kind: "section", section: "access.users", focus: name },
    matches: [{ field: "name", label_key: "", label: null, value: name, match_kind: "substring", source: "builtin" }],
  };
}
function response(categories: SearchResponse["categories"], limit = 50, offset = 0): SearchResponse {
  return { categories, limit, offset };
}

function json(value: SearchResponse) {
  return { ok: true, json: () => Promise.resolve(value) };
}

function requestUrl(index: number) {
  const argument: unknown = mocks.fetch.mock.calls[index]?.[0];
  if (typeof argument !== "string") throw new Error(`Missing request URL at call ${index}`);
  return new URL(argument, "https://example.test");
}

function backendOptions() {
  return screen.getAllByRole("option")
    .filter((element) => element.hasAttribute("cmdk-item") && /^(inventory|access|integrations|automation|monitoring):/.test(element.getAttribute("data-value") ?? ""));
}

beforeEach(() => {
  mocks.fetch.mockReset();
  mocks.fields.mockReset();
  mocks.fields.mockResolvedValue({ fields: [] });
  mocks.metadata = [];
});

afterEach(async () => {
  await i18n.changeLanguage("en");
});

describe("GlobalSearch", () => {
  it("mounts one search surface, sends no request for a blank query and lists canonical pages", () => {
    mount();
    expect(screen.queryByRole("button", { name: "Search inventory" })).toBeNull();
    openSearch();
    expect(mocks.fetch).not.toHaveBeenCalled();
    expect(screen.getByRole("link", { name: "Resources" })).toHaveAttribute("href", "/inventory/resources");
    expect(screen.getByRole("dialog")).toBeInTheDocument();
  });

  it("separates error, retry, successful empty and an unavailable category", async () => {
    mocks.fetch
      .mockResolvedValueOnce({ ok: false })
      .mockResolvedValueOnce(json(response([{ category: "inventory", status: "ok", items: [], total: 0 }])))
      .mockResolvedValue(json(response([{ category: "inventory", status: "unavailable", items: [], total: 0 }])));
    mount();
    const input = openSearch();
    fireEvent.change(input, { target: { value: "zzzqq" } });
    expect(await screen.findByRole("alert")).toHaveTextContent("Object search failed.");
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("No results.")).toBeInTheDocument();
    fireEvent.change(input, { target: { value: "zzzqq2" } });
    expect(await screen.findByText("This category is temporarily unavailable.")).toBeInTheDocument();
    expect(screen.queryByText("No results.")).toBeNull();
  });

  it("renders a partial response as available rows plus an unavailable group", async () => {
    mocks.fetch.mockResolvedValue(json(response([
      { category: "inventory", status: "ok", items: [inventoryHit("Router", "1")], total: 1 },
      { category: "access", status: "unavailable", items: [], total: 0 },
    ])));
    mount();
    fireEvent.change(openSearch(), { target: { value: "zzz" } });
    expect(await screen.findByRole("link", { name: "Router" })).toBeInTheDocument();
    expect(screen.getByText("Some categories could not be searched.")).toBeInTheDocument();
    expect(screen.getByText("This category is temporarily unavailable.")).toBeInTheDocument();
    expect(screen.queryByText("No results.")).toBeNull();
  });

  it("keeps server order, renders safe text and exposes the connection target", async () => {
    mocks.fetch.mockResolvedValue(json(response([
      { category: "access", status: "ok", items: [accessHit("AccessSecond")], total: 1 },
      { category: "inventory", status: "ok", items: [inventoryHit("Second", "2", "target 2"), inventoryHit("First", "1")], total: 2 },
    ])));
    mount();
    fireEvent.change(openSearch(), { target: { value: "zzz" } });
    expect(await screen.findByRole("link", { name: "Second" })).toBeInTheDocument();
    expect(backendOptions().map((element) => element.getAttribute("data-value"))).toEqual([
      "access:access.user:user-AccessSecond",
      "inventory:dcim.device:2",
      "inventory:dcim.device:1",
    ]);
    expect(screen.getAllByText("<Site>")).toHaveLength(2);
    // The reason line wraps label and value in their own spans for highlighting,
    // so the assertion reads the whole row instead of one flat text node.
    expect(screen.getByRole("link", { name: "Second" }).closest('[role="option"]')).toHaveTextContent("Name: <Second>");
    expect(screen.getByRole("link", { name: "Show in connections" })).toHaveAttribute("href", "/connections?host=target%202");
    expect(screen.getByRole("link", { name: "Second" })).toHaveAttribute("href", "/inventory/resources/Devices/2");
  });

  it("renders an unavailable row instead of a fallback route when no canonical destination exists", async () => {
    mocks.fetch.mockResolvedValue(json(response([
      { category: "access", status: "ok", items: [accessHit("AccessSecond")], total: 1 },
    ])));
    mount(() => null);
    fireEvent.change(openSearch(), { target: { value: "zzz" } });
    expect(await screen.findByText("This destination is unavailable.")).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: "AccessSecond" })).toBeNull();
    expect(screen.getAllByText("AccessSecond").length).toBeGreaterThan(0);
  });

  it("distinguishes identical labels by record kind and inventory type without reordering", async () => {
    mocks.fetch.mockResolvedValue(json(response([
      { category: "access", status: "ok", items: [recordHit("access.user", "Admin", "u1"), recordHit("access.role", "Admin", "r1")], total: 2 },
      { category: "inventory", status: "ok", items: [inventoryHit("eth0", "if1", null, "dcim.interface"), inventoryHit("eth0", "dev1")], total: 2 },
    ])));
    mount();
    fireEvent.change(openSearch(), { target: { value: "admin" } });

    // Each result renders its label link and its match value; the two records
    // are distinguished by type caption, not by counting text nodes.
    expect(await screen.findAllByRole("link", { name: "Admin" })).toHaveLength(2);
    expect(screen.getByText("Users")).toBeInTheDocument();
    expect(screen.getByText("Roles")).toBeInTheDocument();
    expect(screen.getAllByText("eth0")).toHaveLength(2);
    const interfaceRow = screen.getAllByText("eth0")[0]?.closest("div");
    const deviceRow = screen.getAllByText("eth0")[1]?.closest("div");
    if (!interfaceRow || !deviceRow) throw new Error("Missing inventory result rows");
    expect(within(interfaceRow).getByText("Interfaces")).toBeInTheDocument();
    expect(within(deviceRow).getByText("Devices")).toBeInTheDocument();
    expect(screen.getAllByRole("link", { name: "Admin" })[0]).toHaveAttribute("href", "/access-control?tab=directory&section=users&search=Admin");
    expect(screen.getAllByRole("link", { name: "eth0" })[0]).toHaveAttribute("href", "/inventory/resources/Devices/if1");
    expect(screen.getAllByRole("link", { name: "eth0" })[1]).toHaveAttribute("href", "/inventory/resources/Devices/dev1");
    expect(backendOptions().map((element) => element.getAttribute("data-value"))).toEqual([
      "access:access.user:u1",
      "access:access.role:r1",
      "inventory:dcim.interface:if1",
      "inventory:dcim.device:dev1",
    ]);
  });

  it("captions known Dataflow catalog types from the catalog navigation labels", async () => {
    mocks.fetch.mockResolvedValue(json(response([
      { category: "inventory", status: "ok", items: [inventoryHit("Edge flow", "f1", null, "inventory.dataflow"), inventoryHit("Edge app", "a1", null, "inventory.application")], total: 2 },
    ])));
    mount((result) => result.identity.kind === "inventory" ? `/inventory/dataflows/${result.identity.object.object_id}/edit` : null);
    fireEvent.change(openSearch(), { target: { value: "edge" } });

    // Titles render through MatchHighlight, so the accessible name is the
    // stable value to assert on; the kind caption stays plain text.
    const flowRow = (await screen.findByRole("link", { name: "Edge flow" })).closest("div");
    const appRow = screen.getByRole("link", { name: "Edge app" }).closest("div");
    expect(flowRow).not.toBeNull();
    expect(appRow).not.toBeNull();
    expect(within(flowRow as HTMLElement).getByText("Flows")).toBeInTheDocument();
    expect(within(appRow as HTMLElement).getByText("Applications")).toBeInTheDocument();
    expect(within(flowRow as HTMLElement).queryByText("inventory.dataflow")).toBeNull();
    expect(screen.getByRole("link", { name: "Edge flow" })).toHaveAttribute("href", "/inventory/dataflows/f1/edit");
  });

  it("renders no kind caption or destination for an unknown inventory type", async () => {
    mocks.fetch.mockResolvedValue(json(response([
      { category: "inventory", status: "ok", items: [inventoryHit("Warp Core", "w1", null, "dcim.warpcore")], total: 1 },
    ])));
    mount((result, context) => result.identity.kind === "inventory" && result.identity.object.object_type === "dcim.warpcore" ? null : toDetail(result, context));
    fireEvent.change(openSearch(), { target: { value: "warp" } });

    expect(await screen.findByText("This destination is unavailable.")).toBeInTheDocument();
    // The unmatched parts of a highlighted title are separate text nodes, so the
    // full value lives in the row's shared hint rather than a native title.
    const unavailableRow = screen.getByText("This destination is unavailable.").closest("div.flex.w-full");
    expect(unavailableRow).not.toBeNull();
    expect(unavailableRow).not.toHaveAttribute("title");
    expect(unavailableRow!.querySelector("[title]")).toBeNull();
    expect(within(unavailableRow as HTMLElement).queryByText("Device")).toBeNull();
    expect(within(unavailableRow as HTMLElement).queryByText("Devices")).toBeNull();
  });

  it("translates record and inventory kind captions", async () => {
    await i18n.changeLanguage("ru");
    mocks.fetch.mockResolvedValue(json(response([
      { category: "access", status: "ok", items: [recordHit("access.user", "Админ", "u1"), recordHit("access.role", "Админ", "r1")], total: 2 },
      { category: "inventory", status: "ok", items: [inventoryHit("eth0", "if1", null, "dcim.interface"), inventoryHit("Поток", "fl1", null, "inventory.dataflow")], total: 2 },
    ])));
    mount();
    fireEvent.click(screen.getByRole("button", { name: "Поиск по порталу" }));
    fireEvent.change(screen.getByRole("combobox", { name: "Поиск по порталу" }), { target: { value: "zzz" } });

    expect(await screen.findByText("Пользователи")).toBeInTheDocument();
    expect(screen.getByText("Роли")).toBeInTheDocument();
    const interfaceRow = screen.getByText("eth0").closest("div");
    expect(interfaceRow).not.toBeNull();
    expect(within(interfaceRow as HTMLElement).getByText("Интерфейсы")).toBeInTheDocument();
    const flowRow = screen.getByText("Поток").closest("div");
    expect(flowRow).not.toBeNull();
    expect(within(flowRow as HTMLElement).getByText("Потоки")).toBeInTheDocument();
  });

  it("opens a named connection config profile read-only and captions its kind", async () => {
    mocks.fetch.mockResolvedValue(json(response([
      { category: "integrations", status: "ok", items: [recordHit("integrations.connection_config", "Windows RDP", "cc-2", "integrations.connection-configs")], total: 1 },
    ])));
    mount((result, context) => resolveGlobalSearchDestination(result, context));
    fireEvent.change(openSearch(), { target: { value: "rdp" } });
    const link = await screen.findByRole("link", { name: "Windows RDP" });
    expect(link).toHaveAttribute("href", "/connections/config/cc-2");
    expect(screen.getByText("Connection Config")).toBeInTheDocument();
  });

  it("captions a named connection config profile in Russian", async () => {
    await i18n.changeLanguage("ru");
    mocks.fetch.mockResolvedValue(json(response([
      { category: "integrations", status: "ok", items: [recordHit("integrations.connection_config", "Windows RDP", "cc-2", "integrations.connection-configs")], total: 1 },
    ])));
    mount((result, context) => resolveGlobalSearchDestination(result, context));
    fireEvent.click(screen.getByRole("button", { name: "Поиск по порталу" }));
    fireEvent.change(screen.getByRole("combobox", { name: "Поиск по порталу" }), { target: { value: "rdp" } });
    const link = await screen.findByRole("link", { name: "Windows RDP" });
    expect(link).toHaveAttribute("href", "/connections/config/cc-2");
    expect(screen.getByText("Конфигурации подключений")).toBeInTheDocument();
  });

  it("shows the successful empty state when no backend category is readable", async () => {
    mocks.fetch.mockResolvedValue(json(response([])));
    mount();
    const input = openSearch();
    fireEvent.change(input, { target: { value: "zzz-no-category" } });

    expect(await screen.findByText("No results.")).toBeInTheDocument();
    expect(screen.queryByText("This category is temporarily unavailable.")).toBeNull();
    expect(screen.queryByText("Access")).toBeNull();
    expect(screen.queryByText("Inventory")).toBeNull();

    fireEvent.change(input, { target: { value: "resources" } });
    expect(await screen.findByRole("link", { name: "Resources" })).toBeInTheDocument();
    expect(screen.queryByText("No results.")).toBeNull();
  });

  it("selects with the keyboard, restores the query on back and clears it", async () => {
    mocks.fetch.mockResolvedValue(json(response([{ category: "inventory", status: "ok", items: [inventoryHit("Keyboard", "3")], total: 1 }])));
    mount();
    const input = openSearch();
    fireEvent.change(input, { target: { value: "keyboard" } });
    await screen.findByRole("link", { name: "Keyboard" });
    fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(backendOptions()[0]).toHaveAttribute("aria-selected", "true");
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(screen.getByTestId("url")).toHaveTextContent("/inventory/resources/Devices/3"));
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByRole("combobox", { name: "Search portal" })).toHaveValue("keyboard");
    fireEvent.click(screen.getByRole("button", { name: "Clear" }));
    expect(screen.getByRole("combobox", { name: "Search portal" })).toHaveValue("");
    expect(screen.getByTestId("url")).toHaveTextContent("entity=Devices");
    expect(screen.getByRole("link", { name: "Resources" })).toBeInTheDocument();
  });

  it("aborts old requests and ignores late responses", async () => {
    let resolveOld!: (value: ReturnType<typeof json>) => void;
    mocks.fetch.mockImplementationOnce(() => new Promise((resolve) => { resolveOld = resolve; })).mockResolvedValueOnce(json(response([{ category: "inventory", status: "ok", items: [inventoryHit("Fresh", "2")], total: 1 }])));
    mount();
    const input = openSearch();
    fireEvent.change(input, { target: { value: "old" } });
    await waitFor(() => expect(mocks.fetch).toHaveBeenCalledTimes(1));
    const options: unknown = mocks.fetch.mock.calls[0]?.[1];
    if (typeof options !== "object" || options === null || !("signal" in options) || !(options.signal instanceof AbortSignal)) throw new Error("Missing request signal");
    const signal = options.signal;
    fireEvent.change(input, { target: { value: "new" } });
    expect(signal.aborted).toBe(true);
    expect(await screen.findByRole("link", { name: "Fresh" })).toBeInTheDocument();
    resolveOld(json(response([{ category: "inventory", status: "ok", items: [inventoryHit("Stale", "1")], total: 1 }])));
    await waitFor(() => expect(screen.queryByText("Stale")).toBeNull());
  });

  it("treats an invalid payload as an error state", async () => {
    mocks.fetch.mockResolvedValue({ ok: true, json: () => Promise.resolve({ categories: [{ category: "inventory", status: "ok", items: [{ category: "inventory" }], total: 1 }], limit: 50, offset: 0 }) });
    mount();
    fireEvent.change(openSearch(), { target: { value: "bad" } });
    expect(await screen.findByRole("alert")).toHaveTextContent("Object search failed.");
    expect(screen.queryByText("No results.")).toBeNull();
  });

  it("requests every canonical category with inventory refinements", async () => {
    mocks.fields.mockResolvedValue({ fields: [{ field: "metric_123", label: "CPU", label_key: "unused", value_type: "decimal", filterable: false, filter_operators: ["gte"] }, { field: "unavailable", label: "Unavailable", label_key: "unused", value_type: "string", filterable: true, filter_operators: [] }] });
    mocks.fetch.mockResolvedValue(json(response([])));
    mount();
    openSearch();
    expandFilters();
    fireEvent.change(screen.getByRole("combobox", { name: "Object type" }), { target: { value: "dcim.device" } });
    await screen.findByRole("option", { name: "CPU" });
    expect(screen.queryByRole("option", { name: "Unavailable" })).toBeNull();
    fireEvent.change(screen.getByRole("combobox", { name: "Filter field" }), { target: { value: "metric_123" } });
    fireEvent.change(screen.getByRole("spinbutton", { name: "Value" }), { target: { value: "12.5" } });
    await waitFor(() => expect(mocks.fetch).toHaveBeenCalledTimes(1));
    const url = requestUrl(0);
    expect(url.searchParams.get("categories")?.split(",")).toEqual(["inventory", "access", "integrations", "automation", "monitoring"]);
    expect(url.searchParams.get("types")).toBe("dcim.device");
    expect(url.searchParams.get("limit")).toBe("50");
    expect(url.searchParams.get("offset")).toBe("0");
    expect(url.searchParams.get("types")).toBe("dcim.device");
    expect(JSON.parse(url.searchParams.get("filters") ?? "null")).toEqual([{ field: "metric_123", op: "gte", value: 12.5 }]);
    expect(screen.getByTestId("url")).toHaveTextContent("entity=Devices");
    expect(screen.getByTestId("url")).toHaveTextContent("globalSearchType=dcim.device");
  });

  it("sends a canonical inventory type only, and omits types for the all-types choice", async () => {
    mocks.fetch.mockResolvedValue(json(response([])));
    mount();
    const input = openSearch();
    fireEvent.change(input, { target: { value: "router" } });
    await waitFor(() => expect(mocks.fetch).toHaveBeenCalledTimes(1));
    expect(requestUrl(0).searchParams.has("types")).toBe(false);
    expect(requestUrl(0).searchParams.get("categories")?.split(",")).toEqual(["inventory", "access", "integrations", "automation", "monitoring"]);
    expandFilters();
    fireEvent.change(screen.getByRole("combobox", { name: "Object type" }), { target: { value: "dcim.device" } });
    await waitFor(() => expect(mocks.fetch).toHaveBeenCalledTimes(2));
    expect(requestUrl(1).searchParams.get("types")).toBe("dcim.device");
  });

  it("drops a URL-carried legacy type instead of sending it", async () => {
    mocks.fetch.mockResolvedValue(json(response([])));
    mount(toDetail, "/?entity=Devices&globalSearchOpen=1&globalSearchType=device&globalSearch=router");
    await waitFor(() => expect(mocks.fetch).toHaveBeenCalledTimes(1));
    expect(requestUrl(0).searchParams.has("types")).toBe(false);
    expect(requestUrl(0).searchParams.getAll("types")).toEqual([]);
    expect(screen.getByRole("combobox", { name: "Object type" })).toHaveValue("");
    expect(screen.getByTestId("url")).not.toHaveTextContent("globalSearchType");
  });

  it("resets pagination when the query changes", async () => {
    mocks.fetch.mockResolvedValue(json(response([{ category: "inventory", status: "ok", items: [inventoryHit("Item", "1")], total: 100 }])));
    mount();
    const input = openSearch();
    fireEvent.change(input, { target: { value: "first" } });
    await screen.findByRole("link", { name: "Item" });
    fireEvent.click(screen.getByRole("button", { name: "Next" }));
    await waitFor(() => expect(mocks.fetch).toHaveBeenCalledTimes(2));
    expect(requestUrl(1).searchParams.get("offset")).toBe("50");
    fireEvent.change(input, { target: { value: "second" } });
    await waitFor(() => expect(mocks.fetch).toHaveBeenCalledTimes(3));
    expect(requestUrl(2).searchParams.get("offset")).toBe("0");
  });

  it("drops an unauthorized URL filter instead of querying the server", async () => {
    mocks.fields.mockResolvedValue({ fields: [] });
    mount(toDetail, "/?entity=Devices&globalSearchOpen=1&globalSearchType=dcim.device&globalSearchField=secret&globalSearchOperator=eq&globalSearchValue=true");
    await waitFor(() => expect(screen.getByTestId("url")).not.toHaveTextContent("globalSearchField"));
    expect(screen.queryByRole("combobox", { name: "Value" })).toBeNull();
    expect(mocks.fetch).not.toHaveBeenCalled();
  });

  it("opens from Ctrl+K, closes on Escape and restores the previous focus", async () => {
    mount();
    const before = screen.getByRole("button", { name: "Back" });
    before.focus();
    fireEvent.keyDown(window, { key: "k", ctrlKey: true });
    const dialog = await screen.findByRole("dialog");
    fireEvent.keyDown(dialog, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(before).toHaveFocus();
    expect(screen.getByTestId("url")).toHaveTextContent("entity=Devices");
    expect(screen.getByTestId("url")).not.toHaveTextContent("globalSearch");
  });

  it("hands focus to the revealed destination when a settings row closes the palette", async () => {
    mocks.fetch.mockResolvedValue(json(response([])));
    const pageSize = SETTING_DEFINITIONS.find((definition) => definition.key === "table.page_size");
    if (!pageSize) throw new Error("Missing table.page_size definition");
    render(<MemoryRouter initialEntries={["/inventory/resources?entity=Devices"]}>
      <AllPermissions>
        <Controls />
        <Routes><Route path="/user/settings" element={<SettingsReveal />} /></Routes>
        <GlobalSearch dialogComponent={ScopedDialog} />
      </AllPermissions>
    </MemoryRouter>);

    const trigger = screen.getByRole("button", { name: "Search portal" });
    const input = openSearch();
    fireEvent.change(input, { target: { value: i18n.t(pageSize.titleKey) } });
    fireEvent.click(await screen.findByRole("link", { name: i18n.t(pageSize.titleKey) }));

    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    const destination = new URL(String(screen.getByTestId("url").textContent), "https://example.test");
    expect(destination.pathname).toBe("/user/settings");
    expect(destination.searchParams.get("setting")).toBe("table.page_size");
    // The destination's reveal owns focus; closing through navigation must not
    // pull it back to the palette trigger.
    expect(screen.getByTestId("revealed-setting")).toHaveFocus();
    expect(trigger).not.toHaveFocus();
  });

  it("resolves settings and navigation rows through their canonical owners", async () => {
    mocks.fetch.mockResolvedValue(json(response([])));
    const pageSize = SETTING_DEFINITIONS.find((definition) => definition.key === "table.page_size");
    if (!pageSize) throw new Error("Missing table.page_size definition");
    mount();
    const input = openSearch();
    fireEvent.change(input, { target: { value: i18n.t(pageSize.titleKey) } });
    const settingLink = await screen.findByRole("link", { name: i18n.t(pageSize.titleKey) });
    const settingUrl = new URL(String(settingLink.getAttribute("href")), "https://example.test");
    expect(settingUrl.pathname).toBe("/user/settings");
    expect(settingUrl.searchParams.get("section")).toBe("data");
    expect(settingUrl.searchParams.get("setting")).toBe("table.page_size");
    expect(settingUrl.searchParams.get("entity")).toBe("Devices");
    fireEvent.change(input, { target: { value: i18n.t("navItems.resources") } });
    expect(await screen.findByRole("link", { name: i18n.t("navItems.resources") })).toHaveAttribute("href", "/inventory/resources");
  });

  it("opens a page-owned setting at its own reveal path and keeps an unresolved one unavailable", async () => {
    mocks.fetch.mockResolvedValue(json(response([])));
    mocks.metadata = [
      {
        category: "settings",
        id: "setting:page:sd-site_statuses",
        title: "Discovery site statuses",
        description: "Observability",
        destination: { path: "/observability?tab=discovery-settings&setting=sd-site_statuses", settingKey: "sd-site_statuses" },
        keywords: ["discovery"],
      },
      {
        category: "settings",
        id: "setting:page:orphan",
        title: "Orphan setting",
        description: "Observability",
        destination: { path: "", settingKey: "orphan" },
        keywords: ["orphan"],
      },
    ];
    mount();
    const input = openSearch();

    fireEvent.change(input, { target: { value: "discovery" } });
    const link = await screen.findByRole("link", { name: "Discovery site statuses" });
    // The owner's reveal path is used verbatim: no rebuilt URL, no extra parameters.
    expect(link).toHaveAttribute("href", "/observability?tab=discovery-settings&setting=sd-site_statuses");
    const settingsGroup = screen.getByRole("group", { name: i18n.t("globalSearch.categories.settings") });
    expect(within(settingsGroup).getByRole("link", { name: "Discovery site statuses" })).toBe(link);
    // Same row contract as every other settings entry.
    expect(link.closest('[role="option"]')).not.toBeNull();

    fireEvent.change(input, { target: { value: "orphan" } });
    expect(await screen.findByText("This destination is unavailable.")).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: "Orphan setting" })).toBeNull();
  });

  it("removes rendered rows and snippets of the previous scope before the new scope answers", async () => {
    mocks.fetch
      .mockResolvedValueOnce(json(response([{ category: "inventory", status: "ok", items: [inventoryHit("PriorScopeRow", "1")], total: 1 }])))
      .mockResolvedValueOnce(json(response([{ category: "inventory", status: "ok", items: [inventoryHit("CurrentScopeRow", "2")], total: 1 }])));
    const mounted = mountWithScope(SCOPE_A);
    expect(await screen.findByRole("link", { name: "PriorScopeRow" })).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "PriorScopeRow" }).closest('[role="option"]')).toHaveTextContent("Name: <PriorScopeRow>");
    mounted.rerender(SCOPE_B);
    expect(screen.queryByText(/PriorScopeRow/)).toBeNull();
    expect(screen.getByRole("status")).toHaveTextContent(i18n.t("globalSearch.loading"));
    expect(await screen.findByRole("link", { name: "CurrentScopeRow" })).toBeInTheDocument();
    expect(screen.queryByText(/PriorScopeRow/)).toBeNull();
  });

  it("aborts the previous scope request and ignores its late response", async () => {
    let resolvePrior!: (value: ReturnType<typeof json>) => void;
    mocks.fetch
      .mockImplementationOnce(() => new Promise((resolve) => { resolvePrior = resolve; }))
      .mockResolvedValueOnce(json(response([{ category: "inventory", status: "ok", items: [inventoryHit("CurrentScopeRow", "2")], total: 1 }])));
    const mounted = mountWithScope(SCOPE_A);
    await waitFor(() => expect(mocks.fetch).toHaveBeenCalledTimes(1));
    const options: unknown = mocks.fetch.mock.calls[0]?.[1];
    if (typeof options !== "object" || options === null || !("signal" in options) || !(options.signal instanceof AbortSignal)) throw new Error("Missing request signal");
    const signal = options.signal;
    mounted.rerender(SCOPE_B);
    expect(signal.aborted).toBe(true);
    expect(await screen.findByRole("link", { name: "CurrentScopeRow" })).toBeInTheDocument();
    resolvePrior(json(response([{ category: "inventory", status: "ok", items: [inventoryHit("PriorScopeRow", "1")], total: 1 }])));
    await waitFor(() => expect(screen.queryByText(/PriorScopeRow/)).toBeNull());
    expect(screen.getByRole("link", { name: "CurrentScopeRow" })).toBeInTheDocument();
  });

  it("scopes inventory field metadata to the authorization scope and drops a stale filter", async () => {
    const cpuField = { field: "metric_123", label: "CPU", label_key: "unused", value_type: "decimal", filterable: false, filter_operators: ["gte"] };
    mocks.fields.mockResolvedValueOnce({ fields: [cpuField] }).mockResolvedValue({ fields: [] });
    mocks.fetch.mockResolvedValue(json(response([])));
    const mountPath = `${SCOPE_PATH}&globalSearchType=dcim.device&globalSearchField=metric_123&globalSearchOperator=gte&globalSearchValue=12.5`;
    const mounted = mountWithScope(SCOPE_A, mountPath);
    await waitFor(() => expect(mocks.fetch).toHaveBeenCalledTimes(1));
    expect(JSON.parse(requestUrl(0).searchParams.get("filters") ?? "null")).toEqual([{ field: "metric_123", op: "gte", value: 12.5 }]);
    expect(await screen.findByRole("option", { name: "CPU" })).toBeInTheDocument();
    mounted.rerender(SCOPE_B);
    expect(screen.queryByRole("option", { name: "CPU" })).toBeNull();
    await waitFor(() => expect(mocks.fetch).toHaveBeenCalledTimes(2));
    expect(requestUrl(1).searchParams.has("filters")).toBe(false);
    expect(screen.getByTestId("url")).not.toHaveTextContent("globalSearchField");
  });

  it("keeps a ready result across a rerender with the identical scope", async () => {
    mocks.fetch.mockResolvedValue(json(response([{ category: "inventory", status: "ok", items: [inventoryHit("StableRow", "1")], total: 1 }])));
    const mounted = mountWithScope(SCOPE_A);
    expect(await screen.findByRole("link", { name: "StableRow" })).toBeInTheDocument();
    mounted.rerender(SCOPE_A);
    expect(screen.getByRole("link", { name: "StableRow" })).toBeInTheDocument();
    expect(screen.queryByRole("status")).toBeNull();
    expect(mocks.fetch).toHaveBeenCalledTimes(1);
  });

  it("keeps the inventory filters behind one collapsed disclosure that still edits the URL", async () => {
    mocks.fetch.mockResolvedValue(json(response([])));
    mount();
    const input = openSearch();
    expect(screen.queryByRole("combobox", { name: "Object type" })).toBeNull();
    const toggle = screen.getByRole("button", { name: i18n.t("globalSearch.filters") });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    const panelId = toggle.getAttribute("aria-controls");
    if (!panelId) throw new Error("Missing filter panel id");
    expect(document.getElementById(panelId)).not.toBeNull();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    fireEvent.change(screen.getByRole("combobox", { name: "Object type" }), { target: { value: "dcim.device" } });
    // The chosen type is in the URL immediately; a filter alone is not a search.
    expect(screen.getByTestId("url")).toHaveTextContent("globalSearchType=dcim.device");
    expect(mocks.fetch).not.toHaveBeenCalled();

    // A typed query sends the chosen filter with it.
    fireEvent.change(input, { target: { value: "router" } });
    await waitFor(() => expect(mocks.fetch).toHaveBeenCalledTimes(1));
    expect(requestUrl(0).searchParams.get("types")).toBe("dcim.device");

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("combobox", { name: "Object type" })).toBeNull();
    // Collapsing hides the controls, not the filter the URL keeps applying.
    expect(screen.getByTestId("url")).toHaveTextContent("globalSearchType=dcim.device");

    fireEvent.click(toggle);
    fireEvent.click(screen.getByRole("button", { name: i18n.t("globalSearch.resetFilters") }));
    expect(screen.getByTestId("url")).not.toHaveTextContent("globalSearchType");
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("lists portal pages and settings above the record categories without reordering records", async () => {
    mocks.fetch.mockResolvedValue(json(response([
      { category: "inventory", status: "ok", items: [inventoryHit("Second", "2"), inventoryHit("First", "1")], total: 2 },
      { category: "access", status: "ok", items: [accessHit("AccessSecond")], total: 1 },
    ])));
    mount();
    fireEvent.change(openSearch(), { target: { value: "connection" } });
    expect(await screen.findByRole("link", { name: "Second" })).toBeInTheDocument();

    // Group headings are announced, not only drawn.
    expect(screen.getByRole("group", { name: i18n.t("globalSearch.categories.navigation") })).toBeInTheDocument();
    const settingsGroup = screen.getByRole("group", { name: i18n.t("globalSearch.categories.settings") });
    expect(settingsGroup).toBeInTheDocument();
    // A workspace row never carries the host deep link.
    expect(within(settingsGroup).queryByRole("link", { name: "Show in connections" })).toBeNull();

    const values = screen.getAllByRole("option")
      .filter((element) => element.hasAttribute("cmdk-item"))
      .map((element) => element.getAttribute("data-value") ?? "");
    const pageIndex = values.findIndex((value) => value.startsWith("page:"));
    const settingIndex = values.findIndex((value) => value.startsWith("setting:"));
    const inventoryIndex = values.findIndex((value) => value.startsWith("inventory:"));
    const accessIndex = values.findIndex((value) => value.startsWith("access:"));
    expect(pageIndex).toBeGreaterThanOrEqual(0);
    expect(settingIndex).toBeGreaterThan(pageIndex);
    expect(inventoryIndex).toBeGreaterThan(settingIndex);
    expect(accessIndex).toBeGreaterThan(inventoryIndex);
    expect(values.filter((value) => value.startsWith("inventory:"))).toEqual([
      "inventory:dcim.device:2",
      "inventory:dcim.device:1",
    ]);
  });

  it("shows pages and settings on an empty query and adds section rows once terms are typed", async () => {
    mocks.fetch.mockResolvedValue(json(response([])));
    mount();
    const input = openSearch();
    const values = () => screen.getAllByRole("option")
      .filter((element) => element.hasAttribute("cmdk-item"))
      .map((element) => element.getAttribute("data-value") ?? "");

    const initial = values();
    expect(initial.some((value) => value.startsWith("page:"))).toBe(true);
    expect(initial.some((value) => value.startsWith("setting:"))).toBe(true);
    // The initial palette skips the inner tabs of those pages.
    expect(initial.some((value) => value.startsWith("tab:"))).toBe(false);
    expect(initial.findIndex((value) => value.startsWith("page:")))
      .toBeLessThan(initial.findIndex((value) => value.startsWith("setting:")));

    fireEvent.change(input, { target: { value: "directory" } });
    await waitFor(() => expect(values().some((value) => value.startsWith("tab:"))).toBe(true));
  });

  it("surfaces a matching page and setting above the record rows for short queries", async () => {
    mocks.fetch.mockResolvedValue(json(response([
      { category: "access", status: "ok", items: [accessHit("McpServer")], total: 1 },
    ])));
    mount();
    const input = openSearch();

    fireEvent.change(input, { target: { value: "mcp" } });
    expect(await screen.findByRole("link", { name: i18n.t("navItems.mcp") })).toHaveAttribute("href", "/mcp");
    const pageOption = screen.getByRole("link", { name: i18n.t("navItems.mcp") }).closest('[role="option"]');
    const mcpRecord = (await screen.findByRole("link", { name: "McpServer" })).closest('[role="option"]');
    if (!pageOption || !mcpRecord) throw new Error("Missing result rows");
    expect(pageOption.compareDocumentPosition(mcpRecord) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    fireEvent.change(input, { target: { value: "ui" } });
    const settingOption = (await screen.findByRole("link", { name: i18n.t("settingsRegistry.uiScale.title") })).closest('[role="option"]');
    const uiRecord = (await screen.findByRole("link", { name: "McpServer" })).closest('[role="option"]');
    if (!settingOption || !uiRecord) throw new Error("Missing result rows");
    expect(settingOption.compareDocumentPosition(uiRecord) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    fireEvent.change(input, { target: { value: "sd" } });
    const pageSection = (await screen.findByRole("link", { name: i18n.t("navItems.observability") })).closest('[role="option"]');
    const sdRecord = (await screen.findByRole("link", { name: "McpServer" })).closest('[role="option"]');
    if (!pageSection || !sdRecord) throw new Error("Missing result rows");
    expect(pageSection.compareDocumentPosition(sdRecord) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("clears the query from inside the field without moving focus out of it", async () => {
    mocks.fetch.mockResolvedValue(json(response([])));
    mount();
    const input = openSearch();
    expect(screen.queryByRole("button", { name: "Clear" })).toBeNull();
    fireEvent.change(input, { target: { value: "resources" } });
    expect(await screen.findByRole("link", { name: "Resources" })).toBeInTheDocument();

    const clear = screen.getByRole("button", { name: "Clear" });
    // The pointer-down default would move focus and close the on-screen keyboard.
    const pointerDown = new MouseEvent("mousedown", { bubbles: true, cancelable: true });
    clear.dispatchEvent(pointerDown);
    expect(pointerDown.defaultPrevented).toBe(true);
    fireEvent.click(clear);

    expect(input).toHaveValue("");
    expect(screen.queryByRole("button", { name: "Clear" })).toBeNull();
    expect(screen.getByTestId("url").textContent).not.toContain("globalSearch=");
    expect(screen.getByRole("link", { name: "Resources" })).toBeInTheDocument();
  });

  it("keeps portal pages listed while the record search loads", () => {
    mocks.fetch.mockImplementation(() => new Promise(() => {}));
    mount();
    fireEvent.change(openSearch(), { target: { value: "resources" } });
    expect(screen.getByRole("link", { name: "Resources" })).toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent(i18n.t("globalSearch.loading"));
  });

  it("keeps portal pages listed when the record search fails", async () => {
    mocks.fetch.mockResolvedValue({ ok: false });
    mount();
    fireEvent.change(openSearch(), { target: { value: "resources" } });
    expect(await screen.findByRole("alert")).toHaveTextContent("Object search failed.");
    expect(screen.getByRole("link", { name: "Resources" })).toBeInTheDocument();
    expect(screen.queryByText("No results.")).toBeNull();
  });

  it("separates a fully unavailable record search from an empty one", async () => {
    mocks.fetch.mockResolvedValue(json(response([
      { category: "inventory", status: "unavailable", items: [], total: 0 },
      { category: "access", status: "unavailable", items: [], total: 0 },
    ])));
    mount();
    const input = openSearch();
    fireEvent.change(input, { target: { value: "zzzqq" } });
    expect(await screen.findByText(i18n.t("globalSearch.unavailableAll"))).toBeInTheDocument();
    expect(screen.queryByText("No results.")).toBeNull();

    fireEvent.change(input, { target: { value: "resources" } });
    expect(await screen.findByRole("link", { name: "Resources" })).toBeInTheDocument();
    // The local row renders at once; the record verdict arrives after the request.
    expect(await screen.findByText(i18n.t("globalSearch.unavailableAll"))).toBeInTheDocument();
    expect(screen.queryByText("No results.")).toBeNull();
  });

  it("keeps the full title of a long record readable when the row truncates", async () => {
    const longName = "Router with a deliberately long hostname for the dense palette";
    mocks.fetch.mockResolvedValue(json(response([
      { category: "inventory", status: "ok", items: [inventoryHit(longName, "9")], total: 1 },
    ])));
    mount();
    fireEvent.change(openSearch(), { target: { value: "router" } });
    const link = await screen.findByRole("link", { name: longName });
    expect(link).not.toHaveAttribute("title");
    link.focus();
    expect(await screen.findByRole("tooltip")).toHaveTextContent(longName);
    const option = link.closest('[role="option"]');
    expect(option).not.toBeNull();
    expect(option).toHaveTextContent("Name:");
  });
});
