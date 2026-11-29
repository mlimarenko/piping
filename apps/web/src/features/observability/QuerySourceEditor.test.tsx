import { act, fireEvent, screen, waitFor } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import { useState } from "react";
import { beforeEach, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { AllPermissions } from "@/test/permissions";
import { makePermissions } from "@/test/permissionsValue";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import { ApiError } from "@/shared/api/client";
import QuerySourceEditor from "./QuerySourceEditor";
import type * as ApiModule from "./api";
import type { QuerySourceItem } from "./api";
import type * as SecretsApi from "@/features/automation-secrets/api";

const apiMocks = vi.hoisted(() => ({
  listQuerySources: vi.fn(),
  createQuerySource: vi.fn(),
  updateQuerySource: vi.fn(),
}));

vi.mock("@/features/observability/api", async (importOriginal) => ({
  ...(await importOriginal<typeof ApiModule>()),
  ...apiMocks,
}));

const secretsMock = vi.hoisted(() => ({ listAutomationSecrets: vi.fn() }));
vi.mock("@/features/automation-secrets/api", async (importOriginal) => ({
  ...(await importOriginal<typeof SecretsApi>()),
  listAutomationSecrets: secretsMock.listAutomationSecrets,
}));

const notifyMock = vi.hoisted(() => vi.fn());
vi.mock("@/shared/lib/notifications", () => ({ notify: notifyMock }));

const REF = "11111111-1111-4111-8111-111111111111";

function makeSource(): QuerySourceItem {
  return {
    id: "source-1", name: "Zabbix", slug: "zabbix", source_type: "zabbix",
    query_url: "https://zabbix.example/api_jsonrpc.php", credential_ref: null,
    timeout_ms: 5000, enabled: true, options: {},
    created_at: "2026-01-01T00:00:00Z", updated_at: "2026-01-01T00:00:00Z",
  };
}

const source: QuerySourceItem = {
  id: "33333333-3333-4333-8333-333333333333",
  slug: "prometheus",
  name: "Prometheus",
  query_url: "https://metrics.example/api/v1/query",
  credential_ref: REF,
  timeout_ms: 5000,
  source_type: "prometheus",
  enabled: true,
  options: {},
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
};

const secret: SecretsApi.AutomationSecret = {
  id: REF,
  key: "prometheus-token",
  description: "Prometheus bearer token",
  has_value: true,
  is_masked: true,
  usage_count: 1,
  created_at: "2026-01-01T00:00:00Z",
};

beforeEach(() => {
  vi.clearAllMocks();
  apiMocks.listQuerySources.mockReset().mockResolvedValue({ items: [], total: 0 });
  apiMocks.createQuerySource.mockReset().mockImplementation((body) => Promise.resolve({ ...makeSource(), ...body }));
  apiMocks.updateQuerySource.mockReset().mockImplementation((_id, body) => Promise.resolve({ ...makeSource(), ...body }));
  secretsMock.listAutomationSecrets.mockReset().mockResolvedValue([]);
});

function renderPage(
  initialEntry = "/observability/sources/new",
  items: QuerySourceItem[] = [],
) {
  apiMocks.listQuerySources.mockResolvedValue({ items, total: items.length });
  apiMocks.updateQuerySource.mockImplementation((id: string, body: object) =>
    Promise.resolve({ ...source, ...body, id }),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(<QueryClientProvider client={client}><AllPermissions>
    <MemoryRouter initialEntries={[initialEntry]}>
      <Routes>
        <Route path="/observability/sources/new" element={<QuerySourceEditor />} />
        <Route path="/observability/sources/:id/edit" element={<QuerySourceEditor />} />
        <Route path="/observability/sources/:id" element={<div>query source detail</div>} />
      </Routes>
    </MemoryRouter>
  </AllPermissions></QueryClientProvider>);
}

function renderWithPermissions(can: Parameters<typeof makePermissions>[0]) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(<QueryClientProvider client={client}>
    <PermissionsContext.Provider value={makePermissions(can)}>
      <MemoryRouter initialEntries={["/observability/sources/new"]}>
        <Routes>
          <Route path="/observability/sources/new" element={<QuerySourceEditor />} />
        </Routes>
      </MemoryRouter>
    </PermissionsContext.Provider>
  </QueryClientProvider>);
}

it("does not preload the collection for a create-only principal", async () => {
  renderWithPermissions((action, resource, scope) =>
    action === "CREATE" && resource === "MONITORING" && scope === "entry");
  expect(await screen.findByRole("textbox", { name: /^Query URL/i })).toBeInTheDocument();
  expect(apiMocks.listQuerySources).not.toHaveBeenCalled();
});

it("shows no save when the create action is missing", () => {
  renderWithPermissions((action, resource) =>
    action === "READ" && resource === "MONITORING");
  expect(screen.queryByRole("button", { name: /^create$/i })).not.toBeInTheDocument();
  expect(screen.queryByRole("textbox", { name: /^Query URL/i })).not.toBeInTheDocument();
  expect(apiMocks.createQuerySource).not.toHaveBeenCalled();
});

it("removes the create affordance without a write when the action is revoked while open", async () => {
  function Harness() {
    const [granted, setGranted] = useState(true);
    return <PermissionsContext.Provider value={makePermissions((action, resource, scope) =>
      action === "CREATE" && resource === "MONITORING" && scope === "entry" ? granted : false)}>
      <button type="button" onClick={() => setGranted(false)}>revoke</button>
      <MemoryRouter initialEntries={["/observability/sources/new"]}>
        <Routes>
          <Route path="/observability/sources/new" element={<QuerySourceEditor />} />
        </Routes>
      </MemoryRouter>
    </PermissionsContext.Provider>;
  }
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(<QueryClientProvider client={client}><Harness /></QueryClientProvider>);
  await screen.findByRole("textbox", { name: /^Query URL/i });
  fireEvent.click(screen.getByRole("button", { name: "revoke" }));
  await waitFor(() => expect(screen.queryByRole("button", { name: /^create$/i })).not.toBeInTheDocument());
  expect(apiMocks.createQuerySource).not.toHaveBeenCalled();
});

it("describes the actual query-source inputs and retains the URL description while editing", async () => {
  renderPage();
  const url = await screen.findByRole("textbox", { name: /^Query URL/i });
  expect(url).toHaveAccessibleDescription(/Use a Prometheus-compatible \/api\/v1\/query endpoint/);
  const picker = await screen.findByRole("combobox", { name: /named secret/i });
  expect(picker).toHaveAccessibleDescription(/secret/i);
  expect(screen.queryByPlaceholderText("00000000-0000-0000-0000-000000000000")).toBeNull();
  const descriptionId = url.getAttribute("aria-describedby");
  url.focus();
  fireEvent.change(url, { target: { value: "https://metrics.example/api/v1/query" } });
  expect(url).toHaveFocus();
  expect(url).toHaveValue("https://metrics.example/api/v1/query");
  expect(url).toHaveAttribute("aria-describedby", descriptionId);
});

it("selects a named secret without requiring a raw UUID input", async () => {
  const secretId = "00000000-0000-4000-8000-000000000001";
  secretsMock.listAutomationSecrets.mockResolvedValue([
    { id: secretId, key: "Zabbix API", description: null },
  ]);
  renderPage("/observability/sources/source-1/edit", [makeSource()]);
  const select = await screen.findByRole("combobox", { name: /named secret/i });
  await waitFor(() => expect(select).not.toBeDisabled());
  fireEvent.click(select);
  fireEvent.click(await screen.findByText("Zabbix API"));
  fireEvent.click(screen.getByRole("button", { name: /^Save$/i }));
  await waitFor(() => expect(apiMocks.updateQuerySource).toHaveBeenCalled());
  expect(apiMocks.updateQuerySource.mock.calls[0]?.[1].credential_ref).toBe(secretId);
  expect(screen.queryByRole("textbox", { name: /secret ID/i })).not.toBeInTheDocument();
});

it("keeps an existing Zabbix endpoint immutable", async () => {
  renderPage("/observability/sources/source-1/edit", [makeSource()]);
  const url = await screen.findByRole("textbox", { name: /^Query URL/i });
  expect(url).toBeDisabled();
  expect(url).toHaveAccessibleDescription(/Create a new source and reassign/i);
});

it("updates Zabbix mapping while preserving unrelated source options", async () => {
  const zabbix = makeSource();
  zabbix.options = {
    host_match: "host_address", zabbix_host: "$host_address", zabbix_groupids: ["2"],
    max_age_seconds: 600, monitored_only: false,
    allow_private_ips: ["192.0.2.10"], correlation: { label: "target" },
  };
  renderPage("/observability/sources/source-1/edit", [zabbix]);
  const template = await screen.findByRole("textbox", { name: /Host selector template/i });
  expect(template).toHaveValue("$host_address");
  fireEvent.change(template, { target: { value: "$host_name.monitoring" } });
  fireEvent.click(screen.getByRole("button", { name: /^Save$/i }));
  await waitFor(() => expect(apiMocks.updateQuerySource).toHaveBeenCalled());
  const options = apiMocks.updateQuerySource.mock.calls[0]?.[1].options;
  expect(options).toMatchObject({
    host_match: "host_address", zabbix_host: "$host_name.monitoring",
    zabbix_groupids: ["2"], max_age_seconds: 600, monitored_only: false,
    allow_private_ips: ["192.0.2.10"], correlation: { label: "target" },
  });
});

it.each(["29", "86401", "30.5"])("does not silently round or accept freshness %s", async (value) => {
  renderPage("/observability/sources/source-1/edit", [makeSource()]);
  const age = await screen.findByRole("spinbutton", { name: /Max sample age/i });
  fireEvent.change(age, { target: { value } });
  expect(age).toHaveAttribute("aria-invalid", "true");
  expect(age).toHaveAccessibleDescription(/integer/i);
  expect(screen.getByRole("button", { name: /^Save$/i })).toBeDisabled();
  expect(apiMocks.updateQuerySource).not.toHaveBeenCalled();
  fireEvent.change(age, { target: { value: "300" } });
  expect(screen.getByRole("button", { name: /^Save$/i })).toBeEnabled();
});

it.each(["0", "2,", "2, invalid", "18446744073709551616"])("does not discard an invalid group restriction %s", async (value) => {
  renderPage("/observability/sources/source-1/edit", [makeSource()]);
  const groups = await screen.findByRole("textbox", { name: /Host group IDs/i });
  fireEvent.change(groups, { target: { value } });
  expect(groups).toHaveAttribute("aria-invalid", "true");
  expect(groups).toHaveAccessibleDescription(/positive integers/i);
  expect(screen.getByRole("button", { name: /^Save$/i })).toBeDisabled();
  expect(apiMocks.updateQuerySource).not.toHaveBeenCalled();
});

it("clears the effective internal-address permission without retaining a hidden nested entry", async () => {
  const zabbix = makeSource();
  zabbix.options = {
    allow_private_ips: ["10.0.0.1"],
    ssrf: { allow_private_ips: ["fd00::1"], retained_setting: true },
  };
  renderPage("/observability/sources/source-1/edit", [zabbix]);
  const ips = await screen.findByRole("textbox", { name: /Internal addresses allowed/i });
  expect(ips).toHaveValue("10.0.0.1, fd00::1");
  fireEvent.change(ips, { target: { value: "" } });
  fireEvent.click(screen.getByRole("button", { name: /^Save$/i }));
  await waitFor(() => expect(apiMocks.updateQuerySource).toHaveBeenCalled());
  const options = apiMocks.updateQuerySource.mock.calls[0]?.[1].options;
  expect(options).not.toHaveProperty("allow_private_ips");
  expect(options.ssrf).toEqual({ retained_setting: true });
});

it("rejects network ranges and malformed IPs instead of broadening a test allowlist", async () => {
  renderPage("/observability/sources/source-1/edit", [makeSource()]);
  const ips = await screen.findByRole("textbox", { name: /Internal addresses allowed/i });
  fireEvent.change(ips, { target: { value: "10.0.0.0/8" } });
  expect(screen.getByRole("button", { name: /^Save$/i })).toBeDisabled();
  fireEvent.change(ips, { target: { value: "10.0.0.1, invalid" } });
  expect(screen.getByRole("button", { name: /^Save$/i })).toBeDisabled();
  fireEvent.change(ips, { target: { value: "10.0.0.1, fd00::1" } });
  expect(screen.getByRole("button", { name: /^Save$/i })).toBeEnabled();
});

it("keeps an existing credential unchanged when its named secret is gone", async () => {
  secretsMock.listAutomationSecrets.mockResolvedValue([]);
  renderPage(`/observability/sources/${source.id}/edit`, [source]);

  const picker = await screen.findByRole("combobox", { name: /named secret/i });
  await waitFor(() => expect(picker).toHaveTextContent("Unknown secret"));
  expect(document.body.textContent).not.toContain(REF);

  fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

  await waitFor(() => expect(apiMocks.updateQuerySource).toHaveBeenCalledTimes(1));
  expect(apiMocks.updateQuerySource).toHaveBeenCalledWith(
    source.id,
    expect.objectContaining({ credential_ref: REF }),
  );
});

it("rejects a staged removal when the catalog is revoked before save", async () => {
  secretsMock.listAutomationSecrets.mockResolvedValue([secret]);
  renderPage(`/observability/sources/${source.id}/edit`, [source]);

  const picker = await screen.findByRole("combobox", { name: /named secret/i });
  await waitFor(() => expect(picker).not.toBeDisabled());
  expect(picker).toHaveTextContent("prometheus-token");

  fireEvent.click(screen.getByRole("button", { name: "Remove secret" }));
  expect(picker).not.toHaveTextContent("prometheus-token");

  secretsMock.listAutomationSecrets.mockRejectedValue(
    new ApiError({ status: 403, message: "revoked" }),
  );
  fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

  await waitFor(() =>
    expect(notifyMock).toHaveBeenCalledWith("error", "No access to the secret catalog"),
  );
  expect(apiMocks.updateQuerySource).not.toHaveBeenCalled();
});

it("does not save a staged removal after its editor unmounts during the catalog read", async () => {
  secretsMock.listAutomationSecrets.mockResolvedValue([secret]);
  const { unmount } = renderPage(`/observability/sources/${source.id}/edit`, [source]);

  const remove = await screen.findByRole("button", { name: "Remove secret" });
  await waitFor(() => expect(remove).toBeEnabled());
  fireEvent.click(remove);
  const callsBeforeSave = secretsMock.listAutomationSecrets.mock.calls.length;
  let finishRead!: (result: SecretsApi.AutomationSecret[]) => void;
  const pendingRead = new Promise<SecretsApi.AutomationSecret[]>((resolve) => { finishRead = resolve; });
  secretsMock.listAutomationSecrets.mockReturnValueOnce(pendingRead);
  fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
  await waitFor(() => expect(secretsMock.listAutomationSecrets).toHaveBeenCalledTimes(callsBeforeSave + 1));

  unmount();
  await act(async () => {
    finishRead([secret]);
    await pendingRead;
  });

  expect(apiMocks.updateQuerySource).not.toHaveBeenCalled();
});
