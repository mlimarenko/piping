import { useTranslation } from "react-i18next";
import { inventoryResourceStatusLabel } from "@/features/inventory/resourceStatus";
import type { HostLabelEntry, HostMetricSelection } from "@/features/observability/api";
import { HostAvailabilityIndicator } from "@/features/observability/HostAvailabilityIndicator";
import { useMonitoringDisplayPolicy } from "@/features/observability/monitoringDisplayPolicy";
import StatusChip from "@/shared/ui-shared/StatusChip";
import { Hint } from "@/shared/ui-shared/Hint";
import { cn } from "@/shared/lib/utils";
import type { ResourceStatus } from "@/shared/api/types";
import { hostStatusMap, UNAVAILABLE } from "./hostPresentation";

export function HostStatusValue({
  status,
  label,
}: {
  status?: ResourceStatus | null;
  label: string;
}) {
  const { presentation } = useMonitoringDisplayPolicy();
  if (!status) return <span className="text-xs text-muted-foreground">{UNAVAILABLE}</span>;
  if (presentation === "availability") return <span className="text-sm text-muted-foreground">{label}</span>;
  return <StatusChip status={hostStatusMap[status]} label={label} />;
}

export function HostListStatus({
  status,
  selection,
  entry,
  className,
}: {
  status?: ResourceStatus | null;
  selection: HostMetricSelection | undefined;
  entry: HostLabelEntry | undefined;
  className?: string;
}) {
  const { t } = useTranslation();
  const { presentation, showNoData } = useMonitoringDisplayPolicy();
  if (presentation === "availability") {
    return <HostAvailabilityIndicator selection={selection} entry={entry} showNoData={showNoData} className={className} />;
  }
  if (!status) return null;
  const label = `${t("connections.inventoryStatus")}: ${inventoryResourceStatusLabel(t, status)}`;
  return (
    <Hint content={label}>
      <span className={cn("flex h-4 w-2 shrink-0 items-center justify-center", className)} role="img" aria-label={label}>
        <span
          aria-hidden
          className={cn(
            "size-1.5 rounded-full",
            status === "active" && "bg-status-positive",
            status === "planned" && "bg-status-info",
            status === "staged" && "bg-status-warning",
            status === "decommissioning" && "bg-status-negative",
            status === "offline" && "bg-muted-foreground",
          )}
        />
      </span>
    </Hint>
  );
}
