import { describe, expect, it } from "vitest";
import i18n from "@/shared/i18n";
import { INVENTORY_ENTITY_KEYS } from "./components/inventory/inventoryTypes";
import {
  INVENTORY_SEARCH_TOKENS,
  INVENTORY_SEARCH_TYPE_OPTIONS,
  inventorySearchDestination,
  inventorySearchDestinationHref,
} from "./searchDestinations";

/**
 * The token list itself is a backend contract
 * (`search_subjects/*.rs`, `SearchSubjectDef.token`); the frontend matrix must
 * cover it without inventing a route for a subject the UI does not render.
 */

const RESOURCE_ID = "0b8f4a3c-1f7e-4a2b-9c5d-6e7f8a9b0c1d";
const RETURN_TO = "/inventory/resources?entity=Devices";

function tokensOfKind(kind: "resource" | "editor"): string[] {
  return INVENTORY_SEARCH_TOKENS.filter((token) => inventorySearchDestination(token)?.kind === kind);
}

describe("inventory search destination matrix", () => {
  it("covers each registered subject token exactly once", () => {
    expect(INVENTORY_SEARCH_TOKENS).toHaveLength(115);
    expect(new Set(INVENTORY_SEARCH_TOKENS).size).toBe(115);
    for (const token of INVENTORY_SEARCH_TOKENS) {
      expect(token).toMatch(/^[a-z]+\.[a-z0-9]+$/);
    }
  });

  it("resolves every token to a detail href or an existing catalog editor", () => {
    expect(tokensOfKind("resource")).toHaveLength(111);
    expect(tokensOfKind("editor").sort()).toEqual([
      "inventory.addressgroup",
      "inventory.application",
      "inventory.dataflow",
      "inventory.dataflowgroup",
    ]);
  });

  it("routes every resource token through the canonical detail href and registered entity", () => {
    for (const token of tokensOfKind("resource")) {
      const destination = inventorySearchDestination(token);
      if (destination?.kind !== "resource") throw new Error(token);
      expect(INVENTORY_ENTITY_KEYS).toContain(destination.entity);
      expect(inventorySearchDestinationHref(token, RESOURCE_ID)).toBe(
        `/inventory/resources/${encodeURIComponent(destination.entity)}/${RESOURCE_ID}`,
      );
      expect(inventorySearchDestinationHref(token, RESOURCE_ID, RETURN_TO)).toBe(
        `/inventory/resources/${encodeURIComponent(destination.entity)}/${RESOURCE_ID}?return=${encodeURIComponent(RETURN_TO)}`,
      );
    }
  });

  it("routes the catalog editors to their own edit pages, without a return seed", () => {
    expect(inventorySearchDestinationHref("inventory.dataflow", RESOURCE_ID, RETURN_TO))
      .toBe(`/inventory/dataflows/${RESOURCE_ID}/edit`);
    expect(inventorySearchDestinationHref("inventory.dataflowgroup", RESOURCE_ID))
      .toBe(`/inventory/dataflows/groups/${RESOURCE_ID}/edit`);
    expect(inventorySearchDestinationHref("inventory.application", RESOURCE_ID))
      .toBe(`/inventory/dataflows/applications/${RESOURCE_ID}/edit`);
    expect(inventorySearchDestinationHref("inventory.addressgroup", RESOURCE_ID))
      .toBe(`/inventory/dataflows/address-groups/${RESOURCE_ID}/edit`);
  });

  it("routes the ten formerly fallback tokens to their read-only identity detail", () => {
    const cases: Array<[string, string]> = [
      ["dcim.consoleport", "Console Ports"],
      ["dcim.consoleserverport", "Console Server Ports"],
      ["dcim.devicebay", "Device Bays"],
      ["dcim.frontport", "Front Ports"],
      ["dcim.poweroutlet", "Power Outlets"],
      ["dcim.powerport", "Power Ports"],
      ["dcim.rearport", "Rear Ports"],
      ["inventory.applicationrole", "Application Roles"],
      ["ipam.role", "IPAM Roles"],
      ["ipam.vlangroup", "VLAN Groups"],
    ];
    for (const [token, entity] of cases) {
      expect(inventorySearchDestination(token)).toEqual({ kind: "resource", entity });
      expect(inventorySearchDestinationHref(token, RESOURCE_ID)).toBe(
        `/inventory/resources/${encodeURIComponent(entity)}/${RESOURCE_ID}`,
      );
    }
    expect(inventorySearchDestinationHref("dcim.consoleport", RESOURCE_ID)).not.toContain("entity=Devices");
  });

  it("returns null for an unknown token or a missing record id", () => {
    expect(inventorySearchDestination("dcim.warpcore")).toBeNull();
    expect(inventorySearchDestinationHref("dcim.warpcore", RESOURCE_ID)).toBeNull();
    expect(inventorySearchDestinationHref("dcim.device", null)).toBeNull();
    expect(inventorySearchDestinationHref("inventory.dataflow", "")).toBeNull();
    expect(inventorySearchDestinationHref(null, RESOURCE_ID)).toBeNull();
  });

  it("derives the type options from the same matrix, with a canonical i18n label key and never the token", () => {
    expect(INVENTORY_SEARCH_TYPE_OPTIONS).toHaveLength(115);
    expect(INVENTORY_SEARCH_TYPE_OPTIONS.map((option) => option.token)).toEqual(INVENTORY_SEARCH_TOKENS);

    const byToken = new Map(INVENTORY_SEARCH_TYPE_OPTIONS.map((option) => [option.token, option.labelKey]));
    // A rail resource keeps the entity's canonical display-name key.
    expect(byToken.get("dcim.device")).toBe("inventory.resources.entities.Devices.other");
    expect(byToken.get("ipam.vlan")).toBe("inventory.resources.entities.VLANs.other");
    // The read-only catalogue/component kinds use their registered entity keys.
    expect(byToken.get("ipam.role")).toBe("inventory.resources.entities.IPAM Roles.other");
    expect(byToken.get("dcim.consoleport")).toBe("inventory.resources.entities.Console Ports.other");
    // A catalog editor uses its Dataflow catalog navigation key, never its token.
    expect(byToken.get("inventory.dataflow")).toBe("dataflows.catalogFlows");
    expect(byToken.get("inventory.application")).toBe("dataflows.catalogApplications");
    expect(byToken.get("inventory.dataflowgroup")).toBe("dataflows.catalogGroups");
    expect(byToken.get("inventory.addressgroup")).toBe("dataflows.catalogAddressGroups");
    for (const option of INVENTORY_SEARCH_TYPE_OPTIONS) {
      expect(option.labelKey).not.toBe(option.token);
      expect(option.labelKey).not.toContain(option.token);
    }
  });

  it("resolves a visible, language-specific, non-token label for every type option", () => {
    for (const language of ["en", "ru"] as const) {
      const translate = i18n.getFixedT(language);
      for (const option of INVENTORY_SEARCH_TYPE_OPTIONS) {
        const context = `${language} label for ${option.token}`;
        // The requested language's own bundle must contain the key; a fallback
        // to English would not prove that Russian users see the label.
        expect(typeof i18n.getResource(language, "translation", option.labelKey), context).toBe("string");
        const label = translate(option.labelKey);
        expect(label, context).not.toBe(option.labelKey);
        expect(label, context).not.toBe(option.token);
        expect(label, context).not.toMatch(/^[a-z_]+\.[a-z0-9]+$/);
        expect(label.trim().length, context).toBeGreaterThan(0);
      }
    }
  });
});
