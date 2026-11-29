import { fireEvent, render as rtlRender, screen } from "@testing-library/react";
import type { ReactElement } from "react";
import "@/shared/i18n";
import { vi } from "vitest";
import { ConnectionTreeEditor } from "./ConnectionTreeEditor";
import { DEFAULT_TREE_CONFIG } from "@/shared/settings/treeConfig";
import { TooltipProvider } from "@/shared/ui-primitives/tooltip";

const render = (ui: ReactElement) => rtlRender(<TooltipProvider delayDuration={0}>{ui}</TooltipProvider>);

describe("ConnectionTreeEditor", () => {
  it("shows the enabled tree action hint on keyboard focus", async () => {
    render(<ConnectionTreeEditor value={{ ...DEFAULT_TREE_CONFIG, mode: "custom" }} onChange={vi.fn()} />);
    const button = screen.getAllByRole("button", { name: "Move down" })[0];
    expect(button).toBeEnabled();
    button?.focus();
    expect(await screen.findByRole("tooltip")).toHaveTextContent("Move down");
  });
  it("seeds a custom hierarchy from actual auto order", () => {
    const onChange = vi.fn();
    render(<ConnectionTreeEditor value={DEFAULT_TREE_CONFIG} onChange={onChange} autoOrder={["site", "role"]} />);
    fireEvent.click(screen.getByRole("button", { name: /custom/i }));
    expect(onChange).toHaveBeenCalledWith({ ...DEFAULT_TREE_CONFIG, mode: "custom", order: ["site", "role"] });
  });
  it("preserves an empty actual auto order", () => {
    const onChange = vi.fn();
    render(<ConnectionTreeEditor value={DEFAULT_TREE_CONFIG} onChange={onChange} autoOrder={[]} />);
    fireEvent.click(screen.getByRole("button", { name: /custom/i }));
    expect(onChange).toHaveBeenCalledWith({ ...DEFAULT_TREE_CONFIG, mode: "custom", order: [] });
  });
  it("disables all tree controls when disabled", () => {
    const onChange = vi.fn();
    render(<ConnectionTreeEditor value={{ ...DEFAULT_TREE_CONFIG, mode: "custom" }} onChange={onChange} disabled />);
    for (const role of ["button", "switch", "combobox"] as const) {
      for (const control of screen.getAllByRole(role)) {
        expect(control).toBeDisabled();
        fireEvent.click(control);
      }
    }
    expect(onChange).not.toHaveBeenCalled();
  });
});
