import { setupServer } from "msw/node";
import { afterAll, afterEach, beforeAll, expect, it } from "vitest";
import { handlers } from "../handlers";

const server = setupServer(...handlers);
const api = (path: string) => `${window.location.origin}/api/v1${path}`;
const names = ["cHJpbnR1bQ==", "dGlsZGE=", "Z3JhZHVzaQ=="].map((value) => atob(value));

beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterEach(() => window.history.replaceState({}, "", "/"));
afterAll(() => server.close());

async function get(path: string) {
  const response = await fetch(api(path));
  expect(response.ok).toBe(true);
  return response.json();
}

async function snapshot() {
  const [branding, sources, exporters, queries, discovery, secrets] = await Promise.all([
    get("/instance/branding"),
    get("/monitoring/query-sources"),
    get("/monitoring/exporters"),
    get("/monitoring/metric-queries"),
    get("/monitoring/sd/preview"),
    get("/automation-secrets"),
  ]);
  return { branding, sources, exporters, queries, discovery, secrets };
}

it("ignores mount hints and serves the same neutral data", async () => {
  const baseline = await snapshot();
  expect(baseline.branding.app_name).toBe("Piping");
  expect(baseline.sources.items.length).toBeGreaterThan(0);
  expect(baseline.discovery.groups.length).toBeGreaterThan(0);
  expect(baseline.secrets.items.length).toBeGreaterThan(0);
  const serialized = JSON.stringify(baseline).toLowerCase();
  for (const name of names) expect(serialized).not.toContain(name);
  for (const name of names) {
    window.history.replaceState({}, "", `/?${new URLSearchParams({ client: name })}`);
    expect(await snapshot()).toEqual(baseline);
  }
});

it("serves the provisioning source and writer secret from the default catalog", async () => {
  const sourceId = "00000000-0000-4000-8000-000000000219";
  const sources = await get("/monitoring/query-sources");
  expect(sources.items).toContainEqual(expect.objectContaining({ id: sourceId, source_type: "zabbix" }));
  const catalog = await get(`/monitoring/zabbix/provisioning/sources/${sourceId}/catalog`);
  expect(catalog.query_source_id).toBe(sourceId);
  const secrets = await get("/automation-secrets");
  expect(secrets.items).toContainEqual(expect.objectContaining({ id: "00000000-0000-4000-8000-000000000222" }));
});

it("persists secret creation and deletion in the demo store", async () => {
  const response = await fetch(api("/automation-secrets"), {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ key: "Synthetic temporary credential", description: "test" }),
  });
  expect(response.status).toBe(201);
  const created = await response.json();
  expect((await get("/automation-secrets")).items).toContainEqual(expect.objectContaining({ id: created.id }));
  expect((await fetch(api(`/automation-secrets/${created.id}`), { method: "DELETE" })).status).toBe(204);
  expect((await get("/automation-secrets")).items).not.toContainEqual(expect.objectContaining({ id: created.id }));
});

it("serves freshness timestamps for latest metrics", async () => {
  const latest = await get("/monitoring/latest");
  const observed = latest.items.filter((item: { observed_at: string | null; expires_at: string | null }) => item.observed_at && item.expires_at);
  expect(observed.length).toBeGreaterThan(0);
  expect(observed.every((item: { observed_at: string; expires_at: string }) =>
    Date.parse(item.observed_at) < Date.parse(item.expires_at))).toBe(true);
});

it("serves a future session expiry on /auth/me and /auth/login so fresh demo loads do not immediately refresh", async () => {
  const before = Date.now();
  const me = await get("/auth/me");
  expect(Date.parse(me.expires_at)).toBeGreaterThan(before + 7 * 60 * 60_000);
  const loginRes = await fetch(api("/auth/login"), {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ username: "admin", password: "synthetic" }),
  });
  expect(loginRes.ok).toBe(true);
  const login = await loginRes.json();
  expect(Date.parse(login.expires_at)).toBeGreaterThan(before + 7 * 60 * 60_000);
});
