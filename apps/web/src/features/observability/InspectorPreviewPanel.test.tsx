import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import { ApiError } from "@/shared/api/client";
import { CONNECTION_TARGETS_QUERY_KEY } from "@/features/connections/api";
import InspectorPreviewPanel from "./InspectorPreviewPanel";

/* The inspector preview reads the filtered connection-target list, so READ
 * CONNECTION_TARGET (any scope) is its gate. A Monitoring-only reader must not
 * query targets at all, a 403 must not leave cached targets selectable, and a
 * transient failure must read as a retryable error rather than "no target". */

const api = vi.hoisted(() => ({ listConnectionTargets: vi.fn() }));
vi.mock("@/features/connections/api", () => ({
  CONNECTION_TARGETS_QUERY_KEY: ["connections", "targets"],
  listConnectionTargets: api.listConnectionTargets,
}));

vi.mock("./HostMetricsPreviewSection", () => ({
  default: ({ host }: { host: { id: string; name: string } }) => (
    <div data-testid="host-preview">{host.name}</div>
  ),
}));

vi.mock("@/shared/lib/notifications", () => ({ notify: vi.fn() }));

const target = { id: "target-1", name: "edge-1", targetKind: "device", primaryIp: "192.0.2.10" };

const connectionTargetRead = (action: string, resource: string) =>
  action === "READ" && resource === "CONNECTION_TARGET";
const monitoringOnly = (action: string, resource: string) =>
  action === "READ" && resource === "MONITORING";

function renderPanel(
  can: (action: string, resource: string) => boolean,
  prewarm?: (client: QueryClient) => void,
) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  prewarm?.(client);
  return render(
    <QueryClientProvider client={client}>
      <PermissionsContext.Provider
        value={{
          roles: [],
          userId: null,
          scopeKey: "test:permissions",
          isAdmin: false,
          can: (action, resource) => can(action, resource),
          canAny: () => false,
          hasRole: () => false,
        }}
      >
        <InspectorPreviewPanel />
      </PermissionsContext.Provider>
    </QueryClientProvider>,
  );
}

beforeEach(() => {
  vi.clearAllMocks();
  api.listConnectionTargets.mockResolvedValue({ items: [target] });
});

describe("InspectorPreviewPanel", () => {
  it("makes no target request and shows the denied state for a Monitoring-only reader", () => {
    renderPanel(monitoringOnly);

    expect(api.listConnectionTargets).not.toHaveBeenCalled();
    expect(screen.getByText("You don't have access to this section")).toBeInTheDocument();
    expect(screen.getByRole("combobox")).toBeDisabled();
    expect(screen.queryByTestId("host-preview")).toBeNull();
    // Not a false empty picker: no "nothing to choose" message.
    expect(screen.queryByText("No connection target selected")).toBeNull();
  });

  it("lets a connection-target-only reader select and preview without global Monitoring read", async () => {
    renderPanel(connectionTargetRead);

    await waitFor(() => expect(api.listConnectionTargets).toHaveBeenCalledTimes(1));
    const picker = screen.getByRole("combobox");
    await waitFor(() => expect(picker).toBeEnabled());
    fireEvent.click(picker);
    fireEvent.click(await screen.findByRole("option", { name: /edge-1/i }));

    expect(screen.getByTestId("host-preview")).toHaveTextContent("edge-1");
    expect(screen.queryByText("You don't have access to this section")).toBeNull();
  });

  it("drops prewarmed target labels when READ CONNECTION_TARGET is revoked", () => {
    renderPanel(monitoringOnly, (client) => {
      client.setQueryData(CONNECTION_TARGETS_QUERY_KEY, { items: [target] });
    });

    expect(screen.getByText("You don't have access to this section")).toBeInTheDocument();
    expect(screen.getByRole("combobox")).toBeDisabled();
    expect(screen.queryByText("edge-1")).toBeNull();
    expect(api.listConnectionTargets).not.toHaveBeenCalled();
  });

  it("hides a prewarmed selected target when the enabled read returns 403", async () => {
    api.listConnectionTargets.mockRejectedValue(new ApiError({ status: 403, message: "Forbidden" }));
    renderPanel(connectionTargetRead, (client) => {
      // Stale prewarm: the panel's 60s staleTime must still refetch and receive
      // the 403 that revokes the cached list.
      client.setQueryData(CONNECTION_TARGETS_QUERY_KEY, { items: [target] }, { updatedAt: Date.now() - 120_000 });
    });

    await waitFor(() =>
      expect(screen.getByText("You don't have access to this section")).toBeInTheDocument(),
    );
    expect(screen.queryByTestId("host-preview")).toBeNull();
    expect(screen.queryByText("edge-1")).toBeNull();
    expect(screen.getByRole("combobox")).toBeDisabled();
  });

  it("renders a retryable load error instead of a missing target for a transient failure", async () => {
    api.listConnectionTargets.mockRejectedValue(new ApiError({ status: 500, message: "Preview backend down" }));
    renderPanel(connectionTargetRead);

    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("Failed to load data"));
    expect(screen.queryByText("No connection target selected")).toBeNull();
    expect(screen.queryByTestId("host-preview")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /retry/i }));
    await waitFor(() => expect(api.listConnectionTargets).toHaveBeenCalledTimes(2));
  });
});
