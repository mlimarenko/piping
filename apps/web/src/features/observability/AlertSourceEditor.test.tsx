import { act, fireEvent, screen, waitFor } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import "@/shared/i18n";
import { describe, expect, it, vi, beforeEach } from "vitest";

import { AllPermissions } from "@/test/permissions";
import { ApiError } from "@/shared/api/client";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import { makePermissions } from "@/test/permissionsValue";
import AlertSourceEditor from "./AlertSourceEditor";
import type * as ApiModule from "./api";
import type { AlertSourceItem } from "./api";
import type * as SecretsApi from "@/features/automation-secrets/api";

const apiMocks = vi.hoisted(() => ({
  createAlertSource: vi.fn(),
  updateAlertSource: vi.fn(),
  listAlertSources: vi.fn(),
  listQuerySources: vi.fn(),
}));

vi.mock("@/features/observability/api", async () => {
  const actual = await vi.importActual<typeof ApiModule>("@/features/observability/api");
  return { ...actual, ...apiMocks };
});

const secretsMock = vi.hoisted(() => ({ listAutomationSecrets: vi.fn() }));
vi.mock("@/features/automation-secrets/api", async (importOriginal) => ({
  ...(await importOriginal<typeof SecretsApi>()),
  listAutomationSecrets: secretsMock.listAutomationSecrets,
}));

const notifyMock = vi.hoisted(() => vi.fn());
vi.mock("@/shared/lib/notifications", () => ({ notify: notifyMock }));

const REF = "11111111-1111-4111-8111-111111111111";

const source: AlertSourceItem = {
  id: "22222222-2222-4222-8222-222222222222",
  name: "Alertmanager",
  query_url: "http://alertmanager:9093/api/v2/alerts",
  credential_ref: REF,
  timeout_ms: 5000,
  source_type: "alertmanager",
  enabled: true,
  options: {},
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
};

const UPDATE_ONLY_PERMISSIONS = makePermissions(
  (action, resource) => action === "UPDATE" && resource === "MONITORING",
);

function renderPage(
  existingOrEntry: boolean | string = false,
  items: AlertSourceItem[] = [],
  canReadSecrets = true,
) {
  const existing = existingOrEntry === true;
  const initialEntry = typeof existingOrEntry === "string"
    ? existingOrEntry
    : existing
      ? "/observability/alert-sources/alert-1/edit"
      : "/observability/alert-sources/new";
  const zabbixAlert: AlertSourceItem = {
    id: "alert-1", name: "Alert", source_type: "zabbix", query_source_id: "source-z",
    query_url: null, credential_ref: null, timeout_ms: 5000, options: {}, enabled: true,
    created_at: "", updated_at: "",
  };
  apiMocks.listAlertSources.mockResolvedValue({
    items: existing ? [zabbixAlert] : items,
    total: existing ? 1 : items.length,
  });
  apiMocks.listQuerySources.mockResolvedValue({
    items: [
      { id: "source-z", name: "Zabbix metrics", slug: "zabbix", source_type: "zabbix", enabled: !existing },
      { id: "source-p", name: "Prometheus metrics", slug: "prometheus", source_type: "prometheus", enabled: true },
    ],
    total: 2,
  });
  apiMocks.updateAlertSource.mockImplementation((id: string, body: object) =>
    Promise.resolve({ ...source, ...body, id }),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const page = (
    <MemoryRouter initialEntries={[initialEntry]}>
      <Routes>
        <Route path="/observability/alert-sources/new" element={<AlertSourceEditor />} />
        <Route path="/observability/alert-sources/:id/edit" element={<AlertSourceEditor />} />
        <Route path="/observability/alert-sources/:id" element={<div>alert source detail</div>} />
      </Routes>
    </MemoryRouter>
  );
  return render(
    <QueryClientProvider client={client}>
      {canReadSecrets
        ? <AllPermissions>{page}</AllPermissions>
        : <PermissionsContext.Provider value={UPDATE_ONLY_PERMISSIONS}>{page}</PermissionsContext.Provider>}
    </QueryClientProvider>,
  );
}

describe("Alert source editor credential field", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("retains a disabled linked source when disabling an alert", async () => {
    apiMocks.updateAlertSource.mockResolvedValue({
      id: "alert-1", name: "Alert", source_type: "zabbix", query_source_id: "source-z",
      query_url: null, timeout_ms: 5000, options: {}, enabled: false, created_at: "", updated_at: "",
    });
    renderPage(true);
    const enabled = await screen.findByRole("switch", { name: "Enabled" });
    fireEvent.click(enabled);
    const mapping = await screen.findByRole("combobox", { name: /Zabbix host mapping source/i });
    await waitFor(() => expect(mapping).toHaveTextContent("disabled"));
    fireEvent.click(screen.getByRole("button", { name: /^Save$/i }));
    await waitFor(() => expect(apiMocks.updateAlertSource).toHaveBeenCalledWith(
      "alert-1", expect.objectContaining({ enabled: false, query_source_id: "source-z", query_url: null }),
    ));
  });

  it("offers enabled Zabbix metric sources as the host mapping", async () => {
    renderPage();
    const family = await screen.findByRole("combobox", { name: /Alert source family/i });
    fireEvent.keyDown(family, { key: "ArrowDown" });
    fireEvent.click(await screen.findByRole("option", { name: /Zabbix/ }));
    expect(screen.queryByRole("textbox", { name: /^Alerts URL/i })).not.toBeInTheDocument();
    expect(screen.getByText(/Each object needs a managed binding or explicit Zabbix host ID for alerts/i)).toBeInTheDocument();
    expect(screen.getByText(/name and address matching remain available for metrics/i)).toBeInTheDocument();
    const mapping = await screen.findByRole("combobox", { name: /Zabbix host mapping source/i });
    await waitFor(() => expect(mapping).toBeEnabled());
    fireEvent.keyDown(mapping, { key: "ArrowDown" });
    expect(await screen.findByRole("option", { name: "Zabbix metrics (zabbix)" })).toBeInTheDocument();
    expect(screen.queryByRole("option", { name: "Prometheus metrics (prometheus)" })).not.toBeInTheDocument();
  });

  it("presents credential_ref as a named secret picker, never a UUID input", async () => {
    secretsMock.listAutomationSecrets.mockResolvedValue([{
      id: REF,
      key: "alertmanager-token",
      description: "Alertmanager bearer token",
      has_value: true,
      is_masked: true,
      usage_count: 1,
      created_at: "2026-01-01T00:00:00Z",
    }]);
    renderPage();

    const picker = await screen.findByRole("combobox", {
      name: /named secret/i,
    });
    await waitFor(() => expect(picker).not.toBeDisabled());
    expect(picker).toHaveAccessibleDescription(/secret/i);
    expect(screen.queryByPlaceholderText("00000000-0000-0000-0000-000000000000")).toBeNull();

    fireEvent.click(picker);
    fireEvent.click(await screen.findByText("alertmanager-token — Alertmanager bearer token"));
    expect(picker).toHaveTextContent("alertmanager-token");
    expect(screen.getByRole("textbox", { name: /^Alerts URL/i })).toHaveAccessibleDescription(/Use the Alertmanager active-alerts endpoint/);
    expect(document.body.textContent).not.toContain(REF);
  });

  it("keeps an existing credential unchanged when the secret catalog is denied", async () => {
    secretsMock.listAutomationSecrets.mockRejectedValue(new Error("403 forbidden"));
    renderPage(`/observability/alert-sources/${source.id}/edit`, [source]);

    expect(await screen.findByText("Failed to load")).toBeInTheDocument();
    const picker = await screen.findByRole("combobox", {
      name: /named secret/i,
    });
    expect(picker).toHaveTextContent("Unknown secret");
    expect(document.body.textContent).not.toContain(REF);

    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    await waitFor(() => expect(apiMocks.updateAlertSource).toHaveBeenCalledTimes(1));
    expect(apiMocks.updateAlertSource).toHaveBeenCalledWith(
      source.id,
      expect.objectContaining({ credential_ref: REF }),
    );
  });

  it("rejects a staged replacement when the catalog is revoked before save", async () => {
    const replacementRef = "33333333-3333-4333-8333-333333333333";
    secretsMock.listAutomationSecrets.mockResolvedValue([
      {
        id: REF,
        key: "alertmanager-token",
        description: "Alertmanager bearer token",
        has_value: true,
        is_masked: true,
        usage_count: 1,
        created_at: "2026-01-01T00:00:00Z",
      },
      {
        id: replacementRef,
        key: "rotated-token",
        description: "Rotated bearer token",
        has_value: true,
        is_masked: true,
        usage_count: 0,
        created_at: "2026-01-01T00:00:00Z",
      },
    ]);
    renderPage(`/observability/alert-sources/${source.id}/edit`, [source]);

    const picker = await screen.findByRole("combobox", { name: /named secret/i });
    await waitFor(() => expect(picker).not.toBeDisabled());
    fireEvent.click(picker);
    fireEvent.click(await screen.findByText("rotated-token — Rotated bearer token"));
    expect(picker).toHaveTextContent("rotated-token");

    secretsMock.listAutomationSecrets.mockRejectedValue(
      new ApiError({ status: 403, message: "revoked" }),
    );
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    await waitFor(() =>
      expect(notifyMock).toHaveBeenCalledWith("error", "No access to the secret catalog"),
    );
    expect(apiMocks.updateAlertSource).not.toHaveBeenCalled();
  });

  it("does not join a prior in-flight catalog read and rejects a staged replacement when Save is denied", async () => {
    const replacementRef = "33333333-3333-4333-8333-333333333333";
    const catalog = [
      {
        id: REF,
        key: "alertmanager-token",
        description: "Alertmanager bearer token",
        has_value: true,
        is_masked: true,
        usage_count: 1,
        created_at: "2026-01-01T00:00:00Z",
      },
      {
        id: replacementRef,
        key: "rotated-token",
        description: "Rotated bearer token",
        has_value: true,
        is_masked: true,
        usage_count: 0,
        created_at: "2026-01-01T00:00:00Z",
      },
    ];
    let phase: "catalog" | "pending" | "denied" = "catalog";
    let resolvePrior!: (value: typeof catalog) => void;
    secretsMock.listAutomationSecrets.mockImplementation(() => {
      if (phase === "catalog") return Promise.resolve(catalog);
      if (phase === "pending") return new Promise((resolve) => { resolvePrior = resolve; });
      return Promise.reject(new ApiError({ status: 403, message: "revoked" }));
    });
    renderPage(`/observability/alert-sources/${source.id}/edit`, [source]);

    const picker = await screen.findByRole("combobox", { name: /named secret/i });
    await waitFor(() => expect(picker).not.toBeDisabled());
    fireEvent.click(picker);
    fireEvent.click(await screen.findByText("rotated-token — Rotated bearer token"));
    expect(picker).toHaveTextContent("rotated-token");

    // A chooser revalidation that started while the catalog was still readable
    // is the prior in-flight read a Save must not join.
    phase = "pending";
    fireEvent.click(picker);
    await waitFor(() => expect(resolvePrior).toBeDefined());
    phase = "denied";

    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    // Resolve the old authorized read only after Save issued its own read.
    await act(async () => {
      resolvePrior(catalog);
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(
        notifyMock.mock.calls.some(([kind]) => kind === "error") ||
        apiMocks.updateAlertSource.mock.calls.length > 0,
      ).toBe(true);
    });
    expect(apiMocks.updateAlertSource).not.toHaveBeenCalled();
    expect(notifyMock).toHaveBeenCalledWith("error", "No access to the secret catalog");
  });

  it("saves other fields with an unchanged credential without read access", async () => {
    secretsMock.listAutomationSecrets.mockReset();
    renderPage(`/observability/alert-sources/${source.id}/edit`, [source], false);

    expect(await screen.findByText("No access to the secret catalog")).toBeVisible();
    fireEvent.change(screen.getByRole("textbox", { name: /^Name/i }), {
      target: { value: "Renamed" },
    });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    await waitFor(() => expect(apiMocks.updateAlertSource).toHaveBeenCalledTimes(1));
    expect(apiMocks.updateAlertSource).toHaveBeenCalledWith(
      source.id,
      expect.objectContaining({
        name: "Renamed",
        query_url: source.query_url,
        credential_ref: REF,
        timeout_ms: source.timeout_ms,
        source_type: source.source_type,
        enabled: source.enabled,
      }),
    );
    expect(secretsMock.listAutomationSecrets).not.toHaveBeenCalled();
  });
});
