import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import {
  buildEntityDraft,
  draftToResourceUpdate,
  objectRefTypeKey,
  validateEntityDraft,
} from "@/shared/forms/entityForm";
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

const termId = "00000000-0000-4000-8000-000000000401";
const circuitId = "00000000-0000-4000-8000-000000000402";
const siteId = "00000000-0000-4000-8000-000000000403";
const providerNetworkId = "00000000-0000-4000-8000-000000000404";

const wire = {
  id: termId,
  term_side: "A",
  circuit_id: circuitId,
  termination_type: "dcim.site",
  termination_id: siteId,
  xconnect_id: "XC-1",
  pp_info: "",
  port_speed: 10000,
  upstream_speed: null,
  mark_connected: true,
  description: "Primary uplink",
  custom_fields: {},
};

beforeEach(async () => {
  vi.clearAllMocks();
  await i18n.changeLanguage("en");
});

describe("Circuit Terminations explicit target selection (PIP-403)", () => {
  it("declares an explicit objectRef field with the five allowed termination target types", () => {
    const fields = fieldsByTab["Circuit Terminations"] ?? [];
    const termination = fields.find((f) => f.key === "termination");
    expect(termination?.type).toBe("objectRef");
    expect(termination?.objectTypes?.map((o) => o.token)).toEqual([
      "dcim.site",
      "dcim.location",
      "dcim.region",
      "dcim.sitegroup",
      "circuits.providernetwork",
    ]);
  });

  it("maps termination_type + termination_id on read and write, rejects unsupported types, and clears explicitly", async () => {
    api.GET.mockResolvedValueOnce({ data: wire });
    const loaded = await getResource("Circuit Terminations", termId);
    expect(loaded.termination).toEqual({
      objectType: "dcim.site",
      objectId: siteId,
      label: siteId,
    });

    api.POST.mockResolvedValueOnce({ data: wire });
    await createResource("Circuit Terminations", {
      name: "A",
      type: "circuit_termination",
      termSide: "A",
      circuitId,
      termination: {
        objectType: "circuits.providernetwork",
        objectId: providerNetworkId,
        label: "Transit Net",
      },
    });
    expect(api.POST).toHaveBeenCalledWith("/api/v1/inventory/circuit-terminations", {
      body: expect.objectContaining({
        term_side: "A",
        circuit_id: circuitId,
        termination_type: "circuits.providernetwork",
        termination_id: providerNetworkId,
      }),
    });

    api.PUT.mockResolvedValueOnce({ data: { ...wire, termination_type: null, termination_id: null } });
    await updateResource("Circuit Terminations", termId, {
      termSide: "A",
      circuitId,
      termination: null,
    });
    expect(api.PUT).toHaveBeenCalledWith("/api/v1/inventory/circuit-terminations/{id}", {
      params: { path: { id: termId } },
      body: expect.objectContaining({
        termination_type: null,
        termination_id: null,
      }),
    });

    await expect(
      createResource("Circuit Terminations", {
        name: "A",
        type: "circuit_termination",
        termSide: "A",
        circuitId,
        termination: {
          objectType: "dcim.device",
          objectId: siteId,
          label: "Unsupported",
        },
      }),
    ).rejects.toThrow("Unsupported circuit termination target type");
  });

  it("preserves explicit termination type and target across draft round-trip and rejects half-specified edits", () => {
    const resource = {
      id: termId,
      name: "A",
      type: "circuit_termination" as const,
      termSide: "A",
      circuitId,
      termination: {
        objectType: "dcim.site",
        objectId: siteId,
        label: "MSK-1",
      },
    };
    const initial = buildEntityDraft("Circuit Terminations", resource);
    expect(initial[objectRefTypeKey("termination")]).toBe("dcim.site");
    expect(initial.termination).toBe(siteId);
    expect(validateEntityDraft("Circuit Terminations", initial, (k) => k)).toEqual({});

    // Half-specified target (type set, target cleared) is rejected before save.
    const halfSpecified = { ...initial, termination: "" };
    expect(validateEntityDraft("Circuit Terminations", halfSpecified, (k) => k)).toHaveProperty(
      "termination",
    );

    // Switching target type + target produces a clean updated objectRef.
    const switched = {
      ...initial,
      [objectRefTypeKey("termination")]: "circuits.providernetwork",
      termination: providerNetworkId,
    };
    expect(validateEntityDraft("Circuit Terminations", switched, (k) => k)).toEqual({});
    expect(
      draftToResourceUpdate("Circuit Terminations", switched, "Circuit Termination", resource, initial),
    ).toMatchObject({
      id: termId,
      termination: {
        objectType: "circuits.providernetwork",
        objectId: providerNetworkId,
        label: null,
      },
    });
  });
});
