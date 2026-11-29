import { fireEvent, screen } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import { render } from "@/test/pageChrome";
import { AllPermissions } from "@/test/permissions";
import type * as customLinksApi from "@/features/inventory/customLinks";
import CustomLinksMenu from "./CustomLinksMenu";

const mocks = vi.hoisted(() => ({
  listCustomLinks: vi.fn(),
}));

vi.mock("@/features/inventory/customLinks", async (original) => ({
  ...await original<typeof customLinksApi>(),
  listCustomLinks: mocks.listCustomLinks,
}));

function mountMenu() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <AllPermissions>
      <QueryClientProvider client={client}>
        <CustomLinksMenu
          objectType="dcim.device"
          resource={{ id: "dev-1", name: "edge-01", type: "Devices", status: "active" }}
          raw={{ id: "dev-1", name: "edge-01" }}
        />
      </QueryClientProvider>
    </AllPermissions>,
  );
}

describe("CustomLinksMenu", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("renders valid links with visible origin and rel=noopener noreferrer while hiding missing-variable and invalid links", async () => {
    mocks.listCustomLinks.mockResolvedValue({
      total: 3,
      items: [
        {
          id: "cl-valid",
          name: "Grafana",
          slug: "grafana",
          object_types: ["dcim.device"],
          label_template: "Open {{name}} in Grafana",
          origin: "https://grafana.example.com",
          path_template: "/d/host/{{name}}",
          query_template: {},
          new_window: true,
          enabled: true,
          weight: 10,
          created_at: "2026-11-22T00:00:00Z",
          updated_at: "2026-11-22T00:00:00Z",
        },
        {
          id: "cl-missing",
          name: "Warranty",
          slug: "warranty",
          object_types: ["dcim.device"],
          label_template: "Warranty {{serial}}",
          origin: "https://vendor.example.com",
          path_template: "/lookup/{{serial}}",
          query_template: {},
          new_window: true,
          enabled: true,
          weight: 20,
          created_at: "2026-11-22T00:00:00Z",
          updated_at: "2026-11-22T00:00:00Z",
        },
        {
          id: "cl-bad",
          name: "Bad",
          slug: "bad",
          object_types: ["dcim.device"],
          label_template: "XSS",
          origin: "javascript:alert(1)",
          path_template: "/",
          query_template: {},
          new_window: true,
          enabled: true,
          weight: 30,
          created_at: "2026-11-22T00:00:00Z",
          updated_at: "2026-11-22T00:00:00Z",
        },
      ],
    });

    mountMenu();
    const trigger = await screen.findByRole("button", { name: en.inventory.customLinks.menuLabel });
    fireEvent.keyDown(trigger, { key: "Enter" });

    const anchor = await screen.findByRole("menuitem", { name: /Open edge-01 in Grafana/ });
    expect(anchor).toHaveAttribute("href", "https://grafana.example.com/d/host/edge-01");
    expect(anchor).toHaveAttribute("rel", "noopener noreferrer");
    expect(anchor).toHaveAttribute("target", "_blank");
    expect(anchor).toHaveTextContent("https://grafana.example.com");

    expect(screen.queryByText(/Warranty/)).not.toBeInTheDocument();
    expect(screen.queryByText(/XSS/)).not.toBeInTheDocument();
  });

  it("renders nothing when the custom links API fails so the detail page never breaks", async () => {
    mocks.listCustomLinks.mockRejectedValue(new Error("network down"));
    mountMenu();
    await new Promise((r) => setTimeout(r, 20));
    expect(screen.queryByTestId("inventory-custom-links-trigger")).not.toBeInTheDocument();
  });
});
