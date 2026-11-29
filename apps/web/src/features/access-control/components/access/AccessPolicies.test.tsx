import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import type { ReactElement } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";

import AccessPolicies from "./AccessPolicies";
import { AllPermissions } from "@/test/permissions";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import type { Policy } from "@/shared/api/types";
import type * as AccessDataModule from "./AccessDataContext";
import type * as AccessControlApi from "@/features/access-control/api";
import type * as InventoryApi from "@/features/inventory/api";
import type * as SecretsApi from "@/features/automation-secrets/api";

/* ── Mocks ─────────────────────────────────────────────────────────────────
   The policy list is driven by `listPolicies`; the builder's data (roles,
   users, mutation callbacks, …) comes from the AccessDataContext hooks. We
   override the two hooks but keep the real `actionCatalog` (the actions picker
   maps over it) via `importOriginal`. Everything else that would hit the
   network (secrets, id-entity lookups) is stubbed to resolve empty/known. */

const accessDataMock = vi.hoisted(() => {
  let counter = 0;
  return {
    createPolicy: vi.fn(),
    updatePolicy: vi.fn(),
    deletePolicy: vi.fn(),
    enablePolicy: vi.fn(),
    disablePolicy: vi.fn(),
    // Typed Inventory capabilities, as the vocabulary advertises them. The
    // coarse `inventory` entry in `constraintAttributeKeys` is the resource-type
    // union and must never be offered for typed authoring — its presence here
    // makes that a live assertion rather than an assumption.
    inventoryTypes: [] as {
      objectType: string;
      actions: string[];
      typedActions: string[];
      typedScoping: boolean;
      constraintAttributeKeys: string[];
    }[],
    uid: () => `uid-${counter++}`,
  };
});

vi.mock("./AccessDataContext", async (importOriginal) => {
  const actual = await importOriginal<typeof AccessDataModule>();
  return {
    ...actual,
    useAccessData: () =>
      ({
        createPolicy: accessDataMock.createPolicy,
        updatePolicy: accessDataMock.updatePolicy,
        deletePolicy: accessDataMock.deletePolicy,
        enablePolicy: accessDataMock.enablePolicy,
        disablePolicy: accessDataMock.disablePolicy,
        roles: [{ id: "role-1", name: "Admins" }],
        groups: [{ id: "group-1", name: "SRE" }],
        users: [{ id: "user-1", username: "alice" }],
        resourceTypes: ["connection_target", "secret_variable", "inventory"],
        constraintAttributeKeys: {
          connection_target: ["protocol", "site_id"],
          inventory: [
            "object_type",
            "site_id",
            "region_id",
            "tenant_id",
            "status",
            "device_type_id",
            "protocol",
          ],
        },
        inventoryTypes: accessDataMock.inventoryTypes,
        uid: accessDataMock.uid,
      }) as unknown as ReturnType<typeof actual.useAccessData>,
    useAccessLabels: () =>
      ({
        role: (value: string) => ({ id: value }),
        subject: (value: string) => ({ id: value }),
        policySubject: (rule: { id: string; label?: string }) => ({
          id: rule.id,
          name: rule.label ?? rule.id,
        }),
      }) as unknown as ReturnType<typeof actual.useAccessLabels>,
  };
});

const listPoliciesMock = vi.hoisted(() => vi.fn());
vi.mock("@/features/access-control/api", async (importOriginal) => ({
  ...(await importOriginal<typeof AccessControlApi>()),
  listPolicies: listPoliciesMock,
}));

const inventoryMock = vi.hoisted(() => ({ listAllResources: vi.fn() }));
vi.mock("@/features/inventory/api", async (importOriginal) => ({
  ...(await importOriginal<typeof InventoryApi>()),
  listAllResources: inventoryMock.listAllResources,
}));

const secretsMock = vi.hoisted(() => ({ listAutomationSecrets: vi.fn() }));
vi.mock("@/features/automation-secrets/api", async (importOriginal) => ({
  ...(await importOriginal<typeof SecretsApi>()),
  listAutomationSecrets: secretsMock.listAutomationSecrets,
}));

vi.mock("@/shared/hooks/useTablePageSize", () => ({
  useTablePageSize: () => ({ value: 25, setValue: vi.fn(), isLoading: false }),
}));

const notifyMock = vi.hoisted(() => vi.fn());
vi.mock("@/shared/lib/notifications", () => ({ notify: notifyMock }));

/* ── Fixtures ──────────────────────────────────────────────────────────── */

type PolicyOverride = Partial<Omit<Policy, "id">> & { id?: string };

const mkPolicy = (over: PolicyOverride): Policy =>
  ({
    id: "pol-x",
    name: "Policy",
    description: "",
    effect: "allow",
    enabled: true,
    actions: [],
    subjects: [],
    scopes: [],
    ...over,
  }) as Policy;

// A richly-populated allow policy that lights up every list-cell branch and,
// on edit, the whole builder dialog (subjects >3, actions >2, scopes >2, a
// protocol attribute constraint).
const fullPolicy = mkPolicy({
  id: "pol-1",
  name: "Full access rule",
  description: "Broad allow rule",
  effect: "allow",
  enabled: true,
  actions: [
    { id: "a1", action: "READ" },
    { id: "a2", action: "CONNECT" },
    { id: "a3", action: "EXECUTE" },
  ],
  subjects: [
    { id: "user-1", kind: "user", value: "user:user-1", label: "alice" },
    { id: "group-1", kind: "group", value: "group:group-1", label: "SRE" },
    { id: "role-1", kind: "role", value: "role:role-1", label: "Admins" },
  ],
  scopes: [
    { id: "s1", type: "resource_type", value: "connection_target" },
    { id: "s2", type: "resource_type", value: "secret_variable" },
    { id: "s3", type: "resource", value: "secret_variable:sec-1" },
  ],
  constraints: { attributes: { protocol: "vnc" } },
});

// A minimal disabled deny policy exercising the singular/empty column branches
// (OFF badge, deny chip, em-dash subjects, Global scope).
const minimalPolicy = mkPolicy({
  id: "pol-2",
  name: "Locked deny rule",
  description: "",
  effect: "deny",
  enabled: false,
  actions: [{ id: "b1", action: "DELETE" }],
  subjects: [],
  scopes: [],
});

const page = (items: Policy[]) => ({ items, total: items.length });

/* Inventory types exactly as the vocabulary advertises them: a fully typed
   type, a read-only typed type and a coarse-only one. The frontend must derive
   every typed affordance from these facts. */
const INVENTORY_TYPES = [
  {
    objectType: "dcim.tag",
    actions: ["READ", "CREATE", "UPDATE", "DELETE"],
    typedActions: ["READ", "UPDATE"],
    typedScoping: true,
    constraintAttributeKeys: ["object_type", "tenant_id", "status"],
  },
  {
    objectType: "dcim.device",
    actions: ["READ", "CREATE", "UPDATE", "DELETE"],
    typedActions: ["READ"],
    typedScoping: true,
    constraintAttributeKeys: ["object_type", "site_id"],
  },
  {
    // Coarse-only: the registry knows the type, but it advertises no typed
    // projection, so it must never claim typed attributes.
    objectType: "ipam.prefix",
    actions: ["READ", "CREATE", "UPDATE", "DELETE"],
    typedActions: [],
    typedScoping: false,
    constraintAttributeKeys: [],
  },
];

// A typed Inventory policy persisted elsewhere: SCREAMING_SNAKE scope value,
// an object_type discriminator, a tenant facet and opaque nodes (an ip_range and
// a bare array with a null) the builder must re-emit verbatim.
const typedPolicy = mkPolicy({
  id: "pol-typed",
  name: "Tagged inventory read",
  actions: [{ id: "t1", action: "READ" }],
  scopes: [{ id: "ts1", type: "resource_type", value: "INVENTORY" }],
  constraints: {
    and: [
      { attributes: { object_type: "dcim.tag" } },
      { attributes: { tenant_id: "tenant-1" } },
      { ip_range: "10.0.0.0/8" },
      ["legacy-branch", null],
    ],
  },
});

// The ordinary case root reported: one attributes block mixing a string
// discriminator with a null value. parseConstraints keeps the whole block opaque
// (non-destructive), so the type exists only in the preserved JSON.
const mixedAttributeBlockPolicy = mkPolicy({
  id: "pol-mixed-block",
  name: "Mixed-value typed read",
  actions: [{ id: "mb1", action: "READ" }],
  scopes: [{ id: "mbs1", type: "resource_type", value: "INVENTORY" }],
  constraints: { attributes: { object_type: "dcim.device", tenant_id: null } },
});

// A discriminator buried in a preserved nested branch, with an opaque sibling:
// the editor cannot model either node, but the policy is typed for the server.
const nestedOpaqueTypePolicy = mkPolicy({
  id: "pol-nested-type",
  name: "Nested typed update",
  actions: [{ id: "nt1", action: "UPDATE" }],
  scopes: [{ id: "nts1", type: "resource_type", value: "INVENTORY" }],
  constraints: {
    and: [
      { ip_range: "10.0.0.0/8" },
      {
        or: [
          { attributes: { object_type: "dcim.device" } },
          { attributes: { object_type: "dcim.tag", tenant_id: null } },
        ],
      },
    ],
  },
});

/* ── Render helpers ───────────────────────────────────────────────────── */

function renderWith(ui: ReactElement, permissions?: PermissionsValue) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  const wrapped = permissions ? (
    <PermissionsContext.Provider value={permissions}>{ui}</PermissionsContext.Provider>
  ) : (
    <AllPermissions>{ui}</AllPermissions>
  );
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={["/access-control?tab=access"]}>{wrapped}</MemoryRouter>
    </QueryClientProvider>,
  );
}

const DENY_ALL: PermissionsValue = {
  roles: [],
  isAdmin: false,
  can: () => false,
  canAny: () => false,
  hasRole: () => false,
  userId: null,
  scopeKey: "test:deny-all",
};

/** Open the builder in create mode and return its page element. */
async function openCreateBuilder(): Promise<HTMLElement> {
  renderWith(<AccessPolicies />);
  await screen.findByText("Full access rule");
  fireEvent.click(screen.getByRole("button", { name: /new rule/i }));
  return screen.findByTestId("entity-editor-page");
}

/** The PermissionPicker group card whose header names `title`. */
function actionGroup(dialog: HTMLElement, title: string): HTMLElement {
  const header = within(dialog)
    .getAllByText(title)
    .find((element) => element.tagName === "P");
  return header!.closest("div.rounded-lg") as HTMLElement;
}

/** The typed-inventory checkbox for an exact canonical token (the row's mono
 *  token span is the discriminator; accessible names may concatenate). */
function objectTypeBox(dialog: HTMLElement, token: string): HTMLElement {
  const scope = within(dialog).getByTestId("policy-inventory-object-types");
  const row = Array.from(scope.querySelectorAll("label")).find((label) =>
    Array.from(label.querySelectorAll('[class*="font-mono"]')).some(
      (mono) => mono.textContent?.trim() === token,
    ),
  );
  if (!row) throw new Error(`object type row not found: ${token}`);
  return within(row as HTMLElement).getByRole("checkbox");
}

beforeEach(() => {
  vi.clearAllMocks();
  listPoliciesMock.mockResolvedValue(page([fullPolicy, minimalPolicy]));
  // Id-valued constraint keys resolve through the exhaustive entity loaders.
  inventoryMock.listAllResources.mockImplementation((entity: string) =>
    Promise.resolve(entity === "Tenants" ? [{ id: "tenant-1", name: "Acme" }] : []),
  );
  accessDataMock.inventoryTypes = INVENTORY_TYPES;
  secretsMock.listAutomationSecrets.mockResolvedValue([
    { id: "sec-1", key: "grad-token", description: null, has_value: true, is_masked: true, usage_count: 0, created_at: "2026-07-01T00:00:00Z" },
  ]);
});

describe("AccessPolicies list", () => {
  it("renders each policy's name, effect, actions and scope cells", async () => {
    renderWith(<AccessPolicies />);

    expect(await screen.findByText("Full access rule")).toBeInTheDocument();
    expect(screen.getByText("Locked deny rule")).toBeInTheDocument();

    // Effect chips (both allow and deny variants render).
    expect(screen.getByText("Allow")).toBeInTheDocument();
    expect(screen.getByText("Deny")).toBeInTheDocument();

    // Action chips: the first two actions render, the rest collapse into "+1".
    expect(screen.getByText("READ")).toBeInTheDocument();
    expect(screen.getByText("CONNECT")).toBeInTheDocument();

    // Scope chip resolves the localized resource-type label.
    expect(screen.getByText("Connection target")).toBeInTheDocument();
  });

  it("marks a disabled policy with an OFF badge and an empty (Global) scope", async () => {
    listPoliciesMock.mockResolvedValue(page([minimalPolicy]));
    renderWith(<AccessPolicies />);

    await screen.findByText("Locked deny rule");
    expect(screen.getByText("OFF")).toBeInTheDocument();
    // No scopes → the Global placeholder renders in the scope cell.
    expect(screen.getByText("Global")).toBeInTheDocument();
  });

  it("shows the empty state with a create action when there are no policies", async () => {
    listPoliciesMock.mockResolvedValue(page([]));
    renderWith(<AccessPolicies />);

    expect(await screen.findByText("No policies")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /create policy/i })).toBeInTheDocument();
  });

  it("surfaces a load error and retries on demand", async () => {
    listPoliciesMock.mockRejectedValueOnce(new Error("backend exploded"));
    renderWith(<AccessPolicies />);

    const alert = await screen.findByRole("alert");
    expect(within(alert).getByText("backend exploded")).toBeInTheDocument();

    // The retry control re-invokes the query (which now succeeds).
    fireEvent.click(within(alert).getByRole("button", { name: /retry/i }));
    expect(await screen.findByText("Full access rule")).toBeInTheDocument();
  });
});

describe("AccessPolicies enable/disable toggle", () => {
  it("disables an enabled policy from the row switch", async () => {
    listPoliciesMock.mockResolvedValue(page([fullPolicy]));
    accessDataMock.disablePolicy.mockResolvedValue(undefined);
    renderWith(<AccessPolicies />);
    await screen.findByText("Full access rule");

    fireEvent.click(screen.getByRole("switch"));

    await waitFor(() => expect(accessDataMock.disablePolicy).toHaveBeenCalledWith("pol-1"));
    expect(accessDataMock.enablePolicy).not.toHaveBeenCalled();
  });

  it("enables a disabled policy from the row switch", async () => {
    listPoliciesMock.mockResolvedValue(page([minimalPolicy]));
    accessDataMock.enablePolicy.mockResolvedValue(undefined);
    renderWith(<AccessPolicies />);
    await screen.findByText("Locked deny rule");

    fireEvent.click(screen.getByRole("switch"));

    await waitFor(() => expect(accessDataMock.enablePolicy).toHaveBeenCalledWith("pol-2"));
    expect(accessDataMock.disablePolicy).not.toHaveBeenCalled();
  });
});

describe("AccessPolicies create flow", () => {
  it("opens the builder dialog in create mode", async () => {
    renderWith(<AccessPolicies />);
    await screen.findByText("Full access rule");

    fireEvent.click(screen.getByRole("button", { name: /new rule/i }));

    const dialog = await screen.findByTestId("entity-editor-page");
    expect(within(dialog).getByRole("button", { name: /create policy/i })).toBeInTheDocument();
    // The name field starts empty.
    expect(within(dialog).getByLabelText(/^Name/)).toHaveValue("");
    expect(within(dialog).getByLabelText("Description")).toHaveValue("");
    expect(within(dialog).getByRole("group", { name: "Effect" })).toBeInTheDocument();
  });

  it("blocks save and shows an inline error when the name is empty", async () => {
    renderWith(<AccessPolicies />);
    await screen.findByText("Full access rule");
    fireEvent.click(screen.getByRole("button", { name: /new rule/i }));
    const dialog = await screen.findByTestId("entity-editor-page");

    fireEvent.click(within(dialog).getByRole("button", { name: /create policy/i }));

    expect(within(dialog).getByText("Name is required")).toBeInTheDocument();
    expect(accessDataMock.createPolicy).not.toHaveBeenCalled();
  });

  it("blocks save and notifies when no action is selected", async () => {
    renderWith(<AccessPolicies />);
    await screen.findByText("Full access rule");
    fireEvent.click(screen.getByRole("button", { name: /new rule/i }));
    const dialog = await screen.findByTestId("entity-editor-page");

    fireEvent.change(within(dialog).getByPlaceholderText("Read-only Access"), {
      target: { value: "My new rule" },
    });
    fireEvent.click(within(dialog).getByRole("button", { name: /create policy/i }));

    expect(notifyMock).toHaveBeenCalledWith("error", "Select at least one action");
    expect(accessDataMock.createPolicy).not.toHaveBeenCalled();
  });

  it("creates a policy with a name and selected actions", async () => {
    accessDataMock.createPolicy.mockResolvedValue(undefined);
    renderWith(<AccessPolicies />);
    await screen.findByText("Full access rule");
    fireEvent.click(screen.getByRole("button", { name: /new rule/i }));
    const dialog = await screen.findByTestId("entity-editor-page");

    fireEvent.change(within(dialog).getByPlaceholderText("Read-only Access"), {
      target: { value: "My new rule" },
    });
    // The toolbar "Select all" is a plain button (unlike the Radix checkboxes).
    fireEvent.click(within(dialog).getByRole("button", { name: /^select all$/i }));
    fireEvent.click(within(dialog).getByRole("button", { name: /create policy/i }));

    await waitFor(() => expect(accessDataMock.createPolicy).toHaveBeenCalledTimes(1));
    const payload = accessDataMock.createPolicy.mock.calls[0]![0];
    expect(payload).toMatchObject({ name: "My new rule", effect: "allow", enabled: true });
    expect(payload.actions.length).toBeGreaterThan(0);
    expect(payload.actions).toEqual(
      expect.arrayContaining([expect.objectContaining({ action: "READ" })]),
    );
  });
});

describe("AccessPolicies edit flow", () => {
  it("returns from the actual row menu's embedded editor to its connected trigger on Back", async () => {
    listPoliciesMock.mockResolvedValue(page([fullPolicy]));
    renderWith(<main id="main-content"><AccessPolicies /></main>);
    const trigger = await screen.findByRole("button", { name: "Actions: Full access rule" });
    trigger.focus();
    fireEvent.keyDown(trigger, { key: "Enter" });
    const edit = await screen.findByRole("menuitem", { name: "Edit" });
    edit.focus();
    fireEvent.keyDown(edit, { key: "Enter" });
    const editor = await screen.findByTestId("entity-editor-page");
    expect(within(editor).getByRole("heading", { level: 2, name: "Edit Policy" })).toBeVisible();
    fireEvent.click(within(editor).getByRole("button", { name: "Back" }));
    await waitFor(() => expect(trigger).toHaveFocus());
    expect(screen.queryByTestId("entity-editor-page")).toBeNull();
    expect(accessDataMock.updatePolicy).not.toHaveBeenCalled();
  });
  it("opens the builder pre-filled from an existing policy", async () => {
    listPoliciesMock.mockResolvedValue(page([fullPolicy]));
    renderWith(<AccessPolicies />);
    await screen.findByText("Full access rule");

    fireEvent.keyDown(screen.getByRole("button", { name: "Actions: Full access rule" }), { key: "Enter" });
    fireEvent.click(await screen.findByRole("menuitem", { name: "Edit" }));
    const dialog = await screen.findByTestId("entity-editor-page");

    expect(within(dialog).getByText("Edit Policy")).toBeInTheDocument();
    // Name seeded from the policy.
    expect(within(dialog).getByDisplayValue("Full access rule")).toBeInTheDocument();
    // The stored protocol attribute constraint round-trips into the preview.
    expect(within(dialog).getByText("Protocol = vnc")).toBeInTheDocument();
    // The effective-permissions preview leads with the (uppercased) effect.
    expect(within(dialog).getByText("ALLOW")).toBeInTheDocument();
    // A resolved subject label is shown (chip + preview).
    expect(within(dialog).getAllByText("alice").length).toBeGreaterThan(0);
  });

  it("saves edits through updatePolicy", async () => {
    listPoliciesMock.mockResolvedValue(page([fullPolicy]));
    accessDataMock.updatePolicy.mockResolvedValue(undefined);
    renderWith(<AccessPolicies />);
    await screen.findByText("Full access rule");
    fireEvent.keyDown(screen.getByRole("button", { name: "Actions: Full access rule" }), { key: "Enter" });
    fireEvent.click(await screen.findByRole("menuitem", { name: "Edit" }));
    const dialog = await screen.findByTestId("entity-editor-page");

    fireEvent.change(within(dialog).getByDisplayValue("Full access rule"), {
      target: { value: "Renamed rule" },
    });
    fireEvent.click(within(dialog).getByRole("button", { name: /save changes/i }));

    await waitFor(() => expect(accessDataMock.updatePolicy).toHaveBeenCalledTimes(1));
    const [id, payload] = accessDataMock.updatePolicy.mock.calls[0]!;
    expect(id).toBe("pol-1");
    expect(payload).toMatchObject({ name: "Renamed rule", effect: "allow" });
    // A connection-target policy is untouched by the typed Inventory path: its
    // attribute constraint round-trips unchanged and no object type is invented.
    expect(payload.constraints).toEqual({ attributes: { protocol: "vnc" } });
  });
});

describe("AccessPolicies delete flow", () => {
  it("cancels deletion without a write and returns focus to the row menu", async () => {
    listPoliciesMock.mockResolvedValue(page([minimalPolicy]));
    renderWith(<AccessPolicies />);
    const trigger = await screen.findByRole("button", { name: "Actions: Locked deny rule" });
    trigger.focus();
    fireEvent.keyDown(trigger, { key: "Enter" });
    fireEvent.click(await screen.findByRole("menuitem", { name: "Delete" }));
    fireEvent.click(within(await screen.findByRole("alertdialog")).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(trigger).toHaveFocus());
    expect(accessDataMock.deletePolicy).not.toHaveBeenCalled();
  });
  it("confirms then deletes a policy", async () => {
    listPoliciesMock.mockResolvedValue(page([minimalPolicy]));
    accessDataMock.deletePolicy.mockResolvedValue(undefined);
    renderWith(<AccessPolicies />);
    await screen.findByText("Locked deny rule");

    fireEvent.keyDown(screen.getByRole("button", { name: "Actions: Locked deny rule" }), { key: "Enter" });
    fireEvent.click(await screen.findByRole("menuitem", { name: "Delete" }));

    const confirm = await screen.findByRole("alertdialog");
    expect(within(confirm).getByText("Delete Policy")).toBeInTheDocument();
    fireEvent.click(within(confirm).getByRole("button", { name: "Delete" }));

    await waitFor(() => expect(accessDataMock.deletePolicy).toHaveBeenCalledWith("pol-2"));
  });
});

describe("AccessPolicies permission gating", () => {
  it("keeps delete-only controls independent from update controls", async () => {
    listPoliciesMock.mockResolvedValue(page([fullPolicy]));
    renderWith(<AccessPolicies />, { ...DENY_ALL, can: action => action === "READ" || action === "DELETE" });
    expect(await screen.findByRole("switch")).toBeDisabled();
    fireEvent.keyDown(await screen.findByRole("button", { name: "Actions: Full access rule" }), { key: "Enter" });
    expect(await screen.findByRole("menuitem", { name: "Delete" })).toBeEnabled();
    expect(screen.queryByRole("menuitem", { name: "Edit" })).toBeNull();
    expect(screen.queryByRole("button", { name: /new rule/i })).toBeNull();
  });
  it("hides mutation affordances for a read-only viewer", async () => {
    listPoliciesMock.mockResolvedValue(page([fullPolicy]));
    renderWith(<AccessPolicies />, DENY_ALL);
    await screen.findByText("Full access rule");

    expect(screen.queryByRole("button", { name: /new rule/i })).toBeNull();
    expect(screen.queryByRole("button", { name: "Edit" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Delete" })).toBeNull();
    expect(screen.queryByRole("button", { name: /^Actions:/ })).toBeNull();
    // The enabled switch is still shown but not operable.
    expect(screen.getByRole("switch")).toBeDisabled();
  });
});

describe("AccessPolicies typed Inventory authoring", () => {
  const selectInventoryScope = (dialog: HTMLElement) =>
    fireEvent.click(within(dialog).getByRole("checkbox", { name: /^inventory/i }));

  const openEditBuilder = async (policy: Policy): Promise<HTMLElement> => {
    listPoliciesMock.mockResolvedValue(page([policy]));
    renderWith(<AccessPolicies />);
    await screen.findByText(policy.name);
    fireEvent.keyDown(screen.getByRole("button", { name: `Actions: ${policy.name}` }), { key: "Enter" });
    fireEvent.click(await screen.findByRole("menuitem", { name: "Edit" }));
    return screen.findByTestId("entity-editor-page");
  };

  it("authors a typed READ rule from the advertised type and a tenant attribute", async () => {
    accessDataMock.createPolicy.mockResolvedValue(undefined);
    const dialog = await openCreateBuilder();

    fireEvent.change(within(dialog).getByPlaceholderText("Read-only Access"), {
      target: { value: "Tagged read" },
    });
    selectInventoryScope(dialog);

    // The coarse Inventory key union (protocol, device_type_id, …) is not
    // offered: a typed rule starts from an object type.
    expect(
      within(dialog).getByText(/Select an inventory object type to add typed conditions/),
    ).toBeInTheDocument();
    expect(within(dialog).queryByRole("button", { name: /add condition/i })).toBeNull();
    // A coarse-only type never claims typed authoring.
    expect(within(dialog).queryByRole("checkbox", { name: /ipam\.prefix/ })).toBeNull();

    fireEvent.click(within(dialog).getByRole("checkbox", { name: /dcim\.tag/ }));
    expect(within(dialog).queryByText(/stays a coarse Inventory rule/)).toBeNull();
    fireEvent.click(
      within(actionGroup(dialog, "Inventory")).getByRole("checkbox", { name: /^read/i }),
    );
    // The type supplies tenant_id, so its hierarchy tab becomes authorable.
    fireEvent.click(within(dialog).getByRole("button", { name: /^tenant/i }));
    fireEvent.click(await within(dialog).findByRole("checkbox", { name: "Acme" }));

    fireEvent.click(within(dialog).getByRole("button", { name: /create policy/i }));

    await waitFor(() => expect(accessDataMock.createPolicy).toHaveBeenCalledTimes(1));
    const payload = accessDataMock.createPolicy.mock.calls[0]![0] as Omit<Policy, "id">;
    // One Inventory resource type, unchanged by the typed selection.
    expect(payload.scopes).toEqual([
      expect.objectContaining({ type: "resource_type", value: "inventory" }),
    ]);
    expect(payload.actions).toEqual([expect.objectContaining({ action: "READ" })]);
    expect(payload.constraints).toEqual({
      and: expect.arrayContaining([
        { attributes: { object_type: "dcim.tag" } },
        { attributes: { tenant_id: "tenant-1" } },
      ]),
    });
    expect((payload.constraints as { and: unknown[] }).and).toHaveLength(2);
  });

  it("keeps a coarse Inventory rule saveable without an object type", async () => {
    accessDataMock.createPolicy.mockResolvedValue(undefined);
    const dialog = await openCreateBuilder();

    fireEvent.change(within(dialog).getByPlaceholderText("Read-only Access"), {
      target: { value: "Coarse inventory write" },
    });
    selectInventoryScope(dialog);
    expect(within(dialog).getByText(/stays a coarse Inventory rule/)).toBeInTheDocument();
    fireEvent.click(
      within(actionGroup(dialog, "Inventory")).getByRole("checkbox", { name: /^update/i }),
    );
    fireEvent.click(within(dialog).getByRole("button", { name: /create policy/i }));

    await waitFor(() => expect(accessDataMock.createPolicy).toHaveBeenCalledTimes(1));
    const payload = accessDataMock.createPolicy.mock.calls[0]![0] as Omit<Policy, "id">;
    expect(payload.actions).toEqual([expect.objectContaining({ action: "UPDATE" })]);
    expect(payload.constraints).toBeUndefined();
  });

  it("blocks a typed action the type does not enforce, then saves it coarse", async () => {
    accessDataMock.createPolicy.mockResolvedValue(undefined);
    const dialog = await openCreateBuilder();

    fireEvent.change(within(dialog).getByPlaceholderText("Read-only Access"), {
      target: { value: "Read-only inventory" },
    });
    selectInventoryScope(dialog);
    fireEvent.click(
      within(actionGroup(dialog, "Inventory")).getByRole("checkbox", { name: /^update/i }),
    );
    expect(
      within(actionGroup(dialog, "Inventory")).getByRole("checkbox", { name: /^update/i }),
    ).toBeChecked();
    // dcim.device advertises typed READ only.
    fireEvent.click(within(dialog).getByRole("checkbox", { name: /dcim\.device/ }));

    // The action is not silently dropped and the reason is explicit.
    expect(
      within(actionGroup(dialog, "Inventory")).getByRole("checkbox", { name: /^update/i }),
    ).toBeChecked();
    const problem = "Action UPDATE is not enforced for the selected inventory type.";
    expect(within(dialog).getByText(problem)).toBeInTheDocument();

    fireEvent.click(within(dialog).getByRole("button", { name: /create policy/i }));
    expect(accessDataMock.createPolicy).not.toHaveBeenCalled();
    expect(notifyMock).toHaveBeenCalledWith("error", problem);

    // Clearing the type keeps the same draft and makes it a coarse UPDATE rule.
    fireEvent.click(within(dialog).getByRole("checkbox", { name: /dcim\.device/ }));
    expect(within(dialog).queryByText(problem)).toBeNull();
    fireEvent.click(within(dialog).getByRole("button", { name: /create policy/i }));
    await waitFor(() => expect(accessDataMock.createPolicy).toHaveBeenCalledTimes(1));
  });

  it("intersects typed actions and keys when several object types are selected", async () => {
    const dialog = await openCreateBuilder();
    fireEvent.change(within(dialog).getByPlaceholderText("Read-only Access"), {
      target: { value: "Two inventory types" },
    });
    selectInventoryScope(dialog);
    fireEvent.click(within(dialog).getByRole("checkbox", { name: /dcim\.tag/ }));
    fireEvent.click(within(dialog).getByRole("checkbox", { name: /dcim\.device/ }));

    // dcim.tag supports UPDATE and tenant_id, dcim.device supports neither: a
    // combination must satisfy every named discriminator, so both are withheld.
    expect(
      within(actionGroup(dialog, "Inventory")).getByRole("checkbox", { name: /^update/i }),
    ).toBeDisabled();
    expect(within(dialog).getByRole("button", { name: /^tenant/i })).toBeDisabled();

    // Dropping the type that lacks them restores the wider capability.
    fireEvent.click(within(dialog).getByRole("checkbox", { name: /dcim\.device/ }));
    expect(
      within(actionGroup(dialog, "Inventory")).getByRole("checkbox", { name: /^update/i }),
    ).toBeEnabled();
    expect(within(dialog).getByRole("button", { name: /^tenant/i })).toBeEnabled();
  });

  it("reports a typed rule on a key the selected type does not supply and keeps the draft", async () => {
    const dialog = await openEditBuilder({
      ...typedPolicy,
      constraints: {
        and: [
          { attributes: { object_type: "dcim.device" } },
          { attributes: { tenant_id: "tenant-1" } },
        ],
      },
    });

    expect(within(dialog).getByRole("checkbox", { name: /dcim\.device/ })).toBeChecked();
    // dcim.device supplies site_id, not tenant_id: the tenant tab is disabled and
    // the authored value is explained rather than deleted.
    expect(within(dialog).getByRole("button", { name: /^site/i })).toBeEnabled();
    expect(within(dialog).getByRole("button", { name: /^tenant/i })).toBeDisabled();
    expect(
      within(dialog).getByText("Attribute tenant_id is not supplied by the selected inventory type."),
    ).toBeInTheDocument();

    fireEvent.click(within(dialog).getByRole("button", { name: /save changes/i }));
    expect(accessDataMock.updatePolicy).not.toHaveBeenCalled();
    expect(within(dialog).getByDisplayValue("Tagged inventory read")).toBeInTheDocument();
  });

  it("round-trips opaque, array and null constraint nodes without rewriting the policy", async () => {
    accessDataMock.updatePolicy.mockResolvedValue(undefined);
    const dialog = await openEditBuilder(typedPolicy);

    expect(within(dialog).getByRole("checkbox", { name: /dcim\.tag/ })).toBeChecked();
    fireEvent.change(within(dialog).getByLabelText("Description"), { target: { value: "kept" } });
    fireEvent.click(within(dialog).getByRole("button", { name: /save changes/i }));

    await waitFor(() => expect(accessDataMock.updatePolicy).toHaveBeenCalledTimes(1));
    const [, payload] = accessDataMock.updatePolicy.mock.calls[0]!;
    expect(payload.constraints).toEqual(typedPolicy.constraints);
    // The persisted SCREAMING_SNAKE scope value is not rewritten either.
    expect(payload.scopes).toEqual(typedPolicy.scopes);
  });

  it("recognises a typed rule whose discriminator sits in a mixed string+null block", async () => {
    accessDataMock.updatePolicy.mockResolvedValue(undefined);
    const dialog = await openEditBuilder(mixedAttributeBlockPolicy);

    // The whole attributes block is preserved opaquely, yet its discriminator
    // still identifies the rule as typed.
    const device = objectTypeBox(dialog, "dcim.device");
    expect(device).toBeChecked();
    expect(device).toBeDisabled();
    expect(within(dialog).getByText("kept in a stored condition")).toBeInTheDocument();
    expect(within(dialog).queryByText(/stays a coarse Inventory rule/)).toBeNull();
    // The preview must not read as an unconstrained rule.
    expect(
      within(dialog).getByText("where a stored complex condition also applies"),
    ).toBeInTheDocument();

    // The server's read-only typed contract applies even though the editor cannot
    // edit the preserved discriminator.
    const update = within(actionGroup(dialog, "Inventory")).getByRole("checkbox", {
      name: /^update/i,
    });
    expect(update).toBeDisabled();

    // A preserved-only type cannot receive new condition rows from this form.
    expect(within(dialog).getByText(/stored inside a complex condition/)).toBeInTheDocument();
    expect(within(dialog).queryByRole("button", { name: /add condition/i })).toBeNull();

    fireEvent.click(within(dialog).getByRole("button", { name: /save changes/i }));
    await waitFor(() => expect(accessDataMock.updatePolicy).toHaveBeenCalledTimes(1));
    const [, payload] = accessDataMock.updatePolicy.mock.calls[0]!;
    expect(payload.constraints).toEqual({
      attributes: { object_type: "dcim.device", tenant_id: null },
    });
    expect(payload.actions).toEqual([expect.objectContaining({ action: "READ" })]);
  });

  it("blocks a typed Save for a discriminator inside an opaque branch without flattening it", async () => {
    accessDataMock.updatePolicy.mockResolvedValue(undefined);
    const dialog = await openEditBuilder(nestedOpaqueTypePolicy);

    expect(objectTypeBox(dialog, "dcim.device")).toBeChecked();
    expect(objectTypeBox(dialog, "dcim.device")).toBeDisabled();
    expect(objectTypeBox(dialog, "dcim.tag")).toBeChecked();
    expect(objectTypeBox(dialog, "dcim.tag")).toBeDisabled();
    expect(within(dialog).queryByText(/stays a coarse Inventory rule/)).toBeNull();

    // dcim.device is read-only typed, so the stored UPDATE is not saveable; the
    // action stays selected and removable instead of being dropped.
    const inventoryGroup = actionGroup(dialog, "Inventory");
    const update = within(inventoryGroup).getByRole("checkbox", { name: /^update/i });
    const problem = "Action UPDATE is not enforced for the selected inventory type.";
    expect(update).toBeChecked();
    expect(within(dialog).getByText(problem)).toBeInTheDocument();

    fireEvent.click(within(dialog).getByRole("button", { name: /save changes/i }));
    expect(accessDataMock.updatePolicy).not.toHaveBeenCalled();

    // Once removed, the action is no longer advertised for this type.
    fireEvent.click(update);
    const removedUpdate = within(inventoryGroup).getByRole("checkbox", { name: /^update/i });
    expect(removedUpdate).not.toBeChecked();
    expect(removedUpdate).toBeDisabled();
    fireEvent.click(within(inventoryGroup).getByRole("checkbox", { name: /^read/i }));
    expect(within(dialog).queryByText(problem)).toBeNull();

    fireEvent.click(within(dialog).getByRole("button", { name: /save changes/i }));
    await waitFor(() => expect(accessDataMock.updatePolicy).toHaveBeenCalledTimes(1));
    const [, payload] = accessDataMock.updatePolicy.mock.calls[0]!;
    expect(payload.actions).toEqual([expect.objectContaining({ action: "READ" })]);
    // The opaque branch (and its null value) is re-emitted exactly as stored.
    expect(payload.constraints).toEqual(nestedOpaqueTypePolicy.constraints);
  });

  it("keeps the draft open when the save is rejected", async () => {    accessDataMock.updatePolicy.mockRejectedValue(new Error("backend said no"));
    const dialog = await openEditBuilder(fullPolicy);

    fireEvent.change(within(dialog).getByDisplayValue("Full access rule"), {
      target: { value: "Renamed rule" },
    });
    fireEvent.click(within(dialog).getByRole("button", { name: /save changes/i }));

    await waitFor(() => expect(accessDataMock.updatePolicy).toHaveBeenCalledTimes(1));
    const editor = screen.getByTestId("entity-editor-page");
    expect(within(editor).getByDisplayValue("Renamed rule")).toBeInTheDocument();
  });

  it("offers no typed authoring when the server advertises no inventory types", async () => {
    accessDataMock.inventoryTypes = [];
    accessDataMock.createPolicy.mockResolvedValue(undefined);
    const dialog = await openCreateBuilder();

    fireEvent.change(within(dialog).getByPlaceholderText("Read-only Access"), {
      target: { value: "Coarse only" },
    });
    selectInventoryScope(dialog);

    expect(
      within(dialog).getByText(
        "The server advertises no typed inventory types, so typed conditions are unavailable.",
      ),
    ).toBeInTheDocument();
    expect(within(dialog).queryByRole("checkbox", { name: /dcim\.tag/ })).toBeNull();
    expect(within(dialog).queryByRole("button", { name: /add condition/i })).toBeNull();

    fireEvent.click(
      within(actionGroup(dialog, "Inventory")).getByRole("checkbox", { name: /^read/i }),
    );
    fireEvent.click(within(dialog).getByRole("button", { name: /create policy/i }));
    await waitFor(() => expect(accessDataMock.createPolicy).toHaveBeenCalledTimes(1));
    const payload = accessDataMock.createPolicy.mock.calls[0]![0] as Omit<Policy, "id">;
    expect(payload.constraints).toBeUndefined();
  });
});
