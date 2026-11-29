/**
 * Canonical route contract for the observability feature.
 *
 * The observability tab shell stays mounted at {@link OBSERVABILITY_ROUTE}; each
 * inspector-metric entity (query sources, metric queries, metric sets, alert
 * sources, static external targets) gets a routed create/edit/detail page
 * underneath it, the
 * same shape the connection-config feature uses. `view` names the inspector
 * workbench tab that lists the entity, so returning from an editor lands the
 * operator back on the list they launched it from.
 */

import type { LucideIcon } from "lucide-react";
import { Activity, Crosshair, Radar, Radio, Server, Settings } from "lucide-react";

import { surfaceAccess } from "@/app/access";
import type { PermissionsValue } from "@/shared/auth/permissionsContext";

export const OBSERVABILITY_ROUTE = "/observability";
export const PROFILE_ASSIGNMENTS_BASE = `${OBSERVABILITY_ROUTE}/profile-assignments`;

/** `/observability/profiles` — the monitoring-profile list and routed pages. */
export const PROFILES_BASE = `${OBSERVABILITY_ROUTE}/profiles`;

/** `/observability?tab=coverage` — the fleet coverage explanation surface. */
export function coverageExplanationsHref(): string {
  return `${OBSERVABILITY_ROUTE}?tab=coverage`;
}

const ASSIGNMENT_LIST_KEYS = ["search", "sort", "order", "page", "profile", "scope_type", "scope_id", "enabled"] as const;

export function profileListContext(search: string): string {
  const input = new URLSearchParams(search);
  const context = new URLSearchParams();
  for (const key of ASSIGNMENT_LIST_KEYS) {
    const value = input.get(key);
    if (value) context.set(key, value);
  }
  const query = context.toString();
  return query ? `?${query}` : "";
}

export function profileAssignmentsHref(search = ""): string {
  return `${OBSERVABILITY_ROUTE}${profileListContext(search)}`;
}

/**
 * Canonical routes of the monitoring target-rule surface.
 *
 * Rules are listed on their own workbench tab beside profiles; create, edit and
 * detail are routed pages of the same feature so leaving an editor returns the
 * operator to the list they launched it from.
 */
export const TARGET_RULES_BASE = `${OBSERVABILITY_ROUTE}/rules`;

/** `/observability?tab=rules` — the rule list. */
export function targetRulesHref(): string {
  return `${OBSERVABILITY_ROUTE}?tab=rules`;
}

/** `/observability/rules/new` — the create route. */
export function targetRuleCreateHref(): string {
  return `${TARGET_RULES_BASE}/new`;
}

/** `/observability/rules/<id>` — the read-only detail route. */
export function targetRuleDetailHref(id: string): string {
  return `${TARGET_RULES_BASE}/${encodeURIComponent(id)}`;
}

/** `/observability/rules/<id>/edit` — the edit route, shared with lineage links. */
export function targetRuleEditorHref(id: string): string {
  return `${targetRuleDetailHref(id)}/edit`;
}

/** Workbench tabs inside the inspector-metrics screen. */
export const INSPECTOR_VIEWS = [
  "profiles",
  "cards",
  "groups",
  "sources",
  "alerts",
  "external-targets",
] as const;
export type InspectorView = (typeof INSPECTOR_VIEWS)[number];

interface ObservabilityEntityRoute {
  /** Path prefix for the entity's `/new`, `/:id/edit` and `/:id` routes. */
  base: string;
  /** Inspector workbench tab the entity is listed under. */
  view: InspectorView;
}

export const OBSERVABILITY_ENTITY_ROUTES = {
  querySources: { base: `${OBSERVABILITY_ROUTE}/sources`, view: "sources" },
  metricQueries: { base: `${OBSERVABILITY_ROUTE}/metrics`, view: "cards" },
  metricSets: { base: `${OBSERVABILITY_ROUTE}/sets`, view: "groups" },
  alertSources: { base: `${OBSERVABILITY_ROUTE}/alert-sources`, view: "alerts" },
  externalTargets: {
    base: `${OBSERVABILITY_ROUTE}/external-targets`,
    view: "external-targets",
  },
} as const satisfies Record<string, ObservabilityEntityRoute>;

/** `/<base>/<id>` — the read-only detail route for an entity. */
export function observabilityRecordHref(base: string, id: string): string {
  return `${base}/${encodeURIComponent(id)}`;
}

/** `/<base>/new` — the create route for an entity. */
export function observabilityNewHref(base: string): string {
  return `${base}/new`;
}

/** `/<base>/<id>/edit` — the edit route for an entity. */
export function observabilityEditHref(base: string, id: string): string {
  return `${base}/${encodeURIComponent(id)}/edit`;
}

/** `/observability?tab=inspector-metrics&view=<view>` — the entity's list. */
export function observabilityListHref(view: InspectorView): string {
  return `${OBSERVABILITY_ROUTE}?tab=inspector-metrics&view=${view}`;
}

/** Workbench tab selected by `?tab=` on the shared observability route. */
export type ObservabilityTabId =
  | "assignments"
  | "profiles"
  | "rules"
  | "coverage"
  | "collector"
  | "discovery-settings"
  | "inspector-metrics"
  | "provisioning";

export interface ObservabilityTabDefinition {
  id: ObservabilityTabId;
  href: string;
  labelKey: string;
  icon: LucideIcon;
}

/** Tab href; `assignments` is the page default and keeps the bare route. */
export function observabilityTabHref(tab: ObservabilityTabId): string {
  return tab === "assignments" ? OBSERVABILITY_ROUTE : `${OBSERVABILITY_ROUTE}?tab=${tab}`;
}

/**
 * The observability workbench tabs in strip order. The page renders this list
 * and the GlobalSearch metadata projects it, so an id, its href and its label
 * have one owner.
 */
export const OBSERVABILITY_TABS: readonly ObservabilityTabDefinition[] = [
  { id: "assignments", href: OBSERVABILITY_ROUTE, labelKey: "observability.workflow.collection", icon: Radio },
  { id: "profiles", href: observabilityTabHref("profiles"), labelKey: "observability.profiles.title", icon: Radio },
  { id: "rules", href: targetRulesHref(), labelKey: "observability.targetRules.title", icon: Crosshair },
  { id: "coverage", href: coverageExplanationsHref(), labelKey: "observability.workflow.coverage", icon: Radar },
  { id: "collector", href: observabilityTabHref("collector"), labelKey: "observability.workflow.collector", icon: Radio },
  { id: "discovery-settings", href: observabilityTabHref("discovery-settings"), labelKey: "observability.workflow.settings", icon: Settings },
  { id: "inspector-metrics", href: observabilityTabHref("inspector-metrics"), labelKey: "observability.workflow.inspector", icon: Activity },
  { id: "provisioning", href: observabilityTabHref("provisioning"), labelKey: "observability.provisioning.title", icon: Server },
];

/** Resolves `?tab=`; an unknown value falls back to the page default. */
export function observabilityTab(value: string | null | undefined): ObservabilityTabDefinition {
  return OBSERVABILITY_TABS.find((tab) => tab.id === value) ?? OBSERVABILITY_TABS[0]!;
}

/** Label keys of the inspector workbench views, keyed by the view owner. */
export const INSPECTOR_VIEW_LABEL_KEYS: Readonly<Record<InspectorView, string>> = {
  profiles: "observability.workbench.profilesTab",
  cards: "observability.workbench.cardsTab",
  groups: "observability.workbench.groupsTab",
  sources: "observability.workbench.sourcesTab",
  alerts: "observability.workbench.alertsTab",
  "external-targets": "observability.externalTargets.tab",
};

/**
 * Tabs the caller may open. The page renders inside the monitoring entry gate,
 * so the tab strip and the search metadata share this one decision.
 */
export function visibleObservabilityTabs(permissions: PermissionsValue): ObservabilityTabDefinition[] {
  return surfaceAccess.monitoring(permissions) ? [...OBSERVABILITY_TABS] : [];
}
