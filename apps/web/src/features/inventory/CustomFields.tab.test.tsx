import { fireEvent, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, useLocation, useNavigationType } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { render } from "@/test/pageChrome";
import "@/shared/i18n";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import type { ChoiceSet, CustomFieldDefinition } from "./custom-fields-api";
import type * as CustomFieldsApi from "./custom-fields-api";
import CustomFields from "./CustomFields";

/**
 * The Custom Fields page is two named settings catalogs behind one tab strip.
 * A GlobalSearch hit names the tab and seeds the list, so these cases pin the
 * URL as the tab source: the named tab renders, an unknown one falls back to
 * definitions, the seed reaches the list request, no editor opens by itself and
 * a manual tab switch keeps the remaining query keys and hash.
 */

const api = vi.hoisted(() => ({
  listCustomFields: vi.fn(), listChoiceSets: vi.fn(), listContentTypes: vi.fn(),
  createCustomField: vi.fn(), updateCustomField: vi.fn(), deleteCustomField: vi.fn(),
  createChoiceSet: vi.fn(), updateChoiceSet: vi.fn(), deleteChoiceSet: vi.fn(),
}));
vi.mock("./custom-fields-api", async importOriginal => ({
  ...await importOriginal<typeof CustomFieldsApi>(), ...api,
}));
vi.mock("@/shared/lib/notifications", () => ({ notify: vi.fn() }));

const choiceSet: ChoiceSet = {
  id: "choices-priority", name: "Priority", description: "Ticket priority",
  choice_colors: {}, extra_choices: [{ value: "low", label: "Low" }],
  order_alphabetically: false,
  created_at: "2026-07-06T00:00:00Z", updated_at: "2026-07-06T00:00:00Z",
};
const definition: CustomFieldDefinition = {
  id: "def-owner", name: "cf_owner", label: "Owner", field_type: "text",
  description: "", group_name: "", required: false, enforce_unique: false,
  is_secret: false, default_value: null, weight: 100, validation_minimum: null,
  validation_maximum: null, validation_regex: "", validation_schema: null,
  choice_set_id: null, related_object_type_id: null, related_object_filter: null,
  ui_visible: "always", ui_editable: "yes", is_cloneable: true, search_weight: 0,
  filter_logic: "loose", object_types: [], applicability: {},
  created_at: "2026-07-06T00:00:00Z", updated_at: "2026-07-06T00:00:00Z",
};

/** Rendered so a tab change can be asserted on the real location. */
function LocationProbe() {
  const location = useLocation();
  return <output data-testid="location">{`${location.search}${location.hash}`}</output>;
}

/** How the current entry was reached: a tab change must push, not replace. */
function NavigationProbe() {
  const navigationType = useNavigationType();
  return <output data-testid="navigation-type">{navigationType}</output>;
}

function renderPage(path: string) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return render(
    <MemoryRouter initialEntries={[path]}>
      <QueryClientProvider client={client}>
        <PermissionsContext.Provider value={{
          roles: [], userId: null, scopeKey: "test:allow", isAdmin: true,
          can: () => true, canAny: () => true, hasRole: () => true,
        }}>
          <CustomFields />
          <LocationProbe />
          <NavigationProbe />
        </PermissionsContext.Provider>
      </QueryClientProvider>
    </MemoryRouter>,
  );
}

describe("CustomFields catalog deep link", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    api.listCustomFields.mockResolvedValue({ items: [definition], total: 1 });
    api.listChoiceSets.mockResolvedValue({ items: [choiceSet], total: 1 });
    api.listContentTypes.mockResolvedValue([]);
  });

  it("opens the named choice-set catalog, seeds its list and opens no editor", async () => {
    renderPage("/inventory/custom-fields?tab=choice-sets&search=Priority");

    expect(screen.getByRole("tab", { name: /choice sets/i })).toHaveAttribute("aria-selected", "true");
    await screen.findByText(choiceSet.name);
    await waitFor(() => expect(api.listChoiceSets).toHaveBeenCalledWith(
      expect.objectContaining({ search: "Priority" }),
    ));
    // A hit reveals the row in the list; it never opens the record for editing.
    expect(screen.queryByTestId("entity-editor-page")).not.toBeInTheDocument();
    expect(screen.getByTestId("location")).toHaveTextContent("?tab=choice-sets&search=Priority");
  });

  it("treats an absent or unknown tab as the definitions catalog", async () => {
    renderPage("/inventory/custom-fields?tab=groups");
    expect(screen.getByRole("tab", { name: /definitions/i })).toHaveAttribute("aria-selected", "true");
    await screen.findByText(definition.label);
    expect(api.listChoiceSets).not.toHaveBeenCalledWith(
      expect.objectContaining({ search: expect.any(String) }),
    );
  });

  it("writes the chosen tab as a pushed entry, keeping the seed and hash", async () => {
    renderPage("/inventory/custom-fields?search=Priority#catalog");
    await waitFor(() => expect(api.listCustomFields).toHaveBeenCalledWith(
      expect.objectContaining({ search: "Priority" }),
    ));
    expect(screen.getByTestId("navigation-type")).toHaveTextContent("POP");
    fireEvent.mouseDown(screen.getByRole("tab", { name: /choice sets/i }), { button: 0, ctrlKey: false });
    await waitFor(() => expect(screen.getByTestId("location")).toHaveTextContent(
      "?search=Priority&tab=choice-sets#catalog",
    ));
    expect(screen.getByRole("tab", { name: /choice sets/i })).toHaveAttribute("aria-selected", "true");
    // Pushing (not replacing) the entry is what makes Back return to the tab
    // that was open.
    expect(screen.getByTestId("navigation-type")).toHaveTextContent("PUSH");
  });
});
