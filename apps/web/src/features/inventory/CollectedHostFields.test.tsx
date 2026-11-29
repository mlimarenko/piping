import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import "@/shared/i18n";
import CollectedHostFields from "./CollectedHostFields";

const observation = { field: "serial", owned: true, source_kind: "playbook_run", source_id: "01900000-0000-7000-8000-000000000001", observed_at: "2026-01-01T00:00:00Z" };

describe("host field provenance", () => {
  it("shows a recorded source and observation time", () => {
    render(<CollectedHostFields value={[observation]} />);
    expect(screen.getByText("Serial — Collector-owned")).toBeInTheDocument();
    expect(screen.getByText(/Source: playbook_run/)).toHaveTextContent(observation.source_id);
    expect(screen.getByText(/Observed at:/).querySelector("time")).toHaveAttribute("datetime", observation.observed_at);
  });
  it("distinguishes a changed field from collector ownership", () => {
    render(<CollectedHostFields value={[{ ...observation, owned: false }]} />);
    expect(screen.getByText("Serial — Changed since collection")).toBeInTheDocument();
    expect(screen.getByText(/Last collection source:/)).toBeInTheDocument();
    expect(screen.queryByText(/Collector-owned/)).not.toBeInTheDocument();
  });
  it("does not invent an observation for unknown or malformed input", () => {
    const { rerender, container } = render(<CollectedHostFields value={null} />);
    expect(container).toBeEmptyDOMElement();
    rerender(<CollectedHostFields value={[{ ...observation, observed_at: "invalid" }]} />);
    expect(container).toBeEmptyDOMElement();
  });
});
