/**
 * Public documentation routes for the automation surfaces.
 *
 * The slugs are the wiki page slugs published under `https://piping.space/docs`.
 * One owner for the URL shape: every section and inline help link resolves
 * through `automationDocUrl`, so a renamed page does not leave a stale
 * hard-coded link in the UI.
 */
export const AUTOMATION_DOCS_BASE = "https://piping.space/docs";

export type AutomationDocSlug =
  | "automation"
  | "repositories"
  | "jobs-and-runs"
  | "targets"
  | "schedules"
  | "playbook-schema"
  | "playbook-runtime"
  | "ansible-cli"
  | "playbook-api"
  | "secrets";

const russianAnchors = {
  results: "результат",
  "execution-environments": "среды-выполнения",
  "launch-checks": "проверки-перед-запуском",
  assignments: "назначения",
} as const;

export type AutomationDocHash = keyof typeof russianAnchors;

export function automationDocUrl(language: string | undefined, slug: AutomationDocSlug, hash?: AutomationDocHash): string {
  const russian = language === "ru";
  const base = russian ? AUTOMATION_DOCS_BASE : "https://piping.space/en/docs";
  const anchor = hash && (russian ? russianAnchors[hash] : hash);
  return `${base}/${slug}${anchor ? `#${anchor}` : ""}`;
}
