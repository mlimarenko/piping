import { describe, expect, it, vi, beforeEach } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import DataSourceStatusPanel from "./DataSourceStatusPanel";
import type { DataSourceEntry } from "../../dataSources";

const listRevisionsMock = vi.fn();
const cancelRevisionMock = vi.fn();

vi.mock("../../dataSources", () => ({
  listDataSourceRevisions: (...args: unknown[]) => listRevisionsMock(...args),
  cancelDataSourceRevision: (...args: unknown[]) => cancelRevisionMock(...args),
}));

const sampleSource: DataSourceEntry = {
  id: "11111111-1111-4111-8111-111111111111",
  name: "netops-git",
  source_type: "git_https",
  source_url: "https://configs.example.com/netops.git",
  git_ref: "main",
  description: "Network templates",
  enabled: true,
  active_revision_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
  last_attempt_status: "failed",
  last_attempt_error: "template syntax error in templates/edge.j2",
  last_attempt_request_id: "req-999",
  last_attempt_at: "2026-11-22T12:10:00Z",
  created_at: "2026-11-22T12:00:00Z",
  updated_at: "2026-11-22T12:10:00Z",
};

describe("DataSourceStatusPanel", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    listRevisionsMock.mockResolvedValue([
      {
        id: "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
        data_source_id: sampleSource.id,
        commit_sha: "deadbeef12345678",
        manifest_sha256: "2222222222222222222222222222222222222222222222222222222222222222",
        status: "staged",
        error_message: "",
        request_id: "req-1000",
        created_at: "2026-11-22T12:11:00Z",
        promoted_at: null,
      },
      {
        id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
        data_source_id: sampleSource.id,
        commit_sha: "cafebabe98765432",
        manifest_sha256: "1111111111111111111111111111111111111111111111111111111111111111",
        status: "accepted",
        error_message: "",
        request_id: "req-900",
        created_at: "2026-11-22T12:00:00Z",
        promoted_at: "2026-11-22T12:01:00Z",
      },
    ]);
    cancelRevisionMock.mockResolvedValue({
      id: "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
      data_source_id: sampleSource.id,
      commit_sha: "deadbeef12345678",
      manifest_sha256: "2222222222222222222222222222222222222222222222222222222222222222",
      status: "canceled",
      error_message: "",
      request_id: "req-1000",
      created_at: "2026-11-22T12:11:00Z",
      promoted_at: null,
    });
  });

  it("distinguishes previous accepted revision from latest failed attempt and cancels staged revision", async () => {
    const onRetry = vi.fn();
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    render(
      <QueryClientProvider client={queryClient}>
        <DataSourceStatusPanel source={sampleSource} onRetry={onRetry} />
      </QueryClientProvider>,
    );

    expect(
      await screen.findByText(/Commit: cafebabe9876/),
    ).toBeInTheDocument();
    expect(
      screen.getByText("template syntax error in templates/edge.j2"),
    ).toBeInTheDocument();
    expect(screen.getByText("Request ID: req-999")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Cancel staged" }));
    await waitFor(() => {
      expect(cancelRevisionMock).toHaveBeenCalledWith(
        sampleSource.id,
        "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
      );
    });

    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(onRetry).toHaveBeenCalledWith(sampleSource);
  });
});
