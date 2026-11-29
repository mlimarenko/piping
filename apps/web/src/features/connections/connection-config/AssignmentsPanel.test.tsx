import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import type * as InventoryApi from "@/features/inventory/api";
import type * as ConnectionApi from "./api";
import type { ConnConfAssignment } from "./api";
import AssignmentsPanel from "./AssignmentsPanel";

const api = vi.hoisted(() => ({ listAssignments: vi.fn(), deleteAssignment: vi.fn(), updateAssignment: vi.fn(), createAssignment: vi.fn() }));
const notifyMock = vi.hoisted(() => vi.fn());
vi.mock("./api", async original => ({ ...await original<typeof ConnectionApi>(), ...api }));
vi.mock("@/shared/lib/notifications", () => ({ notify: notifyMock }));
vi.mock("@/features/inventory/api", async original => ({
  ...await original<typeof InventoryApi>(),
  listResources: vi.fn().mockResolvedValue({ items: [{ id: "device-1", name: "Router Berlin" }] }),
}));

const assignment: ConnConfAssignment = {
  id: "assignment-1", record_id: "record-1", scope_type: "device", scope_id: "device-1",
  weight: 3, enabled: true, created_at: "2026-10-05T00:00:00Z",
};

function renderPanel(permissions = ["READ", "UPDATE", "DELETE"]) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <PermissionsContext.Provider value={{ roles: [], isAdmin: false,
        can: action => permissions.includes(action), canAny: () => false, hasRole: () => false, userId: null, scopeKey: `test:assignments:${permissions.join(",")}` }}>
        <AssignmentsPanel recordId="record-1" />
      </PermissionsContext.Provider>
    </QueryClientProvider>,
  );
}

beforeEach(() => {
  vi.clearAllMocks();
  api.listAssignments.mockResolvedValue([assignment]);
  api.deleteAssignment.mockResolvedValue(undefined);
});
afterEach(() => {
  // Let Radix restore focus before Vitest replaces the document.
  vi.useFakeTimers(); cleanup(); vi.runOnlyPendingTimers(); vi.useRealTimers();
});

describe("assignment row actions", () => {
  it("offers disabled assignments to editors and restores focus to the direct action", async () => {
    api.listAssignments.mockResolvedValue([{ ...assignment, enabled: false }]);
    renderPanel();
    const button = await screen.findByRole("button", { name: "Edit assignment" });
    expect(screen.getByRole("columnheader", { name: /Assignment status/ })).toBeInTheDocument();
    fireEvent.click(button);
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByRole("switch", { name: "Enabled" })).not.toBeChecked();
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(button).toHaveFocus());
  });

  it("does not offer a disabled assignment edit without update permission", async () => {
    api.listAssignments.mockResolvedValue([{ ...assignment, enabled: false }]);
    renderPanel(["READ"]);
    expect(await screen.findByText("Disabled")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Edit assignment" })).not.toBeInTheDocument();
  });

  it("supports menu arrows, Escape and returning focus without invoking an action", async () => {
    renderPanel();
    const trigger = await screen.findByRole("button", { name: "Actions: Router Berlin" });
    trigger.focus();
    fireEvent.keyDown(trigger, { key: "ArrowDown" });
    const edit = await screen.findByRole("menuitem", { name: "Edit" });
    await waitFor(() => expect(edit).toHaveFocus());
    fireEvent.keyDown(edit, { key: "ArrowDown" });
    const remove = screen.getByRole("menuitem", { name: "Remove assignment" });
    await waitFor(() => expect(remove).toHaveFocus());
    fireEvent.keyDown(remove, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("menu")).not.toBeInTheDocument());
    await waitFor(() => expect(trigger).toHaveFocus());
    expect(api.deleteAssignment).not.toHaveBeenCalled();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it("edits the selected assignment and returns focus to its menu invoker on cancel", async () => {
    renderPanel();
    const trigger = await screen.findByRole("button", { name: "Actions: Router Berlin" });
    fireEvent.pointerDown(trigger, { button: 0, ctrlKey: false });
    fireEvent.click(await screen.findByRole("menuitem", { name: "Edit" }));
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByRole("spinbutton", { name: "Weight" })).toHaveValue(3);
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    await waitFor(() => expect(trigger).toHaveFocus());
    expect(api.deleteAssignment).not.toHaveBeenCalled();
  });

  it("keeps the remove callback on the same assignment", async () => {
    renderPanel(["READ", "DELETE"]);
    fireEvent.pointerDown(await screen.findByRole("button", { name: "Actions: Router Berlin" }), { button: 0, ctrlKey: false });
    expect(screen.queryByRole("menuitem", { name: "Edit" })).not.toBeInTheDocument();
    fireEvent.click(await screen.findByRole("menuitem", { name: "Remove assignment" }));
    await waitFor(() => expect(api.deleteAssignment).toHaveBeenCalledWith("assignment-1"));
  });

  it("does not render an empty trigger without update or delete permission", async () => {
    renderPanel(["READ"]);
    expect(await screen.findByText("Router Berlin")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^Actions:/ })).not.toBeInTheDocument();
    const weight = screen.getByRole("spinbutton", { name: "Weight" });
    expect(weight).toBeDisabled();
    expect(weight).toHaveAccessibleDescription(i18n.t("connectionConfig.assignments.weightReadOnly"));
    expect(screen.getByText(i18n.t("connectionConfig.assignments.weightReadOnly"))).toBeInTheDocument();
  });

  it("names an unresolved scope instead of exposing its wire id", async () => {
    api.listAssignments.mockResolvedValue([{ ...assignment, scope_id: "11111111-1111-4111-8111-111111111111" }]);
    renderPanel(["READ", "DELETE"]);
    expect(await screen.findByRole("button", { name: `Actions: ${i18n.t("connectionConfig.assignments.scopeUnavailable")}` })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /11111111/ })).not.toBeInTheDocument();
  });

  it("keeps the load failure readable and retries without a raw backend message", async () => {
    api.listAssignments.mockRejectedValueOnce(new Error("upstream detail"));
    renderPanel();
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent(i18n.t("connectionConfig.assignments.loadError"));
    expect(screen.queryByText("upstream detail")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: i18n.t("retry") }));
    expect(await screen.findByText("Router Berlin")).toBeInTheDocument();
  });

  it("localizes a failed removal and keeps the assignment row", async () => {
    api.deleteAssignment.mockRejectedValueOnce(new Error("upstream detail"));
    renderPanel(["READ", "DELETE"]);
    fireEvent.pointerDown(await screen.findByRole("button", { name: "Actions: Router Berlin" }), { button: 0, ctrlKey: false });
    fireEvent.click(await screen.findByRole("menuitem", { name: "Remove assignment" }));
    await waitFor(() => expect(notifyMock).toHaveBeenCalledWith("error", i18n.t("connectionConfig.assignments.removeFailed")));
    expect(screen.queryByText("upstream detail")).not.toBeInTheDocument();
    expect(screen.getByText("Router Berlin")).toBeInTheDocument();
  });

  it("keeps the typed weight when the update fails", async () => {
    api.updateAssignment.mockRejectedValueOnce(new Error("upstream detail"));
    renderPanel();
    const weight = await screen.findByRole("spinbutton", { name: "Weight" });
    fireEvent.change(weight, { target: { value: "9" } });
    fireEvent.blur(weight);
    await waitFor(() => expect(notifyMock).toHaveBeenCalledWith("error", i18n.t("connectionConfig.assignments.updateFailed")));
    expect(screen.getByRole("spinbutton", { name: "Weight" })).toHaveValue(9);
    expect(screen.queryByText("upstream detail")).not.toBeInTheDocument();
  });
});
