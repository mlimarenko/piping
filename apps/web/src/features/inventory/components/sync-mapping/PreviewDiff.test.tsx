import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError } from "@/shared/api/client";
import type { EntityMapping, FieldMapping, MappingConfiguration } from "@/shared/api/types";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import { changeAppLanguage } from "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import PreviewDiff from "./PreviewDiff";

const api = vi.hoisted(() => ({ GET: vi.fn(), POST: vi.fn() }));
vi.mock("@/shared/api/client", async importOriginal => ({
  ...await importOriginal<Record<string, unknown>>(), apiClient: api,
}));

const field: FieldMapping = {
  id: "field", source_field: "site.name", target_field: "label", enabled: true,
  forward_transform: { operator: "upper", args: { field: "site.name" } }, reverse_transform: null,
};
const entity: EntityMapping = {
  id: "sites", source_entity: "dcim.sites", target_entity: "piping.inventory.site",
  enabled: true, field_mappings: [field],
};
const config: MappingConfiguration = {
  id: "draft", logical_id: "mapping", version: 1, name: "Unsaved change", is_latest: true,
  provider_id: "01a0f419-0000-4000-8000-000000000001", target: { kind: "local_inventory" }, status: "draft",
  direction: "bidirectional", conflict_mode: "source_wins",
  entity_mappings: [entity, { ...entity, id: "other", source_entity: "dcim.devices" }],
  created_at: "", in_flight_job_count: 0,
};
const allow: PermissionsValue = {
  can: () => true, canAny: () => true, hasRole: () => false,
  roles: [], isAdmin: false, userId: "reader", scopeKey: "reader-1",
};
const copy = en.sync.mapping;
function view(mapping = config, permission = allow) {
  const selected = mapping.entity_mappings[0]!;
  return <PermissionsContext.Provider value={permission}>
    <PreviewDiff config={mapping} entityMapping={selected} fieldMapping={selected.field_mappings[0]!} />
  </PermissionsContext.Provider>;
}
function result(value: unknown) {
  return { data: { result: { [entity.target_entity]: { label: value } }, errors: [], warnings: [] } };
}
function values() {
  return Array.from(document.querySelectorAll("dd"), dd => dd.textContent);
}
beforeEach(async () => {
  vi.resetAllMocks();
  await changeAppLanguage("en");
  api.GET.mockResolvedValue({ data: { model: entity.source_entity, record: { site: { name: "east" } } } });
});

describe("single-record mapping preview", () => {
  it("sends the unsaved rule for this source model and displays the qualified result", async () => {
    api.POST.mockResolvedValue(result("EAST"));
    render(view());
    await waitFor(() => expect(values()).toEqual(['"east"', '"EAST"']));
    expect(api.POST).toHaveBeenCalledTimes(1);
    expect(api.GET).toHaveBeenCalledWith("/api/v1/providers/{id}/sample-record", expect.objectContaining({ cache: "no-store" }));
    expect(api.POST.mock.calls[0]).toEqual(["/api/v1/sync/mapping-configurations/preview", {
      signal: expect.any(AbortSignal),
      body: {
        mapping_config: {
          source_provider_id: config.provider_id, name: "Unsaved change", direction: "bidirectional",
          conflict_mode: "source_wins", target: { kind: "local_inventory" }, entity_mappings: [entity],
        },
        direction: "forward", sample_record: { site: { name: "east" } },
      },
    }]);
  });

  it("shows a missing input and a computed JSON null separately; no Execute is needed to paste", async () => {
    api.POST.mockResolvedValue(result(null));
    render(view(config, { ...allow, can: action => action === "READ" }));
    expect(api.GET).not.toHaveBeenCalled();
    expect(screen.getByText(copy.sampleDenied)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: copy.pasteSampleJson }));
    const input = screen.getByRole("textbox", { name: copy.pasteSampleJson });
    for (const invalid of ["[]", "null", "false", "{"]) {
      fireEvent.change(input, { target: { value: invalid } });
      fireEvent.click(screen.getByRole("button", { name: copy.useSample }));
      expect(screen.getByRole("alert")).toHaveTextContent(copy.sampleObjectRequired);
    }
    expect(api.POST).not.toHaveBeenCalled();
    fireEvent.change(input, { target: { value: "{}" } });
    fireEvent.click(screen.getByRole("button", { name: copy.useSample }));
    await waitFor(() => expect(values()).toEqual([copy.sampleMissingField, "null"]));
    expect(api.GET).not.toHaveBeenCalled();
  });

  it("does not display an old field value or raw diagnostic after an evaluation error", async () => {
    api.POST.mockResolvedValueOnce(result("EAST"));
    const { rerender } = render(view());
    await waitFor(() => expect(values()[1]).toBe('"EAST"'));
    api.POST.mockResolvedValue({ data: {
      result: { [entity.target_entity]: { label: "stale response value" } },
      errors: [{ path: `${entity.target_entity}.label`, code: "evaluation_error", message: "raw input from upstream" }],
      warnings: [],
    } });
    const edited = { ...entity, field_mappings: [{ ...field, forward_transform: { operator: "trim" as const, args: { field: "site.name" } } }] };
    rerender(view({ ...config, entity_mappings: [edited] }));
    expect(values()).not.toContain('"EAST"');
    await screen.findByText(copy.sampleFieldFailed);
    expect(screen.queryByText(/raw input|stale response value/)).not.toBeInTheDocument();
    expect(api.POST.mock.lastCall?.[1].body.mapping_config.entity_mappings).toEqual([edited]);
  });

  it("discards a late evaluation when the source changes; a denied sample is not an empty result", async () => {
    let resolve!: (answer: ReturnType<typeof result>) => void;
    const pending = new Promise<ReturnType<typeof result>>(resolvePromise => { resolve = resolvePromise; });
    api.POST.mockReturnValue(pending);
    const { rerender } = render(view());
    await waitFor(() => expect(api.POST).toHaveBeenCalledTimes(1));
    api.GET.mockRejectedValueOnce(new ApiError({ status: 403, message: "upstream text" }));
    rerender(view({ ...config, provider_id: "01a0f419-0000-4000-8000-000000000002" }));
    await screen.findByText(copy.sampleDenied);
    await act(async () => { resolve(result("old source")); await pending; });
    expect(values()).toEqual([]);
    expect(screen.queryByText(copy.noSampleAvailable)).not.toBeInTheDocument();
    expect(screen.queryByText(/old source|upstream text/)).not.toBeInTheDocument();
    api.GET.mockRejectedValueOnce(new ApiError({ status: 404, code: "NOT_FOUND", message: "No record" }));
    fireEvent.click(screen.getByRole("button", { name: copy.fetchFromNetBox }));
    await screen.findByText(copy.noSampleAvailable);
    expect(api.POST).toHaveBeenCalledTimes(1);
  });

  it("removes the preview and its inputs after loss of Read", async () => {
    api.POST.mockResolvedValue(result("EAST"));
    const { rerender } = render(view());
    await waitFor(() => expect(values()[1]).toBe('"EAST"'));
    rerender(view(config, { ...allow, can: () => false, scopeKey: "reader-denied" }));
    expect(screen.getByRole("status")).toHaveTextContent(copy.previewDenied);
    expect(values()).toEqual([]);
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
    expect(api.GET).toHaveBeenCalledTimes(1);
    expect(api.POST).toHaveBeenCalledTimes(1);
  });

  it("rechecks the source before evaluating an edited live rule without a permission-context change", async () => {
    api.POST.mockResolvedValue(result("EAST"));
    const { rerender } = render(view());
    await waitFor(() => expect(values()[1]).toBe('"EAST"'));

    api.GET.mockRejectedValueOnce(new ApiError({ status: 403, message: "Source grant removed" }));
    const edited = { ...entity, field_mappings: [{ ...field, forward_transform: { operator: "trim" as const, args: { field: "site.name" } } }] };
    rerender(view({ ...config, entity_mappings: [edited] }));
    expect(values()).toEqual([]);
    await screen.findByText(copy.sampleDenied);
    expect(values()).toEqual([]);
    expect(api.GET).toHaveBeenCalledTimes(2);
    expect(api.POST).toHaveBeenCalledTimes(1);
  });

  it("reads the changed source value when retrying a live evaluation", async () => {
    api.POST.mockRejectedValueOnce(new ApiError({ status: 503, message: "unavailable" }));
    render(view());
    const retry = await screen.findByRole("button", { name: en.retry });
    api.GET.mockResolvedValueOnce({ data: { model: entity.source_entity, record: { site: { name: "west" } } } });
    api.POST.mockResolvedValueOnce(result("WEST"));
    fireEvent.click(retry);
    await waitFor(() => expect(values()).toEqual(['"west"', '"WEST"']));
    expect(api.GET).toHaveBeenCalledTimes(2);
    expect(api.POST.mock.lastCall?.[1].body.sample_record).toEqual({ site: { name: "west" } });
  });
});
