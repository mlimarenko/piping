import type { ReactNode } from "react";
import { fireEvent, render as renderView, screen } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { setupServer } from "msw/node";
import i18n from "i18next";
import "@/shared/i18n";
import { handlers } from "@/demo/handlers";
import {
  parseJsonValidationSchema,
  parseTypedDefaultValue,
  type ContentType,
} from "@/features/inventory/custom-fields-api";
import CustomFieldDefinitionEditor from "./CustomFieldDefinitionEditor";
import { customFieldContentTypeTokenFor } from "@/features/inventory/tableConfig";

const server = setupServer(...handlers);
const render = (children: ReactNode) => renderView(
  <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>{children}</QueryClientProvider>,
);
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterAll(() => server.close());

vi.mock("@/shared/ui-shared/EntityEditorHost", () => ({
  default: ({ children, footer }: { children: ReactNode; footer: ReactNode }) => (
    <section>{children}{footer}</section>
  ),
}));

describe("new custom-field scope selection", () => {
  it("selects all three advertised Wireless scopes and submits their content-type IDs", async () => {
    const response = await fetch(`${window.location.origin}/api/v1/inventory/content-types`);
    expect(response.ok).toBe(true);
    const contentTypes: ContentType[] = await response.json();
    const scopes = (["Wireless LAN Groups", "Wireless LANs", "Wireless Links"] as const).map((entity) => {
      const scope = contentTypes.find((type) => type.token === customFieldContentTypeTokenFor(entity));
      if (!scope) throw new Error(`Missing demo content type for ${entity}`);
      return scope;
    });
    const onCreate = vi.fn();
    render(<CustomFieldDefinitionEditor open onOpenChange={vi.fn()} choiceSets={[]}
      contentTypes={contentTypes} contentTypesLoading={false} contentTypesError={false}
      saving={false} onCreate={onCreate} onUpdate={vi.fn()} />);
    fireEvent.change(screen.getByPlaceholderText("cf_owner"), { target: { value: "wireless_notes" } });
    fireEvent.change(screen.getByPlaceholderText(i18n.t("customFields.def.labelPlaceholder")), { target: { value: "Wireless notes" } });
    fireEvent.click(screen.getByRole("combobox", { name: i18n.t("customFields.def.scope") }));
    for (const scope of scopes) {
      fireEvent.click(await screen.findByRole("option", { name: `${scope.label} · ${scope.token}` }));
    }
    fireEvent.click(screen.getByRole("button", { name: i18n.t("create") }));
    expect(onCreate).toHaveBeenCalledWith(expect.objectContaining({
      name: "wireless_notes", object_types: scopes.map((scope) => scope.id),
    }));
  });
  it("selects advertised Rack Group and Cable Bundle scopes and submits their IDs", async () => {
    const response = await fetch(`${window.location.origin}/api/v1/inventory/content-types`);
    expect(response.ok).toBe(true);
    const contentTypes: ContentType[] = await response.json();
    const onCreate = vi.fn();
    render(
      <CustomFieldDefinitionEditor
        open
        onOpenChange={vi.fn()}
        choiceSets={[]}
        contentTypes={contentTypes}
        contentTypesLoading={false}
        contentTypesError={false}
        saving={false}
        onCreate={onCreate}
        onUpdate={vi.fn()}
      />,
    );
    fireEvent.change(screen.getByPlaceholderText("cf_owner"), { target: { value: "installation_notes" } });
    fireEvent.change(screen.getByPlaceholderText(i18n.t("customFields.def.labelPlaceholder")), { target: { value: "Installation notes" } });
    fireEvent.click(screen.getByRole("combobox", { name: i18n.t("customFields.def.scope") }));
    fireEvent.click(await screen.findByRole("option", { name: "Rack Group · dcim.rackgroup" }));
    fireEvent.click(screen.getByRole("option", { name: "Cable Bundle · dcim.cablebundle" }));
    expect(screen.queryByRole("option", { name: "Rack · dcim.rack" })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: i18n.t("create") }));
    expect(onCreate).toHaveBeenCalledWith(expect.objectContaining({
      name: "installation_notes",
      object_types: ["ct-rack-group", "ct-cable-bundle"],
    }));
  });

  it("preserves default_value, filter_logic, is_cloneable, search_weight, and validation_schema when editing only label (PIP-387)", () => {
    const onUpdate = vi.fn();
    render(
      <CustomFieldDefinitionEditor
        open
        onOpenChange={vi.fn()}
        editing={{
          id: "cf-json-1",
          name: "service_meta",
          label: "Service Meta",
          field_type: "json",
          description: "Structured metadata",
          group_name: "Ops",
          weight: 200,
          required: false,
          enforce_unique: false,
          is_secret: false,
          default_value: { tier: "gold" },
          validation_minimum: null,
          validation_maximum: null,
          validation_regex: "",
          validation_schema: { type: "object", required: ["tier"] },
          choice_set_id: null,
          related_object_type_id: null,
          related_object_filter: null,
          ui_visible: "if-set",
          ui_editable: "yes",
          is_cloneable: false,
          search_weight: 250,
          filter_logic: "exact",
          object_types: [],
          applicability: {},
          created_at: "2026-11-22T00:00:00Z",
          updated_at: "2026-11-22T00:00:00Z",
        }}
        choiceSets={[]}
        contentTypes={[]}
        contentTypesLoading={false}
        contentTypesError={false}
        saving={false}
        onCreate={vi.fn()}
        onUpdate={onUpdate}
      />,
    );

    // Edit ONLY the label and save.
    fireEvent.change(
      screen.getByPlaceholderText(i18n.t("customFields.def.labelPlaceholder")),
      { target: { value: "Service Metadata" } },
    );
    fireEvent.click(screen.getByRole("button", { name: i18n.t("saveChanges") }));

    expect(onUpdate).toHaveBeenCalledWith(
      "cf-json-1",
      expect.objectContaining({
        label: "Service Metadata",
        default_value: { tier: "gold" },
        filter_logic: "exact",
        is_cloneable: false,
        search_weight: 250,
        validation_schema: { type: "object", required: ["tier"] },
      }),
    );
  });

  it("validates typed defaults and JSON validation schemas", () => {
    expect(parseTypedDefaultValue("integer", "42")).toEqual({ ok: true, value: 42 });
    expect(parseTypedDefaultValue("integer", "3.14")).toEqual({ ok: false });
    expect(parseTypedDefaultValue("boolean", "true")).toEqual({ ok: true, value: true });
    expect(parseTypedDefaultValue("boolean", "yes")).toEqual({ ok: false });
    expect(parseTypedDefaultValue("json", '{"a":1}')).toEqual({ ok: true, value: { a: 1 } });
    expect(parseTypedDefaultValue("json", "{bad")).toEqual({ ok: false });
    expect(parseJsonValidationSchema('{"type":"object"}')).toEqual({
      ok: true,
      value: { type: "object" },
    });
    expect(parseJsonValidationSchema("[1,2]")).toEqual({ ok: false });
  });
});
