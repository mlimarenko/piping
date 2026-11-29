import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError } from "@/shared/api/client";
import type { BoundSelectionPage } from "@/features/inventory/sync-mapping-api";
import { changeAppLanguage } from "@/shared/i18n";
import BoundSelectionPreview from "./BoundSelectionPreview";

const api = vi.hoisted(() => ({
  previewBoundSelection: vi.fn<
    (
      id: string,
      page: { limit: number; offset: number },
      signal?: AbortSignal,
    ) => Promise<unknown>
  >(),
}));
vi.mock("@/features/inventory/sync-mapping-api", async (importOriginal) => ({
  ...(await importOriginal<Record<string, unknown>>()),
  previewBoundSelection: api.previewBoundSelection,
}));

const MAPPING_ID = "01a0f419-0000-4000-8000-0000000000aa:1";
const OTHER_MAPPING_ID = "01a0f419-0000-4000-8000-0000000000aa:2";

// English copy of the sync.mapping.boundPreview.* resources.
const copy = {
  load: "Preview visible bound VMs",
  retry: "Retry",
  refresh: "Refresh",
  firstPage: "Back to the first page",
  session: "The session could not be used for this request. Try the preview again.",
  denied: "You do not have access to this preview.",
  unsupported: "This saved version cannot be previewed.",
  stale: "This saved version is no longer available. Reopen the preview.",
  failed: "The preview could not be loaded.",
  emptyPage: "The server returned no rows for this page.",
  excludedNote:
    "Excluded means the saved selection skips this bound object. This preview does not delete anything.",
} as const;

type BoundPreviewRow = BoundSelectionPage["items"][number];

function row(
  localId: string,
  outcome: BoundPreviewRow["outcome"],
  reason: BoundPreviewRow["reason"],
): BoundPreviewRow {
  return { local_id: localId, outcome, reason };
}

type PageOverrides = Partial<Omit<BoundSelectionPage, "scope">> & { scope?: string };

function page(overrides: PageOverrides = {}) {
  return {
    scope: "visible_bound_virtual_machines",
    mapping_version: MAPPING_ID,
    limit: 25,
    offset: 0,
    total: 1,
    items: [row("vm-1", "included", { reason: "unfiltered" })],
    ...overrides,
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

/** The abort signal of one recorded call, without a cast. */
function signalOf(call: readonly unknown[] | undefined): AbortSignal {
  const signal: unknown = call?.[2];
  expect(signal).toBeInstanceOf(AbortSignal);
  if (!(signal instanceof AbortSignal)) throw new Error("Expected an AbortSignal");
  return signal;
}

// `DataTable` reads the shared column-visibility setting, so every render needs
// the query owner. One client per test keeps rerenders on the same cache.
let queryClient: QueryClient;

function view(mappingId: string) {
  return (
    <QueryClientProvider client={queryClient}>
      <BoundSelectionPreview mappingId={mappingId} />
    </QueryClientProvider>
  );
}

beforeEach(async () => {
  vi.resetAllMocks();
  queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  await changeAppLanguage("en");
});

describe("bound selection preview", () => {
  it("reads nothing on mount and renders only the server's page after a click", async () => {
    api.previewBoundSelection.mockResolvedValue(
      page({
        total: 3,
        items: [
          row("vm-1", "included", { reason: "unfiltered" }),
          row("vm-2", "excluded", {
            reason: "object_id_excluded",
          }),
          row("vm-3", "unknown", { reason: "include_unknown", field: "memory" }),
        ],
      }),
    );
    render(view(MAPPING_ID));
    expect(api.previewBoundSelection).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: copy.load }));
    await screen.findByText("vm-2");

    expect(api.previewBoundSelection).toHaveBeenCalledTimes(1);
    expect(api.previewBoundSelection).toHaveBeenCalledWith(
      MAPPING_ID,
      { limit: 25, offset: 0 },
      expect.any(AbortSignal),
    );
    expect(screen.getByText("Included")).toBeInTheDocument();
    expect(screen.getByText("Excluded")).toBeInTheDocument();
    expect(screen.getByText("Unknown")).toBeInTheDocument();
    expect(screen.getByRole("columnheader", { name: "Reason" })).toBeInTheDocument();
    expect(screen.getByText("No filters for this type")).toBeInTheDocument();
    expect(screen.getByText("On the exclude list")).toBeInTheDocument();
    expect(screen.getByText("Could not check the include condition on memory")).toBeInTheDocument();
    expect(screen.queryByText("include_unknown")).not.toBeInTheDocument();
    expect(screen.getByText(copy.excludedNote)).toBeInTheDocument();
    expect(screen.queryByText(/^deleted$/i)).not.toBeInTheDocument();
    expect(
      screen.getByText("3 visible bound virtual machines"),
    ).toBeInTheDocument();
  });

  it("localizes the reason with the field name in Russian", async () => {
    await changeAppLanguage("ru");
    api.previewBoundSelection.mockResolvedValue(
      page({ items: [row("vm-1", "excluded", { reason: "exclude_matched", field: "name" })] }),
    );
    render(view(MAPPING_ID));
    fireEvent.click(screen.getByRole("button", { name: "Посмотреть видимые связанные ВМ" }));
    expect(await screen.findByText("Выполнено условие исключения по полю name")).toBeInTheDocument();
    expect(screen.getByRole("columnheader", { name: "Причина" })).toBeInTheDocument();
    expect(screen.queryByText("exclude_matched")).not.toBeInTheDocument();
  });

  it("pages with the server's limit, offset and total on explicit clicks", async () => {
    api.previewBoundSelection.mockResolvedValueOnce(
      page({
        limit: 25,
        offset: 0,
        total: 120,
        items: [row("vm-1", "included", { reason: "unfiltered" })],
      }),
    );
    render(view(MAPPING_ID));
    fireEvent.click(screen.getByRole("button", { name: copy.load }));
    await screen.findByText("1–25 of 120");

    api.previewBoundSelection.mockResolvedValueOnce(
      page({
        limit: 25,
        offset: 25,
        total: 120,
        items: [row("vm-26", "included", { reason: "unfiltered" })],
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    await screen.findByText("26–50 of 120");
    expect(api.previewBoundSelection).toHaveBeenLastCalledWith(
      MAPPING_ID,
      { limit: 25, offset: 25 },
      expect.any(AbortSignal),
    );

    api.previewBoundSelection.mockResolvedValueOnce(
      page({
        limit: 50,
        offset: 0,
        total: 120,
        items: [row("vm-1", "included", { reason: "unfiltered" })],
      }),
    );
    fireEvent.change(
      screen.getByRole("combobox", { name: "Rows per page" }),
      { target: { value: "50" } },
    );
    await waitFor(() =>
      expect(api.previewBoundSelection).toHaveBeenLastCalledWith(
        MAPPING_ID,
        { limit: 50, offset: 0 },
        expect.any(AbortSignal),
      ),
    );
    expect(api.previewBoundSelection).toHaveBeenCalledTimes(3);
  });

  it("keeps the server's zero total distinct from a denial and from an empty source", async () => {
    api.previewBoundSelection.mockResolvedValue(page({ total: 0, items: [] }));
    render(view(MAPPING_ID));
    fireEvent.click(screen.getByRole("button", { name: copy.load }));

    await screen.findByText(
      "The server reports 0 visible bound virtual machines for this saved version.",
    );
    expect(screen.queryByText(copy.denied)).not.toBeInTheDocument();
    expect(screen.queryByText(copy.failed)).not.toBeInTheDocument();
    expect(screen.queryByText(/no objects in the source/i)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: copy.refresh })).toBeInTheDocument();
  });

  it("rejects a page of another saved version as stale", async () => {
    api.previewBoundSelection.mockResolvedValue(
      page({ mapping_version: OTHER_MAPPING_ID, items: [] }),
    );
    render(view(MAPPING_ID));
    fireEvent.click(screen.getByRole("button", { name: copy.load }));

    expect(await screen.findByText(copy.stale)).toBeInTheDocument();
    expect(screen.queryByText("vm-1")).not.toBeInTheDocument();
  });

  it("rejects a page of another scope like a stale answer, without rows or total", async () => {
    api.previewBoundSelection.mockResolvedValue(
      page({
        scope: "another_preview_scope",
        total: 7,
        items: [row("vm-1", "included", { reason: "unfiltered" })],
      }),
    );
    render(view(MAPPING_ID));
    fireEvent.click(screen.getByRole("button", { name: copy.load }));

    expect(await screen.findByText(copy.stale)).toBeInTheDocument();
    expect(screen.queryByText("vm-1")).not.toBeInTheDocument();
    expect(
      screen.queryByText("7 visible bound virtual machines"),
    ).not.toBeInTheDocument();
  });

  it("returns to the first page with the server's limit when a page is empty but the total is not", async () => {
    api.previewBoundSelection
      .mockResolvedValueOnce(
        page({
          limit: 25,
          offset: 0,
          total: 40,
          items: [row("vm-1", "included", { reason: "unfiltered" })],
        }),
      )
      .mockResolvedValueOnce(page({ limit: 25, offset: 25, total: 40, items: [] }))
      .mockResolvedValueOnce(page({ limit: 25, offset: 0, total: 40 }));
    render(view(MAPPING_ID));
    fireEvent.click(screen.getByRole("button", { name: copy.load }));
    await screen.findByText("1–25 of 40");

    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    await screen.findByText(copy.emptyPage);
    expect(screen.getByRole("button", { name: copy.firstPage })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: copy.firstPage }));
    await waitFor(() =>
      expect(api.previewBoundSelection).toHaveBeenLastCalledWith(
        MAPPING_ID,
        { limit: 25, offset: 0 },
        expect.any(AbortSignal),
      ),
    );
    expect(await screen.findByText("1–25 of 40")).toBeInTheDocument();
  });

  const failures = [
    { label: "401", message: copy.session, error: new ApiError({ status: 401, message: "raw upstream 401" }) },
    { label: "403", message: copy.denied, error: new ApiError({ status: 403, message: "raw upstream 403" }) },
    { label: "400", message: copy.unsupported, error: new ApiError({ status: 400, message: "raw upstream 400" }) },
    { label: "404", message: copy.stale, error: new ApiError({ status: 404, message: "raw upstream 404" }) },
    { label: "409", message: copy.stale, error: new ApiError({ status: 409, message: "raw upstream 409" }) },
    { label: "transport", message: copy.failed, error: new Error("raw upstream transport") },
  ];

  it.each(failures)(
    "renders the $label state without raw API text",
    async ({ error, message }) => {
      api.previewBoundSelection.mockRejectedValue(error);
      render(view(MAPPING_ID));
      fireEvent.click(screen.getByRole("button", { name: copy.load }));

      expect(await screen.findByText(message)).toBeInTheDocument();
      expect(screen.queryByText(/raw upstream/)).not.toBeInTheDocument();
      expect(screen.getByRole("button", { name: copy.retry })).toBeInTheDocument();
    },
  );

  it("cancels the in-flight read when the surface unmounts", async () => {
    const pending = deferred<unknown>();
    api.previewBoundSelection.mockReturnValueOnce(pending.promise);
    const { unmount } = render(view(MAPPING_ID));
    fireEvent.click(screen.getByRole("button", { name: copy.load }));

    const signal = signalOf(api.previewBoundSelection.mock.calls[0]);
    expect(signal.aborted).toBe(false);
    unmount();
    expect(signal.aborted).toBe(true);
  });

  it("drops the previous version's state and read when mappingId changes", async () => {
    const pending = deferred<unknown>();
    api.previewBoundSelection.mockReturnValueOnce(pending.promise);
    const { rerender } = render(view(MAPPING_ID));
    fireEvent.click(screen.getByRole("button", { name: copy.load }));
    const signal = signalOf(api.previewBoundSelection.mock.calls[0]);

    rerender(view(OTHER_MAPPING_ID));
    expect(signal.aborted).toBe(true);
    expect(screen.getByRole("button", { name: copy.load })).toBeInTheDocument();

    await act(async () => {
      pending.resolve(page());
    });
    expect(screen.queryByText("vm-1")).not.toBeInTheDocument();
    expect(api.previewBoundSelection).toHaveBeenCalledTimes(1);
  });
});
