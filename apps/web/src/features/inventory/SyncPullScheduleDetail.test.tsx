import { screen, waitFor } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";

import "@/shared/i18n";
import { changeAppLanguage } from "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import { ApiError } from "@/shared/api/client";
import SyncPullScheduleDetail from "./SyncPullScheduleDetail";
import type { SyncPullSchedule } from "./sync-api";

const apiMocks = vi.hoisted(() => ({
  getPullSchedule: vi.fn(),
}));

vi.mock("./sync-api", async (importOriginal) => ({
  ...(await importOriginal<Record<string, unknown>>()),
  getPullSchedule: apiMocks.getPullSchedule,
}));

const sync = en.inventory.sync;

const SCHEDULE_ID = "00000000-0000-4000-8000-000000000010";
const PROVIDER_ID = "01a0f419-0000-4000-8000-000000000001";
const MAPPING_REF = "aaaaaaaa-0000-4000-8000-000000000001:3";

const SCHEDULE: SyncPullSchedule = {
  id: SCHEDULE_ID,
  providerId: PROVIDER_ID,
  mappingRef: MAPPING_REF,
  cronExpression: "0 3 * * *",
  timezone: "Europe/Amsterdam",
  enabled: true,
  nextRunAt: "2026-06-03T01:00:00Z",
  lastRunAt: "2026-06-02T01:00:00Z",
};

function renderDetail(path = `/inventory/sync/pull-schedules/${SCHEDULE_ID}`): void {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[path]}>
        <Routes>
          <Route
            path="/inventory/sync/pull-schedules/:id"
            element={<SyncPullScheduleDetail />}
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

beforeEach(async () => {
  vi.clearAllMocks();
  await changeAppLanguage("en");
  apiMocks.getPullSchedule.mockResolvedValue(SCHEDULE);
});

describe("SyncPullScheduleDetail", () => {
  it("renders the schedule's own identity and timing fields", async () => {
    renderDetail();

    expect(await screen.findByText(SCHEDULE_ID)).toBeInTheDocument();
    expect(screen.getByRole("heading", { level: 1, name: sync.pullScheduleTitle })).toBeInTheDocument();
    expect(apiMocks.getPullSchedule).toHaveBeenCalledWith(SCHEDULE_ID);
    expect(screen.getByText(sync.pullScheduleId)).toBeInTheDocument();
    expect(screen.getByText(PROVIDER_ID)).toBeInTheDocument();
    expect(screen.getByText(MAPPING_REF)).toBeInTheDocument();
    expect(screen.getByText(SCHEDULE.cronExpression)).toBeInTheDocument();
    expect(screen.getByText(SCHEDULE.timezone)).toBeInTheDocument();
    expect(screen.getByText(sync.pullScheduleNextRun)).toBeInTheDocument();
    expect(screen.getByText(sync.pullScheduleLastRun)).toBeInTheDocument();
  });

  it("offers no write action on the read-only surface", async () => {
    renderDetail();

    await screen.findByText(SCHEDULE_ID);
    expect(screen.queryAllByRole("button")).toHaveLength(0);
    expect(screen.queryByRole("alertdialog")).toBeNull();
    const links = screen.getAllByRole("link");
    expect(links).toHaveLength(1);
    expect(links[0]).toHaveAttribute("href", "/inventory/sync");
    expect(links[0]).toHaveTextContent(sync.providersTab);
  });

  it("shows one generic unavailable state without leaking the backend error", async () => {
    apiMocks.getPullSchedule.mockRejectedValue(
      new ApiError({ status: 403, message: "FORBIDDEN: pull schedule principal" }),
    );
    renderDetail();

    expect(await screen.findByText(sync.pullScheduleUnavailable)).toBeInTheDocument();
    expect(screen.getByText(sync.pullScheduleUnavailableDescription)).toBeInTheDocument();
    expect(screen.queryByText(/FORBIDDEN/)).toBeNull();
    await waitFor(() => expect(apiMocks.getPullSchedule).toHaveBeenCalledWith(SCHEDULE_ID));
  });
});
