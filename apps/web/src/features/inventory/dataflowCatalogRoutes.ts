import type { DataflowView } from "./dataflowVisualization";

export const DATAFLOW_CATALOG_ROUTES = {
  flows: "/inventory/dataflows",
  applications: "/inventory/dataflows/applications",
  groups: "/inventory/dataflows/groups",
  addressGroups: "/inventory/dataflows/address-groups",
} as const;

export type DataflowCatalogSection = keyof typeof DATAFLOW_CATALOG_ROUTES;

export interface DataflowCatalogSectionDefinition {
  readonly section: DataflowCatalogSection;
  /** Existing i18n key rendered by the catalog navigation and search type options. */
  readonly labelKey: string;
}

/**
 * Canonical catalog order and labels.
 *
 * The Dataflow catalog navigation and the inventory search type options both
 * consume this list, so a section's human label is declared once next to its
 * route owner instead of being repeated as a local nav table or a fallback
 * token.
 */
export const DATAFLOW_CATALOG_SECTIONS: readonly DataflowCatalogSectionDefinition[] = [
  { section: "flows", labelKey: "dataflows.catalogFlows" },
  { section: "applications", labelKey: "dataflows.catalogApplications" },
  { section: "groups", labelKey: "dataflows.catalogGroups" },
  { section: "addressGroups", labelKey: "dataflows.catalogAddressGroups" },
];

/** Existing i18n label key for one catalog section; unknown sections fail closed. */
export function dataflowCatalogLabelKey(section: DataflowCatalogSection): string {
  const definition = DATAFLOW_CATALOG_SECTIONS.find((item) => item.section === section);
  if (!definition) throw new Error(`Unknown dataflow catalog section "${section}"`);
  return definition.labelKey;
}

/**
 * `/inventory/dataflows/<id>/edit` (and the catalog sub-lists) — the edit route
 * `App.tsx` mounts for each catalog section. Callers pass the section their
 * record belongs to; the base path stays owned by {@link DATAFLOW_CATALOG_ROUTES}.
 */
export function dataflowCatalogEditPath(section: DataflowCatalogSection, id: string): string {
  return `${DATAFLOW_CATALOG_ROUTES[section]}/${encodeURIComponent(id)}/edit`;
}

export function dataflowCatalogSection(pathname: string): DataflowCatalogSection {  if (pathname === DATAFLOW_CATALOG_ROUTES.applications || pathname.startsWith(`${DATAFLOW_CATALOG_ROUTES.applications}/`)) return "applications";
  if (pathname === DATAFLOW_CATALOG_ROUTES.groups || pathname.startsWith(`${DATAFLOW_CATALOG_ROUTES.groups}/`)) return "groups";
  if (pathname === DATAFLOW_CATALOG_ROUTES.addressGroups || pathname.startsWith(`${DATAFLOW_CATALOG_ROUTES.addressGroups}/`)) return "addressGroups";
  return "flows";
}

/**
 * Inner views of the flows list, selected by `?view=`. The view switch and the
 * GlobalSearch metadata read this list, so a view id and its label key have one
 * owner.
 */
export const DATAFLOW_VIEW_MODES = [
  { view: "topology", labelKey: "dataflows.topologyView" },
  { view: "list", labelKey: "dataflows.listView" },
] as const satisfies readonly { view: DataflowView; labelKey: string }[];

/** Resolves `?view=`; anything else is the topology diagram. */
export function dataflowView(value: string | null | undefined): DataflowView {
  return DATAFLOW_VIEW_MODES.find((mode) => mode.view === value)?.view ?? "topology";
}

/** Clean href of one view on the flows list, for a fresh navigation. */
export function dataflowViewHref(view: DataflowView): string {
  const params = new URLSearchParams({ view });
  return `${DATAFLOW_CATALOG_ROUTES.flows}?${params.toString()}`;
}
