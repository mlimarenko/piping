import { useTranslation } from "react-i18next";
import { cloneElement, createContext, useContext, type ReactElement } from "react";
import { Hint, TooltipText } from "@/shared/ui-shared/Hint";

import type { HostLabelMetric } from "@/features/observability/api";
import {
  metricHasValue,
  metricValueSummary,
} from "@/features/observability/metricHelpers";
import {
  metricCardStatus,
  metricGauge,
  type MetricCardStatus,
} from "@/features/observability/metricDisplay";
import {
  hostLabelMetricDescriptor,
  hostLabelMetricItem,
} from "@/features/observability/hostLabelProjection";
import { cn } from "@/shared/lib/utils";

// The rich owner and standalone metric labels must share the same context.
// eslint-disable-next-line react-refresh/only-export-components
export const RichObservabilityContext = createContext(false);

export function ObservabilityHint({ content, children }: { content: string; children: ReactElement<{ tabIndex?: number }> }) {
  const rich = useContext(RichObservabilityContext);
  return rich ? children : <Hint passive content={content}>{cloneElement(children, { tabIndex: 0 })}</Hint>;
}

export function ObservabilityText({ children, className }: { children: string; className?: string }) {
  const rich = useContext(RichObservabilityContext);
  return rich ? <span className={cn("break-all", className, "whitespace-normal")}>{children}</span> : <TooltipText className={className}>{children}</TooltipText>;
}

// Reuse the same CDS status tokens StatusChip / MetricWidgetCard use so colors
// stay consistent and dark-mode safe. No bespoke palette.
const STATUS_DOT: Record<MetricCardStatus, string> = {
  neutral: "bg-muted-foreground",
  normal: "bg-status-positive",
  warning: "bg-status-warning",
  critical: "bg-status-negative",
};

const STATUS_PILL: Record<MetricCardStatus, string> = {
  neutral: "border-border bg-muted text-muted-foreground",
  normal: "border-status-positive/35 bg-card text-status-positive",
  warning: "border-status-warning/45 bg-card text-status-warning",
  critical: "border-status-negative/45 bg-card text-status-negative",
};

const STATUS_BAR: Record<MetricCardStatus, string> = {
  neutral: "bg-muted-foreground/45",
  normal: "bg-status-positive",
  warning: "bg-status-warning",
  critical: "bg-status-negative",
};

type ListRender = "auto" | "dot" | "value" | "boolean" | "gauge";

function normalizeRender(value: string | null | undefined): ListRender {
  switch ((value ?? "").trim().toLowerCase()) {
    case "dot":
      return "dot";
    case "value":
      return "value";
    case "boolean":
      return "boolean";
    case "gauge":
      return "gauge";
    default:
      return "auto";
  }
}

function normalizeToken(value: string | null | undefined): string {
  return typeof value === "string" ? value.trim().toLowerCase() : "";
}

/**
 * `auto` derivation: state / boolean value types render as a boolean pill;
 * percent / gauge widgets render as a gauge bar; everything else is a value
 * pill. Mirrors how the inspector card picks a shape from the same fields.
 */
function resolveRender(render: ListRender, metric: HostLabelMetric): ListRender {
  if (render !== "auto") return render;
  const valueType = normalizeToken(metric.value_type);
  const widget = normalizeToken(metric.widget_type);
  if (valueType === "state" || valueType === "boolean" || widget === "badge") return "boolean";
  if (valueType === "percent" || widget === "gauge" || normalizeToken(metric.unit) === "%") {
    return "gauge";
  }
  return "value";
}

interface MetricLabelProps {
  metric: HostLabelMetric;
  /**
   * Show the metric's own label beside the formatted value, or beside the
   * no-data/status state. Connections needs every cell identifiable — a bare
   * `43%` does not say what it measures. The inspector/list strip keeps its
   * compact value-only default because it does not pass the opt-in.
   */
  showLabel?: boolean;
}

const MetricLabel = ({ metric, showLabel = false }: MetricLabelProps) => {
  const { t } = useTranslation();
  const item = hostLabelMetricItem(metric);
  const descriptor = hostLabelMetricDescriptor(metric);
  const summary = metricValueSummary(item, { value_type: metric.value_type, unit: metric.unit });
  const status = metricCardStatus(descriptor, item, summary);
  const label = metric.label?.trim() || metric.query;
  const render = resolveRender(normalizeRender(metric.list_render), metric);

  if (!metricHasValue(item)) {
    const labelWithValue = `${label}: ${t("observability.hostLabel.noValue", { defaultValue: "no data" })}`;
    return (
      <ObservabilityHint content={labelWithValue}><span
        className="inline-flex min-w-0 max-w-[12rem] shrink-0 items-center gap-1 text-xs text-muted-foreground"
        aria-label={labelWithValue}
      >
        <span className="h-1.5 w-1.5 shrink-0 rounded-full bg-muted-foreground/40" aria-hidden />
        {showLabel && <span className="truncate">{label}</span>}
        <span aria-hidden>—</span>
      </span></ObservabilityHint>
    );
  }

  const labelWithValue = `${label}: ${summary}`;

  if (render === "dot") {
    if (showLabel) {
      return (
        <ObservabilityHint content={labelWithValue}><span
          className="inline-flex min-w-0 max-w-[18rem] items-center gap-1 text-xs text-muted-foreground"
          aria-label={labelWithValue}
        >
          <span className="truncate">{label}</span>
          <span className="h-2 w-2 shrink-0 rounded-full" aria-hidden>
            <span className={cn("block h-full w-full rounded-full", STATUS_DOT[status])} aria-hidden />
          </span>
        </span></ObservabilityHint>
      );
    }
    return (
      <ObservabilityHint content={labelWithValue}><span
        className="inline-flex h-2 w-2 shrink-0 rounded-full"
        aria-label={labelWithValue}
      >
        <span className={cn("h-full w-full rounded-full", STATUS_DOT[status])} aria-hidden />
      </span></ObservabilityHint>
    );
  }

  if (render === "gauge") {
    const gauge = metricGauge(descriptor, item);
    return (
      <ObservabilityHint content={labelWithValue}><span
        className={cn(
          "inline-flex min-w-0 items-center gap-1 rounded-full border px-1.5 py-0.5 text-xs font-medium leading-none",
          showLabel ? "max-w-[18rem]" : "max-w-[7rem]",
          STATUS_PILL[status],
        )}
        aria-label={labelWithValue}
      >
        {showLabel && <span className="min-w-0 truncate">{label}</span>}
        {gauge && (
          <span className="h-1 w-6 shrink-0 overflow-hidden rounded-full bg-muted" aria-hidden>
            <span
              className={cn("block h-full rounded-full", STATUS_BAR[status])}
              style={{ width: `${gauge.fill}%` }}
            />
          </span>
        )}
        <span className={cn("tabular-nums", showLabel ? "shrink-0" : "truncate")}>{summary}</span>
      </span></ObservabilityHint>
    );
  }

  // `value` and `boolean` share the compact colored pill; the value text is the
  // already-formatted summary (boolean value types resolve to up/down).
  return (
    <ObservabilityHint content={labelWithValue}><span
      className={cn(
        "inline-flex min-w-0 items-center gap-1 rounded-full border px-1.5 py-0.5 text-xs font-medium leading-none",
        showLabel ? "max-w-[18rem]" : "max-w-[8rem]",
        STATUS_PILL[status],
      )}
      aria-label={labelWithValue}
    >
      {render === "boolean" && (
        <span className={cn("h-1.5 w-1.5 shrink-0 rounded-full", STATUS_DOT[status])} aria-hidden />
      )}
      {showLabel && <span className="min-w-0 truncate">{label}</span>}
      <span className={cn("tabular-nums", showLabel ? "shrink-0" : "truncate")}>{summary}</span>
    </span></ObservabilityHint>
  );
};

interface HostLabelStripProps {
  metrics: HostLabelMetric[] | undefined;
  max?: number;
}

export const HostLabelStrip = ({ metrics, max = 3 }: HostLabelStripProps) => {
  const { t } = useTranslation();
  if (!metrics || metrics.length === 0) return null;

  const shown = metrics.slice(0, max);
  const overflow = metrics.slice(max);
  const overflowDetails = overflow.map((metric) => {
    const label = metric.label?.trim() || metric.query;
    const summary = metricValueSummary(hostLabelMetricItem(metric), {
      value_type: metric.value_type,
      unit: metric.unit,
    });
    return `${label}: ${summary}`;
  }).join("\n");

  return (
    <span className="inline-flex min-w-0 items-center gap-1">
      {/* `query` is the identity; the index guards a host caching the same query
          twice. The strip is capped (default 3) and read-only. */}
      {shown.map((metric, index) => (
        <MetricLabel key={`${metric.query}:${index}`} metric={metric} />
      ))}
      {overflow.length > 0 && (
        <ObservabilityHint content={overflowDetails}><span
          className="inline-flex items-center rounded-full border border-border bg-muted px-1.5 py-0.5 text-xs font-medium leading-none text-muted-foreground"
          aria-label={t("observability.hostLabel.more", {
            count: overflow.length,
            defaultValue: "{{count}} more",
          })}
        >
          +{overflow.length}
        </span></ObservabilityHint>
      )}
    </span>
  );
};

export default MetricLabel;
