import { useEffect, useReducer } from "react";
import { useTranslation } from "react-i18next";

import type { HostLabelEntry, HostMetricSelection } from "@/features/observability/api";
import { cn } from "@/shared/lib/utils";
import { Hint } from "@/shared/ui-shared/Hint";
import { resolveHostAvailability, type HostAvailabilityState } from "./hostAvailability";

interface HostAvailabilityIndicatorProps {
  selection: HostMetricSelection | undefined;
  entry: HostLabelEntry | undefined;
  showNoData: boolean;
  className?: string;
}

const STATE_DOT: Record<HostAvailabilityState, string> = {
  up: "bg-status-positive",
  down: "bg-status-negative",
  unknown: "bg-muted-foreground",
  stale: "bg-muted-foreground",
};

export const HostAvailabilityIndicator = ({ selection, entry, showNoData, className }: HostAvailabilityIndicatorProps) => {
  const { t } = useTranslation();
  const { state, recheckAt } = resolveHostAvailability(selection, entry);
  const [check, recheck] = useReducer((count: number) => count + 1, 0);
  useEffect(() => {
    if (recheckAt === undefined) return;
    const timeout = window.setTimeout(recheck, Math.max(0, recheckAt - Date.now()));
    return () => window.clearTimeout(timeout);
  }, [check, recheckAt]);
  const stateLabel = t(`observability.availability.${state}`);
  if (!showNoData && (state === "unknown" || state === "stale")) return null;

  return (
    <Hint passive content={stateLabel}>
      <span
        role="img"
        tabIndex={0}
        aria-label={stateLabel}
        className={cn(
          "inline-flex size-4 shrink-0 items-center justify-center rounded-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
          className,
        )}
      >
        <span className={cn("size-2 rounded-full", STATE_DOT[state])} aria-hidden />
      </span>
    </Hint>
  );
};
