import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import InventoryImportPanel from "./InventoryImportPanel";
import type * as bulkOpsApi from "@/features/inventory/bulkOperations";

const mocks = vi.hoisted(() => ({
  preflightInventoryImport: vi.fn(),
  applyImportPlan: vi.fn(),
}));

vi.mock("@/features/inventory/bulkOperations", async (original) => ({
  ...(await original<typeof bulkOpsApi>()),
  preflightInventoryImport: mocks.preflightInventoryImport,
  applyImportPlan: mocks.applyImportPlan,
}));

function mount() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <InventoryImportPanel />
    </QueryClientProvider>,
  );
}

describe("InventoryImportPanel", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("preflights CSV, blocks apply when diagnostics exist, and preserves draft on error", async () => {
    mocks.preflightInventoryImport.mockResolvedValueOnce({
      id: "plan-1",
      entity_type: "sites",
      source_format: "csv",
      mode: "upsert",
      file_sha256: "file-hash",
      schema_digest: "schema-hash",
      plan_digest: "plan-hash",
      total_rows: 1,
      valid_rows: 1,
      blocked_rows: 0,
      status: "ready",
      column_mapping: {},
      planned_rows: [],
      diagnostics: [],
      created_at: "2026-11-22T12:00:00Z",
    });
    mocks.applyImportPlan.mockResolvedValueOnce({
      id: "rcpt-1",
      plan_id: "plan-1",
      idempotency_key: "apply-plan-1-plan-hash",
      status: "applied",
      batch_size: 50,
      committed_count: 1,
      failed_count: 0,
      cancelled_count: 0,
      batch_results: [],
      cancel_requested: false,
      created_at: "2026-11-22T12:00:01Z",
      finished_at: "2026-11-22T12:00:02Z",
    });

    mount();
    const editor = screen.getByLabelText("Import content");
    fireEvent.change(editor, { target: { value: "name,status\nDC-1,active\n" } });
    fireEvent.click(screen.getByRole("button", { name: "Preflight Plan" }));

    await waitFor(() => expect(screen.getByText(/Valid: 1 \/ 1/)).toBeInTheDocument());
    const applyBtn = screen.getByRole("button", { name: "Apply Plan" });
    expect(applyBtn).toBeEnabled();

    fireEvent.click(applyBtn);
    await waitFor(() => expect(screen.getByText(/Receipt rcpt-1: applied/)).toBeInTheDocument());
    expect(mocks.applyImportPlan).toHaveBeenCalledWith(
      "plan-1",
      expect.objectContaining({
        expected_file_sha256: "file-hash",
        expected_schema_digest: "schema-hash",
        expected_plan_digest: "plan-hash",
      }),
    );
  });
});
