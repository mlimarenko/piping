import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import "@/shared/i18n";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { AllPermissions } from "@/test/permissions";
import MetricQueryEditor from "./MetricQueryEditor";
import type * as ApiModule from "./api";
import type { QuerySourceItem, MetricQueryItem, MetricQueryTestResponse } from "./api";

const apiMocks = vi.hoisted(() => ({
  createMetricQuery: vi.fn(),
  updateMetricQuery: vi.fn(),
  listMetricQueries: vi.fn(),
  listQuerySources: vi.fn(),
  testMetricQuery: vi.fn(),
  listZabbixMetricItems: vi.fn(),
}));

vi.mock("@/features/observability/api", async () => {
  const actual = await vi.importActual<typeof ApiModule>("@/features/observability/api");
  return {
    ...actual,
    createMetricQuery: apiMocks.createMetricQuery,
    updateMetricQuery: apiMocks.updateMetricQuery,
    listMetricQueries: apiMocks.listMetricQueries,
    listQuerySources: apiMocks.listQuerySources,
    testMetricQuery: apiMocks.testMetricQuery,
    listZabbixMetricItems: apiMocks.listZabbixMetricItems,
  };
});

const searchConnectionTargetsMock = vi.hoisted(() => vi.fn());
vi.mock("@/features/connections/api", () => ({
  searchConnectionTargets: searchConnectionTargetsMock,
}));

const notifyMock = vi.hoisted(() => vi.fn());
vi.mock("@/shared/lib/notifications", () => ({
  notify: notifyMock,
}));

function makeSource(): QuerySourceItem {
  return {
    id: "src-1",
    slug: "vm",
    name: "VictoriaMetrics",
    query_url: "http://victoriametrics:8428/api/v1/query",
    credential_ref: null,
    timeout_ms: 5000,
    source_type: "prometheus",
    enabled: true,
    options: {},
    created_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-01T00:00:00Z",
  };
}

function makeMetric(): MetricQueryItem {
  return {
    id: "metric-1", name: "Availability", slug: "availability", query: "up",
    query_type: "promql", source_type: "prometheus", value_type: "auto", widget_type: "stat",
    default_show_in_inspector: true, default_show_in_list: true, enabled: true,
    sort_order: 0, options: {}, created_at: "2026-01-01T00:00:00Z", updated_at: "2026-01-01T00:00:00Z",
  };
}

function renderPage(path = "/observability/metrics/new") {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return {
    client,
    ...render(
      <QueryClientProvider client={client}>
        <AllPermissions>
          <MemoryRouter initialEntries={[path]}>
            <Routes>
              <Route path="/observability" element={<h1>Metric query collection</h1>} />
              <Route path="/observability/metrics/new" element={<MetricQueryEditor />} />
              <Route path="/observability/metrics/:id/edit" element={<MetricQueryEditor />} />
            </Routes>
          </MemoryRouter>
        </AllPermissions>
      </QueryClientProvider>,
    ),
  };
}

describe("Metric query editor test button", () => {
  beforeEach(() => {
    apiMocks.createMetricQuery.mockReset();
    apiMocks.updateMetricQuery.mockReset();
    apiMocks.listMetricQueries.mockReset();
    apiMocks.listQuerySources.mockReset();
    apiMocks.testMetricQuery.mockReset();
    apiMocks.listZabbixMetricItems.mockReset().mockResolvedValue({ items: [], has_more: false });
    searchConnectionTargetsMock.mockReset();
    notifyMock.mockReset();

    apiMocks.listMetricQueries.mockResolvedValue({ items: [], total: 0 });
    apiMocks.listQuerySources.mockResolvedValue({
      items: [makeSource()],
      total: 1,
    });
    searchConnectionTargetsMock.mockResolvedValue([
      { id: "target-1", name: "host-a" },
    ]);
  });

  function expectFormOwner() {
    const owner = screen.getByTestId("entity-editor-page");
    expect(document.querySelectorAll('[data-slot="page-layout"], [data-slot="entity-editor-page"]')).toHaveLength(1);
    expect(owner).toBeInTheDocument();
    expect(screen.getAllByRole("heading", { level: 1 })).toHaveLength(1);
  }

  it.each(["new", "edit"] as const)("uses the form owner for a loaded %s query without changing its draft", async mode => {
    apiMocks.listMetricQueries.mockResolvedValue({ items: mode === "edit" ? [makeMetric()] : [], total: mode === "edit" ? 1 : 0 });
    renderPage(mode === "edit" ? "/observability/metrics/metric-1/edit" : "/observability/metrics/new");
    const query = await screen.findByPlaceholderText(/up\{/);
    expectFormOwner();
    expect(query).toHaveValue(mode === "edit" ? "up" : "");
    expect(screen.getByRole("button", { name: mode === "edit" ? /^save$/i : /^create$/i })).toBeInTheDocument();
    expect(apiMocks.createMetricQuery).not.toHaveBeenCalled();
    expect(apiMocks.updateMetricQuery).not.toHaveBeenCalled();
  });

  it.each(["pending", "error", "missing"] as const)("keeps one form owner and safe exit while the query is %s", async state => {
    if (state === "pending") apiMocks.listMetricQueries.mockReturnValue(new Promise(() => {}));
    if (state === "error") apiMocks.listMetricQueries.mockRejectedValue(new Error("Unavailable"));
    renderPage("/observability/metrics/metric-1/edit");
    if (state === "pending") expect(await screen.findByRole("status")).toHaveTextContent(/loading/i);
    else await waitFor(() => expect(screen.queryByText(/loading/i)).not.toBeInTheDocument());
    expectFormOwner();
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^(save|create)$/i })).not.toBeInTheDocument();
    if (state === "error") expect(screen.getByRole("button", { name: /^retry$/i })).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /^back$/i }));
    expect(await screen.findByRole("heading", { name: "Metric query collection" })).toBeInTheDocument();
    expect(apiMocks.createMetricQuery).not.toHaveBeenCalled();
    expect(apiMocks.updateMetricQuery).not.toHaveBeenCalled();
  });

  it("runs a live test against the first available source and target", async () => {
    const response: MetricQueryTestResponse = {
      executed_query: 'up{piping_host_name="host-a"}',
      value: { status: "success", data: { resultType: "vector", result: [{ metric: {}, value: [1, "1"] }] } },
      source_resolved: true,
    };
    apiMocks.testMetricQuery.mockResolvedValue(response);

    renderPage();
    await waitFor(() => {
      expect(apiMocks.listQuerySources).toHaveBeenCalled();
    });

    const textarea = await screen.findByPlaceholderText(/up\{/);
    expect(textarea).toHaveAccessibleDescription(/Use \$host as the connection target placeholder/);
    expect(screen.getByRole("textbox", { name: /^Unit$/i })).toHaveAccessibleDescription(/Used only for display formatting/);
    textarea.focus();
    fireEvent.change(textarea, { target: { value: "up" } });
    expect(textarea).toHaveFocus();

    const testButton = await screen.findByRole("button", { name: /^test$/i });
    await waitFor(() => {
      expect(testButton).not.toBeDisabled();
    });
    fireEvent.click(testButton);

    await waitFor(() => {
      expect(apiMocks.testMetricQuery).toHaveBeenCalled();
    });
    const call = apiMocks.testMetricQuery.mock.calls[0];
    if (!call) throw new Error("testMetricQuery not called");
    const body = call[0] as {
      query: string;
      query_url: string;
      source_type: string;
      target_id: string | null;
    };
    expect(body.query).toBe("up");
    expect(body.query_url).toBe("http://victoriametrics:8428/api/v1/query");
    expect(body.source_type).toBe("prometheus");
    // No target picked → first searchConnectionTargets result is used.
    expect(body.target_id).toBe("target-1");

    expect(await screen.findByText(/^test result$/i)).toBeInTheDocument();
    const preview = screen.getByRole("region", { name: "Preview" });
    expect(within(preview).getByRole("combobox", { name: "Preview data" })).toHaveTextContent("Query result");
    expect(within(preview).getAllByText("1")).toHaveLength(2);
    const expression = screen.getByText(/up\{piping_host_name="host-a"\}/);
    expect(expression.closest("details")).not.toHaveAttribute("open");
  });

  it("previews changed thresholds and saves only a valid gauge range", async () => {
    const item: MetricQueryItem = {
      ...makeMetric(),
      value_type: "percent",
      widget_type: "gauge",
      options: { display: { range: { min: 0, max: 150 }, status: { mode: "numeric", warning: 70, critical: 90 } } },
    };
    apiMocks.listMetricQueries.mockResolvedValue({ items: [item], total: 1 });
    apiMocks.updateMetricQuery.mockResolvedValue(item);
    renderPage("/observability/metrics/metric-1/edit");
    const sample = await screen.findByRole("textbox", { name: "Sample value" });
    const preview = screen.getByRole("region", { name: "Preview" });
    fireEvent.change(sample, { target: { value: "92" } });
    expect(within(preview).getAllByText("Critical")).toHaveLength(2);
    const max = screen.getByRole("spinbutton", { name: "Scale maximum" });
    const save = screen.getByRole("button", { name: /^save$/i });
    fireEvent.change(max, { target: { value: "0" } });
    expect(max).toHaveAccessibleDescription("Enter a maximum greater than the minimum.");
    expect(save).toBeDisabled();
    expect(apiMocks.updateMetricQuery).not.toHaveBeenCalled();
    fireEvent.change(max, { target: { value: "200" } });
    fireEvent.click(save);
    await waitFor(() => expect(apiMocks.updateMetricQuery).toHaveBeenCalledWith(item.id, expect.objectContaining({
      options: { display: { range: { min: 0, max: 200 }, status: expect.objectContaining({ warning: 70, critical: 90 }) } },
    })));
  });

  it("preserves the existing Auto rule after a change to another field", async () => {
    const item: MetricQueryItem = {
      ...makeMetric(),
      value_type: "percent",
      options: { display: { status: { mode: "auto", warning: 65, critical: 75 } } },
    };
    apiMocks.listMetricQueries.mockResolvedValue({ items: [item], total: 1 });
    apiMocks.updateMetricQuery.mockResolvedValue(item);
    renderPage("/observability/metrics/metric-1/edit");
    const sample = await screen.findByRole("textbox", { name: "Sample value" });
    fireEvent.change(sample, { target: { value: "76" } });
    const preview = screen.getByRole("region", { name: "Preview" });
    expect(within(preview).getAllByText("Critical")).toHaveLength(2);
    fireEvent.change(screen.getByRole("textbox", { name: "Category" }), { target: { value: "Network" } });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => expect(apiMocks.updateMetricQuery).toHaveBeenCalledWith(item.id, expect.objectContaining({
      options: item.options,
      category: "Network",
    })));
  });

  it.each([
    { widget: "gauge", display: { range: { max: 200 } }, field: "Scale maximum", value: 200, fallback: "100" },
    { widget: "sparkline", display: { sparkline: { points: 8 } }, field: "Sparkline points", value: 8, fallback: "24" },
  ])("uses the $widget default again after clearing its only display setting and reopening", async ({ widget, display, field, value, fallback }) => {
    let saved: MetricQueryItem = {
      ...makeMetric(), value_type: "percent", widget_type: widget, options: { display },
    };
    apiMocks.listMetricQueries.mockImplementation(() => Promise.resolve({ items: [saved], total: 1 }));
    apiMocks.updateMetricQuery.mockImplementation((_id, body) => {
      saved = { ...saved, options: body.options };
      return Promise.resolve(saved);
    });
    const path = "/observability/metrics/metric-1/edit";
    const { unmount } = renderPage(path);
    const control = await screen.findByRole("spinbutton", { name: field });
    expect(control).toHaveValue(value);
    fireEvent.change(control, { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => expect(apiMocks.updateMetricQuery).toHaveBeenCalledOnce());
    unmount();

    renderPage(path);
    const reopened = await screen.findByRole("spinbutton", { name: field });
    expect(reopened).toHaveValue(null);
    expect(reopened).toHaveAttribute("placeholder", fallback);
  });

  it("keeps a backend-accepted point count on an unrelated edit and rejects a newly invalid one", async () => {
    let saved: MetricQueryItem = {
      ...makeMetric(),
      value_type: "percent",
      widget_type: "sparkline",
      // Above the editor's own 2..60 writer bound, accepted by the backend.
      options: { display: { sparkline: { points: 120 } } },
    };
    apiMocks.listMetricQueries.mockImplementation(() => Promise.resolve({ items: [saved], total: 1 }));
    apiMocks.updateMetricQuery.mockImplementation((_id, body) => {
      saved = { ...saved, options: body.options };
      return Promise.resolve(saved);
    });
    renderPage("/observability/metrics/metric-1/edit");

    const points = await screen.findByRole("spinbutton", { name: "Sparkline points" });
    const save = screen.getByRole("button", { name: /^save$/i });
    expect(points).toHaveValue(120);
    expect(save).toBeEnabled();

    // A new point count outside 2..60 must still block save.
    fireEvent.change(points, { target: { value: "90" } });
    expect(points).toHaveAccessibleDescription("Enter a whole number from 2 to 60.");
    expect(save).toBeDisabled();
    fireEvent.click(save);
    expect(apiMocks.updateMetricQuery).not.toHaveBeenCalled();

    // Restoring the stored value clears the block: it is no longer an edit.
    fireEvent.change(points, { target: { value: "120" } });
    expect(save).toBeEnabled();

    fireEvent.change(screen.getByRole("textbox", { name: /^Label$/ }), { target: { value: "Renamed" } });
    fireEvent.click(save);
    await waitFor(() => expect(apiMocks.updateMetricQuery).toHaveBeenCalledOnce());
    const body = apiMocks.updateMetricQuery.mock.calls[0]?.[1];
    expect(body.label).toBe("Renamed");
    expect(body.options).toEqual({ display: { sparkline: { points: 120 } } });
  });

  it("keeps an existing gauge range on an unrelated edit", async () => {
    const item: MetricQueryItem = {
      ...makeMetric(),
      value_type: "percent",
      widget_type: "gauge",
      // Backend-accepted but not producible here: maximum below minimum.
      options: { display: { range: { min: 100, max: 50 } } },
    };
    apiMocks.listMetricQueries.mockResolvedValue({ items: [item], total: 1 });
    apiMocks.updateMetricQuery.mockResolvedValue(item);
    renderPage("/observability/metrics/metric-1/edit");

    const min = await screen.findByRole("spinbutton", { name: "Scale minimum" });
    const save = screen.getByRole("button", { name: /^save$/i });
    expect(min).toHaveValue(100);
    expect(save).toBeEnabled();

    fireEvent.change(screen.getByRole("textbox", { name: /^Label$/ }), { target: { value: "Renamed" } });
    fireEvent.click(save);
    await waitFor(() => expect(apiMocks.updateMetricQuery).toHaveBeenCalledOnce());
    expect(apiMocks.updateMetricQuery.mock.calls[0]?.[1].options)
      .toEqual({ display: { range: { min: 100, max: 50 } } });
  });

  it("requires an explicit maximum when a bounded gauge changes from percent to number", async () => {
    const item: MetricQueryItem = {
      ...makeMetric(),
      value_type: "percent",
      unit: null,
      widget_type: "gauge",
      options: { display: { range: { min: 50 } } },
    };
    apiMocks.listMetricQueries.mockResolvedValue({ items: [item], total: 1 });
    apiMocks.updateMetricQuery.mockResolvedValue(item);
    renderPage("/observability/metrics/metric-1/edit");

    const valueType = await screen.findByRole("combobox", { name: /^Value type$/i });
    const max = screen.getByRole("spinbutton", { name: "Scale maximum" });
    const save = screen.getByRole("button", { name: /^save$/i });
    expect(save).toBeEnabled();

    fireEvent.keyDown(valueType, { key: "ArrowDown" });
    fireEvent.click(await screen.findByRole("option", { name: /^Number$/ }));
    expect(save).toBeDisabled();
    fireEvent.click(save);
    expect(apiMocks.updateMetricQuery).not.toHaveBeenCalled();

    fireEvent.change(max, { target: { value: "200" } });
    expect(save).toBeEnabled();
    fireEvent.click(save);
    await waitFor(() => expect(apiMocks.updateMetricQuery).toHaveBeenCalledOnce());
    expect(apiMocks.updateMetricQuery.mock.calls[0]?.[1].options)
      .toEqual({ display: { range: { min: 50, max: 200 } } });
  });

  it("blocks losing the fully implicit percent track and accepts an explicit max", async () => {
    const item: MetricQueryItem = {
      ...makeMetric(),
      value_type: "auto",
      unit: "%",
      widget_type: "gauge",
    };
    apiMocks.listMetricQueries.mockResolvedValue({ items: [item], total: 1 });
    apiMocks.updateMetricQuery.mockResolvedValue(item);
    renderPage("/observability/metrics/metric-1/edit");

    const unit = await screen.findByRole("textbox", { name: /^Unit$/i });
    const save = screen.getByRole("button", { name: /^save$/i });
    expect(save).toBeEnabled();

    fireEvent.change(unit, { target: { value: "ms" } });
    expect(save).toBeDisabled();
    fireEvent.click(save);
    expect(apiMocks.updateMetricQuery).not.toHaveBeenCalled();

    fireEvent.change(screen.getByRole("spinbutton", { name: "Scale maximum" }), { target: { value: "200" } });
    expect(save).toBeEnabled();
    fireEvent.click(save);
    await waitFor(() => expect(apiMocks.updateMetricQuery).toHaveBeenCalledOnce());
    expect(apiMocks.updateMetricQuery.mock.calls[0]?.[1].options)
      .toEqual({ display: { range: { max: 200 } } });
  });

  it("explains an upstream failure without exposing raw backend details or losing the draft", async () => {
    const errorResp: MetricQueryTestResponse = {
      executed_query: "up",
      value: null,
      error: "connection refused",
      source_resolved: true,
    };
    apiMocks.testMetricQuery.mockResolvedValue(errorResp);

    renderPage();
    await waitFor(() => {
      expect(apiMocks.listQuerySources).toHaveBeenCalled();
    });

    const textarea = await screen.findByPlaceholderText(/up\{/);
    fireEvent.change(textarea, { target: { value: "up" } });

    const testButton = await screen.findByRole("button", { name: /^test$/i });
    fireEvent.click(testButton);

    expect(await screen.findByText("The metric could not be read.")).toBeInTheDocument();
    expect(screen.queryByText("connection refused")).not.toBeInTheDocument();
    // Form fields persist after error.
    expect((textarea as HTMLTextAreaElement).value).toBe("up");
  });

  it("disables the test button when no query source is configured", async () => {
    apiMocks.listQuerySources.mockResolvedValueOnce({ items: [], total: 0 });
    renderPage();
    await waitFor(() => {
      expect(apiMocks.listQuerySources).toHaveBeenCalled();
    });

    const textarea = await screen.findByPlaceholderText(/up\{/);
    fireEvent.change(textarea, { target: { value: "up" } });

    const testButton = await screen.findByRole("button", { name: /^test$/i });
    expect(testButton).toBeDisabled();
  });

  it("does not show a deferred preview after its query has changed", async () => {
    let resolve!: (value: MetricQueryTestResponse) => void;
    const pending = new Promise<MetricQueryTestResponse>((done) => { resolve = done; });
    apiMocks.testMetricQuery.mockReturnValue(pending);
    renderPage();
    const textarea = await screen.findByPlaceholderText(/up\{/);
    fireEvent.change(textarea, { target: { value: "old_query" } });
    const button = screen.getByRole("button", { name: /^test$/i });
    await waitFor(() => expect(button).not.toBeDisabled());
    fireEvent.click(button);
    await waitFor(() => expect(apiMocks.testMetricQuery).toHaveBeenCalledOnce());
    fireEvent.change(textarea, { target: { value: "new_query" } });
    await act(async () => {
      resolve({ executed_query: "old_query", value: null, error: "old preview error", source_resolved: true });
      await pending;
    });
    await waitFor(() => expect(button).not.toBeDisabled());
    expect(screen.queryByText("old preview error")).not.toBeInTheDocument();
    expect(screen.queryByText("The metric could not be read.")).not.toBeInTheDocument();
    expect(screen.queryByText("old_query", { exact: true })).not.toBeInTheDocument();
    expect(textarea).toHaveValue("new_query");
  });

  function configureZabbix(queryType = "zabbix_item_key") {
    const source = { ...makeSource(), source_type: "zabbix", name: "Zabbix", query_url: "https://zabbix.example/api_jsonrpc.php" };
    apiMocks.listQuerySources.mockResolvedValue({ items: [source], total: 1 });
    const metric = { ...makeMetric(), source_type: "zabbix", query_type: queryType, query: "cpu.metric", value_type: "number" };
    apiMocks.listMetricQueries.mockResolvedValue({ items: [metric], total: 1 });
    apiMocks.testMetricQuery.mockResolvedValue({ executed_query: "cpu.metric", value: { provider: "zabbix", value: "42" }, source_resolved: true });
    return source;
  }

  it.each(["zabbix_item_key", "zabbix_item_name", "zabbix_itemid"])(
    "tests the configured Zabbix selector %s and value interpretation",
    async (queryType) => {
      const source = configureZabbix(queryType);
      renderPage("/observability/metrics/metric-1/edit");
      const button = await screen.findByRole("button", { name: /^Test$/i });
      await waitFor(() => expect(button).toBeEnabled());
      fireEvent.click(button);
      await waitFor(() => expect(apiMocks.testMetricQuery).toHaveBeenCalledWith(expect.objectContaining({
        query: "cpu.metric", query_type: queryType, value_type: "number",
        source_type: "zabbix", query_source_id: source.id,
        query_url: source.query_url, target_id: "target-1",
      }), expect.anything()));
      expect(await screen.findByText(/Source: Zabbix/)).toBeInTheDocument();
    },
  );

  it("requires an available target for Zabbix without sending an unscoped request", async () => {
    configureZabbix();
    searchConnectionTargetsMock.mockResolvedValue([]);
    renderPage("/observability/metrics/metric-1/edit");
    const button = await screen.findByRole("button", { name: /^Test$/i });
    expect(button).toBeDisabled();
    expect(screen.getByText(/requires at least one connection target/i)).toBeInTheDocument();
    fireEvent.click(button);
    expect(apiMocks.testMetricQuery).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: /^Find$/i })).toBeDisabled();
    expect(apiMocks.listZabbixMetricItems).not.toHaveBeenCalled();
  });

  it("changes the exact source identity and invalidates its previous preview", async () => {
    const source = configureZabbix();
    const other = { ...source, id: "source-2", name: "Second Zabbix" };
    apiMocks.listQuerySources.mockResolvedValue({ items: [source, other], total: 2 });
    apiMocks.testMetricQuery.mockResolvedValue({ executed_query: "first-source-preview", value: null, source_resolved: true });
    renderPage("/observability/metrics/metric-1/edit");
    const button = await screen.findByRole("button", { name: /^Test$/i });
    await waitFor(() => expect(button).toBeEnabled());
    fireEvent.click(button);
    expect(await screen.findByText("first-source-preview")).toBeInTheDocument();
    fireEvent.keyDown(screen.getByRole("combobox", { name: /^Test source$/i }), { key: "ArrowDown" });
    fireEvent.click(await screen.findByRole("option", { name: "Second Zabbix" }));
    expect(screen.queryByText("first-source-preview")).not.toBeInTheDocument();
    fireEvent.click(button);
    await waitFor(() => expect(apiMocks.testMetricQuery.mock.calls.at(-1)?.[0]).toMatchObject({
      query_source_id: other.id, query_url: other.query_url,
    }));
  });

  it("makes manual preview available after clearing a successful live test", async () => {
    configureZabbix();
    renderPage("/observability/metrics/metric-1/edit");
    const button = await screen.findByRole("button", { name: /^Test$/i });
    await waitFor(() => expect(button).toBeEnabled());
    expect(screen.getByRole("textbox", { name: /^Sample value$/i })).toBeInTheDocument();
    fireEvent.click(button);
    const clear = await screen.findByRole("button", { name: /^Clear test result$/i });
    expect(screen.queryByRole("textbox", { name: /^Sample value$/i })).not.toBeInTheDocument();
    fireEvent.click(clear);
    expect(screen.getByRole("textbox", { name: /^Sample value$/i })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^Clear test result$/i })).not.toBeInTheDocument();
    expect(screen.getByPlaceholderText("system.cpu.load[percpu,avg1]")).toHaveValue("cpu.metric");
    expect(screen.getByRole("button", { name: /^Test$/i })).toBeEnabled();
  });

  it("selects an item from the scoped Zabbix catalog and tests its reusable key", async () => {
    const source = configureZabbix("zabbix_itemid");
    apiMocks.listZabbixMetricItems.mockResolvedValue({
      items: [
        { itemid: "12345", name: "CPU utilization", key: "system.cpu.util", units: "%", value_type: "0" },
        { itemid: "12346", name: "Binary sample", key: "binary.sample", units: "", value_type: "5" },
      ],
      has_more: true,
    });
    renderPage("/observability/metrics/metric-1/edit");
    const search = await screen.findByRole("textbox", { name: /Find a Zabbix item/i });
    expect(apiMocks.listZabbixMetricItems).not.toHaveBeenCalled();
    await waitFor(() => expect(screen.getByRole("button", { name: /^Find$/i })).toBeEnabled());
    fireEvent.change(search, { target: { value: " CPU " } });
    fireEvent.click(screen.getByRole("button", { name: /^Find$/i }));
    await waitFor(() => expect(apiMocks.listZabbixMetricItems).toHaveBeenCalledWith({
      query_source_id: source.id, query_url: source.query_url, target_id: "target-1", search: "CPU",
    }));
    const picker = await screen.findByRole("combobox", { name: /^Zabbix item$/i });
    expect(screen.getByText(/first 100 results/i)).toBeInTheDocument();
    fireEvent.keyDown(picker, { key: "ArrowDown" });
    expect(await screen.findByRole("option", { name: /Binary sample.*unsupported value type/i }))
      .toHaveAttribute("aria-disabled", "true");
    fireEvent.click(await screen.findByRole("option", { name: "CPU utilization (system.cpu.util)" }));
    expect(screen.getByPlaceholderText("system.cpu.load[percpu,avg1]")).toHaveValue("system.cpu.util");
    fireEvent.click(screen.getByRole("button", { name: /^Test$/i }));
    await waitFor(() => expect(apiMocks.testMetricQuery.mock.calls[0]?.[0]).toMatchObject({
      query: "system.cpu.util", query_type: "zabbix_item_key", query_source_id: source.id,
      value_type: "percent",
    }));
  });

  it("does not retain another source's catalog or show its raw failure", async () => {
    const source = configureZabbix();
    const other = { ...source, id: "source-2", name: "Second Zabbix" };
    apiMocks.listQuerySources.mockResolvedValue({ items: [source, other], total: 2 });
    apiMocks.listZabbixMetricItems
      .mockResolvedValueOnce({ items: [{ itemid: "12345", name: "First item", key: "first.item", units: "", value_type: "0" }], has_more: false })
      .mockRejectedValue(new Error("raw internal failure"));
    renderPage("/observability/metrics/metric-1/edit");
    const browse = await screen.findByRole("button", { name: /^Find$/i });
    await waitFor(() => expect(browse).toBeEnabled());
    fireEvent.click(browse);
    expect(await screen.findByRole("combobox", { name: /^Zabbix item$/i })).toBeInTheDocument();
    fireEvent.keyDown(screen.getByRole("combobox", { name: /^Test source$/i }), { key: "ArrowDown" });
    fireEvent.click(await screen.findByRole("option", { name: "Second Zabbix" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(/Could not load items/i);
    expect(screen.queryByRole("combobox", { name: /^Zabbix item$/i })).not.toBeInTheDocument();
    expect(screen.queryByText("raw internal failure")).not.toBeInTheDocument();
    expect(apiMocks.listZabbixMetricItems.mock.calls.at(-1)?.[0]).toMatchObject({ query_source_id: other.id });
  });
});
