import { beforeEach, describe, expect, it, vi } from "vitest";

const apiMocks = vi.hoisted(() => ({
  DELETE: vi.fn(),
  GET: vi.fn(),
  POST: vi.fn(),
  PATCH: vi.fn(),
}));

vi.mock("@/shared/api/client", async (importOriginal) => {
  const actual = await importOriginal<Record<string, unknown>>();
  return {
    ...actual,
    apiClient: apiMocks,
    unwrap: (result: { data?: unknown; error?: unknown }) => {
      if (result.error) {
        if (result.error instanceof Error) throw result.error;
        throw new Error(typeof result.error === "string" ? result.error : "API mock error");
      }
      return result.data;
    },
  };
});

import { ApiError } from "@/shared/api/client";
import {
  getLatestSyncJob,
  getProvider,
  getSyncJob,
  listProviders,
  updateProvider,
  validateProvider,
} from "./sync-api";

const SOURCE = {
  id: "01a0f419-0000-4000-8000-000000000001",
  name: "Printum NetBox",
  provider_type: "netbox",
  config: { base_url: "http://172.31.0.1:18001" },
  is_enabled: true,
  secret_fields: [{ field_key: "api_token", has_value: true, enabled: true }],
};

beforeEach(() => {
  Object.values(apiMocks).forEach((mock) => mock.mockReset());
});

describe("listProviders projection", () => {
  it("maps secret-field presence and never invents transport state", async () => {
    apiMocks.GET.mockResolvedValue({
      data: { items: [SOURCE], total: 1, limit: 25, offset: 0 },
    });

    const page = await listProviders({ limit: 25, offset: 0 });
    const provider = page.items[0];

    expect(provider?.secretFields).toEqual([
      { fieldKey: "api_token", hasValue: true, enabled: true },
    ]);
    // The wire carries no per-provider status/last-sync/last-error; the UI must
    // not fabricate them.
    expect(provider).not.toHaveProperty("status");
    expect(provider).not.toHaveProperty("lastSync");
    expect(provider).not.toHaveProperty("lastError");
  });
});

describe("getProvider", () => {
  it("does not substitute a different source for the requested ID", async () => {
    const requested = "92834059-c39f-4b2d-aaf2-b8494920b471";
    apiMocks.GET.mockResolvedValue({ data: SOURCE });

    await expect(getProvider(requested)).rejects.toThrow("Invalid sync source response");
    expect(apiMocks.GET).toHaveBeenCalledWith("/api/v1/providers/{id}", {
      params: { path: { id: requested } },
    });
  });
});

describe("updateProvider", () => {
  it("sends only the provided config patch so the backend merge keeps the stored token", async () => {
    apiMocks.PATCH.mockResolvedValue({ data: SOURCE });

    await updateProvider(SOURCE.id, { config: { base_url: "http://new.example.com" } });

    expect(apiMocks.PATCH).toHaveBeenCalledWith("/api/v1/providers/{id}", {
      params: { path: { id: SOURCE.id } },
      body: {
        name: undefined,
        config: { base_url: "http://new.example.com" },
        is_enabled: undefined,
      },
    });
  });
});

describe("getLatestSyncJob", () => {
  it("projects the latest job from the bounded provider-scoped endpoint", async () => {
    apiMocks.GET.mockResolvedValue({
      data: {
        id: "job-1",
        status: "completed",
        started_at: "2026-02-01T00:00:00Z",
        finished_at: "2026-02-01T00:01:00Z",
        stats: { created: 3 },
      },
    });

    const job = await getLatestSyncJob(SOURCE.id);

    expect(apiMocks.GET).toHaveBeenCalledWith("/api/v1/sync/jobs/latest", {
      params: { query: { provider_id: SOURCE.id } },
    });
    expect(job).toEqual({
      id: "job-1",
      status: "completed",
      startedAt: "2026-02-01T00:00:00Z",
      finishedAt: "2026-02-01T00:01:00Z",
      stats: { created: 3 },
    });
  });

  it("treats the API's own not-found answer as an empty state, not a failure", async () => {
    apiMocks.GET.mockResolvedValue({
      error: new ApiError({
        status: 404,
        code: "NOT_FOUND",
        message: "No sync job for provider",
      }),
    });

    await expect(getLatestSyncJob(SOURCE.id)).resolves.toBeNull();
  });

  it("keeps a bare 404 an error, so a runtime without the route is not read as an empty history", async () => {
    apiMocks.GET.mockResolvedValue({
      error: new ApiError({ status: 404, message: "Not Found" }),
    });

    await expect(getLatestSyncJob(SOURCE.id)).rejects.toBeInstanceOf(ApiError);
  });
});

describe("run coverage projection", () => {
  it("carries the state and reasons the run persisted, and a real zero", async () => {
    apiMocks.GET.mockResolvedValue({
      data: {
        id: "job-1",
        status: "completed",
        started_at: "2026-02-01T00:00:00Z",
        finished_at: "2026-02-01T00:01:00Z",
        stats: { extracted: 0 },
        coverage: { state: "partial", reasons: ["access_denied", "read_not_completed"] },
      },
    });

    const job = await getLatestSyncJob(SOURCE.id);

    expect(job?.coverage).toEqual({
      state: "partial",
      reasons: ["access_denied", "read_not_completed"],
    });
    expect(job?.stats).toEqual({ extracted: 0 });
  });

  it("leaves a run without coverage unreported instead of calling it unknown", async () => {
    apiMocks.GET.mockResolvedValue({
      data: { id: "job-1", status: "completed", stats: {} },
    });

    const job = await getLatestSyncJob(SOURCE.id);

    expect(job?.coverage).toBeUndefined();
  });

  it("rejects a coverage value outside the closed vocabulary", async () => {
    apiMocks.GET.mockResolvedValue({
      data: {
        id: "job-1",
        status: "completed",
        stats: {},
        coverage: { state: "mostly", reasons: [] },
      },
    });

    await expect(getLatestSyncJob(SOURCE.id)).rejects.toThrow(/coverage/);
  });
});

describe("getSyncJob", () => {
  it("reads one run by id together with its owning provider and coverage", async () => {
    apiMocks.GET.mockResolvedValue({
      data: {
        id: "job-7",
        provider_id: SOURCE.id,
        mapping_version: "cfg-1:3",
        status: "completed",
        started_at: "2026-02-01T00:00:00Z",
        finished_at: "2026-02-01T00:02:00Z",
        stats: { committed: 0 },
        coverage: { state: "complete", reasons: [] },
      },
    });

    const run = await getSyncJob("job-7");

    expect(apiMocks.GET).toHaveBeenCalledWith("/api/v1/sync/jobs/{id}", {
      params: { path: { id: "job-7" } },
    });
    expect(run).toMatchObject({
      id: "job-7",
      providerId: SOURCE.id,
      mappingVersion: "cfg-1:3",
      status: "completed",
      coverage: { state: "complete", reasons: [] },
    });
    expect(run.stats).toEqual({ committed: 0 });
  });

  it("keeps a missing run an error instead of an empty result", async () => {
    apiMocks.GET.mockResolvedValue({
      error: new ApiError({ status: 404, code: "NOT_FOUND", message: "Sync job not found" }),
    });

    await expect(getSyncJob("job-x")).rejects.toBeInstanceOf(ApiError);
  });

  it("does not display a different run under the requested run ID", async () => {
    apiMocks.GET.mockResolvedValue({
      data: { id: "different-job", status: "completed", provider_id: SOURCE.id, mapping_version: "cfg-1:3" },
    });

    await expect(getSyncJob("job-7")).rejects.toThrow("Invalid sync run response");
  });
});

describe("validateProvider", () => {
  it("confirms the connection only on an explicit successful validation", async () => {
    apiMocks.POST.mockResolvedValue({
      data: { id: SOURCE.id, provider_type: "netbox", valid: true },
    });

    await expect(validateProvider(SOURCE.id)).resolves.toMatchObject({ ok: true });
  });

  it("does not report a 200 without `valid` as reachable", async () => {
    apiMocks.POST.mockResolvedValue({
      data: { id: SOURCE.id, provider_type: "netbox" },
    });

    const result = await validateProvider(SOURCE.id);

    expect(result.ok).toBe(false);
  });
});
