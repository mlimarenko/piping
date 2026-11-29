import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { Link, createMemoryRouter, RouterProvider, useLocation, useNavigate } from "react-router";
import { useEffect, useState, type ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { render as renderPage } from "@/test/pageChrome";
import { TooltipProvider } from "@/shared/ui-primitives/tooltip";
import { AllPermissions } from "@/test/permissions";
import { buildPermissions, PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import type { Capability, CurrentUser } from "@/features/auth/api";
import type * as SettingsApi from "@/shared/settings/api";
import type * as AssistantApi from "@/features/assistant/api";
import type * as AuthApi from "@/features/auth/api";
import type * as ReactI18next from "react-i18next";
import { writeConnectionWindowDevice } from "@/shared/settings/local-cache";
import { normalizeConnectionWindowDevice } from "@/shared/settings/registry";
import SettingsCatalog from "./SettingsCatalog";
import { AssistantProvider } from "@/features/assistant/AssistantProvider";
import { useAssistant } from "@/features/assistant/assistantContext";

const render = (ui: ReactNode) => renderPage(ui, { wrapper: ({ children }) => <TooltipProvider>{children}</TooltipProvider> });

const api = vi.hoisted(() => ({
  fetchAdminSettingDefaults: vi.fn(),
  upsertAdminSettingDefault: vi.fn(),
  deleteAdminSettingDefault: vi.fn(),
  fetchSecretFieldStates: vi.fn(),
  fetchEffectiveSetting: vi.fn(),
  upsertUserSetting: vi.fn(),
  deleteUserSetting: vi.fn(),
  fetchAssistantBootstrap: vi.fn(),
}));
vi.mock("@/shared/settings/api", async original => ({ ...(await original<typeof SettingsApi>()), ...api }));
vi.mock("@/features/assistant/api", async original => ({ ...(await original<typeof AssistantApi>()), fetchAssistantBootstrap: api.fetchAssistantBootstrap }));
vi.mock("@/features/auth/api", async original => ({ ...(await original<typeof AuthApi>()), me: () => Promise.resolve({ id: "device-user" }) }));
vi.mock("react-i18next", async original => ({
  ...(await original<typeof ReactI18next>()),
  useTranslation: () => ({ t: (key: string) => key }),
}));

type Override = { key: string; value: unknown; updated_at: string };
let server: Override[];
function routed(client: QueryClient, element: ReactNode) {
  const router = createMemoryRouter([{ path: "*", element }], { initialEntries: ["/"] });
  return render(<QueryClientProvider client={client}><RouterProvider router={router} /></QueryClientProvider>);
}
function renderCatalog(readOnly = false) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
  const contents = <SettingsCatalog mode="admin" keys={["assistant.instance.base_url", "assistant.instance.model"]} />;
  const readOnlyPermissions = settingsPermissions([settingsRead], [settingsRead]);
  return routed(client, <>
    {readOnly
      ? <PermissionsContext.Provider value={readOnlyPermissions}>{contents}</PermissionsContext.Provider>
      : <AllPermissions>{contents}</AllPermissions>}
    <Link to="/other">other section</Link>
  </>);
}

const settingsRead: Capability = { action: "READ", resourceType: "SETTINGS" };
const settingsUpdate: Capability = { action: "UPDATE", resourceType: "SETTINGS" };

/** Authoritative server decisions: `capabilities` are object grants, `uiCapabilities` are entry. */
function settingsPermissions(capabilities: Capability[], entry: Capability[]): PermissionsValue {
  const user: CurrentUser = {
    id: "settings-editor", username: "settings-editor", email: "editor@example.test",
    roles: [], capabilities, uiCapabilities: entry,
  };
  return buildPermissions(user);
}

let setCatalogPermissions: ((value: PermissionsValue) => void) | null = null;

function PermissionsHost({ initial, children }: { initial: PermissionsValue; children: ReactNode }) {
  const [value, setValue] = useState(initial);
  useEffect(() => {
    setCatalogPermissions = setValue;
    return () => { setCatalogPermissions = null; };
  }, []);
  return <PermissionsContext.Provider value={value}>{children}</PermissionsContext.Provider>;
}

function renderAdminDraft(initial: PermissionsValue) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
  const router = createMemoryRouter([{
    path: "*",
    element: <PermissionsHost initial={initial}>
      <SettingsCatalog mode="admin" keys={["assistant.instance.base_url", "assistant.instance.model"]} />
    </PermissionsHost>,
  }], { initialEntries: ["/"] });
  return render(<QueryClientProvider client={client}><TooltipProvider><RouterProvider router={router} /></TooltipProvider></QueryClientProvider>);
}
const field = (name: string) => screen.getByRole("textbox", { name: `settingsRegistry.${name}.title` });
function NavigationProbe() {
  const navigate = useNavigate();
  const location = useLocation();
  return <>
    <output data-testid="location">{location.pathname}{location.search}</output>
    <button onClick={() => { void navigate(-1); }}>Back</button>
    <button onClick={() => { void navigate(1); }}>Forward</button>
    <button onClick={() => { void navigate("/sidebar"); }}>Sidebar action</button>
  </>;
}
function AssistantModelProbe() {
  const assistant = useAssistant();
  return <output data-testid="assistant-model">{assistant.bootstrap?.config?.model ?? "default-model"}</output>;
}

describe("settings section drafts", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    server = [
      { key: "assistant.instance.base_url", value: "https://example.test", updated_at: "1" },
      { key: "assistant.instance.model", value: "model-a", updated_at: "1" },
    ];
    api.fetchAdminSettingDefaults.mockImplementation(() => Promise.resolve(structuredClone(server)));
    api.fetchSecretFieldStates.mockResolvedValue([]);
    api.upsertAdminSettingDefault.mockImplementation((key: string, value: unknown) => {
      const item = { key, value, updated_at: "2" };
      server = [...server.filter(entry => entry.key !== key), item];
      return Promise.resolve(item);
    });
    api.deleteAdminSettingDefault.mockImplementation((key: string) => {
      server = server.filter(entry => entry.key !== key);
      return Promise.resolve();
    });
  });

  it("saves only changed keys and cancel restores the latest value", async () => {
    renderCatalog();
    const model = await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument();
    fireEvent.change(model, { target: { value: "model-b" } });
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.upsertAdminSettingDefault).toHaveBeenCalledWith("assistant.instance.model", "model-b"));
    await waitFor(() => expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument());
    expect(api.upsertAdminSettingDefault).toHaveBeenCalledTimes(1);
    fireEvent.change(field("assistantModel"), { target: { value: "discarded" } });
    fireEvent.click(screen.getByRole("button", { name: "cancel" }));
    await waitFor(() => expect(field("assistantModel")).toHaveValue("model-b"));
  });

  it("drops a draft changed back to its current value without writing", async () => {
    renderCatalog();
    const model = await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    fireEvent.change(model, { target: { value: "temporary" } });
    expect(screen.getByRole("button", { name: "save" })).toBeInTheDocument();
    fireEvent.change(model, { target: { value: "model-a" } });
    expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument();
    expect(api.upsertAdminSettingDefault).not.toHaveBeenCalled();
  });

  it("resets an override with DELETE, without writing a copy of the default", async () => {
    renderCatalog();
    await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    const reset = screen.getAllByRole("button", { name: "settingsCatalog.resetAdmin" });
    fireEvent.click(reset[1]!);
    expect(api.deleteAdminSettingDefault).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.deleteAdminSettingDefault).toHaveBeenCalledWith("assistant.instance.model", expect.anything()));
    expect(api.upsertAdminSettingDefault).not.toHaveBeenCalled();
  });

  it("retains the failed part after a partial save and retries only that part", async () => {
    renderCatalog();
    await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    fireEvent.change(field("assistantBaseUrl"), { target: { value: "https://new.test" } });
    fireEvent.change(field("assistantModel"), { target: { value: "model-b" } });
    api.upsertAdminSettingDefault.mockImplementationOnce((key: string, value: unknown) => {
      const item = { key, value, updated_at: "2" };
      server = [...server.filter(entry => entry.key !== key), item];
      return Promise.resolve(item);
    }).mockRejectedValueOnce(new Error("failed"));
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("settingsCatalog.draftFailed");
    expect(field("assistantModel")).toHaveValue("model-b");
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument());
    expect(api.upsertAdminSettingDefault.mock.calls.map(call => call[0])).toEqual([
      "assistant.instance.base_url", "assistant.instance.model", "assistant.instance.model",
    ]);
  });

  it("does not overwrite a setting changed elsewhere and keeps its draft", async () => {
    renderCatalog();
    await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    fireEvent.change(field("assistantModel"), { target: { value: "mine" } });
    server = server.map(entry => entry.key.endsWith(".model") ? { ...entry, value: "theirs", updated_at: "3" } : entry);
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("settingsCatalog.draftConflict");
    expect(api.upsertAdminSettingDefault).not.toHaveBeenCalled();
    expect(field("assistantModel")).toHaveValue("mine");
    fireEvent.click(screen.getByRole("button", { name: "cancel" }));
    await waitFor(() => expect(field("assistantModel")).toHaveValue("theirs"));
  });

  it("keeps controls read-only for a viewer without update permission", async () => {
    renderCatalog(true);
    expect(await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" })).toBeDisabled();
    expect(screen.queryByRole("button", { name: "settingsCatalog.resetAdmin" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument();
  });

  it("does not treat any-object UPDATE as the instance settings entry decision", async () => {
    renderAdminDraft(settingsPermissions([settingsRead, settingsUpdate], [settingsRead]));
    expect(await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" })).toBeDisabled();
    expect(screen.queryByRole("button", { name: "settingsCatalog.resetAdmin" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument();
    expect(api.upsertAdminSettingDefault).not.toHaveBeenCalled();
  });

  it("saves when the exact entry UPDATE decision is granted", async () => {
    renderAdminDraft(settingsPermissions([settingsRead], [settingsRead, settingsUpdate]));
    const model = await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    expect(model).not.toBeDisabled();
    fireEvent.change(model, { target: { value: "model-entry" } });
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.upsertAdminSettingDefault).toHaveBeenCalledWith(
      "assistant.instance.model", "model-entry",
    ));
  });

  it("writes nothing when entry UPDATE is revoked while a draft is pending", async () => {
    renderAdminDraft(settingsPermissions([settingsRead, settingsUpdate], [settingsRead, settingsUpdate]));
    const model = await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    fireEvent.change(model, { target: { value: "model-revoked" } });
    expect(screen.getByRole("button", { name: "save" })).toBeInTheDocument();

    act(() => setCatalogPermissions?.(settingsPermissions([settingsRead, settingsUpdate], [settingsRead])));
    fireEvent.click(screen.getByRole("button", { name: "save" }));

    expect(await screen.findByRole("alert")).toHaveTextContent("settingsCatalog.draftFailed");
    expect(api.upsertAdminSettingDefault).not.toHaveBeenCalled();
    expect(api.deleteAdminSettingDefault).not.toHaveBeenCalled();
  });

  it("does not offer an admin reset when no override exists", async () => {
    server = [];
    renderCatalog();
    await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    expect(screen.queryByRole("button", { name: "settingsCatalog.resetAdmin" })).not.toBeInTheDocument();
  });

  it("edits and saves the instance summary as JSON", async () => {
    server = [];
    const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
    routed(client, <AllPermissions><SettingsCatalog mode="admin" keys={["connections.monitoring.summary_metrics"]} /></AllPermissions>);
    const editor = await screen.findByRole("textbox", { name: "settingsRegistry.monitoringSummaryMetrics.title" });
    fireEvent.change(editor, { target: { value: "[" } });
    expect(screen.getByRole("button", { name: "settingsCatalog.applyJson" })).toBeDisabled();
    fireEvent.change(editor, { target: { value: '[{"metric_query_id":"m1","label":"CPU"}]' } });
    fireEvent.click(screen.getByRole("button", { name: "settingsCatalog.applyJson" }));
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.upsertAdminSettingDefault).toHaveBeenCalledWith("connections.monitoring.summary_metrics", [{ metric_query_id: "m1", label: "CPU" }]));
  });

  it("shows an unset provider until explicitly saved and restores unset on reset", async () => {
    server = [];
    const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
    routed(client, <AllPermissions><SettingsCatalog mode="admin" keys={["assistant.instance.provider"]} /></AllPermissions>);
    const provider = await screen.findByRole("combobox", { name: "settingsRegistry.assistantProvider.title" });
    expect(provider).toHaveTextContent("settingsRegistry.assistantProvider.placeholder");
    expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument();
    fireEvent.keyDown(provider, { key: "Enter" });
    fireEvent.click(await screen.findByRole("option", { name: "settingsRegistry.assistantProviders.openrouter" }));
    expect(api.upsertAdminSettingDefault).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.upsertAdminSettingDefault).toHaveBeenCalledWith("assistant.instance.provider", "openrouter"));
    await waitFor(() => expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument());
    expect(provider).toHaveTextContent("settingsRegistry.assistantProviders.openrouter");
    fireEvent.click(screen.getByRole("button", { name: "settingsCatalog.resetAdmin" }));
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.deleteAdminSettingDefault).toHaveBeenCalledWith("assistant.instance.provider", expect.anything()));
    await waitFor(() => expect(provider).toHaveTextContent("settingsRegistry.assistantProvider.placeholder"));
  });

  it.each(["openrouter", "litellm"])("shows the persisted %s provider without writing", async (value) => {
    server = [{ key: "assistant.instance.provider", value, updated_at: "1" }];
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    routed(client, <AllPermissions><SettingsCatalog mode="admin" keys={["assistant.instance.provider"]} /></AllPermissions>);
    expect(await screen.findByRole("combobox", { name: "settingsRegistry.assistantProvider.title" }))
      .toHaveTextContent(`settingsRegistry.assistantProviders.${value}`);
    expect(api.upsertAdminSettingDefault).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument();
  });

  it("shows device reset only when this browser has an override", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const view = routed(client, <AllPermissions><SettingsCatalog mode="user" keys={["connections.window.device"]} /></AllPermissions>);
    await waitFor(() => expect(client.getQueryData(["auth", "me"])).toEqual({ id: "device-user" }));
    expect(screen.queryByRole("button", { name: "settingsCatalog.resetDevice" })).not.toBeInTheDocument();
    view.unmount();
    writeConnectionWindowDevice("device-user", { layout: { rows: 2, columns: 3 }, monitorId: null, x: null, y: null }, normalizeConnectionWindowDevice);
    const nextClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    routed(nextClient, <AllPermissions><SettingsCatalog mode="user" keys={["connections.window.device"]} /></AllPermissions>);
    expect(await screen.findByRole("button", { name: "settingsCatalog.resetDevice" })).toBeEnabled();
  });

  it("shows effective protocol switches rather than contradictory global and protocol states", async () => {
    server = [{ key: "connections.open_in_new_tab", value: { enabled: true, protocols: { ssh: false, rdp: false, vnc: false } }, updated_at: "1" }];
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    routed(client, <AllPermissions>
      <SettingsCatalog mode="admin" keys={["connections.open_in_new_tab"]} />
    </AllPermissions>);
    for (const protocol of ["SSH", "RDP", "VNC"]) {
      const control = await screen.findByRole("switch", { name: protocol });
      expect(control).toBeChecked();
      expect(control).toBeEnabled();
    }
    expect(screen.getByRole("checkbox", { name: "settingsRegistry.connectionsOpenInNewTab.global" })).toBeChecked();
  });

  it("shows a mixed per-protocol choice when global enable is off", async () => {
    server = [{ key: "connections.open_in_new_tab", value: { enabled: false, protocols: { ssh: true, rdp: false, vnc: false } }, updated_at: "1" }];
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    routed(client, <AllPermissions>
      <SettingsCatalog mode="admin" keys={["connections.open_in_new_tab"]} />
    </AllPermissions>);
    expect(await screen.findByRole("switch", { name: "SSH" })).toBeChecked();
    expect(screen.getByRole("switch", { name: "RDP" })).not.toBeChecked();
    expect(screen.getByRole("switch", { name: "VNC" })).not.toBeChecked();
    expect(screen.getByRole("checkbox", { name: "settingsRegistry.connectionsOpenInNewTab.global" })).toHaveAttribute("aria-checked", "mixed");
  });

  it("materializes effective protocols when editing one under a global override", async () => {
    server = [{ key: "connections.open_in_new_tab", value: { enabled: true, protocols: { ssh: false, rdp: false, vnc: false } }, updated_at: "1" }];
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    routed(client, <AllPermissions><SettingsCatalog mode="admin" keys={["connections.open_in_new_tab"]} /></AllPermissions>);
    fireEvent.click(await screen.findByRole("switch", { name: "RDP" }));
    expect(screen.getByRole("switch", { name: "SSH" })).toBeChecked();
    expect(screen.getByRole("switch", { name: "VNC" })).toBeChecked();
    expect(screen.getByRole("checkbox", { name: "settingsRegistry.connectionsOpenInNewTab.global" })).toHaveAttribute("aria-checked", "mixed");
    expect(api.upsertAdminSettingDefault).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.upsertAdminSettingDefault).toHaveBeenCalledWith("connections.open_in_new_tab", {
      enabled: false, protocols: { ssh: true, rdp: false, vnc: true },
    }));
  });

  it.each([
    [{ enabled: false, protocols: { ssh: true, rdp: true, vnc: true } }, false],
    [{ enabled: false, protocols: { ssh: true, rdp: false, vnc: false } }, true],
  ])("applies the master to all effective protocols without writing before Save", async (value, next) => {
    server = [{ key: "connections.open_in_new_tab", value, updated_at: "1" }];
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    routed(client, <AllPermissions><SettingsCatalog mode="admin" keys={["connections.open_in_new_tab"]} /></AllPermissions>);
    const master = await screen.findByRole("checkbox", { name: "settingsRegistry.connectionsOpenInNewTab.global" });
    expect(master).toHaveAttribute("aria-checked", next ? "mixed" : "true");
    fireEvent.click(master);
    expect(api.upsertAdminSettingDefault).not.toHaveBeenCalled();
    for (const protocol of ["SSH", "RDP", "VNC"]) {
      expect(screen.getByRole("switch", { name: protocol })).toHaveAttribute("aria-checked", String(next));
    }
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.upsertAdminSettingDefault).toHaveBeenCalledWith("connections.open_in_new_tab", {
      enabled: false, protocols: { ssh: next, rdp: next, vnc: next },
    }));
  });

  it("refreshes the mounted assistant bootstrap after a successful save and reset, not a failed save", async () => {
    api.fetchEffectiveSetting.mockResolvedValue({ key: "assistant.window", source: "unset" });
    api.fetchAssistantBootstrap.mockImplementation(() => Promise.resolve({
      capabilities: { session_shell: false }, access: { can_execute: false },
      config: { model: server.find(entry => entry.key === "assistant.instance.model")?.value ?? null },
    }));
    const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
    routed(client, <AllPermissions><AssistantProvider>
      <AssistantModelProbe />
      <SettingsCatalog mode="admin" keys={["assistant.instance.model"]} />
    </AssistantProvider></AllPermissions>);
    await waitFor(() => expect(screen.getByTestId("assistant-model")).toHaveTextContent("model-a"));
    fireEvent.change(await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" }), { target: { value: "model-b" } });
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(screen.getByTestId("assistant-model")).toHaveTextContent("model-b"));
    await waitFor(() => expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "settingsCatalog.resetAdmin" }));
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(screen.getByTestId("assistant-model")).toHaveTextContent("default-model"));
    await waitFor(() => expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument());
    const calls = api.fetchAssistantBootstrap.mock.calls.length;
    api.upsertAdminSettingDefault.mockRejectedValueOnce(new Error("failed"));
    fireEvent.change(screen.getByRole("textbox", { name: "settingsRegistry.assistantModel.title" }), { target: { value: "rejected" } });
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("settingsCatalog.draftFailed");
    expect(screen.getByTestId("assistant-model")).toHaveTextContent("default-model");
    expect(api.fetchAssistantBootstrap).toHaveBeenCalledTimes(calls);
  });

  it("uses the typed tree editor and stages changes before writing", async () => {
    server = [];
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    routed(client, <AllPermissions>
      <SettingsCatalog mode="admin" keys={["connections.tree.config"]} />
    </AllPermissions>);
    fireEvent.click(await screen.findByRole("button", { name: "connections.treeSettings.modeCustom" }));
    fireEvent.click(screen.getByRole("button", { name: "connections.treeSettings.quickAccess.connectionPlacement.inspector" }));
    expect(api.upsertAdminSettingDefault).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.upsertAdminSettingDefault).toHaveBeenCalledWith(
      "connections.tree.config", expect.objectContaining({
        mode: "custom",
        quickAccess: expect.objectContaining({ connectionPlacement: "inspector", protocols: ["ssh", "playbook"] }),
      }),
    ));
  });

  it("allows a tree reset after a save when the server reorders object keys", async () => {
    server = [];
    api.upsertAdminSettingDefault.mockImplementation((key: string, value: unknown) => {
      const config = value as { mode: string; order: string[]; includeUnknown: boolean; quickAccess: { enabled: boolean; protocols: string[]; connectionPlacement: string } };
      const saved = { key, value, updated_at: "2" };
      server = [{ key, value: {
        includeUnknown: config.includeUnknown,
        mode: config.mode,
        order: config.order,
        quickAccess: { protocols: config.quickAccess.protocols, enabled: config.quickAccess.enabled, connectionPlacement: config.quickAccess.connectionPlacement },
      }, updated_at: "2" }];
      return Promise.resolve(saved);
    });
    const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
    routed(client, <AllPermissions><SettingsCatalog mode="admin" keys={["connections.tree.config"]} /></AllPermissions>);
    fireEvent.click(await screen.findByRole("button", { name: "connections.treeSettings.modeCustom" }));
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.upsertAdminSettingDefault).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument());
    fireEvent.click(await screen.findByRole("button", { name: "settingsCatalog.resetAdmin" }));
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.deleteAdminSettingDefault).toHaveBeenCalledWith("connections.tree.config", expect.anything()), { timeout: 1200 });
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it.each(["nested value", "array order", "updated_at"])("still blocks a tree reset when %s changes", async (change) => {
    const config = { mode: "custom", order: ["site", "role"], includeUnknown: true, quickAccess: { enabled: true, protocols: ["ssh", "playbook"] } };
    server = [{ key: "connections.tree.config", value: config, updated_at: "1" }];
    const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
    routed(client, <AllPermissions><SettingsCatalog mode="admin" keys={["connections.tree.config"]} /></AllPermissions>);
    fireEvent.click(await screen.findByRole("button", { name: "settingsCatalog.resetAdmin" }));
    const next = change === "nested value" ? { ...config, quickAccess: { ...config.quickAccess, enabled: false } }
      : change === "array order" ? { ...config, order: ["role", "site"] } : config;
    server = [{ key: "connections.tree.config", value: next, updated_at: change === "updated_at" ? "2" : "1" }];
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("settingsCatalog.draftConflict");
    expect(api.deleteAdminSettingDefault).not.toHaveBeenCalled();
  });

  it("resets a personal tree override despite reordered keys and the optimistic timestamp", async () => {
    const key = "connections.tree.config";
    const config = { mode: "custom", order: ["role"], includeUnknown: true, quickAccess: { enabled: false, protocols: ["ssh", "playbook"] } };
    const reordered = { includeUnknown: true, mode: "custom", order: ["role"], quickAccess: { protocols: ["ssh", "playbook"], enabled: false } };
    const initial = { key, source: "user", value: config, user_value: config, instance_value: null, updated_at: "2026-11-13T10:00:00.001Z" };
    api.fetchEffectiveSetting.mockResolvedValue({ key, source: "user", value: reordered, user_value: reordered, instance_value: null, updated_at: "2026-11-13T10:00:00.002Z" });
    api.deleteUserSetting.mockResolvedValue(undefined);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity }, mutations: { retry: false } } });
    client.setQueryData(["settings", "effective", key], initial);
    routed(client, <AllPermissions><SettingsCatalog mode="user" keys={[key]} showHeader={false} /></AllPermissions>);
    fireEvent.click(await screen.findByRole("button", { name: "settingsCatalog.resetUser" }));
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.deleteUserSetting).toHaveBeenCalledWith(key), { timeout: 1200 });
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it.each(["nested value", "source", "null override"])("blocks a personal tree reset when %s changes", async (change) => {
    const key = "connections.tree.config";
    const config = { mode: "custom", order: ["role"], includeUnknown: true, quickAccess: { enabled: false, protocols: ["ssh", "playbook"] } };
    const initial = { key, source: "user", value: config, user_value: config, instance_value: undefined, updated_at: "1" };
    const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity }, mutations: { retry: false } } });
    client.setQueryData(["settings", "effective", key], initial);
    api.fetchEffectiveSetting.mockResolvedValue(initial);
    routed(client, <AllPermissions><SettingsCatalog mode="user" keys={[key]} showHeader={false} /></AllPermissions>);
    fireEvent.click(await screen.findByRole("button", { name: "settingsCatalog.resetUser" }));
    const changed = change === "nested value" ? { ...config, quickAccess: { ...config.quickAccess, enabled: true } } : config;
    api.fetchEffectiveSetting.mockResolvedValue({
      ...initial, source: change === "source" ? "instance" : "user",
      value: changed, user_value: changed, instance_value: change === "null override" ? null : undefined,
    });
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("settingsCatalog.draftConflict");
    expect(api.deleteUserSetting).not.toHaveBeenCalled();
  });

  it("deletes a personal override on reset and waits for confirmation", async () => {
    const initial = { key: "app.theme", value: { mode: "dark" }, source: "user", user_value: { mode: "dark" }, instance_value: { mode: "light" }, updated_at: "1" };
    api.fetchEffectiveSetting.mockResolvedValue(initial);
    let finish: (() => void) | undefined;
    api.deleteUserSetting.mockImplementation(() => new Promise<void>(resolve => { finish = resolve; }));
    const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
    client.setQueryData(["settings", "effective", "app.theme"], initial);
    routed(client, <AllPermissions>
      <SettingsCatalog mode="user" keys={["app.theme"]} showHeader={false} />
    </AllPermissions>);
    const reset = await screen.findByRole("button", { name: "settingsCatalog.resetUser" });
    await waitFor(() => expect(reset).toBeEnabled());
    fireEvent.click(reset);
    expect(api.deleteUserSetting).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.deleteUserSetting).toHaveBeenCalledTimes(1));
    expect(screen.getByRole("button", { name: "save" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "cancel" })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    expect(api.deleteUserSetting).toHaveBeenCalledTimes(1);
    finish?.();
    await waitFor(() => expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument());
    expect(api.upsertUserSetting).not.toHaveBeenCalled();
  });

  it("searches labels, not stored values or internal UI state", async () => {
    server = [{ key: "assistant.instance.model", value: "private-model-name", updated_at: "1" }];
    renderCatalog();
    await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    fireEvent.change(screen.getByRole("textbox", { name: "settingsCatalog.search" }), { target: { value: "private-model-name" } });
    expect(screen.getByText("settingsCatalog.empty")).toBeInTheDocument();
    expect(screen.queryByText("private-model-name")).not.toBeInTheDocument();
  });

  it("does not clear a filtered section while it contains a draft", async () => {
    renderCatalog();
    await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    const search = screen.getByRole("textbox", { name: "settingsCatalog.search" });
    fireEvent.change(search, { target: { value: "assistantModel" } });
    fireEvent.change(field("assistantModel"), { target: { value: "unsaved" } });
    expect(search).toBeDisabled();
    expect(screen.queryByRole("button", { name: "clear" })).not.toBeInTheDocument();
    expect(field("assistantModel")).toHaveValue("unsaved");
  });

  it("guards section navigation and page unload only while dirty", async () => {
    renderCatalog();
    await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    const cleanUnload = new Event("beforeunload", { cancelable: true });
    window.dispatchEvent(cleanUnload);
    expect(cleanUnload.defaultPrevented).toBe(false);
    fireEvent.change(field("assistantModel"), { target: { value: "edited" } });
    const dirtyUnload = new Event("beforeunload", { cancelable: true });
    window.dispatchEvent(dirtyUnload);
    expect(dirtyUnload.defaultPrevented).toBe(true);
    fireEvent.click(screen.getByRole("link", { name: "other section" }));
    const dialog = await screen.findByRole("alertdialog");
    expect(within(dialog).getByText("settingsCatalog.leaveDirty")).toBeInTheDocument();
    fireEvent.click(within(dialog).getByRole("button", { name: "cancel" }));
    expect(field("assistantModel")).toHaveValue("edited");
  });

  it("blocks history and programmatic navigation until the user decides", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const memoryRouter = createMemoryRouter([{ path: "*", element: <AllPermissions>
      <SettingsCatalog mode="admin" keys={["assistant.instance.model"]} />
      <NavigationProbe />
    </AllPermissions> }], { initialEntries: ["/earlier", "/settings?section=assistant"], initialIndex: 1 });
    render(<QueryClientProvider client={client}><RouterProvider router={memoryRouter} /></QueryClientProvider>);
    const model = await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    fireEvent.change(model, { target: { value: "edited" } });
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    let dialog = await screen.findByRole("alertdialog");
    expect(screen.getByTestId("location")).toHaveTextContent("/settings?section=assistant");
    fireEvent.click(within(dialog).getByRole("button", { name: "cancel" }));
    expect(model).toHaveValue("edited");
    fireEvent.click(screen.getByRole("button", { name: "Sidebar action" }));
    dialog = await screen.findByRole("alertdialog");
    fireEvent.click(within(dialog).getByRole("button", { name: "settingsCatalog.discard" }));
    await waitFor(() => expect(screen.getByTestId("location")).toHaveTextContent("/sidebar"));
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    await waitFor(() => expect(screen.getByTestId("location")).toHaveTextContent("/settings?section=assistant"));
    fireEvent.change(screen.getByRole("textbox", { name: "settingsRegistry.assistantModel.title" }), { target: { value: "again" } });
    fireEvent.click(screen.getByRole("button", { name: "Forward" }));
    expect(await screen.findByRole("alertdialog")).toBeInTheDocument();
    expect(screen.getByTestId("location")).toHaveTextContent("/settings?section=assistant");
  });

  it("does not allow navigation while a save is pending", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    let finish: ((item: Override) => void) | undefined;
    api.upsertAdminSettingDefault.mockImplementation(() => new Promise<Override>(resolve => { finish = resolve; }));
    const memoryRouter = createMemoryRouter([{ path: "*", element: <AllPermissions>
      <SettingsCatalog mode="admin" keys={["assistant.instance.model"]} /><NavigationProbe />
    </AllPermissions> }], { initialEntries: ["/settings"] });
    render(<QueryClientProvider client={client}><RouterProvider router={memoryRouter} /></QueryClientProvider>);
    fireEvent.change(await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" }), { target: { value: "edited" } });
    fireEvent.click(screen.getByRole("button", { name: "save" }));
    await waitFor(() => expect(api.upsertAdminSettingDefault).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByRole("button", { name: "Sidebar action" }));
    expect(screen.getByTestId("location")).toHaveTextContent("/settings");
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    const saved = { key: "assistant.instance.model", value: "edited", updated_at: "2" };
    server = server.map(entry => entry.key === saved.key ? saved : entry);
    finish?.(saved);
    await waitFor(() => expect(screen.queryByRole("button", { name: "save" })).not.toBeInTheDocument());
    expect(screen.getByTestId("location")).toHaveTextContent("/settings");
  });

  function renderDeepLink(entry: string) {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const memoryRouter = createMemoryRouter([{ path: "*", element: <AllPermissions>
      <SettingsCatalog mode="admin" keys={["assistant.instance.model", "assistant.instance.base_url"]} />
      <NavigationProbe />
    </AllPermissions> }], { initialEntries: [entry] });
    render(<QueryClientProvider client={client}><RouterProvider router={memoryRouter} /></QueryClientProvider>);
  }

  it("reveals the setting named by the URL without changing router state", async () => {
    renderDeepLink("/administration/settings?category=assistant&setting=assistant.instance.model");
    const model = await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    await waitFor(() => expect(model).toHaveFocus());
    expect(screen.getByTestId("location")).toHaveTextContent(
      "/administration/settings?category=assistant&setting=assistant.instance.model",
    );
  });

  it("does not focus another setting when the URL names an unknown row", async () => {
    renderDeepLink("/administration/settings?category=assistant&setting=assistant.instance.unknown");
    const model = await screen.findByRole("textbox", { name: "settingsRegistry.assistantModel.title" });
    await waitFor(() => expect(api.fetchAdminSettingDefaults).toHaveBeenCalled());
    expect(model).not.toHaveFocus();
    expect(screen.getByTestId("location")).toHaveTextContent(
      "/administration/settings?category=assistant&setting=assistant.instance.unknown",
    );
  });
});
