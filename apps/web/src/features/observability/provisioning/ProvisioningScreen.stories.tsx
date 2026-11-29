import type { Meta, StoryObj } from "@storybook/react-vite";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { http, HttpResponse } from "msw";
import { initI18n } from "@/shared/i18n";
import ProvisioningScreen from "./ProvisioningScreen";

const source = {
  id: "11111111-1111-4111-8111-111111111111",
  name: "Customer Zabbix",
  slug: "customer-zabbix",
  source_type: "zabbix",
  enabled: true,
};

const catalog = {
  query_source_id: source.id,
  api_version: "7.4.2",
  fetched_at: "2026-11-14T05:00:00Z",
  groups: [
    { id: "2", name: "Linux servers" },
    { id: "3", name: "Network devices" },
  ],
  templates: [
    { id: "10001", name: "Linux by Zabbix agent" },
    { id: "10002", name: "SNMP interface" },
  ],
  proxies: [{ id: "1", name: "dc-1 proxy" }],
  proxy_groups: [{ id: "1", name: "dc proxies" }],
};

const policy = {
  id: "22222222-2222-4222-8222-222222222222",
  query_source_id: source.id,
  scope_type: "role",
  scope_id: "33333333-3333-4333-8333-333333333333",
  name: "Linux servers",
  enabled: true,
  writer_enabled: true,
  spec: {
    display_name_template: "{name}",
    host_enabled: true,
    groups: { add: ["2"], remove: [] },
    templates: { add: ["10001"], remove: [] },
    interfaces: [{ role: "agent", use_ip: true, port: 10050 }],
    template_removal: "keep",
    auto_create_groups: false,
  },
  revision: 4,
};

const binding = {
  id: "44444444-4444-4444-8444-444444444444",
  query_source_id: source.id,
  source_name: source.name,
  object_kind: "device",
  object_id: "55555555-5555-4555-8555-555555555555",
  object_name: "edge-1",
  zabbix_hostid: "10612",
  state: "active",
  managed: true,
  revision: 4,
  applied_revision: 4,
  desired_hash: "a".repeat(64),
  remote_name: "edge-1",
  last_error: null,
  last_synced_at: "2026-11-14T05:01:00Z",
  retired_at: null,
  updated_at: "2026-11-14T05:01:00Z",
};

const journal = {
  id: "66666666-6666-4666-8666-666666666666",
  binding_id: binding.id,
  action: "reconcile",
  outcome: "applied",
  revision: 4,
  summary: "Applied desired Zabbix host state",
  error_code: null,
  details: { hostid: "10612" },
  created_at: "2026-11-14T05:01:00Z",
};

const meta: Meta<typeof ProvisioningScreen> = {
  title: "Observability/Zabbix provisioning",
  component: ProvisioningScreen,
  loaders: [async () => { await initI18n(); return {}; }],
  decorators: [
    (Story) => {
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
      });
      return (
        <QueryClientProvider client={client}>
          <div className="min-h-screen bg-background p-6 text-foreground">
            <Story />
          </div>
        </QueryClientProvider>
      );
    },
  ],
  parameters: {
    layout: "fullscreen",
    msw: {
      handlers: [
        http.get("/api/v1/monitoring/query-sources", () => HttpResponse.json({ items: [source], total: 1 })),
        http.get("/api/v1/monitoring/zabbix/provisioning/sources/:id/writer-credential", () =>
          HttpResponse.json({ query_source_id: source.id, writer_bound: true })),
        http.get("/api/v1/monitoring/zabbix/provisioning/sources/:id/catalog", () => HttpResponse.json(catalog)),
        http.get("/api/v1/monitoring/zabbix/provisioning/policies", () => HttpResponse.json({ items: [policy], total: 1 })),
        http.get("/api/v1/monitoring/zabbix/provisioning/summary", () =>
          HttpResponse.json({ total: 1, active: 1, pending: 0, paused: 0, conflict: 0, uncertain: 0, error: 0, missing: 0, retired: 0, due_work: 0 })),
        http.get("/api/v1/monitoring/zabbix/provisioning/bindings", () => HttpResponse.json({ items: [binding], total: 1 })),
        http.get("/api/v1/monitoring/zabbix/provisioning/journal", () => HttpResponse.json({ items: [journal], total: 1 })),
        http.get("/api/v1/automation-secrets", () => HttpResponse.json({ items: [] })),
      ],
    },
  },
};

export default meta;

type Story = StoryObj<typeof ProvisioningScreen>;

export const Configured: Story = {
  args: { initialSourceId: source.id },
};
