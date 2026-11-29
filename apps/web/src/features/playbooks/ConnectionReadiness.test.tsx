import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { ConnectionReadiness } from "./ConnectionReadiness";
import { connectionsReady } from "./launchReadiness";
import type { PlaybookTargetSelectorPreview } from "./api";

const ready: PlaybookTargetSelectorPreview = {
  items: [], total: 2, limit: 50, truncated: false,
  connection_readiness: { checked_hosts: 2, ready_hosts: 2, unprepared_hosts: 0, denied_hosts: 0, failed_hosts: 0, complete: true },
};

describe("connection readiness before enable", () => {
  it("does not claim readiness while loading, on failure or without a server precheck", () => {
    const retry = vi.fn();
    const view = render(<ConnectionReadiness preview={{ status: "loading" }} onRetry={retry} />);
    expect(screen.getByRole("status")).toHaveTextContent(/checking connections/i);
    expect(screen.getByRole("button", { name: /check again/i })).toBeDisabled();
    view.rerender(<ConnectionReadiness preview={{ status: "failed" }} onRetry={retry} />);
    expect(screen.getByRole("alert")).toHaveTextContent(/could not be checked/i);
    fireEvent.click(screen.getByRole("button", { name: /check again/i }));
    expect(retry).toHaveBeenCalledOnce();
    expect(connectionsReady({ ...ready, connection_readiness: undefined })).toBe(false);
  });

  it("shows empty and unprepared selections without exposing resolver errors", () => {
    const view = render(<ConnectionReadiness preview={{ status: "ready", data: { ...ready, total: 0, connection_readiness: { ...ready.connection_readiness!, checked_hosts: 0, ready_hosts: 0 } } }} onRetry={vi.fn()} />);
    expect(screen.getByRole("status")).toHaveTextContent(/no eligible hosts/i);
    view.rerender(<ConnectionReadiness preview={{ status: "ready", data: { ...ready, connection_readiness: { ...ready.connection_readiness!, ready_hosts: 0, unprepared_hosts: 2 } } }} onRetry={vi.fn()} />);
    expect(screen.getByText(/SSH host keys or Windows transport settings/i)).toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent(/0 of 2 hosts/i);
    expect(screen.queryByText(/secret_id|private_key|[0-9a-f]{8}-[0-9a-f]{4}-/i)).not.toBeInTheDocument();
  });

  it("requires a complete successful check for every host", () => {
    expect(connectionsReady(ready)).toBe(true);
    for (const data of [
      { ...ready, total: 0 },
      { ...ready, connection_readiness: { ...ready.connection_readiness!, complete: false } },
      { ...ready, connection_readiness: { ...ready.connection_readiness!, checked_hosts: 1 } },
      { ...ready, connection_readiness: { ...ready.connection_readiness!, denied_hosts: 1 } },
      { ...ready, connection_readiness: { ...ready.connection_readiness!, failed_hosts: 1 } },
    ]) expect(connectionsReady(data)).toBe(false);
    render(<ConnectionReadiness preview={{ status: "ready", data: { ...ready, connection_readiness: { ...ready.connection_readiness!, complete: false } } }} onRetry={vi.fn()} />);
    expect(screen.getByText(/does not cover the whole selection/i)).toBeInTheDocument();
  });
});
