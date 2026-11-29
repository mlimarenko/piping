import { render, screen, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import "@/shared/i18n";
import type { PlaybookRunEvent } from "@/features/playbooks/api";
import { RunOutcomeSummary } from "./RunOutcomeSummary";

const base = {
  id: "event-1", run_id: "run-1", run_group_id: "group-1", event_sequence: 1,
  event_kind: "result" as const, event_type: "collected_facts_ingest_verified",
  created_at: "2026-07-08T00:00:00Z", server_verified_ingest: true, host: "test-host",
  payload: {
    connection_target_id: "11111111-1111-4111-8111-111111111111",
    inventory_id: "22222222-2222-4222-8222-222222222222", inventory_kind: "device",
    observed_at: "2026-07-08T00:00:00Z", collection_origin: "source_reported",
    groups: [
      { group: "serial", collection: { status: "complete", reason: null }, write: { status: "success", reason: null, updated: 1, skipped: 0 } },
      { group: "interfaces", collection: { status: "partial", reason: "permission_denied" }, write: { status: "error", reason: "write_failed", updated: 0, skipped: 0 } },
      { group: "ip_addresses", collection: { status: "skipped", reason: "disabled" }, write: { status: "skipped", reason: "write_policy_disabled", updated: 0, skipped: 0 } },
    ],
  },
};

describe("run outcome attribution", () => {
  it("separates source collection from server writes and explains partial, error and skipped groups", () => {
    render(<RunOutcomeSummary events={[base]} loading={false} failed={false} />);
    expect(screen.getByText("Collection · source-reported")).toBeInTheDocument();
    expect(screen.getByText("Write · server-recorded")).toBeInTheDocument();
    expect(screen.getByText("Host test-host")).toBeInTheDocument();
    expect(screen.getByText("11111111-1111-4111-8111-111111111111", { exact: false })).toBeInTheDocument();
    const serial = screen.getByRole("row", { name: /Serial/ });
    const interfaces = screen.getByRole("row", { name: /Interfaces/ });
    const addresses = screen.getByRole("row", { name: /IP addresses/ });
    expect(within(serial).getByText("Complete")).toBeInTheDocument();
    expect(within(serial).getByText("Succeeded")).toBeInTheDocument();
    expect(within(interfaces).getByText(/Partial · Permission denied/)).toBeInTheDocument();
    expect(within(interfaces).getByText(/Error · Write failed/)).toBeInTheDocument();
    expect(within(addresses).getByText(/Skipped · Writing disabled/)).toBeInTheDocument();
  });

  it("does not promote an old reserved event or a generic payload claim", () => {
    const historical = { ...base, server_verified_ingest: false };
    const spoof = { ...base, id: "event-2", event_type: "runner_on_ok", server_verified_ingest: false, payload: { ...base.payload, server_verified_ingest: true } };
    render(<RunOutcomeSummary events={[historical, spoof]} loading={false} failed={false} />);
    expect(screen.getByText(/No server-recorded inventory write/)).toBeInTheDocument();
    expect(screen.queryByText("Write · server-recorded")).not.toBeInTheDocument();
  });

  it.each(["true", 1, {}])("rejects malformed truthy provenance %s without overwriting a verified receipt", (provenance) => {
    const malformed = { ...base, id: "event-2", server_verified_ingest: provenance, host: "spoofed", payload: { groups: "invalid" } } as unknown as PlaybookRunEvent;
    const view = render(<RunOutcomeSummary events={[malformed]} loading={false} failed={false} />);
    expect(screen.getByText(/No server-recorded inventory write/)).toBeInTheDocument();
    expect(screen.queryByText("Write · server-recorded")).not.toBeInTheDocument();
    view.rerender(<RunOutcomeSummary events={[base, malformed]} loading={false} failed={false} />);
    expect(screen.getByText("Host test-host")).toBeInTheDocument();
    expect(screen.getByText("Succeeded")).toBeInTheDocument();
    expect(screen.queryByText(/could not be read/)).not.toBeInTheDocument();
  });

  it("handles preview, missing and malformed receipts without claiming success", () => {
    const view = render(<RunOutcomeSummary events={[]} loading={false} failed={false} />);
    expect(screen.getByText(/A preview does not write inventory/)).toBeInTheDocument();
    view.rerender(<RunOutcomeSummary events={[{ ...base, payload: { groups: "not an array" } }]} loading={false} failed={false} />);
    expect(screen.getByText(/could not be read/)).toBeInTheDocument();
    expect(screen.queryByText("Succeeded")).not.toBeInTheDocument();
  });
});
