import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { MemoryRouter, Route, Routes } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { changeAppLanguage } from "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import { ApiError } from "@/shared/api/client";
import { AllPermissions } from "@/test/permissions";
import { render } from "@/test/pageChrome";
import SyncSourceDetail from "./SyncSourceDetail";
import type * as SyncApi from "./sync-api";
import { SYNC_SOURCE_SECTIONS } from "./syncSections";

const api = vi.hoisted(() => ({
  getProvider: vi.fn(),
  getLatestSyncJob: vi.fn(),
  validateProvider: vi.fn(),
}));
vi.mock("./sync-api", async (original) => ({
  ...await original<typeof SyncApi>(),
  ...api,
}));

const provider = {
  id: "92834059-c39f-4b2d-aaf2-b8494920b471",
  name: "Synthetic source",
  providerId: "netbox",
  enabled: false,
  config: {},
  secretFields: [],
};
const latestRun = {
  id: "cddb960e-05be-45d6-9a58-c43c0ee37582",
  status: "completed",
  stats: { extracted: 0 },
  coverage: { state: "partial", reasons: ["optional_namespace_withheld"] },
};
const { sourceDetail: copy, ...sync } = en.inventory.sync;

function renderOverview(id = provider.id) {
  render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <AllPermissions>
        <MemoryRouter initialEntries={[`/inventory/sync/${id}?search=Fixture&sourceEnabled=false#return`]}>
          <Routes>
            {SYNC_SOURCE_SECTIONS.map(({ path, value }) => (
              <Route key={value} path={path} element={<SyncSourceDetail section={value} />} />
            ))}
          </Routes>
        </MemoryRouter>
      </AllPermissions>
    </QueryClientProvider>,
  );
}

beforeEach(async () => {
  vi.resetAllMocks();
  await changeAppLanguage("en");
  api.getProvider.mockResolvedValue(provider);
  api.getLatestSyncJob.mockResolvedValue(latestRun);
});

describe("source overview", () => {
  it("loads the source by ID and preserves list context in section and back links", async () => {
    renderOverview();

    expect(await screen.findByRole("heading", { level: 1, name: provider.name })).toBeInTheDocument();
    expect(api.getProvider).toHaveBeenCalledWith(provider.id);
    expect(screen.getByRole("link", { name: copy.overview })).toHaveAttribute("aria-current", "page");
    expect(screen.getByRole("link", { name: copy.rules })).toHaveAttribute(
      "href", `/inventory/sync/${provider.id}/mappings?search=Fixture&sourceEnabled=false#return`,
    );
    expect(screen.getByRole("link", { name: sync.providersTab })).toHaveAttribute(
      "href", `/inventory/sync?search=Fixture&sourceEnabled=false&provider=${provider.id}#return`,
    );
  });

  it("does not infer connectivity, census or freshness from enabled and run coverage", async () => {
    renderOverview();

    expect(await screen.findByText(sync.runCoveragePartial)).toBeInTheDocument();
    expect(screen.getByText(en.disabled)).toBeInTheDocument();
    expect(screen.getByText(copy.checkUnknown)).toBeInTheDocument();
    expect(screen.getByText(copy.unknown)).toBeInTheDocument();
    expect(api.validateProvider).not.toHaveBeenCalled();
  });

  it("links the source overview to the run that read the named mapping version", async () => {
    const observedAt = "2026-01-12T00:02:00Z";
    const mappingVersion = "7007c8f9-bc2a-40ec-9d95-4d2c0a394145:2";
    const runId = "bdb70044-df33-4be9-ba35-9231b24f3378";
    api.getLatestSyncJob.mockResolvedValue({
      ...latestRun, census: { state: "confirmed", observedAt, mappingVersion, runId },
    });
    renderOverview();

    expect(await screen.findByText(sync.runCoveragePartial)).toBeInTheDocument();
    const value = screen.getByText(sync.runCensus).nextElementSibling;
    expect(value?.querySelector("time")).toHaveAttribute("datetime", observedAt);
    expect(value).toHaveTextContent(mappingVersion);
    expect(screen.getByRole("link", { name: sync.runCensusOpenRun })).toHaveAttribute(
      "href", `/inventory/sync/${provider.id}/runs/${runId}?search=Fixture&sourceEnabled=false#return`,
    );

    api.getLatestSyncJob.mockRejectedValueOnce(new ApiError({ status: 403, message: "read denied" }));
    fireEvent.click(screen.getByRole("button", { name: copy.refreshRun }));
    expect(await screen.findByText(copy.readForbidden)).toBeInTheDocument();
    expect(value).toHaveTextContent(copy.unknown);
    expect(value?.querySelector("time, a")).toBeNull();
  });

  it("marks a cached run stale after a failed refresh but drops it after denial", async () => {
    renderOverview();
    const runLink = await screen.findByRole("link", { name: sync.jobStatusCompleted });
    api.getLatestSyncJob.mockRejectedValueOnce(new ApiError({ status: 500, message: "database detail" }));

    fireEvent.click(screen.getByRole("button", { name: copy.refreshRun }));
    expect(await screen.findByText(copy.staleRun)).toBeInTheDocument();
    expect(runLink).toBeInTheDocument();
    expect(screen.queryByText("database detail")).toBeNull();

    api.getLatestSyncJob.mockRejectedValueOnce(new ApiError({ status: 403, message: "access revoked" }));
    fireEvent.click(screen.getByRole("button", { name: en.retry }));
    expect(await screen.findByText(copy.readForbidden)).toBeInTheDocument();
    expect(screen.queryByText(copy.staleRun)).toBeNull();
    expect(screen.queryByRole("link", { name: sync.jobStatusCompleted })).toBeNull();
  });

  it.each([
    [403, undefined, copy.readForbidden],
    [404, "NOT_FOUND", copy.notFound],
    [404, undefined, copy.loadFailed],
    [500, undefined, copy.loadFailed],
  ])("distinguishes source read rejection %s %s from empty runs", async (status, code, title) => {
    api.getProvider.mockRejectedValue(new ApiError({ status, code, message: "backend-only detail" }));
    renderOverview();

    expect(await screen.findByRole("alert")).toHaveTextContent(title);
    expect(screen.queryByText("backend-only detail")).toBeNull();
    expect(screen.queryByRole("navigation", { name: copy.sections })).toBeNull();
    expect(api.getLatestSyncJob).not.toHaveBeenCalled();
  });

  it("does not request a provider for a malformed source ID", async () => {
    renderOverview("not-a-uuid");
    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent(copy.notFound));
    expect(api.getProvider).not.toHaveBeenCalled();
  });
});
