import { lazy, type ComponentType } from "react";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter, useLocation } from "react-router";
import { expect, it, vi } from "vitest";
import { AllPermissions } from "@/test/permissions";
import { GlobalSearch } from "./GlobalSearch";
import { GlobalSearchDialog, type GlobalSearchDialogContract } from "./GlobalSearchDialog";
import type { ResolveSearchDestination } from "./types";

const toDetail: ResolveSearchDestination = () => null;

function LoadedDialog(props: GlobalSearchDialogContract) {
  return (
    <GlobalSearchDialog
      {...props}
      resolveDestination={toDetail}
      inventoryTypeOptions={[]}
      loadInventoryFields={() => Promise.resolve({ fields: [] })}
      connectionsHref={(targetId) => `/connections?host=${encodeURIComponent(targetId)}`}
      recordKindLabels={{}}
    />
  );
}

function BrokenDialog(): never {
  throw new Error("chunk failed");
}

function Controls() {
  const location = useLocation();
  return <>
    <button type="button">Reset filters</button>
    <button type="button">Reload inventory</button>
    <output data-testid="url">{location.pathname}{location.search}</output>
  </>;
}

function mount(dialogComponent: ComponentType<GlobalSearchDialogContract>) {
  return render(
    <MemoryRouter initialEntries={["/inventory/resources?context=keep&tag=a%2Bb&tag=second"]}>
      <AllPermissions>
        <Controls />
        <GlobalSearch dialogComponent={dialogComponent} />
      </AllPermissions>
    </MemoryRouter>,
  );
}

function pendingDialog() {
  let release!: (module: { default: ComponentType<GlobalSearchDialogContract> }) => void;
  const Lazy = lazy(() => new Promise<{ default: ComponentType<GlobalSearchDialogContract> }>((done) => {
    release = done;
  }));
  return { Lazy, release: () => { act(() => release({ default: LoadedDialog })); } };
}

it("shows and closes the pending dialog through the canonical URL controller", async () => {
  const { Lazy, release } = pendingDialog();
  mount(Lazy);
  fireEvent.keyDown(window, { key: "k", ctrlKey: true });
  const dialog = await screen.findByRole("dialog", { name: "Search portal" });
  expect(within(dialog).getByRole("status")).toHaveTextContent("Opening search…");
  expect(screen.getByRole("button", { name: "Search portal", hidden: true })).toHaveAttribute("aria-expanded", "true");

  fireEvent.keyDown(dialog, { key: "Escape" });
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(screen.getByTestId("url")).not.toHaveTextContent("globalSearchOpen");
  expect(screen.getByTestId("url")).toHaveTextContent("tag=a%2Bb");
  expect(screen.getByTestId("url")).toHaveTextContent("tag=second");

  release();
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(screen.getByRole("button", { name: "Search portal" })).toHaveFocus();
});

it("returns focus to an independent opener when Escape closes the held dialog", async () => {
  const { Lazy, release } = pendingDialog();
  mount(Lazy);
  const opener = screen.getByRole("button", { name: "Reset filters" });
  opener.focus();
  fireEvent.keyDown(window, { key: "k", ctrlKey: true });
  const dialog = await screen.findByRole("dialog", { name: "Search portal" });
  expect(within(dialog).getByRole("status")).toHaveTextContent("Opening search…");

  fireEvent.keyDown(dialog, { key: "Escape" });
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(opener).toHaveFocus();
  expect(screen.getByTestId("url")).not.toHaveTextContent("globalSearchOpen");
  expect(screen.getByTestId("url")).toHaveTextContent("tag=second");

  release();
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(opener).toHaveFocus();
});

it("keeps the opener across the held-module swap and restores it on close", async () => {
  const { Lazy, release } = pendingDialog();
  mount(Lazy);
  const opener = screen.getByRole("button", { name: "Reset filters" });
  opener.focus();
  fireEvent.keyDown(window, { key: "k", ctrlKey: true });
  expect(await screen.findByRole("dialog", { name: "Search portal" })).toBeVisible();

  release();
  const input = await screen.findByRole("combobox", { name: "Search portal" });
  await waitFor(() => expect(input).toHaveFocus());

  fireEvent.keyDown(input, { key: "Escape" });
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(opener).toHaveFocus();
  expect(screen.getByTestId("url")).not.toHaveTextContent("globalSearchOpen");
  expect(screen.getByTestId("url")).toHaveTextContent("tag=a%2Bb");
  expect(screen.getByTestId("url")).toHaveTextContent("tag=second");
});

it("returns focus to the most recent outside opener", async () => {
  mount(LoadedDialog);
  const first = screen.getByRole("button", { name: "Reset filters" });
  const second = screen.getByRole("button", { name: "Reload inventory" });
  first.focus();
  fireEvent.keyDown(window, { key: "k", ctrlKey: true });
  await screen.findByRole("dialog", { name: "Search portal" });
  fireEvent.keyDown(screen.getByRole("dialog", { name: "Search portal" }), { key: "Escape" });
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

  second.focus();
  fireEvent.keyDown(window, { key: "k", ctrlKey: true });
  await screen.findByRole("dialog", { name: "Search portal" });
  fireEvent.keyDown(screen.getByRole("dialog", { name: "Search portal" }), { key: "Escape" });
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(second).toHaveFocus();
  expect(first).not.toHaveFocus();
});

it("keeps the reopened dialog focused when the finished close settles later", async () => {
  mount(LoadedDialog);
  const opener = screen.getByRole("button", { name: "Reset filters" });
  opener.focus();
  fireEvent.keyDown(window, { key: "k", ctrlKey: true });
  const dialog = await screen.findByRole("dialog", { name: "Search portal" });
  await waitFor(() => expect(within(dialog).getByRole("combobox", { name: "Search portal" })).toHaveFocus());

  fireEvent.keyDown(dialog, { key: "Escape" });
  fireEvent.keyDown(window, { key: "k", ctrlKey: true });
  const reopened = await screen.findByRole("dialog", { name: "Search portal" });
  const query = within(reopened).getByRole("combobox", { name: "Search portal" });
  await new Promise((resolve) => setTimeout(resolve, 0));
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(query).toHaveFocus();
  expect(opener).not.toHaveFocus();

  fireEvent.keyDown(reopened, { key: "Escape" });
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(screen.getByTestId("url")).not.toHaveTextContent("globalSearchOpen");
});

it("moves focus into the query field when a held module arrives", async () => {
  const { Lazy, release } = pendingDialog();
  mount(Lazy);
  fireEvent.keyDown(window, { key: "k", ctrlKey: true });
  expect(await screen.findByRole("dialog", { name: "Search portal" })).toBeVisible();

  release();
  const input = await screen.findByRole("combobox", { name: "Search portal" });
  expect(input).toHaveFocus();
});

it("lets a terminal lazy failure be dismissed without losing the trigger", async () => {
  const errorLog = vi.spyOn(console, "error").mockImplementation(() => {});
  try {
    mount(BrokenDialog);
    fireEvent.click(screen.getByRole("button", { name: "Search portal" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Object search failed.");
    expect(screen.getByRole("button", { name: "Reload search" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    await waitFor(() => expect(screen.queryByRole("alert")).toBeNull());
    expect(screen.getByTestId("url")).not.toHaveTextContent("globalSearchOpen");
    expect(screen.getByRole("button", { name: "Search portal" })).toHaveFocus();
  } finally {
    errorLog.mockRestore();
  }
});
