import { fireEvent, render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { expect, it, vi } from "vitest";
import { GlobalSearch } from "./GlobalSearch";

vi.mock("./GlobalSearchConnected", () => {
  throw new Error("chunk failed");
});

it("keeps the shell and the trigger context when the lazy dialog module fails", async () => {
  const errorLog = vi.spyOn(console, "error").mockImplementation(() => {});
  try {
    render(
      <MemoryRouter>
        <p>Shell content</p>
        <GlobalSearch />
      </MemoryRouter>,
    );
    fireEvent.click(screen.getByRole("button", { name: "Search portal" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Object search failed.");
    expect(screen.getByText("Shell content")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Reload search" })).toBeInTheDocument();
  } finally {
    errorLog.mockRestore();
  }
});
