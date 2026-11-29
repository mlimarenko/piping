import { apiClient, sendWithSession, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";
import type {
  MappingConfiguration,
  MappingConfigurationStatus,
  MappingTarget,
  EntityMapping,
  OperatorName,
  InvertibilityHint,
  SyncConflictResolution,
  SyncDirection,
  Transform,
} from "@/shared/api/types";

type BackendMappingConfiguration =
  components["schemas"]["SyncMappingConfigurationResponse"];
type BackendOperatorMeta = components["schemas"]["SyncOperatorResponse"];
type BackendPreviewRequest = components["schemas"]["PreviewMappingRequest"];
type BackendSuggestReverseRequest = components["schemas"]["SuggestReverseRequest"];

function toMappingConfiguration(
  raw: BackendMappingConfiguration,
): MappingConfiguration {
  return {
    id: raw.id,
    logical_id: raw.logical_id,
    name: raw.name,
    version: raw.version,
    is_latest: raw.is_latest,
    provider_id: raw.provider_id,
    target: raw.target,
    status: raw.status as MappingConfiguration["status"],
    direction: raw.direction as MappingConfiguration["direction"],
    conflict_mode: raw.conflict_mode as MappingConfiguration["conflict_mode"],
    has_selection: raw.selection != null,
    retired_at: raw.retired_at ?? undefined,
    // Backend serializes entity_mappings as a free-form object; utoipa emits it
    // as `Record<string, never>[]` (no pinned shape), so narrowing to the real
    // EntityMapping[] needs a structural cast. Fixable only by backend schema work.
    entity_mappings: raw.entity_mappings as unknown as EntityMapping[],
    created_at: raw.created_at,
    created_by: raw.created_by ?? undefined,
    in_flight_job_count: raw.in_flight_job_count,
  };
}

/**
 * The one job shape the backend executes: pull from a provider into the local
 * inventory with source-wins conflict resolution (see
 * `TargetSyncRequest::ensure_supported`). `target` is canonical and explicit:
 * an absent or unknown target is never treated as the local inventory, so a
 * caller cannot silently run a remote-provider mapping against local data.
 *
 * This is the frontend mirror of the backend gate, used by the run-sync picker
 * to restrict runnable configurations through the typed target discriminator.
 */
export interface RunnableMappingShape {
  status: MappingConfigurationStatus;
  direction: SyncDirection;
  conflict_mode: SyncConflictResolution;
  target: MappingTarget;
}

export function isRunnableMappingConfiguration(shape: RunnableMappingShape): boolean {
  return (
    shape.status === "active" &&
    shape.direction === "pull" &&
    shape.conflict_mode === "source_wins" &&
    shape.target.kind === "local_inventory"
  );
}

// ── Local inventory target catalog ───────────────────────────────────────────
//
// The canonical entity/field catalogue for the `local_inventory` target. A
// mapping editor reads its source entities and their fields from here, not from
// the remote provider's registry.

export interface LocalInventoryResourceField {
  name: string;
  fieldType: string;
  /** A forward mapping is required to create a new native object. */
  required: boolean;
}

export interface LocalInventoryResource {
  sourceEntity: string;
  targetEntity: string;
  fields: LocalInventoryResourceField[];
}

export interface LocalInventoryResources {
  resources: LocalInventoryResource[];
  providerEnabled?: boolean;
}

export function localInventoryResourcesQueryKey(scopeKey: string) {
  return ["sync", "local-inventory-resources", scopeKey] as const;
}

function toLocalInventoryResource(
  raw: components["schemas"]["LocalInventoryResource"],
): LocalInventoryResource {
  return {
    sourceEntity: raw.source_entity,
    targetEntity: raw.target_entity,
    fields: raw.fields.map((field) => ({
      name: field.name,
      fieldType: field.field_type,
      required: field.required,
    })),
  };
}

/** The full local-inventory target catalogue, optionally annotated for a provider. */
export async function listLocalInventoryResources(
  providerId?: string,
): Promise<LocalInventoryResources> {
  const raw = unwrap(
    await apiClient.GET("/api/v1/sync/targets/local-inventory/resources", {
      params: { query: { provider_id: providerId } },
    }),
  );
  return {
    resources: raw.resources.map(toLocalInventoryResource),
    providerEnabled: raw.provider_enabled ?? undefined,
  };
}

// ── Adapter source catalogue (the provider's own declaration) ────────────────
//
// Source entities and their fields belong to the configured provider, not to the
// native `local_inventory` target catalogue above. `/providers/{id}/source-catalogue`
// is the only owner of that information; a mapping editor reads source fields
// from here and target fields from the target catalogue, never one for the other.

type BackendSourceCatalogue = components["schemas"]["SourceCatalogueResponse"];
export type SourceCatalogueCoverage = components["schemas"]["SourceCoverage"];
export type SourceOperation = components["schemas"]["SourceOperation"];
export type SourceValueSchema = components["schemas"]["SourceValueSchema"];

export interface SourceCatalogueCapability {
  entity: string;
  /** Effective operations for the requested direction once adapter, credential and policy are intersected. */
  operations: SourceOperation[];
  /** Effective field names for the requested direction. */
  fields: string[];
}

export interface SourceCatalogueField {
  name: string;
  value: SourceValueSchema;
  required: boolean;
  nullable: boolean;
  readOnly: boolean;
  /** Unit the source declares; `undefined` means "no declaration", never "default unit". */
  unit?: string;
  description: string;
}

export interface SourceCatalogueResource {
  entity: string;
  /** Operations the adapter declares. They are evidence, never a permission. */
  operations: SourceOperation[];
  /** Adapter tokens with no neutral equivalent, kept verbatim as evidence. */
  unmappedOperations: string[];
  /** Event model the adapter declares; `undefined` when it declares none. */
  eventModel?: string;
  fields: SourceCatalogueField[];
}

export interface SourceCatalogue {
  /** Observation completeness hint; only `complete` may justify treating a resource as absent. */
  coverage: SourceCatalogueCoverage;
  resources: SourceCatalogueResource[];
  /** Effective capability per resource, as decided by the server. */
  capabilities: SourceCatalogueCapability[];
  ruleApplied: boolean;
}

function toSourceCatalogueResource(
  raw: components["schemas"]["SourceResourceSchema"],
): SourceCatalogueResource {
  return {
    entity: raw.entity,
    operations: raw.operations,
    unmappedOperations: raw.unmapped_operations,
    eventModel: raw.event_model ?? undefined,
    fields: raw.fields.map((field) => ({
      name: field.name,
      value: field.value,
      required: field.required,
      nullable: field.nullable,
      readOnly: field.read_only,
      unit: field.unit ?? undefined,
      description: field.description,
    })),
  };
}

/**
 * The provider's own source catalogue with the server-side effective capability
 * for the requested direction. A pull read grants no remote write, so a
 * read-only source is fully usable here.
 */
export async function getSourceCatalogue(
  providerId: string,
  direction: "pull" | "push" | "bidirectional" = "pull",
): Promise<SourceCatalogue> {
  const raw: BackendSourceCatalogue = unwrap(
    await apiClient.GET("/api/v1/providers/{id}/source-catalogue", {
      params: { path: { id: providerId }, query: { direction } },
    }),
  );
  return {
    coverage: raw.catalogue.coverage,
    resources: raw.catalogue.resources.map(toSourceCatalogueResource),
    capabilities: raw.capabilities.map((capability) => ({
      entity: capability.entity,
      operations: capability.operations,
      fields: capability.fields,
    })),
    ruleApplied: raw.rule_applied,
  };
}

/** Effective operations the server granted for one resource, or `[]` when it reported none. */
export function effectiveOperations(
  catalogue: SourceCatalogue,
  entity: string,
): SourceOperation[] {
  return catalogue.capabilities.find((capability) => capability.entity === entity)?.operations ?? [];
}

/** Whether the server granted either read operation for one resource. */
export function isReadable(catalogue: SourceCatalogue, entity: string): boolean {
  const operations = effectiveOperations(catalogue, entity);
  return operations.includes("read_one") || operations.includes("read_page");
}

/**
 * The root a field path is authorised by.
 *
 * Mirrors the server's `requested_source_fields`: a requested path is reduced to
 * its first segment, so `primary_ip4.address` is authorised by `primary_ip4` and
 * `interfaces[0].name` by `interfaces`. This is not a second policy interpreter —
 * it only shapes the request the way the engine already does.
 */
export function sourceFieldRoot(path: string): string {
  return path.split(/[.[]/)[0] ?? path;
}

/**
 * Field roots usable for reading one resource in the current direction.
 *
 * A field grant alone does not grant a read operation. Declared metadata never
 * substitutes for either part of the server's effective capability.
 */
export function effectiveFieldRoots(catalogue: SourceCatalogue, entity: string): string[] {
  if (!isReadable(catalogue, entity)) return [];
  return catalogue.capabilities.find((capability) => capability.entity === entity)?.fields ?? [];
}

/** Whether the server granted the root of `sourceField` for this resource and direction. */
export function isFieldPermitted(
  catalogue: SourceCatalogue,
  entity: string,
  sourceField: string,
): boolean {
  const root = sourceFieldRoot(sourceField.trim());
  return root.length > 0 && effectiveFieldRoots(catalogue, entity).includes(root);
}

/** Human-readable rendering of a declared field value, including relation target and cardinality. */
export function describeSourceValue(value: SourceValueSchema): string {
  switch (value.kind) {
    case "scalar":
      return value.scalar;
    case "array":
      return value.items ? `array<${describeSourceValue(value.items)}>` : "array";
    case "object":
      return "object";
    case "relation":
      return `relation → ${value.target} (${value.cardinality})`;
    case "choice":
      return `${describeSourceValue(value.value)} · ${value.choices.length} choices`;
    case "unknown":
      return `unknown: ${value.declared_type}`;
  }
}

function toOperatorMeta(raw: BackendOperatorMeta): OperatorMeta {
  return {
    name: raw.name as OperatorName,
    label: raw.label,
    description: raw.description,
    category: raw.category as OperatorMeta["category"],
    invertibility_hint: raw.invertibility_hint as InvertibilityHint,
    args_schema: raw.args_schema,
    // suggested_reverse is a free-form object the backend emits as
    // `Record<string, never>`; narrowing to the real shape needs a structural
    // cast. Fixable only by backend schema work.
    suggested_reverse: raw.suggested_reverse
      ? (raw.suggested_reverse as unknown as OperatorMeta["suggested_reverse"])
      : undefined,
  };
}

// ── List ─────────────────────────────────────────────────────────────────────

export interface ListMappingConfigurationsQuery {
  provider_id?: string;
  logical_id?: string;
  search?: string;
  direction?: string[];
  sort?: "name" | "versions" | "direction" | "provider_id";
  order?: "asc" | "desc";
  limit?: number;
  offset?: number;
}

export interface MappingConfigurationListResponse {
  items: MappingConfiguration[];
  total: number;
  limit: number;
  offset: number;
}

export async function listMappingConfigurations(
  q: ListMappingConfigurationsQuery,
): Promise<MappingConfigurationListResponse> {
  const raw = unwrap(
    await apiClient.GET("/api/v1/sync/mapping-configurations", {
      params: {
        query: {
          provider_id: q.provider_id,
          logical_id: q.logical_id,
          search: q.search,
          direction: q.direction?.join(","),
          sort: q.sort,
          order: q.order,
          limit: q.limit,
          offset: q.offset,
        },
      },
    }),
  );
  return {
    items: (raw.items ?? []).map(toMappingConfiguration),
    total: raw.total,
    limit: raw.limit,
    offset: raw.offset,
  };
}

// ── Get ──────────────────────────────────────────────────────────────────────

export function mappingConfigurationQueryKey(id: string | undefined, scopeKey: string) {
  return ["sync", "mapping-configuration", id, scopeKey] as const;
}

export async function getMappingConfiguration(id: string, signal?: AbortSignal): Promise<MappingConfiguration> {
  const raw = unwrap(
    await apiClient.GET("/api/v1/sync/mapping-configurations/{id}", {
      params: { path: { id } },
      cache: "no-store",
      signal,
    }),
  );
  return toMappingConfiguration(raw);
}

// ── Create ───────────────────────────────────────────────────────────────────

export interface CreateMappingConfigurationRequest {
  logical_id: string;
  name: string;
  provider_id: string;
  /** Explicit target; the backend rejects a configuration without one. */
  target: MappingTarget;
  direction: MappingConfiguration["direction"];
  conflict_mode: MappingConfiguration["conflict_mode"];
  entity_mappings: EntityMapping[];
}

export async function createMappingConfiguration(
  body: CreateMappingConfigurationRequest,
): Promise<MappingConfiguration> {
  const raw = unwrap(
    await apiClient.POST("/api/v1/sync/mapping-configurations", { body }),
  );
  return toMappingConfiguration(raw);
}

// ── Update (creates new version) ─────────────────────────────────────────────

export interface UpdateMappingConfigurationRequest {
  name?: string;
  direction?: MappingConfiguration["direction"];
  conflict_mode?: MappingConfiguration["conflict_mode"];
  entity_mappings?: EntityMapping[];
}

export async function updateMappingConfiguration(
  id: string,
  body: UpdateMappingConfigurationRequest,
): Promise<MappingConfiguration> {
  const raw = unwrap(
    await apiClient.PATCH("/api/v1/sync/mapping-configurations/{id}", {
      params: { path: { id } },
      body,
    }),
  );
  return toMappingConfiguration(raw);
}

// ── Delete ───────────────────────────────────────────────────────────────────

export async function deleteMappingConfiguration(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/sync/mapping-configurations/{id}", {
    params: { path: { id } },
  });
}

export type BoundSelectionPage = components["schemas"]["BoundPreviewResponse"];

export async function previewBoundSelection(
  id: string,
  page: Pick<BoundSelectionPage, "limit" | "offset">,
  signal?: AbortSignal,
): Promise<BoundSelectionPage> {
  return unwrap(await apiClient.POST("/api/v1/sync/mapping-configurations/{id}/selection-preview", {
    params: { path: { id }, query: { limit: page.limit, offset: page.offset } },
    cache: "no-store",
    signal,
    fetch: (request) => sendWithSession(request, (attempt) => fetch(attempt), "no-replay"),
  }));
}

// ── Sample record ─────────────────────────────────────────────────────────────

export function isSampleRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

export async function getSampleRecord(
  providerId: string,
  entity: string,
  signal?: AbortSignal,
): Promise<Record<string, unknown>> {
  const sample = unwrap(
    await apiClient.GET("/api/v1/providers/{id}/sample-record", {
      cache: "no-store",
      signal,
      params: {
        path: { id: providerId },
        query: { model: entity },
      },
    }),
  );
  if (sample.model !== entity || !isSampleRecord(sample.record)) throw new Error("Invalid sample record");
  return sample.record;
}

// ── Preview ───────────────────────────────────────────────────────────────────

type SampleDraft = Omit<components["schemas"]["MappingConfigurationDraft"], "entity_mappings"> & {
  entity_mappings: EntityMapping[];
};

type MappingSampleConfig = Pick<MappingConfiguration, "name" | "provider_id" | "target" | "direction" | "conflict_mode">;

export function sampleMappingDraft(config: MappingSampleConfig, entity: EntityMapping): SampleDraft {
  return {
    name: config.name,
    source_provider_id: config.provider_id,
    target: config.target,
    direction: config.direction,
    conflict_mode: config.conflict_mode,
    // This record belongs to one source model, even if other models write to the same target.
    entity_mappings: [entity],
  };
}

/** Record-level preview result: the evaluated `result` plus blocking `errors` and non-blocking `warnings`. */
export type PreviewResponse = components["schemas"]["PreviewMappingResultResponse"];

export async function previewMapping(draft: SampleDraft, sample: Record<string, unknown>, signal: AbortSignal): Promise<PreviewResponse> {
  const response = unwrap(
    await apiClient.POST("/api/v1/sync/mapping-configurations/preview", {
      signal,
      body: {
        // OpenAPI marks only this member as a free-form object.
        mapping_config: draft as unknown as BackendPreviewRequest["mapping_config"],
        sample_record: sample,
        direction: "forward",
      },
    }),
  );
  if (!isSampleRecord(response.result) || !Array.isArray(response.errors) || !Array.isArray(response.warnings)) {
    throw new Error("Invalid mapping preview response");
  }
  return response;
}

// ── Operator registry ─────────────────────────────────────────────────────────

export interface OperatorMeta {
  name: OperatorName;
  label: string;
  description: string;
  category:
    | "identity_literal"
    | "string"
    | "type"
    | "lookup"
    | "reference"
    | "normalization";
  invertibility_hint: InvertibilityHint;
  args_schema: Record<string, unknown>;
  suggested_reverse?: {
    operator: OperatorName;
    args_transform: string;
  };
}

export async function listOperators(): Promise<OperatorMeta[]> {
  const raw = unwrap(await apiClient.GET("/api/v1/sync/operators", {}));
  return raw.map(toOperatorMeta);
}

// ── Validation ────────────────────────────────────────────────────────────────

// ── Suggest reverse ───────────────────────────────────────────────────────────

export interface SuggestReverseRequest {
  forward_transform: Transform;
  source_entity: string;
  source_field: string;
}

export interface SuggestReverseResponse {
  reverse_transform: Transform | null;
  note?: string;
}

export async function suggestReverse(
  body: SuggestReverseRequest,
): Promise<SuggestReverseResponse> {
  // SuggestReverseRequest.forward_transform is a free-form object the backend
  // emits as `Record<string, never>`; the real Transform payload and the
  // free-form `reverse_transform` response both need structural casts.
  // Fixable only by backend schema work.
  return unwrap(
    await apiClient.POST("/api/v1/sync/mapping-configurations/suggest-reverse", {
      body: body as unknown as BackendSuggestReverseRequest,
    }),
  ) as SuggestReverseResponse;
}
