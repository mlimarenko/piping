import { beforeEach, expect, it, vi } from "vitest";
import type * as Client from "@/shared/api/client";

const client = vi.hoisted(() => ({
  GET: vi.fn(),
  POST: vi.fn(),
  PUT: vi.fn(),
  DELETE: vi.fn(),
}));

vi.mock("@/shared/api/client", async (original) => ({
  ...(await original<typeof Client>()),
  apiClient: client,
}));

import {
  createTargetRule,
  deleteTargetRule,
  getTargetRule,
  listAllTargetRules,
  listTargetRules,
  previewTargetRule,
  updateTargetRule,
  type TargetRule,
} from "./api";

const rule: TargetRule = {
  id: "rule-1",
  enabled: true,
  canonical_match: { kind: ["device"], status: ["active"] },
  profile_ids: ["profile-1"],
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
};

const secondRule: TargetRule = { ...rule, id: "rule-2", profile_ids: ["profile-2"] };

beforeEach(() => {
  vi.clearAllMocks();
});

it("lists one target-rule page with the caller's limit and offset", async () => {
  client.GET.mockResolvedValue({
    data: { items: [rule], total: 1, limit: 25, offset: 50 },
  });

  const page = await listTargetRules({ limit: 25, offset: 50 });

  expect(client.GET).toHaveBeenCalledWith("/api/v1/monitoring/target-rules", {
    params: { query: { limit: 25, offset: 50 } },
  });
  expect(page.items).toEqual([rule]);
});

it("reads every target rule by paging to completion", async () => {
  client.GET
    .mockResolvedValueOnce({ data: { items: [rule], total: 2, limit: 200, offset: 0 } })
    .mockResolvedValueOnce({ data: { items: [secondRule], total: 2, limit: 200, offset: 1 } });

  const rules = await listAllTargetRules();

  expect(rules).toEqual([rule, secondRule]);
  expect(client.GET.mock.calls.map(([, init]) => init.params.query)).toEqual([
    { limit: 200, offset: 0 },
    { limit: 200, offset: 1 },
  ]);
});

it("reads one target rule by id", async () => {
  client.GET.mockResolvedValue({ data: rule });

  await expect(getTargetRule("rule-1")).resolves.toEqual(rule);
  expect(client.GET).toHaveBeenCalledWith("/api/v1/monitoring/target-rules/{id}", {
    params: { path: { id: "rule-1" } },
  });
});

it("creates a target rule and passes the explicit zero-match opt-in", async () => {
  client.POST.mockResolvedValue({ data: rule });
  const body = {
    enabled: true,
    match: { kind: ["device"] },
    profile_ids: ["profile-1"],
    allow_empty: true,
  };

  await expect(createTargetRule(body)).resolves.toEqual(rule);
  expect(client.POST).toHaveBeenCalledWith("/api/v1/monitoring/target-rules", { body });
  expect(client.POST.mock.calls[0]?.[1]?.body).toMatchObject({ allow_empty: true });
});

it("replaces a target rule by id", async () => {
  client.PUT.mockResolvedValue({ data: rule });
  const body = { enabled: false, match: { status: ["active"] }, profile_ids: [] };

  await expect(updateTargetRule("rule-1", body)).resolves.toEqual(rule);
  expect(client.PUT).toHaveBeenCalledWith("/api/v1/monitoring/target-rules/{id}", {
    params: { path: { id: "rule-1" } },
    body,
  });
});

it("deletes a target rule by id", async () => {
  client.DELETE.mockResolvedValue({ data: undefined });

  await deleteTargetRule("rule-1");

  expect(client.DELETE).toHaveBeenCalledWith("/api/v1/monitoring/target-rules/{id}", {
    params: { path: { id: "rule-1" } },
  });
});

it("previews a draft rule with paging, host filter and cancellation", async () => {
  const controller = new AbortController();
  client.POST.mockResolvedValue({
    data: {
      canonical_match: { kind: ["device"] },
      has_more: false,
      hosts: [],
      limit: 10,
      matched_host_count: 0,
      offset: 0,
      scan_limit: 1000,
      scrape_eligible_host_count: 0,
      target_budget: 1000,
      target_count: 0,
    },
  });
  const body = { enabled: true, match: { kind: ["device"] }, profile_ids: ["profile-1"] };

  await previewTargetRule(body, { host_id: "host-1", limit: 10, offset: 0 }, controller.signal);

  expect(client.POST).toHaveBeenCalledWith("/api/v1/monitoring/target-rules/preview", {
    params: { query: { host_id: "host-1", limit: 10, offset: 0 } },
    body,
    signal: controller.signal,
  });
});
