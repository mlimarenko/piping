import { act, renderHook, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { type PropsWithChildren, useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { PermissionsContext } from "@/shared/auth/permissionsContext";
import { getHostMetricSelections } from "./api";
import { useHostMetricSelections } from "./useHostMetricSelections";

vi.mock("./api", () => ({ getHostMetricSelections: vi.fn() }));

const TEST_PERMISSIONS = {
  roles: [],
  isAdmin: false,
  can: () => false,
  canAny: () => false,
  hasRole: () => false,
  userId: "test-user",
  scopeKey: "test:host-selections",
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

function hostSelection(hostId: string) {
  return { host_id: hostId, configured: true, metrics: [], resolved_source_types: [] };
}

function response(ids: string[]) {
  return { hosts: ids.map(hostSelection) };
}

afterEach(() => {
  for (const client of clients.splice(0)) client.clear();
  vi.resetAllMocks();
});

describe("useHostMetricSelections request budget", () => {
  it("starts no request and fails closed without an authoritative permission scope", () => {
    const { result } = renderHook(() => useHostMetricSelections(["host-1"]), {
      wrapper: ClientOnlyWrapper,
    });

    expect(getHostMetricSelections).not.toHaveBeenCalled();
    expect(result.current.byHost.size).toBe(0);
    expect(result.current.isLoading).toBe(false);
    expect(result.current.isError).toBe(true);
  });

  it("fetches every target in a large window with at most two active requests of 50 ids", async () => {
    let active = 0;
    let peak = 0;
    vi.mocked(getHostMetricSelections).mockImplementation(async (ids) => {
      active += 1;
      peak = Math.max(peak, active);
      await new Promise<void>((resolve) => queueMicrotask(resolve));
      active -= 1;
      return response(ids);
    });
    const ids = Array.from({ length: 151 }, (_, index) => `host-${index}`);
    const { result } = renderHook(() => useHostMetricSelections(ids), { wrapper: Wrapper });

    await waitFor(() => expect(result.current.byHost.size).toBe(ids.length));
    expect(peak).toBeLessThanOrEqual(2);
    expect(vi.mocked(getHostMetricSelections).mock.calls.every(([batch]) => batch.length <= 50)).toBe(true);
  });

  it("does not fetch empty or duplicate ids and exposes no error on success", async () => {
    vi.mocked(getHostMetricSelections).mockImplementation((ids) => Promise.resolve(response(ids)));
    const { result } = renderHook(() => useHostMetricSelections(["", "host-1", "host-1", "host-2"]), {
      wrapper: Wrapper,
    });

    await waitFor(() => expect(result.current.byHost.size).toBe(2));
    expect(getHostMetricSelections).toHaveBeenCalledTimes(1);
    expect(vi.mocked(getHostMetricSelections).mock.calls[0]?.[0]).toEqual(["host-1", "host-2"]);
    expect(result.current.isError).toBe(false);
  });

  it("replaces a previously visible selection with the authoritative hidden placeholder", async () => {
    let hidden = false;
    vi.mocked(getHostMetricSelections).mockImplementation((ids) =>
      Promise.resolve({
        hosts: ids.map((hostId) => hidden
          ? { host_id: hostId, configured: false, metrics: [], resolved_source_types: [] }
          : hostSelection(hostId)),
      }),
    );
    const client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: 0 } } });
    clients.push(client);
    const { result } = renderHook(() => useHostMetricSelections(["host-1"]), {
      wrapper: ({ children }) => (
        <PermissionsContext.Provider value={TEST_PERMISSIONS}>
          <QueryClientProvider client={client}>{children}</QueryClientProvider>
        </PermissionsContext.Provider>
      ),
    });
    await waitFor(() => expect(result.current.byHost.get("host-1")?.configured).toBe(true));

    hidden = true;
    await act(async () => { await client.refetchQueries(); });
    await waitFor(() => expect(result.current.byHost.get("host-1")?.configured).toBe(false));
    expect(result.current.byHost.get("host-1")?.metrics).toEqual([]);
  });

  it("reports a failed batch so callers fail closed, keeping successful hosts", async () => {
    vi.mocked(getHostMetricSelections).mockImplementation((ids) =>
      ids[0] === "host-0"
        ? Promise.reject(new Error("monitoring configuration denied"))
        : Promise.resolve(response(ids)),
    );
    const ids = Array.from({ length: 151 }, (_, index) => `host-${index}`);
    const { result } = renderHook(() => useHostMetricSelections(ids), { wrapper: Wrapper });

    await waitFor(() => expect(result.current.isLoading).toBe(false));
    expect(result.current.isError).toBe(true);
    expect(result.current.byHost.has("host-150")).toBe(true);
    expect(result.current.byHost.has("host-0")).toBe(false);
  });

  it("keeps the last known selection for hosts that already loaded while the next window is pending", async () => {
    let resolveNext: (() => void) | null = null;
    vi.mocked(getHostMetricSelections).mockImplementation((ids) => {
      if (ids[0] === "next-host") {
        return new Promise((resolve) => { resolveNext = () => resolve(response(ids)); });
      }
      return Promise.resolve(response(ids));
    });
    const { result, rerender } = renderHook(({ visible }) => useHostMetricSelections(visible), {
      wrapper: Wrapper,
      initialProps: { visible: ["old-1", "old-2"] },
    });
    await waitFor(() => expect(result.current.byHost.size).toBe(2));

    act(() => rerender({ visible: ["next-host"] }));
    expect(result.current.byHost.has("old-1")).toBe(true);
    await waitFor(() => expect(resolveNext).not.toBeNull());
    act(() => { resolveNext!(); });
    await waitFor(() => expect(result.current.byHost.has("next-host")).toBe(true));
    expect(result.current.byHost.has("old-1")).toBe(true);
  });

  it("cancels obsolete viewport requests before starting the next window", async () => {
    const pendingSignals: AbortSignal[] = [];
    vi.mocked(getHostMetricSelections).mockImplementation((ids, signal) => {
      if (ids[0] === "next-host") return Promise.resolve(response(ids));
      if (!signal) return new Promise(() => undefined);
      pendingSignals.push(signal);
      return new Promise((_resolve, reject) => {
        signal.addEventListener("abort", () => reject(new DOMException("Cancelled", "AbortError")), { once: true });
      });
    });
    const ids = Array.from({ length: 200 }, (_, index) => `old-${index}`);
    const { result, rerender } = renderHook(({ visible }) => useHostMetricSelections(visible), {
      wrapper: Wrapper,
      initialProps: { visible: ids },
    });
    await waitFor(() => expect(pendingSignals).toHaveLength(2));

    act(() => rerender({ visible: ["next-host"] }));
    await waitFor(() => expect(result.current.byHost.has("next-host")).toBe(true));
    expect(pendingSignals.every((signal) => signal.aborted)).toBe(true);
    expect(result.current.byHost.size).toBe(1);
  });
});
