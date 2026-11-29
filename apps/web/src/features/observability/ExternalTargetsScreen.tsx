import { useMemo, useState } from "react";
import { Link } from "react-router";
import { useTranslation } from "react-i18next";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Info, Link2, Pencil, Plus, Trash2 } from "lucide-react";

import { useApiMutation } from "@/shared/api/hooks";
import { usePermissions } from "@/shared/auth/permissionsContext";
import DataTable, { type Column } from "@/shared/ui-shared/DataTable";
import EmptyState from "@/shared/ui-shared/EmptyState";
import RowActions from "@/shared/ui-shared/RowActions";
import ConfirmDeleteDialog from "@/shared/ui-shared/ConfirmDeleteDialog";
import SearchInput from "@/shared/ui-shared/SearchInput";
import { DropdownMenuItem } from "@/shared/ui-primitives/dropdown-menu";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import {
  deleteStaticTargetGroup,
  listAllStaticTargetGroups,
  type StaticTargetGroupItem,
} from "@/features/observability/api";
import { STATIC_TARGET_GROUPS_KEY, SERVICE_DISCOVERY_PREVIEW_KEY } from "./keys";
import {
  OBSERVABILITY_ENTITY_ROUTES,
  observabilityEditHref,
  observabilityNewHref,
  observabilityRecordHref,
} from "./observabilityRoutes";

const { base } = OBSERVABILITY_ENTITY_ROUTES.externalTargets;

/**
 * "External targets" — hand-written Prometheus endpoints emitted next to the
 * inventory-derived scrape targets. Nothing on this screen resolves an address
 * against the inventory: a group carries its own exporter profile, scheme, path
 * and labels, and host labels are never added.
 */
const ExternalTargetsScreen = () => {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const qc = useQueryClient();
  const query = useQuery({
    queryKey: STATIC_TARGET_GROUPS_KEY,
    queryFn: () => listAllStaticTargetGroups(),
  });
  const [search, setSearch] = useState("");
  const [filters, setFilters] = useState<Record<string, string[]>>({});
  const [deleting, setDeleting] = useState<StaticTargetGroupItem | null>(null);

  const groups = useMemo(() => query.data ?? [], [query.data]);
  const term = search.trim().toLocaleLowerCase();
  const rows = useMemo(
    () =>
      groups.filter((group) => {
        if (
          term &&
          ![group.name, group.slug, group.exporter_name, group.exporter_slug, group.owner]
            .some((value) => value?.toLocaleLowerCase().includes(term))
        ) {
          return false;
        }
        return Object.entries(filters).every(([key, selected]) => {
          if (!selected.length) return true;
          if (key === "enabled") return selected.includes(String(group.enabled));
          if (key === "exporter") return selected.includes(group.exporter_id);
          return true;
        });
      }),
    [groups, term, filters],
  );

  const exporterOptions = useMemo(
    () =>
      Array.from(
        new Map(
          groups.map((group) => [
            group.exporter_id,
            { value: group.exporter_id, label: group.exporter_name },
          ]),
        ).values(),
      ),
    [groups],
  );

  const mutation = useApiMutation({
    mutationFn: (id: string) => deleteStaticTargetGroup(id),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: STATIC_TARGET_GROUPS_KEY });
      void qc.invalidateQueries({ queryKey: SERVICE_DISCOVERY_PREVIEW_KEY });
      setDeleting(null);
    },
  });

  const columns: Column<StaticTargetGroupItem>[] = [
    {
      key: "name",
      label: t("observability.externalTargets.name", { defaultValue: "Target group" }),
      className: "whitespace-normal",
      render: (row) => (
        <div className="min-w-[200px] max-w-[440px]">
          <Link
            to={observabilityRecordHref(base, row.id)}
            className="truncate text-sm font-medium text-primary underline-offset-2 hover:underline focus-visible:ring-2 focus-visible:ring-ring"
          >
            {row.name}
          </Link>
          <p className="truncate font-mono text-xs text-muted-foreground">{row.slug}</p>
        </div>
      ),
    },
    {
      key: "exporter",
      label: t("observability.sd.exporter", { defaultValue: "Exporter" }),
      filterOptions: exporterOptions,
      render: (row) => (
        <div className="whitespace-normal break-words">
          {row.exporter_name}
          <div className="text-xs text-muted-foreground">{row.exporter_slug}</div>
        </div>
      ),
    },
    {
      key: "endpoint",
      label: t("observability.externalTargets.endpoint", { defaultValue: "Scheme and path" }),
      className: "hidden md:table-cell",
      render: (row) => (
        <span className="whitespace-normal break-all font-mono text-xs text-muted-foreground">
          {row.scheme}://{row.metrics_path}
          {row.default_port != null ? ` · :${row.default_port}` : ""}
        </span>
      ),
    },
    {
      key: "targets_count",
      label: t("observability.targets", { defaultValue: "Targets" }),
      width: "110px",
      getSortValue: (row) => row.targets_count,
      render: (row) => (
        <Badge variant="secondary" className="rounded-md text-xs tabular-nums">
          {row.targets_count}
        </Badge>
      ),
    },
    {
      key: "enabled",
      label: t("observability.sd.enabled", { defaultValue: "Enabled" }),
      width: "110px",
      filterOptions: [
        { value: "true", label: t("enabled", { defaultValue: "Enabled" }) },
        { value: "false", label: t("disabled", { defaultValue: "Disabled" }) },
      ],
      getSortValue: (row) => (row.enabled ? "1" : "0"),
      render: (row) => (
        <Badge
          variant={row.enabled ? "status-active" : "outline"}
          className="rounded-md text-xs"
        >
          {row.enabled
            ? t("observability.on", { defaultValue: "On" })
            : t("observability.off", { defaultValue: "Off" })}
        </Badge>
      ),
    },
    {
      key: "actions",
      label: "",
      width: "78px",
      excludeFromSettings: true,
      sortable: false,
      render: (row) => (
        <RowActions label={`${t("actions")}: ${row.name}`}>
          <DropdownMenuItem asChild>
            <Link to={observabilityRecordHref(base, row.id)}>
              <Link2 className="size-4" />
              {t("observability.workflow.details", { defaultValue: "Details" })}
            </Link>
          </DropdownMenuItem>
          {can("UPDATE", "MONITORING") && (
            <DropdownMenuItem asChild>
              <Link to={observabilityEditHref(base, row.id)}>
                <Pencil className="size-4" />
                {t("edit")}
              </Link>
            </DropdownMenuItem>
          )}
          {can("DELETE", "MONITORING") && (
            <DropdownMenuItem
              variant="destructive"
              disabled={mutation.isPending}
              onSelect={() => setDeleting(row)}
            >
              <Trash2 className="size-4" />
              {t("delete")}
            </DropdownMenuItem>
          )}
        </RowActions>
      ),
    },
  ];

  return (
    <div className="flex min-h-0 min-w-0 flex-col gap-3">
      <p className="flex items-start gap-2 rounded-md border border-border bg-accent px-3 py-2 text-xs leading-5 text-muted-foreground">
        <Info className="mt-0.5 size-4 shrink-0 text-primary" aria-hidden="true" />
        {t("observability.externalTargets.inventoryCallout", {
          defaultValue:
            "These endpoints are typed in by hand. They are not inventory hosts: no host, site, role or tenant labels are added, and nothing is resolved from the inventory.",
        })}
      </p>
      <DataTable<StaticTargetGroupItem>
        tableId="observability.external_targets"
        columns={columns}
        data={rows}
        getRowKey={(row) => row.id}
        loading={query.isPending}
        error={query.error ?? undefined}
        onRetry={() => query.refetch()}
        className="min-h-[420px]"
        columnFilters={filters}
        onColumnFilterChange={(key, values) =>
          setFilters((current) => ({ ...current, [key]: values }))
        }
        toolbar={
          <>
            <SearchInput
              placeholder={t("search")}
              value={search}
              onValueChange={setSearch}
              onClear={() => setSearch("")}
              clearLabel={t("clear", { defaultValue: "Clear" })}
            />
            {can("CREATE", "MONITORING") && (
              <Button asChild className="gap-1.5">
                <Link to={observabilityNewHref(base)}>
                  <Plus className="size-4" />
                  {t("observability.externalTargets.add", { defaultValue: "New target group" })}
                </Link>
              </Button>
            )}
          </>
        }
        emptyState={
          <EmptyState
            icon={Link2}
            title={t("observability.externalTargets.empty", {
              defaultValue: "No external target groups",
            })}
            description={t("observability.externalTargets.emptyHint", {
              defaultValue:
                "Add a group to scrape endpoints that are not in the inventory, such as Istio sidecars or an external database exporter.",
            })}
            className="min-h-[260px] py-8"
            actions={
              can("CREATE", "MONITORING") && (
                <Button asChild className="gap-1.5">
                  <Link to={observabilityNewHref(base)}>
                    <Plus className="size-4" />
                    {t("observability.externalTargets.add", {
                      defaultValue: "New target group",
                    })}
                  </Link>
                </Button>
              )
            }
          />
        }
      />
      <ConfirmDeleteDialog
        open={!!deleting}
        onOpenChange={(open) => {
          if (!open && !mutation.isPending) setDeleting(null);
        }}
        title={t("delete")}
        description={
          <>
            {deleting?.name} ({deleting?.slug})
            {mutation.isError && (
              <span role="alert" className="block text-destructive">
                {mutation.error.message}
              </span>
            )}
          </>
        }
        cancelLabel={t("cancel")}
        confirmLabel={t("delete")}
        cancelDisabled={mutation.isPending}
        confirmProps={{
          disabled: mutation.isPending || !can("DELETE", "MONITORING"),
          "aria-busy": mutation.isPending,
          onClick: (event) => {
            event.preventDefault();
            if (deleting && !mutation.isPending && can("DELETE", "MONITORING")) {
              mutation.mutate(deleting.id);
            }
          },
        }}
      />
    </div>
  );
};

export default ExternalTargetsScreen;
