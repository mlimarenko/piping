import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import "@/shared/i18n";
import { describe, expect, it, vi } from "vitest";

import type * as ApiModule from "./api";
import type {
  HostLabelEntry,
  HostLabelMetric,
  HostMetricSelection,
  MonitoringMetricDescriptor,
} from "./api";

const apiMock = vi.hoisted(() => ({
  getHostMetricSelections: vi.fn(),
  getMetricHistory: vi.fn(),
}));

vi.mock("@/features/observability/api", async () => {
  const actual = await vi.importActual<typeof ApiModule>("@/features/observability/api");
  return {
    ...actual,
    getHostMetricSelections: apiMock.getHostMetricSelections,
    getMetricHistory: apiMock.getMetricHistory,
  };
});

import { HostMonitoringCluster } from "./HostMonitoringCluster";
import { useHostMetricSelections } from "./useHostMetricSelections";
import {
  MonitoringDisplayPolicyContext,
  type MonitoringDisplayPolicy,
} from "./monitoringDisplayPolicy";
import { PermissionsContext } from "@/shared/auth/permissionsContext";

const HOST_ID = "11111111-1111-1111-1111-111111111111";
const NO_DATA = /: no data$/;

function promValue(raw: string): unknown {
  return {
    status: "success",
    data: { resultType: "vector", result: [{ metric: {}, value: [1700000000, raw] }] },
  };
}

function descriptor(over: Partial<MonitoringMetricDescriptor> = {}): MonitoringMetricDescriptor {
  return {
    name: "Load",
    label: "Load",
    query: "node_load1",
    query_type: "promql",
    source_type: "prometheus",
    unit: null,
    value_type: null,
    widget_type: "stat",
    options: {},
    list_render: "value",
    show_in_list: true,
    category: null,
    semantic: null,
    ...over,
  };
}

function named(index: number, over: Partial<MonitoringMetricDescriptor> = {}): MonitoringMetricDescriptor {
  return descriptor({ name: `M${index}`, label: `M${index}`, query: `q${index}`, ...over });
}

function selection(
  metrics: MonitoringMetricDescriptor[],
  over: Partial<HostMetricSelection> = {},
): HostMetricSelection {
  return {
    host_id: HOST_ID,
    configured: true,
    metrics,
    resolved_source_types: Array.from(
      new Set(metrics.map((metric) => metric.source_type ?? "prometheus")),
    ),
    ...over,
  };
}

function labelMetric(over: Partial<HostLabelMetric> = {}): HostLabelMetric {
  return {
    query: "node_load1",
    value: promValue("0.5"),
    label: "Load",
    unit: null,
    value_type: null,
    widget_type: "stat",
    list_render: "value",
    options: {},
    ...over,
  };
}

function entry(metrics: HostLabelMetric[], over: Partial<HostLabelEntry> = {}): HostLabelEntry {
  return {
    host_id: HOST_ID,
    stale: false,
    metrics,
    alerts: [],
    alerts_stale: false,
    alerts_updated_at: null,
    ...over,
  };
}

function queryClient(): QueryClient {
  return new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: 0 } } });
}

function renderCluster(
  props: {
    selection: HostMetricSelection | undefined;
    entry: HostLabelEntry | undefined;
    variant?: "table" | "tree" | "card";
  },
  policy?: MonitoringDisplayPolicy,
) {
  const cluster = (
    <QueryClientProvider client={queryClient()}>
      <HostMonitoringCluster variant={props.variant ?? "table"} selection={props.selection} entry={props.entry} />
    </QueryClientProvider>
  );
  return render(
    policy
      ? <MonitoringDisplayPolicyContext.Provider value={policy}>{cluster}</MonitoringDisplayPolicyContext.Provider>
      : cluster,
  );
}

function rect(left: number, top: number, width: number, height: number): DOMRect {
  return {
    x: left,
    y: top,
    left,
    top,
    width,
    height,
    right: left + width,
    bottom: top + height,
    toJSON: () => ({}),
  };
}

function mockRect(element: Element, value: DOMRect) {
  Object.defineProperty(element, "getBoundingClientRect", {
    configurable: true,
    value: () => value,
  });
}

describe("HostMonitoringCluster", () => {
  it("keeps list-only ping out of the metric profile", () => {
    const load = descriptor({});
    const ping = descriptor({
      name: "Ping",
      label: "Ping",
      query: "ping_loss_ratio[120s]",
      metric_query_id: undefined,
      semantic: "availability",
      options: { native_ping_max_age_seconds: 120, native_ping_source_key: "ping-source" },
    });
    renderCluster({
      selection: selection([load, ping]),
      entry: entry([labelMetric(), labelMetric({ ...ping, value: true })]),
    });
    expect(screen.getByLabelText("Load: 0.5")).toBeInTheDocument();
    expect(screen.queryByLabelText(/^Ping/)).not.toBeInTheDocument();
  });

  it.each(["tree", "table", "card"] as const)("shows only the projected summary in %s and hides empty summaries", (variant) => {
    const selected = descriptor({ metric_query_id: "selected" });
    const policy: MonitoringDisplayPolicy = {
      presentation: "profile", showNoData: true,
      summaryMetrics: [{ metric_query_id: "selected", label: "CPU" }, { metric_query_id: "other", label: "Other" }],
    };
    const cached = entry([
      labelMetric({ metric_query_id: "selected", value: promValue("0") }),
      labelMetric({ metric_query_id: "other", value: promValue("12") }),
    ], { alerts: [{ name: "Alert", severity: "critical" }] });
    const view = renderCluster({ selection: selection([selected]), entry: cached, variant }, policy);
    expect(screen.getByLabelText("CPU: 0")).toBeInTheDocument();
    expect(screen.queryByText("Other")).not.toBeInTheDocument();
    expect(screen.queryByLabelText("1 alert")).not.toBeInTheDocument();
    view.unmount();
    const empty = renderCluster({ selection: selection([selected]), entry: cached, variant }, { ...policy, summaryMetrics: [] });
    expect(empty.container).toBeEmptyDOMElement();
  });
  it("renders nothing for an unconfigured or idle target", () => {
    const { container } = renderCluster({ selection: undefined, entry: undefined });
    expect(container).toBeEmptyDOMElement();
    expect(screen.queryByText(/unknown/i)).not.toBeInTheDocument();
    expect(screen.queryByText("—")).not.toBeInTheDocument();
  });

  it("renders nothing when the target has no resolved list metric, even with stale alert data", () => {
    const configured = selection([descriptor({ source_type: "zabbix" })], {
      resolved_source_types: ["prometheus"],
    });
    const { container } = renderCluster({
      selection: configured,
      entry: entry([], { alerts_stale: true }),
    });
    expect(container).toBeEmptyDOMElement();
  });

  it("names every selected metric and shows its formatted value", () => {
    const configured = selection([
      descriptor({ name: "CPU utilization", label: "CPU utilization", query: "cpu", unit: "%", value_type: "percent" }),
      descriptor({ name: "Memory", label: "Memory", query: "mem", unit: "B", value_type: "bytes" }),
    ]);
    const cached = entry([
      labelMetric({ query: "cpu", label: "CPU utilization", unit: "%", value_type: "percent", value: promValue("43") }),
      labelMetric({ query: "mem", label: "Memory", unit: "B", value_type: "bytes", value: promValue("851443712") }),
    ]);

    renderCluster({ selection: configured, entry: cached });

    const cpu = screen.getByLabelText(/^CPU utilization: /);
    expect(cpu).toHaveTextContent("CPU utilization");
    expect(cpu).toHaveTextContent("43");
    const memory = screen.getByLabelText(/^Memory: /);
    expect(memory).toHaveTextContent("Memory");
    expect(memory).toHaveTextContent("MiB");
  });

  it("keeps rich metric labels free of a second browser popup", () => {
    const configured = selection([
      descriptor({ name: "CPU utilization", label: "CPU utilization", query: "cpu", unit: "%", value_type: "percent" }),
    ]);
    const cached = entry([
      labelMetric({ query: "cpu", label: "CPU utilization", unit: "%", value_type: "percent", value: promValue("43") }),
    ]);

    const { container } = renderCluster({ selection: configured, entry: cached });

    expect(screen.getByLabelText(/^CPU utilization: /)).toHaveTextContent("43");
    expect(container.querySelector("[title]")).toBeNull();
  });

  it("shows 12 labelled values in the configured order", () => {
    const descriptors = Array.from({ length: 12 }, (_, index) => named(index));
    const cached = entry(
      descriptors.map((metric, index) => labelMetric({
        query: metric.query,
        label: metric.label,
        value: promValue(String(index)),
      })),
    );

    const { container } = renderCluster({ selection: selection(descriptors), entry: cached });

    const labels = Array.from(container.querySelectorAll("[aria-label]"))
      .map((node) => node.getAttribute("aria-label") ?? "")
      .filter((label) => /^M\d+: /.test(label));
    expect(labels).toHaveLength(12);
    expect(labels.map((label) => label.split(":")[0])).toEqual(descriptors.map((metric) => metric.name));
  });

  it("renders one labelled no-data cell per selected metric when nothing is cached", () => {
    const descriptors = Array.from({ length: 12 }, (_, index) => named(index));
    renderCluster({ selection: selection(descriptors), entry: undefined });

    const chips = screen.getAllByLabelText(NO_DATA);
    expect(chips).toHaveLength(12);
    expect(chips.map((chip) => chip.textContent?.trim())).toEqual(
      descriptors.map((metric) => `${metric.name}—`),
    );
    for (const metric of descriptors) {
      expect(screen.getByText(metric.name)).toBeInTheDocument();
    }
    expect(screen.queryByText("0")).not.toBeInTheDocument();
    expect(screen.queryByText(/down/i)).not.toBeInTheDocument();
  });

  it("treats a stale cache entry as a miss and never renders its old values", () => {
    const configured = selection([descriptor({ name: "Load", label: "Load" })]);
    renderCluster({
      selection: configured,
      entry: entry([labelMetric({ value: promValue("0.5") })], { stale: true }),
    });

    expect(screen.getByLabelText("Load: no data")).toBeInTheDocument();
    expect(screen.getByText("Load")).toBeInTheDocument();
    expect(screen.queryByLabelText(/^Load: 0\.5$/)).not.toBeInTheDocument();
  });

  it("keeps two equal query texts from different providers as distinct cells", () => {
    const configured = selection([
      descriptor({ metric_query_id: "id-zabbix", source_type: "zabbix", query_type: "zabbix_item_key" }),
      descriptor({ metric_query_id: "id-prom", source_type: "prometheus", query_type: "promql" }),
    ]);
    const cached = entry([
      labelMetric({ metric_query_id: "id-zabbix", source_type: "zabbix", query_type: "zabbix_item_key", value: promValue("11") }),
      labelMetric({ metric_query_id: "id-prom", source_type: "prometheus", query_type: "promql", value: promValue("22") }),
    ]);

    renderCluster({ selection: configured, entry: cached });

    expect(screen.getByLabelText("Load: 11")).toBeInTheDocument();
    expect(screen.getByLabelText("Load: 22")).toBeInTheDocument();
  });

  it("lays the actual cell container out: outer span is not the card grid", () => {
    const configured = selection([named(1), named(2)]);
    const cached = entry([labelMetric({ query: "q1", label: "M1" }), labelMetric({ query: "q2", label: "M2" })]);
    const { container } = renderCluster({ selection: configured, entry: cached, variant: "card" });

    const outer = container.firstElementChild as HTMLElement;
    expect(outer).toHaveClass("inline-flex");
    expect(outer).not.toHaveClass("grid");

    const anchor = screen.getByRole("group", { name: "Metrics" });
    expect(anchor).toHaveClass("grid");
    expect(anchor).toHaveClass("grid-cols-2");
    expect(anchor).toHaveClass("w-full");
  });

  it("uses a wrapping row for the table variant", () => {
    const configured = selection([named(1)]);
    const cached = entry([labelMetric({ query: "q1", label: "M1" })]);
    renderCluster({ selection: configured, entry: cached, variant: "table" });

    const anchor = screen.getByRole("group", { name: "Metrics" });
    expect(anchor).toHaveClass("flex");
    expect(anchor).toHaveClass("flex-wrap");
    expect(anchor).not.toHaveClass("grid");
  });

  it("keeps selected metric labels in the hover detail", async () => {
    const configured = selection([
      descriptor({ name: "Alpha", label: "Alpha", query: "alpha" }),
      descriptor({ name: "Beta", label: "Beta", query: "beta" }),
    ]);
    const cached = entry([
      labelMetric({ query: "alpha", label: "Alpha", value: promValue("1") }),
      labelMetric({ query: "beta", label: "Beta", value: promValue("2") }),
    ]);

    renderCluster({ selection: configured, entry: cached });
    expect(screen.getAllByText("Alpha")).toHaveLength(1);

    fireEvent.focus(screen.getByRole("group", { name: "Metrics" }));
    await waitFor(() => expect(screen.getAllByText("Alpha")).toHaveLength(2));
    expect(screen.getAllByText("Beta")).toHaveLength(2);
  });

  it("uses the same projected metrics in hover without alerts or cached extras", async () => {
    const selected = descriptor({ metric_query_id: "a", label: "Original" });
    const cached = entry([
      labelMetric({ metric_query_id: "a", label: "Original", value: promValue("0") }),
      labelMetric({ metric_query_id: "b", label: "Extra", value: promValue("3") }),
    ], { alerts: [{ name: "Alert", severity: "critical" }] });
    renderCluster({ selection: selection([selected]), entry: cached }, {
      presentation: "profile", showNoData: true, summaryMetrics: [{ metric_query_id: "a", label: "CPU" }],
    });
    fireEvent.focus(screen.getByRole("group", { name: "Metrics" }));
    await waitFor(() => expect(screen.getAllByText("CPU")).toHaveLength(2));
    expect(screen.queryByText("Extra")).not.toBeInTheDocument();
    expect(screen.queryByText("Alert")).not.toBeInTheDocument();
  });

  describe("hover detail and host row activation", () => {
    const configured = () => selection([descriptor({ name: "Load", label: "Load" })]);
    const cached = () => entry([labelMetric({ value: promValue("0.5") })]);

    async function waitPastHoverDelay() {
      await new Promise((resolve) => setTimeout(resolve, 600));
    }

    it("shows the hover detail while the pointer stays on the cluster", async () => {
      renderCluster({ selection: configured(), entry: cached() });
      fireEvent.pointerEnter(screen.getByRole("group", { name: "Metrics" }), {
        pointerType: "mouse",
        clientX: 40,
        clientY: 120,
      });

      expect(await screen.findByText("Metrics")).toBeInTheDocument();
    });

    it("keeps the rich card through a diagonal path from a wide anchor and closes after leaving", async () => {
      renderCluster({ selection: configured(), entry: cached() });
      const anchor = screen.getByRole("group", { name: "Metrics" });
      fireEvent.pointerEnter(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });
      const heading = await screen.findByText("Metrics");
      const content = heading.closest('[data-slot="hover-card-content"]');
      expect(content).not.toBeNull();
      mockRect(anchor, rect(0, 0, 585, 89));
      mockRect(content!, rect(0, 93, 320, 322));

      fireEvent.pointerMove(document, { clientX: 400, clientY: 300 });
      fireEvent.pointerLeave(anchor, { pointerType: "mouse", clientX: 400, clientY: 90 });
      await new Promise((resolve) => setTimeout(resolve, 200));
      expect(screen.getByText("Metrics")).toBeInTheDocument();

      fireEvent.pointerMove(document, { clientX: 600, clientY: 500 });
      await waitFor(() => expect(screen.queryByText("Metrics")).not.toBeInTheDocument());
    });

    it("closes the rich card on Escape", async () => {
      renderCluster({ selection: configured(), entry: cached() });
      fireEvent.pointerEnter(screen.getByRole("group", { name: "Metrics" }), {
        pointerType: "mouse",
        clientX: 40,
        clientY: 120,
      });
      await screen.findByText("Metrics");

      fireEvent.keyDown(document, { key: "Escape" });
      await waitFor(() => expect(screen.queryByText("Metrics")).not.toBeInTheDocument());
    });

    it("closes the rich card on a press outside it", async () => {
      renderCluster({ selection: configured(), entry: cached() });
      fireEvent.pointerEnter(screen.getByRole("group", { name: "Metrics" }), {
        pointerType: "mouse",
        clientX: 40,
        clientY: 120,
      });
      await screen.findByText("Metrics");

      fireEvent.pointerDown(document.body, { pointerType: "mouse", clientX: 600, clientY: 500 });
      await waitFor(() => expect(screen.queryByText("Metrics")).not.toBeInTheDocument());
    });

    it("does not let a neighbouring row card take over while another card is open", async () => {
      render(
        <QueryClientProvider client={queryClient()}>
          <HostMonitoringCluster variant="tree" selection={configured()} entry={cached()} />
          <HostMonitoringCluster variant="tree" selection={configured()} entry={cached()} />
        </QueryClientProvider>,
      );
      const [first, second] = screen.getAllByRole("group", { name: "Metrics" });
      fireEvent.pointerEnter(first!, { pointerType: "mouse", clientX: 40, clientY: 120 });
      expect(await screen.findByText("Metrics")).toBeInTheDocument();

      fireEvent.pointerEnter(second!, { pointerType: "mouse", clientX: 40, clientY: 220 });
      await waitPastHoverDelay();

      expect(screen.getAllByText("Metrics")).toHaveLength(1);
    });

    it("moves the hover surface to an intentionally focused second anchor", async () => {
      const card = (label: string, query: string) => ({
        selection: selection([descriptor({ name: label, label, query })]),
        entry: entry([labelMetric({ label, query, value: promValue("0.5") })]),
      });
      const firstCard = card("A", "a");
      const secondCard = card("B", "b");
      render(
        <QueryClientProvider client={queryClient()}>
          <HostMonitoringCluster variant="tree" selection={firstCard.selection} entry={firstCard.entry} />
          <HostMonitoringCluster variant="tree" selection={secondCard.selection} entry={secondCard.entry} />
        </QueryClientProvider>,
      );
      const [first, second] = screen.getAllByRole("group", { name: "Metrics" });
      fireEvent.pointerEnter(first!, { pointerType: "mouse", clientX: 40, clientY: 120 });
      await waitFor(() =>
        expect(document.querySelector('[data-slot="hover-card-content"]')?.textContent).toContain("A"),
      );

      fireEvent.focus(second!);
      await waitFor(() =>
        expect(document.querySelector('[data-slot="hover-card-content"]')?.textContent).toContain("B"),
      );
      expect(document.querySelectorAll('[data-slot="hover-card-content"]')).toHaveLength(1);
    });

    it("keeps a keyboard-open card through unrelated pointer movement and dismisses on focus loss", async () => {
      renderCluster({ selection: configured(), entry: cached() });
      const anchor = screen.getByRole("group", { name: "Metrics" });
      fireEvent.focus(anchor);
      expect(await screen.findByText("Metrics")).toBeInTheDocument();

      fireEvent.pointerMove(document, { clientX: 900, clientY: 650 });
      expect(screen.getByText("Metrics")).toBeInTheDocument();

      fireEvent.blur(anchor);
      await waitFor(() => expect(screen.queryByText("Metrics")).not.toBeInTheDocument());
    });

    it("keeps an already hovered card when its anchor gains keyboard focus", async () => {
      renderCluster({ selection: configured(), entry: cached() });
      const anchor = screen.getByRole("group", { name: "Metrics" });
      fireEvent.pointerEnter(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });
      expect(await screen.findByText("Metrics")).toBeInTheDocument();

      fireEvent.focus(anchor);
      fireEvent.pointerMove(document, { clientX: 900, clientY: 650 });
      expect(screen.getByText("Metrics")).toBeInTheDocument();

      fireEvent.blur(anchor);
      await waitFor(() => expect(screen.queryByText("Metrics")).not.toBeInTheDocument());
    });

    it("dismisses a keyboard-open card on Escape and an outside press", async () => {
      renderCluster({ selection: configured(), entry: cached() });
      const anchor = screen.getByRole("group", { name: "Metrics" });
      fireEvent.focus(anchor);
      await screen.findByText("Metrics");

      fireEvent.keyDown(document, { key: "Escape" });
      await waitFor(() => expect(screen.queryByText("Metrics")).not.toBeInTheDocument());

      fireEvent.focus(anchor);
      expect(await screen.findByText("Metrics")).toBeInTheDocument();
      fireEvent.pointerDown(document.body, { pointerType: "mouse", clientX: 900, clientY: 650 });
      await waitFor(() => expect(screen.queryByText("Metrics")).not.toBeInTheDocument());
    });

    it("closes the hover detail when the host row the cluster sits in is activated", async () => {
      renderCluster({ selection: configured(), entry: cached() });
      const anchor = screen.getByRole("group", { name: "Metrics" });
      fireEvent.pointerEnter(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });
      await screen.findByText("Metrics");

      fireEvent.pointerDown(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });

      await waitFor(() => expect(screen.queryByText("Metrics")).not.toBeInTheDocument());
    });

    it("never opens the delayed hover detail after the activation that ends the hover", async () => {
      renderCluster({ selection: configured(), entry: cached() });
      const anchor = screen.getByRole("group", { name: "Metrics" });
      fireEvent.pointerEnter(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });
      fireEvent.pointerDown(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });

      await waitPastHoverDelay();

      expect(screen.queryByText("Metrics")).not.toBeInTheDocument();
    });

    it("never opens the delayed hover detail once an activation overlay covers the anchor", async () => {
      const overlay = document.createElement("div");
      document.body.appendChild(overlay);
      Object.defineProperty(document, "elementFromPoint", {
        configurable: true,
        value: () => overlay,
      });
      try {
        renderCluster({ selection: configured(), entry: cached() });
        fireEvent.pointerEnter(screen.getByRole("group", { name: "Metrics" }), {
          pointerType: "mouse",
          clientX: 40,
          clientY: 120,
        });

        await waitPastHoverDelay();

        expect(screen.queryByText("Metrics")).not.toBeInTheDocument();
      } finally {
        delete (document as { elementFromPoint?: unknown }).elementFromPoint;
        overlay.remove();
      }
    });

    it("never opens the delayed hover detail when the hit test finds no element", async () => {
      Object.defineProperty(document, "elementFromPoint", {
        configurable: true,
        value: () => null,
      });
      try {
        renderCluster({ selection: configured(), entry: cached() });
        fireEvent.pointerEnter(screen.getByRole("group", { name: "Metrics" }), {
          pointerType: "mouse",
          clientX: 40,
          clientY: 120,
        });

        await waitPastHoverDelay();

        expect(screen.queryByText("Metrics")).not.toBeInTheDocument();
      } finally {
        delete (document as { elementFromPoint?: unknown }).elementFromPoint;
      }
    });

    it("keeps a pointer-caused focus from reopening the detail the activation closed", async () => {
      renderCluster({ selection: configured(), entry: cached() });
      const anchor = screen.getByRole("group", { name: "Metrics" });
      fireEvent.pointerEnter(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });
      fireEvent.pointerDown(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });
      fireEvent.focus(anchor);
      fireEvent.pointerUp(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });

      await waitPastHoverDelay();

      expect(screen.queryByText("Metrics")).not.toBeInTheDocument();
    });

    it("opens the detail on a later keyboard focus and closes it on blur", async () => {
      renderCluster({ selection: configured(), entry: cached() });
      const anchor = screen.getByRole("group", { name: "Metrics" });
      fireEvent.pointerEnter(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });
      fireEvent.pointerDown(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });
      fireEvent.pointerUp(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });
      await waitPastHoverDelay();
      expect(screen.queryByText("Metrics")).not.toBeInTheDocument();

      fireEvent.focus(anchor);

      expect(await screen.findByText("Metrics")).toBeInTheDocument();
      fireEvent.blur(anchor);
      await waitFor(() => expect(screen.queryByText("Metrics")).not.toBeInTheDocument());
    });

    it("keeps the row activation click that starts on the cluster", () => {
      const onActivate = vi.fn();
      render(
        <QueryClientProvider client={queryClient()}>
          <div role="button" tabIndex={0} aria-label="web-prod-01" onClick={onActivate}>
            <HostMonitoringCluster variant="tree" selection={configured()} entry={cached()} />
          </div>
        </QueryClientProvider>,
      );
      const anchor = screen.getByRole("group", { name: "Metrics" });

      fireEvent.pointerDown(anchor, { pointerType: "mouse", clientX: 40, clientY: 120 });
      fireEvent.click(anchor);

      expect(onActivate).toHaveBeenCalledTimes(1);
    });
  });

  describe("monitoring display policy", () => {
    it.each(["table", "tree", "card"] as const)("renders no profile badges or metric detail in the %s availability view", (variant) => {
      const cpu = descriptor({ name: "CPU", label: "CPU", query: "cpu", unit: "%", value_type: "percent" });
      const cached = entry(
        [labelMetric({ query: "cpu", label: "CPU", unit: "%", value_type: "percent", value: promValue("43") })],
        { alerts: [{ name: "Disk full", severity: "critical", summary: "root" }] },
      );
      const { container } = renderCluster(
        { variant, selection: selection([cpu]), entry: cached },
        { presentation: "availability", showNoData: true, summaryMetrics: null },
      );
      expect(container).toBeEmptyDOMElement();
    });

    it("hides no-value labels while keeping zero and alerts when show_no_data is off", () => {
      const zero = descriptor({ name: "Zero", label: "Zero", query: "zero" });
      const failed = descriptor({ name: "Failed", label: "Failed", query: "failed" });
      const missing = descriptor({ name: "Missing", label: "Missing", query: "missing" });
      const cached = entry(
        [
          labelMetric({ query: "zero", label: "Zero", value: promValue("0") }),
          labelMetric({ query: "failed", label: "Failed", value: null }),
        ],
        { alerts: [{ name: "Disk full", severity: "critical", summary: "root" }] },
      );

      renderCluster(
        { selection: selection([zero, failed, missing]), entry: cached },
        { presentation: "profile", showNoData: false, summaryMetrics: null },
      );

      expect(screen.getByLabelText("Zero: 0")).toBeInTheDocument();
      expect(screen.queryByLabelText("Failed: no data")).not.toBeInTheDocument();
      expect(screen.queryByLabelText("Missing: no data")).not.toBeInTheDocument();
      expect(screen.getByLabelText("1 alert")).toBeInTheDocument();
    });

  });

  it("hides all monitoring when the configuration read fails", async () => {    apiMock.getHostMetricSelections.mockRejectedValue(new Error("monitoring configuration denied"));

    function Harness() {
      const { byHost, isError } = useHostMetricSelections([HOST_ID]);
      return (
        <div>
          {isError && <span data-testid="config-error" />}
          <HostMonitoringCluster selection={isError ? undefined : byHost.get(HOST_ID)} entry={undefined} variant="table" />
        </div>
      );
    }

    render(
      <PermissionsContext.Provider
        value={{
          roles: [],
          isAdmin: false,
          can: () => false,
          canAny: () => false,
          hasRole: () => false,
          userId: "test-user",
          scopeKey: "test:cluster",
        }}
      >
        <QueryClientProvider client={queryClient()}>
          <Harness />
        </QueryClientProvider>
      </PermissionsContext.Provider>,
    );

    await waitFor(() => expect(screen.getByTestId("config-error")).toBeInTheDocument());
    expect(apiMock.getHostMetricSelections).toHaveBeenCalled();
    expect(screen.queryByLabelText(NO_DATA)).not.toBeInTheDocument();
    expect(screen.queryByText("—")).not.toBeInTheDocument();
  });
});
