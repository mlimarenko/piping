import { act, renderHook, waitFor } from "@testing-library/react";
import { focusManager, QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { type PropsWithChildren, useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { PermissionsContext } from "@/shared/auth/permissionsContext";
import { getHostLabels } from "./api";
import { useHostLabels } from "./useHostLabels";

vi.mock("./api", () => ({ getHostLabels: vi.fn() }));

const TEST_PERMISSIONS = {
  roles: [],
  isAdmin: false,
  can: () => false,
  canAny: () => false,
  hasRole: () => false,
  userId: "test-user",
  scopeKey: "test:host-labels",
};

const clients: QueryClient[] = [];
function createClient(): QueryClient {
  const created = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: 0 } } });
  clients.push(created);
  return created;
}

function Wrapper({ children }: PropsWithChildren) {
  const [client] = useState(createClient);
  return (
    <PermissionsContext.Provider value={TEST_PERMISSIONS}>
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    </PermissionsContext.Provider>
  );
}

/** Query client only — deliberately no permission provider. */
function ClientOnlyWrapper({ children }: PropsWithChildren) {
  const [client] = useState(createClient);
  return <QueryClientProvider client={client}>{children}</QueryClientProvider>;
}

function response(ids: string[]) {
  return { hosts: ids.map((host_id) => ({ host_id, metrics: [], alerts: [], updated_at: null, stale: false, alerts_updated_at: null, alerts_stale: true })) };
}

afterEach(() => {
  for (const client of clients.splice(0)) client.clear();
  vi.resetAllMocks();
});

describe("useHostLabels request budget", () => {
  it("keeps the inspected host and a stable snapshot while the next rendered window is pending", async () => {
    let resolveWindow!: (value: ReturnType<typeof response>) => void;
    vi.mocked(getHostLabels).mockImplementation((ids) => ids.includes("next")
      ? new Promise((resolve) => { resolveWindow = resolve; })
      : Promise.resolve(response(ids)));
    const { result, rerender } = renderHook(
      ({ ids }) => useHostLabels(ids, { retainPrevious: false, inspectedHostId: "inspected" }),
      { wrapper: Wrapper, initialProps: { ids: ["inspected"] } },
    );
    await waitFor(() => expect(result.current.byHost.has("inspected")).toBe(true));
    const before = result.current.byHost;
    rerender({ ids: ["next"] });
    await waitFor(() => expect(getHostLabels).toHaveBeenCalledTimes(2));
    expect(result.current.isLoading).toBe(true);
    expect(result.current.byHost).toBe(before);
    act(() => resolveWindow(response(["next"])));
    await waitFor(() => expect(result.current.byHost.has("next")).toBe(true));
    expect(result.current.byHost.get("inspected")).toBe(before.get("inspected"));
    expect(vi.mocked(getHostLabels).mock.calls.map(([ids]) => ids)).toEqual([["inspected"], ["next"]]);
  });

  it("drops a previously displayed host after a failed refresh in the status-only view", async () => {
    vi.mocked(getHostLabels)
      .mockResolvedValueOnce(response(["host-1"]))
      .mockRejectedValueOnce(new Error("label refresh unavailable"));
    const { result } = renderHook(() => useHostLabels(["host-1"], { retainPrevious: false }), { wrapper: Wrapper });
    await waitFor(() => expect(result.current.byHost.has("host-1")).toBe(true));
    await act(async () => { await clients[0]!.invalidateQueries({ queryKey: ["monitoring", "host-labels"] }); });
    await waitFor(() => expect(result.current.byHost.has("host-1")).toBe(false));
    expect(getHostLabels).toHaveBeenCalledTimes(2);
  });

  it("catches up stale visible labels on focus without fetching fresh or empty windows", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-01-01T00:00:00Z"));
    let visibility: DocumentVisibilityState = "visible";
    const originalVisibility = Object.getOwnPropertyDescriptor(document, "visibilityState");
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => visibility });
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 0, refetchOnWindowFocus: false } },
    });
    clients.push(client);
    const wrapper = ({ children }: PropsWithChildren) => (
      <PermissionsContext.Provider value={TEST_PERMISSIONS}>
        <QueryClientProvider client={client}>{children}</QueryClientProvider>
      </PermissionsContext.Provider>
    );
    vi.mocked(getHostLabels)
      .mockResolvedValueOnce(response(["host-1"]))
      .mockResolvedValueOnce({ hosts: response(["host-1"]).hosts.map((entry) => ({ ...entry, stale: true })) });
    const setVisibility = async (next: DocumentVisibilityState) => {
      visibility = next;
      await act(async () => {
        document.dispatchEvent(new Event("visibilitychange", { bubbles: true }));
        await vi.advanceTimersByTimeAsync(1);
      });
    };
    try {
      const { result, rerender, unmount } = renderHook(({ ids }) => useHostLabels(ids), {
        wrapper, initialProps: { ids: ["host-1"] },
      });
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      expect(result.current.byHost.get("host-1")?.stale).toBe(false);
      await setVisibility("hidden");
      await setVisibility("visible");
      expect(getHostLabels).toHaveBeenCalledTimes(1);
      await setVisibility("hidden");
      await act(async () => { await vi.advanceTimersByTimeAsync(15_000); });
      await setVisibility("visible");
      expect(getHostLabels).toHaveBeenCalledTimes(2);
      expect(result.current.byHost.get("host-1")?.stale).toBe(true);
      rerender({ ids: [] });
      await setVisibility("hidden");
      await act(async () => { await vi.advanceTimersByTimeAsync(15_000); });
      await setVisibility("visible");
      expect(getHostLabels).toHaveBeenCalledTimes(2);
      unmount();
    } finally {
      if (originalVisibility) Object.defineProperty(document, "visibilityState", originalVisibility);
      else Reflect.deleteProperty(document, "visibilityState");
      focusManager.setFocused(undefined);
      vi.useRealTimers();
    }
  });

  it("starts no request and reports an empty non-stale result without a permission scope", () => {
    const { result } = renderHook(() => useHostLabels(["host-1"]), { wrapper: ClientOnlyWrapper });

    act(() => {
      focusManager.setFocused(false);
      focusManager.setFocused(true);
      focusManager.setFocused(undefined);
    });
    expect(getHostLabels).not.toHaveBeenCalled();
    expect(result.current.byHost.size).toBe(0);
    expect(result.current.isLoading).toBe(false);
    expect(result.current.stale).toBe(false);
  });

  it("keeps successful batches when one batch fails and releases its request slot", async () => {
    vi.mocked(getHostLabels).mockImplementation((ids) =>
      ids[0] === "host-0" ? Promise.reject(new Error("Labels unavailable")) : Promise.resolve(response(ids)),
    );
    const ids = Array.from({ length: 151 }, (_, index) => `host-${index}`);
    const { result } = renderHook(() => useHostLabels(ids), { wrapper: Wrapper });
    await waitFor(() => expect(result.current.isLoading).toBe(false));
    expect(result.current.byHost.size).toBe(101);
    expect(result.current.byHost.has("host-150")).toBe(true);
  });

  it("fetches every host in a large inventory with at most two active requests", async () => {
    let active = 0;
    let peak = 0;
    vi.mocked(getHostLabels).mockImplementation(async (ids) => {
      active += 1;
      peak = Math.max(peak, active);
      await new Promise<void>((resolve) => queueMicrotask(resolve));
      active -= 1;
      return response(ids);
    });
    const ids = Array.from({ length: 4218 }, (_, index) => `host-${index}`);
    const { result } = renderHook(() => useHostLabels(ids), { wrapper: Wrapper });
    await waitFor(() => expect(result.current.byHost.size).toBe(ids.length));
    expect(peak).toBeLessThanOrEqual(2);
    expect(vi.mocked(getHostLabels).mock.calls.every(([batch]) => batch.length <= 50)).toBe(true);
  });

  it("does not silently drop hosts past the former 5000-id cap", async () => {
    vi.mocked(getHostLabels).mockImplementation((ids) => Promise.resolve(response(ids)));
    const ids = Array.from({ length: 5001 }, (_, index) => `host-${index}`);
    const { result } = renderHook(() => useHostLabels(ids), { wrapper: Wrapper });
    await waitFor(() => expect(result.current.byHost.size).toBe(ids.length));
    expect(result.current.byHost.has("host-5000")).toBe(true);
  });

  it("does not fetch empty or duplicate ids", async () => {
    vi.mocked(getHostLabels).mockImplementation((ids) => Promise.resolve(response(ids)));
    const { result } = renderHook(() => useHostLabels(["", "host-1", "host-1", "host-2"]), { wrapper: Wrapper });
    await waitFor(() => expect(result.current.byHost.size).toBe(2));
    expect(getHostLabels).toHaveBeenCalledTimes(1);
    expect(vi.mocked(getHostLabels).mock.calls[0]?.[0]).toEqual(["host-1", "host-2"]);
  });

  it("cancels obsolete viewport requests before starting labels for the next window", async () => {
    const pendingSignals: AbortSignal[] = [];
    vi.mocked(getHostLabels).mockImplementation((ids, signal) => {
      if (ids[0] === "next-host") return Promise.resolve(response(ids));
      if (!signal) return new Promise(() => undefined);
      pendingSignals.push(signal);
      return new Promise((_resolve, reject) => {
        signal.addEventListener("abort", () => reject(new DOMException("Cancelled", "AbortError")), { once: true });
      });
    });
    const ids = Array.from({ length: 200 }, (_, index) => `old-${index}`);
    const { result, rerender } = renderHook(({ visible }) => useHostLabels(visible), {
      wrapper: Wrapper, initialProps: { visible: ids },
    });
    await waitFor(() => expect(pendingSignals).toHaveLength(2));
    act(() => rerender({ visible: ["next-host"] }));
    await waitFor(() => expect(result.current.byHost.has("next-host")).toBe(true));
    expect(pendingSignals.every((signal) => signal.aborted)).toBe(true);
    expect(result.current.byHost.size).toBe(1);
  });

  it("keeps labels for hosts that already loaded while the next scroll window is still pending", async () => {
    let resolveNext: (() => void) | null = null;
    vi.mocked(getHostLabels).mockImplementation((ids) => {
      if (ids[0] === "next-host") {
        return new Promise((resolve) => { resolveNext = () => resolve(response(ids)); });
      }
      return Promise.resolve(response(ids));
    });
    const { result, rerender } = renderHook(({ visible }) => useHostLabels(visible), {
      wrapper: Wrapper, initialProps: { visible: ["old-1", "old-2"] },
    });
    await waitFor(() => expect(result.current.byHost.size).toBe(2));
    act(() => rerender({ visible: ["next-host"] }));
    // The next batch has not answered yet; rows already labelled must keep
    // their entry instead of flashing "Неизвестно" during the scroll.
    expect(result.current.byHost.has("old-1")).toBe(true);
    expect(result.current.byHost.has("old-2")).toBe(true);
    await waitFor(() => expect(resolveNext).not.toBeNull());
    act(() => { resolveNext!(); });
    await waitFor(() => expect(result.current.byHost.has("next-host")).toBe(true));
    expect(result.current.byHost.has("old-1")).toBe(true);
  });
});
