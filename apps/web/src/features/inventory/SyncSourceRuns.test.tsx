import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes, useLocation, useParams } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";

import "@/shared/i18n";
import { changeAppLanguage } from "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import { ApiError } from "@/shared/api/client";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import SyncSourceRuns, {
  latestSyncJobQuery,
  syncRunQuery,
  type SyncSourceRunsProps,
} from "./SyncSourceRuns";
import { SYNC_SOURCE_RUN_ROUTE, SYNC_SOURCE_SECTIONS, syncSourceDetailHref, syncSourceRunHref } from "./syncSections";

const apiMocks = vi.hoisted(() => ({
  GET: vi.fn(),
}));

vi.mock("@/shared/api/client", async (importOriginal) => {
  const actual = await importOriginal<Record<string, unknown>>();
  return {
    ...actual,
    apiClient: apiMocks,
    unwrap: (result: { data?: unknown; error?: unknown }) => {
      if (result.error) {
        if (result.error instanceof Error) throw result.error;
        throw new Error("API mock error");
      }
      return result.data;
    },
  };
});
vi.mock("@/shared/hooks/useTablePageSize", () => ({
  useTablePageSize: () => ({ value: 2, setValue: vi.fn(), isLoading: false }),
}));

const sync = en.inventory.sync;

const PROVIDER_ID = "01a0f419-0000-4000-8000-000000000001";
const OTHER_PROVIDER_ID = "01a0f419-0000-4000-8000-000000000002";
const RECORDING_RUN_ID = "d8f6e047-6b81-46ac-858c-f26c58030256";
const SCOPE_KEY = "test:scope";

const permissions: PermissionsValue = {
  can: () => true,
  canAny: () => true,
  hasRole: () => false,
  roles: [],
  userId: "user-1",
  scopeKey: SCOPE_KEY,
  isAdmin: false,
};

const RUN = {
  id: "job-7",
  provider_id: PROVIDER_ID,
  mapping_version: "cfg-1:3",
  status: "running",
  started_at: "2026-02-01T00:00:00Z",
  finished_at: null,
  stats: { extracted: 7, committed: 0 },
  coverage: { state: "unknown", reasons: ["read_not_completed"] },
};
const HISTORY = [
  { id: "job-9", mapping_version: RUN.mapping_version, status: "queued" },
  { id: "job-8", mapping_version: RUN.mapping_version, status: "failed", started_at: "2026-02-01T00:00:00Z" },
  { id: RUN.id, mapping_version: RUN.mapping_version, status: RUN.status, started_at: RUN.started_at },
];

const firstPage = { items: HISTORY.slice(0, 2), total: 3, limit: 2, offset: 0 };
const secondPage = { items: HISTORY.slice(2), total: 3, limit: 2, offset: 2 };

function historyCalls() {
  return apiMocks.GET.mock.calls.filter(([path]) => path.startsWith("/api/v1/sync/jobs"));
}

function runState(): string | null {
  return document.querySelector("[data-run-state]")?.getAttribute("data-run-state") ?? null;
}

function coverageState(): string | null {
  return document.querySelector("[data-coverage-state]")?.getAttribute("data-coverage-state") ?? null;
}

function renderRuns(
  props: Partial<SyncSourceRunsProps> = {},
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } }),
  entry = `/inventory/sync/${PROVIDER_ID}/runs`,
): { runsHref: string } {
  const runsHref = `/inventory/sync/${PROVIDER_ID}/runs`;
  render(
    <QueryClientProvider client={client}>
      <PermissionsContext.Provider value={permissions}>
        <MemoryRouter initialEntries={[entry]}>
          <SyncSourceRuns
            providerId={PROVIDER_ID}
            runsHref={runsHref}
            runHref={(id) => `${runsHref}/${id}`}
            {...props}
          />
        </MemoryRouter>
      </PermissionsContext.Provider>
    </QueryClientProvider>,
  );
  return { runsHref };
}

function RoutedHistory() {
  const { providerId = "", runId } = useParams();
  const location = useLocation();
  return <SyncSourceRuns providerId={providerId} runId={runId}
    runsHref={syncSourceDetailHref(providerId, "runs", location)}
    runHref={(id) => syncSourceRunHref(providerId, id, location)}
  />;
}

function renderRoutedHistory(entry = `/inventory/sync/${PROVIDER_ID}/runs?search=Fixture#origin`) {
  const runsPattern = SYNC_SOURCE_SECTIONS.find(({ value }) => value === "runs")!.path;
  render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <PermissionsContext.Provider value={permissions}>
        <MemoryRouter initialEntries={[entry]}>
          <Routes>
            <Route path={runsPattern} element={<RoutedHistory />} />
            <Route path={SYNC_SOURCE_RUN_ROUTE} element={<RoutedHistory />} />
          </Routes>
        </MemoryRouter>
      </PermissionsContext.Provider>
    </QueryClientProvider>,
  );
}

beforeEach(async () => {
  vi.clearAllMocks();
  await changeAppLanguage("en");
});

describe("run query identity", () => {
  it("scopes each read by provider or run id and by the authorization revision", () => {
    expect(latestSyncJobQuery(PROVIDER_ID, SCOPE_KEY).queryKey).toEqual([
      "sync",
      "latest-job",
      PROVIDER_ID,
      SCOPE_KEY,
    ]);
    expect(syncRunQuery("job-7", SCOPE_KEY).queryKey).toEqual([
      "sync",
      "job",
      "job-7",
      SCOPE_KEY,
    ]);
  });

  it("keeps the prefix the sync page invalidates", () => {
    const { queryKey } = latestSyncJobQuery(PROVIDER_ID, SCOPE_KEY);

    expect(queryKey.slice(0, 3)).toEqual(["sync", "latest-job", PROVIDER_ID]);
  });
});

describe("SyncSourceRuns history", () => {
  it("pages one provider, requests no run evidence per row, and returns from selection to the same page", async () => {
    apiMocks.GET.mockImplementation((path, options) => {
      if (path === "/api/v1/sync/jobs/{id}") return Promise.resolve({ data: RUN });
      if (path === "/api/v1/sync/jobs") {
        return Promise.resolve({ data: options.params.query.offset === 0 ? firstPage : secondPage });
      }
      throw new Error("Unexpected request");
    });
    renderRoutedHistory();

    const first = await screen.findByRole("link", { name: "Open run 1" });
    expect(first.getAttribute("href")).toContain("/runs/job-9");
    const second = screen.getByRole("link", { name: "Open run 2" });
    expect(second.getAttribute("href")).toContain("/runs/job-8");
    expect(screen.getByText("1–2 of 3")).toBeInTheDocument();
    expect(historyCalls()).toEqual([["/api/v1/sync/jobs", { params: { query: { provider_id: PROVIDER_ID, limit: 2, offset: 0 } } }]]);

    fireEvent.click(screen.getByRole("button", { name: "Go to page 2" }));
    const selected = await screen.findByRole("link", { name: "Open run 3" });
    expect(selected).toHaveAttribute("href", `/inventory/sync/${PROVIDER_ID}/runs/job-7?search=Fixture&runPage=2#origin`);
    expect(screen.getByText("3–3 of 3")).toBeInTheDocument();
    expect(historyCalls()).toHaveLength(2);
    expect(historyCalls()[1]).toEqual(["/api/v1/sync/jobs", { params: { query: { provider_id: PROVIDER_ID, limit: 2, offset: 2 } } }]);

    fireEvent.click(selected);
    expect(await screen.findByText("job-7")).toBeInTheDocument();
    const back = screen.getByRole("link", { name: sync.runsBack });
    expect(back).toHaveAttribute("href", `/inventory/sync/${PROVIDER_ID}/runs?search=Fixture&runPage=2#origin`);
    fireEvent.click(back);
    expect(await screen.findByRole("link", { name: "Open run 3" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Go to page 2" })).toHaveAttribute("aria-current", "page");
  });

  it("retains the exact total on an out-of-range page without calling it an empty history", async () => {
    apiMocks.GET.mockResolvedValueOnce({ data: { items: [], total: 3, limit: 2, offset: 4 } })
      .mockResolvedValueOnce({ data: secondPage });
    renderRuns({}, undefined, `/inventory/sync/${PROVIDER_ID}/runs?runPage=3`);

    expect(await screen.findByText(sync.runHistoryEmptyPage)).toBeInTheDocument();
    expect(screen.getByText("Total runs: 3")).toBeInTheDocument();
    expect(screen.queryByText(sync.runNone)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: sync.runHistoryLastPage }));
    expect(await screen.findByRole("link", { name: "Open run 3" })).toBeInTheDocument();
  });

  it("only presents an empty history after a successful page with a real zero total", async () => {
    apiMocks.GET.mockResolvedValue({ data: { items: [], total: 0, limit: 2, offset: 0 } });
    renderRuns();
    expect(await screen.findByText(sync.runNone)).toBeInTheDocument();
  });

  it.each([
    [new ApiError({ status: 404, message: "Not Found" }), sync.runHistoryLoadFailed],
    [new ApiError({ status: 404, code: "NOT_FOUND", message: "private provider description" }), sync.sourceDetail.notFound],
    [new ApiError({ status: 403, message: "Inventory access denied" }), sync.runDenied],
  ])("does not derive a total or empty state from a refused or unsupported request", async (error, message) => {
    apiMocks.GET.mockResolvedValue({ error });
    renderRuns();

    expect(await screen.findByRole("alert")).toHaveTextContent(message);
    expect(screen.queryByText(sync.runNone)).toBeNull();
    expect(screen.queryByRole("table")).toBeNull();
    expect(screen.queryByText(error.message, { exact: true })).toBeNull();
  });

  it("rejects a page without a reliable total rather than substituting zero", async () => {
    apiMocks.GET.mockResolvedValue({ data: { items: [], limit: 2, offset: 0 } });
    renderRuns();

    expect(await screen.findByText(sync.runHistoryLoadFailed)).toBeInTheDocument();
    expect(screen.queryByText(sync.runNone)).toBeNull();
  });

  it("retries a failed history read without displaying the API error", async () => {
    apiMocks.GET.mockResolvedValueOnce({ error: new ApiError({ status: 500, message: "database-only detail" }) })
      .mockResolvedValueOnce({ data: firstPage });
    renderRuns();

    expect(await screen.findByRole("alert")).toHaveTextContent(sync.runHistoryLoadFailed);
    expect(screen.queryByText("database-only detail")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: en.retry }));
    expect(await screen.findByRole("link", { name: "Open run 1" })).toBeInTheDocument();
  });

  it("does not expose a cached page from another provider or authorization revision", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    for (const [providerId, scope] of [[PROVIDER_ID, "other-scope"], [OTHER_PROVIDER_ID, SCOPE_KEY]]) {
      client.setQueryData(["sync", "jobs", providerId, scope, 2, 0], firstPage);
    }
    apiMocks.GET.mockReturnValue(new Promise(() => {}));
    renderRuns({}, client);

    expect(await screen.findByText(sync.runLoading)).toBeInTheDocument();
    expect(screen.queryByRole("table")).toBeNull();
  });

  it("drops rows and total from an earlier cache entry after READ is revoked", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(["sync", "jobs", PROVIDER_ID, SCOPE_KEY, 2, 0], firstPage);
    apiMocks.GET.mockResolvedValue({ error: new ApiError({ status: 403, message: "Revoked" }) });
    renderRuns({}, client);

    expect(await screen.findByRole("alert")).toHaveTextContent(sync.runDenied);
    expect(screen.queryByRole("table")).toBeNull();
    expect(screen.queryByText("1–2 of 3")).toBeNull();
  });
});

describe("SyncSourceRuns addressed run", () => {
  it("shows a run of this source with its mapping version and the runs back link", async () => {
    apiMocks.GET.mockResolvedValue({ data: RUN });
    const { runsHref } = renderRuns({ runId: "job-7" });

    expect(await screen.findByText("job-7")).toBeInTheDocument();
    expect(runState()).toBe("ready");
    expect(apiMocks.GET).toHaveBeenCalledWith("/api/v1/sync/jobs/{id}", {
      params: { path: { id: "job-7" } },
    });
    expect(screen.getByText("cfg-1:3")).toBeInTheDocument();
    expect(screen.getByText(sync.jobStatusRunning)).toBeInTheDocument();
    // `unknown` is a state the run reported, distinct from partial and absence.
    expect(coverageState()).toBe("unknown");
    expect(screen.getByText("0", { selector: "dd" })).toBeInTheDocument();
    expect(screen.getByText(sync.runTagMembershipsCommitted).nextElementSibling).toHaveTextContent("—");
    expect(screen.getByRole("link")).toHaveAttribute("href", runsHref);
  });

  it.each([
    ["none", sync.runCensusNone],
    ["unavailable", sync.sourceDetail.unknown],
  ])("keeps the census state %s separate from the run's coverage", async (state, label) => {
    apiMocks.GET.mockResolvedValue({ data: { ...RUN, census: { state } } });
    renderRuns({ runId: RUN.id });

    expect((await screen.findByText(sync.runCensus)).nextElementSibling).toHaveTextContent(label);
    expect(coverageState()).toBe("unknown");
    expect(document.querySelector("time")).toBeNull();
  });

  it("opens the run that recorded the full read without attributing it to the displayed run", async () => {
    const observedAt = "2026-01-12T00:02:00Z";
    const currentId = "e4a696dd-a2ea-49ea-9b73-a2d7ae8979d8";
    const census = { state: "confirmed", observation: {
      provider_id: PROVIDER_ID, mapping_version: RUN.mapping_version,
      observed_at: observedAt, run_id: RECORDING_RUN_ID,
    } };
    apiMocks.GET.mockImplementation((path, options) => {
      if (path === "/api/v1/sync/jobs/{id}") {
        const id = options.params.path.id;
        if (id === currentId) return Promise.resolve({ data: { ...RUN, id, census } });
        if (id === RECORDING_RUN_ID) return Promise.resolve({ data: {
          ...RUN, id, status: "completed", finished_at: observedAt, census,
          coverage: { state: "complete", reasons: [] },
        } });
      }
      throw new Error("Unexpected request");
    });
    const prefix = `/inventory/sync/${PROVIDER_ID}/runs/`;
    const context = "?search=Fixture&runPage=2#origin";
    renderRoutedHistory(`${prefix}${currentId}${context}`);

    const value = (await screen.findByText(sync.runCensus)).nextElementSibling;
    expect(value?.querySelector("time")).toHaveAttribute("datetime", observedAt);
    expect(value).not.toHaveTextContent(/fresh|stale/i);
    const link = screen.getByRole("link", { name: sync.runCensusOpenRun });
    expect(link).toHaveAttribute("href", `${prefix}${RECORDING_RUN_ID}${context}`);
    expect(historyCalls()).toHaveLength(1);
    fireEvent.click(link);
    expect(await screen.findByText(sync.runCensusThisRun)).toBeInTheDocument();
    expect(coverageState()).toBe("complete");
    expect(screen.queryByRole("link", { name: sync.runCensusOpenRun })).toBeNull();
    expect(historyCalls()).toHaveLength(2);
  });

  it.each([undefined, "not-a-run-id"])("withholds an observation without a valid recording run (%s)", async (runId) => {
    apiMocks.GET.mockResolvedValue({ data: {
      ...RUN, census: { state: "confirmed", observation: {
        provider_id: PROVIDER_ID, mapping_version: RUN.mapping_version,
        observed_at: "2026-01-12T00:02:00Z", run_id: runId,
      } },
    } });
    renderRuns({ runId: RUN.id });

    const value = (await screen.findByText(sync.runCensus)).nextElementSibling;
    expect(value).toHaveTextContent(sync.sourceDetail.unknown);
    expect(value?.querySelector("time, a")).toBeNull();
  });

  it.each([
    { provider_id: PROVIDER_ID, mapping_version: "cfg-1:2" },
    { provider_id: OTHER_PROVIDER_ID, mapping_version: RUN.mapping_version },
  ])("withholds historical reads from a different source or mapping ($provider_id / $mapping_version)", async (scope) => {
    apiMocks.GET.mockResolvedValue({ data: {
      ...RUN, census: { state: "confirmed", observation: {
        ...scope, observed_at: "2026-01-12T00:02:00Z", run_id: RECORDING_RUN_ID,
      } },
    } });
    renderRuns({ runId: RUN.id });

    const value = (await screen.findByText(sync.runCensus)).nextElementSibling;
    expect(value).toHaveTextContent(sync.sourceDetail.unknown);
    expect(value?.querySelector("time, a")).toBeNull();
  });

  it("does not derive coverage from status or render an invalid timestamp", async () => {
    apiMocks.GET.mockResolvedValue({ data: { ...RUN, started_at: "invalid timestamp", coverage: null } });
    renderRuns({ runId: RUN.id });

    expect((await screen.findByText(sync.runCoverage)).nextElementSibling).toHaveTextContent(sync.runCoverageNotReported);
    expect(screen.getByText(sync.runStartedAt).nextElementSibling).toHaveTextContent("—");
    expect(screen.queryByText(/invalid (date|timestamp)/i)).toBeNull();
  });

  it("refuses to show a run that belongs to another source", async () => {
    apiMocks.GET.mockResolvedValue({
      data: { ...RUN, provider_id: OTHER_PROVIDER_ID, stats: { extracted: 42 } },
    });
    const { runsHref } = renderRuns({ runId: "job-7" });

    await waitFor(() => expect(runState()).toBe("provider-mismatch"));
    expect(screen.queryByText("job-7")).toBeNull();
    expect(screen.queryByText("cfg-1:3")).toBeNull();
    expect(screen.queryByText("42")).toBeNull();
    expect(document.querySelector("[data-coverage-state]")).toBeNull();
    // The way back to this source's runs stays available.
    expect(screen.getByRole("link")).toHaveAttribute("href", runsHref);
  });

  it("keeps a missing run an error state instead of an empty one", async () => {
    apiMocks.GET.mockResolvedValue({
      error: new ApiError({ status: 404, code: "NOT_FOUND", message: "Sync job not found" }),
    });
    renderRuns({ runId: "job-x" });

    await waitFor(() => expect(runState()).toBe("not-found"));
    expect(screen.queryByText(/Sync job not found/)).toBeNull();
  });

  it("does not call a bare 404 on the by-id route a missing run", async () => {
    apiMocks.GET.mockResolvedValue({
      error: new ApiError({ status: 404, message: "Not Found" }),
    });
    renderRuns({ runId: "job-x" });

    await waitFor(() => expect(runState()).toBe("failed"));
  });
});
