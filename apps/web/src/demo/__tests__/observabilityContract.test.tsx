import { setupServer } from "msw/node";
import { http, HttpResponse } from "msw";
import createClient from "openapi-fetch";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import { render } from "@/test/pageChrome";
import { AllPermissions } from "@/test/permissions";
import { getLatestMetrics, getMetricHistory, listMetricQueries, listQuerySources, type MonitoringMetricDescriptor } from "@/features/observability/api";
import { activatePolicy, getPreview, getWriterCredential, listPolicies, setWriterCredential } from "@/features/observability/provisioning/api";
import QuerySourceDetail from "@/features/observability/QuerySourceDetail";
import QuerySourceEditor from "@/features/observability/QuerySourceEditor";
import MetricQueryDetail from "@/features/observability/MetricQueryDetail";
import { listAutomationSecrets } from "@/features/automation-secrets/api";
import { handlers } from "../handlers";
import type { paths } from "@/shared/api/schema.gen";
import type * as ApiClientModule from "@/shared/api/client";

vi.mock("@/shared/api/client", async (original) => {
  const module = await original<typeof ApiClientModule>();
  // Native Node Request needs an origin; browser requests are same-origin.
  return { ...module, apiClient: createClient<paths>({
    baseUrl: window.location.origin,
    fetch: (request) => globalThis.fetch(request),
  }) };
});

const server = setupServer(...handlers);
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterEach(() => server.resetHandlers());
afterAll(() => server.close());

function renderDetails(path: string) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <AllPermissions>
        <MemoryRouter initialEntries={[path]}>
          <Routes>
              <Route path="/observability/sources/:id" element={<QuerySourceDetail />} />
              <Route path="/observability/sources/:id/edit" element={<QuerySourceEditor />} />
            <Route path="/observability/metrics/:id" element={<MetricQueryDetail />} />
          </Routes>
        </MemoryRouter>
      </AllPermissions>
    </QueryClientProvider>,
  );
}

describe("observability demo API consumed by detail pages", () => {
  it("renders the seeded query endpoint and finite timeout from the real demo response", async () => {
    const { items } = await listQuerySources();
    expect(items.length).toBeGreaterThan(0);
    const item = items[0]!;
    expect(new URL(item.query_url).protocol).toBe("http:");
    expect(Number.isFinite(item.timeout_ms)).toBe(true);
    renderDetails(`/observability/sources/${item.id}`);
    expect(await screen.findByText(item.query_url)).toBeInTheDocument();
    expect(screen.getByText(`${item.timeout_ms} ms`)).toBeInTheDocument();
    expect(screen.queryByText("undefined ms")).not.toBeInTheDocument();
  });

  it("renders the actual queries, units and rendering metadata returned by demo GET", async () => {
    const { items } = await listMetricQueries();
    const prometheusItems = items.filter((item) => item.source_type === "prometheus");
    expect(prometheusItems).toHaveLength(2);
    for (const item of prometheusItems) {
      expect(item.query).toContain("node_");
      expect(item.slug).toMatch(/^[a-z][a-z-]+$/);
      expect(item.query_type).toBe("promql");
      expect(item.unit).toBe("%");
    }
    const item = prometheusItems[0]!;
    renderDetails(`/observability/metrics/${item.id}`);
    expect(await screen.findByText(item.query)).toBeInTheDocument();
    expect(screen.getByText(item.slug)).toBeInTheDocument();
    expect(screen.getByText(item.widget_type)).toBeInTheDocument();
  });

  it("renders a Zabbix source with its host mapping and freshness settings", async () => {
    const { items } = await listQuerySources();
    const source = items.find((item) => item.source_type === "zabbix");
    expect(source).toBeDefined();
    renderDetails(`/observability/sources/${source!.id}`);
    expect(await screen.findByText(source!.query_url)).toBeInTheDocument();
    expect(screen.getByText("Object name / Hostname")).toBeInTheDocument();
    expect(screen.getByText("300 s")).toBeInTheDocument();
  });

  it("resolves the source credential reference to a selectable secret name", async () => {
    const { items } = await listQuerySources();
    const source = items.find((item) => item.source_type === "zabbix")!;
    const secrets = await listAutomationSecrets();
    const credential = secrets.find((secret) => secret.id === source.credential_ref);
    expect(credential).toBeDefined();
    renderDetails(`/observability/sources/${source.id}/edit`);
    const picker = await screen.findByRole("combobox", { name: /Named secret/i });
    await waitFor(() => expect(picker).toHaveTextContent(credential!.key));
  });

  it("batches persistent identities without merging same-text latest metrics", async () => {
    const requested: string[][] = [];
    server.use(http.get("/api/v1/monitoring/latest", ({ request }) => {
      const url = new URL(request.url);
      const ids = url.searchParams.getAll("metric_query_id");
      requested.push(ids);
      expect(url.searchParams.getAll("query")).toEqual([]);
      return HttpResponse.json({
        configured: true,
        items: ids.map((id) => ({ metric_query_id: id, query: "shared", status: "success" })),
      });
    }));
    const metrics: MonitoringMetricDescriptor[] = Array.from({ length: 13 }, (_, index) => ({
      metric_query_id: `00000000-0000-4000-8000-${String(index + 1).padStart(12, "0")}`,
      name: `metric-${index}`, query: "shared", source_type: "zabbix", query_type: "zabbix_item_key",
      options: {}, show_in_list: false, list_render: "auto",
    }));
    const response = await getLatestMetrics(metrics, "target-1");
    expect(requested.map((ids) => ids.length).sort((left, right) => left - right)).toEqual([1, 12]);
    expect(response.items.map((item) => item.metric_query_id)).toEqual(metrics.map((metric) => metric.metric_query_id));
  });

  it("requests the exact metric identity and query for history", async () => {
    let requested: URL | undefined;
    server.use(http.get("/api/v1/monitoring/history", ({ request }) => {
      requested = new URL(request.url);
      return HttpResponse.json({ configured: true, query: "shared", series: [] });
    }));
    const metric: MonitoringMetricDescriptor = {
      metric_query_id: "00000000-0000-4000-8000-000000000001",
      name: "metric", query: "shared", source_type: "zabbix", query_type: "zabbix_item_name",
      options: {}, show_in_list: false, list_render: "auto",
    };
    await getMetricHistory("target-1", metric, 100, 200, 10);
    expect(requested?.searchParams.get("metric_query_id")).toBe(metric.metric_query_id);
    expect(requested?.searchParams.get("query")).toBe("shared");
  });

  it("retains an unpersisted expression alongside a persistent latest selection", async () => {
    let requested: URL | undefined;
    server.use(http.get("/api/v1/monitoring/latest", ({ request }) => {
      requested = new URL(request.url);
      return HttpResponse.json({ configured: true, items: [] });
    }));
    const stored: MonitoringMetricDescriptor = {
      metric_query_id: "00000000-0000-4000-8000-000000000001",
      name: "stored", query: "stored.key", source_type: "zabbix", query_type: "zabbix_item_key",
      options: {}, show_in_list: false, list_render: "auto",
    };
    await getLatestMetrics([stored, { ...stored, metric_query_id: null, name: "custom", query: "custom.key" }], "target-1");
    expect(requested?.searchParams.getAll("metric_query_id")).toEqual([stored.metric_query_id]);
    expect(requested?.searchParams.getAll("query")).toEqual(["custom.key"]);
  });

  it("provides the demo provisioning entrypoint without external host changes", async () => {
    const sourceId = "00000000-0000-4000-8000-000000000219";
    const objectId = "00000000-0000-4000-8001-000000000001";
    const writerSecret = "00000000-0000-4000-8000-000000000222";
    await setWriterCredential(sourceId, null);
    expect((await getWriterCredential(sourceId)).writer_bound).toBe(false);
    const blocked = await getPreview(sourceId, "device", objectId);
    expect(blocked.can_activate).toBe(false);
    expect(blocked.warnings.join(" ")).toMatch(/Synthetic demo/);
    await setWriterCredential(sourceId, writerSecret);
    const preview = await getPreview(sourceId, "device", objectId);
    expect(preview.can_activate).toBe(true);
    const policies = await listPolicies(sourceId);
    expect(preview.matched_policy_ids).toContain(policies[0]!.id);
    const activated = await activatePolicy(policies[0]!.id, policies[0]!.revision);
    expect(activated.writer_enabled).toBe(true);
    await setWriterCredential(sourceId, null);
  });
});
