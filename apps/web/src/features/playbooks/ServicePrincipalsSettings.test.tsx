import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { ServicePrincipalsSettings } from "./ServicePrincipalsSettings";

const api = vi.hoisted(() => ({ listPlaybookServicePrincipals: vi.fn() }));
vi.mock("./api", () => api);

const rows = [
  { id: "principal-1", name: "Synthetic demo runner", description: "Runs scheduled jobs.", status: "active" },
  { id: "principal-2", name: "Legacy identity", description: null, status: "revoked" },
];

function setup(entry = "/playbooks/settings/service-principals") {
  render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <MemoryRouter initialEntries={[entry]}>
        <Routes>
          <Route path="/playbooks/settings/service-principals" element={<ServicePrincipalsSettings />} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

describe("service principal settings", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    window.sessionStorage.clear();
    api.listPlaybookServicePrincipals.mockResolvedValue({ items: rows, total: rows.length, limit: 50, offset: 0 });
  });

  it("renders the public identity columns and no write action", async () => {
    setup();
    expect(await screen.findByText("Synthetic demo runner")).toBeInTheDocument();
    expect(screen.getByText("Runs scheduled jobs.")).toBeInTheDocument();
    expect(screen.getByText("Active")).toBeInTheDocument();
    expect(screen.getByText("Revoked")).toBeInTheDocument();
    // Name, description and status are the whole list; there is no action column.
    expect(screen.queryAllByRole("link")).toHaveLength(0);
    expect(
      screen.queryByRole("button", { name: /create|edit|revoke|delete|delegate|rotate|credential|secret/i }),
    ).toBeNull();
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("applies the portal search seed to the list request", async () => {
    setup("/playbooks/settings/service-principals?search=Synthetic+demo+runner");
    await waitFor(() =>
      expect(api.listPlaybookServicePrincipals).toHaveBeenCalledWith(
        expect.objectContaining({ search: "Synthetic demo runner", offset: 0 }),
      ),
    );
    expect(await screen.findByRole("textbox", { name: /search service principals/i })).toHaveValue(
      "Synthetic demo runner",
    );
  });

  it("pages on the server instead of slicing an already loaded page", async () => {
    api.listPlaybookServicePrincipals.mockResolvedValue({ items: rows, total: 120, limit: 50, offset: 0 });
    setup();
    await screen.findByText("Synthetic demo runner");
    fireEvent.click(screen.getByRole("button", { name: /next page/i }));
    await waitFor(() =>
      expect(
        api.listPlaybookServicePrincipals.mock.calls.some(([params]) => (params?.offset ?? 0) > 0),
      ).toBe(true),
    );
  });
});
