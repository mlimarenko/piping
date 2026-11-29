import type {
  HostLabelMetric,
  LatestMetricItem,
  MonitoringMetricDescriptor,
} from "@/features/observability/api";

export function hostLabelMetricItem(metric: HostLabelMetric): LatestMetricItem {
  return {
    metric_query_id: metric.metric_query_id,
    source_type: metric.source_type,
    query_type: metric.query_type,
    query: metric.query,
    value: metric.value,
    error: null,
    unit: metric.unit ?? null,
    value_type: metric.value_type ?? null,
    status: "success",
    observed_at: metric.observed_at ?? null,
    expires_at: metric.expires_at ?? null,
  };
}

export function hostLabelMetricDescriptor(metric: HostLabelMetric): MonitoringMetricDescriptor {
  return {
    metric_query_id: metric.metric_query_id,
    source_type: metric.source_type,
    query_type: metric.query_type,
    name: metric.label ?? metric.query,
    label: metric.label ?? null,
    query: metric.query,
    unit: metric.unit ?? null,
    value_type: metric.value_type ?? null,
    widget_type: metric.widget_type ?? null,
    options: metric.options,
    list_render: metric.list_render,
    show_in_list: true,
    category: metric.category ?? null,
    semantic: metric.semantic ?? null,
  };
}
