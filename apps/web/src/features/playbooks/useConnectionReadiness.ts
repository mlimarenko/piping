import { useQuery } from "@tanstack/react-query";
import { previewPlaybookTargetSet, previewTargetSelector } from "./api";

export function useConnectionReadiness(selection: { targetSetId: string } | { selector: Record<string, unknown> } | null, enabled: boolean) {
  return useQuery({
    queryKey: ["playbooks", "connection-readiness", selection],
    queryFn: ({ signal }) => selection && "targetSetId" in selection
      ? previewPlaybookTargetSet(selection.targetSetId, 50, true)
      : previewTargetSelector(selection && "selector" in selection ? selection.selector : {}, signal, true),
    enabled: enabled && selection !== null,
    retry: false,
  });
}
