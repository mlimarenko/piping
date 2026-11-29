import { render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, describe, expect, it, vi } from "vitest";

import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import { getHostLabels, getHostMetricSelections } from "./api";
import { useHostLabels } from "./useHostLabels";
import { useHostMetricSelections } from "./useHostMetricSelections";

vi.mock("./api", () => ({ getHostLabels: vi.fn(), getHostMetricSelections: vi.fn() }));

const HOST_ID = "11111111-1111-1111-1111-111111111111";

function permissions(scopeKey: string): PermissionsValue {
  return {
    roles: [],
    isAdmin: false,
    can: () => false,
    canAny: () => false,
    hasRole: () => false,
    userId: scopeKey,
    scopeKey,
  };
}

function labelsResponse(ids: string[]) {
  return {
    hosts: ids.map((host_id) => ({
      host_id,
      stale: false,
      metrics: [],
      alerts: [],
      alerts_stale: false,
      alerts_updated_at: null,
    })),
  };
}

function selectionsResponse(ids: string[]) {
  return {
    hosts: ids.map((host_id) => ({
      host_id,
      configured: true,
      metrics: [],
      resolved_source_types: [],
    })),
  };
}

function Probe({ ids }: { ids: string[] }) {
  const labels = useHostLabels(ids);
  const selections = useHostMetricSelections(ids);
  return (
    <div data-testid="probe">{`${labels.byHost.size}|${selections.byHost.size}|${selections.isError}`}</div>
  );
}

function ScopedProbe({ ids, scope, client }: { ids: string[]; scope: string; client: QueryClient }) {
  return (
    <PermissionsContext.Provider value={permissions(scope)}>
      <QueryClientProvider client={client}>
        <Probe ids={ids} />
      </QueryClientProvider>
    </PermissionsContext.Provider>
  );
}

afterEach(() => {
  vi.resetAllMocks();
});

describe("monitoring metadata scope isolation", () => {
  it("drops the previous scope's names and values instead of showing them while the new read is pending", async () => {
    let mode: "ready" | "pending" = "ready";
    vi.mocked(getHostLabels).mockImplementation((ids) =>
      mode === "pending" ? new Promise(() => undefined) : Promise.resolve(labelsResponse(ids)),
    );
    vi.mocked(getHostMetricSelections).mockImplementation((ids) =>
      mode === "pending" ? new Promise(() => undefined) : Promise.resolve(selectionsResponse(ids)),
    );

    const client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: 0 } } });
    const { rerender } = render(<ScopedProbe ids={[HOST_ID]} scope="scope-a" client={client} />);
    await waitFor(() => expect(screen.getByTestId("probe")).toHaveTextContent("1|1|false"));

    mode = "pending";
    rerender(<ScopedProbe ids={[HOST_ID]} scope="scope-b" client={client} />);
    await waitFor(() => expect(screen.getByTestId("probe")).toHaveTextContent("0|0|false"));
  });

  it("renders no retained monitoring after a denied read in the new scope", async () => {
    let mode: "ready" | "fail" = "ready";
    vi.mocked(getHostLabels).mockImplementation((ids) =>
      mode === "fail" ? Promise.reject(new Error("denied")) : Promise.resolve(labelsResponse(ids)),
    );
    vi.mocked(getHostMetricSelections).mockImplementation((ids) =>
      mode === "fail" ? Promise.reject(new Error("denied")) : Promise.resolve(selectionsResponse(ids)),
    );

    const client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: 0 } } });
    const { rerender } = render(<ScopedProbe ids={[HOST_ID]} scope="scope-a" client={client} />);
    await waitFor(() => expect(screen.getByTestId("probe")).toHaveTextContent("1|1|false"));

    mode = "fail";
    rerender(<ScopedProbe ids={[HOST_ID]} scope="scope-b" client={client} />);
    await waitFor(() => expect(screen.getByTestId("probe")).toHaveTextContent("0|0|true"));
  });
});
