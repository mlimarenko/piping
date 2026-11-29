import type { HostLabelEntry, HostLabelMetric } from "@/features/observability/api";
import { hostLabelMetricItem } from "@/features/observability/hostLabelProjection";
import MetricLabel from "@/features/observability/MetricLabel";
import { metricHasValue, metricValueSummary, parseMetricNumericValue, rawMetricValue } from "@/features/observability/metricHelpers";
import { Hint } from "@/shared/ui-shared/Hint";
import type { Column, DataTableFilterOption, DataTableSortState } from "@/shared/ui-shared/DataTable";

interface TargetRow {
  id: string;
}

interface TableSample {
  metric: HostLabelMetric;
  label: string;
  order: number | string;
}

interface TableMetric {
  label: string;
  unit: string | null;
  samples: Map<string, TableSample>;
}

const MISSING = "missing";
const valueKey = (sample: TableSample | undefined) => sample ? `value:${sample.label}` : MISSING;

function metricId(metric: HostLabelMetric): string | undefined {
  if (!("metric_query_id" in metric) || typeof metric.metric_query_id !== "string") return;
  return metric.metric_query_id || undefined;
}

function readSample(metric: HostLabelMetric): TableSample | undefined {
  const item = hostLabelMetricItem(metric);
  if (!metricHasValue(item)) return;
  const raw = rawMetricValue(item);
  const label = metricValueSummary(item, metric);
  return {
    metric,
    label,
    order: typeof raw === "boolean" ? Number(raw) : parseMetricNumericValue(raw) ?? label,
  };
}

function collectMetrics(targets: readonly TargetRow[], entries: ReadonlyMap<string, HostLabelEntry>, unnamed: string) {
  const metrics = new Map<string, TableMetric>();
  for (const targetId of targets.map(({ id }) => id).sort()) {
    const entry = entries.get(targetId);
    for (const metric of entry?.metrics ?? []) {
      const id = metricId(metric);
      if (!id) continue;
      const key = `metric:${id}`;
      const column = metrics.get(key) ?? {
        label: metric.label?.trim() || unnamed,
        unit: metric.unit?.trim() || null,
        samples: new Map<string, TableSample>(),
      };
      metrics.set(key, column);
      const sample = entry?.stale ? undefined : readSample(metric);
      if (sample) column.samples.set(targetId, sample);
    }
  }
  return metrics;
}

function columnLabel(metric: TableMetric, labels: Set<string>) {
  const withUnit = metric.unit && labels.has(metric.label) ? `${metric.label} (${metric.unit})` : metric.label;
  let label = withUnit;
  for (let copy = 2; labels.has(label); copy += 1) label = `${withUnit} (${copy})`;
  labels.add(label);
  return label;
}

function filterOptions(metric: TableMetric, total: number, missing: string): DataTableFilterOption[] {
  const options = new Map<string, { value: string; label: string; count: number }>();
  for (const sample of metric.samples.values()) {
    const value = valueKey(sample);
    const count = (options.get(value)?.count ?? 0) + 1;
    options.set(value, { value, label: sample.label, count });
  }
  const result = [...options.values()];
  const withoutSample = total - metric.samples.size;
  if (withoutSample > 0) result.push({ value: MISSING, label: missing, count: withoutSample });
  return result;
}

export function connectionMetricTable<T extends TargetRow>(
  targets: readonly T[],
  entries: ReadonlyMap<string, HostLabelEntry>,
  copy: { unnamed: string; missing: string; reserved?: string[] },
) {
  const metrics = collectMetrics(targets, entries, copy.unnamed);
  const labels = new Set(copy.reserved);
  const columns: Column<T>[] = Array.from(metrics, ([key, metric]) => {
    const label = columnLabel(metric, labels);
    return {
      key,
      label,
      sortable: true,
      filterOptions: filterOptions(metric, targets.length, copy.missing),
      getSortValue: (target) => metric.samples.get(target.id)?.order,
      render: (target) => {
        const sample = metric.samples.get(target.id);
        return sample
          ? <MetricLabel metric={{ ...sample.metric, label }} />
          : <Hint content={copy.missing}><span className="text-muted-foreground" aria-label={copy.missing}>{"\u2013"}</span></Hint>;
      },
    };
  });
  return { columns, metrics };
}

export function filterAndSortConnectionMetrics<T extends TargetRow>(
  targets: T[],
  metrics: ReadonlyMap<string, TableMetric>,
  filters: Record<string, string[]>,
  sort: DataTableSortState | null,
): T[] {
  const active = Object.entries(filters).flatMap(([key, values]) => {
    const column = metrics.get(key);
    return column && values.length ? [{ column, values: new Set(values) }] : [];
  });
  const filtered = active.length
    ? targets.filter(({ id }) => active.every(({ column, values }) => values.has(valueKey(column.samples.get(id)))))
    : targets;
  const column = sort && metrics.get(sort.key);
  if (!sort || !column) return filtered;
  const direction = sort.dir === "asc" ? 1 : -1;
  return [...filtered].sort((a, b) => {
    const left = column.samples.get(a.id)?.order;
    const right = column.samples.get(b.id)?.order;
    if (left === undefined) return right === undefined ? 0 : 1;
    if (right === undefined) return -1;
    if (typeof left === "number" && typeof right === "number") return (left - right) * direction;
    return String(left).localeCompare(String(right), undefined, { numeric: true }) * direction;
  });
}
