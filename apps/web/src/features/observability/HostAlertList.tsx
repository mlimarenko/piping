import { AlertTriangle } from "lucide-react";
import { useTranslation } from "react-i18next";

import type { HostAlert, HostLabelEntry } from "@/features/observability/api";
import { cn } from "@/shared/lib/utils";
import { alertSeverityStatus } from "./alertSeverity";
import type { MetricCardStatus } from "./metricDisplay";

const ALERT_DOT: Record<Exclude<MetricCardStatus, "neutral">, string> = {
  normal: "bg-status-positive",
  warning: "bg-status-warning",
  critical: "bg-status-negative",
};

function AlertRow({ alert }: { alert: HostAlert }) {
  const status = alertSeverityStatus(alert.severity);
  const name = alert.name?.trim() || "alert";
  const severity = alert.severity?.trim();
  const summary = alert.summary?.trim();
  return (
    <div className="flex items-start gap-1.5 text-xs leading-snug">
      <span
        className={cn("mt-1 size-1.5 shrink-0 rounded-full", ALERT_DOT[status])}
        aria-hidden
      />
      <div className="min-w-0">
        <div className="flex min-w-0 items-baseline gap-1.5">
          <span className="truncate font-medium text-foreground">{name}</span>
          {severity && (
            <span className="shrink-0 text-xs uppercase tracking-wide text-muted-foreground">
              {severity}
            </span>
          )}
        </div>
        {summary && (
          <p className="line-clamp-2 text-muted-foreground">{summary}</p>
        )}
      </div>
    </div>
  );
}

export function HostAlertList({ entry }: { entry: HostLabelEntry | undefined }) {
  const { t } = useTranslation();
  const alerts = entry?.alerts ?? [];

  return (
    <>
      {entry?.alerts_stale && <p className="text-xs text-muted-foreground">{t("observability.alert.sourceUnavailable")}</p>}
      {alerts.length > 0 && (
        <div className="space-y-1.5">
          <div className="flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
            <AlertTriangle className="size-3 text-status-warning" aria-hidden />
            <span>{t("observability.hover.alerts")}</span>
          </div>
          <div className="space-y-1.5">
            {/* Alerts have no stable id and can share a name across instances. */}
            {alerts.map((alert, index) => (
              <AlertRow key={`${alert.name}:${index}`} alert={alert} />
            ))}
          </div>
        </div>
      )}
    </>
  );
}
