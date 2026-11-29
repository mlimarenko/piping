import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import PermissionGroupGrid from "./PermissionGroupGrid";

describe("PermissionGroupGrid", () => {
  it("shows a disabled reason without hover and associates it with the checkbox", () => {
    render(<PermissionGroupGrid groups={[{ key: "one", title: "Access", items: [
      { value: "read", label: "Read", disabled: true, disabledReason: "Requires approval" },
    ] }]} selectedValues={new Set()} onToggleValue={vi.fn()} emptyLabel="Empty" />);
    const checkbox = screen.getByRole("checkbox", { name: "Read" });
    expect(checkbox).toBeDisabled();
    expect(checkbox).toHaveAccessibleDescription("Requires approval");
    expect(screen.getByText("Requires approval")).toBeVisible();
  });

  it("keeps a description available on focus and selection functional", () => {
    const onToggleValue = vi.fn();
    render(<PermissionGroupGrid groups={[{ key: "one", title: "Access", items: [
      { value: "read", label: "Read", description: "Read resources" },
    ] }]} selectedValues={new Set()} onToggleValue={onToggleValue} emptyLabel="Empty" />);
    const checkbox = screen.getByRole("checkbox", { name: "Read" });
    fireEvent.focus(checkbox);
    expect(screen.getByRole("tooltip")).toHaveTextContent("Read resources");
    fireEvent.click(checkbox);
    expect(onToggleValue).toHaveBeenCalledWith("read");
  });
});
