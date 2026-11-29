import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter, Route, Routes } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError } from "@/shared/api/client";
import { changeAppLanguage } from "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import ru from "@/shared/i18n/locales/ru";
import { AllPermissions } from "@/test/permissions";
import { render } from "@/test/pageChrome";
import SyncSourceDiscrepancies from "./SyncSourceDiscrepancies";
import type * as SyncApi from "./sync-api";

const api = vi.hoisted(() => ({
  listSyncConflicts: vi.fn(),
  getSyncConflict: vi.fn(),
  previewSyncConflict: vi.fn(),
  decideSyncConflict: vi.fn(),
}));
vi.mock("./sync-api", async (original) => ({
  ...await original<typeof SyncApi>(),
  ...api,
}));

const copy = en.inventory.sync.discrepancy;

const providerId = "92834059-c39f-4b2d-aaf2-b8494920b471";
const domainId = "0f0e0d0c-0b0a-4009-8007-000000000001";
const conflictId = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const localId = "12345678-1234-4234-8234-123456789012";
const conflict = {
  id: conflictId,
  domain_id: domainId,
  provider_name: "Synthetic source",
  source_entity: "dcim.devices",
  local_id: localId,
  reason: "manual_conflict",
  observation_revision: 7,
  mapping_fingerprint: "fp-7",
  resolved: false,
  decision_command_id: null,
  created_at: "2026-11-28T10:00:00Z",
};
const detail = {
  conflict,
  baseline: [
    { field: "description", localPresent: true, local: "old description", remotePresent: true, remote: "old description" },
    { field: "serial", localPresent: true, local: "SN-1", remotePresent: false, remote: null },
  ],
  observation: [
    { field: "name", localPresent: true, local: "edge-01", remotePresent: true, remote: "edge-1" },
    { field: "serial", localPresent: true, local: "SN-1", remotePresent: false, remote: null },
    { field: "description", localPresent: false, local: null, remotePresent: true, remote: "old description" },
    { field: "asset_tag", localPresent: true, local: null, remotePresent: false, remote: null },
    { field: "credentials", localPresent: true, local: "super-secret", remotePresent: true, remote: "super-secret", masked: true },
    { field: "unreported" },
  ],
  active_mapping: "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff:3",
  bindingExists: true,
  externalId: "ext-42",
  unsupportedDecision: false,
  state: { revision: 7, local_generation: 2, lifecycle: "active" },
  allowed_decisions: ["rebaseline", "keep_local"],
  refused_decisions: [
    { decision: "unlink", code: "LINK_AUTHORITY_REQUIRED" },
    { decision: "keep_remote", code: "CANONICAL_LOCAL_APPLY_NOT_IN_SCOPE" },
    { decision: "confirm_delete", code: "CONDITIONAL_DELETE_UNAVAILABLE" },
  ],
  preview_token: "tok-1",
};
const preview = {
  conflict_id: conflictId,
  reason: "manual_conflict",
  observation_revision: 7,
  mapping_fingerprint: "fp-7",
  ceilings: { read: true, write: true, delete: false, link: false },
  allowed_decisions: ["rebaseline", "keep_local"],
  refused_decisions: detail.refused_decisions,
  observation: detail.observation,
  preview_token: "tok-1",
  unsupportedDecision: false,
};
const otherConflict = {
  ...conflict,
  id: "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff",
  source_entity: "dcim.sites",
};

function renderSection(
  entry = `/inventory/sync/${providerId}/discrepancies`,
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } }),
) {
  return render(
    <QueryClientProvider client={client}>
      <AllPermissions>
        <MemoryRouter initialEntries={[entry]}>
          <Routes>
            <Route
              path="/inventory/sync/:providerId/discrepancies"
              element={<SyncSourceDiscrepancies providerId={providerId} />}
            />
          </Routes>
        </MemoryRouter>
      </AllPermissions>
    </QueryClientProvider>,
  );
}

async function openConflict() {
  const row = await screen.findByRole("button", { name: /dcim\.devices/ });
  fireEvent.click(row);
  await screen.findByRole("region", { name: copy.selectedTitle });
}

async function chooseRebaseline() {
  const radio = await screen.findByRole("radio", { name: copy.decisionRebaseline });
  fireEvent.click(radio);
  return radio;
}

async function submitDecision(label: string) {
  fireEvent.click(await screen.findByRole("radio", { name: label }));
  fireEvent.click(screen.getByRole("button", { name: copy.apply }));
  const dialog = await screen.findByRole("alertdialog");
  fireEvent.click(within(dialog).getByRole("button", { name: copy.apply }));
}

function deferred<T>() {
  let resolve: (value: T) => void = () => {};
  let reject: (reason?: unknown) => void = () => {};
  const promise = new Promise<T>((done, fail) => { resolve = done; reject = fail; });
  return { promise, resolve, reject };
}

beforeEach(async () => {
  vi.resetAllMocks();
  await changeAppLanguage("en");
  api.listSyncConflicts.mockResolvedValue([conflict]);
  api.getSyncConflict.mockResolvedValue(detail);
  api.previewSyncConflict.mockResolvedValue(preview);
});

describe("source discrepancies", () => {
  it("scopes the list to the source transport and renders the recorded provenance", async () => {
    renderSection();

    expect(await screen.findByText(copy.reasonManualConflict)).toBeInTheDocument();
    expect(api.listSyncConflicts).toHaveBeenCalledWith({
      providerId,
      resolved: false,
      limit: 25,
      offset: 0,
    }, expect.anything());

    await openConflict();
    expect(api.getSyncConflict).toHaveBeenCalledWith(providerId, conflictId, expect.anything());
    await waitFor(() => expect(api.previewSyncConflict).toHaveBeenCalledWith(providerId, conflictId, expect.anything()));
    expect(screen.getByText("ext-42")).toBeInTheDocument();
    expect(screen.getByText(localId)).toBeInTheDocument();
    expect(screen.getAllByText("dcim.devices").length).toBeGreaterThanOrEqual(1);
    expect(screen.getByText(copy.runNotRecorded)).toBeInTheDocument();
  });

  it("shows missing, cleared, null, hidden and unknown field evidence without masked values", async () => {
    renderSection();
    await openConflict();

    expect(await screen.findByText(copy.fieldCleared)).toBeInTheDocument();
    expect(screen.getAllByText(copy.fieldMissing).length).toBeGreaterThanOrEqual(2);
    expect(screen.getAllByText(copy.fieldMasked).length).toBeGreaterThanOrEqual(2);
    expect(screen.getAllByText(copy.fieldUnknown).length).toBeGreaterThanOrEqual(2);
    expect(screen.getByText("null")).toBeInTheDocument();
    expect(screen.getByText("edge-01")).toBeInTheDocument();
    expect(screen.getByText("edge-1")).toBeInTheDocument();
    expect(screen.queryByText("super-secret")).toBeNull();
  });

  it("compares both recorded baseline sides only for observed fields and distinguishes absence", async () => {
    api.getSyncConflict.mockResolvedValue({
      ...detail,
      baseline: [
        { field: "different", localPresent: true, local: "base-local", remotePresent: true, remote: "base-source" },
        { field: "absent", localPresent: false, remotePresent: false },
        { field: "baseline-only", localPresent: true, local: "not observed" },
      ],
      observation: [
        { field: "different", localPresent: false, remotePresent: true, remote: "" },
        { field: "absent", localPresent: false, remotePresent: true, remote: null },
        { field: "unknown", localPresent: false, remotePresent: true },
      ],
    });
    renderSection();
    await openConflict();
    const different = within(screen.getByRole("region", { name: "different" }));
    expect(different.getByText("base-local")).toBeInTheDocument();
    expect(different.getByText("base-source")).toBeInTheDocument();
    expect(different.getByText(copy.fieldCleared)).toBeInTheDocument();
    expect(different.getByText('""')).toBeInTheDocument();
    expect(different.getByRole("button", { name: /different Base Local/ })).toBeInTheDocument();
    expect(different.getByRole("button", { name: /different Base Source/ })).toBeInTheDocument();
    const absent = within(screen.getByRole("region", { name: "absent" }));
    expect(absent.getAllByText(copy.fieldMissing)).toHaveLength(3);
    expect(absent.getByText("null")).toBeInTheDocument();
    const unknown = within(screen.getByRole("region", { name: "unknown" }));
    expect(unknown.getAllByText(copy.fieldUnknown)).toHaveLength(4);
    expect(screen.queryByText("baseline-only")).toBeNull();
    expect(screen.queryByText("not observed")).toBeNull();
  });

  it("masks all sides when either record is masked before presence and offers no copy", async () => {
    api.getSyncConflict.mockResolvedValue({
      ...detail,
      baseline: [
        { field: "hidden-base", localPresent: true, local: "base-secret", remotePresent: false, masked: true },
        { field: "hidden-observation", localPresent: true, local: "visible-base", remotePresent: false },
      ],
      observation: [
        { field: "hidden-base", localPresent: false, remotePresent: true, remote: "visible-source" },
        { field: "hidden-observation", localPresent: false, local: "observation-secret", remotePresent: null, masked: true },
      ],
    });
    renderSection();
    await openConflict();
    const base = within(screen.getByRole("region", { name: "hidden-base" }));
    expect(base.getAllByText(copy.fieldMasked)).toHaveLength(4);
    expect(base.queryByRole("button")).toBeNull();
    const observed = within(screen.getByRole("region", { name: "hidden-observation" }));
    expect(observed.getAllByText(copy.fieldMasked)).toHaveLength(4);
    expect(observed.queryByRole("button")).toBeNull();
    expect(screen.queryByText(/base-secret|observation-secret|visible-source|visible-base/)).toBeNull();
  });

  it.each(["Escape", "Cancel"])("returns focus to Apply after %s without posting", async (method) => {
    renderSection();
    await openConflict();
    await chooseRebaseline();
    const apply = screen.getByRole("button", { name: copy.apply });
    apply.focus();
    fireEvent.click(apply);
    const dialog = await screen.findByRole("alertdialog");
    if (method === "Escape") fireEvent.keyDown(document, { key: "Escape" });
    else fireEvent.click(within(dialog).getByRole("button", { name: copy.cancel }));
    await waitFor(() => expect(apply).toHaveFocus());
    expect(api.decideSyncConflict).not.toHaveBeenCalled();
  });

  it("keeps write disabled until the server returns an applicable preview", async () => {
    const pending = deferred<typeof preview>();
    api.previewSyncConflict.mockReturnValue(pending.promise);
    renderSection();
    await openConflict();

    expect(await screen.findByText(copy.decisionsPending)).toBeInTheDocument();
    expect(screen.queryByRole("radio")).toBeNull();
    expect(screen.getByRole("button", { name: copy.apply })).toBeDisabled();

    pending.resolve(preview);

    expect(await screen.findByRole("radio", { name: copy.decisionRebaseline })).toBeInTheDocument();
    // `unlink` is refused by the server, so it is not offered as a command.
    expect(screen.queryByRole("radio", { name: copy.decisionUnlink })).toBeNull();
    expect(screen.getByText(copy.consequenceRebaseline)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: copy.apply })).toBeDisabled();

    fireEvent.click(screen.getByRole("radio", { name: copy.decisionRebaseline }));
    expect(screen.getByRole("button", { name: copy.apply })).toBeEnabled();
  });

  it("binds the decision to the preview revision and keeps the selection when the server reports stale", async () => {
    renderSection();
    await openConflict();
    await chooseRebaseline();

    fireEvent.click(screen.getByRole("button", { name: copy.apply }));
    const dialog = await screen.findByRole("alertdialog");
    const delayedPreview = deferred<typeof preview>();
    api.previewSyncConflict.mockReturnValue(delayedPreview.promise);
    api.decideSyncConflict.mockRejectedValue(new ApiError({
      status: 409,
      message: "sync_conflict:stale_preview",
    }));

    fireEvent.click(within(dialog).getByRole("button", { name: copy.apply }));

    await waitFor(() => expect(api.decideSyncConflict).toHaveBeenCalledTimes(1));
    const request = api.decideSyncConflict.mock.calls[0]?.[2] as Record<string, unknown>;
    expect(request).toMatchObject({
      decision: "rebaseline",
      expected_revision: 7,
      expected_fingerprint: "fp-7",
      preview_token: "tok-1",
    });
    expect(String(request.command_id)).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/);

    expect(await screen.findByText(copy.stale)).toBeInTheDocument();
    expect(screen.queryByText("sync_conflict:stale_preview")).toBeNull();
    expect(screen.getByRole("region", { name: copy.selectedTitle })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: copy.apply })).toBeDisabled();

    await new Promise((resolve) => setTimeout(resolve, 5));
    delayedPreview.resolve(preview);

    await waitFor(() => expect(screen.queryByText(copy.stale)).toBeNull());
    expect(screen.getByRole("button", { name: copy.apply })).toBeEnabled();
  });

  it("reports a queued KeepLocal update without claiming refusal or a confirmed source write", async () => {
    const site = { ...conflict, source_entity: "dcim.sites" };
    api.listSyncConflicts.mockResolvedValue([site]);
    api.getSyncConflict.mockResolvedValue({ ...detail, conflict: site });
    api.previewSyncConflict.mockResolvedValue({ ...preview, allowed_decisions: ["keep_local"] });
    api.decideSyncConflict.mockImplementation(
      (_providerId: string, id: string, request: SyncApi.SyncConflictDecisionRequest) =>
        Promise.resolve({
          command_id: request.command_id,
          conflict_id: id,
          decision: request.decision,
          outcome: "queued",
          resolved: true,
          code: null,
          outbound_event_id: "dddddddd-eeee-4fff-8aaa-bbbbbbbbbbbb",
          preview_token: request.preview_token,
        } satisfies SyncApi.SyncConflictReceipt),
    );
    renderSection();
    fireEvent.click(await screen.findByRole("button", { name: /dcim\.sites/ }));
    fireEvent.click(await screen.findByRole("radio", { name: copy.decisionKeepLocal }));
    fireEvent.click(screen.getByRole("button", { name: copy.apply }));
    const dialog = await screen.findByRole("alertdialog");
    fireEvent.click(within(dialog).getByRole("button", { name: copy.apply }));

    expect(await screen.findByText(copy.queued)).toHaveAttribute("role", "status");
    expect(screen.queryByText(copy.applied)).not.toBeInTheDocument();
    expect(screen.queryByText(copy.refused)).not.toBeInTheDocument();
  });

  it("keeps the selection on a denied decision and never renders the backend message", async () => {
    renderSection();
    await openConflict();
    await chooseRebaseline();

    fireEvent.click(screen.getByRole("button", { name: copy.apply }));
    const dialog = await screen.findByRole("alertdialog");
    api.previewSyncConflict.mockRejectedValue(new ApiError({ status: 403, message: "access revoked: private detail" }));
    api.decideSyncConflict.mockRejectedValue(new ApiError({ status: 403, message: "access revoked: private detail" }));

    fireEvent.click(within(dialog).getByRole("button", { name: copy.apply }));

    expect(await screen.findByText(copy.forbidden)).toBeInTheDocument();
    expect(copy.forbidden).toBe("The server denied access. The command was not applied; your selection is kept.");
    expect(ru.inventory.sync.discrepancy.forbidden).toBe("Сервер отказал в доступе. Команда не применена, выбор сохранен.");
    expect(screen.queryByText("access revoked: private detail")).toBeNull();
    expect(screen.getByRole("region", { name: copy.selectedTitle })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: copy.apply })).toBeDisabled();
  });

  it("does not request conflicts when the source read is denied", async () => {
    api.listSyncConflicts.mockRejectedValue(new ApiError({ status: 403, message: "private detail" }));
    renderSection();

    expect(await screen.findByText(copy.readForbidden)).toBeInTheDocument();
    expect(api.getSyncConflict).not.toHaveBeenCalled();
    expect(screen.queryByText("private detail")).toBeNull();
  });

  it("hides a conflict the server does not return for this source", async () => {
    api.getSyncConflict.mockRejectedValue(new ApiError({
      status: 404,
      code: "NOT_FOUND",
      message: "Sync conflict not found",
    }));
    renderSection(`/inventory/sync/${providerId}/discrepancies?conflict=${conflictId}`);

    expect(await screen.findByText(copy.notFound)).toBeInTheDocument();
    expect(screen.queryByText("edge-01")).toBeNull();
    expect(api.previewSyncConflict).not.toHaveBeenCalled();
  });

  it("shows a resolved conflict without offering a command", async () => {
    const resolved = {
      ...detail,
      conflict: { ...conflict, resolved: true, decision_command_id: "dddddddd-eeee-4fff-8aaa-bbbbbbbbbbbb" },
    };
    api.getSyncConflict.mockResolvedValue(resolved);
    renderSection(`/inventory/sync/${providerId}/discrepancies?conflict=${conflictId}`);

    expect(await screen.findByText(copy.resolvedNotice)).toBeInTheDocument();
    expect(api.previewSyncConflict).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: copy.apply })).toBeNull();
  });

  it("shows an empty state for no recorded discrepancies", async () => {
    api.listSyncConflicts.mockResolvedValue([]);
    renderSection();

    expect(await screen.findByText(copy.emptyTitle)).toBeInTheDocument();
    expect(screen.queryByText(/^0$/)).toBeNull();
  });

  it.each([
    { status: 403, code: undefined, title: copy.readForbidden },
    { status: 404, code: "NOT_FOUND", title: copy.notFound },
  ])("does not render warm detail before the fresh read resolves ($status)", async ({ status, code, title }) => {
    const entry = `/inventory/sync/${providerId}/discrepancies?conflict=${conflictId}`;
    const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 30_000 } } });
    const first = renderSection(entry, client);
    expect(await screen.findByText("ext-42")).toBeInTheDocument();
    expect(api.getSyncConflict).toHaveBeenCalledTimes(1);
    first.unmount();

    const fresh = deferred<SyncApi.SyncConflictDetail>();
    api.getSyncConflict.mockReset();
    api.getSyncConflict.mockReturnValue(fresh.promise);
    api.previewSyncConflict.mockClear();

    renderSection(entry, client);
    expect(screen.queryByText("ext-42")).toBeNull();
    await waitFor(() => expect(api.getSyncConflict).toHaveBeenCalledTimes(1));
    expect(api.previewSyncConflict).not.toHaveBeenCalled();

    fresh.reject(new ApiError({ status, code, message: "private detail" }));
    expect(await screen.findByText(title)).toBeInTheDocument();
    expect(screen.queryByText("ext-42")).toBeNull();
    expect(api.previewSyncConflict).not.toHaveBeenCalled();
  });

  it("clears the retained list while it rechecks a freshly denied selection", async () => {
    const entry = `/inventory/sync/${providerId}/discrepancies?conflict=${conflictId}`;
    const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 30_000 } } });
    const first = renderSection(entry, client);
    expect(await screen.findByRole("button", { name: /dcim\.devices/ })).toBeInTheDocument();
    await screen.findByRole("region", { name: copy.selectedTitle });
    first.unmount();

    const freshList = deferred<(typeof conflict)[]>();
    api.listSyncConflicts.mockReturnValue(freshList.promise);
    api.getSyncConflict.mockRejectedValue(new ApiError({ status: 404, code: "NOT_FOUND", message: "Unavailable" }));
    api.previewSyncConflict.mockClear();

    renderSection(entry, client);
    expect(await screen.findByText(copy.notFound)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /dcim\.devices/ })).toBeNull();
    await waitFor(() => expect(api.listSyncConflicts).toHaveBeenCalledTimes(2));
    expect(api.previewSyncConflict).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: copy.close }));
    expect(screen.queryByRole("button", { name: /dcim\.devices/ })).toBeNull();
    await act(async () => {
      freshList.resolve([otherConflict]);
      await freshList.promise;
    });

    expect(await screen.findByRole("button", { name: /dcim\.sites/ })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /dcim\.devices/ })).toBeNull();
  });

  it("discards a late first list response after denial and closing the detail", async () => {
    const firstPage = deferred<(typeof conflict)[]>();
    const nextPage = deferred<(typeof conflict)[]>();
    const detailRead = deferred<SyncApi.SyncConflictDetail>();
    api.listSyncConflicts.mockReturnValueOnce(firstPage.promise).mockReturnValueOnce(nextPage.promise);
    api.getSyncConflict.mockReturnValue(detailRead.promise);
    renderSection(`/inventory/sync/${providerId}/discrepancies?conflict=${conflictId}`);
    await waitFor(() => expect(api.listSyncConflicts).toHaveBeenCalledTimes(1));

    detailRead.reject(new ApiError({ status: 404, code: "NOT_FOUND", message: "Unavailable" }));
    expect(await screen.findByText(copy.notFound)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: copy.close }));

    await act(async () => {
      firstPage.resolve([conflict]);
      await firstPage.promise;
    });
    await waitFor(() => expect(api.listSyncConflicts).toHaveBeenCalledTimes(2), { timeout: 750 });
    expect(screen.queryByRole("button", { name: /dcim\.devices/ })).toBeNull();

    await act(async () => {
      nextPage.resolve([otherConflict]);
      await nextPage.promise;
    });
    expect(await screen.findByRole("button", { name: /dcim\.sites/ })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /dcim\.devices/ })).toBeNull();
  });

  it("drops the previous detail when another conflict is selected", async () => {
    const other = { ...conflict, id: "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff", source_entity: "dcim.sites" };
    api.listSyncConflicts.mockResolvedValue([conflict, other]);
    renderSection();
    await openConflict();

    const fresh = deferred<SyncApi.SyncConflictDetail>();
    api.getSyncConflict.mockReset();
    api.getSyncConflict.mockReturnValue(fresh.promise);
    api.previewSyncConflict.mockClear();

    fireEvent.click(screen.getByRole("button", { name: /dcim\.sites/ }));
    expect(screen.queryByText("ext-42")).toBeNull();
    expect(api.previewSyncConflict).not.toHaveBeenCalled();

    fresh.resolve({ ...detail, conflict: other } as unknown as SyncApi.SyncConflictDetail);
    await waitFor(() => expect(screen.getByText("ext-42")).toBeInTheDocument());
    expect(api.previewSyncConflict).toHaveBeenCalledWith(providerId, other.id, expect.anything());
  });

  it("does not show an old applied outcome after A to B to A and a denied fresh read", async () => {
    const other = { ...conflict, id: "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff", source_entity: "dcim.sites" };
    const otherDetail = { ...detail, conflict: other };
    const unlinkDetail = {
      ...detail,
      allowed_decisions: ["unlink"],
      refused_decisions: detail.refused_decisions.filter((row) => row.decision !== "unlink"),
    };
    const unlinkPreview = { ...preview, allowed_decisions: ["unlink"] };
    api.listSyncConflicts.mockResolvedValue([conflict, other]);
    api.getSyncConflict.mockImplementation((_providerId, id) => (
      id === other.id ? Promise.resolve(otherDetail) : Promise.resolve(unlinkDetail)
    ));
    api.previewSyncConflict.mockImplementation((_providerId, id) => Promise.resolve(
      id === other.id
        ? { ...preview, conflict_id: other.id, allowed_decisions: ["rebaseline", "keep_local"] }
        : unlinkPreview,
    ));
    api.decideSyncConflict.mockResolvedValue({
      command_id: "dddddddd-eeee-4fff-8aaa-bbbbbbbbbbbb",
      conflict_id: conflictId,
      decision: "unlink",
      outcome: "applied",
      resolved: true,
      code: null,
      outbound_event_id: null,
      preview_token: "tok-1",
      observation_revision: 7,
    });
    renderSection(`/inventory/sync/${providerId}/discrepancies?conflict=${conflictId}`);
    fireEvent.click(await screen.findByRole("radio", { name: copy.decisionUnlink }));
    fireEvent.click(screen.getByRole("button", { name: copy.apply }));
    const dialog = await screen.findByRole("alertdialog");
    fireEvent.click(within(dialog).getByRole("button", { name: copy.apply }));
    expect(await screen.findByText(copy.applied)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: /dcim\.sites/ }));
    await waitFor(() => expect(api.getSyncConflict).toHaveBeenCalledWith(providerId, other.id, expect.anything()));
    api.getSyncConflict.mockImplementation((_providerId, id) => (
      id === conflictId
        ? Promise.reject(new ApiError({ status: 403, message: "private detail" }))
        : Promise.resolve(otherDetail)
    ));
    api.previewSyncConflict.mockClear();

    fireEvent.click(screen.getByRole("button", { name: /dcim\.devices/ }));
    expect(await screen.findByText(copy.readForbidden)).toBeInTheDocument();
    expect(screen.queryByText(copy.applied)).toBeNull();
    expect(api.previewSyncConflict).not.toHaveBeenCalled();
  });

  it("clears a selected decision when a fresh preview stops allowing it", async () => {
    api.previewSyncConflict
      .mockResolvedValueOnce(preview)
      .mockResolvedValueOnce({
        ...preview,
        allowed_decisions: ["keep_local"],
        refused_decisions: [
          ...preview.refused_decisions,
          { decision: "rebaseline", code: "REBASELINE_REFUSED", message: "rebaseline is no longer allowed" },
        ],
      });
    api.decideSyncConflict.mockRejectedValue(new ApiError({ status: 409, message: "sync_conflict:stale_preview" }));
    renderSection();
    await openConflict();
    await chooseRebaseline();
    fireEvent.click(screen.getByRole("button", { name: copy.apply }));
    const dialog = await screen.findByRole("alertdialog");
    fireEvent.click(within(dialog).getByRole("button", { name: copy.apply }));

    await waitFor(() => expect(api.decideSyncConflict).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(api.previewSyncConflict).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.queryByRole("radio", { name: copy.decisionRebaseline })).toBeNull());
    expect(screen.getByRole("button", { name: copy.apply })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: copy.apply }));
    expect(api.decideSyncConflict).toHaveBeenCalledTimes(1);

    fireEvent.click(await screen.findByRole("radio", { name: copy.decisionKeepLocal }));
    expect(screen.getByRole("button", { name: copy.apply })).toBeEnabled();
  });

  it("refreshes the active list after Unlink completes for a prior selection", async () => {
    let rows = [conflict, otherConflict];
    const refused = detail.refused_decisions.filter((row) => row.decision !== "unlink");
    api.listSyncConflicts.mockImplementation(async () => rows);
    api.getSyncConflict.mockImplementation(async (_providerId, id) => (
      id === otherConflict.id
        ? { ...detail, conflict: otherConflict, externalId: "ext-other" }
        : { ...detail, allowed_decisions: ["unlink"], refused_decisions: refused }
    ));
    api.previewSyncConflict.mockImplementation(async (_providerId, id) => (
      id === otherConflict.id
        ? { ...preview, conflict_id: otherConflict.id }
        : { ...preview, allowed_decisions: ["unlink"], refused_decisions: refused }
    ));
    const completion = deferred<Awaited<ReturnType<typeof SyncApi.decideSyncConflict>>>();
    api.decideSyncConflict.mockReturnValue(completion.promise);
    renderSection();
    await openConflict();
    await submitDecision(copy.decisionUnlink);
    await waitFor(() => expect(api.decideSyncConflict).toHaveBeenCalledWith(
      providerId, conflictId, expect.objectContaining({ decision: "unlink" }),
    ));

    fireEvent.click(screen.getByRole("button", { name: /dcim\.sites/ }));
    expect(await screen.findByText("ext-other")).toBeInTheDocument();
    rows = [otherConflict];
    await act(async () => {
      completion.resolve({
        command_id: "dddddddd-eeee-4fff-8aaa-bbbbbbbbbbbb",
        conflict_id: conflictId,
        decision: "unlink",
        outcome: "applied",
        resolved: true,
        code: null,
        outbound_event_id: null,
        preview_token: "tok-1",
      });
      await completion.promise;
    });

    await waitFor(
      () => expect(screen.queryByRole("button", { name: /dcim\.devices/ })).toBeNull(),
      { timeout: 750 },
    );
    expect(screen.getByText("ext-other")).toBeInTheDocument();
    expect(screen.queryByText(copy.applied)).toBeNull();
  });

  it("does not restart preview for a new selection when an earlier rejection finishes", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const rereadStarted = deferred<void>();
    const rereadFinished = deferred<void>();
    const invalidate = client.invalidateQueries.bind(client);
    vi.spyOn(client, "invalidateQueries").mockImplementationOnce(async (filters, options) => {
      await invalidate(filters, options);
      rereadStarted.resolve(undefined);
      await rereadFinished.promise;
    });
    api.listSyncConflicts.mockResolvedValue([conflict, otherConflict]);
    api.getSyncConflict.mockImplementation(async (_providerId, id) => (
      id === otherConflict.id ? { ...detail, conflict: otherConflict } : detail
    ));
    api.previewSyncConflict.mockImplementation(async (_providerId, id) => ({ ...preview, conflict_id: id }));
    api.decideSyncConflict.mockRejectedValue(new ApiError({ status: 409, message: "sync_conflict:stale_preview" }));
    renderSection(undefined, client);
    await openConflict();
    await submitDecision(copy.decisionRebaseline);
    await rereadStarted.promise;

    fireEvent.click(screen.getByRole("button", { name: /dcim\.sites/ }));
    const otherPreviews = () => api.previewSyncConflict.mock.calls.filter(([, id]) => id === otherConflict.id);
    await waitFor(() => expect(otherPreviews()).toHaveLength(1));
    await act(async () => {
      rereadFinished.resolve(undefined);
      await rereadFinished.promise;
    });

    expect(otherPreviews()).toHaveLength(1);
  });
});
