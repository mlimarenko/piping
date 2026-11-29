import { describe, expect, it, vi, beforeEach } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import ObjectActivityPanel from "./ObjectActivityPanel";
import { formatDiffValue, formatFieldLabel } from "../../objectActivity";

const getObjectActivityMock = vi.fn();
const createJournalEntryMock = vi.fn();

vi.mock("../../objectActivity", async (importOriginal) => {
  const actual = await importOriginal<Record<string, unknown>>();
  return {
    ...actual,
    getObjectActivity: (...args: unknown[]) => getObjectActivityMock(...args),
    createJournalEntry: (...args: unknown[]) => createJournalEntryMock(...args),
  };
});

vi.mock("@/shared/auth/permissionsContext", () => ({
  usePermissions: () => ({
    can: () => true,
  }),
}));

function renderPanel() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={queryClient}>
      <ObjectActivityPanel
        objectType="dcim.device"
        objectId="11111111-1111-4111-8111-111111111111"
      />
    </QueryClientProvider>,
  );
}

describe("objectActivity helpers", () => {
  it("formats field labels and shortens raw UUID references", () => {
    expect(formatFieldLabel("site_id")).toBe("Site");
    expect(formatDiffValue("11111111-1111-4111-8111-111111111111")).toBe(
      "ref:11111111",
    );
    expect(formatDiffValue(null)).toBe("—");
  });
});

describe("ObjectActivityPanel", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    getObjectActivityMock.mockResolvedValue({
      object_type: "dcim.device",
      object_id: "11111111-1111-4111-8111-111111111111",
      changes: [
        {
          id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
          object_type: "dcim.device",
          object_id: "11111111-1111-4111-8111-111111111111",
          object_repr: "edge-01",
          action: "update",
          actor_id: "alice",
          request_id: "req-1",
          prechange_data: { status: "staged" },
          postchange_data: { status: "active" },
          changed_fields: ["status"],
          created_at: "2026-11-22T12:00:00Z",
        },
      ],
      entries: [
        {
          id: "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
          object_type: "dcim.device",
          object_id: "11111111-1111-4111-8111-111111111111",
          kind: "info",
          comments: "Replaced SFP+ transceiver on eth0",
          author_id: "alice",
          author_name: "Alice",
          edit_history: [],
          created_at: "2026-11-22T12:05:00Z",
          updated_at: "2026-11-22T12:05:00Z",
        },
      ],
    });
    createJournalEntryMock.mockResolvedValue({
      id: "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
      object_type: "dcim.device",
      object_id: "11111111-1111-4111-8111-111111111111",
      kind: "warning",
      comments: "Scheduled reboot window",
      author_id: "alice",
      author_name: "Alice",
      edit_history: [],
      created_at: "2026-11-22T12:10:00Z",
      updated_at: "2026-11-22T12:10:00Z",
    });
  });

  it("renders object change diffs and journal entries and creates a new journal entry", async () => {
    renderPanel();

    expect(
      await screen.findByText("Replaced SFP+ transceiver on eth0"),
    ).toBeInTheDocument();
    expect(screen.getByText("edge-01")).toBeInTheDocument();
    expect(screen.getByText("active")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Add journal entry" }));
    fireEvent.change(screen.getByLabelText("Journal entry kind"), {
      target: { value: "warning" },
    });
    fireEvent.change(screen.getByLabelText("Journal entry comments"), {
      target: { value: "Scheduled reboot window" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Post entry" }));

    await waitFor(() => {
      expect(createJournalEntryMock).toHaveBeenCalledWith({
        object_type: "dcim.device",
        object_id: "11111111-1111-4111-8111-111111111111",
        kind: "warning",
        comments: "Scheduled reboot window",
      });
    });
  });
});
