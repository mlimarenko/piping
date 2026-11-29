import { SSO_FORM_FIELDS, SSO_SETTINGS_ROUTE } from "@/features/access-control/ssoFormFields";
import { surfaceAccess } from "@/app/access";
import {
  accessDirectorySectionHref,
  visibleAccessDirectorySections,
} from "@/features/access-control/accessDirectorySections";
import {
  ACTIVE_CONNECTION_VIEWS,
  activeConnectionViewHref,
} from "@/features/connections/activeConnectionsViews";
import { PROXY_COLLECTIONS } from "@/features/connections/proxyCollections";
import { proxyCollectionHref } from "@/features/connections/proxyRecordRoutes";
import {
  inventoryCategories,
  isPseudoInventoryRailKey,
  railEntityLabelKey,
} from "@/features/inventory/components/inventory/inventoryCategories";
import {
  DATAFLOW_CATALOG_ROUTES,
  DATAFLOW_CATALOG_SECTIONS,
  DATAFLOW_VIEW_MODES,
  dataflowViewHref,
} from "@/features/inventory/dataflowCatalogRoutes";
import { INVENTORY_RESOURCES_PATH, inventoryEntityParams } from "@/features/inventory/resourceLinks";
import { SYNC_SECTIONS } from "@/features/inventory/syncSections";
import {
  INSPECTOR_VIEWS,
  INSPECTOR_VIEW_LABEL_KEYS,
  observabilityListHref,
  observabilityTabHref,
  visibleObservabilityTabs,
} from "@/features/observability/observabilityRoutes";
import { SD_LABEL_SETTING_CONTROLS } from "@/features/observability/sdLabelControls";
import { visiblePlaybookTabs } from "@/features/playbooks/playbookNavigation";
import type { PermissionsValue } from "@/shared/auth/permissionsContext";
import {
  ACCOUNT_SETTINGS_SECTIONS,
  SETTINGS_FOCUS_PARAM,
  accountSettingsSectionHref,
} from "@/shared/settings/navigation";

import type { SearchMetadataEntry, SearchMetadataInput } from "./navigation";

/**
 * Search metadata for the named destinations inside a page: section links,
 * workbench tabs and inner views that the page itself selects from its query
 * parameter or path segment.
 *
 * This module is a projection, not an owner. Every id, label key, route and
 * gate comes from the feature that renders it, and the same exported list or
 * visibility function drives the page:
 * - playbooks: `visiblePlaybookTabs` (tab strip and search);
 * - observability: `visibleObservabilityTabs`, `INSPECTOR_VIEWS` +
 *   `observabilityListHref`, `INSPECTOR_VIEW_LABEL_KEYS`;
 * - access directory: `visibleAccessDirectorySections` + its href builder;
 * - sync: `SYNC_SECTIONS`; dataflows: `DATAFLOW_CATALOG_SECTIONS` and
 *   `DATAFLOW_VIEW_MODES`; active connections: `ACTIVE_CONNECTION_VIEWS`;
 * - inventory rail: the category registry plus `railEntityLabelKey`;
 * - account sections: `ACCOUNT_SETTINGS_SECTIONS`;
 * - discovery label controls: `SD_LABEL_SETTING_CONTROLS`.
 *
 * A whole-feature area uses the same `surfaceAccess` predicate its route is
 * mounted with, so the sidebar, the route and search cannot disagree.
 *
 * Only labels and routes are read: never a setting value, a default, a saved
 * status list, a secret or a fetched configuration body.
 */

/**
 * Search vocabulary only. Ids, label keys, gates and URLs always come from the
 * owning feature; this module adds the context line and the static synonyms a
 * user types but the rendered title does not contain.
 */
const CONTEXT = {
  playbooks: "navItems.playbooks",
  observability: "observability.title",
  inspectorMetrics: "observability.workflow.inspector",
  accessDirectory: "accessControl.tabs.directory",
  accessSso: "navItems.sso",
  proxyNodes: "navItems.proxyNodes",
  sync: "navItems.sync",
  dataflows: "dataflows.title",
  activeConnections: "activeConnections.title",
  accountSettings: "navItems.settings",
  inventoryResources: "navItems.resources",
} as const;

interface SectionRow {
  id: string;
  labelKey: string;
  contextKey: string;
  /** Href resolved by the destination owner, parameter included. */
  path: string;
  keywords: readonly string[];
  keywordKeys?: readonly string[];
}

function toEntry(row: SectionRow, translate: (key: string) => string): SearchMetadataEntry {
  const keywordKeys = (row.keywordKeys ?? []).map((key) => translate(key));
  return {
    category: "navigation",
    id: row.id,
    title: translate(row.labelKey),
    description: translate(row.contextKey),
    destination: { path: row.path },
    keywords: [...row.keywords, ...keywordKeys],
  };
}

function playbookRows(permissions: PermissionsValue): SectionRow[] {
  return visiblePlaybookTabs(permissions).map((definition) => ({
    id: `tab:playbooks:${definition.tab}`,
    labelKey: definition.labelKey,
    contextKey: CONTEXT.playbooks,
    path: definition.route,
    keywords: ["playbooks", definition.tab],
  }));
}

function observabilityRows(permissions: PermissionsValue): SectionRow[] {
  const tabs = visibleObservabilityTabs(permissions);
  if (tabs.length === 0) return [];
  const tabRows: SectionRow[] = tabs.map((definition) => ({
    id: `tab:observability:${definition.id}`,
    labelKey: definition.labelKey,
    contextKey: CONTEXT.observability,
    path: definition.href,
    keywords: [
      definition.id,
      ...(definition.id === "assignments" ? ["service discovery", "sd"] : []),
      ...(definition.id === "discovery-settings" ? ["service discovery", "sd"] : []),
      ...(definition.id === "inspector-metrics" ? ["insp", "inspector"] : []),
      ...(definition.id === "provisioning" ? ["zabbix"] : []),
    ],
  }));
  const viewRows: SectionRow[] = INSPECTOR_VIEWS.map((view) => ({
    id: `tab:observability:inspector-metrics:${view}`,
    labelKey: INSPECTOR_VIEW_LABEL_KEYS[view],
    contextKey: CONTEXT.inspectorMetrics,
    path: observabilityListHref(view),
    keywords: [
      "insp",
      "inspector",
      view,
      ...(view === "cards" ? ["metric", "promql"] : []),
      ...(view === "sources" ? ["data source"] : []),
    ],
  }));
  return [...tabRows, ...viewRows];
}

function accessDirectoryRows(permissions: PermissionsValue): SectionRow[] {
  return visibleAccessDirectorySections(permissions).map((definition) => ({
    id: `tab:access-control:directory:${definition.id}`,
    labelKey: definition.labelKey,
    contextKey: CONTEXT.accessDirectory,
    path: accessDirectorySectionHref(definition.id),
    keywords: ["access", "directory", definition.id],
  }));
}

function proxyRows(permissions: PermissionsValue): SectionRow[] {
  if (!surfaceAccess.proxyNodes(permissions)) return [];
  return PROXY_COLLECTIONS.map((definition) => ({
    id: `tab:proxies:collection:${definition.collection}`,
    labelKey: definition.labelKey,
    contextKey: CONTEXT.proxyNodes,
    path: proxyCollectionHref(definition.collection),
    keywords: ["proxy", "proxies", definition.collection],
  }));
}

function syncRows(permissions: PermissionsValue): SectionRow[] {
  if (!surfaceAccess.inventory(permissions)) return [];
  return SYNC_SECTIONS.map((definition) => ({
    id: `tab:sync:${definition.value}`,
    labelKey: definition.labelKey,
    contextKey: CONTEXT.sync,
    path: definition.pathname,
    keywords: ["sync", "integration", definition.value],
  }));
}

/**
 * Static labels of the SSO form. Secret values never enter metadata; the form
 * has no stable focus id, so each row opens the SSO page itself.
 */
function ssoFieldRows(permissions: PermissionsValue): SectionRow[] {
  if (!surfaceAccess.sso(permissions)) return [];
  return SSO_FORM_FIELDS.map((field) => ({
    id: `setting:sso:${field.key}`,
    labelKey: field.labelKey,
    contextKey: CONTEXT.accessSso,
    path: SSO_SETTINGS_ROUTE,
    keywords: ["sso", "keycloak", "oidc", "saml", "auth", field.key],
  }));
}

function dataflowRows(permissions: PermissionsValue): SectionRow[] {
  if (!surfaceAccess.inventory(permissions)) return [];
  const catalogRows: SectionRow[] = DATAFLOW_CATALOG_SECTIONS.map((definition) => ({
    id: `tab:dataflow:${definition.section}`,
    labelKey: definition.labelKey,
    contextKey: CONTEXT.dataflows,
    path: DATAFLOW_CATALOG_ROUTES[definition.section],
    keywords: ["dataflow", "flow", definition.section],
  }));
  // The four inner views of the flows list are real destinations: the page
  // selects them from `?view=` on the same route.
  const viewRows: SectionRow[] = DATAFLOW_VIEW_MODES.map((definition) => ({
    id: `tab:dataflow:view:${definition.view}`,
    labelKey: definition.labelKey,
    contextKey: CONTEXT.dataflows,
    path: dataflowViewHref(definition.view),
    keywords: ["dataflow", "flow", "view", definition.view],
  }));
  return [...catalogRows, ...viewRows];
}

function activeConnectionRows(permissions: PermissionsValue): SectionRow[] {
  if (!surfaceAccess.activeConnections(permissions)) return [];
  return ACTIVE_CONNECTION_VIEWS.map((definition) => ({
    id: `tab:active-connections:view:${definition.view}`,
    labelKey: definition.labelKey,
    contextKey: CONTEXT.activeConnections,
    path: activeConnectionViewHref(definition.view),
    keywords: ["session", "sessions", "connection", definition.view],
  }));
}

/**
 * Search vocabulary of the account sections: abbreviations a user types that the
 * owner's label does not contain. Static tokens only, never a setting value.
 */
const ACCOUNT_SECTION_KEYWORDS: Partial<Record<string, readonly string[]>> = {
  profile: ["account", "identity"],
  interface: ["ui", "interface", "appearance", "theme", "language"],
  connections: ["connection", "terminal", "window"],
  credentials: ["credential"],
  tokens: ["pat", "token", "api token", "personal access token"],
};

function accountSectionRows(): SectionRow[] {
  return ACCOUNT_SETTINGS_SECTIONS.map((section) => ({
    id: `tab:account-settings:section:${section.id}`,
    labelKey: section.labelKey,
    contextKey: CONTEXT.accountSettings,
    path: accountSettingsSectionHref(section.id),
    keywords: ["settings", section.id, ...(ACCOUNT_SECTION_KEYWORDS[section.id] ?? [])],
  }));
}

/**
 * Inventory entity rail: `?entity=` selects one rail entry, and both the entity
 * list and each entry's title key come from the rail registry the page renders.
 * The three pseudo-workspaces carry their own surface title there, so they are
 * first-class rail entries rather than a label-convention exception.
 */
function inventoryRailRows(permissions: PermissionsValue): SectionRow[] {
  if (!surfaceAccess.inventory(permissions)) return [];
  return inventoryCategories.flatMap((category) =>
    category.entities.map((entity): SectionRow => ({
      id: `tab:inventory-resources:entity:${entity}`,
      labelKey: railEntityLabelKey(entity),
      contextKey: CONTEXT.inventoryResources,
      path: `${INVENTORY_RESOURCES_PATH}?${inventoryEntityParams(entity)}`,
      keywords: [entity, "inventory"],
      keywordKeys: [
        category.labelKey,
        ...(isPseudoInventoryRailKey(entity)
          ? []
          : [`inventory.resources.entities.${entity}.one`]),
      ],
    })),
  );
}

/** `?setting=` value of one discovery label control on the Discovery settings tab. */
function discoverySettingHref(controlId: string): string {
  const focus = new URLSearchParams({ [SETTINGS_FOCUS_PARAM]: controlId });
  return `${observabilityTabHref("discovery-settings")}&${focus.toString()}`;
}

/**
 * The fixed controls of the discovery label form. They are settings rows: the
 * destination is the Discovery settings tab plus the control id the form reveals
 * through `?setting=`. Labels only — a read-only caller sees them too, and the
 * control itself stays disabled.
 */
function discoverySettingEntries(
  permissions: PermissionsValue,
  translate: (key: string) => string,
): SearchMetadataEntry[] {
  if (!surfaceAccess.monitoring(permissions)) return [];
  return SD_LABEL_SETTING_CONTROLS.map((control) => ({
    category: "settings",
    id: `setting:discovery:${control.id}`,
    title: translate(control.titleKey),
    description: translate("observability.workflow.settings"),
    destination: { path: discoverySettingHref(control.id), settingKey: control.id },
    keywords: [
      control.id,
      "service discovery",
      "sd",
      "label",
      ...(control.helpKey ? [translate(control.helpKey)] : []),
    ],
  }));
}

/**
 * Section and inner-control rows for the current permissions, in owner order.
 * A denied destination is dropped here, so a capability change removes it on
 * the next build.
 */
export function buildSearchSections({
  permissions,
  translate,
}: SearchMetadataInput): SearchMetadataEntry[] {
  return [
    ...playbookRows(permissions),
    ...observabilityRows(permissions),
    ...accessDirectoryRows(permissions),
    ...ssoFieldRows(permissions),
    ...proxyRows(permissions),
    ...syncRows(permissions),
    ...dataflowRows(permissions),
    ...activeConnectionRows(permissions),
    ...accountSectionRows(),
    ...inventoryRailRows(permissions),
  ]
    .map((row) => toEntry(row, translate))
    .concat(discoverySettingEntries(permissions, translate));
}
