import { useMemo, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Eye } from "lucide-react";

import SurfaceCard from "@/shared/ui-shared/SurfaceCard";
import EmptyState from "@/shared/ui-shared/EmptyState";
import EntitySelect from "@/shared/ui-shared/EntitySelect";
import FormField from "@/shared/ui-shared/FormField";
import PageState from "@/shared/ui-shared/PageState";
import { Button } from "@/shared/ui-primitives/button";
import { ApiError } from "@/shared/api/client";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { CONNECTION_TARGETS_QUERY_KEY, listConnectionTargets } from "@/features/connections/api";
import HostMetricsPreviewSection from "./HostMetricsPreviewSection";

/**
 * Right-hand preview for Screen ②: pick a connection target and see the latest
 * inspector values that the current sources + metric-set assignments resolve to.
 *
 * The target list is a filtered collection: the server decides which targets
 * the caller may see, so READ CONNECTION_TARGET (any scope) gates the read. A
 * caller who may only read Monitoring gets the denied state — never a live
 * picker over targets it cannot read, and never a cached option list after the
 * server answers 403.
 */
const InspectorPreviewPanel = () => {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const [hostId, setHostId] = useState("");
  const canReadTargets = can("READ", "CONNECTION_TARGET");

  const hostsQuery = useQuery({
    queryKey: CONNECTION_TARGETS_QUERY_KEY,
    queryFn: () => listConnectionTargets(),
    enabled: canReadTargets,
    staleTime: 60_000,
  });
  // A 403 on the still-enabled read is the server refusing a decision the UI
  // believed it had (stale metadata, revocation): its cached rows must not
  // survive as selectable options or as a preview of the last selection.
  const denied =
    !canReadTargets ||
    (hostsQuery.error instanceof ApiError && hostsQuery.error.status === 403);
  const loadFailed = !denied && hostsQuery.isError;
  const hosts = useMemo(
    () => (denied ? [] : hostsQuery.data?.items ?? []),
    [denied, hostsQuery.data],
  );
  const selectedHost = denied || loadFailed ? undefined : hosts.find((h) => h.id === hostId);

  return (
    <SurfaceCard className="flex min-h-0 flex-col p-4">
      <div className="mb-3">
        <h3 className="text-sm font-semibold text-foreground">
          {t("observability.inspector.previewTitle", { defaultValue: "Inspector preview" })}
        </h3>
        <p className="text-xs text-muted-foreground">
          {t("observability.inspector.previewHint", {
            defaultValue: "Latest values for a connection target using the current configuration.",
          })}
        </p>
      </div>

      <FormField htmlFor="inspector-preview-target" label={t("observability.scope.targetLabel", { defaultValue: "Target" })} className="mb-4">
        <EntitySelect
          id="inspector-preview-target"
          value={hostId}
          onValueChange={setHostId}
          disabled={denied || loadFailed}
          placeholder={
            denied || loadFailed
              ? t("select")
              : hostsQuery.isPending
                ? t("loading", { defaultValue: "Loading…" })
                : t("observability.inspector.pickHost", { defaultValue: "Pick a connection target…" })
          }
          items={hosts.map((host) => ({ id: host.id, label: host.name }))}
        />
      </FormField>

      <div className="min-h-0 flex-1 overflow-auto">
        {denied ? (
          <PageState
            kind="error"
            title={t("accessDenied.title")}
            description={t("accessDenied.body")}
          />
        ) : loadFailed ? (
          <PageState
            kind="error"
            title={t("dataTable.errorTitle")}
            description={t("dataTable.errorDescription")}
            action={
              <Button size="sm" variant="outline" onClick={() => void hostsQuery.refetch()}>
                {t("retry")}
              </Button>
            }
          />
        ) : selectedHost ? (
          <HostMetricsPreviewSection host={{ id: selectedHost.id, name: selectedHost.name }} />
        ) : (
          <EmptyState
            icon={Eye}
            title={t("observability.inspector.noHost", { defaultValue: "No connection target selected" })}
            description={t("observability.inspector.noHostHint", {
              defaultValue: "Choose a connection target to preview its inspector metrics.",
            })}
          />
        )}
      </div>
    </SurfaceCard>
  );
};

export default InspectorPreviewPanel;
