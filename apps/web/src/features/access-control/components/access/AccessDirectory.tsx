import { useTranslation } from "react-i18next";
import { useSearchParams } from "react-router";
import SectionLinks from "@/shared/ui-shared/SectionLinks";
import { usePermissions } from "@/shared/auth/permissionsContext";
import AccessUsers from "./AccessUsers";
import AccessGroups from "./AccessGroups";
import AccessRoles from "./AccessRoles";
import AccessGrants from "./AccessGrants";
import { AccessCollectionBoundary } from "./AccessCollectionBoundary";
import {
  accessDirectorySection,
  accessDirectorySectionHref,
  visibleAccessDirectorySections,
  type AccessDirectorySection,
} from "@/features/access-control/accessDirectorySections";

interface AccessDirectoryProps {
  /** Section resolved from a legacy ?tab=roles/groups/grants by the workspace;
      used as a fallback when the URL carries no explicit ?section=. */
  initialSection?: AccessDirectorySection;
}

/**
 * The "Directory" tab: identity vocabulary (Users, Groups), reusable bundle
 * names (Roles), and role activation (Grants) — separated from the rules so the
 * Access Rules view stays calm. Renders the existing components verbatim (same
 * tableIds, CRUD, capability gating). The active section is derived from the URL
 * (?section=) so deep-links, the sidebar, and the back button stay in sync;
 * sections the caller can't read are hidden (mirrors the workspace tab gating).
 *
 * The section list, its label keys and its collection gates come from
 * `accessDirectorySections`, the same module the GlobalSearch metadata reads.
 */
const AccessDirectory = ({ initialSection = "users" }: AccessDirectoryProps) => {
  const { t } = useTranslation();
  const permissions = usePermissions();
  const [searchParams] = useSearchParams();

  const sections = visibleAccessDirectorySections(permissions);

  // URL is the source of truth; fall back to the workspace-resolved legacy
  // section, then the first section the caller can actually read.
  const requested =
    accessDirectorySection(searchParams.get("section"))?.id ?? initialSection;
  const section = sections.some((candidate) => candidate.id === requested)
    ? requested
    : (sections[0]?.id ?? "users");

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <SectionLinks
        label={t("accessControl.tabs.directory")}
        activeValue={section}
        items={sections.map((candidate) => ({
          value: candidate.id,
          label: t(candidate.labelKey),
          icon: candidate.icon,
          to: accessDirectorySectionHref(candidate.id),
        }))}
      />
      {section === "users" && <AccessCollectionBoundary collection="users"><AccessUsers /></AccessCollectionBoundary>}
      {section === "groups" && <AccessCollectionBoundary collection="groups"><AccessGroups /></AccessCollectionBoundary>}
      {section === "roles" && <AccessCollectionBoundary collection="roles"><AccessRoles /></AccessCollectionBoundary>}
      {section === "grants" && <AccessCollectionBoundary collection="grants"><AccessGrants /></AccessCollectionBoundary>}
    </div>
  );
};

export default AccessDirectory;
