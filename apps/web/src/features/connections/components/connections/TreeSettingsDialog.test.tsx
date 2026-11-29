import { act, fireEvent, render as rtlRender, screen, waitFor } from "@testing-library/react";
import type { ReactElement } from "react";
import "@/shared/i18n";
import { vi } from "vitest";
import TreeSettingsDialog from "./TreeSettingsDialog";
import { DEFAULT_TREE_CONFIG, type TreeConfig } from "@/shared/settings/treeConfig";
import { TooltipProvider } from "@/shared/ui-primitives/tooltip";

const render = (ui: ReactElement) => rtlRender(ui, { wrapper: ({ children }) => <TooltipProvider>{children}</TooltipProvider> });

function setup(config: TreeConfig = DEFAULT_TREE_CONFIG) {
  const setConfig = vi.fn<(value: TreeConfig) => Promise<boolean>>().mockResolvedValue(true);
  const resetConfig = vi.fn<() => Promise<boolean>>().mockResolvedValue(true);
  const onOpenChange = vi.fn();
  const props = { open: true, onOpenChange, config, autoOrder: ["site"] as const, setConfig, resetConfig };
  const view = render(<TreeSettingsDialog {...props} autoOrder={[...props.autoOrder]} />);
  return { ...view, props, setConfig, resetConfig, onOpenChange };
}
const save = () => screen.getByRole("button", { name: /^save$/i });
const cancel = () => screen.getByRole("button", { name: /cancel/i });
const reset = () => screen.getByRole("button", { name: /use system setting/i });
const change = () => fireEvent.click(screen.getByRole("button", { name: "RDP" }));

describe("TreeSettingsDialog", () => {
  it("saves the selected connection button placement with the existing protocols", async () => {
    const { setConfig, onOpenChange } = setup();
    const hover = screen.getByRole("button", { name: "In the list on hover" });
    const inspector = screen.getByRole("button", { name: "Only in the host card" });
    expect(hover).toHaveAttribute("aria-pressed", "true");
    fireEvent.click(inspector);
    expect(inspector).toHaveAttribute("aria-pressed", "true");
    expect(setConfig).not.toHaveBeenCalled();
    fireEvent.click(save());
    await waitFor(() => expect(onOpenChange).toHaveBeenCalledWith(false));
    expect(setConfig).toHaveBeenCalledWith({
      ...DEFAULT_TREE_CONFIG,
      quickAccess: { ...DEFAULT_TREE_CONFIG.quickAccess, connectionPlacement: "inspector" },
    });
  });
  it("does not save an unchanged custom layout after a boolean is toggled twice", () => {
    const { setConfig, resetConfig } = setup({ ...DEFAULT_TREE_CONFIG, mode: "custom", order: ["site", "role"] });
    const toggle = screen.getByRole("switch", { name: /missing/i });
    fireEvent.click(toggle);
    expect(save()).toBeEnabled();
    fireEvent.click(toggle);
    expect(save()).toBeDisabled();
    fireEvent.click(save());
    expect(setConfig).not.toHaveBeenCalled();
    expect(resetConfig).not.toHaveBeenCalled();
  });
  it("cancels without writing and saves one complete draft after confirmation", async () => {
    const { setConfig, resetConfig, onOpenChange, rerender, props } = setup();
    change(); fireEvent.click(cancel());
    expect(setConfig).not.toHaveBeenCalled(); expect(resetConfig).not.toHaveBeenCalled();
    rerender(<TreeSettingsDialog {...props} open={false} autoOrder={[...props.autoOrder]} />);
    rerender(<TreeSettingsDialog {...props} autoOrder={[...props.autoOrder]} />);
    change(); fireEvent.click(save());
    await waitFor(() => expect(onOpenChange).toHaveBeenCalledTimes(2));
    expect(setConfig).toHaveBeenCalledOnce();
    expect(setConfig).toHaveBeenCalledWith({
      ...DEFAULT_TREE_CONFIG,
      quickAccess: { ...DEFAULT_TREE_CONFIG.quickAccess, protocols: ["ssh", "playbook", "rdp"] },
    });
  });
  it.each(["false", "reject"])("retains the draft and shows an inline error on %s", async (failure) => {
    const { setConfig, onOpenChange } = setup();
    if (failure === "false") setConfig.mockResolvedValue(false);
    else setConfig.mockRejectedValue(new Error("private backend detail"));
    change(); fireEvent.click(save());
    expect(await screen.findByRole("alert")).toHaveTextContent(/could not save/i);
    expect(screen.queryByText(/private backend detail/i)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "RDP" })).toHaveAttribute("aria-pressed", "true");
    expect(onOpenChange).not.toHaveBeenCalled();
  });
  it("locks all actions while saving and makes only one request", async () => {
    const { setConfig, onOpenChange } = setup();
    let resolve!: (value: boolean) => void;
    setConfig.mockReturnValue(new Promise((done) => { resolve = done; }));
    change(); fireEvent.click(save()); fireEvent.click(save()); fireEvent.click(cancel());
    expect(setConfig).toHaveBeenCalledOnce(); expect(onOpenChange).not.toHaveBeenCalled();
    expect(save()).toBeDisabled(); expect(cancel()).toBeDisabled();
    expect(screen.getByRole("button", { name: "RDP" })).toBeDisabled();
    await act(async () => { resolve(true); await Promise.resolve(); });
    expect(onOpenChange).toHaveBeenCalledWith(false);
  });
  it("follows clean updates but blocks stale drafts until reload", () => {
    const { rerender, props, setConfig } = setup();
    const updated = { ...DEFAULT_TREE_CONFIG, includeUnknown: false };
    rerender(<TreeSettingsDialog {...props} config={updated} autoOrder={[...props.autoOrder]} />);
    expect(screen.getByRole("switch", { name: /missing/i })).not.toBeChecked();
    change();
    const external = { ...updated, mode: "custom" as const };
    rerender(<TreeSettingsDialog {...props} config={external} autoOrder={[...props.autoOrder]} />);
    expect(screen.getByRole("alert")).toHaveTextContent(/changed elsewhere/i);
    expect(save()).toBeDisabled(); fireEvent.click(save()); expect(setConfig).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: /reload/i }));
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "RDP" })).toHaveAttribute("aria-pressed", "false");
  });
  it("stages deletion and saves reset with one request, never writing defaults", async () => {
    const { resetConfig, setConfig, onOpenChange } = setup();
    fireEvent.click(reset());
    expect(resetConfig).not.toHaveBeenCalled(); expect(setConfig).not.toHaveBeenCalled();
    fireEvent.click(save());
    await waitFor(() => expect(onOpenChange).toHaveBeenCalledWith(false));
    expect(resetConfig).toHaveBeenCalledOnce(); expect(setConfig).not.toHaveBeenCalled();
  });
  it("does not delete an override when a staged reset is cancelled", () => {
    const { resetConfig, setConfig } = setup();
    fireEvent.click(reset()); fireEvent.click(cancel());
    expect(resetConfig).not.toHaveBeenCalled(); expect(setConfig).not.toHaveBeenCalled();
  });
  it("keeps a failed reset staged for retry", async () => {
    const { resetConfig, setConfig, onOpenChange } = setup();
    resetConfig.mockResolvedValue(false);
    fireEvent.click(reset()); fireEvent.click(save());
    expect(await screen.findByRole("alert")).toHaveTextContent(/could not save/i);
    expect(screen.getByRole("status")).toHaveTextContent(/override will be removed/i);
    expect(onOpenChange).not.toHaveBeenCalled(); expect(setConfig).not.toHaveBeenCalled();
    expect(save()).toBeEnabled();
  });
});
