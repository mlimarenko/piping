import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { AllPermissions } from "@/test/permissions";
import type * as ApiModule from "./api";
import type { MetricSetDetail, MetricSetItemEntry, MetricSetItemRequest } from "./api";
import MetricSetEditor from "./MetricSetEditor";

const api = vi.hoisted(() => ({
  listMetricSets: vi.fn(),
  listMetricQueries: vi.fn(),
  createMetricSet: vi.fn(),
  updateMetricSet: vi.fn(),
  createMetricSetItem: vi.fn(),
  updateMetricSetItem: vi.fn(),
  deleteMetricSetItem: vi.fn(),
}));
vi.mock("./api", async (original) => ({ ...(await original<typeof ApiModule>()), ...api }));
vi.mock("@/shared/lib/notifications", () => ({ notify: vi.fn() }));

const stamps = { created_at: "2026-01-01T00:00:00Z", updated_at: "2026-01-01T00:00:00Z" };

function entry(
  id: string,
  slug: string,
  values: Pick<MetricSetItemEntry, "sort_order" | "show_in_list" | "show_in_hover" | "list_render"> & {
    label_override: string | null;
    unit_override: string | null;
  },
): MetricSetItemEntry {
  return {
    ...stamps,
    id,
    metric_set_id: "ms-1",
    metric_query_id: `mq-${id}`,
    metric_query_name: `${slug} metric`,
    metric_query_slug: slug,
    show_in_inspector: true,
    ...values,
  };
}

/** Persisted rows, kept mutable so the mock list read reflects every accepted write. */
let items: MetricSetItemEntry[];

function metricSet(): MetricSetDetail {
  return {
    ...stamps,
    id: "ms-1",
    name: "Core set",
    slug: "core",
    description: null,
    enabled: true,
    items: items.map((row) => ({ ...row })),
  };
}

function renderEditor() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  render(
    <QueryClientProvider client={client}>
      <AllPermissions>
        <MemoryRouter initialEntries={["/observability/sets/ms-1/edit"]}>
          <Routes>
            <Route path="/observability/sets/:id/edit" element={<MetricSetEditor />} />
          </Routes>
        </MemoryRouter>
      </AllPermissions>
    </QueryClientProvider>,
  );
}

async function renderedList() {
  return screen.findByRole("list", { name: "Metrics in this set" });
}

function rowAt(list: HTMLElement, index: number): HTMLElement {
  const row = within(list).getAllByRole("listitem")[index];
  if (!row) throw new Error(`metric set row ${index} is not rendered`);
  return row;
}

/** Name shown in each row, in rendered order. */
function rowLabels(list: HTMLElement): Array<string | null | undefined> {
  return within(list)
    .getAllByRole("listitem")
    .map((row) => row.querySelector("p")?.textContent);
}

/** Visible numeric order shown in each row, in rendered order. */
function rowOrders(list: HTMLElement): Array<string | null | undefined> {
  return within(list)
    .getAllByRole("listitem")
    .map((row) => row.firstElementChild?.textContent);
}

beforeEach(() => {
  vi.clearAllMocks();
  items = [
    entry("it-cpu", "cpu", {
      sort_order: 0,
      show_in_list: true,
      show_in_hover: true,
      list_render: "value",
      label_override: "CPU load",
      unit_override: "%",
    }),
    entry("it-mem", "mem", {
      sort_order: 1,
      show_in_list: false,
      show_in_hover: true,
      list_render: "gauge",
      label_override: null,
      unit_override: "MiB",
    }),
    entry("it-disk", "disk", {
      sort_order: 2,
      show_in_list: true,
      show_in_hover: false,
      list_render: "auto",
      label_override: "Disk free",
      unit_override: null,
    }),
  ];
  api.listMetricSets.mockImplementation(() => Promise.resolve({ items: [metricSet()], total: 1 }));
  api.listMetricQueries.mockResolvedValue({ items: [], total: 0 });
  api.updateMetricSetItem.mockImplementation(
    (_setId: string, itemId: string, body: MetricSetItemRequest) => {
      const saved = { ...items.find((row) => row.id === itemId)!, ...body } as MetricSetItemEntry;
      items = items.map((row) => (row.id === itemId ? saved : row));
      return Promise.resolve(saved);
    },
  );
});

describe("MetricSetEditor item order", () => {
  it("writes distinct target positions when moving an item down", async () => {
    renderEditor();
    const list = await renderedList();
    expect(rowLabels(list)).toEqual(["CPU load", "mem metric", "Disk free"]);

    fireEvent.click(within(rowAt(list, 0)).getByRole("button", {
      name: "Move metric down",
    }));

    // Both adjacent rows need distinct target positions; the rest keep theirs.
    await waitFor(() => expect(api.updateMetricSetItem).toHaveBeenCalledTimes(2));
    expect(api.updateMetricSetItem).toHaveBeenNthCalledWith(1, "ms-1", "it-mem", {
      metric_query_id: "mq-it-mem",
      show_in_inspector: true,
      show_in_list: false,
      show_in_hover: true,
      list_render: "gauge",
      sort_order: 0,
      label_override: null,
      unit_override: "MiB",
    });
    expect(api.updateMetricSetItem).toHaveBeenNthCalledWith(2, "ms-1", "it-cpu", {
      metric_query_id: "mq-it-cpu",
      show_in_inspector: true,
      show_in_list: true,
      show_in_hover: true,
      list_render: "value",
      sort_order: 1,
      label_override: "CPU load",
      unit_override: "%",
    });

    await waitFor(() => expect(rowLabels(list)).toEqual(["mem metric", "CPU load", "Disk free"]));
    expect(rowOrders(list)).toEqual(["0", "1", "2"]);
    expect(items.map((row) => row.sort_order)).toEqual([1, 0, 2]);
  });

  it("reorders correctly when seeded rows share a sort_order", async () => {
    items = items.map((row) => ({ ...row, sort_order: 0 }));
    api.listMetricSets.mockImplementation(() => Promise.resolve({ items: [metricSet()], total: 1 }));
    renderEditor();
    const list = await renderedList();
    expect(rowLabels(list)).toEqual(["CPU load", "mem metric", "Disk free"]);

    fireEvent.click(within(rowAt(list, 0)).getByRole("button", { name: "Move metric down" }));

    await waitFor(() => expect(rowLabels(list)).toEqual(["mem metric", "CPU load", "Disk free"]));
    expect(new Set(items.map((row) => row.sort_order)).size).toBe(3);
  });

  it("disables the move controls at the first and last position and writes nothing", async () => {
    renderEditor();
    const list = await renderedList();
    const first = rowAt(list, 0);
    const last = rowAt(list, 2);

    expect(within(first).getByRole("button", { name: "Move metric up" })).toBeDisabled();
    expect(within(first).getByRole("button", { name: "Move metric down" })).toBeEnabled();
    expect(within(last).getByRole("button", { name: "Move metric up" })).toBeEnabled();
    expect(within(last).getByRole("button", { name: "Move metric down" })).toBeDisabled();

    fireEvent.click(within(first).getByRole("button", { name: "Move metric up" }));
    fireEvent.click(within(last).getByRole("button", { name: "Move metric down" }));

    expect(api.updateMetricSetItem).not.toHaveBeenCalled();
    expect(rowLabels(list)).toEqual(["CPU load", "mem metric", "Disk free"]);
  });

  it("activates the move control as a native button from the keyboard", async () => {
    renderEditor();
    const list = await renderedList();
    const first = rowAt(list, 0);
    const button = within(first).getByRole("button", { name: "Move metric down" });

    // A native button is reachable by Tab and is activated by Enter/Space; it
    // must not become an implicit submit of the surrounding editor.
    expect(button.tagName).toBe("BUTTON");
    expect(button).toHaveAttribute("type", "button");
    expect(button).not.toHaveAttribute("title");
    button.focus();
    expect(document.activeElement).toBe(button);
    expect(await screen.findByRole("tooltip")).toHaveTextContent("Move metric down");

    fireEvent.click(button); // what the browser dispatches for Enter/Space on a native button
    await waitFor(() => expect(api.updateMetricSetItem).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(rowLabels(list)).toEqual(["mem metric", "CPU load", "Disk free"]));
  });

  it("keeps every control locked through sequential writes and unlocks only after refresh", async () => {
    const releases: Array<() => void> = [];
    api.updateMetricSetItem.mockImplementation(
      (_setId: string, itemId: string, body: MetricSetItemRequest) =>
        new Promise<MetricSetItemEntry>((resolve) => {
          releases.push(() => {
            const saved = { ...items.find((row) => row.id === itemId)!, ...body } as MetricSetItemEntry;
            items = items.map((row) => (row.id === itemId ? saved : row));
            resolve(saved);
          });
        }),
    );
    renderEditor();
    const list = await renderedList();
    const second = rowAt(list, 1);

    // Moving the second row up changes both adjacent persisted positions. Only
    // the first write is in flight until it settles; the second starts after.
    fireEvent.click(within(second).getByRole("button", { name: "Move metric up" }));
    await waitFor(() => expect(releases).toHaveLength(1));
    for (const row of within(list).getAllByRole("listitem")) {
      expect(within(row).getByRole("button", { name: "Move metric up" })).toBeDisabled();
      expect(within(row).getByRole("button", { name: "Move metric down" })).toBeDisabled();
    }
    fireEvent.click(within(second).getByRole("button", { name: "Move metric up" }));
    expect(api.updateMetricSetItem).toHaveBeenCalledTimes(1);

    await act(async () => { releases[0]!(); await Promise.resolve(); });
    await waitFor(() => expect(releases).toHaveLength(2));
    for (const row of within(list).getAllByRole("listitem")) {
      expect(within(row).getByRole("button", { name: "Move metric up" })).toBeDisabled();
    }
    await act(async () => { releases[1]!(); await Promise.resolve(); });
    await waitFor(() => expect(rowLabels(list)).toEqual(["mem metric", "CPU load", "Disk free"]));
    await waitFor(() => expect(within(rowAt(list, 0)).getByRole("button", { name: "Move metric down" })).toBeEnabled());
  });

  it("stops sequential writes on a real partial failure, refreshes and reports", async () => {
    api.updateMetricSetItem.mockRejectedValueOnce(new Error("write failed"));
    renderEditor();
    const list = await renderedList();
    const second = rowAt(list, 1);

    fireEvent.click(within(second).getByRole("button", { name: "Move metric up" }));

    await waitFor(() => expect(api.updateMetricSetItem).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(within(rowAt(list, 0)).getByRole("button", { name: "Move metric down" })).toBeEnabled());
    expect(rowLabels(list)).toEqual(["CPU load", "mem metric", "Disk free"]);
  });
});
