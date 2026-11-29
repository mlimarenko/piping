import { act, fireEvent, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { renderDesktopControl, unmountDesktopControl } from "./tooltip-controls";

describe("desktop tooltip control", () => {
  const host = document.createElement("div");
  afterEach(() => {
    act(() => unmountDesktopControl(host));
    host.remove();
  });

  it("shows the hint on focus and calls the action with its actual button", async () => {
    document.body.append(host);
    const onClick = vi.fn();
    act(() => renderDesktopControl(host, {
      className: "window-control", label: "Close", hint: "Close", text: "×", onClick,
    }));
    const button = screen.getByRole("button", { name: "Close" });
    expect(button).not.toHaveAttribute("title");
    fireEvent.focus(button);
    expect(screen.getByRole("tooltip")).toHaveTextContent("Close");
    fireEvent.keyDown(button, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("tooltip")).not.toBeInTheDocument());
    fireEvent.click(button);
    expect(onClick).toHaveBeenCalledWith(button);
  });

  it("suppresses the hint while the menu is open", async () => {
    document.body.append(host);
    act(() => renderDesktopControl(host, {
      className: "menu", label: "Piping menu", hint: "Piping menu", menu: true,
      onClick: (button) => button.setAttribute("aria-expanded", "true"),
    }));
    const button = screen.getByRole("button", { name: "Piping menu" });
    fireEvent.focus(button);
    expect(screen.getByRole("tooltip")).toBeInTheDocument();
    fireEvent.click(button);
    await waitFor(() => expect(screen.queryByRole("tooltip")).not.toBeInTheDocument());
    expect(button).toHaveAttribute("aria-expanded", "true");
  });
});
