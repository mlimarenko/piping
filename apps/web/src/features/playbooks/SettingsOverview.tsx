import { useTranslation } from "react-i18next";
import { Link } from "react-router";
import SurfaceCard, { SurfaceCardContent, SurfaceCardHeader } from "@/shared/ui-shared/SurfaceCard";
import { Button } from "@/shared/ui-primitives/button";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { PLAYBOOK_SETTINGS_TABS, PLAYBOOK_TABS, type PlaybookSettingsTab } from "./playbookNavigation";

/**
 * Card copy per settings surface. The card set, its routes and its gates come
 * from `PLAYBOOK_TABS`, so a surface the caller may not open renders no card and
 * no link — the same entry-scoped decision as the tab strip and the routed page.
 */
const SURFACE_COPY: Readonly<Record<PlaybookSettingsTab, { titleKey: string; purposeKey: string }>> = {
  "execution-environments": { titleKey: "playbooks.page.executionEnvironments.title", purposeKey: "playbooks.page.settingsOverview.surfaces.executionEnvironments" },
  "target-sets": { titleKey: "playbooks.page.targetSets.title", purposeKey: "playbooks.page.settingsOverview.surfaces.targetSets" },
  assignments: { titleKey: "playbooks.page.assignments.title", purposeKey: "playbooks.page.settingsOverview.surfaces.assignments" },
  "service-principals": { titleKey: "playbooks.page.servicePrincipals.title", purposeKey: "playbooks.page.settingsOverview.surfaces.servicePrincipals" },
};

/** One navigation entry per settings surface; this page owns no lists and no counters. */
export function SettingsOverview() {
  const { t } = useTranslation();
  const permissions = usePermissions();
  const surfaces = PLAYBOOK_SETTINGS_TABS.flatMap((tab) => {
    const definition = PLAYBOOK_TABS.find((candidate) => candidate.tab === tab);
    return definition?.gate(permissions) ? [definition] : [];
  });
  // No readable surface means no overview at all: an empty landmark with four
  // "no access" cards would still advertise surfaces the caller cannot open.
  if (surfaces.length === 0) return null;
  return <section aria-label={t("playbooks.page.settings")} className="grid min-w-0 gap-4 md:grid-cols-2">
    {surfaces.map(surface => {
      const copy = SURFACE_COPY[surface.tab as PlaybookSettingsTab];
      const title = t(copy.titleKey);
      return <SurfaceCard key={surface.tab}>
        <SurfaceCardHeader title={title} description={t(copy.purposeKey)} />
        <SurfaceCardContent>
          <Button asChild variant="outline" size="sm"><Link to={surface.route} aria-label={t("playbooks.page.settingsOverview.openSurface", { name: title })}>{t("playbooks.page.settingsOverview.open")}</Link></Button>
        </SurfaceCardContent>
      </SurfaceCard>;
    })}
  </section>;
}
