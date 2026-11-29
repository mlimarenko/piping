import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { Hint, TooltipText } from "./Hint";

describe("Hint", () => {
  it("keeps passive touch hints open through click and dismisses with Escape", async () => {
    render(<Hint content="Full identifier" passive><span tabIndex={0}>Short</span></Hint>);
    const trigger = screen.getByText("Short");
    fireEvent.pointerDown(trigger, { pointerType: "touch" });
    fireEvent.focus(trigger);
    fireEvent.pointerUp(trigger, { pointerType: "touch" });
    fireEvent.click(trigger);
    expect(screen.getByRole("tooltip")).toHaveTextContent("Full identifier");
    fireEvent.keyDown(trigger, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("tooltip")).not.toBeInTheDocument());
  });

  it("does not intercept touch activation of buttons and links", () => {
    const action = vi.fn();
    const navigate = vi.fn((event: React.MouseEvent) => event.preventDefault());
    render(<><Hint content="Save"><button onClick={action}>Save</button></Hint><Hint content="Open"><a href="#target" onClick={navigate}>Open</a></Hint></>);
    for (const trigger of [screen.getByRole("button"), screen.getByRole("link")]) {
      fireEvent.pointerDown(trigger, { pointerType: "touch" });
      fireEvent.focus(trigger);
      fireEvent.pointerUp(trigger, { pointerType: "touch" });
      fireEvent.click(trigger);
    }
    expect(action).toHaveBeenCalledOnce();
    expect(navigate).toHaveBeenCalledOnce();
  });

  it("does not intercept an enclosing button when passive content is nested", () => {
    const action = vi.fn();
    render(<button onClick={action}><Hint passive content="Details"><span>Label</span></Hint></button>);
    const label = screen.getByText("Label");
    fireEvent.pointerDown(label, { pointerType: "touch" });
    fireEvent.pointerUp(label, { pointerType: "touch" });
    fireEvent.click(label);
    expect(action).toHaveBeenCalledOnce();
  });

  it("keeps the action accessible without a native title", () => {
    render(<Hint content="Edit"><button aria-label="Edit">✎</button></Hint>);
    const button = screen.getByRole("button", { name: "Edit" });
    expect(button).not.toHaveAttribute("title");
    fireEvent.focus(button);
    expect(screen.getByRole("tooltip")).toHaveTextContent("Edit");
  });

  it("provides a focusable trigger for disabled actions", () => {
    render(<Hint content="Unavailable"><button aria-label="Save changes" disabled>Save</button></Hint>);
    const button = screen.getByRole("button", { name: "Save changes" });
    expect(button.parentElement).toHaveAttribute("tabindex", "0");
    expect(button.parentElement).toHaveAttribute("aria-label", "Save changes");
    expect(button.parentElement).toHaveAttribute("aria-disabled", "true");
    fireEvent.focus(button.parentElement!);
    expect(screen.getByRole("tooltip")).toHaveTextContent("Unavailable");
  });

  it("keeps a disabled control's hint through the full touch sequence", () => {
    render(<Hint content="Unavailable"><button aria-label="Save" disabled>Save</button></Hint>);
    const trigger = screen.getByRole("button", { name: "Save" }).parentElement!;
    fireEvent.pointerDown(trigger, { pointerType: "touch" });
    fireEvent.focus(trigger);
    fireEvent.pointerUp(trigger, { pointerType: "touch" });
    fireEvent.click(trigger);
    expect(screen.getByRole("tooltip")).toHaveTextContent("Unavailable");
  });

  it("dismisses the focused hint with Escape without activating the action", async () => {
    render(<Hint content="Edit"><button aria-label="Edit">✎</button></Hint>);
    const button = screen.getByRole("button", { name: "Edit" });
    fireEvent.focus(button);
    expect(screen.getByRole("tooltip")).toHaveTextContent("Edit");
    fireEvent.keyDown(button, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("tooltip")).not.toBeInTheDocument());
  });
});

describe("TooltipText", () => {
  it("shows the full value only when it is truncated", () => {
    render(<TooltipText>A long name</TooltipText>);
    const label = screen.getByText("A long name");
    fireEvent.focus(label);
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    Object.defineProperty(label, "scrollWidth", { value: 200 });
    Object.defineProperty(label, "clientWidth", { value: 50 });
    fireEvent.blur(label);
    fireEvent.focus(label);
    expect(screen.getByRole("tooltip")).toHaveTextContent("A long name");
  });

  it("uses its enclosing link as the keyboard stop", () => {
    render(<a href="#details"><TooltipText>A long name</TooltipText></a>);
    const label = screen.getByText("A long name");
    Object.defineProperty(label, "scrollWidth", { value: 200 });
    Object.defineProperty(label, "clientWidth", { value: 50 });
    expect(label).toHaveAttribute("tabindex", "-1");
    fireEvent.focus(screen.getByRole("link"));
    expect(screen.getByRole("tooltip")).toHaveTextContent("A long name");
  });

  it("reveals clipped text on touch without relying on hover", () => {
    render(<TooltipText>A long name</TooltipText>);
    const label = screen.getByText("A long name");
    Object.defineProperty(label, "scrollWidth", { value: 200 });
    Object.defineProperty(label, "clientWidth", { value: 50 });
    fireEvent.pointerDown(label, { pointerType: "touch" });
    fireEvent.focus(label);
    fireEvent.pointerUp(label, { pointerType: "touch" });
    fireEvent.click(label);
    expect(screen.getByRole("tooltip")).toHaveTextContent("A long name");
  });

  it("keeps text, tooltip and accessible-name semantics for highlighted markup", () => {
    render(<TooltipText><mark>PXM</mark>-PIPING01</TooltipText>);
    const label = screen.getByText("PXM").parentElement!;
    expect(label).toHaveTextContent("PXM-PIPING01");
    // The trigger exposes the rendered text and never overrides a consumer's
    // own accessible name with a stringified child.
    expect(label).not.toHaveAttribute("title");
    expect(label).not.toHaveAttribute("aria-label");
    Object.defineProperty(label, "scrollWidth", { value: 200 });
    Object.defineProperty(label, "clientWidth", { value: 50 });
    fireEvent.blur(label);
    fireEvent.focus(label);
    const tooltip = screen.getByRole("tooltip");
    expect(tooltip).toHaveTextContent("PXM-PIPING01");
    expect(tooltip.textContent).not.toContain("[object Object]");
  });
});
