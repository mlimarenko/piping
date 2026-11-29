import { fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import InspectorPane from "./InspectorPane";

describe("shared inspector container", () => {
  it("preserves search focus when inline details mount and change target", () => {
    const props = { width: 320, onResize: vi.fn(), overlay: false, onClose: vi.fn() };
    const { rerender } = render(<><input aria-label="Search targets" /></>);
    const search = screen.getByRole("textbox", { name: "Search targets" });
    search.focus();
    rerender(<><input aria-label="Search targets" /><InspectorPane {...props} title="Router A">Details A</InspectorPane></>);
    expect(search).toHaveFocus();
    rerender(<><input aria-label="Search targets" /><InspectorPane {...props} title="Router B">Details B</InspectorPane></>);
    expect(screen.getByRole("complementary", { name: "Router B" })).toHaveTextContent("Details B");
    expect(search).toHaveFocus();
  });

  it("scopes Escape to inline details and respects a nested prevented Escape", () => {
    const onClose = vi.fn();
    render(<><button>Outside</button><InspectorPane width={320} onResize={vi.fn()} overlay={false} onClose={onClose} title="Router details">
      <h2>Router</h2><button onKeyDown={event => event.preventDefault()}>Nested action</button><button>Card action</button>
    </InspectorPane></>);
    const pane = screen.getByRole("complementary", { name: "Router details" });
    pane.focus();
    expect(pane).toHaveFocus();
    expect(within(pane).getAllByRole("heading")).toHaveLength(1);
    fireEvent.keyDown(screen.getByRole("button", { name: "Outside" }), { key: "Escape" });
    fireEvent.keyDown(screen.getByRole("button", { name: "Nested action" }), { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
    const action = screen.getByRole("button", { name: "Card action" });
    action.focus();
    expect(action).toHaveFocus();
    fireEvent.keyDown(action, { key: "Escape" });
    expect(onClose).toHaveBeenCalledOnce();
  });

  it.each([false, true])("uses a dismissible sheet with the card header only (mobile=%s)", mobile => {
    const onClose = vi.fn();
    render(<InspectorPane width={320} onResize={vi.fn()} overlay mobile={mobile} onClose={onClose} title="Router details">
      <h2>Router</h2><button onClick={onClose}>Close card</button>
    </InspectorPane>);
    const dialog = screen.getByRole("dialog", { name: "Router details" });
    expect(within(dialog).getByRole("heading", { name: "Router" })).toBeVisible();
    expect(within(dialog).getAllByRole("button")).toHaveLength(1);
    fireEvent.keyDown(dialog, { key: "Escape" });
    expect(onClose).toHaveBeenCalledOnce();
  });
});
