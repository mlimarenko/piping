import { fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import { ApiError } from "@/shared/api/client";
import type { TargetRulePreview } from "./api";
import TargetRulePreviewPanel from "./TargetRulePreviewPanel";
import type { TargetRuleDraftPreview } from "./useTargetRuleDraftPreview";

function preview(overrides: Partial<TargetRulePreview> = {}): TargetRulePreview {
  return {
    canonical_match: {},
    matched_host_count: 0,
    scrape_eligible_host_count: 0,
    target_count: 0,
    hosts: [],
    limit: 20,
    offset: 0,
    has_more: false,
    scan_limit: 5000,
    target_budget: 20000,
    ...overrides,
  };
}

function state(overrides: Partial<TargetRuleDraftPreview>): TargetRuleDraftPreview {
  return {
    status: "pending",
    draftKey: "draft-1",
    preview: null,
    previewKey: null,
    error: null,
    refetch: vi.fn(),
    ...overrides,
  };
}

const noConfirmation = { checked: false, onCheckedChange: vi.fn() };

beforeEach(async () => {
  await i18n.changeLanguage("en");
  vi.clearAllMocks();
});

describe("target rule live preview", () => {
  it("distinguishes an exact zero from a failed request and never renders zeroes for a failure", () => {
    const refetch = vi.fn();
    const view = render(
      <TargetRulePreviewPanel
        preview={state({
          status: "error",
          error: new ApiError({ status: 400, message: "Service discovery target budget exceeded" }),
          refetch,
        })}
        zeroConfirmation={noConfirmation}
        canConfirmEmpty={false}
      />,
    );

    expect(
      screen.getByText(
        "The server rejected this rule. Your draft is kept; review the fields and the fresh preview.",
      ),
    ).toBeVisible();
    expect(screen.queryByText("Matched hosts")).not.toBeInTheDocument();
    expect(screen.queryByText("0")).not.toBeInTheDocument();
    expect(screen.queryByRole("checkbox")).not.toBeInTheDocument();
    expect(screen.queryByText(/budget exceeded/)).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Recalculate" }));
    expect(refetch).toHaveBeenCalledTimes(1);
    view.unmount();
  });

  it("shows the exact zero counts and the explicit confirmation for a zero match", () => {
    render(
      <TargetRulePreviewPanel
        preview={state({
          status: "ready",
          preview: preview(),
          previewKey: "draft-1",
        })}
        zeroConfirmation={noConfirmation}
        canConfirmEmpty
      />,
    );

    expect(screen.getByText("Matched hosts")).toBeVisible();
    expect(screen.getByText("No host you can see matches this draft.")).toBeVisible();
    expect(screen.getByRole("checkbox")).toBeVisible();
    expect(screen.getByRole("checkbox")).not.toBeChecked();
  });

  it("lists matched hosts with canonical reason copy and the exact matched total", () => {
    render(
      <TargetRulePreviewPanel
        preview={state({
          status: "ready",
          preview: preview({
            matched_host_count: 41,
            scrape_eligible_host_count: 40,
            target_count: 80,
            has_more: true,
            hosts: [
              {
                host_id: "66666666-6666-4666-8666-666666666666",
                host_name: "node-1",
                kind: "device",
                status: "offline",
                matched: true,
                scrape_eligible: false,
                reason: "status_filtered",
                target_count: 0,
                targets: [],
                explain: { fields: [{ field: "kind", matched_values: ["device"] }] },
              },
            ],
          }),
          previewKey: "draft-1",
        })}
        zeroConfirmation={noConfirmation}
        canConfirmEmpty={false}
      />,
    );

    expect(screen.getByText("node-1")).toBeVisible();
    expect(screen.getByText("Showing 1 of 41 matching hosts.")).toBeVisible();
    expect(screen.getByText("Excluded by the discovery status filter.")).toBeVisible();
    expect(screen.getByText("More matched hosts exist; only the first page is listed.")).toBeVisible();
    expect(screen.queryByRole("checkbox")).not.toBeInTheDocument();
  });

  it("withholds counts and confirmation while the draft is pending or outdated", () => {
    const view = render(
      <TargetRulePreviewPanel
        preview={state({ status: "stale" })}
        zeroConfirmation={noConfirmation}
        canConfirmEmpty={false}
      />,
    );
    expect(
      screen.getByText(
        "The draft changed after this preview. Wait for the new result before saving.",
      ),
    ).toBeVisible();
    expect(screen.queryByText("Matched hosts")).not.toBeInTheDocument();
    expect(screen.queryByRole("checkbox")).not.toBeInTheDocument();

    view.rerender(
      <TargetRulePreviewPanel
        preview={state({ status: "pending" })}
        zeroConfirmation={noConfirmation}
        canConfirmEmpty={false}
      />,
    );
    expect(screen.getByText("Matching the current draft…")).toBeVisible();
    expect(screen.queryByText("Matched hosts")).not.toBeInTheDocument();
  });
});
