import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import { ApiError } from "@/shared/api/client";
import { AllPermissions } from "@/test/permissions";
import { makePermissions } from "@/test/permissionsValue";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import { useState } from "react";
import type * as Api from "./api";
import type * as InventoryApi from "@/features/inventory/api";
import TargetRuleEditor from "./TargetRuleEditor";

const api = vi.hoisted(() => ({
  previewTargetRule: vi.fn(),
  createTargetRule: vi.fn(),
  updateTargetRule: vi.fn(),
  getTargetRule: vi.fn(),
  listAllProfiles: vi.fn(),
}));
vi.mock("./api", async (original) => ({ ...(await original<typeof Api>()), ...api }));

const inventory = vi.hoisted(() => ({ listResources: vi.fn(), getResource: vi.fn() }));
vi.mock("@/features/inventory/api", async (original) => ({
  ...(await original<typeof InventoryApi>()),
  ...inventory,
}));

const PROFILE_ID = "22222222-2222-4222-8222-222222222222";
const DOCKER_TAG = "33333333-3333-4333-8333-333333333333";
const REDIS_TAG = "44444444-4444-4444-8444-444444444444";
const RULE_ID = "55555555-5555-4555-8555-555555555555";

const profile: Api.MonitoringProfile = {
  id: PROFILE_ID,
  name: "Baseline",
  slug: "baseline",
  enabled: true,
  item_count: 1,
  assignment_count: 0,
  items: [],
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
};

const savedRule: Api.TargetRule = {
  id: RULE_ID,
  canonical_match: { tag_ids: [DOCKER_TAG] },
  enabled: true,
  profile_ids: [PROFILE_ID],
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
};

function previewOf(matchedHosts: number): Api.TargetRulePreview {
  return {
    canonical_match: { tag_ids: [DOCKER_TAG] },
    matched_host_count: matchedHosts,
    scrape_eligible_host_count: matchedHosts,
    target_count: matchedHosts,
    hosts:
      matchedHosts > 0
        ? [
            {
              host_id: "66666666-6666-4666-8666-666666666666",
              host_name: "node-1",
              kind: "device",
              status: "active",
              matched: true,
              scrape_eligible: true,
              reason: null,
              target_count: 1,
              targets: ["node-1:9100"],
              explain: { fields: [{ field: "tag_ids", matched_values: [DOCKER_TAG] }] },
            },
          ]
        : [],
    limit: 20,
    offset: 0,
    has_more: false,
    scan_limit: 5000,
    target_budget: 20000,
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((settle) => {
    resolve = settle;
  });
  return { promise, resolve };
}

function mount() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  render(
    <QueryClientProvider client={client}>
      <AllPermissions>
        <MemoryRouter initialEntries={["/observability/rules/new"]}>
          <Routes>
            <Route path="/observability/rules/new" element={<TargetRuleEditor />} />
            <Route path="/observability/rules/:id/edit" element={<TargetRuleEditor />} />
          </Routes>
        </MemoryRouter>
      </AllPermissions>
    </QueryClientProvider>,
  );
}

async function pickProfile() {
  const trigger = await screen.findByRole("combobox", { name: "Profiles" });
  fireEvent.click(trigger);
  fireEvent.click(await screen.findByText("Baseline"));
  // MultiSelect keeps its panel open after toggling; close it so the option
  // label does not duplicate the chip text in assertions.
  fireEvent.click(trigger);
}

async function addTag(name: string) {
  fireEvent.click(screen.getByRole("combobox", { name: "Tags" }));
  fireEvent.click(await screen.findByText(name));
}

function saveButton() {
  return screen.getByRole("button", { name: "Create" });
}

beforeEach(async () => {
  await i18n.changeLanguage("en");
  vi.clearAllMocks();
  api.listAllProfiles.mockResolvedValue([profile]);
  api.createTargetRule.mockResolvedValue(savedRule);
  api.previewTargetRule.mockResolvedValue(previewOf(2));
  inventory.listResources.mockResolvedValue({
    items: [
      { id: DOCKER_TAG, name: "docker" },
      { id: REDIS_TAG, name: "redis" },
    ],
    total: 2,
    limit: 50,
    offset: 0,
  });
  inventory.getResource.mockImplementation((_entity: string, id: string) => Promise.resolve({
    id,
    name: id === DOCKER_TAG ? "docker" : "redis",
  }));
});

describe("target rule editor", () => {
  it("shows no Save when the write action is missing", () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(
      <QueryClientProvider client={client}>
        <PermissionsContext.Provider value={makePermissions((action, resource, scope) =>
          action === "READ" && resource === "MONITORING" && scope === "entry")}>
          <MemoryRouter initialEntries={["/observability/rules/new"]}>
            <Routes>
              <Route path="/observability/rules/new" element={<TargetRuleEditor />} />
            </Routes>
          </MemoryRouter>
        </PermissionsContext.Provider>
      </QueryClientProvider>,
    );
    expect(screen.queryByRole("button", { name: "Create" })).not.toBeInTheDocument();
    expect(api.createTargetRule).not.toHaveBeenCalled();
  });

  it("removes the Save affordance when the write action is revoked while open", async () => {
    function Harness() {
      const [granted, setGranted] = useState(true);
      return <PermissionsContext.Provider value={makePermissions((action, resource, scope) =>
        action === "CREATE" && resource === "MONITORING" && scope === "entry" ? granted : false)}>
        <button type="button" onClick={() => setGranted(false)}>revoke</button>
        <MemoryRouter initialEntries={["/observability/rules/new"]}>
          <Routes>
            <Route path="/observability/rules/new" element={<TargetRuleEditor />} />
          </Routes>
        </MemoryRouter>
      </PermissionsContext.Provider>;
    }
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(<QueryClientProvider client={client}><Harness /></QueryClientProvider>);
    await screen.findByRole("button", { name: "Create" });
    fireEvent.click(screen.getByRole("button", { name: "revoke" }));
    await waitFor(() => expect(screen.queryByRole("button", { name: "Create" })).not.toBeInTheDocument());
    expect(api.createTargetRule).not.toHaveBeenCalled();
  });

  it("previews the draft before saving and submits the chosen tag UUID", async () => {
    const pending = deferred<Api.TargetRulePreview>();
    api.previewTargetRule.mockReturnValueOnce(pending.promise);
    mount();
    await addTag("docker");
    await pickProfile();

    await waitFor(() => expect(api.previewTargetRule).toHaveBeenCalledTimes(1));
    expect(api.previewTargetRule.mock.calls[0]?.[0]).toMatchObject({
      match: { tag_ids: [DOCKER_TAG] },
      enabled: true,
      profile_ids: [PROFILE_ID],
    });
    // No save is offered while the current draft has no authoritative preview.
    expect(api.createTargetRule).not.toHaveBeenCalled();
    expect(saveButton()).toBeDisabled();

    pending.resolve(previewOf(2));
    await waitFor(() => expect(saveButton()).toBeEnabled());
    fireEvent.click(saveButton());
    await waitFor(() =>
      expect(api.createTargetRule).toHaveBeenCalledWith({
        match: { tag_ids: [DOCKER_TAG] },
        enabled: true,
        profile_ids: [PROFILE_ID],
        allow_empty: false,
      }),
    );
    // The submitted predicate carries the inventory tag UUID, never its name.
    expect(JSON.stringify(api.createTargetRule.mock.calls[0]?.[0])).not.toContain('"docker"');
  });

  it("ignores a late preview of an older draft and keeps the current draft unauthorised", async () => {
    const older = deferred<Api.TargetRulePreview>();
    const current = deferred<Api.TargetRulePreview>();
    api.previewTargetRule
      .mockReturnValueOnce(older.promise)
      .mockReturnValueOnce(current.promise)
      .mockResolvedValue(previewOf(3));

    mount();
    await pickProfile();
    await waitFor(() => expect(api.previewTargetRule).toHaveBeenCalledTimes(1));

    await addTag("docker");
    await waitFor(() => expect(api.previewTargetRule).toHaveBeenCalledTimes(2));
    expect(api.previewTargetRule.mock.calls[1]?.[0]).toMatchObject({
      match: { tag_ids: [DOCKER_TAG] },
    });

    // The older draft resolved with an exact zero. It must not publish counts,
    // a zero-match confirmation or save authority for the newer draft.
    older.resolve(previewOf(0));
    await waitFor(() =>
      expect(screen.getByText("Matching the current draft…")).toBeVisible(),
    );
    expect(screen.queryByRole("checkbox")).not.toBeInTheDocument();
    expect(saveButton()).toBeDisabled();
    expect(screen.queryByText("Matched hosts")).not.toBeInTheDocument();

    current.resolve(previewOf(4));
    await waitFor(() => expect(saveButton()).toBeEnabled());
    fireEvent.click(saveButton());
    await waitFor(() =>
      expect(api.createTargetRule).toHaveBeenCalledWith(
        expect.objectContaining({ match: { tag_ids: [DOCKER_TAG] }, allow_empty: false }),
      ),
    );
  });

  it("accepts allow_empty only after the same draft previews zero, and resets on an edit", async () => {
    api.previewTargetRule.mockResolvedValue(previewOf(0));
    mount();
    await pickProfile();

    const confirmation = await screen.findByRole("checkbox");
    expect(confirmation).not.toBeChecked();
    expect(saveButton()).toBeDisabled();
    fireEvent.click(confirmation);
    await waitFor(() => expect(saveButton()).toBeEnabled());

    // Any edit withdraws the confirmation and the preview authority it was
    // granted against, even though the new draft still previews zero.
    await addTag("docker");
    await waitFor(() => expect(saveButton()).toBeDisabled());
    const reset = await screen.findByRole("checkbox");
    expect(reset).not.toBeChecked();
    expect(saveButton()).toBeDisabled();

    fireEvent.click(reset);
    await waitFor(() => expect(saveButton()).toBeEnabled());
    fireEvent.click(saveButton());
    await waitFor(() =>
      expect(api.createTargetRule).toHaveBeenCalledWith(
        expect.objectContaining({
          match: { tag_ids: [DOCKER_TAG] },
          allow_empty: true,
        }),
      ),
    );
  });

  it("keeps chips and profile selection when the preview fails", async () => {
    api.previewTargetRule.mockRejectedValue(
      new ApiError({ status: 0, message: "synthetic network failure" }),
    );
    mount();
    await pickProfile();
    await addTag("docker");

    expect(
      await screen.findByText("Could not complete the request. Your draft is kept."),
    ).toBeVisible();
    expect(screen.getByText("Baseline")).toBeVisible();
    expect(within(screen.getByRole("list", { name: "Tags" })).getByText("docker")).toBeVisible();
    expect(saveButton()).toBeDisabled();
    expect(api.createTargetRule).not.toHaveBeenCalled();
  });

  it("keeps the draft after a refused save, never sends the raw backend message and re-previews", async () => {
    api.createTargetRule.mockRejectedValue(
      new ApiError({ status: 400, message: "backend says: matches no host visible to this caller" }),
    );
    mount();
    await addTag("docker");
    await pickProfile();
    await waitFor(() => expect(saveButton()).toBeEnabled());
    fireEvent.click(saveButton());

    await waitFor(() => expect(api.createTargetRule).toHaveBeenCalledTimes(1));
    expect(api.createTargetRule.mock.calls[0]?.[0]).toMatchObject({ allow_empty: false });
    expect(
      await screen.findByText(
        "The server rejected this rule. Your draft is kept; review the fields and the fresh preview.",
      ),
    ).toBeVisible();
    expect(screen.queryByText(/backend says/)).not.toBeInTheDocument();
    expect(screen.getByText("Baseline")).toBeVisible();
    expect(within(screen.getByRole("list", { name: "Tags" })).getByText("docker")).toBeVisible();

    // A refused write re-evaluates the unchanged draft before another attempt.
    await waitFor(() => expect(api.previewTargetRule.mock.calls.length).toBeGreaterThanOrEqual(2));
  });

  it("withdraws a zero-match confirmation when the server refuses the save", async () => {
    api.previewTargetRule.mockResolvedValue(previewOf(0));
    api.createTargetRule.mockRejectedValue(
      new ApiError({ status: 400, message: "inventory changed since the preview" }),
    );
    mount();
    await pickProfile();

    fireEvent.click(await screen.findByRole("checkbox"));
    await waitFor(() => expect(saveButton()).toBeEnabled());
    fireEvent.click(saveButton());
    await waitFor(() =>
      expect(api.createTargetRule).toHaveBeenCalledWith(
        expect.objectContaining({ allow_empty: true }),
      ),
    );

    // The refused rule is not silently re-authorized: the confirmation is
    // withdrawn and a fresh preview of the unchanged draft must resolve first.
    const reset = await screen.findByRole("checkbox");
    await waitFor(() => expect(reset).not.toBeChecked());
    await waitFor(() => expect(saveButton()).toBeDisabled());
    await waitFor(() => expect(api.previewTargetRule.mock.calls.length).toBeGreaterThanOrEqual(2));
  });
});
