import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { AllPermissions } from "@/test/permissions";
import type * as ObservabilityApi from "./api";
import type {
  ExporterCatalogItem,
  StaticTargetGroupDetail,
  StaticTargetGroupPreviewResponse,
} from "./api";
import ExternalTargetEditor from "./ExternalTargetEditor";
import ExternalTargetDetail from "./ExternalTargetDetail";
import ExternalTargetsScreen from "./ExternalTargetsScreen";

const api = vi.hoisted(() => ({
  listAllStaticTargetGroups: vi.fn(),
  getStaticTargetGroup: vi.fn(),
  listExporters: vi.fn(),
  createStaticTargetGroup: vi.fn(),
  updateStaticTargetGroup: vi.fn(),
  deleteStaticTargetGroup: vi.fn(),
  previewStaticTargetGroup: vi.fn(),
}));
vi.mock("./api", async (original) => ({ ...(await original<typeof ObservabilityApi>()), ...api }));
vi.mock("@/shared/lib/notifications", () => ({ notify: vi.fn() }));

const exporter: ExporterCatalogItem = {
  id: "exp-istio",
  slug: "istio",
  name: "Istio metrics",
  exporter_type: "istio",
  description: null,
  default_job: "istio",
  default_scheme: "http",
  default_port: null,
  default_metrics_path: "/metrics",
  default_target_source: "host_address",
  labels: {},
  enabled: true,
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
};

const detail: StaticTargetGroupDetail = {
  group: {
    id: "group-1",
    name: "Istio metrics endpoints",
    slug: "istio-metrics",
    exporter_id: exporter.id,
    exporter_slug: exporter.slug,
    exporter_name: exporter.name,
    description: null,
    owner: "Monitoring",
    scheme: "http",
    default_port: null,
    metrics_path: "/metrics",
    job: null,
    labels: { source: "istio" },
    enabled: true,
    targets_count: 2,
    created_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-01T00:00:00Z",
  },
  targets: [
    { id: "t1", address: "10.0.0.1:15014", labels: { component: "istiod" }, enabled: true, sort_order: 0 },
    { id: "t2", address: "10.0.0.2:15014", labels: { component: "proxy" }, enabled: true, sort_order: 1 },
  ],
};

const preview: StaticTargetGroupPreviewResponse = {
  groups: Array.from({ length: 8 }, (_, index) => ({
    labels: {
      job: `istio-${index + 1}`,
      piping_target_group: "istio-metrics",
      piping_target_source: "static_group",
      __scheme__: "http",
      __metrics_path__: "/metrics",
    },
    targets: [`10.0.0.${index + 1}:15014`],
  })),
  targets_count: 8,
};

function renderEditor() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <AllPermissions>
        <MemoryRouter initialEntries={["/observability/external-targets/group-1/edit"]}>
          <Routes>
            <Route path="/observability/external-targets/:id/edit" element={<ExternalTargetEditor />} />
            <Route path="/observability/external-targets/:id" element={<div>detail page</div>} />
            <Route path="/observability" element={<div>observability list</div>} />
          </Routes>
        </MemoryRouter>
      </AllPermissions>
    </QueryClientProvider>,
  );
}

function renderDetail(path = "/observability/external-targets/group-1") {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <AllPermissions>
        <MemoryRouter initialEntries={[path]}>
          <Routes>
            <Route path="/observability/external-targets/:id" element={<ExternalTargetDetail />} />
            <Route path="/observability" element={<div>observability list</div>} />
          </Routes>
        </MemoryRouter>
      </AllPermissions>
    </QueryClientProvider>,
  );
}

beforeEach(() => {
  vi.clearAllMocks();
  api.getStaticTargetGroup.mockResolvedValue(detail);
  api.listExporters.mockResolvedValue({ items: [exporter], total: 1 });
  api.listAllStaticTargetGroups.mockResolvedValue([]);
  api.previewStaticTargetGroup.mockResolvedValue(preview);
  api.deleteStaticTargetGroup.mockResolvedValue(undefined);
});

describe("external target groups", () => {
  it("renders the eight configured endpoints and their labels in the preview", async () => {
    renderEditor();
    await screen.findByDisplayValue("Istio metrics endpoints");

    fireEvent.click(screen.getByRole("button", { name: "Preview" }));

    const previewPanel = await screen.findByTestId("external-target-preview");
    expect(api.previewStaticTargetGroup).toHaveBeenCalledTimes(1);
    expect(within(previewPanel).getAllByText(/^10\.0\.0\.\d:15014$/)).toHaveLength(8);
    expect(screen.getByText("8 targets")).toBeInTheDocument();
    expect(within(previewPanel).getAllByText("piping_target_source: static_group")).toHaveLength(8);
    expect(within(previewPanel).queryByText(/piping_host_name/)).not.toBeInTheDocument();
  });

  it("blocks a duplicate address and keeps the draft", async () => {
    renderEditor();
    const secondAddress = await screen.findByDisplayValue("10.0.0.2:15014");
    fireEvent.change(secondAddress, { target: { value: "10.0.0.1:15014" } });

    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    expect((await screen.findAllByText(/Duplicate address/)).length).toBeGreaterThan(0);
    expect(api.updateStaticTargetGroup).not.toHaveBeenCalled();
    expect(screen.getAllByDisplayValue("10.0.0.1:15014")).toHaveLength(2);
  });

  it("freezes the draft while saving and keeps it after a failure", async () => {
    let reject!: (error: Error) => void;
    api.updateStaticTargetGroup.mockReturnValueOnce(
      new Promise((_, fail) => {
        reject = fail;
      }),
    );
    renderEditor();
    await screen.findByDisplayValue("Istio metrics endpoints");

    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => expect(api.updateStaticTargetGroup).toHaveBeenCalledTimes(1));
    const address = await screen.findByDisplayValue("10.0.0.1:15014");
    expect(address).toBeDisabled();

    reject(Object.assign(new Error("slug already exists"), { fields: { slug: "already exists" } }));
    expect(
      await screen.findByText(/Could not save\. Your draft is retained\./),
    ).toBeInTheDocument();
    expect(screen.getByDisplayValue("Istio metrics endpoints")).toBeInTheDocument();
  });

  it("shows the empty state when no external groups exist", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(
      <QueryClientProvider client={client}>
        <AllPermissions>
          <MemoryRouter initialEntries={["/observability"]}>
            <Routes>
              <Route path="/observability" element={<ExternalTargetsScreen />} />
            </Routes>
          </MemoryRouter>
        </AllPermissions>
      </QueryClientProvider>,
    );

    expect(await screen.findByText("No external target groups")).toBeInTheDocument();
    expect(
      screen.getByText(/These endpoints are typed in by hand\. They are not inventory hosts/),
    ).toBeInTheDocument();
  });

  it("keeps a heading and exit while the group fails to load", async () => {
    api.getStaticTargetGroup.mockRejectedValueOnce(new Error("fixture unavailable"));
    renderDetail();

    expect(await screen.findByText("Failed to load")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Retry" })).toBeInTheDocument();
  });
});
