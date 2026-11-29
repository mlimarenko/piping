import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import type { ReactElement } from "react";
import { expect, it, vi } from "vitest";
import "@/shared/i18n";
import { testUuid } from "@/test/ids";
import { connectionLaunchOptionsQueryKey, useConnectionLaunchOptions } from "@/features/connections/hooks";
import QuickAccessButtons from "./QuickAccessButtons";
import TreeView from "./TreeView";
import { DEFAULT_TREE_CONFIG } from "@/shared/settings/treeConfig";
import { TooltipProvider } from "@/shared/ui-primitives/tooltip";
import DataTable from "@/shared/ui-shared/DataTable";
import { useQuickAccessIntent, type QuickAccessIntent } from "./useQuickAccessIntent";

const permissions = vi.hoisted(() => ({ allowed: true }));
const fetchOptions = vi.hoisted(() => vi.fn());
vi.mock("@/features/connections/api", () => ({ getConnectionLaunchOptions: fetchOptions }));
vi.mock("@/shared/auth/permissionsContext", () => ({ usePermissions: () => ({ can: () => permissions.allowed }) }));

const host = { id: testUuid("target"), name: "target", targetKind: "device" as const, status: "active" as const };
const options = (label: string) => ({ hostId: host.id, protocols: [{ protocol: "app", render: "buttons", accounts: [{ entryId: label, kind: "shared", label, uri: `https://${label}.example.test`, source: {}, isDefault: true, requiresInput: false }] }] });
function InspectorObserver({ id = host.id }: { id?: string }) { useConnectionLaunchOptions(id); return null; }

/** The list row owns intent; this harness mirrors useQuickAccessIntent consumers
 *  so the widget only mounts its controls after row hover or keyboard focus. */
function IntentHost({ children }: { children: (intent: QuickAccessIntent | null, intentExplicit: boolean) => ReactElement }) {
  const { intentFor, intentExplicit, rowIntentHandlers } = useQuickAccessIntent();
  return <>
    <div data-testid="intent-row" {...rowIntentHandlers(host.id)}>
      <button>Row focus</button>
      {children(intentFor(host.id), intentExplicit(host.id))}
    </div>
    <button>Outside</button>
  </>;
}

it.each(["pointer", "focus"] as const)("ends the primary button observer after %s intent leaves", async (input) => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const sshOptions = {
    hostId: host.id,
    protocols: [{ protocol: "ssh", render: "buttons", accounts: [{
      entryId: "user:ssh:me", kind: "personal", label: "Me", source: {}, isDefault: true, requiresInput: false,
    }] }],
  };
  client.setQueryData(connectionLaunchOptionsQueryKey(host.id), sshOptions);
  fetchOptions.mockReset();
  fetchOptions.mockResolvedValue(sshOptions);
  render(<QueryClientProvider client={client}><TooltipProvider>
    <IntentHost>{(intent, intentExplicit) => (
      <QuickAccessButtons host={host} config={{ ...DEFAULT_TREE_CONFIG.quickAccess, protocols: ["ssh"] }} intent={intent} intentExplicit={intentExplicit} onConnect={() => {}} />
    )}</IntentHost>
  </TooltipProvider></QueryClientProvider>);
  const row = screen.getByTestId("intent-row");
  const active = () => client.getQueryCache().find({ queryKey: connectionLaunchOptionsQueryKey(host.id) })?.isActive();
  if (input === "pointer") fireEvent.pointerEnter(row);
  else act(() => screen.getByRole("button", { name: "Row focus" }).focus());
  await screen.findByRole("button", { name: "Connect" });
  expect(active()).toBe(true);
  if (input === "pointer") fireEvent.pointerLeave(row);
  else act(() => screen.getByRole("button", { name: "Outside" }).focus());
  await waitFor(() => expect(active()).toBe(false));
});

it("retains intent while pointer or focus remains inside the row", async () => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const sshOptions = {
    hostId: host.id,
    protocols: [{ protocol: "ssh", render: "buttons", accounts: [
      { entryId: "config:ssh:0", kind: "shared", label: "Shared", username: "shared", source: {}, isDefault: false, requiresInput: false },
      { entryId: "user:ssh:me", kind: "personal", label: "Me", username: "me", source: {}, isDefault: true, requiresInput: false },
    ] }],
  };
  client.setQueryData(connectionLaunchOptionsQueryKey(host.id), sshOptions);
  fetchOptions.mockReset();
  fetchOptions.mockResolvedValue(sshOptions);
  render(<QueryClientProvider client={client}><TooltipProvider>
    <IntentHost>{(intent, intentExplicit) => (
      <QuickAccessButtons host={host} config={{ ...DEFAULT_TREE_CONFIG.quickAccess, protocols: ["ssh"] }} intent={intent} intentExplicit={intentExplicit} onConnect={() => {}} />
    )}</IntentHost>
  </TooltipProvider></QueryClientProvider>);
  const row = screen.getByTestId("intent-row");
  const active = () => client.getQueryCache().find({ queryKey: connectionLaunchOptionsQueryKey(host.id) })?.isActive();
  fireEvent.pointerEnter(row);
  const primary = await screen.findByRole("button", { name: "Connect" });
  const dropdown = screen.getByRole("button", { name: "Other connection options" });
  act(() => primary.focus());
  fireEvent.pointerLeave(row);
  expect(active()).toBe(true);
  act(() => dropdown.focus());
  expect(active()).toBe(true);
  act(() => screen.getByRole("button", { name: "Outside" }).focus());
  await waitFor(() => expect(active()).toBe(false));
});

it("refreshes cached app options once for intent and shares the in-flight request", async () => {
  let resolve!: (value: ReturnType<typeof options>) => void;
  fetchOptions.mockReset();
  fetchOptions.mockImplementation(() => new Promise((done) => { resolve = done; }));
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  client.setQueryData(["connections", "launch-options", host.id], options("old"), { updatedAt: Date.now() - 1000 });
  render(<QueryClientProvider client={client}><InspectorObserver /><TooltipProvider>
    <IntentHost>{(intent, intentExplicit) => (
      <QuickAccessButtons host={host} config={{ ...DEFAULT_TREE_CONFIG.quickAccess, protocols: ["app"] }} intent={intent} intentExplicit={intentExplicit} onConnect={() => {}} />
    )}</IntentHost>
  </TooltipProvider></QueryClientProvider>);
  fireEvent.pointerEnter(screen.getByTestId("intent-row"));
  await waitFor(() => expect(fetchOptions).toHaveBeenCalledTimes(1));
  // The cached prefetch predates the intent, so no control appears while the
  // scoped request is still in flight.
  expect(screen.queryByTestId("quick-access-target")).not.toBeInTheDocument();
  expect(screen.queryByRole("menuitem", { name: /old/i })).not.toBeInTheDocument();
  await act(async () => { resolve(options("fresh")); await Promise.resolve(); });
  fireEvent.pointerDown(await screen.findByTestId("quick-access-target"), { button: 0, ctrlKey: false });
  expect(await screen.findByRole("menuitem", { name: /fresh/i })).toBeInTheDocument();
  expect(fetchOptions).toHaveBeenCalledTimes(1);
});

it("warms the shared launch-options entry on host row intent before selection", async () => {
  fetchOptions.mockReset();
  fetchOptions.mockResolvedValue(options("hover"));
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const onSelectHost = vi.fn();
  render(
    <QueryClientProvider client={client}>
      <TooltipProvider>
        <TreeView
          hosts={[host]}
          selectedHost={null}
          onSelectHost={onSelectHost}
          onConnect={() => {}}
          config={DEFAULT_TREE_CONFIG}
        />
      </TooltipProvider>
    </QueryClientProvider>,
  );

  expect(fetchOptions).not.toHaveBeenCalled();
  fireEvent.pointerEnter(screen.getByText(host.name).closest<HTMLElement>(".connection-tree-row")!);

  await waitFor(() => expect(fetchOptions).toHaveBeenCalledTimes(1));
  await waitFor(() =>
    expect(client.getQueryData(connectionLaunchOptionsQueryKey(host.id))).toEqual(options("hover")),
  );
  expect(onSelectHost).not.toHaveBeenCalled();
});

it("does not warm launch options on row intent without CONNECT permission", async () => {
  fetchOptions.mockReset();
  permissions.allowed = false;
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  try {
    render(
      <QueryClientProvider client={client}>
        <TooltipProvider>
          <TreeView
            hosts={[host]}
            selectedHost={null}
            onSelectHost={() => {}}
            onConnect={() => {}}
            config={DEFAULT_TREE_CONFIG}
          />
        </TooltipProvider>
      </QueryClientProvider>,
    );

    fireEvent.pointerEnter(screen.getByText(host.name).closest<HTMLElement>(".connection-tree-row")!);
    await act(async () => { await Promise.resolve(); });
    expect(fetchOptions).not.toHaveBeenCalled();
  } finally {
    permissions.allowed = true;
  }
});

it("aborts the old inspector request while its non-intentful quick-access row remains mounted", async () => {
  const signals = new Map<string, AbortSignal>();
  fetchOptions.mockReset();
  fetchOptions.mockImplementation((id: string, signal: AbortSignal) => {
    signals.set(id, signal);
    return new Promise(() => {});
  });
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const row = <QuickAccessButtons host={host} config={{ ...DEFAULT_TREE_CONFIG.quickAccess, protocols: ["ssh"] }} onConnect={() => {}} />;
  const view = render(<QueryClientProvider client={client}>{row}<InspectorObserver /></QueryClientProvider>);
  await waitFor(() => expect(signals.has(host.id)).toBe(true));
  view.rerender(<QueryClientProvider client={client}>{row}<InspectorObserver id="other" /></QueryClientProvider>);
  await waitFor(() => expect(signals.get(host.id)?.aborted).toBe(true));
  expect(signals.get("other")?.aborted).toBe(false);
});

it("ends a tree row's launch observer when the pointer leaves", async () => {
  let signal: AbortSignal | undefined;
  fetchOptions.mockReset();
  fetchOptions.mockImplementation((_id: string, requestSignal: AbortSignal) => {
    signal = requestSignal;
    return new Promise(() => {});
  });
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(<QueryClientProvider client={client}><TooltipProvider>
    <TreeView hosts={[host]} selectedHost={null} onSelectHost={() => {}} onConnect={() => {}} config={DEFAULT_TREE_CONFIG} />
  </TooltipProvider></QueryClientProvider>);
  const row = screen.getByText(host.name).closest<HTMLElement>(".connection-tree-row")!;
  fireEvent.pointerEnter(row);
  await waitFor(() => expect(signal).toBeDefined());
  fireEvent.pointerLeave(row);
  await waitFor(() => expect(signal?.aborted).toBe(true));
});

it("applies the shared intent lifecycle to table row events", () => {
  function Table() {
    const { intentStartedAt, rowIntentHandlers } = useQuickAccessIntent();
    return <>
      <output>{intentStartedAt(host.id) === null ? "inactive" : "active"}</output>
      <DataTable columns={[{ key: "name", label: "Name" }]} data={[host]}
        getRowKey={(row) => row.id} rowIntentHandlers={(row) => rowIntentHandlers(row.id)} />
    </>;
  }
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(<QueryClientProvider client={client}><Table /></QueryClientProvider>);
  const row = screen.getByText(host.name).closest("tr")!;
  expect(screen.getByText("inactive")).toBeInTheDocument();
  fireEvent.pointerEnter(row);
  expect(screen.getByText("active")).toBeInTheDocument();
  fireEvent.pointerLeave(row);
  expect(screen.getByText("inactive")).toBeInTheDocument();
});

/** Renders the real TreeView row intent + QuickAccessButtons against the mocked
 *  launch-options API, so the settle window is exercised end to end. */
function renderTree() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <TooltipProvider>
        <TreeView
          hosts={[host]}
          selectedHost={null}
          onSelectHost={() => {}}
          onConnect={() => {}}
          config={DEFAULT_TREE_CONFIG}
        />
      </TooltipProvider>
    </QueryClientProvider>,
  );
  return screen.getByText(host.name).closest<HTMLElement>(".connection-tree-row")!;
}

it("reads launch options only after a pointer rests, not on a fast crossing", async () => {
  vi.useFakeTimers();
  try {
    fetchOptions.mockReset();
    fetchOptions.mockResolvedValue(options("hover"));
    const row = renderTree();

    // A sweep crosses the row and leaves before the settle window elapses.
    fireEvent.pointerEnter(row);
    fireEvent.pointerLeave(row);
    await act(async () => { vi.advanceTimersByTime(500); await Promise.resolve(); });
    expect(fetchOptions).not.toHaveBeenCalled();

    // The same row, held past the settle window, still warms the cache once.
    fireEvent.pointerEnter(row);
    await act(async () => { vi.advanceTimersByTime(250); await Promise.resolve(); });
    expect(fetchOptions).toHaveBeenCalledTimes(1);
  } finally {
    vi.useRealTimers();
  }
});

it("reads launch options immediately on keyboard row focus without the settle wait", async () => {
  vi.useFakeTimers();
  try {
    fetchOptions.mockReset();
    fetchOptions.mockResolvedValue(options("focus"));
    const row = renderTree();

    fireEvent.focus(row);
    // No timers advance: explicit intent must not wait for the pointer window.
    await act(async () => { await Promise.resolve(); await Promise.resolve(); });
    expect(fetchOptions).toHaveBeenCalledTimes(1);
  } finally {
    vi.useRealTimers();
  }
});

it("promotes a pending pointer hover to immediate keyboard focus", async () => {
  vi.useFakeTimers();
  try {
    fetchOptions.mockReset();
    fetchOptions.mockResolvedValue(options("focus"));
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(<QueryClientProvider client={client}><TooltipProvider>
      <IntentHost>{(intent, intentExplicit) => (
        <QuickAccessButtons host={host} config={{ ...DEFAULT_TREE_CONFIG.quickAccess, protocols: ["ssh"] }} intent={intent} intentExplicit={intentExplicit} onConnect={() => {}} />
      )}</IntentHost>
    </TooltipProvider></QueryClientProvider>);

    const row = screen.getByTestId("intent-row");
    fireEvent.pointerEnter(row);
    await act(async () => { await Promise.resolve(); });
    expect(fetchOptions).not.toHaveBeenCalled();

    act(() => screen.getByRole("button", { name: "Row focus" }).focus());
    // Focus is explicit: no timer may be required before the read starts.
    await act(async () => { await Promise.resolve(); await Promise.resolve(); });
    expect(fetchOptions).toHaveBeenCalledTimes(1);
  } finally {
    vi.useRealTimers();
  }
});

it("does not invalidate an active inspector query on a fast pointer crossing", async () => {
  vi.useFakeTimers();
  try {
    fetchOptions.mockReset();
    fetchOptions.mockResolvedValue(options("fresh"));
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(connectionLaunchOptionsQueryKey(host.id), options("old"), { updatedAt: Date.now() - 1000 });
    render(<QueryClientProvider client={client}><InspectorObserver /><TooltipProvider>
      <IntentHost>{(intent, intentExplicit) => (
        <QuickAccessButtons host={host} config={{ ...DEFAULT_TREE_CONFIG.quickAccess, protocols: ["app"] }} intent={intent} intentExplicit={intentExplicit} onConnect={() => {}} />
      )}</IntentHost>
    </TooltipProvider></QueryClientProvider>);

    const row = screen.getByTestId("intent-row");
    fireEvent.pointerEnter(row);
    fireEvent.pointerLeave(row);
    await act(async () => { vi.advanceTimersByTime(500); await Promise.resolve(); });
    // The active inspector entry predates the intent, but a crossing must not
    // invalidate it; only a settled hover may refresh it.
    expect(fetchOptions).not.toHaveBeenCalled();

    fireEvent.pointerEnter(row);
    await act(async () => {
      vi.advanceTimersByTime(250);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(fetchOptions).toHaveBeenCalledTimes(1);
  } finally {
    vi.useRealTimers();
  }
});

it("cancels a pending settle timer when the row unmounts", async () => {
  vi.useFakeTimers();
  try {
    fetchOptions.mockReset();
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const view = render(<QueryClientProvider client={client}><TooltipProvider>
      <IntentHost>{(intent, intentExplicit) => (
        <QuickAccessButtons host={host} config={{ ...DEFAULT_TREE_CONFIG.quickAccess, protocols: ["ssh"] }} intent={intent} intentExplicit={intentExplicit} onConnect={() => {}} />
      )}</IntentHost>
    </TooltipProvider></QueryClientProvider>);

    fireEvent.pointerEnter(screen.getByTestId("intent-row"));
    expect(vi.getTimerCount()).toBeGreaterThan(0);
    view.unmount();
    expect(vi.getTimerCount()).toBe(0);
    await act(async () => { vi.advanceTimersByTime(500); await Promise.resolve(); });
    expect(fetchOptions).not.toHaveBeenCalled();
  } finally {
    vi.useRealTimers();
  }
});

it("keeps a pointer intent's own identity when keyboard focus overlaps it", async () => {
  vi.useFakeTimers();
  try {
    const hostB = { ...host, id: testUuid("target-b"), name: "target-b" };
    function TwoRows() {
      const { intentFor, intentExplicit, rowIntentHandlers } = useQuickAccessIntent();
      const a = intentFor(host.id);
      return <>
        <div data-testid="row-a" {...rowIntentHandlers(host.id)}><button>focus-a</button></div>
        <div data-testid="row-b" {...rowIntentHandlers(hostB.id)}><button>focus-b</button></div>
        <button>outside</button>
        <output data-testid="a-token">{a?.token ?? 0}</output>
        <output data-testid="a-mono">{a?.startedMono ?? 0}</output>
        <output data-testid="a-explicit">{intentExplicit(host.id) ? "yes" : "no"}</output>
      </>;
    }
    render(<TwoRows />);

    act(() => screen.getByRole("button", { name: "focus-a" }).focus());
    const focusToken = Number(screen.getByTestId("a-token").textContent);
    const focusMono = Number(screen.getByTestId("a-mono").textContent);
    expect(focusToken).toBeGreaterThan(0);
    expect(screen.getByTestId("a-explicit")).toHaveTextContent("yes");

    await act(async () => { vi.advanceTimersByTime(250); await Promise.resolve(); });

    // The pointer gets a fresh entry, not the focus entry's age.
    fireEvent.pointerEnter(screen.getByTestId("row-a"));
    const pointerToken = Number(screen.getByTestId("a-token").textContent);
    const pointerMono = Number(screen.getByTestId("a-mono").textContent);
    expect(pointerToken).not.toBe(focusToken);
    expect(pointerMono).toBeGreaterThan(focusMono);
    expect(screen.getByTestId("a-explicit")).toHaveTextContent("yes");

    // Focus moves away; A is not active, and when it resumes as a pointer it is
    // no longer explicit and still carries the pointer entry's own clock.
    act(() => screen.getByRole("button", { name: "focus-b" }).focus());
    expect(screen.getByTestId("a-token")).toHaveTextContent("0");
    act(() => screen.getByRole("button", { name: "outside" }).focus());
    expect(Number(screen.getByTestId("a-token").textContent)).toBe(pointerToken);
    expect(Number(screen.getByTestId("a-mono").textContent)).toBe(pointerMono);
    expect(screen.getByTestId("a-explicit")).toHaveTextContent("no");
  } finally {
    vi.useRealTimers();
  }
});
