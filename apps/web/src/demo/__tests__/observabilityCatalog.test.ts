import { setupServer } from "msw/node";
import { afterAll, afterEach, beforeAll, describe, expect, it } from "vitest";
import type {
  HostLabelsResponse,
  MonitoringCoverageResponse,
  ServiceDiscoveryPreviewResponse,
  QuerySourceListResponse,
} from "@/features/observability/api";
import { handlers } from "../handlers";

const server = setupServer(...handlers);
const requests: string[] = [];

beforeAll(() => {
  server.events.on("request:start", ({ request }) => requests.push(request.method));
  server.listen({ onUnhandledRequest: "error" });
});
afterEach(() => {
  requests.length = 0;
  server.resetHandlers();
});
afterAll(() => server.close());

describe("demo integration availability", () => {
  it("serves coverage as one JSON object with server pages and state-scoped totals", async () => {
    const base = `${window.location.origin}/api/v1/monitoring/coverage`;
    const first = await (await fetch(`${base}?limit=1&offset=0`)).json() as MonitoringCoverageResponse;
    const second = await (await fetch(`${base}?limit=1&offset=1`)).json() as MonitoringCoverageResponse;
    expect(first.hosts).toHaveLength(1);
    expect(first.total).toBeGreaterThan(1);
    expect(second.hosts).toHaveLength(1);
    expect(second.hosts.map(host => host.host_id)).not.toEqual(first.hosts.map(host => host.host_id));
    expect(second.total).toBe(first.total);
    expect(second.offset).toBe(1);
    const filtered = await (await fetch(`${base}?state=covered&limit=1&offset=0`)).json() as MonitoringCoverageResponse;
    expect(filtered.total).toBe(first.totals.covered);
    expect(filtered.totals).toEqual(first.totals);
    expect(filtered.hosts.every(host => host.state === "covered")).toBe(true);
  });

  it("keeps demo preview metadata consistent with its host page", async () => {
    const base = `${window.location.origin}/api/v1/monitoring/sd/preview`;
    const first = await (await fetch(`${base}?limit=1&offset=0`)).json() as ServiceDiscoveryPreviewResponse;
    const second = await (await fetch(`${base}?limit=1&offset=1`)).json() as ServiceDiscoveryPreviewResponse;
    expect(first.hosts).toHaveLength(1);
    expect(first.total).toBeGreaterThan(1);
    expect(first.complete).toBe(false);
    expect(second.hosts).toHaveLength(1);
    expect(second.hosts.map(host => host.host_id)).not.toEqual(first.hosts.map(host => host.host_id));
    expect(second.total).toBe(first.total);
    expect(second.offset).toBe(1);
  });

  it("keeps absent alert data unknown for every requested host", async () => {
    const ids = ["00000000-0000-4000-8000-000000000147", "00000000-0000-4000-8000-000000000148"];
    const query = new URLSearchParams(ids.map(id => ["host_id", id]));
    const response = await fetch(`${window.location.origin}/api/v1/monitoring/host-labels?${query}`);
    expect(response.ok).toBe(true);
    const result = await response.json() as HostLabelsResponse;
    expect(result.hosts.map(host => host.host_id)).toEqual(ids);
    for (const host of result.hosts) {
      expect(host.alerts).toEqual([]);
      expect(host.alerts_stale).toBe(true);
      expect(host.alerts_updated_at).toBeNull();
    }
    expect(requests).toEqual(["GET"]);
  });

  it("previews a synthetic Zabbix metric and requires an explicit target", async () => {
    const sources = await fetch(`${window.location.origin}/api/v1/monitoring/query-sources`);
    const catalog = await sources.json() as QuerySourceListResponse;
    const source = catalog.items.find((item) => item.source_type === "zabbix");
    expect(source).toBeDefined();
    const body = {
      query_source_id: source!.id, query_url: source!.query_url,
      source_type: "zabbix", query_type: "zabbix_item_key",
      value_type: "percent", query: "system.cpu.util",
    };
    const endpoint = `${window.location.origin}/api/v1/monitoring/metric-queries/test`;
    const unscoped = await fetch(endpoint, {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
    });
    expect(unscoped.status).toBe(400);
    const targetId = "00000000-0000-4000-8001-000000000001";
    const response = await fetch(endpoint, {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ ...body, target_id: targetId }),
    });
    expect(response.ok).toBe(true);
    const result = await response.json();
    expect(result.value).toMatchObject({
      provider: "zabbix", value: "42", host: { piping_host_id: targetId },
    });
    expect(requests).toEqual(["GET", "POST", "POST"]);
  });

  it("filters the host's item catalog and rejects an unknown source context", async () => {
    const endpoint = `${window.location.origin}/api/v1/monitoring/metric-queries/zabbix-items`;
    const body = {
      query_source_id: "00000000-0000-4000-8000-000000000219",
      query_url: "https://zabbix.demo/api_jsonrpc.php",
      target_id: "00000000-0000-4000-8001-000000000001",
      search: "CPU",
    };
    const response = await fetch(endpoint, {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
    });
    expect(response.ok).toBe(true);
    const catalog = await response.json();
    expect(catalog.items).toHaveLength(1);
    expect(catalog.items[0]).toMatchObject({ key: "system.cpu.util", name: "CPU utilization" });
    expect(catalog.items[0]).not.toHaveProperty("lastvalue");
    const denied = await fetch(endpoint, {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ ...body, query_source_id: "unrelated-source" }),
    });
    expect(denied.status).toBe(400);
  });

});
