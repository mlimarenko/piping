import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import NestedEditorSection from "./NestedEditorSection";
import type { RelationSpec } from "./descriptorFromSpec";
import type { NestedEditorTree } from "./useNestedEditorTree";

describe("NestedEditorSection", () => {
  it("explains blocked deletion visibly and on the focusable disabled hint", () => {
    const spec: RelationSpec = {
      key: "interfaces", childEntity: "Interfaces", title: "Interfaces", icon: "Network",
      listFilterKey: "device_id", listRoute: "interfaces", parentFkField: "deviceId",
      rowForm: { kind: "config", entity: "Interfaces" },
    };
    const markDeleted = vi.fn();
    const tree: NestedEditorTree = {
      nodes: { row: { localId: "row", realId: "id", specKey: "interfaces", draft: { name: "eth0" }, baseline: {}, status: "clean", childrenLoaded: false, truncated: true, levelTotal: 2 } },
      rowsByRelation: () => ["row"], expanded: new Set(), isExpanded: () => false,
      toggleExpand: vi.fn(), addRow: () => "new", patchDraft: vi.fn(), markDeleted,
      retryNode: vi.fn(), isDirty: false, validationErrors: () => ({}), hasInvalid: false,
      save: vi.fn(), loadRootRelation: vi.fn(),
    };
    render(<NestedEditorSection spec={spec} tree={tree} />);
    expect(screen.getByText(en.nestedEditor.deleteBlockedTruncated, { exact: false })).toBeVisible();
    const button = screen.getByRole("button", { name: en.delete });
    expect(button).toBeDisabled();
    fireEvent.focus(button.parentElement!);
    expect(screen.getByRole("tooltip")).toHaveTextContent(en.nestedEditor.deleteBlockedTruncated);
    expect(markDeleted).not.toHaveBeenCalled();
  });
});
