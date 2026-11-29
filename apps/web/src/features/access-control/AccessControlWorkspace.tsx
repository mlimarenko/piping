import { Shield, FileCheck, Users, Lock } from "lucide-react";
import { Navigate, useSearchParams } from "react-router";
import { useTranslation } from "react-i18next";
import PageChrome from "@/shared/ui-shared/PageChrome";
import SectionLinks from "@/shared/ui-shared/SectionLinks";
import AccessRules from "@/features/access-control/components/access/AccessRules";
import AccessDirectory from "@/features/access-control/components/access/AccessDirectory";
import AccessSSO from "@/features/access-control/components/access/AccessSSO";
import { AccessDataProvider } from "@/features/access-control/components/access/AccessDataContext";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { AccessDenied, RequireCapability } from "@/shared/auth/permissions";
import { surfaceAccess } from "@/app/access";
import { AccessCollectionBoundary } from "./components/access/AccessCollectionBoundary";
import {
  accessControlTab,
  accessDirectorySection,
  accessDirectorySectionHref,
  visibleAccessControlTabs,
  type AccessControlTab,
  type AccessDirectorySection,
} from "./accessDirectorySections";

interface Resolved {
  tab: AccessControlTab;
  initialSection: AccessDirectorySection;
}

/**
 * Resolve the surface from the canonical query params — exactly the values the
 * app itself produces (sidebar links, Roles → "View rules"):
 *   ?tab=access|directory|sso, ?section=<directory section>.
 * Anything else falls back to the Access Rules tab.
 */
function resolveTab(rawTab: string | null, rawSection: string | null): Resolved {
  const tab = accessControlTab(rawTab);
  if (tab === "sso") {
    return { tab: "sso", initialSection: "users" };
  }
  if (tab === "directory") {
    return {
      tab: "directory",
      initialSection: accessDirectorySection(rawSection)?.id ?? "users",
    };
  }
  return { tab: "access", initialSection: "users" };
}

const AccessControlWorkspace = () => {
  const { t } = useTranslation();
  const permissions = usePermissions();
  const [searchParams] = useSearchParams();
  const resolved = resolveTab(
    searchParams.get("tab"),
    searchParams.get("section"),
  );

  if (resolved.tab === "sso") {
    return (
      <RequireCapability check={surfaceAccess.sso}>
        <div className="flex min-w-0 flex-col gap-4">
          <PageChrome title={t("accessControl.sso.title")} icon={Lock} />
          <AccessSSO />
        </div>
      </RequireCapability>
    );
  }

  // Only surface tabs the caller can read (mirrors the sidebar gating), so a
  // partial-capability admin never lands on a tab that 403s on every fetch.
  const visibleTabs = visibleAccessControlTabs(permissions);
  const tabConfig = [
    { key: "access" as const, label: t("accessControl.tabs.access"), icon: FileCheck },
    { key: "directory" as const, label: t("accessControl.tabs.directory"), icon: Users },
  ].filter((x) => visibleTabs.includes(x.key));

  const firstTab = tabConfig[0];
  if (!firstTab) {
    return surfaceAccess.sso(permissions)
      ? <Navigate to="/access-control?tab=sso" replace />
      : <AccessDenied />;
  }

  const activeTab = tabConfig.some((x) => x.key === resolved.tab)
    ? resolved.tab
    : firstTab.key;

  return (
    <AccessDataProvider>
      <div className="flex min-w-0 flex-col gap-4">
        <PageChrome
          title={t("accessControl.title")}
          icon={Shield}
          description={t("accessControl.description")}
        />

        <div className="flex min-w-0 flex-col gap-4">
          <SectionLinks label={t("accessControl.title")} activeValue={activeTab} items={tabConfig.map((x) => ({ value: x.key, label: x.label, icon: x.icon, to: x.key === "directory" ? accessDirectorySectionHref(resolved.initialSection) : `/access-control?tab=${x.key}` }))} />

          {activeTab === "access" && <AccessCollectionBoundary collection="policies"><AccessRules /></AccessCollectionBoundary>}
          {activeTab === "directory" && <AccessDirectory initialSection={resolved.initialSection} />}
        </div>
      </div>
    </AccessDataProvider>
  );
};

export default AccessControlWorkspace;
