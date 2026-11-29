import { render, screen, waitFor, within } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import AppShell from "@/app/layout/AppShell";
import { ApiError } from "@/shared/api/client";
import InventoryResourceDetailPage from "./InventoryResourceDetailPage";
import type * as InventoryApi from "./api";

const get = vi.hoisted(() => vi.fn());
vi.mock("./api", async original => ({ ...(await original<typeof InventoryApi>()), getResourceWithRaw: get }));
vi.mock("@/app/layout/StatusBar", () => ({ default: () => null }));
vi.mock("@/app/layout/UserMenu", () => ({ default: () => null }));
vi.mock("@/app/BrandingContext", () => ({ useBranding: () => ({ appName: "Test instance" }) }));
vi.mock("@/features/assistant", () => ({ AssistantProvider: ({ children }: { children: ReactNode }) => children, AssistantWindow: () => null, AssistantLauncher: () => null }));
vi.mock("@/shared/hooks/useUiScalePreference", () => ({ useUiScalePreference: () => ({ value: 1 }), useApplyUiScale: vi.fn() }));
vi.mock("@/shared/hooks/theme-context", () => ({ useTheme: () => ({ resolvedTheme: "light", setTheme: vi.fn() }) }));
vi.mock("@/features/connections/ConnectionsWorkspace", () => ({ default: () => null }));

const authUser = (id: string) => ({ id, username: id, roles: [], capabilities: [{ action: "READ", resourceType: "INVENTORY" }] });
const row = { resource: { id: "device-1", name: "db-primary-01", type: "device" }, raw: {} } as unknown as Awaited<ReturnType<typeof InventoryApi.getResourceWithRaw>>;

function mount(client: QueryClient) {
  return render(<QueryClientProvider client={client}><MemoryRouter initialEntries={["/inventory/resources/Devices/device-1"]}><Routes>
    <Route element={<AppShell />}><Route path="/inventory/resources/:entity/:id" element={<InventoryResourceDetailPage />} /></Route>
  </Routes></MemoryRouter></QueryClientProvider>);
}

async function headerTitle() {
  const banner = await screen.findByRole("banner");
  return within(banner).getByRole("heading", { level: 1 });
}

describe("persisted detail destination does not reuse a retained row", () => {
  beforeEach(() => { vi.clearAllMocks(); get.mockReset(); });

  it("drops a same-scope retained name when the current read answers 404", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(["auth", "me"], authUser("reader-a"));
    get.mockResolvedValue(row);
    const first = mount(client);
    await waitFor(async () => expect(await headerTitle()).toHaveTextContent("db-primary-01"));
    first.unmount();

    get.mockRejectedValue(new ApiError({ status: 404, message: "gone" }));
    mount(client);
    await screen.findByRole("alert");
    expect(await headerTitle()).toHaveTextContent("Device");
    expect(screen.queryByText("db-primary-01")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Retry" })).not.toBeInTheDocument();
  });

  it("does not carry a previous scope's retained name into a denied reader", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(["auth", "me"], authUser("reader-a"));
    get.mockResolvedValue(row);
    const first = mount(client);
    await waitFor(async () => expect(await headerTitle()).toHaveTextContent("db-primary-01"));
    first.unmount();

    client.setQueryData(["auth", "me"], authUser("reader-b"));
    get.mockRejectedValue(new ApiError({ status: 403, message: "denied" }));
    mount(client);
    await screen.findByRole("alert");
    expect(await headerTitle()).toHaveTextContent("Device");
    expect(screen.queryByText("db-primary-01")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Retry" })).not.toBeInTheDocument();
  });

  it("does not show the retained name while the new scope check is pending", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(["auth", "me"], authUser("reader-a"));
    get.mockResolvedValue(row);
    const first = mount(client);
    await waitFor(async () => expect(await headerTitle()).toHaveTextContent("db-primary-01"));
    first.unmount();

    client.setQueryData(["auth", "me"], authUser("reader-b"));
    get.mockReturnValue(new Promise(() => {}));
    mount(client);
    await waitFor(async () => expect(await headerTitle()).toHaveTextContent("Device"));
    expect(screen.queryByText("db-primary-01")).not.toBeInTheDocument();
  });
});
