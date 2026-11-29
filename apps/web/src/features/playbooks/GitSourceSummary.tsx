import { useLayoutEffect, useRef } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Link } from "react-router";

import { Button } from "@/shared/ui-primitives/button";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { getProjectRevision, type Project, type RevisionSelection } from "./api";
import { formatDateTime } from "./playbookPageFormat";
import { projectRevisionQueryKey } from "./projectFilesModel";
import { projectSectionHref } from "./projectRoutes";

/**
 * One canonical rendering of the Git source facts. Both the launch/job forms
 * and the immutable run identity read it, so the same four facts never acquire
 * a second layout or vocabulary.
 */
export interface GitSourceFactsProps {
  /** `current` follows the project branch, `fixed` pins one imported revision. */
  mode: RevisionSelection["kind"];
  /** Project branch or ref; the row is omitted when the owner has no such fact. */
  reference?: string;
  /** `undefined` hides the row, `null` renders the unavailable state. */
  commit?: string | null;
  commitLoading?: boolean;
  /** `undefined` hides the row. */
  revisionId?: string | null;
  treeSha256?: string;
  imageDigest?: string;
  /** `undefined` hides the row, `null` renders the missing-sync state. */
  syncedAt?: string | null;
  syncLoading?: boolean;
  /** Why an absent sync time is absent: unreadable or never synchronized. */
  syncMissing?: "unavailable" | "notSynced";
}

export function GitSourceFacts({
  mode,
  reference,
  commit,
  commitLoading = false,
  revisionId,
  treeSha256,
  imageDigest,
  syncedAt,
  syncLoading = false,
  syncMissing = "unavailable",
}: Readonly<GitSourceFactsProps>) {
  const { t } = useTranslation();
  return <dl className="grid min-w-0 gap-2 sm:grid-cols-2">
    <div className="min-w-0"><dt className="text-muted-foreground">{t("playbooks.gitSource.mode")}</dt><dd>{t(mode === "fixed" ? "playbooks.gitSource.pin" : "playbooks.gitSource.follow")}</dd></div>
    {reference !== undefined && <div className="min-w-0"><dt className="text-muted-foreground">{t("playbooks.gitSource.reference")}</dt><dd className="break-all font-mono">{reference}</dd></div>}
    {commit !== undefined && <div className="min-w-0 sm:col-span-2"><dt className="text-muted-foreground">{t("playbooks.gitSource.commit")}</dt><dd className="break-all font-mono">{commit ?? t(commitLoading ? "playbooks.gitSource.loading" : "playbooks.gitSource.unavailable")}</dd></div>}
    {revisionId && <div className="min-w-0 sm:col-span-2"><dt className="text-muted-foreground">{t("playbooks.launchDraft.revision")}</dt><dd className="break-all font-mono">{revisionId}</dd></div>}
    {treeSha256 && <div className="min-w-0 sm:col-span-2"><dt className="text-muted-foreground">{t("playbooks.gitSource.treeDigest")}</dt><dd className="break-all font-mono">{treeSha256}</dd></div>}
    {imageDigest && <div className="min-w-0 sm:col-span-2"><dt className="text-muted-foreground">{t("playbooks.gitSource.imageDigest")}</dt><dd className="break-all font-mono">{imageDigest}</dd></div>}
    {syncedAt !== undefined && <div className="min-w-0 sm:col-span-2"><dt className="text-muted-foreground">{t("playbooks.gitSource.lastSync")}</dt><dd>{syncedAt ? <time dateTime={syncedAt}>{formatDateTime(syncedAt)}</time> : t(syncLoading ? "playbooks.gitSource.loading" : syncMissing === "notSynced" ? "playbooks.gitSource.notSynced" : "playbooks.gitSource.unavailable")}</dd></div>}
  </dl>;
}

export function GitSourceSummary({ project, selection, disabled = false }: Readonly<{
  project: Project;
  selection: RevisionSelection;
  disabled?: boolean;
}>) {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const revisionId = selection.kind === "fixed" ? selection.revision_id : project.current_revision_id ?? "";
  const currentId = project.current_revision_id ?? "";
  // The server requires both project and project-revision READ for the revision
  // facts (playbooks.rs:1133-1147). The project and revision id come from the
  // parent; the commit and sync time stay masked and unfetched without both.
  const canReadRevision = can("READ", "PLAYBOOK_PROJECT") && can("READ", "PLAYBOOK_PROJECT_REVISION");
  // Mask whenever a revision fact could be shown: the selected id or the
  // project's current revision. An empty pinned draft must not expose the
  // current sync time merely because the draft id is empty.
  const restricted = !canReadRevision && Boolean(revisionId || currentId);
  // A stale click must not issue the protected request: React Query's `enabled`
  // does not stop an explicit refetch, so the handler reads the live grant. The
  // ref is updated before paint, ahead of any user event.
  const canReadRevisionRef = useRef(canReadRevision);
  useLayoutEffect(() => {
    canReadRevisionRef.current = canReadRevision;
  }, [canReadRevision]);
  const selected = useQuery({
    queryKey: projectRevisionQueryKey(project.id, revisionId),
    queryFn: () => getProjectRevision(project.id, revisionId),
    enabled: Boolean(revisionId) && canReadRevision,
    staleTime: Infinity,
    retry: false,
  });
  const current = useQuery({
    queryKey: projectRevisionQueryKey(project.id, currentId),
    queryFn: () => getProjectRevision(project.id, currentId),
    enabled: Boolean(currentId) && canReadRevision,
    staleTime: Infinity,
    retry: false,
  });
  const revision = selected.data?.project_id === project.id && selected.data.revision_id === revisionId ? selected.data : undefined;
  const latest = current.data?.project_id === project.id && current.data.revision_id === currentId ? current.data : undefined;
  const selectedUnavailable = !restricted && Boolean(revisionId) && !selected.isLoading && !revision?.source_commit_oid;

  return <section aria-label={t("playbooks.gitSource.title")} className="flex min-w-0 flex-col gap-2 text-sm">
    <GitSourceFacts
      mode={selection.kind}
      reference={project.source.kind === "git" ? project.source.reference : undefined}
      commit={restricted ? undefined : revision?.source_commit_oid ?? null}
      commitLoading={selected.isLoading}
      revisionId={revisionId || null}
      syncedAt={restricted ? undefined : latest?.source_commit_oid ? latest.created_at : null}
      syncLoading={current.isLoading}
      syncMissing={currentId ? "unavailable" : "notSynced"}
    />
    <p className="text-muted-foreground">{t(selection.kind === "fixed" ? "playbooks.gitSource.pinHint" : "playbooks.gitSource.followHint")}</p>
    {restricted && <p role="status" className="text-status-warning">{t("playbooks.gitSource.revisionRestricted")}</p>}
    {selectedUnavailable && <p role="alert" className="text-status-warning">{t("playbooks.gitSource.selectedUnavailable")}</p>}
    {!currentId && <p role="status" className="text-status-warning">{t("playbooks.gitSource.syncRequired")}</p>}
    {!disabled && <div className="flex flex-wrap gap-2">
      <Button asChild variant="outline" size="sm"><Link to={projectSectionHref(project.id, "source")}>{t("playbooks.gitSource.openProject")}</Link></Button>
      {!restricted && (selected.isError || current.isError) && <Button type="button" variant="outline" size="sm" onClick={() => {
        if (!canReadRevisionRef.current) return;
        if (selected.isError) void selected.refetch();
        if (current.isError && currentId !== revisionId) void current.refetch();
      }}>{t("retry")}</Button>}
    </div>}
  </section>;
}
