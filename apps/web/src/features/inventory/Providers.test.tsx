import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import { buildEntityDraft, draftToResourceUpdate } from "@/shared/forms/entityForm";
import { fieldsByTab } from "./components/inventory/inventoryTypes";
import { createResource, getResource, updateResource } from "./api";

const api = vi.hoisted(() => ({
  GET: vi.fn(),
  POST: vi.fn(),
  PUT: vi.fn(),
  DELETE: vi.fn(),
}));

vi.mock("@/shared/api/client", () => ({
  apiClient: api,
  unwrap: (result: { data?: unknown; error?: unknown }) => {
    if (result.error) {
      throw result.error instanceof Error ? result.error : new Error("API error");
    }
    return result.data;
  },
}));

const providerId = "00000000-0000-4000-8000-000000000501";
const asnA = "00000000-0000-4000-8000-000000000502";
const asnB = "00000000-0000-4000-8000-000000000503";

const wire = {
  id: providerId,
  name: "Transit ISP",
  slug: "transit-isp",
  description: "Tier-1 transit",
  comments: "",
  asn_ids: [asnA, asnB],
  custom_fields: {},
};

beforeEach(async () => {
  vi.clearAllMocks();
  await i18n.changeLanguage("en");
});

describe("Provider–ASN UUID relation (PIP-443)", () => {
  it("exposes asnIds related-multiple field on Providers pointing to ASNs", () => {
    const field = (fieldsByTab.Providers ?? []).find((f) => f.key === "asnIds");
    expect(field).toMatchObject({
      type: "related-multiple",
      relatedTab: "ASNs",
    });
  });

  it("maps asn_ids on read and supports keep, set, and clear on write", async () => {
    api.GET.mockResolvedValueOnce({ data: wire });
    const loaded = await getResource("Providers", providerId);
    expect(loaded.asnIds).toEqual([asnA, asnB]);

    // Set on create
    api.POST.mockResolvedValueOnce({ data: wire });
    await createResource("Providers", {
      name: "Transit ISP",
      type: "provider",
      asnIds: [asnA, asnB],
    });
    expect(api.POST).toHaveBeenCalledWith("/api/v1/inventory/providers", {
      body: expect.objectContaining({
        name: "Transit ISP",
        asn_ids: [asnA, asnB],
      }),
    });

    // Clear on update (`[]` is explicitly sent)
    api.PUT.mockResolvedValueOnce({ data: { ...wire, asn_ids: [] } });
    await updateResource("Providers", providerId, {
      name: "Transit ISP",
      asnIds: [],
    });
    expect(api.PUT).toHaveBeenCalledWith("/api/v1/inventory/providers/{id}", {
      params: { path: { id: providerId } },
      body: expect.objectContaining({
        asn_ids: [],
      }),
    });

    // Keep on update (when asnIds is omitted, asn_ids is absent from body)
    api.PUT.mockResolvedValueOnce({ data: wire });
    await updateResource("Providers", providerId, {
      name: "Transit ISP Renamed",
    });
    const lastPutCall = api.PUT.mock.calls[api.PUT.mock.calls.length - 1];
    expect(lastPutCall?.[1]).toBeDefined();
    const putBody = (lastPutCall?.[1] as { body?: Record<string, unknown> })?.body;
    expect(putBody).not.toHaveProperty("asn_ids");
  });

  it("preserves existing asnIds when editing unrelated Provider fields in the form", () => {
    const resource = {
      id: providerId,
      name: "Transit ISP",
      type: "provider" as const,
      description: "Old desc",
      asnIds: [asnA],
    };
    const initial = buildEntityDraft("Providers", resource);
    const editedDesc = { ...initial, description: "New desc" };
    const keepUpdate = draftToResourceUpdate("Providers", editedDesc, "Provider", resource, initial);
    expect(keepUpdate).not.toHaveProperty("asnIds");
    expect(keepUpdate.description).toBe("New desc");

    const clearedAsns = { ...initial, asnIds: "" };
    const clearUpdate = draftToResourceUpdate("Providers", clearedAsns, "Provider", resource, initial);
    expect(clearUpdate.asnIds).toEqual([]);
  });
});
