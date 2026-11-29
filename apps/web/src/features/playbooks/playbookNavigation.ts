import { surfaceAccess } from "@/app/access";
import type { CapabilityCheck, PermissionsValue } from "@/shared/auth/permissionsContext";

export type PlaybooksTab =
  | "projects"
  | "job-templates"
  | "settings"
  | "execution-environments"
  | "target-sets"
  | "assignments"
  | "service-principals"
  | "schedules"
  | "runs";

export const PLAYBOOK_TAB_ROUTES: Record<PlaybooksTab, string> = {
  projects: "/playbooks/projects",
  "job-templates": "/playbooks/jobs",
  settings: "/playbooks/settings",
  "execution-environments": "/playbooks/settings/execution-environments",
  "target-sets": "/playbooks/settings/target-sets",
  assignments: "/playbooks/settings/assignments",
  "service-principals": "/playbooks/settings/service-principals",
  schedules: "/playbooks/schedules",
  runs: "/playbooks/runs",
};

/** The settings surfaces below the Settings tab. */
export const PLAYBOOK_SETTINGS_TABS = [
  "execution-environments",
  "target-sets",
  "assignments",
  "service-principals",
] as const;
export type PlaybookSettingsTab = (typeof PLAYBOOK_SETTINGS_TABS)[number];

/** The Settings tab and its surfaces form one settings section in the top row. */
export function isPlaybookSettingsTab(
  tab: PlaybooksTab,
): tab is PlaybookSettingsTab | "settings" {
  return (
    tab === "settings" ||
    (PLAYBOOK_SETTINGS_TABS as readonly PlaybooksTab[]).includes(tab)
  );
}

export interface PlaybookTabDefinition {
  tab: PlaybooksTab;
  /** Canonical route: the tab is selected by the path, not a query parameter. */
  route: string;
  labelKey: string;
  /** Fixed-surface entry gate; the setup pill, the tab strip and search share it. */
  gate: CapabilityCheck;
}

/**
 * The tabs below the Settings tab. Each takes its own fixed-surface entry gate
 * from `surfaceAccess`, the same predicate `app/navigation.ts` uses for the
 * setup pill.
 */
const PLAYBOOK_SURFACE_TABS: readonly Omit<PlaybookTabDefinition, "route">[] = [
  { tab: "projects", labelKey: "navItems.projects", gate: surfaceAccess.playbookProjects },
  { tab: "job-templates", labelKey: "navItems.jobTemplates", gate: surfaceAccess.playbookJobTemplates },
  { tab: "execution-environments", labelKey: "navItems.executionEnvironments", gate: surfaceAccess.playbookExecutionEnvironments },
  { tab: "target-sets", labelKey: "navItems.targetSets", gate: surfaceAccess.playbookTargetSets },
  { tab: "assignments", labelKey: "playbooks.page.assignments.title", gate: surfaceAccess.playbookAssignments },
  { tab: "service-principals", labelKey: "navItems.servicePrincipals", gate: surfaceAccess.playbookServicePrincipals },
  { tab: "schedules", labelKey: "navItems.schedules", gate: surfaceAccess.playbookSchedules },
  { tab: "runs", labelKey: "navItems.runs", gate: surfaceAccess.playbookRuns },
];

/** The Settings tab exists while any of its four surfaces is readable. */
const settingsTabVisible: CapabilityCheck = (permissions) =>
  PLAYBOOK_SURFACE_TABS.some(
    ({ tab, gate }) =>
      PLAYBOOK_SETTINGS_TABS.some((settingsTab) => settingsTab === tab) && gate(permissions),
  );

/** Every tab of the Playbooks shell, with its route, label key and entry gate. */
export const PLAYBOOK_TABS: readonly PlaybookTabDefinition[] = [
  ...PLAYBOOK_SURFACE_TABS.map((definition) => ({
    ...definition,
    route: PLAYBOOK_TAB_ROUTES[definition.tab],
  })),
  { tab: "settings", route: PLAYBOOK_TAB_ROUTES.settings, labelKey: "playbooks.page.settings", gate: settingsTabVisible },
];

/** Entry gate of the Settings tab itself: the routed page and the overview use it. */
export const playbookSettingsTabGate: CapabilityCheck = settingsTabVisible;

/**
 * Tabs the caller may open. The tab strip renders this list and the search
 * metadata projects it, so a tab never appears in one place and not the other.
 */
export function visiblePlaybookTabs(permissions: PermissionsValue): PlaybookTabDefinition[] {
  return PLAYBOOK_TABS.filter((definition) => definition.gate(permissions));
}

export function playbooksTabFromPath(
  pathname: string,
  fallback: PlaybooksTab = "projects",
): PlaybooksTab {
  for (const [tab, path] of Object.entries(PLAYBOOK_TAB_ROUTES) as Array<
    [PlaybooksTab, string]
  >) {
    if (pathname === path) return tab;
  }
  return fallback;
}

/**
 * Sole builder/parser for the Runs-tab deep-link contract:
 *
 *   /playbooks/runs?group=<runGroupId>&name=<playbookName>
 *
 * Opening this URL selects the Runs tab and opens that group's RunDetailPanel
 * `name` is carried in the URL — not re-resolved on the target page — because the caller
 * (a Connections playbook tab) already knows it.
 */
export const PLAYBOOK_RUN_GROUP_PARAM = "group";
export const PLAYBOOK_RUN_GROUP_NAME_PARAM = "name";
/** Row-selection parameter for one run inside the already-loaded group. */
export const PLAYBOOK_RUN_PARAM = "run";

/** Relative href to the Runs tab, focused on a specific run group. */
export function playbookRunGroupHref(groupId: string, playbookName: string): string {
  const params = new URLSearchParams({
    [PLAYBOOK_RUN_GROUP_PARAM]: groupId,
    [PLAYBOOK_RUN_GROUP_NAME_PARAM]: playbookName,
  });
  return `${PLAYBOOK_TAB_ROUTES.runs}?${params.toString()}`;
}

/**
 * Runs-tab href for one run: the group supplies the readable history surface,
 * and `run` selects the already-loaded row. The run id never needs its own
 * lookup route or a separate detail page.
 */
export function playbookRunHref(
  groupId: string,
  playbookName: string,
  runId: string,
): string {
  const params = new URLSearchParams({
    [PLAYBOOK_RUN_GROUP_PARAM]: groupId,
    [PLAYBOOK_RUN_GROUP_NAME_PARAM]: playbookName,
    [PLAYBOOK_RUN_PARAM]: runId,
  });
  return `${PLAYBOOK_TAB_ROUTES.runs}?${params.toString()}`;
}

/**
 * Sole builder/parser for the target-set preview deep link:
 *
 *   /playbooks/settings/target-sets?targetSet=<id>
 *
 * The launch dialog links here so the operator can review the full resolved
 * composition the run will use.
 */
export const PLAYBOOK_TARGET_SET_PARAM = "targetSet";

export function playbookTargetSetPreviewHref(targetSetId: string): string {
  const params = new URLSearchParams({ [PLAYBOOK_TARGET_SET_PARAM]: targetSetId });
  return `${PLAYBOOK_TAB_ROUTES["target-sets"]}?${params.toString()}`;
}
