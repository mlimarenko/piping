import { useQuery } from "@tanstack/react-query";

import { previewPlaybookTargetSet } from "./api";
import type { TargetSetPreviewState } from "./TargetSetPicker";

export function targetSetPreviewState(targetSetId: string, canRead: boolean, preview: { isError: boolean; data?: { total: number } }): TargetSetPreviewState {
  if (!targetSetId) return { kind: "idle" };
  if (!canRead) return { kind: "denied" };
  if (preview.isError) return { kind: "error" };
  if (!preview.data) return { kind: "pending" };
  return { kind: "ready", total: preview.data.total };
}

/** Resolved composition of one target set for the picker preview. */
export function useTargetSetPreview(targetSetId: string, canRead: boolean): TargetSetPreviewState {
  const preview = useQuery({
    queryKey: ["playbooks", "target-set-preview", targetSetId],
    queryFn: () => previewPlaybookTargetSet(targetSetId, 50),
    enabled: canRead && Boolean(targetSetId),
  });
  return targetSetPreviewState(targetSetId, canRead, preview);
}
