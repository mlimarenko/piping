import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import { AllPermissions } from "@/test/permissions";
import AccessProfilesPanel from "./AccessProfilesPanel";
import type * as ObsApi from "./api";

const mocks = vi.hoisted(() => ({
  listAccessProfiles: vi.fn(),
  createAccessProfile: vi.fn(),
  updateAccessProfile: vi.fn(),
  deleteAccessProfile: vi.fn(),
  previewAccessProfile: vi.fn(),
}));

vi.mock("./api", async (importOriginal) => {
  const actual = await importOriginal<typeof ObsApi>();
  return {
    ...actual,
    listAccessProfiles: mocks.listAccessProfiles,
    createAccessProfile: mocks.createAccessProfile,
    updateAccessProfile: mocks.updateAccessProfile,
    deleteAccessProfile: mocks.deleteAccessProfile,
    previewAccessProfile: mocks.previewAccessProfile,
  };
});

function mount() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <AllPermissions>
        <AccessProfilesPanel />
      </AllPermissions>
    </QueryClientProvider>,
  );
}

beforeEach(async () => {
  vi.clearAllMocks();
  await i18n.changeLanguage("en");
  mocks.listAccessProfiles.mockResolvedValue([]);
  mocks.previewAccessProfile.mockResolvedValue({
    resolved_target: "web-01.nodes.piping.space:9440",
    resolved_path: "/node/metrics",
    resolved_url: "https://web-01.nodes.piping.space:9440/node/metrics",
    collector_scrape_config: "scrape_configs:\n  - job_name: piping-mtls-gateway\n    scheme: https",
  });
  mocks.createAccessProfile.mockResolvedValue({
    id: "ap-1",
    name: "mTLS Gateway",
    slug: "mtls-gateway",
    description: "",
    mode: "mtls_gateway",
    target_source: "host_name",
    scheme: "https",
    port: 9440,
    metrics_path_template: "/{job}/metrics",
    labels: {},
    tls_ca_file: null,
    tls_cert_file: null,
    tls_key_file: null,
    tls_server_name: null,
    tls_insecure_skip_verify: false,
    enabled: true,
    created_at: "2026-11-22T00:00:00Z",
    updated_at: "2026-11-22T00:00:00Z",
  });
});

describe("AccessProfilesPanel (PIP-258)", () => {
  it("previews and creates an mTLS gateway access profile and blocks incompatible combinations", async () => {
    mount();

    fireEvent.change(screen.getByLabelText("Access profile name"), {
      target: { value: "mTLS Gateway" },
    });
    fireEvent.change(screen.getByLabelText("Access profile slug"), {
      target: { value: "mtls-gateway" },
    });
    fireEvent.change(screen.getByTestId("access-profile-mode"), {
      target: { value: "mtls_gateway" },
    });

    // Incompatible combination (mtls_gateway + primary_ip) blocks save with actionable error.
    fireEvent.change(screen.getByTestId("access-profile-target-source"), {
      target: { value: "primary_ip" },
    });
    expect(screen.getByTestId("access-profile-error")).toHaveTextContent(
      "mTLS gateway mode requires target source host_name or fqdn.",
    );
    expect(screen.getByTestId("access-profile-save-btn")).toBeDisabled();

    // Restore valid target_source -> preview works -> create persists.
    fireEvent.change(screen.getByTestId("access-profile-target-source"), {
      target: { value: "host_name" },
    });
    fireEvent.click(screen.getByTestId("access-profile-preview-btn"));
    await waitFor(() => {
      expect(screen.getByTestId("access-profile-preview-output")).toHaveTextContent(
        "https://web-01.nodes.piping.space:9440/node/metrics",
      );
    });

    fireEvent.click(screen.getByTestId("access-profile-save-btn"));
    await waitFor(() => {
      expect(mocks.createAccessProfile).toHaveBeenCalledWith(
        expect.objectContaining({
          name: "mTLS Gateway",
          slug: "mtls-gateway",
          mode: "mtls_gateway",
          target_source: "host_name",
          scheme: "https",
        }),
      );
    });
  });
});
