import { describe, expect, it, vi, beforeEach } from "vitest";
import { render, screen } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import RenderedConfigTemplatePanel from "./RenderedConfigTemplatePanel";
import type { HostRenderedConfigResponse } from "../../config-templates-api";

const getHostRenderedConfigMock = vi.fn();

vi.mock("../../config-templates-api", () => ({
  getHostRenderedConfig: (...args: unknown[]) =>
    getHostRenderedConfigMock(...args),
}));

function renderPanel() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={queryClient}>
      <RenderedConfigTemplatePanel
        kind="device"
        entityId="11111111-1111-4111-8111-111111111111"
      />
    </QueryClientProvider>,
  );
}

describe("RenderedConfigTemplatePanel", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("renders effective template, inheritance source, revision, preview, and digest", async () => {
    const response: HostRenderedConfigResponse = {
      host_kind: "device",
      host_id: "11111111-1111-4111-8111-111111111111",
      host_name: "edge-01",
      status: "rendered",
      source: "role",
      template_id: "22222222-2222-4222-8222-222222222222",
      template_name: "junos-base",
      template_revision: 3,
      mime_type: "text/plain; charset=utf-8",
      filename: "edge-01.conf",
      rendered: "set system host-name edge-01",
      sha256: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
      bytes: 28,
    };
    getHostRenderedConfigMock.mockResolvedValue(response);
    renderPanel();

    expect(await screen.findByText("junos-base")).toBeInTheDocument();
    expect(screen.getByText("Inherited from role")).toBeInTheDocument();
    expect(screen.getByText("rev 3")).toBeInTheDocument();
    expect(
      screen.getByText("set system host-name edge-01"),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Download" })).toBeInTheDocument();
  });

  it("shows explicit unassigned state when no template is assigned at any level", async () => {
    const response: HostRenderedConfigResponse = {
      host_kind: "device",
      host_id: "11111111-1111-4111-8111-111111111111",
      host_name: "edge-02",
      status: "unassigned",
      source: null,
      template_id: null,
      template_name: null,
      template_revision: null,
      mime_type: null,
      filename: null,
      rendered: null,
      sha256: null,
      bytes: null,
    };
    getHostRenderedConfigMock.mockResolvedValue(response);
    renderPanel();

    expect(await screen.findByText("No template assigned")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Download" }),
    ).not.toBeInTheDocument();
  });
});
