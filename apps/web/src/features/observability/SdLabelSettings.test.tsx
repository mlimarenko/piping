import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import { AllPermissions } from "@/test/permissions";
import SdLabelSettings from "./SdLabelSettings";
import type * as ObsApi from "./api";

const mocks = vi.hoisted(() => ({
  getSdLabelSettings: vi.fn(),
  updateSdLabelSettings: vi.fn(),
  listSdCustomFieldCatalog: vi.fn(),
}));

vi.mock("./api", async (importOriginal) => {
  const actual = await importOriginal<typeof ObsApi>();
  return {
    ...actual,
    getSdLabelSettings: mocks.getSdLabelSettings,
    updateSdLabelSettings: mocks.updateSdLabelSettings,
    listSdCustomFieldCatalog: mocks.listSdCustomFieldCatalog,
  };
});

function renderSettings() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <AllPermissions>
          <SdLabelSettings />
        </AllPermissions>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

beforeEach(async () => {
  vi.clearAllMocks();
  await i18n.changeLanguage("en");
  mocks.getSdLabelSettings.mockResolvedValue({
    groups: {
      location: true,
      tenant: true,
      role: true,
      status: true,
      hardware: false,
      network: false,
      contacts: false,
      description: false,
      identifiers: false,
      device_statuses: ["active"],
      site_statuses: ["active"],
      custom_field_ids: [],
    },
  });
  mocks.updateSdLabelSettings.mockImplementation((next: ObsApi.SdLabelGroups) =>
    Promise.resolve({ groups: next }),
  );
  mocks.listSdCustomFieldCatalog.mockResolvedValue([
    {
      id: "cf-1",
      name: "cost_center",
      label: "Cost Center",
      field_type: "text",
      is_secret: false,
    },
    {
      id: "cf-secret",
      name: "api_key",
      label: "API Key",
      field_type: "text",
      is_secret: true,
    },
    {
      id: "cf-json",
      name: "raw_blob",
      label: "Raw Blob",
      field_type: "json",
      is_secret: false,
    },
  ]);
});

describe("SdLabelSettings custom fields & relabeling examples (PIP-427)", () => {
  it("explains ineligible secret/json fields, saves selected custom_field_ids, and shows safe relabeling examples", async () => {
    renderSettings();

    await waitFor(() => {
      expect(screen.getByTestId("sd-cf-list")).toBeInTheDocument();
    });

    // Secret and JSON fields are disabled with explicit exclusion badges.
    expect(screen.getByRole("checkbox", { name: "API Key" })).toBeDisabled();
    expect(screen.getByRole("checkbox", { name: "Raw Blob" })).toBeDisabled();
    expect(screen.getByText("Secret — excluded")).toBeInTheDocument();
    expect(screen.getByText("Unsupported type (json) — excluded")).toBeInTheDocument();

    // Selecting eligible scalar custom field persists its ID and updates relabel example.
    fireEvent.click(screen.getByRole("checkbox", { name: "Cost Center" }));
    await waitFor(() => {
      expect(mocks.updateSdLabelSettings).toHaveBeenCalledWith(
        expect.objectContaining({
          custom_field_ids: ["cf-1"],
        }),
      );
    });
    expect(screen.getByTestId("sd-cf-budget")).toHaveTextContent("1 / 16 selected");
    expect(screen.getByTestId("sd-relabel-primary-example")).toHaveTextContent(
      "piping_host_address",
    );
    expect(screen.getByTestId("sd-relabel-cf-example")).toHaveTextContent(
      "piping_cf_cost_center",
    );

    // Search narrows the allowlist.
    fireEvent.change(screen.getByTestId("sd-cf-search"), { target: { value: "cost" } });
    expect(screen.getByText("Cost Center")).toBeInTheDocument();
    expect(screen.queryByText("Raw Blob")).not.toBeInTheDocument();
  });
});
