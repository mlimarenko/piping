import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";

import QuickAccessButtons from "./QuickAccessButtons";
import { DEFAULT_TREE_CONFIG, type TreeQuickAccessConfig } from "@/shared/settings/treeConfig";
import type { ConnectionTarget } from "@/shared/api/types";
import type { AdHocCredentialsContext } from "./AdHocCredentialsDialog";
import { testUuid } from "@/test/ids";

type LaunchOptionsHookResult = {
  data?: unknown;
  dataUpdatedAt: number;
  isPending: boolean;
  isError: boolean;
};

const useConnectionLaunchOptionsMock = vi.fn<
  (hostId: string, options?: { enabled?: boolean; staleTime?: number }) => LaunchOptionsHookResult
>();
const fetchLaunchOptionsMock = vi.fn();
const playbookApiMock = vi.hoisted(() => ({
  getTargetPlaybookAssignments: vi.fn(),
}));

vi.mock("@/features/connections/hooks", () => ({
  connectionLaunchOptionsQueryKey: (hostId: string) => ["connections", "launch-options", hostId],
  connectionLaunchOptionsQueryOptions: (hostId: string) => ({
    queryKey: ["connections", "launch-options", hostId],
    queryFn: () => fetchLaunchOptionsMock(hostId),
    retry: false,
  }),
  fetchCurrentConnectionLaunchOptions: (client: QueryClient, hostId: string) => client.fetchQuery({
    queryKey: ["connections", "launch-options", hostId],
    queryFn: () => fetchLaunchOptionsMock(hostId),
    staleTime: 0,
    retry: false,
  }),
  useConnectionLaunchOptions: (
    hostId: string,
    options?: { enabled?: boolean; staleTime?: number },
  ) => useConnectionLaunchOptionsMock(hostId, options),
}));

vi.mock("@/features/playbooks/api", () => ({
  TARGET_PLAYBOOK_ASSIGNMENTS_LIMIT: 20,
  getTargetPlaybookAssignments: playbookApiMock.getTargetPlaybookAssignments,
}));

// Capability gate is exercised per-test through this mock so we can flip CONNECT
// on and off while keeping every other capability granted.
const canMock = vi.fn<(action: string, resourceType: string) => boolean>(() => true);

vi.mock("@/shared/auth/permissionsContext", () => ({
  usePermissions: () => ({
    roles: [],
    isAdmin: false,
    can: (action: string, resourceType: string) => canMock(action, resourceType),
    canAny: () => false,
    hasRole: () => false,
  }),
}));

const host: ConnectionTarget = {
  id: testUuid("host-1"),
  name: "pxm-piping01",
  targetKind: "virtual_machine",
  status: "active",
};

// Mixed config: one connection protocol (ssh) + playbook quick-actions. This is
// the case that proves the CONNECT gate scopes to the connection branch only.
const mixedConfig: TreeQuickAccessConfig = {
  ...DEFAULT_TREE_CONFIG.quickAccess,
  protocols: ["ssh", "playbook"],
};

function renderQuickAccess(
  withJobAssignments = true,
  onOpenAdHoc?: (context: AdHocCredentialsContext) => void,
  { intentStartedAt = 1, config = mixedConfig, client = new QueryClient({ defaultOptions: { queries: { retry: false } } }) }: {
    intentStartedAt?: number | null;
    config?: TreeQuickAccessConfig;
    client?: QueryClient;
  } = {},
) {
  const onConnect = vi.fn();
  const onPlaybookQuickAction = vi.fn();
  render(
    <QueryClientProvider client={client}>
      <QuickAccessButtons
        host={host}
        config={config}
        // The row owns intent; a fixed early timestamp enables the scoped
        // launch-options query immediately and clears the freshness gate.
        intentStartedAt={intentStartedAt}
        onConnect={onConnect}
        onOpenAdHoc={onOpenAdHoc}
        onPlaybookQuickAction={withJobAssignments ? onPlaybookQuickAction : undefined}
      />
    </QueryClientProvider>,
  );
  return { onConnect, onPlaybookQuickAction, client };
}

function renderControlled(intentStartedAt: number | null, config: TreeQuickAccessConfig = mixedConfig) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const onConnect = vi.fn();
  const onPlaybookQuickAction = vi.fn();
  const tree = (since: number | null) => (
    <QueryClientProvider client={client}>
      <QuickAccessButtons
        host={host}
        config={config}
        intentStartedAt={since}
        onConnect={onConnect}
        onPlaybookQuickAction={onPlaybookQuickAction}
      />
    </QueryClientProvider>
  );
  const view = render(tree(intentStartedAt));
  return { view, tree, onConnect, onPlaybookQuickAction };
}

describe("QuickAccessButtons CONNECT gating", () => {
  beforeEach(() => {
    canMock.mockReset();
    canMock.mockReturnValue(true);
    useConnectionLaunchOptionsMock.mockReset();
    fetchLaunchOptionsMock.mockReset();
    useConnectionLaunchOptionsMock.mockImplementation((_hostId, options) => ({
      data: options?.enabled
        ? {
            hostId: host.id,
            protocols: [
              {
                protocol: "ssh",
                render: "buttons",
                accounts: [
                  {
                    entryId: "ssh-root",
                    kind: "shared",
                    label: "root",
                    username: "root",
                    source: {},
                    isDefault: true,
                    requiresInput: false,
                  },
                ],
              },
            ],
          }
        : undefined,
      dataUpdatedAt: options?.enabled === true ? Number.MAX_SAFE_INTEGER : 0,
      isPending: false,
      isError: false,
    }));
    playbookApiMock.getTargetPlaybookAssignments.mockReset();
    playbookApiMock.getTargetPlaybookAssignments.mockResolvedValue({
      target: {},
      items: [
        {
          assignment: {
            id: "assignment-1",
            name: "Collect inventory",
            quick_action_enabled: true,
            enabled: true,
            executable: true,
            job_template_id: "job-1",
          },
          job_template: { id: "job-1", name: "Linux inventory", inventory: { kind: "managed", target_set_id: "set-1" } },
        },
      ],
    });
  });

  afterEach(() => {
    vi.clearAllMocks();
  });

  it("connects with the personal default on the primary click and keeps alternatives separate", async () => {
    useConnectionLaunchOptionsMock.mockReturnValue({
      data: {
        hostId: host.id,
        protocols: [{
          protocol: "ssh",
          render: "buttons",
          accounts: [
            { entryId: "config:ssh:0", kind: "shared", label: "SSH via primary IP", username: "shared", source: {}, isDefault: false, requiresInput: false },
            { entryId: "personal-default", kind: "personal", label: "My SSH", username: "me", source: {}, isDefault: true, requiresInput: false },
            { entryId: "personal-other", kind: "personal", label: "Other SSH", username: "other", source: {}, isDefault: false, requiresInput: false },
          ],
        }],
      },
      dataUpdatedAt: Number.MAX_SAFE_INTEGER,
      isPending: false,
      isError: false,
    });
    fetchLaunchOptionsMock.mockImplementation(() => Promise.resolve(useConnectionLaunchOptionsMock.mock.results.at(-1)?.value?.data));
    const { onConnect } = renderQuickAccess();
    const primary = await screen.findByRole("button", { name: "Connect" });
    expect(primary.closest("[title]")).toBeNull();
    fireEvent.focus(primary);
    expect(await screen.findByRole("tooltip")).toHaveTextContent("My SSH");
    fireEvent.click(primary);
    await waitFor(() => expect(onConnect).toHaveBeenCalledExactlyOnceWith(host, "ssh", "personal-default", "me"));
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    const alternatives = screen.getByRole("button", { name: "Other connection options" });
    expect(alternatives.closest("[title]")).toBeNull();
    fireEvent.focus(alternatives);
    expect(await screen.findByRole("tooltip")).toHaveTextContent("Other connection options");
    fireEvent.pointerDown(alternatives, { button: 0, ctrlKey: false });
    expect(await screen.findByRole("menuitem", { name: /SSH.*SSH via primary IP/i })).toBeInTheDocument();
    expect(screen.getByRole("menuitem", { name: /SSH.*Other SSH/i })).toBeInTheDocument();
    expect(onConnect).toHaveBeenCalledTimes(1);
  });

  it("does not add a placeholder for jobs when there is no job action", async () => {
    renderQuickAccess(false);
    fireEvent.pointerDown(await screen.findByRole("button", { name: "Connect" }), { button: 0, ctrlKey: false });
    expect(screen.queryByRole("menuitem", { name: /Collect inventory/i })).not.toBeInTheDocument();
    expect(playbookApiMock.getTargetPlaybookAssignments).not.toHaveBeenCalled();
    expect(screen.getAllByRole("menuitem")).toEqual([screen.getByRole("menuitem", { name: /SSH.*root/i })]);
  });

  it("asks only for the missing username while preserving the selected personal secret", async () => {
    const data = { hostId: host.id, protocols: [{ protocol: "ssh", render: "buttons", accounts: [
      { entryId: "config:ssh:0", kind: "shared", label: "Shared", source: {}, isDefault: false, requiresInput: true, usernameOnly: true },
      { entryId: "personal-default", kind: "personal", label: "Me", source: {}, isDefault: true, requiresInput: true, usernameOnly: true },
    ] }] };
    useConnectionLaunchOptionsMock.mockReturnValue({ data, dataUpdatedAt: Number.MAX_SAFE_INTEGER, isPending: false, isError: false });
    fetchLaunchOptionsMock.mockResolvedValue(data);
    const onOpenAdHoc = vi.fn();
    const { onConnect } = renderQuickAccess(true, onOpenAdHoc);
    fireEvent.click(screen.getByRole("button", { name: "Connect" }));
    await waitFor(() => expect(onOpenAdHoc).toHaveBeenCalledWith(expect.objectContaining({
      protocol: "ssh", account: expect.objectContaining({ entryId: "personal-default", usernameOnly: true }),
    })));
    expect(onConnect).not.toHaveBeenCalled();
  });

  it("renders nothing while the first scoped launch-options request is pending", () => {
    fetchLaunchOptionsMock.mockResolvedValue(
      { hostId: host.id, protocols: [{ protocol: "ssh", render: "buttons", accounts: [
        { entryId: "personal-default", kind: "personal", label: "Me", username: "me", source: {}, isDefault: true, requiresInput: false },
      ] }] },
    );
    useConnectionLaunchOptionsMock.mockReturnValue({ dataUpdatedAt: 0, isPending: true, isError: false });
    playbookApiMock.getTargetPlaybookAssignments.mockResolvedValue({ target: {}, items: [] });
    const { onConnect } = renderQuickAccess();
    expect(fetchLaunchOptionsMock).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: "Connect" })).not.toBeInTheDocument();
    expect(screen.queryByTestId(`quick-access-${host.id}`)).not.toBeInTheDocument();
    expect(onConnect).not.toHaveBeenCalled();
  });

  it("renders nothing when the scoped launch-options request is refused or fails", () => {
    fetchLaunchOptionsMock.mockRejectedValue(new Error("Options unavailable"));
    useConnectionLaunchOptionsMock.mockReturnValue({ dataUpdatedAt: 0, isPending: false, isError: true });
    playbookApiMock.getTargetPlaybookAssignments.mockResolvedValue({ target: {}, items: [] });
    const { onConnect } = renderQuickAccess();
    expect(fetchLaunchOptionsMock).not.toHaveBeenCalled();
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(onConnect).not.toHaveBeenCalled();
  });

  it("closes an open menu after a denied refresh even if React Query retains the old result", async () => {
    const { view, tree } = renderControlled(1, { ...mixedConfig, protocols: ["ssh"] });
    fireEvent.pointerDown(screen.getByRole("button", { name: "Connect" }), { button: 0, ctrlKey: false });
    expect(await screen.findByRole("menuitem", { name: /SSH.*root/i })).toBeInTheDocument();

    const lastGood = useConnectionLaunchOptionsMock.mock.lastCall!;
    const previous = useConnectionLaunchOptionsMock(...lastGood);
    useConnectionLaunchOptionsMock.mockReturnValue({ ...previous, isError: true });
    view.rerender(tree(1));
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Connect" })).not.toBeInTheDocument();
  });

  it("renders nothing when the resolved options contain no allowed configured action", () => {
    useConnectionLaunchOptionsMock.mockReturnValue({
      data: {
        hostId: host.id,
        protocols: [{ protocol: "rdp", render: "buttons", accounts: [
          { entryId: "rdp-shared", kind: "shared", label: "Server", username: "operator", source: {}, isDefault: false, requiresInput: false },
        ] }],
      },
      dataUpdatedAt: Number.MAX_SAFE_INTEGER,
      isPending: false,
      isError: false,
    });
    playbookApiMock.getTargetPlaybookAssignments.mockResolvedValue({ target: {}, items: [] });
    renderQuickAccess();
    expect(screen.queryByRole("button", { name: "Connect" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Quick actions" })).not.toBeInTheDocument();
    expect(screen.queryByTestId(`quick-access-${host.id}`)).not.toBeInTheDocument();
  });

  it("renders nothing before hover or focus intent and does not request options", () => {
    useConnectionLaunchOptionsMock.mockReturnValue({
      data: { hostId: host.id, protocols: [{ protocol: "ssh", render: "buttons", accounts: [
        { entryId: "ssh-root", kind: "shared", label: "root", username: "root", source: {}, isDefault: true, requiresInput: false },
      ] }] },
      dataUpdatedAt: Number.MAX_SAFE_INTEGER,
      isPending: false,
      isError: false,
    });
    renderQuickAccess(true, undefined, { intentStartedAt: null });
    expect(useConnectionLaunchOptionsMock).toHaveBeenLastCalledWith(host.id, { enabled: false });
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
  });

  it("renders connection AND playbook quick-actions when the user holds CONNECT", async () => {
    const { onConnect } = renderQuickAccess();
    const trigger = await screen.findByRole("button", { name: "Connect" });
    expect(screen.getAllByRole("button")).toHaveLength(1);
    expect(onConnect).not.toHaveBeenCalled();
    fireEvent.pointerDown(trigger, { button: 0, ctrlKey: false });
    expect(await screen.findByRole("menuitem", { name: /SSH.*root/i })).toBeInTheDocument();
    expect(
      await screen.findByRole("menuitem", { name: /Playbook.*Collect inventory/i }),
    ).toBeInTheDocument();
    fireEvent.keyDown(screen.getByRole("menu"), { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("menu")).not.toBeInTheDocument());
    fireEvent.pointerDown(trigger, { button: 0, ctrlKey: false });
    fireEvent.click(screen.getByRole("menuitem", { name: /SSH.*root/i }));
    expect(onConnect).toHaveBeenCalledWith(host, "ssh", "ssh-root", "root");
  });

  it("hides connection quick-actions but keeps playbook quick-actions without CONNECT", async () => {
    canMock.mockImplementation(
      (action, resourceType) => !(action === "CONNECT" && resourceType === "CONNECTION_TARGET"),
    );

    renderQuickAccess();
    fireEvent.pointerDown(await screen.findByRole("button", { name: "Quick actions" }), { button: 0, ctrlKey: false });
    // Playbook quick-action stays visible (it does not require CONNECT)…
    expect(
      await screen.findByRole("menuitem", { name: /Playbook.*Collect inventory/i }),
    ).toBeInTheDocument();
    // …while the connection (SSH) quick-action is suppressed.
    await waitFor(() => {
      expect(screen.queryByRole("menuitem", { name: /SSH.*root/i })).not.toBeInTheDocument();
    });
    // Intent alone never fetches launch options without CONNECT.
    expect(useConnectionLaunchOptionsMock).toHaveBeenLastCalledWith(host.id, { enabled: false });
  });

  it("does not offer a job action without explicit native execution permission", async () => {
    canMock.mockImplementation((action) => action !== "EXECUTE_NATIVE");
    renderQuickAccess();
    fireEvent.pointerDown(await screen.findByRole("button", { name: "Connect" }), { button: 0, ctrlKey: false });
    expect(await screen.findByRole("menuitem", { name: /SSH.*root/i })).toBeInTheDocument();
    expect(screen.queryByRole("menuitem", { name: /Collect inventory/i })).not.toBeInTheDocument();
  });

  it("keeps only the primary button when no alternative action remains", () => {
    useConnectionLaunchOptionsMock.mockReturnValue({
      data: { hostId: host.id, protocols: [{ protocol: "ssh", render: "buttons", accounts: [
        { entryId: "personal-default", kind: "personal", label: "Me", username: "me", source: {}, isDefault: true, requiresInput: false },
      ] }] },
      dataUpdatedAt: Number.MAX_SAFE_INTEGER,
      isPending: false,
      isError: false,
    });
    playbookApiMock.getTargetPlaybookAssignments.mockResolvedValue({ target: {}, items: [] });
    renderQuickAccess();
    expect(screen.getByRole("button", { name: "Connect" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Other connection options" })).not.toBeInTheDocument();
    expect(screen.queryByTestId(`quick-access-${host.id}`)).not.toBeInTheDocument();
  });

  it("uses the playbook trigger when only Ansible actions remain", async () => {
    useConnectionLaunchOptionsMock.mockReturnValue({ dataUpdatedAt: 0, isPending: false, isError: false });
    renderQuickAccess();
    const trigger = await screen.findByRole("button", { name: "Quick actions" });
    expect(trigger.querySelector("svg.lucide-clipboard-list")).not.toBeNull();
    expect(screen.queryByRole("button", { name: "Connect" })).not.toBeInTheDocument();
    fireEvent.pointerDown(trigger, { button: 0, ctrlKey: false });
    expect(await screen.findByRole("menuitem", { name: /Playbook.*Collect inventory/i })).toBeInTheDocument();
  });

  it("skips connection options in inspector placement and keeps real playbook actions", async () => {
    const config: TreeQuickAccessConfig = {
      ...mixedConfig,
      protocols: ["ssh", "playbook"],
      connectionPlacement: "inspector",
    };
    renderQuickAccess(true, undefined, { config });
    expect(useConnectionLaunchOptionsMock).toHaveBeenLastCalledWith(host.id, { enabled: false });
    expect(screen.queryByRole("button", { name: "Connect" })).not.toBeInTheDocument();
    const trigger = await screen.findByRole("button", { name: "Quick actions" });
    fireEvent.pointerDown(trigger, { button: 0, ctrlKey: false });
    expect(await screen.findByRole("menuitem", { name: /Playbook.*Collect inventory/i })).toBeInTheDocument();
  });

  it("keeps an open menu when intent clears and hides it when CONNECT is revoked", async () => {
    useConnectionLaunchOptionsMock.mockReturnValue({
      data: { hostId: host.id, protocols: [{ protocol: "ssh", render: "buttons", accounts: [
        { entryId: "config:ssh:0", kind: "shared", label: "SSH via primary IP", username: "shared", source: {}, isDefault: false, requiresInput: false },
        { entryId: "personal-default", kind: "personal", label: "My SSH", username: "me", source: {}, isDefault: true, requiresInput: false },
        { entryId: "personal-other", kind: "personal", label: "Other SSH", username: "other", source: {}, isDefault: false, requiresInput: false },
      ] }] },
      dataUpdatedAt: Number.MAX_SAFE_INTEGER,
      isPending: false,
      isError: false,
    });
    const config: TreeQuickAccessConfig = { ...mixedConfig, protocols: ["ssh"] };
    const { view, tree } = renderControlled(1, config);
    fireEvent.pointerDown(screen.getByRole("button", { name: "Other connection options" }), { button: 0, ctrlKey: false });
    expect(await screen.findByRole("menu")).toBeInTheDocument();

    // The row no longer reports intent, but the open menu must not vanish.
    view.rerender(tree(null));
    expect(screen.getByRole("menu")).toBeInTheDocument();
    expect(screen.getByTestId(`quick-access-${host.id}`)).toBeInTheDocument();

    // Revoking CONNECT removes every connection action, so the menu closes.
    canMock.mockImplementation(
      (action, resourceType) => !(action === "CONNECT" && resourceType === "CONNECTION_TARGET"),
    );
    view.rerender(tree(null));
    await waitFor(() => expect(screen.queryByRole("menu")).not.toBeInTheDocument());
    expect(screen.queryByTestId(`quick-access-${host.id}`)).not.toBeInTheDocument();
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
  });

  it("never revives stale app options when opening the playbook menu", async () => {
    const intentStartedAt = Date.now();
    const staleApp = {
      hostId: host.id,
      protocols: [{ protocol: "app", render: "buttons", accounts: [
        { entryId: "old-uri", kind: "shared", label: "Old app", uri: "https://old.example.test", source: {}, isDefault: true, requiresInput: false },
      ] }],
    };
    useConnectionLaunchOptionsMock.mockReturnValue({
      data: staleApp,
      dataUpdatedAt: intentStartedAt - 1000,
      isPending: false,
      isError: false,
    });
    const config: TreeQuickAccessConfig = { ...mixedConfig, protocols: ["app", "playbook"] };
    renderQuickAccess(true, undefined, { config, intentStartedAt });

    const trigger = await screen.findByRole("button", { name: "Quick actions" });
    fireEvent.pointerDown(trigger, { button: 0, ctrlKey: false });
    expect(await screen.findByRole("menuitem", { name: /Playbook.*Collect inventory/i })).toBeInTheDocument();
    // Opening/focusing the menu must not bypass the connection series' own
    // freshness gate and revive the pre-intent cached URI.
    expect(screen.queryByRole("menuitem", { name: /APP.*Old app/i })).not.toBeInTheDocument();
    expect(screen.queryByText(/old\.example\.test/i)).not.toBeInTheDocument();
  });

  it("never revives stale job assignments while their refetch is pending", async () => {
    const intentStartedAt = Date.now();
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const oldJob = {
      assignment: { id: "old-job", name: "Old job", quick_action_enabled: true, enabled: true, executable: true, job_template_id: "old-template" },
      job_template: { id: "old-template", name: "Old template", inventory: { kind: "managed", target_set_id: "old-set" } },
    };
    client.setQueryData(["playbooks", "target-assignments", host.id], { target: {}, items: [oldJob] }, { updatedAt: intentStartedAt - 60_000 });
    let resolvePlaybook!: (value: unknown) => void;
    playbookApiMock.getTargetPlaybookAssignments.mockImplementation(() => new Promise((resolve) => { resolvePlaybook = resolve; }));
    useConnectionLaunchOptionsMock.mockReturnValue({
      data: { hostId: host.id, protocols: [{ protocol: "app", render: "buttons", accounts: [
        { entryId: "fresh-uri", kind: "shared", label: "Fresh app", uri: "https://fresh.example.test", source: {}, isDefault: true, requiresInput: false },
      ] }] },
      dataUpdatedAt: Number.MAX_SAFE_INTEGER,
      isPending: false,
      isError: false,
    });
    const config: TreeQuickAccessConfig = { ...mixedConfig, protocols: ["app", "playbook"] };
    renderQuickAccess(true, undefined, { config, intentStartedAt, client });

    fireEvent.pointerDown(await screen.findByRole("button", { name: "Connect" }), { button: 0, ctrlKey: false });
    expect(await screen.findByRole("menuitem", { name: /APP.*Fresh app/i })).toBeInTheDocument();
    // The stale playbook cache predates the intent and its refetch is still
    // pending, so it must not appear beside the confirmed app action.
    expect(screen.queryByRole("menuitem", { name: /Old job/i })).not.toBeInTheDocument();

    await act(async () => {
      resolvePlaybook({
        target: {},
        items: [{
          assignment: { id: "fresh-job", name: "Fresh job", quick_action_enabled: true, enabled: true, executable: true, job_template_id: "fresh-template" },
          job_template: { id: "fresh-template", name: "Fresh template", inventory: { kind: "managed", target_set_id: "fresh-set" } },
        }],
      });
      await Promise.resolve();
    });
    expect(await screen.findByRole("menuitem", { name: /Fresh job/i })).toBeInTheDocument();
    expect(screen.queryByRole("menuitem", { name: /Old job/i })).not.toBeInTheDocument();
  });
});
