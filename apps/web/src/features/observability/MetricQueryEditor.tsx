import { useMemo, useState, type ReactNode } from "react";
import { useNavigate, useParams } from "react-router";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Loader2 } from "lucide-react";
import ZabbixMetricItemPicker from "./ZabbixMetricItemPicker";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/shared/ui-primitives/collapsible";
import { useApiMutation } from "@/shared/api/hooks";
import { ApiError } from "@/shared/api/client";
import { RequireCapability } from "@/shared/auth/permissions";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { notify } from "@/shared/lib/notifications";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import { Switch } from "@/shared/ui-primitives/switch";
import FormField, { FormFieldControl } from "@/shared/ui-shared/FormField";
import FormGrid from "@/shared/ui-shared/FormGrid";
import FormSelect from "@/shared/ui-shared/FormSelect";
import FormSection from "@/shared/ui-shared/FormSection";
import EntityEditorPage from "@/shared/ui-shared/EntityEditorPage";
import PageState from "@/shared/ui-shared/PageState";
import {
  createMetricQuery,
  listMetricQueries,
  listQuerySources,
  testMetricQuery,
  updateMetricQuery,
  type MetricQueryItem,
  type MetricQueryListResponse,
  type MetricQueryRequest,
  type MetricQueryTestRequest,
  type MetricQueryTestResponse,
} from "@/features/observability/api";
import { searchConnectionTargets } from "@/features/connections/api";
import ThresholdEditor from "./ThresholdEditor";
import {
  THRESHOLD_EDITOR_DEFAULTS,
  statusFromThresholdValue,
  thresholdValueFromStatus,
  validateThresholdValue,
  type ThresholdEditorValue,
} from "./thresholdValue";
import {
  defaultQueryTypeForSourceType,
  isMetricQueryTypeCompatible,
  isMonitoringSourceType,
  isZabbixSourceType,
  queryTypesForSourceType,
} from "./monitoringTaxonomy";
import { METRIC_QUERIES_KEY, invalidateInspectorMetricCaches } from "./keys";
import { parseMetricNumericValue, replaceById } from "./metricHelpers";
import MetricDisplayPreview from "./MetricDisplayPreview";
import MonitoringSourceFamilyField from "./MonitoringSourceFamilyField";
import {
  OBSERVABILITY_ENTITY_ROUTES,
  observabilityListHref,
  observabilityRecordHref,
} from "./observabilityRoutes";

function formatMetricTestError(
  rawError: string,
  t: TFunction,
): { message: string; hint?: string } {
  const err = rawError.trim();
  if (/Zabbix host .* was not found/i.test(err)) {
    return {
      message: t("observability.metric.testErrors.hostNotFound", {
        defaultValue: "Host not found in Zabbix.",
      }),
      hint: t("observability.metric.testErrors.hostNotFoundHint", {
        defaultValue:
          "Verify the host is registered in Zabbix and matches the source host matching rule.",
      }),
    };
  }
  if (/Zabbix host .* is ambiguous/i.test(err)) {
    return {
      message: t("observability.metric.testErrors.hostAmbiguous", {
        defaultValue: "Multiple Zabbix hosts matched this target.",
      }),
      hint: t("observability.metric.testErrors.hostAmbiguousHint", {
        defaultValue: "Refine host matching or host groups in query source options.",
      }),
    };
  }
  if (/Zabbix item .* was not found/i.test(err)) {
    return {
      message: t("observability.metric.testErrors.itemNotFound", {
        defaultValue: "Item not found on this host in Zabbix.",
      }),
      hint: t("observability.metric.testErrors.itemNotFoundHint", {
        defaultValue:
          "Check the item key, name, or ID and verify the item exists on the host or template.",
      }),
    };
  }
  if (/Zabbix item .* is ambiguous/i.test(err)) {
    return {
      message: t("observability.metric.testErrors.itemAmbiguous", {
        defaultValue: "Multiple items matched this item name.",
      }),
      hint: t("observability.metric.testErrors.itemAmbiguousHint", {
        defaultValue: "Use the exact item key or item ID to uniquely identify the item.",
      }),
    };
  }
  if (/belongs to Zabbix host .* and cannot be read/i.test(err)) {
    return {
      message: t("observability.metric.testErrors.itemWrongHost", {
        defaultValue: "Item belongs to a different Zabbix host.",
      }),
      hint: t("observability.metric.testErrors.itemWrongHostHint", {
        defaultValue: "Item IDs are restricted to the resolved target host.",
      }),
    };
  }
  if (/current value is older than/i.test(err)) {
    return {
      message: t("observability.metric.testErrors.sampleStale", {
        defaultValue: "Sample data is stale.",
      }),
      hint: t("observability.metric.testErrors.sampleStaleHint", {
        defaultValue:
          "No recent sample received from Zabbix within the source freshness window.",
      }),
    };
  }
  if (/has no current value/i.test(err)) {
    return {
      message: t("observability.metric.testErrors.noData", {
        defaultValue: "No current value recorded in Zabbix.",
      }),
      hint: t("observability.metric.testErrors.noDataHint", {
        defaultValue: "The item exists, but Zabbix has not recorded any samples yet.",
      }),
    };
  }
  if (/in an unsupported state/i.test(err)) {
    return {
      message: t("observability.metric.testErrors.unsupportedState", {
        defaultValue: "Item is in an unsupported or disabled state in Zabbix.",
      }),
    };
  }
  if (
    /returned a non-numeric current value/i.test(err) ||
    /has unsupported value type/i.test(err)
  ) {
    return {
      message: t("observability.metric.testErrors.typeMismatch", {
        defaultValue: "Item value type does not match metric interpretation.",
      }),
      hint: t("observability.metric.testErrors.typeMismatchHint", {
        defaultValue: "This item returned text. Set value type to text or log if needed.",
      }),
    };
  }
  if (/target_id is required/i.test(err)) {
    return {
      message: t("observability.metric.testErrors.targetRequired", {
        defaultValue: "A connection target is required to test Zabbix queries.",
      }),
    };
  }
  return {
    message: t("observability.metric.testErrors.genericMessage"),
    hint: t("observability.metric.testErrors.genericHint"),
  };
}

const VALUE_TYPES = [
  "auto",
  "state",
  "number",
  "percent",
  "bytes",
  "duration",
  "text",
  "timestamp",
  "log",
  "table",
] as const;
const WIDGET_TYPES = ["stat", "badge", "gauge", "sparkline", "table", "log"] as const;
const UNIT_PRESETS = ["%", "ms", "s", "B", "B/s", "state", "count"] as const;
const TEST_TARGET_SEARCH_LIMIT = 25;

type JsonRecord = Record<string, unknown>;

function asRecord(value: unknown): JsonRecord {
  return value && typeof value === "object" && !Array.isArray(value)
    ? { ...(value as JsonRecord) }
    : {};
}

function slugify(value: string): string {
  return value
    .toLowerCase()
    .trim()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

interface DraftState {
  name: string;
  slug: string;
  slugTouched: boolean;
  label: string;
  category: string;
  query: string;
  unit: string;
  description: string;
  sortOrder: string;
  defaultShowInInspector: boolean;
  default_show_in_list: boolean;
  enabled: boolean;
  sourceType: string;
  queryType: string;
  lastPromqlQueryType: string;
  lastZabbixQueryType: string;
  valueType: string;
  widgetType: string;
  threshold: ThresholdEditorValue;
  gaugeMin: string;
  gaugeMax: string;
  sparklinePoints: string;
}

const EMPTY_DRAFT: DraftState = {
  name: "",
  slug: "",
  slugTouched: false,
  label: "",
  category: "",
  query: "",
  unit: "",
  description: "",
  sortOrder: "0",
  defaultShowInInspector: true,
  default_show_in_list: true,
  enabled: true,
  sourceType: "prometheus",
  queryType: "promql",
  lastPromqlQueryType: "promql",
  lastZabbixQueryType: "zabbix_item_key",
  valueType: "auto",
  widgetType: "stat",
  threshold: { ...THRESHOLD_EDITOR_DEFAULTS },
  gaugeMin: "",
  gaugeMax: "",
  sparklinePoints: "",
};

function draftFromItem(item: MetricQueryItem): DraftState {
  const options = asRecord(item.options);
  const display = asRecord(options.display);
  const range = asRecord(display.range);
  const sparkline = asRecord(display.sparkline);
  const status = display.status;
  const lastPromqlQueryType =
    !isZabbixSourceType(item.source_type) &&
    isMetricQueryTypeCompatible(item.source_type, item.query_type)
      ? item.query_type
      : EMPTY_DRAFT.lastPromqlQueryType;
  const lastZabbixQueryType =
    isZabbixSourceType(item.source_type) &&
    isMetricQueryTypeCompatible(item.source_type, item.query_type)
      ? item.query_type
      : EMPTY_DRAFT.lastZabbixQueryType;
  return {
    name: item.name,
    slug: item.slug,
    slugTouched: true,
    label: item.label ?? "",
    category: item.category ?? "",
    query: item.query,
    unit: item.unit ?? "",
    description: item.description ?? "",
    sortOrder: String(item.sort_order),
    defaultShowInInspector: item.default_show_in_inspector,
    default_show_in_list: item.default_show_in_list,
    enabled: item.enabled,
    sourceType: item.source_type,
    queryType: item.query_type,
    lastPromqlQueryType,
    lastZabbixQueryType,
    valueType: item.value_type,
    widgetType: item.widget_type,
    threshold: thresholdValueFromStatus(status),
    gaugeMin: String(parseMetricNumericValue(display.min ?? range.min) ?? ""),
    gaugeMax: String(parseMetricNumericValue(display.max ?? range.max) ?? ""),
    sparklinePoints: String(parseMetricNumericValue(sparkline.points ?? sparkline.samples) ?? ""),
  };
}

function buildOptions(baseOptions: unknown, draft: DraftState, baseline: DraftState | null): JsonRecord {
  // The preview rebuilds this on every render, so it must not mutate the loaded
  // record's `options`; each level is copied before an edit.
  const options = { ...asRecord(baseOptions) };
  const display = { ...asRecord(options.display) };
  if (draft.threshold !== baseline?.threshold) display.status = statusFromThresholdValue(draft.threshold);
  if (draft.widgetType === "gauge" &&
      (baseline?.widgetType !== "gauge" || draft.gaugeMin !== baseline.gaugeMin || draft.gaugeMax !== baseline.gaugeMax)) {
    const min = parseMetricNumericValue(draft.gaugeMin);
    const max = parseMetricNumericValue(draft.gaugeMax);
    const range = { ...asRecord(display.range) };
    if (min !== null) range.min = min;
    else delete range.min;
    if (max !== null) range.max = max;
    else delete range.max;
    delete display.min;
    delete display.max;
    if (Object.keys(range).length) display.range = range;
    else delete display.range;
  }
  if (draft.widgetType === "sparkline" &&
      (baseline?.widgetType !== "sparkline" || draft.sparklinePoints !== baseline.sparklinePoints)) {
    const sparkline = { ...asRecord(display.sparkline) };
    const points = parseMetricNumericValue(draft.sparklinePoints);
    delete sparkline.samples;
    if (points !== null) sparkline.points = points;
    else delete sparkline.points;
    if (Object.keys(sparkline).length) display.sparkline = sparkline;
    else delete display.sparkline;
  }
  if (Object.keys(display).length > 0) options.display = display;
  else delete options.display;
  return options;
}

const METRIC_QUERIES_BASE = OBSERVABILITY_ENTITY_ROUTES.metricQueries.base;
const METRIC_QUERIES_VIEW = OBSERVABILITY_ENTITY_ROUTES.metricQueries.view;

const MetricQueryForm = ({ item }: { item: MetricQueryItem | null }) => {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const navigate = useNavigate();
  const qc = useQueryClient();
  const requiredAction = item ? "UPDATE" : "CREATE";
  const canReadMonitoring = can("READ", "MONITORING", "entry");
  const canReadTargets = can("READ", "CONNECTION_TARGET");
  const [baseline] = useState<DraftState>(() => (item ? draftFromItem(item) : EMPTY_DRAFT));
  const [draft, setDraft] = useState<DraftState>(baseline);
  const [testSourceId, setTestSourceId] = useState("");
  const [testTargetId, setTestTargetId] = useState("");
  const displayOptions = buildOptions(item?.options, draft, item ? baseline : null);

  const back = () => {
    if (mutation.isPending) return;
    void navigate(item ? observabilityRecordHref(METRIC_QUERIES_BASE, item.id) : observabilityListHref(METRIC_QUERIES_VIEW));
  };

  const set = <K extends keyof DraftState>(key: K, value: DraftState[K]) =>
    { if (!mutation.isPending) setDraft((prev) => ({ ...prev, [key]: value })); };

  const effectiveSlug = draft.slugTouched ? draft.slug : slugify(draft.name);
  const compatibleQueryTypes = queryTypesForSourceType(draft.sourceType);
  const queryTypeCompatible = isMetricQueryTypeCompatible(draft.sourceType, draft.queryType);

  const queryTypeLabel = (type: string) =>
    t(`observability.metric.queryTypes.${type}`, {
      defaultValue:
        type === "promql"
          ? "PromQL (Prometheus / VictoriaMetrics)"
          : type === "zabbix_item_key"
            ? "Zabbix item key"
            : type === "zabbix_item_name"
              ? "Zabbix item name"
              : type === "zabbix_itemid"
                ? "Zabbix item ID"
                : type,
    });

  const handleSourceTypeChange = (nextSourceType: string) => {
    if (mutation.isPending) return;
    if (!isMonitoringSourceType(nextSourceType)) return;
    setTestSourceId("");
    setDraft((prev) => {
      const next: DraftState = { ...prev, sourceType: nextSourceType };
      if (isMetricQueryTypeCompatible(prev.sourceType, prev.queryType)) {
        if (isZabbixSourceType(prev.sourceType)) {
          next.lastZabbixQueryType = prev.queryType;
        } else {
          next.lastPromqlQueryType = prev.queryType;
        }
      }
      if (!isMetricQueryTypeCompatible(nextSourceType, prev.queryType)) {
        const remembered = isZabbixSourceType(nextSourceType)
          ? next.lastZabbixQueryType
          : next.lastPromqlQueryType;
        next.queryType = isMetricQueryTypeCompatible(nextSourceType, remembered)
          ? remembered
          : defaultQueryTypeForSourceType(nextSourceType);
      }
      return next;
    });
  };

  const handleQueryTypeChange = (nextQueryType: string) => {
    if (mutation.isPending) return;
    setDraft((prev) => ({
      ...prev,
      queryType: nextQueryType,
      lastPromqlQueryType: isZabbixSourceType(prev.sourceType)
        ? prev.lastPromqlQueryType
        : nextQueryType,
      lastZabbixQueryType: isZabbixSourceType(prev.sourceType)
        ? nextQueryType
        : prev.lastZabbixQueryType,
    }));
  };

  const mutation = useApiMutation({
    mutationFn: (body: MetricQueryRequest) => {
      // Re-check at submit: the right can be revoked while the editor is open.
      if (!can(requiredAction, "MONITORING", "entry")) throw new Error("Permission removed");
      return item ? updateMetricQuery(item.id, body) : createMetricQuery(body);
    },
    onSuccess: (saved) => {
      qc.setQueryData<MetricQueryListResponse>(METRIC_QUERIES_KEY, (current) => {
        const rows = current?.items ?? [];
        const known = rows.some((row) => row.id === saved.id);
        const items = known ? replaceById(rows, saved) : [...rows, saved];
        return { items, total: known ? (current?.total ?? rows.length) : (current?.total ?? rows.length) + 1 };
      });
      void qc.invalidateQueries({ queryKey: METRIC_QUERIES_KEY });
      invalidateInspectorMetricCaches(qc);
      notify(
        "success",
        item
          ? t("observability.metric.updated", { defaultValue: "Metric updated" })
          : t("observability.metric.created", { defaultValue: "Metric created" }),
      );
    },
    onError: (err: ApiError) => notify("error", err.message),
  });

  const submit = () => {
    if (!canSubmit) return;
    mutation.mutate({
      name: draft.name.trim(),
      slug: effectiveSlug,
      label: draft.label.trim() || null,
      category: draft.category.trim() || null,
      query: draft.query.trim(),
      unit: draft.unit.trim() || null,
      description: draft.description.trim() || null,
      sort_order: Number.parseInt(draft.sortOrder, 10) || 0,
      default_show_in_inspector: draft.defaultShowInInspector,
      default_show_in_list: draft.default_show_in_list,
      enabled: draft.enabled,
      source_type: draft.sourceType,
      query_type: draft.queryType,
      value_type: draft.valueType,
      widget_type: draft.widgetType,
      options: displayOptions,
    }, { onSuccess: (saved) => { void navigate(observabilityRecordHref(METRIC_QUERIES_BASE, saved.id)); } });
  };

  // A backend-accepted record can already hold display settings this form
  // cannot produce (for example `sparkline.points` above the renderer's clamp).
  // Validate changed settings without blocking unrelated edits to an existing record.
  const gaugeEdited = draft.widgetType === "gauge" &&
    (baseline.widgetType !== "gauge"
      || draft.gaugeMin !== baseline.gaugeMin
      || draft.gaugeMax !== baseline.gaugeMax);
  const sparklineEdited = draft.widgetType === "sparkline" &&
    (baseline.widgetType !== "sparkline" || draft.sparklinePoints !== baseline.sparklinePoints);
  const thresholdValidationError = validateThresholdValue(draft.threshold, t);
  const min = parseMetricNumericValue(draft.gaugeMin);
  const max = parseMetricNumericValue(draft.gaugeMax);
  const percent = draft.valueType === "percent" || draft.unit.trim() === "%";
  const effectiveMax = max ?? (percent ? 100 : null);
  const baselinePercent = baseline.valueType === "percent" || baseline.unit.trim() === "%";
  const implicitMaxChanged = max === null && percent !== baselinePercent;
  // Changing type or unit must not silently remove the gauge's implicit 100.
  const losesImplicitMax = implicitMaxChanged && !percent && baseline.widgetType === "gauge" &&
    !baseline.gaugeMax && (parseMetricNumericValue(baseline.gaugeMin) ?? 0) < 100;
  const invalidGauge = draft.widgetType === "gauge" && (gaugeEdited || implicitMaxChanged) &&
    (Boolean(draft.gaugeMin.trim() && min === null) || Boolean(draft.gaugeMax.trim() && max === null)
      || (min !== null && effectiveMax === null) || (effectiveMax !== null && effectiveMax <= (min ?? 0))
      || losesImplicitMax);
  const points = parseMetricNumericValue(draft.sparklinePoints);
  const invalidPoints = sparklineEdited && Boolean(draft.sparklinePoints.trim()) &&
    (points === null || !Number.isInteger(points) || points < 2 || points > 60);
  const canSubmit =
    !!draft.name.trim() &&
    !!effectiveSlug &&
    !!draft.query.trim() &&
    queryTypeCompatible &&
    !thresholdValidationError &&
    !invalidGauge &&
    !invalidPoints &&
    !mutation.isPending;

  // ── Live PromQL/Zabbix test ───────────────
  //
  // The backend test endpoint needs a `query_url`. We default to the first
  // query source compatible with the chosen source family (global is fine —
  // the host-scoped picker is what `target_id` provides). Operators with no
  // configured query source see a disabled Test button with a hint.
  // The live test resolves a stored source, which is a monitoring-config read.
  // Without that entry read no request is made and the hint below explains why.
  const querySourcesQuery = useQuery({
    queryKey: ["observability", "metric-query-test", "query-sources"],
    queryFn: () => listQuerySources(),
    staleTime: 30_000,
    enabled: canReadMonitoring,
  });
  const compatibleTestSources = useMemo(() => {
    return (querySourcesQuery.data?.items ?? []).filter(
      (source) => source.source_type === draft.sourceType && source.enabled,
    );
  }, [querySourcesQuery.data, draft.sourceType]);
  const selectedQuerySource = testSourceId
    ? compatibleTestSources.find((source) => source.id === testSourceId) ?? null
    : compatibleTestSources[0] ?? null;

  // Target options stay on the CONNECTION_TARGET read authority; a monitoring
  // config grant never substitutes for it.
  const targetSearch = useQuery({
    queryKey: ["observability", "metric-query-test", "target-search"],
    queryFn: () => searchConnectionTargets("", TEST_TARGET_SEARCH_LIMIT),
    staleTime: 30_000,
    enabled: canReadTargets,
  });
  const targetOptions = targetSearch.data ?? [];

  const isZabbix = isZabbixSourceType(draft.sourceType);
  const effectiveTargetId = testTargetId || targetOptions[0]?.id || "";
  const canTestTarget = !isZabbix || Boolean(effectiveTargetId);
  const selectedTarget = targetOptions.find((o) => o.id === effectiveTargetId) ?? null;

  const testRequest: MetricQueryTestRequest = {
    query: draft.query.trim(),
    query_url: selectedQuerySource?.query_url ?? "",
    query_source_id: selectedQuerySource?.id ?? null,
    source_type: draft.sourceType,
    query_type: draft.queryType || undefined,
    value_type: draft.valueType || undefined,
    target_id: effectiveTargetId || null,
  };
  const testIdentity = JSON.stringify(testRequest);
  const [preview, setPreview] = useState<{
    identity: string;
    result?: MetricQueryTestResponse;
    error?: string;
  } | null>(null);
  const testResult = preview?.identity === testIdentity ? preview.result : null;
  const testError = preview?.identity === testIdentity ? preview.error : null;
  const testMutation = useApiMutation({
    mutationFn: testMetricQuery,
    onMutate: () => setPreview(null),
    onSuccess: (response, request) => setPreview({ identity: JSON.stringify(request), result: response }),
    onError: (err: ApiError, request) => setPreview({ identity: JSON.stringify(request), error: err.message }),
  });

  const handleRunTest = () => {
    if (!selectedQuerySource) return;
    if (!canTestTarget) return;
    if (mutation.isPending || testMutation.isPending) return;
    testMutation.mutate(testRequest);
  };
  const canTest =
    !!draft.query.trim() &&
    !!selectedQuerySource &&
    canTestTarget &&
    !testMutation.isPending &&
    !mutation.isPending &&
    queryTypeCompatible;

  const renderTestResult = () => {
    let valueNode: ReactNode = null;
    const rawError = testError || testResult?.error;
    if (rawError) {
      const formatted = formatMetricTestError(rawError, t);
      valueNode = (
        <div className="grid gap-0.5 text-status-negative">
          <p className="font-medium">{formatted.message}</p>
          {formatted.hint && (
            <p className="text-xs text-muted-foreground">{formatted.hint}</p>
          )}
        </div>
      );
    } else if (testResult?.value !== undefined && testResult.value !== null) {
      valueNode = (
        <Collapsible>
          <CollapsibleTrigger asChild>
            <Button type="button" variant="ghost" size="sm" className="h-7 px-2 text-xs">
              {t("observability.metric.technicalResponse")}
            </Button>
          </CollapsibleTrigger>
          <CollapsibleContent>
            <pre className="max-h-40 overflow-auto whitespace-pre-wrap break-all rounded bg-muted p-1.5 font-mono text-xs">
              {JSON.stringify(testResult.value, null, 2)}
            </pre>
          </CollapsibleContent>
        </Collapsible>
      );
    } else if (testResult) {
      valueNode = <p className="text-muted-foreground">{t("observability.metric.testErrors.noData")}</p>;
    }
    return (
      <output
        aria-live="polite"
        className="grid gap-1.5 rounded-md border border-border bg-background p-2 text-xs"
      >
        <div className="flex flex-wrap items-center justify-between gap-1">
          <span className="font-medium text-muted-foreground">
            {t("observability.metric.testResult", { defaultValue: "Test result" })}
          </span>
          <div className="flex flex-wrap items-center gap-1.5 text-xs text-muted-foreground">
            {selectedQuerySource ? (
              <span className="rounded bg-muted px-1.5 py-0.5">
                {t("observability.metric.testSourceLabel", {
                  name: selectedQuerySource.name,
                  type: selectedQuerySource.source_type,
                  defaultValue: `Source: ${selectedQuerySource.name} (${selectedQuerySource.source_type})`,
                })}
              </span>
            ) : null}
            {selectedTarget ? (
              <span className="rounded bg-muted px-1.5 py-0.5">
                {t("observability.metric.testTargetLabel", {
                  name: selectedTarget.name,
                  defaultValue: `Target: ${selectedTarget.name}`,
                })}
              </span>
            ) : null}
            <span className="rounded bg-muted px-1.5 py-0.5 font-mono">
              {draft.queryType}
            </span>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              disabled={mutation.isPending}
              onClick={() => setPreview(null)}
              className="h-7 px-2 text-xs"
            >
              {t("observability.metric.clearTestResult")}
            </Button>
          </div>
        </div>
        {valueNode}
        {testResult?.executed_query && (
          <details className="min-w-0">
            <summary className="cursor-pointer font-medium">{t("observability.metric.testDetails")}</summary>
            <pre className="mt-1 max-h-24 overflow-auto whitespace-pre-wrap break-all rounded bg-muted p-2 font-mono text-xs">{testResult.executed_query}</pre>
          </details>
        )}
        {testResult && !testResult.source_resolved ? (
          <p className="text-muted-foreground">
            {t("observability.metric.testNoResolvedSource", {
              defaultValue: "No source resolved.",
            })}
          </p>
        ) : null}
      </output>
    );
  };

  const renderEditor = () => (
    <EntityEditorPage scope="routed"
      dirtyMessage={t("editor.unsavedChanges")}
      dirty={JSON.stringify(draft) !== JSON.stringify(baseline)}
      title={item ? t("observability.metric.editTitle") : t("observability.metric.createTitle")}
      onBack={back}
      backLabel={t("back")}
      onCancel={back}
      cancelLabel={t("cancel")}
      onSave={submit}
      saveLabel={item ? t("save") : t("create")}
      saving={mutation.isPending}
      saveDisabled={!canSubmit}
      description={t("observability.metric.dialogDescription", {
        defaultValue: "A single query and how to render its value in inspectors.",
      })}
      >
        <fieldset disabled={mutation.isPending} className="grid min-w-0 gap-4">
          <FormGrid className="gap-4 sm:grid-cols-2">
            <FormField htmlFor="metric-query-name" label={t("observability.metric.name", { defaultValue: "Name" })} required>
              <Input id="metric-query-name" className="text-sm" value={draft.name} onChange={(e) => set("name", e.target.value)} />
            </FormField>
            <FormField htmlFor="metric-query-slug" label={t("observability.metric.slug", { defaultValue: "Slug" })} required>
              <Input
                className="text-sm font-mono"
                value={effectiveSlug}
                id="metric-query-slug"
                onChange={(e) => {
                  set("slug", e.target.value);
                  set("slugTouched", true);
                }}
              />
            </FormField>
          </FormGrid>

          <FormGrid className="gap-4 sm:grid-cols-2">
            <FormField htmlFor="metric-query-label" label={t("observability.metric.label", { defaultValue: "Label" })}>
              <Input id="metric-query-label" className="text-sm" value={draft.label} onChange={(e) => set("label", e.target.value)} />
            </FormField>
            <FormField htmlFor="metric-query-category" label={t("observability.metric.category")} help={t("observability.metric.categoryHint")}>
              <FormFieldControl><Input id="metric-query-category" value={draft.category} onChange={(e) => set("category", e.target.value)} /></FormFieldControl>
            </FormField>
          </FormGrid>

          <FormField htmlFor="metric-query-description" label={t("observability.metric.description")}>
            <Input id="metric-query-description" value={draft.description} onChange={(e) => set("description", e.target.value)} />
          </FormField>

          <FormSection
            title={t("observability.metric.sourceAndQuery", { defaultValue: "Source and query" })}
            description={t("observability.metric.sourceAndQueryHint", {
                  defaultValue:
                    "Choose where this metric is read from. VictoriaMetrics uses the same PromQL query type as Prometheus.",
                })}
            contentClassName="grid gap-4"
          >
            <div className="grid items-start gap-4 sm:grid-cols-2">
            <MonitoringSourceFamilyField
              value={draft.sourceType}
              disabled={mutation.isPending}
              onValueChange={handleSourceTypeChange}
            />
            <FormSelect
              disabled={mutation.isPending}
              label={t("observability.metric.queryType", { defaultValue: "Query type" })}
              value={draft.queryType}
              onValueChange={handleQueryTypeChange}
              error={
                !queryTypeCompatible
                  ? t("observability.metric.incompatibleQueryType", {
                      defaultValue:
                        "This saved query type does not work with the selected source family. Pick a compatible query type before saving.",
                    })
                  : undefined
              }
              options={[
                ...(!queryTypeCompatible
                  ? [{
                      value: draft.queryType,
                      label: t("observability.metric.unsupportedQueryType", {
                        type: draft.queryType,
                        defaultValue: `Unsupported: ${draft.queryType}`,
                      }),
                    }]
                  : []),
                ...compatibleQueryTypes.map((type) => ({
                  value: type,
                  label: queryTypeLabel(type),
                })),
              ]}
            />
            </div>

            <FormField
              required
              htmlFor="metric-query-expression"
              label={
                isZabbixSourceType(draft.sourceType)
                  ? t("observability.metric.zabbixQuery", { defaultValue: "Item selector" })
                  : t("observability.metric.promqlQuery", { defaultValue: "PromQL query" })
              }
              help={
                isZabbixSourceType(draft.sourceType)
                  ? draft.queryType === "zabbix_item_name"
                    ? t("observability.metric.zabbixItemNameHint", {
                        defaultValue:
                          "Enter a unique Zabbix item name. The name search must match exactly one item.",
                      })
                    : draft.queryType === "zabbix_itemid"
                      ? t("observability.metric.zabbixItemIdHint", {
                          defaultValue:
                            "Enter a decimal Zabbix item ID. Item IDs are restricted to the resolved target host.",
                        })
                      : t("observability.metric.zabbixQueryHint", {
                          defaultValue:
                            "Use an item key, item name, or item ID according to the selected query type.",
                        })
                  : t("observability.metric.promqlQueryHint", {
                      defaultValue:
                        "Use $host as the connection target placeholder. Prometheus and VictoriaMetrics both use PromQL here.",
                    })
              }
            >
              <div className="grid gap-2">
                <FormFieldControl><textarea
                  id="metric-query-expression"
                  className="control-surface min-h-[72px] rounded-md px-2 py-1.5 font-mono text-xs"
                  value={draft.query}
                  onChange={(e) => set("query", e.target.value)}
                  placeholder={
                    isZabbixSourceType(draft.sourceType)
                      ? draft.queryType === "zabbix_item_name"
                        ? "CPU utilization"
                        : draft.queryType === "zabbix_itemid"
                          ? "10084"
                          : "system.cpu.load[percpu,avg1]"
                      : 'up{piping_host_name="$host",job="node"}'
                  }
                  spellCheck={false}
                /></FormFieldControl>
                <FormGrid className="min-w-0 gap-2 sm:grid-cols-2">
                  <FormSelect
                    disabled={mutation.isPending}
                    label={t("observability.metric.testSource", { defaultValue: "Test source" })}
                    value={selectedQuerySource?.id ?? "none"}
                    onValueChange={setTestSourceId}
                    className="min-w-0"
                    options={[
                      ...(!compatibleTestSources.length ? [{
                        value: "none",
                        label: t("observability.metric.noTestSource"),
                        disabled: true,
                      }] : []),
                      ...compatibleTestSources.map((source) => ({ value: source.id, label: source.name })),
                    ]}
                  />
                  <FormSelect
                    disabled={mutation.isPending}
                    label={t("observability.metric.testTarget", { defaultValue: "Test target" })}
                    value={effectiveTargetId || "none"}
                    onValueChange={setTestTargetId}
                    className="min-w-0"
                    contentClassName="max-w-[--radix-select-trigger-width]"
                    options={[
                      ...(!targetOptions.length ? [{
                        value: "none",
                        label: t("observability.metric.noTestTarget"),
                        disabled: true,
                      }] : []),
                      ...targetOptions.map((option) => ({
                        value: option.id,
                        label: option.name,
                      })),
                    ]}
                  />
                  <div className="flex min-w-0 flex-col gap-2 sm:col-span-2">
                  {isZabbixSourceType(draft.sourceType) ? (
                    <ZabbixMetricItemPicker
                      source={selectedQuerySource}
                      targetId={effectiveTargetId}
                      selectedKey={draft.queryType === "zabbix_item_key" ? draft.query : ""}
                      disabled={mutation.isPending}
                      onSelect={(item) => setDraft((current) => {
                        const textItem = ["1", "2", "4"].includes(item.value_type);
                        return {
                          ...current,
                          name: current.name || item.name,
                          query: item.key,
                          queryType: "zabbix_item_key",
                          lastZabbixQueryType: "zabbix_item_key",
                          unit: item.units,
                          valueType: item.value_type === "2" ? "log" : textItem ? "text"
                            : item.units === "%" ? "percent" : item.units === "B" ? "bytes" : "number",
                          widgetType: item.value_type === "2" ? "log"
                            : textItem || current.widgetType === "log" ? "stat" : current.widgetType,
                          threshold: current.query === item.key ? current.threshold : { ...THRESHOLD_EDITOR_DEFAULTS },
                        };
                      })}
                    />
                  ) : null}
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    className="h-8 self-end text-sm"
                    onClick={handleRunTest}
                    disabled={!canTest}
                  >
                    {testMutation.isPending ? (
                      <Loader2 className="mr-1 h-3 w-3 animate-spin" />
                    ) : null}
                    {t("observability.metric.testButton", { defaultValue: "Test" })}
                  </Button>
                  </div>
                </FormGrid>
                 {!canTestTarget && (
                  <p className="text-xs text-status-warning">
                    {targetOptions.length === 0
                      ? t("observability.metric.testNoTargetsAvailable", {
                          defaultValue: "Testing Zabbix metrics requires at least one connection target.",
                        })
                      : t("observability.metric.testTargetRequiredForZabbix", {
                          defaultValue: "Select a connection target to test Zabbix queries.",
                        })}
                  </p>
                )}
                {!canReadMonitoring ? <p className="text-xs text-muted-foreground">{t("accessDenied.title")}</p> : !selectedQuerySource && <p className="text-xs text-muted-foreground">{t("observability.metric.testNoSourceForType", {
                  type: t(`observability.source.families.${draft.sourceType}.label`, { defaultValue: draft.sourceType }),
                  defaultValue: "Configure a {{type}} query source before running a live test.",
                })}</p>}
                {(testResult || testError) && renderTestResult()}
              </div>
            </FormField>
          </FormSection>

          <FormSection
            title={t("observability.metric.displayTitle")}
            description={t("observability.metric.displayHint")}
            contentClassName="grid items-start gap-4 @3xl:grid-cols-[minmax(0,1fr)_minmax(16rem,0.8fr)]"
          >
            <div className="grid min-w-0 gap-4">
              <div className="grid items-start gap-4 sm:grid-cols-2">
                <FormSelect
                  disabled={mutation.isPending}
                  label={t("observability.metric.valueType")}
                  value={draft.valueType}
                  onValueChange={(v) => set("valueType", v)}
                  help={t("observability.metric.valueTypeHint")}
                  options={VALUE_TYPES.map((type) => ({ value: type, label: t(`observability.metric.valueTypes.${type}`) }))}
                />
                <FormSelect
                  disabled={mutation.isPending}
                  label={t("observability.metric.widgetType")}
                  value={draft.widgetType}
                  onValueChange={(v) => set("widgetType", v)}
                  help={t(`observability.metric.widgetHints.${draft.widgetType}`, { defaultValue: "" })}
                  options={WIDGET_TYPES.map((type) => ({ value: type, label: t(`observability.metric.widgetTypes.${type}`) }))}
                />
              </div>
              <FormField htmlFor="metric-query-unit" label={t("observability.metric.unit")} help={t("observability.metric.unitHint")}>
                <FormFieldControl><Input id="metric-query-unit" value={draft.unit} onChange={(e) => set("unit", e.target.value)} /></FormFieldControl>
                <div className="flex flex-wrap gap-1">
                  {UNIT_PRESETS.map((unit) => (
                    <Button key={unit} type="button" aria-pressed={draft.unit === unit}
                      variant={draft.unit === unit ? "secondary" : "outline"} size="sm"
                      className="h-8 px-2 font-mono text-sm" onClick={() => set("unit", unit)}>{unit}</Button>
                  ))}
                </div>
              </FormField>
              {draft.widgetType === "gauge" && (
                <div className="grid min-w-0 gap-3">
                  <div className="grid items-start gap-3 sm:grid-cols-2">
                    <FormField htmlFor="metric-gauge-min" label={t("observability.metric.gaugeMin")}>
                      <Input id="metric-gauge-min" type="number" step="any" placeholder="0" value={draft.gaugeMin} onChange={(event) => set("gaugeMin", event.target.value)} />
                    </FormField>
                    <FormField htmlFor="metric-gauge-max" label={t("observability.metric.gaugeMax")} error={invalidGauge ? t("observability.metric.invalidGauge") : undefined}>
                      <FormFieldControl><Input id="metric-gauge-max" type="number" step="any" placeholder={percent ? "100" : undefined} value={draft.gaugeMax} onChange={(event) => set("gaugeMax", event.target.value)} /></FormFieldControl>
                    </FormField>
                  </div>
                  <p className="text-xs text-muted-foreground">{t("observability.metric.gaugeRangeHint")}</p>
                </div>
              )}
              {draft.widgetType === "sparkline" && (
                <FormField htmlFor="metric-sparkline-points" label={t("observability.metric.sparklinePoints")}
                  help={t("observability.metric.sparklinePointsHint")} error={invalidPoints ? t("observability.metric.invalidPoints") : undefined}>
                  <FormFieldControl><Input id="metric-sparkline-points" type="number" min={2} max={60} step={1}
                    placeholder="24" value={draft.sparklinePoints} onChange={(event) => set("sparklinePoints", event.target.value)} /></FormFieldControl>
                </FormField>
              )}
              <div className="grid gap-2 border-t border-border pt-3">
                <h3 className="text-sm font-semibold">{t("observability.metric.statusAndThresholdsTitle")}</h3>
                <ThresholdEditor disabled={mutation.isPending} value={draft.threshold} onChange={(next) => set("threshold", next)} bare />
              </div>
            </div>
            <MetricDisplayPreview metric={{
              name: draft.name.trim() || t("observability.metric.unnamed"),
              label: draft.label.trim() || null,
              query: draft.query,
              description: draft.description.trim() || null,
              unit: draft.unit.trim() || null,
              value_type: draft.valueType,
              widget_type: draft.widgetType,
              options: displayOptions,
              list_render: "auto",
              show_in_list: draft.default_show_in_list,
            }} result={testResult?.source_resolved && !testResult.error ? testResult : undefined} />
          </FormSection>

          <div className="grid gap-4 sm:grid-cols-3">
            <label className="flex items-center justify-between rounded-md border border-border px-3 py-2">
              <span className="text-sm font-medium">
                {t("observability.metric.showByDefault", { defaultValue: "Show in inspector" })}
              </span>
              <Switch
                checked={draft.defaultShowInInspector}
                onCheckedChange={(v) => set("defaultShowInInspector", v)}
              />
            </label>
            <label className="flex items-center justify-between rounded-md border border-border px-3 py-2">
              <span className="text-sm font-medium">
                {t("observability.metric.showInList", { defaultValue: "Show in list" })}
              </span>
              <Switch
                checked={draft.default_show_in_list}
                onCheckedChange={(v) => set("default_show_in_list", v)}
              />
            </label>
            <label className="flex items-center justify-between rounded-md border border-border px-3 py-2">
              <span className="text-sm font-medium">
                {t("observability.metric.enabled", { defaultValue: "Enabled" })}
              </span>
              <Switch checked={draft.enabled} onCheckedChange={(v) => set("enabled", v)} />
            </label>
          </div>
        </fieldset>

    </EntityEditorPage>
  );

  return renderEditor();
};

/**
 * Routed create/edit page for a metric query: `/observability/metrics/new` and
 * `/observability/metrics/:id/edit`.
 */
const MetricQueryEditor = () => {
  const { id } = useParams();
  const { t } = useTranslation();
  const navigate = useNavigate();
  // Create needs no collection read: the form starts empty and only the submit
  // route decides availability. Edit still resolves its record through the
  // actual backend list read.
  const query = useQuery({
    queryKey: METRIC_QUERIES_KEY,
    queryFn: () => listMetricQueries(),
    enabled: !!id,
  });
  const item = query.data?.items.find(candidate => candidate.id === id) ?? null;
  if (id && (query.isPending || query.isError || !item)) {
    const denied = query.isError && query.error instanceof ApiError && query.error.status === 403;
    return <EntityEditorPage scope="routed"
      title={t(id ? "observability.metric.editTitle" : "observability.metric.createTitle")}
      onBack={() => { void navigate(observabilityListHref(METRIC_QUERIES_VIEW)); }}
      backLabel={t("back")} cancelLabel={t("cancel")}>
      <PageState kind={query.isPending ? "loading" : query.isError ? "error" : "empty"}
        title={denied ? t("accessDenied.title") : t(query.isPending ? "loading" : query.isError ? "observability.entityLoadFailed" : "observability.entityNotFound")}
        description={denied ? t("accessDenied.body") : undefined}
        action={query.isError && !denied ? <Button variant="outline" onClick={() => { void query.refetch(); }}>{t("retry")}</Button> : undefined} />
    </EntityEditorPage>;
  }

  return (
    <RequireCapability check={(p) => p.can(id ? "UPDATE" : "CREATE", "MONITORING", "entry")}>
      <MetricQueryForm key={id ?? "new"} item={item} />
    </RequireCapability>
  );
};

export default MetricQueryEditor;
