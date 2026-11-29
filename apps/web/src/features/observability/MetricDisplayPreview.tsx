import { useId, useState } from "react";
import { useTranslation } from "react-i18next";
import { Input } from "@/shared/ui-primitives/input";
import FormField, { FormFieldControl } from "@/shared/ui-shared/FormField";
import FormSelect from "@/shared/ui-shared/FormSelect";
import type { LatestMetricItem, MetricQueryTestResponse, MonitoringMetricDescriptor } from "./api";
import { parseMetricNumericValue } from "./metricHelpers";
import MetricWidgetCard from "./MetricWidgetCard";

type Mode = "example" | "result" | "empty";

interface MetricDisplayPreviewProps {
  metric: MonitoringMetricDescriptor;
  result?: MetricQueryTestResponse;
}

function exampleValue(metric: MonitoringMetricDescriptor) {
  if (metric.widget_type === "table") return "";
  if (metric.value_type === "state" || metric.unit === "state" || metric.widget_type === "badge") return "up";
  if (metric.value_type === "timestamp") return "1795125600";
  if (metric.value_type === "log" || metric.widget_type === "log") return "INFO  GET /health  200";
  if (metric.unit === "s") return "0.183";
  return "72.5";
}

const TABLE_EXAMPLE = {
  data: {
    result: [
      { metric: { interface: "eth0" }, value: [0, "72.5"] },
      { metric: { interface: "eth1" }, value: [0, "31.2"] },
    ],
  },
};

function exampleSeries(value: unknown) {
  const number = parseMetricNumericValue(value);
  if (number === null) return [];
  const size = 60;
  const base = Math.abs(number) || 1;
  return Array.from({ length: size }, (_, index) => {
    const offset = index - (size - 1);
    return { timestamp: index * 60, value: number + base * (Math.sin(offset / 2) * 0.055 + offset / 600) };
  });
}

export default function MetricDisplayPreview({ metric, result }: MetricDisplayPreviewProps) {
  const { t } = useTranslation();
  const sampleId = useId();
  const [selection, setSelection] = useState<{ mode: Mode; result?: MetricQueryTestResponse }>();
  const [sample, setSample] = useState("");
  const current = selection && selection.result === result ? selection.mode : result ? "result" : "example";
  const example = exampleValue(metric);
  const table = metric.widget_type === "table";
  const value = current === "empty" ? null : current === "result" ? result?.value : table ? TABLE_EXAMPLE : sample.trim() || example;
  const latest: LatestMetricItem = {
    query: metric.query,
    status: "success",
    value,
    error: null,
    observed_at: null,
    expires_at: null,
  };
  const series = current === "example" && metric.widget_type === "sparkline" ? exampleSeries(value) : [];
  const options: { value: Mode; label: string }[] = [
    { value: "example", label: t("observability.metric.previewExample") },
    { value: "empty", label: t("observability.metric.previewNoData") },
  ];
  if (result) options.splice(1, 0, { value: "result", label: t("observability.metric.previewTestValue") });

  return (
    <section aria-label={t("observability.metric.preview")} className="grid min-w-0 content-start gap-3 rounded-md border border-border bg-background p-3 sm:p-4 @3xl:sticky @3xl:top-3">
      <h3 className="text-sm font-semibold">{t("observability.metric.preview")}</h3>
      <FormSelect label={t("observability.metric.previewInput")} value={current}
        onValueChange={(mode) => setSelection({ mode, result })} options={options} />
      {current === "example" && !table && (
        <FormField htmlFor={sampleId} label={t("observability.metric.previewSample")} help={t("observability.metric.previewLocalHint")}>
          <FormFieldControl><Input id={sampleId} value={sample} placeholder={example} onChange={(event) => setSample(event.target.value)} /></FormFieldControl>
        </FormField>
      )}
      <MetricWidgetCard metric={metric} latest={latest} series={series} sparklineLabel={t("observability.metric.previewExample")} />
      <div className="grid gap-1 border-t border-border pt-2">
        <p className="text-xs font-medium text-muted-foreground">{t("observability.metric.previewInspectorRow")}</p>
        <MetricWidgetCard variant="row" metric={metric} latest={latest} series={series} sparklineLabel={t("observability.metric.previewExample")} />
      </div>
    </section>
  );
}
