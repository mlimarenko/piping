import { API_BASE_URL, apiClient, unwrap } from "@/shared/api/client";
import { collectAllPages } from "@/shared/api/pagination";
import type { components, paths } from "@/shared/api/schema.gen";
import type { CoverageState } from "./coverage";
import { metricKey } from "./metricHelpers";

export type MonitoringScrapeConfig = components["schemas"]["MonitoringScrapeConfig"];
export type MonitoringMetricDescriptor = components["schemas"]["MonitoringMetricDescriptor"];
export type ServiceDiscoveryTargetGroup = components["schemas"]["ServiceDiscoveryTargetGroup"];
export type ServiceDiscoveryHostPreview = components["schemas"]["ServiceDiscoveryHostPreview"];

export type ServiceDiscoveryPreviewResponse = components["schemas"]["ServiceDiscoveryPreviewResponse"];
export type ConnectionTargetObservabilityResponse =
  components["schemas"]["ConnectionTargetObservabilityResponse"];
export type LatestMetricItem = components["schemas"]["LatestMetricItem"];
export type LatestMetricsResponse = components["schemas"]["LatestMetricsResponse"];
export type HostMetricDescriptor = components["schemas"]["HostMetricDescriptor"];
export type MetricHistoryResponse = components["schemas"]["MetricHistoryResponse"];
export type MetricHistorySeries = components["schemas"]["MetricHistorySeries"];
export type HostLabelsResponse = components["schemas"]["HostLabelsResponse"];
export type HostLabelEntry = components["schemas"]["HostLabelEntry"];
export type HostLabelMetric = components["schemas"]["HostLabelMetric"];
export type HostMetricSelection = components["schemas"]["HostMetricSelection"];
export type HostMetricSelectionsResponse = components["schemas"]["HostMetricSelectionsResponse"];
export type HostAlert = components["schemas"]["HostAlert"];
export type MonitoringCoverageResponse = components["schemas"]["MonitoringCoverageResponse"];

const LATEST_METRIC_QUERY_BATCH_SIZE = 12;

type ServiceDiscoveryQueryParams = NonNullable<
  paths["/api/v1/monitoring/sd/preview"]["get"]["parameters"]["query"]
>;

export type ServiceDiscoveryParams = Pick<
  ServiceDiscoveryQueryParams,
  | "kind"
  | "group_by"
  | "search"
  | "port"
  | "job"
  | "with_port"
  | "limit"
  | "offset"
  | "site_id"
  | "role_id"
  | "status"
>;

function appendParam(params: URLSearchParams, key: string, value: unknown): void {
  if (value === undefined || value === null || value === "") return;
  if (typeof value === "string") {
    params.set(key, value);
    return;
  }
  if (typeof value === "number" || typeof value === "boolean" || typeof value === "bigint") {
    params.set(key, value.toString());
    return;
  }
  params.set(key, JSON.stringify(value));
}

/** Filter params accepted by the collector endpoint; it is never paginated. */
export type ServiceDiscoveryCollectorParams = Omit<ServiceDiscoveryParams, "limit" | "offset">;

function discoveryQuery(params?: ServiceDiscoveryCollectorParams): string {
  const search = new URLSearchParams();
  appendParam(search, "kind", params?.kind);
  appendParam(search, "group_by", params?.group_by);
  appendParam(search, "search", params?.search);
  appendParam(search, "port", params?.port);
  appendParam(search, "job", params?.job);
  appendParam(search, "with_port", params?.with_port);
  appendParam(search, "site_id", params?.site_id);
  appendParam(search, "role_id", params?.role_id);
  appendParam(search, "status", params?.status);
  const query = search.toString();
  return query ? `?${query}` : "";
}

function absoluteApiUrl(path: string): string {
  const apiPath = `${API_BASE_URL}${path}`;
  if (typeof window === "undefined") return apiPath;
  return new URL(apiPath, window.location.origin).toString();
}

export async function getServiceDiscoveryPreview(
  params?: ServiceDiscoveryParams,
): Promise<ServiceDiscoveryPreviewResponse> {
  const result = await apiClient.GET("/api/v1/monitoring/sd/preview", {
    params: { query: params },
  });
  return unwrap(result);
}

export async function getConnectionTargetObservability(
  targetId: string,
  params?: ServiceDiscoveryParams,
  signal?: AbortSignal,
): Promise<ConnectionTargetObservabilityResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/targets/{id}", {
      params: { path: { id: targetId }, query: params },
      signal,
    }),
  );
}

export async function getLatestMetrics(
  metrics: MonitoringMetricDescriptor[],
  targetId?: string,
  signal?: AbortSignal,
): Promise<LatestMetricsResponse> {
  const selection = [...new Map(metrics.filter((metric) => metric.query.trim())
    .map((metric) => [metricKey(metric), metric])).values()];
  if (selection.length <= LATEST_METRIC_QUERY_BATCH_SIZE) {
    return getLatestMetricsBatch(selection, targetId, signal);
  }

  const batches: MonitoringMetricDescriptor[][] = [];
  for (let index = 0; index < selection.length; index += LATEST_METRIC_QUERY_BATCH_SIZE) {
    batches.push(selection.slice(index, index + LATEST_METRIC_QUERY_BATCH_SIZE));
  }

  const responses = await Promise.all(
    batches.map((batch) => getLatestMetricsBatch(batch, targetId, signal)),
  );
  const firstResponse = responses[0];
  const firstSource = responses.find((response) => response.source)?.source;
  const firstMessage = responses.find((response) => response.message)?.message;

  return {
    configured: responses.some((response) => response.configured),
    items: responses.flatMap((response) => response.items ?? []),
    message: firstMessage ?? firstResponse?.message,
    source: firstSource ?? firstResponse?.source,
  };
}

async function getLatestMetricsBatch(
  metrics: MonitoringMetricDescriptor[],
  targetId?: string,
  signal?: AbortSignal,
): Promise<LatestMetricsResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/latest", {
      params: { query: {
        query: metrics.filter((metric) => !metric.metric_query_id).map((metric) => metric.query),
        metric_query_id: metrics.flatMap((metric) => metric.metric_query_id ? [metric.metric_query_id] : []),
        target_id: targetId || undefined,
      } },
      signal,
    }),
  );
}

export async function getMetricHistory(
  targetId: string,
  metric: MonitoringMetricDescriptor,
  start: number,
  end: number,
  step?: number,
): Promise<MetricHistoryResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/history", {
      params: { query: {
        target_id: targetId, query: metric.query, metric_query_id: metric.metric_query_id || undefined,
        start, end, step,
      } },
    }),
  );
}

export async function getHostLabels(hostIds: string[], signal?: AbortSignal): Promise<HostLabelsResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/host-labels", {
      params: { query: { host_id: hostIds.filter(Boolean) } },
      signal,
    }),
  );
}

/** Effective monitoring configuration per target; repeated `target_id` preserves caller order. */
export async function getHostMetricSelections(
  targetIds: string[],
  signal?: AbortSignal,
): Promise<HostMetricSelectionsResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/host-selections", {
      params: { query: { target_id: targetIds.filter(Boolean) } },
      signal,
    }),
  );
}

/**
 * Machine collector URL. It always returns the complete current snapshot, so it
 * never carries preview page metadata.
 */
export function serviceDiscoveryCollectorUrl(params?: ServiceDiscoveryCollectorParams): string {
  return absoluteApiUrl(`/api/v1/monitoring/sd${discoveryQuery(params)}`);
}

// ── Coverage and impact preview ──────────────────────────

export interface MonitoringCoverageParams {
  host_id?: string;
  role_id?: string;
  site_id?: string;
  kind?: string;
  status?: string;
  search?: string;
  /** Narrow the host page to one coverage state; applied before pagination. */
  state?: CoverageState;
  limit?: number;
  offset?: number;
}

/** Effective scrapes per host with the assignment that produced each target. */
export async function getMonitoringCoverage(
  params: MonitoringCoverageParams,
): Promise<MonitoringCoverageResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/coverage", {
      params: { query: params as never },
    }),
  );
}

// ── Shared scope vocabulary ──────────────────────────────
//
// The monitoring CRUD endpoints (exporter / query-source / metric-set
// assignments) all share one scope vocabulary. `global` carries no `scope_id`;
// every other layer resolves `scope_id` against an inventory entity.

export const MONITORING_SCOPE_TYPES = [
  "global",
  "site",
  "tenant",
  "role",
  "connection_target",
  "ip_address",
] as const;
export type MonitoringScopeType = (typeof MONITORING_SCOPE_TYPES)[number];

// ── Service Discovery: label settings ───────────────────

export type SdLabelGroups = components["schemas"]["SdLabelGroupsDto"] & {
  device_statuses: string[];
  site_statuses: string[];
};
export type SdLabelSettingsResponse = Omit<
  components["schemas"]["SdLabelSettingsResponse"],
  "groups"
> & { groups: SdLabelGroups };

function normalizeSdLabelSettings(
  response: components["schemas"]["SdLabelSettingsResponse"],
): SdLabelSettingsResponse {
  return {
    ...response,
    groups: {
      ...response.groups,
      device_statuses: response.groups.device_statuses ?? ["active"],
      site_statuses: response.groups.site_statuses ?? ["active"],
    },
  };
}

export async function getSdLabelSettings(): Promise<SdLabelSettingsResponse> {
  return normalizeSdLabelSettings(unwrap(await apiClient.GET("/api/v1/monitoring/sd/label-settings")));
}

export const SD_CUSTOM_FIELD_MAX_COUNT = 16;
export const SD_CUSTOM_FIELD_ALLOWED_TYPES = new Set([
  "text",
  "integer",
  "decimal",
  "boolean",
  "date",
  "datetime",
  "url",
  "select",
]);

export type SdCustomFieldCatalogItem = components["schemas"]["CustomFieldDefinitionResponse"];

export function isSdCustomFieldEligible(field: Pick<SdCustomFieldCatalogItem, "field_type" | "is_secret">): boolean {
  return !field.is_secret && SD_CUSTOM_FIELD_ALLOWED_TYPES.has(field.field_type);
}

export function normalizeSdCustomFieldLabel(name: string): string {
  const normalized = name
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "_")
    .replace(/^_+|_+$/g, "");
  return `piping_cf_${normalized}`;
}

export async function listSdCustomFieldCatalog(): Promise<SdCustomFieldCatalogItem[]> {
  const page = unwrap(
    await apiClient.GET("/api/v1/custom-fields", {
      params: { query: { limit: 200, offset: 0 } },
    }),
  );
  return page.items ?? [];
}

// ── Monitoring access profiles (PIP-257 / PIP-258) ───────

export type AccessProfileEntry = components["schemas"]["AccessProfileEntry"];
export type AccessProfileListResponse = components["schemas"]["AccessProfileListResponse"];
export type AccessProfilePayload = components["schemas"]["AccessProfilePayload"];
export type AccessProfilePreviewRequest = components["schemas"]["AccessProfilePreviewRequest"];
export type AccessProfilePreviewResponse = components["schemas"]["AccessProfilePreviewResponse"];

export async function listAccessProfiles(): Promise<AccessProfileEntry[]> {
  const response = unwrap(await apiClient.GET("/api/v1/monitoring/access-profiles"));
  return response.items ?? [];
}

export async function createAccessProfile(body: AccessProfilePayload): Promise<AccessProfileEntry> {
  return unwrap(await apiClient.POST("/api/v1/monitoring/access-profiles", { body }));
}

export async function updateAccessProfile(
  id: string,
  body: AccessProfilePayload,
): Promise<AccessProfileEntry> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/access-profiles/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteAccessProfile(id: string): Promise<void> {
  unwrap(
    await apiClient.DELETE("/api/v1/monitoring/access-profiles/{id}", {
      params: { path: { id } },
    }),
  );
}

export async function previewAccessProfile(
  body: AccessProfilePreviewRequest,
): Promise<AccessProfilePreviewResponse> {
  return unwrap(await apiClient.POST("/api/v1/monitoring/access-profiles/preview", { body }));
}

export async function updateSdLabelSettings(groups: SdLabelGroups): Promise<SdLabelSettingsResponse> {
  return normalizeSdLabelSettings(
    unwrap(await apiClient.PUT("/api/v1/monitoring/sd/label-settings", { body: { groups } })),
  );
}

// ── Service Discovery: exporter catalog / suggestions ────

export type ExporterCatalogItem = components["schemas"]["ExporterCatalogItem"];
export type ExporterCatalogListResponse = components["schemas"]["ExporterCatalogListResponse"];
export type ExporterPresetApplyRequest = components["schemas"]["ExporterPresetApplyRequest"];
export type ExporterPresetApplyResponse = components["schemas"]["ExporterPresetApplyResponse"];
export type ExporterPresetCatalogItem = components["schemas"]["ExporterPresetCatalogItem"];
export type ExporterPresetCatalogResponse =
  components["schemas"]["ExporterPresetCatalogResponse"];
export type MonitoringQuickStartRequest = components["schemas"]["MonitoringQuickStartRequest"];
export type MonitoringQuickStartResponse = components["schemas"]["MonitoringQuickStartResponse"];

export interface MonitoringListControls {
  sort?: string;
  order?: string;
  enabled?: string;
  limit?: number;
  offset?: number;
}

export interface ExporterCatalogFilter extends MonitoringListControls {
  exporter_type?: string;
  default_target_source?: string;
}

export async function listExporters(filter?: ExporterCatalogFilter): Promise<ExporterCatalogListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/exporters", {
      params: { query: filter as never },
    }),
  );
}

/**
 * Enumerate the built-in exporter presets the apply + quick-start endpoints
 * accept. Used by the wizard and the apply dialog so they only offer
 * exporters that actually have a preset (no broken-combo 404s).
 */
export async function listMonitoringPresets(): Promise<ExporterPresetCatalogResponse> {
  return unwrap(await apiClient.GET("/api/v1/monitoring/presets"));
}

/**
 * Apply a built-in exporter preset to a scope. The backend resolves the preset
 * from the exporter slug, ensures queries + set + assignment exist atomically,
 * and is idempotent on re-apply.
 */
export async function applyExporterPreset(
  slug: string,
  body: ExporterPresetApplyRequest,
): Promise<ExporterPresetApplyResponse> {
  return unwrap(
    await apiClient.POST("/api/v1/monitoring/exporters/{slug}/apply", {
      params: { path: { slug } },
      body,
    }),
  );
}

/**
 * Quick-start: create a query source, attach it to a scope, optionally apply a
 * built-in preset. Each step is idempotent on re-call.
 */
export async function monitoringQuickStart(
  body: MonitoringQuickStartRequest,
): Promise<MonitoringQuickStartResponse> {
  return unwrap(
    await apiClient.POST("/api/v1/monitoring/quick-start", { body }),
  );
}

export type MonitoringProfile = components["schemas"]["ProfileDetail"];
export type MonitoringProfileRequest = components["schemas"]["ProfileRequest"];
export type ProfileAssignment = components["schemas"]["ProfileAssignmentEntry"];
export type ProfileAssignmentRequest = components["schemas"]["ProfileAssignmentRequest"];
export type ProfilePreview = components["schemas"]["ProfilePreviewResponse"];

export async function listProfiles(filter?: MonitoringListControls) {
  return unwrap(await apiClient.GET("/api/v1/monitoring/profiles", { params: { query: filter as never } }));
}
export async function listAllProfiles(filter?: MonitoringListControls): Promise<MonitoringProfile[]> {
  return collectAllPages((limit, offset) => listProfiles({ ...filter, limit, offset }), 200);
}
export async function getProfile(id: string): Promise<MonitoringProfile> {
  return unwrap(await apiClient.GET("/api/v1/monitoring/profiles/{id}", { params: { path: { id } } }));
}
export async function createProfile(body: MonitoringProfileRequest) {
  return unwrap(await apiClient.POST("/api/v1/monitoring/profiles", { body }));
}
export async function updateProfile(id: string, body: MonitoringProfileRequest) {
  return unwrap(await apiClient.PUT("/api/v1/monitoring/profiles/{id}", { params: { path: { id } }, body }));
}
export async function deleteProfile(id: string) {
  await apiClient.DELETE("/api/v1/monitoring/profiles/{id}", { params: { path: { id } } });
}

export interface ScopeFilter extends MonitoringListControls {
  scope_type?: string;
  scope_id?: string;
}

export interface ProfileAssignmentFilter extends ScopeFilter {
  profile_id?: string;
}

export async function listProfileAssignments(
  filter?: ProfileAssignmentFilter,
) {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/profile-assignments", {
      params: { query: filter as never },
    }),
  );
}

/**
 * Page size for assignment reads that need the whole set.
 *
 * The endpoint honours `limit`/`offset` and defaults to a page, so a screen
 * that renders "every assignment" must page to completion instead of trusting
 * a single response to be complete.
 */
const PROFILE_ASSIGNMENT_PAGE_SIZE = 200;

/** Every exporter assignment matching the filter, paged to completion. */
export async function listAllProfileAssignments(
  filter?: ProfileAssignmentFilter,
): Promise<ProfileAssignment[]> {
  return collectAllPages(
    (limit, offset) => listProfileAssignments({ ...filter, limit, offset }),
    PROFILE_ASSIGNMENT_PAGE_SIZE,
  );
}

export async function createProfileAssignment(
  body: ProfileAssignmentRequest,
): Promise<ProfileAssignment> {
  return unwrap(
    await apiClient.POST("/api/v1/monitoring/profile-assignments", { body }),
  );
}

export async function updateProfileAssignment(
  id: string,
  body: ProfileAssignmentRequest,
): Promise<ProfileAssignment> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/profile-assignments/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteProfileAssignment(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/monitoring/profile-assignments/{id}", {
    params: { path: { id } },
  });
}

// ── Target rules: inventory-matched profile sets ─────────

export type TargetRule = components["schemas"]["TargetRuleResponse"];
export type TargetRuleListResponse = components["schemas"]["TargetRuleListResponse"];
export type TargetRuleDraftRequest = components["schemas"]["TargetRuleDraftRequest"];
export type TargetRuleWriteRequest = components["schemas"]["TargetRuleWriteRequest"];
export type TargetRulePreview = components["schemas"]["TargetRulePreviewResponse"];

export interface TargetRuleListFilter {
  limit?: number;
  offset?: number;
}

export interface TargetRulePreviewParams {
  /** Restrict the evaluation to one visible host for a single-host explain. */
  host_id?: string;
  limit?: number;
  offset?: number;
}

/**
 * Page size for rule reads that need the whole set.
 *
 * The endpoint honours `limit`/`offset` and defaults to a page, so the lineage
 * join must page to completion instead of joining against one page.
 */
const TARGET_RULE_PAGE_SIZE = 200;

export async function listTargetRules(
  filter?: TargetRuleListFilter,
): Promise<TargetRuleListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/target-rules", {
      params: { query: filter },
    }),
  );
}

/** Every target rule, paged to completion. */
export async function listAllTargetRules(): Promise<TargetRule[]> {
  return collectAllPages(
    (limit, offset) => listTargetRules({ limit, offset }),
    TARGET_RULE_PAGE_SIZE,
  );
}

export async function getTargetRule(id: string): Promise<TargetRule> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/target-rules/{id}", {
      params: { path: { id } },
    }),
  );
}

export async function createTargetRule(body: TargetRuleWriteRequest): Promise<TargetRule> {
  return unwrap(await apiClient.POST("/api/v1/monitoring/target-rules", { body }));
}

export async function updateTargetRule(
  id: string,
  body: TargetRuleWriteRequest,
): Promise<TargetRule> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/target-rules/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteTargetRule(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/monitoring/target-rules/{id}", {
    params: { path: { id } },
  });
}

export async function previewTargetRule(
  body: TargetRuleDraftRequest,
  params?: TargetRulePreviewParams,
  signal?: AbortSignal,
): Promise<TargetRulePreview> {
  return unwrap(
    await apiClient.POST("/api/v1/monitoring/target-rules/preview", {
      params: { query: params },
      body,
      signal,
    }),
  );
}

// ── Coverage: impact of an unsaved assignment ────────────

export async function previewProfile(id: string, query: { scope_type: string; scope_id?: string | null; target?: string | null }): Promise<ProfilePreview> {
  const params = { scope_type: query.scope_type, scope_id: query.scope_id ?? undefined, target: query.target ?? "" };
  return unwrap(await apiClient.GET("/api/v1/monitoring/profiles/{id}/preview", {
    params: { path: { id }, query: params },
  }));
}

// ── Service Discovery: static (external) target groups ───
//
// A static target group is a hand-written list of `host`/`host:port` endpoints
// emitted to service discovery next to the inventory-derived targets. Nothing
// is resolved against the inventory and no host labels are added: the group,
// its exporter profile and the per-target labels are the whole label source.

export type StaticTargetGroupItem = components["schemas"]["StaticTargetGroupItem"];
export type StaticTargetGroupDetail = components["schemas"]["StaticTargetGroupDetail"];
export type StaticTargetGroupListResponse =
  components["schemas"]["StaticTargetGroupListResponse"];
export type StaticTargetGroupRequest = components["schemas"]["StaticTargetGroupRequest"];
export type StaticTargetGroupPreviewResponse =
  components["schemas"]["StaticTargetGroupPreviewResponse"];
export type StaticTargetItem = components["schemas"]["StaticTargetItem"];
export type StaticTargetRequest = components["schemas"]["StaticTargetRequest"];

export interface StaticTargetGroupFilter extends MonitoringListControls {
  exporter_id?: string;
}

export async function listStaticTargetGroups(
  filter?: StaticTargetGroupFilter,
): Promise<StaticTargetGroupListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/static-target-groups", {
      params: { query: filter as never },
    }),
  );
}

const STATIC_TARGET_GROUP_PAGE_SIZE = 200;

/** Every static target group matching the filter, paged to completion. */
export async function listAllStaticTargetGroups(
  filter?: StaticTargetGroupFilter,
): Promise<StaticTargetGroupItem[]> {
  return collectAllPages(
    (limit, offset) => listStaticTargetGroups({ ...filter, limit, offset }),
    STATIC_TARGET_GROUP_PAGE_SIZE,
  );
}

export async function getStaticTargetGroup(id: string): Promise<StaticTargetGroupDetail> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/static-target-groups/{id}", {
      params: { path: { id } },
    }),
  );
}

export async function createStaticTargetGroup(
  body: StaticTargetGroupRequest,
): Promise<StaticTargetGroupDetail> {
  return unwrap(
    await apiClient.POST("/api/v1/monitoring/static-target-groups", { body }),
  );
}

export async function updateStaticTargetGroup(
  id: string,
  body: StaticTargetGroupRequest,
): Promise<StaticTargetGroupDetail> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/static-target-groups/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteStaticTargetGroup(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/monitoring/static-target-groups/{id}", {
    params: { path: { id } },
  });
}

/** Validate a draft group and return the targets service discovery would emit. */
export async function previewStaticTargetGroup(
  body: StaticTargetGroupRequest,
): Promise<StaticTargetGroupPreviewResponse> {
  return unwrap(
    await apiClient.POST("/api/v1/monitoring/static-target-groups/preview", { body }),
  );
}
// ── Inspector: query sources (CRUD) ──────────────────────

export type QuerySourceItem = components["schemas"]["QuerySourceItem"];
export type QuerySourceListResponse = components["schemas"]["QuerySourceListResponse"];
export type QuerySourceRequest = components["schemas"]["QuerySourceRequest"];

export interface QuerySourceFilter extends MonitoringListControls {
  source_type?: string;
}

export async function listQuerySources(filter?: QuerySourceFilter): Promise<QuerySourceListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/query-sources", {
      params: { query: filter as never },
    }),
  );
}

export async function createQuerySource(body: QuerySourceRequest): Promise<QuerySourceItem> {
  return unwrap(await apiClient.POST("/api/v1/monitoring/query-sources", { body }));
}

export async function updateQuerySource(
  id: string,
  body: QuerySourceRequest,
): Promise<QuerySourceItem> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/query-sources/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteQuerySource(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/monitoring/query-sources/{id}", {
    params: { path: { id } },
  });
}

// ── Inspector: query source assignments (CRUD) ───────────

export type QuerySourceAssignmentItem = components["schemas"]["QuerySourceAssignmentItem"];
export type QuerySourceAssignmentListResponse =
  components["schemas"]["QuerySourceAssignmentListResponse"];
export type QuerySourceAssignmentRequest =
  components["schemas"]["QuerySourceAssignmentRequest"];

export async function listQuerySourceAssignments(
  filter?: ScopeFilter,
): Promise<QuerySourceAssignmentListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/query-source-assignments", {
      params: { query: filter as never },
    }),
  );
}

export async function createQuerySourceAssignment(
  body: QuerySourceAssignmentRequest,
): Promise<QuerySourceAssignmentItem> {
  return unwrap(
    await apiClient.POST("/api/v1/monitoring/query-source-assignments", { body }),
  );
}

export async function updateQuerySourceAssignment(
  id: string,
  body: QuerySourceAssignmentRequest,
): Promise<QuerySourceAssignmentItem> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/query-source-assignments/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteQuerySourceAssignment(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/monitoring/query-source-assignments/{id}", {
    params: { path: { id } },
  });
}

// ── Inspector: metric queries (CRUD) ─────────────────────

export type MetricQueryItem = components["schemas"]["MetricQueryItem"];
export type MetricQueryListResponse = components["schemas"]["MetricQueryListResponse"];
export type MetricQueryRequest = components["schemas"]["MetricQueryRequest"];

export interface MetricQueryFilter extends MonitoringListControls {
  exporter_id?: string;
  source_type?: string;
  query_type?: string;
  value_type?: string;
  widget_type?: string;
}

export async function listMetricQueries(
  filter?: MetricQueryFilter,
): Promise<MetricQueryListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/metric-queries", {
      params: { query: filter as never },
    }),
  );
}

export async function createMetricQuery(body: MetricQueryRequest): Promise<MetricQueryItem> {
  return unwrap(await apiClient.POST("/api/v1/monitoring/metric-queries", { body }));
}

export async function updateMetricQuery(
  id: string,
  body: MetricQueryRequest,
): Promise<MetricQueryItem> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/metric-queries/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteMetricQuery(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/monitoring/metric-queries/{id}", {
    params: { path: { id } },
  });
}

// ── Inspector: metric sets + items (CRUD) ────────────────

export type MetricSetDetail = components["schemas"]["MetricSetDetail"];
export type MetricSetListResponse = components["schemas"]["MetricSetListResponse"];
export type MetricSetRequest = components["schemas"]["MetricSetRequest"];
export type MetricSetItemEntry = components["schemas"]["MetricSetItemEntry"];
export type MetricSetItemRequest = components["schemas"]["MetricSetItemRequest"];

export async function listMetricSets(
  filter?: MonitoringListControls,
): Promise<MetricSetListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/metric-sets", {
      params: { query: filter as never },
    }),
  );
}

export async function createMetricSet(body: MetricSetRequest): Promise<MetricSetDetail> {
  return unwrap(await apiClient.POST("/api/v1/monitoring/metric-sets", { body }));
}

export async function updateMetricSet(
  id: string,
  body: MetricSetRequest,
): Promise<MetricSetDetail> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/metric-sets/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteMetricSet(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/monitoring/metric-sets/{id}", {
    params: { path: { id } },
  });
}

export async function createMetricSetItem(
  setId: string,
  body: MetricSetItemRequest,
): Promise<MetricSetItemEntry> {
  return unwrap(
    await apiClient.POST("/api/v1/monitoring/metric-sets/{id}/items", {
      params: { path: { id: setId } },
      body,
    }),
  );
}

export async function updateMetricSetItem(
  setId: string,
  itemId: string,
  body: MetricSetItemRequest,
): Promise<MetricSetItemEntry> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/metric-sets/{id}/items/{item_id}", {
      params: { path: { id: setId, item_id: itemId } },
      body,
    }),
  );
}

export async function deleteMetricSetItem(setId: string, itemId: string): Promise<void> {
  await apiClient.DELETE("/api/v1/monitoring/metric-sets/{id}/items/{item_id}", {
    params: { path: { id: setId, item_id: itemId } },
  });
}

// ── Inspector: metric set assignments (CRUD) ─────────────

export type MetricSetAssignmentItem = components["schemas"]["MetricSetAssignmentItem"];
export type MetricSetAssignmentListResponse =
  components["schemas"]["MetricSetAssignmentListResponse"];
export type MetricSetAssignmentRequest =
  components["schemas"]["MetricSetAssignmentRequest"];

export async function listMetricSetAssignments(
  filter?: ScopeFilter,
): Promise<MetricSetAssignmentListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/metric-set-assignments", {
      params: { query: filter as never },
    }),
  );
}

export async function createMetricSetAssignment(
  body: MetricSetAssignmentRequest,
): Promise<MetricSetAssignmentItem> {
  return unwrap(
    await apiClient.POST("/api/v1/monitoring/metric-set-assignments", { body }),
  );
}

export async function updateMetricSetAssignment(
  id: string,
  body: MetricSetAssignmentRequest,
): Promise<MetricSetAssignmentItem> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/metric-set-assignments/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteMetricSetAssignment(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/monitoring/metric-set-assignments/{id}", {
    params: { path: { id } },
  });
}

// ── Alerts: alert sources (CRUD) ─────────────────────────
//
// Alert sources are the alert-side mirror of query sources: an external
// alerting backend (Alertmanager / vmalert / Zabbix) the poller pulls active
// alerts from, correlated to hosts and surfaced on the list-label entries.

export type AlertSourceItem = components["schemas"]["AlertSourceItem"];
export type AlertSourceListResponse = components["schemas"]["AlertSourceListResponse"];
export type AlertSourceRequest = components["schemas"]["AlertSourceRequest"];

export async function listAlertSources(filter?: QuerySourceFilter): Promise<AlertSourceListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/alert-sources", {
      params: { query: filter as never },
    }),
  );
}

export async function createAlertSource(body: AlertSourceRequest): Promise<AlertSourceItem> {
  return unwrap(await apiClient.POST("/api/v1/monitoring/alert-sources", { body }));
}

export async function updateAlertSource(
  id: string,
  body: AlertSourceRequest,
): Promise<AlertSourceItem> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/alert-sources/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteAlertSource(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/monitoring/alert-sources/{id}", {
    params: { path: { id } },
  });
}

// ── Alerts: alert source assignments (CRUD) ──────────────

export type AlertSourceAssignmentItem = components["schemas"]["AlertSourceAssignmentItem"];
export type AlertSourceAssignmentListResponse =
  components["schemas"]["AlertSourceAssignmentListResponse"];
export type AlertSourceAssignmentRequest =
  components["schemas"]["AlertSourceAssignmentRequest"];

export async function listAlertSourceAssignments(
  filter?: ScopeFilter,
): Promise<AlertSourceAssignmentListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/alert-source-assignments", {
      params: { query: filter as never },
    }),
  );
}

export async function createAlertSourceAssignment(
  body: AlertSourceAssignmentRequest,
): Promise<AlertSourceAssignmentItem> {
  return unwrap(
    await apiClient.POST("/api/v1/monitoring/alert-source-assignments", { body }),
  );
}

export async function updateAlertSourceAssignment(
  id: string,
  body: AlertSourceAssignmentRequest,
): Promise<AlertSourceAssignmentItem> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/alert-source-assignments/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteAlertSourceAssignment(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/monitoring/alert-source-assignments/{id}", {
    params: { path: { id } },
  });
}

// ── Metric query: per-host overrides (CRUD) ──────────────
//
// Persisted per-host override of a metric query's label/unit/display rules.
// Backend stores `options_override` as the `display` subtree (replaces
// wholesale at apply_host_overrides time — see monitoring.rs).

export type MetricQueryHostOverrideItem =
  components["schemas"]["MetricQueryHostOverrideItem"];
export type MetricQueryHostOverrideListResponse =
  components["schemas"]["MetricQueryHostOverrideListResponse"];
export type MetricQueryHostOverrideRequest =
  components["schemas"]["MetricQueryHostOverrideRequest"];

export async function listMetricQueryHostOverrides(
  hostId: string,
): Promise<MetricQueryHostOverrideListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/monitoring/host-overrides", {
      params: { query: { host_id: hostId } },
    }),
  );
}

export async function createMetricQueryHostOverride(
  body: MetricQueryHostOverrideRequest,
): Promise<MetricQueryHostOverrideItem> {
  return unwrap(await apiClient.POST("/api/v1/monitoring/host-overrides", { body }));
}

export async function updateMetricQueryHostOverride(
  id: string,
  body: MetricQueryHostOverrideRequest,
): Promise<MetricQueryHostOverrideItem> {
  return unwrap(
    await apiClient.PUT("/api/v1/monitoring/host-overrides/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteMetricQueryHostOverride(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/monitoring/host-overrides/{id}", {
    params: { path: { id } },
  });
}

// ── Metric query: live test (ad-hoc PromQL/Zabbix) ───────

export type MetricQueryTestRequest = components["schemas"]["MetricQueryTestRequest"];
export type MetricQueryTestResponse = components["schemas"]["MetricQueryTestResponse"];

export async function testMetricQuery(
  body: MetricQueryTestRequest,
): Promise<MetricQueryTestResponse> {
  return unwrap(
    await apiClient.POST("/api/v1/monitoring/metric-queries/test", {
      body,
    }),
  );
}

export type ZabbixMetricCatalogRequest = components["schemas"]["ZabbixMetricCatalogRequest"];
export type ZabbixMetricItem = components["schemas"]["ZabbixMetricItem"];
export type ZabbixMetricItemCatalog = components["schemas"]["ZabbixMetricItemCatalog"];

export async function listZabbixMetricItems(
  body: ZabbixMetricCatalogRequest,
): Promise<ZabbixMetricItemCatalog> {
  return unwrap(
    await apiClient.POST("/api/v1/monitoring/metric-queries/zabbix-items", { body }),
  );
}
