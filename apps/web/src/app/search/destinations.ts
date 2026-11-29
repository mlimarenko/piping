import { inventorySearchDestinationHref } from "@/features/inventory/searchDestinations";
import {
  syncMappingHref,
  canonicalSyncMappingRef,
} from "@/features/inventory/syncMappingRoutes";
import {
  syncProvidersHref,
  syncPullScheduleHref,
} from "@/features/inventory/syncSections";
import { proxyNodeHref } from "@/features/connections/proxyRecordRoutes";
import { connectionConfigRecordHref } from "@/features/connections/connection-config/recordRoutes";
import {
  CUSTOM_FIELDS_ROUTE,
  CUSTOM_FIELDS_TAB_CHOICE_SETS,
  CUSTOM_FIELDS_TAB_DEFINITIONS,
  customFieldsTabParams,
} from "@/features/inventory/customFieldsRoutes";
import {
  OBSERVABILITY_ENTITY_ROUTES,
  observabilityRecordHref,
  OBSERVABILITY_ROUTE,
  PROFILES_BASE,
  TARGET_RULES_BASE,
} from "@/features/observability/observabilityRoutes";
import { PLAYBOOK_TAB_ROUTES, playbookRunGroupHref, playbookRunHref } from "@/features/playbooks/playbookNavigation";
import { projectFilesHref } from "@/features/playbooks/projectRoutes";
import type {
  GlobalSearchResult,
  ResolveSearchDestination,
  SearchDestinationContext,
} from "@/features/search/types";
import { SEARCH_SEED_PARAM } from "@/shared/hooks/useSearchSeed";

/**
 * App-level composition of a backend search result into a canonical route.
 *
 * `SearchResult.destination` is semantic, so this module is the one place that
 * knows every feature's route owner. The section vocabulary and its owners are
 * the published backend contract (`record-destinations.md`); this table must
 * not invent an alias or a route the app does not mount. An unknown entity
 * token, an unknown section key or a record route without an id yields `null`,
 * and the surface renders the row as unavailable.
 *
 * Page paths without a feature-owned constant (`/access-control`,
 * `/administration/webhooks`, `/automation/secrets`) are declared here once;
 * they mirror the paths `App.tsx` mounts and the `app/navigation.ts` sidebar
 * entries. The sync destinations are built by the sync feature owners.
 */

const ACCESS_CONTROL_ROUTE = "/access-control";
const WEBHOOKS_ROUTE = "/administration/webhooks";
const AUTOMATION_SECRETS_ROUTE = "/automation/secrets";

type SearchDestination = GlobalSearchResult["destination"];
type SearchIdentity = GlobalSearchResult["identity"];
/** The non-inventory identity: a stable `domain.record` token plus its id. */
type RecordIdentity = Extract<SearchIdentity, { kind: "record" }>;

interface PathRoute {
  readonly path: string;
  readonly params?: Readonly<Record<string, string>>;
}

type SectionRule =
  /** List surface; `seed` is on only where the owner reads `?search=`. */
  | { readonly kind: "list"; readonly route: PathRoute; readonly seed: boolean }
  /** Record route from `record_id`; without an id the row is unavailable. */
  | {
      readonly kind: "detail";
      readonly href: (record: RecordIdentity) => string;
    }
  /** Reference page with no per-record state. */
  | { readonly kind: "page"; readonly route: PathRoute }
  /** Providers list: `record_id` selects the provider, its name seeds the filter. */
  | { readonly kind: "syncProviders" }
  /** Mapping version: `focus` is the canonical `MappingRef`, opened read-only. */
  | { readonly kind: "mappingVersion" }
  /** Run history: `focus` carries the parent run-group id. */
  | { readonly kind: "run" }
  /** Published key with no readable frontend owner yet; rendered unavailable. */
  | { readonly kind: "unavailable" };

/**
 * Section key → canonical destination, exactly the published contract.
 *
 * `seed: false` marks a list whose owner renders no text filter at all (or
 * filters locally without reading the URL), so the resolver returns the plain
 * route instead of a query parameter the surface ignores. Those rows are
 * recorded in `destination-coverage.md`.
 */
const SECTION_DESTINATIONS: Readonly<Record<string, SectionRule>> = {
  "access.users": { kind: "list", route: { path: ACCESS_CONTROL_ROUTE, params: { tab: "directory", section: "users" } }, seed: true },
  "access.groups": { kind: "list", route: { path: ACCESS_CONTROL_ROUTE, params: { tab: "directory", section: "groups" } }, seed: true },
  "access.roles": { kind: "list", route: { path: ACCESS_CONTROL_ROUTE, params: { tab: "directory", section: "roles" } }, seed: true },
  "access.grants": { kind: "list", route: { path: ACCESS_CONTROL_ROUTE, params: { tab: "directory", section: "grants" } }, seed: true },
  "access.policies": { kind: "list", route: { path: ACCESS_CONTROL_ROUTE, params: { tab: "access" } }, seed: true },
  "integrations.webhooks": { kind: "list", route: { path: WEBHOOKS_ROUTE }, seed: true },
  "integrations.sync": { kind: "syncProviders" },
  "integrations.mappings": { kind: "mappingVersion" },
  "integrations.pull-schedules": {
    kind: "detail",
    href: (record) => syncPullScheduleHref(record.record_id),
  },
  "integrations.proxies": {
    kind: "detail",
    href: (record) => proxyNodeHref(record.record_id),
  },
  "integrations.connection-configs": {
    kind: "detail",
    href: (record) => connectionConfigRecordHref(record.record_id),
  },
  "integrations.custom-fields": {
    kind: "list",
    route: { path: CUSTOM_FIELDS_ROUTE, params: customFieldsTabParams(CUSTOM_FIELDS_TAB_DEFINITIONS) },
    seed: true,
  },
  "integrations.custom-field-choice-sets": {
    kind: "list",
    route: { path: CUSTOM_FIELDS_ROUTE, params: customFieldsTabParams(CUSTOM_FIELDS_TAB_CHOICE_SETS) },
    seed: true,
  },
  "automation.projects": { kind: "detail", href: (record) => projectFilesHref(record.record_id) },
  "automation.run-groups": {
    kind: "detail",
    href: (record) => playbookRunGroupHref(record.record_id, record.label),
  },
  "automation.runs": { kind: "run" },
  "automation.service-principals": { kind: "list", route: { path: PLAYBOOK_TAB_ROUTES["service-principals"] }, seed: true },
  "automation.jobs": { kind: "list", route: { path: PLAYBOOK_TAB_ROUTES["job-templates"] }, seed: true },
  "automation.schedules": { kind: "list", route: { path: PLAYBOOK_TAB_ROUTES.schedules }, seed: true },
  "automation.environments": { kind: "list", route: { path: PLAYBOOK_TAB_ROUTES["execution-environments"] }, seed: true },
  "automation.targets": { kind: "list", route: { path: PLAYBOOK_TAB_ROUTES["target-sets"] }, seed: true },
  "automation.assignments": { kind: "list", route: { path: PLAYBOOK_TAB_ROUTES.assignments }, seed: true },
  "automation.secrets": { kind: "list", route: { path: AUTOMATION_SECRETS_ROUTE }, seed: true },
  "monitoring.profiles": {
    kind: "detail",
    href: (record) => observabilityRecordHref(PROFILES_BASE, record.record_id),
  },
  "monitoring.query-sources": {
    kind: "detail",
    href: (record) => observabilityRecordHref(OBSERVABILITY_ENTITY_ROUTES.querySources.base, record.record_id),
  },
  "monitoring.alert-sources": {
    kind: "detail",
    href: (record) => observabilityRecordHref(OBSERVABILITY_ENTITY_ROUTES.alertSources.base, record.record_id),
  },
  "monitoring.metric-sets": {
    kind: "detail",
    href: (record) => observabilityRecordHref(OBSERVABILITY_ENTITY_ROUTES.metricSets.base, record.record_id),
  },
  "monitoring.queries": {
    kind: "detail",
    href: (record) => observabilityRecordHref(OBSERVABILITY_ENTITY_ROUTES.metricQueries.base, record.record_id),
  },
  "monitoring.target-rules": {
    kind: "detail",
    href: (record) => observabilityRecordHref(TARGET_RULES_BASE, record.record_id),
  },
  "monitoring.exporters": { kind: "page", route: { path: OBSERVABILITY_ROUTE, params: { tab: "profiles" } } },
  "monitoring.presets": { kind: "page", route: { path: OBSERVABILITY_ROUTE, params: { tab: "profiles" } } },
};

/**
 * Record type → existing translated kind label.
 *
 * One row per canonical `record_type` the backend search providers emit. The
 * label keys are the registries that already render these entities elsewhere
 * (access tabs, navigation items, settings titles), so the search surface gains
 * no second vocabulary. A type without a row has no readable kind caption and
 * renders none; it never inherits another kind's label.
 */
export const RECORD_TYPE_LABEL_KEYS: Readonly<Record<string, string>> = {
  "access.user": "accessControl.tabs.users",
  "access.group": "accessControl.tabs.groups",
  "access.role": "accessControl.tabs.roles",
  "access.policy": "accessControl.tabs.policies",
  "access.role_assignment": "accessControl.tabs.grants",
  "integrations.webhook": "webhooks.title",
  "integrations.sync_provider": "inventory.sync.providers",
  "integrations.pull_schedule": "globalSearch.resultKinds.pullSchedule",
  "integrations.mapping_config": "inventory.sync.mappingConfiguration",
  "integrations.proxy_node": "proxyNodes.title",
  "integrations.connection_config": "navItems.connectionConfig",
  "integrations.custom_field": "customFields.tabs.definitions",
  "integrations.custom_field_choice_set": "customFields.tabs.choiceSets",
  "automation.project": "navItems.projects",
  "automation.job_template": "navItems.jobTemplates",
  "automation.schedule": "navItems.schedules",
  "automation.execution_environment": "navItems.executionEnvironments",
  "automation.target_set": "navItems.targetSets",
  "automation.assignment": "navItems.assignments",
  "automation.service_principal": "navItems.servicePrincipals",
  "automation.run_group": "globalSearch.resultKinds.runGroup",
  "automation.run": "navItems.runs",
  "automation.secret": "navItems.automationSecrets",
  "monitoring.profile": "observability.profiles.profile",
  "monitoring.query_source": "observability.profiles.querySource",
  "monitoring.alert_source": "observability.profiles.alertSource",
  "monitoring.metric_set": "observability.profiles.metricSet",
  "monitoring.metric_query": "observability.queries",
  "monitoring.exporter": "observability.monitoring.exporter",
  "monitoring.target_rule": "observability.targetRules.title",
  "monitoring.exporter_preset": "observability.exporters",
};

function pathHref(route: PathRoute, seed: string): string {
  const query = new URLSearchParams(route.params);
  if (seed) query.set(SEARCH_SEED_PARAM, seed);
  const search = query.toString();
  return search ? `${route.path}?${search}` : route.path;
}

/** The list filter term: the destination's own focus, else the record label. */
function focusTerm(focus: string | null | undefined, record: RecordIdentity | null): string {
  const term = focus ?? record?.label ?? "";
  return term.trim();
}

function resolveSection(
  destination: SearchDestination,
  identity: SearchIdentity,
): string | null {
  const record = identity.kind === "record" ? identity : null;
  // The backend names exactly one semantic key per result. This table either
  // implements that key or the row is unavailable: a record type never selects
  // a route on its own, so a known record whose destination is missing or
  // unknown cannot open a guessed list or detail page.
  const section = destination.section;
  const rule = section && Object.hasOwn(SECTION_DESTINATIONS, section)
    ? SECTION_DESTINATIONS[section]
    : undefined;
  if (!rule) return null;
  switch (rule.kind) {
    case "list":
      return pathHref(rule.route, rule.seed ? focusTerm(destination.focus, record) : "");
    case "page":
      return pathHref(rule.route, "");
    case "detail":
      // A detail route needs its own id; without one the row is unavailable
      // rather than redirected to a list that may not contain the record.
      return record && record.record_id ? rule.href(record) : null;
    case "syncProviders":
      // The provider is selected by its own id, so an out-of-page hit opens even
      // when the hit's name no longer matches the list filter. The name seed is
      // the list's existing filter and is dropped when it is empty.
      return record?.record_id
        ? syncProvidersHref(record.record_id, focusTerm(destination.focus, record))
        : null;
    case "mappingVersion": {
      // `focus` is the backend's canonical `MappingRef`; a malformed or absent
      // reference yields no route instead of a name-filtered provider list.
      const ref = destination.focus?.trim();
      const canonical = ref ? canonicalSyncMappingRef(ref) : undefined;
      return canonical ? syncMappingHref(canonical, "readonly") : null;
    }
    case "run":
      return record && record.record_id && destination.focus
        ? playbookRunHref(destination.focus, record.label, record.record_id)
        : null;
    case "unavailable":
      return null;
  }
}

/** The dialog's own location, used as the `return` target of a detail route. */
function dialogReturnHref(context: SearchDestinationContext): string | undefined {
  const href = `${context.pathname}${context.search}${context.hash}`;
  return href.startsWith("/") ? href : undefined;
}

export const resolveGlobalSearchDestination: ResolveSearchDestination = (result, context) => {
  const { destination, identity } = result;
  switch (destination.kind) {
    case "inventory_resource":
      // The record id stays in the identity; the token names the matrix row.
      return identity.kind === "inventory"
        ? inventorySearchDestinationHref(
            destination.entity,
            identity.object.object_id,
            dialogReturnHref(context),
          )
        : null;
    case "section":
    case "page":
      return resolveSection(destination, identity);
  }
};

/** Canonical section keys this composition resolves, for documentation and tests. */
export const GLOBAL_SEARCH_SECTION_KEYS: readonly string[] = Object.keys(SECTION_DESTINATIONS);
