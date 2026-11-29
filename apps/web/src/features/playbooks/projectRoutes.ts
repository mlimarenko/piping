import { PLAYBOOK_TAB_ROUTES } from "@/features/playbooks/playbookNavigation";

/**
 * Canonical sections of one project's workspace. `ProjectFilesPage` renders the
 * strip and the GlobalSearch metadata names the same sections, so the section
 * ids and their label keys have one owner.
 *
 * Every section is scoped to a concrete project: the route carries the project
 * id, and no parameterised route exists for an unknown one.
 */
export const PROJECT_WORKSPACE_SECTIONS = [
  { section: "files", labelKey: "playbooks.page.projects.workspace.files" },
  { section: "jobs", labelKey: "playbooks.page.projects.workspace.jobs" },
  { section: "source", labelKey: "playbooks.page.projects.workspace.source" },
  { section: "settings", labelKey: "playbooks.page.projects.workspace.settings" },
] as const;

export type ProjectWorkspaceSection = (typeof PROJECT_WORKSPACE_SECTIONS)[number]["section"];

/** Relative href to a project's file editor. */
export function projectFilesHref(id: string): string {
  return projectSectionHref(id, "files");
}

export function projectSectionHref(id: string, section: ProjectWorkspaceSection): string {
  return `${PLAYBOOK_TAB_ROUTES.projects}/${encodeURIComponent(id)}/${section}`;
}
