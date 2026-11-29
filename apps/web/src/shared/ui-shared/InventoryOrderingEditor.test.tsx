import { fireEvent, render as rtlRender, screen, within } from "@testing-library/react";
import type { ReactElement } from "react";
import { describe, expect, it, vi } from "vitest";
import { InventoryOrderingEditor } from "./InventoryOrderingEditor";
import { TooltipProvider } from "@/shared/ui-primitives/tooltip";

const render = (ui: ReactElement) => rtlRender(<TooltipProvider delayDuration={0}>{ui}</TooltipProvider>);

describe("InventoryOrderingEditor", () => {
  it("replaces a field in place without offering duplicate or unavailable keys", () => {
    const onChange = vi.fn();
    render(<InventoryOrderingEditor value={[
      { field: "name", direction: "asc" },
      { field: "role", direction: "desc", category_value_ids: ["a"] },
      { field: "secret", direction: "asc" },
    ]} onChange={onChange} availableFields={[
      { key: "name", label: "Name", kind: "scalar" },
      { key: "role", label: "Role", kind: "category", categoryOptions: [{ id: "a", label: "Router" }] },
      { key: "site", label: "Site", kind: "scalar" },
    ]} />);
    fireEvent.click(screen.getByRole("combobox", { name: /field 2/i }));
    expect(screen.getByRole("option", { name: "Role" })).toBeInTheDocument();
    expect(screen.queryByRole("option", { name: "Name" })).not.toBeInTheDocument();
    expect(screen.queryByRole("option", { name: /secret|unavailable/i })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("option", { name: "Site" }));
    expect(onChange).toHaveBeenCalledWith([
      { field: "name", direction: "asc" },
      { field: "site", direction: "desc" },
    ]);
  });
  it("does not persist unavailable fields when editing another key", () => {
    const onChange = vi.fn();
    render(<InventoryOrderingEditor value={[{ field: "secret", direction: "asc" }, { field: "name", direction: "asc" }]} onChange={onChange} availableFields={[{ key: "name", label: "Name", kind: "scalar" }]} />);
    fireEvent.click(screen.getByRole("button", { name: /direction 2/i }));
    expect(onChange).toHaveBeenCalledWith([{ field: "name", direction: "desc" }]);
    expect(screen.queryByText("secret")).not.toBeInTheDocument();
  });
  it("disables editing", () => {
    render(<InventoryOrderingEditor disabled value={[{ field: "name", direction: "asc" }]} onChange={vi.fn()} availableFields={[{ key: "name", label: "Name", kind: "scalar" }]} />);
    expect(screen.getByRole("button", { name: /direction 1/i })).toBeDisabled();
    expect(screen.getByRole("combobox", { name: /add ordering key/i })).toBeDisabled();
  });
  it("reorders category values through the keyboard menu", () => {
    const onChange = vi.fn();
    render(<InventoryOrderingEditor value={[{ field: "role", direction: "asc", category_value_ids: ["a", "b"] }]} onChange={onChange} availableFields={[{ key: "role", label: "Role", kind: "category", categoryOptions: [{ id: "a", label: "Router" }, { id: "b", label: "Switch" }] }]} />);
    fireEvent.keyDown(screen.getByRole("button", { name: /actions switch/i }), { key: "Enter" });
    fireEvent.click(screen.getByRole("menuitem", { name: /move up/i }));
    expect(onChange).toHaveBeenCalledWith([{ field: "role", direction: "asc", category_value_ids: ["b", "a"] }]);
  });
  it("keeps long category lists keyboard-accessible and editable", () => {
    const options = Array.from({ length: 25 }, (_, i) => ({ id: String(i), label: `Site ${i + 1}` }));
    const onChange = vi.fn();
    render(<InventoryOrderingEditor value={[{ field: "site", direction: "asc", category_value_ids: options.slice(0, 24).map((option) => option.id) }]} onChange={onChange} availableFields={[{ key: "site", label: "Site", kind: "category", categoryOptions: options }]} />);
    const list = screen.getByRole("region", { name: /category order site/i });
    list.focus();
    expect(list).toHaveFocus();
    fireEvent.keyDown(within(list).getByRole("button", { name: /actions site 24/i }), { key: "Enter" });
    fireEvent.click(screen.getByRole("menuitem", { name: /move up/i }));
    expect(onChange).toHaveBeenCalledWith([{ field: "site", direction: "asc", category_value_ids: [...options.slice(0, 22).map((option) => option.id), "23", "22"] }]);
    fireEvent.click(screen.getByRole("combobox", { name: /add category site/i }));
    expect(screen.getByRole("option", { name: "Site 25" })).toBeInTheDocument();
  });
});
