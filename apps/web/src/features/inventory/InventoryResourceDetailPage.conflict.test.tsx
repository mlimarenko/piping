import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes, useLocation, useNavigate } from "react-router";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import AppShell from "@/app/layout/AppShell";
import InventoryResourceDetailPage from "./InventoryResourceDetailPage";
import type * as InventoryApi from "./api";
import type * as SyncApi from "./sync-api";

const get = vi.hoisted(() => vi.fn());
vi.mock("./api", async original => ({ ...(await original<typeof InventoryApi>()), getResourceWithRaw: get }));
const conflictLink = vi.hoisted(() => vi.fn());
vi.mock("./sync-api", async original => ({ ...(await original<typeof SyncApi>()), getObjectConflictLink: conflictLink }));
vi.mock("@/app/layout/StatusBar", () => ({ default: () => null }));
vi.mock("@/app/layout/UserMenu", () => ({ default: () => null }));
vi.mock("@/app/BrandingContext", () => ({ useBranding: () => ({ appName: "Test instance" }) }));
vi.mock("@/features/assistant", () => ({ AssistantProvider: ({ children }: { children: ReactNode }) => children, AssistantWindow: () => null, AssistantLauncher: () => null }));
vi.mock("@/shared/hooks/useUiScalePreference", () => ({ useUiScalePreference: () => ({ value: 1 }), useApplyUiScale: vi.fn() }));
vi.mock("@/shared/hooks/theme-context", () => ({ useTheme: () => ({ resolvedTheme: "light", setTheme: vi.fn() }) }));
vi.mock("@/features/connections/ConnectionsWorkspace", () => ({ default: () => null }));

const PROVIDER_ID = "92834059-c39f-4b2d-aaf2-b8494920b471";
const CONFLICT_ID = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const OBJECT_ID = "12345678-1234-4234-8234-123456789012";
const objectPath = `/inventory/resources/Devices/${OBJECT_ID}?return=${encodeURIComponent("/inventory/resources?entity=Devices")}#interfaces`;
const conflictHref = `/inventory/sync/${PROVIDER_ID}/discrepancies?conflict=${CONFLICT_ID}`;
const paired = { provider_id: PROVIDER_ID, conflict_id: CONFLICT_ID };

const authUser = (id: string) => ({ id, username: id, roles: [], capabilities: [{ action: "READ", resourceType: "INVENTORY" }] });
const confirmedRow = () => ({
  resource: { id: OBJECT_ID, name: "db-primary-01", type: "device" },
  raw: {},
}) as unknown as Awaited<ReturnType<typeof InventoryApi.getResourceWithRaw>>;

function LocationOutput({ label }: { label: string }) {
  const location = useLocation();
  return <output aria-label={label}>{`${location.pathname}${location.search}${location.hash}`}</output>;
}

function BackButton() {
  const navigate = useNavigate();
  return <button onClick={() => void navigate(-1)}>Back</button>;
}

function mount(client: QueryClient, withSourceRoute = false) {
  const card = withSourceRoute
    ? <><InventoryResourceDetailPage /><LocationOutput label="Object route" /></>
    : <InventoryResourceDetailPage />;
  return render(<QueryClientProvider client={client}><MemoryRouter initialEntries={[objectPath]}><Routes>
    <Route element={<AppShell />}>
      <Route path="/inventory/resources/:entity/:id" element={card} />
      {withSourceRoute && <Route path="/inventory/sync/:providerId/discrepancies" element={<LocationOutput label="Source route" />} />}
    </Route>
  </Routes>{withSourceRoute && <BackButton />}</MemoryRouter></QueryClientProvider>);
}

const scopedClient = () => new QueryClient({ defaultOptions: { queries: { retry: false } } });

describe("recorded discrepancy link on a confirmed object", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    get.mockReset();
    conflictLink.mockReset();
  });

  it("links to the source discrepancy and Back restores the card URL", async () => {
    const client = scopedClient();
    client.setQueryData(["auth", "me"], authUser("reader-a"));
    get.mockResolvedValue(confirmedRow());
    conflictLink.mockResolvedValue(paired);
    mount(client, true);

    const link = await screen.findByRole("link", { name: "Discrepancies" });
    expect(link).toHaveAttribute("href", conflictHref);
    expect(conflictLink).toHaveBeenCalledWith("dcim.device", OBJECT_ID, expect.anything());

    fireEvent.click(link);
    await waitFor(() => expect(screen.getByLabelText("Source route")).toHaveTextContent(conflictHref));
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    await waitFor(() => expect(screen.getByLabelText("Object route")).toHaveTextContent(objectPath));
  });

  it("keeps no retained link while a new scope's check is pending", async () => {
    const client = scopedClient();
    client.setQueryData(["auth", "me"], authUser("reader-a"));
    get.mockResolvedValue(confirmedRow());
    conflictLink.mockResolvedValue(paired);
    const first = mount(client);
    expect(await screen.findByRole("link", { name: "Discrepancies" })).toHaveAttribute("href", conflictHref);
    first.unmount();

    client.setQueryData(["auth", "me"], authUser("reader-b"));
    conflictLink.mockReturnValue(new Promise(() => {}));
    mount(client);
    await waitFor(() => expect(conflictLink).toHaveBeenCalledTimes(2));
    expect(screen.queryByRole("link", { name: "Discrepancies" })).toBeNull();
  });
});
