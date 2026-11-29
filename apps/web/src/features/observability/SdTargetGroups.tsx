import { useTranslation } from "react-i18next";

import { Badge } from "@/shared/ui-primitives/badge";
import { cn } from "@/shared/lib/utils";
import type { ServiceDiscoveryTargetGroup } from "@/features/observability/api";

function groupTitle(group: ServiceDiscoveryTargetGroup, fallback: string): string {
  const labels = group.labels;
  return (
    labels.piping_target_group ??
    labels.piping_site ??
    labels.piping_tenant ??
    labels.piping_role ??
    labels.piping_host_name ??
    labels.job ??
    fallback
  );
}

export interface SdTargetGroupsProps {
  groups: ServiceDiscoveryTargetGroup[];
  className?: string;
}

/**
 * Rendered Prometheus target groups: title, full label set and the emitted
 * target values. Pure presentation — the live discovery preview and the static
 * group editor preview both render through this component so the operator sees
 * one visual contract for the output.
 */
const SdTargetGroups = ({ groups, className }: SdTargetGroupsProps) => {
  const { t } = useTranslation();
  const targetGroupFallback = t("observability.sd.targetGroup", { defaultValue: "Target group" });

  return (
    <div className={cn("divide-y divide-border", className)}>
      {groups.map((group, idx) => (
        <div
          key={`${groupTitle(group, targetGroupFallback)}-${idx}`}
          className="grid gap-2 p-3"
          data-testid="sd-target-group"
        >
          <div className="min-w-0">
            <p className="break-all text-xs font-semibold">
              {groupTitle(group, targetGroupFallback)}
            </p>
            <p className="text-xs text-muted-foreground">
              {t("observability.targetsCount", {
                count: group.targets.length,
                defaultValue: `${group.targets.length} targets`,
              })}
            </p>
          </div>
          <div className="flex flex-wrap gap-1">
            {Object.entries(group.labels)
              .sort(([a], [b]) => a.localeCompare(b))
              .map(([key, value]) => (
                <Badge
                  key={key}
                  variant="secondary"
                  className="max-w-full whitespace-normal break-all rounded-md text-xs"
                >
                  {key}: {value}
                </Badge>
              ))}
          </div>
          <div className="flex flex-wrap gap-1">
            {group.targets.map((target) => (
              <code
                key={target}
                className="max-w-full whitespace-normal break-all rounded-md bg-accent px-1.5 py-1 text-xs text-muted-foreground"
              >
                {target}
              </code>
            ))}
          </div>
        </div>
      ))}
    </div>
  );
};

export default SdTargetGroups;
