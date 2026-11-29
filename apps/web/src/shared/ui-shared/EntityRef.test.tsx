import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import EntityRef from "./EntityRef";

describe("EntityRef", () => {
  it("exposes the full unresolved identifier on focus", () => {
    const id = "123e4567-e89b-12d3-a456-426614174000";
    render(<EntityRef id={id} />);
    const label = screen.getByText("123e4567…");
    fireEvent.focus(label.parentElement!);
    expect(screen.getByRole("tooltip")).toHaveTextContent(id);
    expect(label.parentElement).not.toHaveAttribute("title");
  });

  it("keeps the identifier visible throughout a touch activation", () => {
    const id = "123e4567-e89b-12d3-a456-426614174000";
    render(<EntityRef id={id} />);
    const trigger = screen.getByText("123e4567…").parentElement!;
    fireEvent.pointerDown(trigger, { pointerType: "touch" });
    fireEvent.focus(trigger);
    fireEvent.pointerUp(trigger, { pointerType: "touch" });
    fireEvent.click(trigger);
    expect(screen.getByRole("tooltip")).toHaveTextContent(id);
  });
});
