import type { ReactNode } from "react";
import { Link, useParams } from "react-router";
import { useTranslation } from "react-i18next";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeft, Eye, Link2, Pencil, Trash2 } from "lucide-react";

import { useApiMutation } from "@/shared/api/hooks";
import { usePermissions } from "@/shared/auth/permissionsContext";
import EntityDetail from "@/shared/ui-shared/EntityDetail";
import PageChrome from "@/shared/ui-shared/PageChrome";
import PageState from "@/shared/ui-shared/PageState";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import {
  deleteStaticTargetGroup,
  getStaticTargetGroup,
  previewStaticTargetGroup,
  type StaticTargetGroupDetail,
  type StaticTargetGroupPreviewResponse,
  type StaticTargetGroupRequest,
  type StaticTargetItem,
} from "@/features/observability/api";
import SdTargetGroups from "./SdTargetGroups";
import { STATIC_TARGET_GROUPS_KEY, SERVICE_DISCOVERY_PREVIEW_KEY, staticTargetGroupKey } from "./keys";
import { useObservabilityEntityDelete } from "./useObservabilityEntityDelete";
import {
  OBSERVABILITY_ENTITY_ROUTES,
  observabilityEditHref,
  observabilityListHref,
} from "./observabilityRoutes";

const { base, view } = OBSERVABILITY_ENTITY_ROUTES.externalTargets;

function previewRequest(detail: StaticTargetGroupDetail): StaticTargetGroupRequest {
  const group = detail.group;
  return {
    name: group.name,
    slug: group.slug,
    exporter_id: group.exporter_id,
    description: group.description ?? null,
    owner: group.owner ?? null,
    scheme: group.scheme,
    default_port: group.default_port ?? null,
    metrics_path: group.metrics_path,
    job: group.job ?? null,
    labels: group.labels ?? {},
    enabled: group.enabled,
    targets: detail.targets.map((target) => ({
      address: target.address,
      labels: target.labels ?? undefined,
      enabled: target.enabled,
    })),
  };
}

function labelsText(labels: unknown): string {
  return labels && typeof labels === "object" && Object.keys(labels).length
    ? JSON.stringify(labels, null, 2)
    : "—";
}

/**
 * Read-only route `/observability/external-targets/:id`: the group, its ordered
 * targets and the targets it would render, without touching the inventory.
 */
export default function ExternalTargetDetail() {
  const { id } = useParams();
  const { t } = useTranslation();
  const qc = useQueryClient();
  const { can } = usePermissions();
  const query = useQuery({
    queryKey: staticTargetGroupKey(id ?? "missing"),
    queryFn: () => getStaticTargetGroup(id!),
    enabled: !!id,
  });
  const listHref = observabilityListHref(view);
  const { deleteError, isDeleting, deleteConfirm } = useObservabilityEntityDelete({
    deleteFn: deleteStaticTargetGroup,
    invalidate: () => {
      void qc.invalidateQueries({ queryKey: STATIC_TARGET_GROUPS_KEY });
      void qc.invalidateQueries({ queryKey: SERVICE_DISCOVERY_PREVIEW_KEY });
    },
    listHref,
  });
  const preview = useApiMutation<StaticTargetGroupPreviewResponse, StaticTargetGroupRequest>({
    mutationFn: (body) => previewStaticTargetGroup(body),
  });

  const renderState = (content: ReactNode) => (
    <>
      <PageChrome
        title={t("observability.title")}
        icon={Link2}
        actions={
          <Button asChild variant="ghost">
            <Link to={listHref}>
              <ArrowLeft className="size-4" />
              {t("back")}
            </Link>
          </Button>
        }
      />
      {content}
    </>
  );
  if (query.isPending) return renderState(<PageState kind="loading" title={t("loading")} />);
  if (query.isError) {
    return renderState(
      <PageState
        kind="error"
        title={t("observability.entityLoadFailed")}
        action={
          <Button variant="outline" onClick={() => { void query.refetch(); }}>
            {t("retry")}
          </Button>
        }
      />,
    );
  }

  const detail = query.data?.group ? query.data : null;
  if (!detail) return renderState(<PageState kind="empty" title={t("observability.entityNotFound")} />);

  const group = detail.group;
  const targets: StaticTargetItem[] = [...detail.targets].sort(
    (left, right) => left.sort_order - right.sort_order,
  );
  const previewError = preview.error;

  return (
    <EntityDetail
      icon={Link2}
      title={group.name}
      description={group.slug}
      backHref={listHref}
      status={{
        tone: group.enabled ? "positive" : "neutral",
        label: t(group.enabled ? "enabled" : "disabled"),
      }}
      error={deleteError}
      fields={[
        { label: t("observability.sd.exporter", { defaultValue: "Exporter" }), value: `${group.exporter_name} (${group.exporter_slug})` },
        { label: t("observability.externalTargets.owner", { defaultValue: "Owner" }), value: group.owner ?? "—" },
        { label: t("description", { defaultValue: "Description" }), value: group.description ?? "—" },
        { label: t("observability.sd.scheme", { defaultValue: "Scheme" }), value: group.scheme },
        {
          label: t("observability.externalTargets.defaultPort", { defaultValue: "Default port (optional)" }),
          value: group.default_port != null ? String(group.default_port) : "—",
        },
        { label: t("observability.sd.metricsPath", { defaultValue: "Metrics path" }), value: <span className="break-all font-mono">{group.metrics_path}</span> },
        { label: t("observability.externalTargets.job", { defaultValue: "Job (optional)" }), value: group.job ?? "—" },
        { label: t("observability.sd.labels", { defaultValue: "Labels (JSON object)" }), value: <pre className="whitespace-pre-wrap break-all font-mono text-xs">{labelsText(group.labels)}</pre> },
      ]}
      actions={[
        {
          key: "edit",
          label: t("edit"),
          icon: Pencil,
          href: observabilityEditHref(base, group.id),
          allowed: can("UPDATE", "MONITORING"),
        },
        {
          key: "delete",
          label: t("delete"),
          icon: Trash2,
          variant: "outline",
          allowed: can("DELETE", "MONITORING"),
          disabled: isDeleting,
          confirm: deleteConfirm(group.name, group.id),
        },
      ]}
    >
      <div className="mt-4 grid gap-3 border-t border-border pt-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div>
            <h2 className="text-sm font-semibold text-foreground">
              {t("observability.externalTargets.targets", { defaultValue: "Targets" })}
            </h2>
            <p className="text-xs text-muted-foreground">
              {t("observability.externalTargets.inventoryCallout", {
                defaultValue:
                  "These endpoints are typed in by hand. They are not inventory hosts: no host, site, role or tenant labels are added, and nothing is resolved from the inventory.",
              })}
            </p>
          </div>
          <Button
            variant="outline"
            className="gap-1.5"
            disabled={preview.isPending}
            onClick={() => preview.mutate(previewRequest(detail))}
          >
            <Eye className="size-4" />
            {t("observability.externalTargets.preview", { defaultValue: "Preview" })}
          </Button>
        </div>

        {targets.length === 0 ? (
          <p className="rounded-md border border-dashed border-border bg-background p-3 text-xs text-muted-foreground">
            {t("observability.externalTargets.noTargets", {
              defaultValue: "This group has no targets.",
            })}
          </p>
        ) : (
          <ul className="grid gap-2">
            {targets.map((target) => (
              <li
                key={target.id}
                className="flex flex-wrap items-center gap-2 rounded-md border border-border bg-background px-3 py-2"
              >
                <code className="min-w-0 flex-1 break-all font-mono text-xs text-foreground">
                  {target.address}
                </code>
                <Badge
                  variant={target.enabled ? "status-active" : "outline"}
                  className="rounded-md text-xs"
                >
                  {target.enabled
                    ? t("observability.on", { defaultValue: "On" })
                    : t("observability.off", { defaultValue: "Off" })}
                </Badge>
                {Object.entries(
                  target.labels && typeof target.labels === "object"
                    ? (target.labels as Record<string, string>)
                    : {},
                )
                  .sort(([a], [b]) => a.localeCompare(b))
                  .map(([key, value]) => (
                    <Badge
                      key={key}
                      variant="secondary"
                      className="max-w-full whitespace-normal break-all rounded-md text-xs"
                    >
                      {key}: {value}
                    </Badge>
                  ))}
              </li>
            ))}
          </ul>
        )}

        {previewError && (
          <p role="alert" className="text-xs text-status-negative">
            {t("observability.externalTargets.previewFailed", { defaultValue: "Preview failed" })}
            : {previewError.message}
          </p>
        )}
        {preview.data && (
          <div className="grid gap-2">
            <p className="text-xs text-muted-foreground">
              {t("observability.targetsCount", {
                count: preview.data.targets_count,
                defaultValue: `${preview.data.targets_count} targets`,
              })}
            </p>
            <div className="max-h-[26rem] overflow-auto rounded-md border border-border">
              <SdTargetGroups groups={preview.data.groups} />
            </div>
          </div>
        )}
      </div>
    </EntityDetail>
  );
}
