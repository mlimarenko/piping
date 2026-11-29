import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, useLocation, useNavigate } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";

import { useAccessListTable } from "./useAccessListTable";
import type { AccessTableConfig } from "./tableConfig";
import type { Paginated } from "@/shared/api/types";

vi.mock("@/shared/hooks/useTablePageSize", () => ({
  useTablePageSize: () => ({ value: 10, setValue: vi.fn(), isLoading: false }),
}));

const CONFIG: AccessTableConfig = { sortKeys: ["name"], filterColumns: [] };
const SEEDED_ENTRY = "?search=Ops+Admin&tab=directory&section=groups";
const NEXT_ENTRY = "?search=Other+team&tab=directory&section=groups";

const listFn = vi.fn((): Promise<Paginated<{ id: string }>> => Promise.resolve({ items: [], total: 0, limit: 10, offset: 0 }));

function Harness() {
  const table = useAccessListTable({ config: CONFIG, queryKeyPrefix: ["access", "test"], listFn });
  const location = useLocation();
  const navigate = useNavigate();
  return (
    <div>
      <output data-testid="page">{table.page}</output>
      <output data-testid="search">{table.search}</output>
      <output data-testid="location">{location.search}</output>
      <input aria-label="table search" value={table.search} onChange={(event) => table.handleSearchChange(event.target.value)} />
      <button type="button" onClick={() => table.handlePageChange(2)}>page-2</button>
      <button type="button" onClick={() => void navigate({ search: NEXT_ENTRY })}>next-seed</button>
    </div>
  );
}

function renderTable(initialEntry: string) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[initialEntry]}>
        <Harness />
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

describe("useAccessListTable search seed", () => {
  beforeEach(() => {
    listFn.mockClear();
  });

  it("applies the canonical ?search= seed to the debounced list query", async () => {
    renderTable(SEEDED_ENTRY);

    await waitFor(() =>
      expect(listFn).toHaveBeenLastCalledWith(expect.objectContaining({ search: "Ops Admin", offset: 0 })),
    );
    expect(screen.getByTestId("search")).toHaveTextContent("Ops Admin");
  });

  it("re-applies a changed seed and returns to page 0, keeping the other URL parameters", async () => {
    renderTable(SEEDED_ENTRY);
    await waitFor(() => expect(listFn).toHaveBeenCalled());

    fireEvent.click(screen.getByRole("button", { name: "page-2" }));
    await waitFor(() =>
      expect(listFn).toHaveBeenLastCalledWith(expect.objectContaining({ offset: 20 })),
    );

    fireEvent.click(screen.getByRole("button", { name: "next-seed" }));
    await waitFor(() =>
      expect(listFn).toHaveBeenLastCalledWith(expect.objectContaining({ search: "Other team", offset: 0 })),
    );
    expect(screen.getByTestId("page")).toHaveTextContent("0");
    // The hook only reads the URL: the seed navigation keeps its other params.
    expect(screen.getByTestId("location")).toHaveTextContent(NEXT_ENTRY);
  });

  it("keeps typing local and debounced instead of rewriting the address bar", async () => {
    renderTable(SEEDED_ENTRY);
    await waitFor(() => expect(listFn).toHaveBeenLastCalledWith(expect.objectContaining({ search: "Ops Admin" })));

    fireEvent.change(screen.getByLabelText("table search"), { target: { value: "Platform" } });

    await waitFor(() =>
      expect(listFn).toHaveBeenLastCalledWith(expect.objectContaining({ search: "Platform", offset: 0 })),
    );
    expect(screen.getByTestId("location")).toHaveTextContent(SEEDED_ENTRY);
  });

  it("leaves the list unseeded when the URL carries no search parameter", async () => {
    renderTable("?tab=directory&section=users");

    await waitFor(() => expect(listFn).toHaveBeenCalled());
    expect(screen.getByTestId("search")).toHaveTextContent("");
    expect(screen.getByTestId("location")).toHaveTextContent("?tab=directory&section=users");
  });
});
