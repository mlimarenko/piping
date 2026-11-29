import { render, renderHook, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";
import type { ReactNode } from "react";
import "@/shared/i18n";
import { RunOutcomeSummary } from "./RunOutcomeSummary";
import { useAccumulatedRunEvents, useAccumulatedRunGroupEvents } from "./useAccumulatedRunGroupEvents";

const api = vi.hoisted(() => ({ list: vi.fn(), listRun: vi.fn() }));
vi.mock("@/features/playbooks/api", () => ({ listPlaybookRunGroupEvents: api.list, listPlaybookRunEvents: api.listRun }));

describe("persisted run event replay", () => {
  it("fetches the committed receipt on completion without a live frame or duplicates", async () => {
    const event = { id: "receipt", run_id: "run", run_group_id: "group", event_sequence: 1, event_kind: "result", event_type: "collected_facts_ingest_verified", server_verified_ingest: true, payload: {}, created_at: "2026-07-08T00:00:00Z" };
    api.list.mockReset().mockResolvedValueOnce({ items: [] }).mockResolvedValue({ items: [event] });
    const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } });
    const wrapper = ({ children }: { children: ReactNode }) => <QueryClientProvider client={client}>{children}</QueryClientProvider>;
    const { result, rerender, unmount } = renderHook(({ terminal }) => useAccumulatedRunGroupEvents("group", true, terminal), { wrapper, initialProps: { terminal: false } });
    await waitFor(() => expect(result.current.isPending).toBe(false));
    expect(result.current.events).toEqual([]);
    rerender({ terminal: true });
    await waitFor(() => expect(result.current.events).toHaveLength(1));
    expect(result.current.events[0]?.id).toBe("receipt");
    await client.refetchQueries({ queryKey: ["playbooks", "run-group-events", "group"] });
    await waitFor(() => expect(result.current.events).toHaveLength(1));
    unmount();
    client.clear();
  });

  it("drains run offset pages on completion and displays a receipt beyond the first 500 rows", async () => {
    const ordinary = Array.from({ length: 500 }, (_, index) => ({
      id: `event-${index}`, run_id: "run", run_group_id: "group", event_sequence: index === 499 ? 1 : index + 1,
      event_kind: "stdout", event_type: "console_line", payload: {}, created_at: "2026-07-08T00:00:00Z",
    }));
    const receipt = {
      id: "receipt", run_id: "run", run_group_id: "group", event_sequence: 501,
      event_kind: "result", event_type: "collected_facts_ingest_verified", server_verified_ingest: true,
      created_at: "2026-07-08T00:00:00Z", payload: {
        connection_target_id: "11111111-1111-4111-8111-111111111111",
        inventory_id: "22222222-2222-4222-8222-222222222222", inventory_kind: "device",
        observed_at: "2026-07-08T00:00:00Z", collection_origin: "source_reported",
        groups: [{ group: "serial", collection: { status: "complete", reason: null }, write: { status: "success", reason: null, updated: 1, skipped: 0 } }],
      },
    };
    let completed = false;
    api.listRun.mockReset().mockImplementation((_id: string, params: { offset?: number }) => {
      if (!completed) return Promise.resolve({ items: [], total: 0 });
      if (params.offset === 0) return Promise.resolve({ items: ordinary, total: 501 });
      if (params.offset === 500) return Promise.resolve({ items: [receipt], total: 501 });
      return Promise.resolve({ items: [], total: 501 });
    });
    const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } });
    function View({ terminal }: { terminal: boolean }) {
      const query = useAccumulatedRunEvents("run", true, terminal);
      return <><span data-testid="count">{query.events.length}</span><RunOutcomeSummary events={query.events} loading={query.isPending} failed={query.isError} /></>;
    }
    const view = render(<QueryClientProvider client={client}><View terminal={false} /></QueryClientProvider>);
    expect(await screen.findByText(/No server-recorded inventory write/)).toBeInTheDocument();
    completed = true;
    view.rerender(<QueryClientProvider client={client}><View terminal /></QueryClientProvider>);
    expect(await screen.findByText("Write · server-recorded")).toBeInTheDocument();
    expect(screen.getByText("Succeeded")).toBeInTheDocument();
    expect(screen.getByTestId("count")).toHaveTextContent("500");
    expect(api.listRun.mock.calls.some(([, params]) => params.offset === 500)).toBe(true);
    expect(api.listRun.mock.calls.some(([, params]) => params.offset > 500)).toBe(false);
    view.unmount();
    client.clear();
  });

  it("aborts an in-flight run page when the consumer unmounts", async () => {
    let signal: AbortSignal | undefined;
    api.listRun.mockReset().mockImplementation((_id: string, params: { signal: AbortSignal }) => {
      signal = params.signal;
      return new Promise(() => {});
    });
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const wrapper = ({ children }: { children: ReactNode }) => <QueryClientProvider client={client}>{children}</QueryClientProvider>;
    const hook = renderHook(() => useAccumulatedRunEvents("run", true, false), { wrapper });
    await waitFor(() => expect(api.listRun).toHaveBeenCalledOnce());
    expect(signal?.aborted).toBe(false);
    hook.unmount();
    expect(signal?.aborted).toBe(true);
    client.clear();
  });
});
