import { useMemo, useState } from "react";
import { Link, useLocation } from "react-router";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { AlertCircle, ChevronDown, Loader2 } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import type { Resource } from "@/shared/api/types";
import FormSection from "@/shared/ui-shared/FormSection";
import StatusChip from "@/shared/ui-shared/StatusChip";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from "@/shared/ui-primitives/collapsible";
import {
  listPowerOutletsForDevices,
  listPowerPortsForDevices,
  listRackDevices,
  listRackPowerFeeds,
} from "@/features/inventory/api";
import { inventoryResourceDetailHref } from "@/features/inventory/resourceLinks";
import {
  computeFeedCapacity,
  computeRackPowerSummary,
  type PowerFeedCapacityResult,
  type PowerFeedInput,
  type PowerOutletInput,
  type PowerPortInput,
  type PowerUtilizationState,
} from "@/features/inventory/powerUtilization";

type PowerUtilizationProps =
  | { kind: "rack"; resource: Resource; raw: Record<string, unknown> }
  | { kind: "power-feed"; resource: Resource; raw: Record<string, unknown> };

function toFeedInput(resource: Resource, raw?: Record<string, unknown>): PowerFeedInput {
  return {
    id: resource.id,
    name: resource.name,
    type: (raw?.type as string | undefined) ?? resource.rackType ?? null,
    supply: (raw?.supply as string | undefined) ?? resource.supply ?? null,
    phase: (raw?.phase as string | undefined) ?? resource.phase ?? null,
    voltage: (raw?.voltage as number | string | undefined) ?? resource.voltage ?? null,
    amperage: (raw?.amperage as number | string | undefined) ?? resource.amperage ?? null,
    maxUtilization:
      (raw?.max_utilization as number | string | undefined) ?? resource.maxUtilization ?? null,
    availablePower:
      (raw?.available_power as number | string | undefined) ?? resource.availablePower ?? null,
    rackId: (raw?.rack_id as string | undefined) ?? resource.rackId ?? null,
  };
}

function toPortInput(resource: Resource): PowerPortInput {
  return {
    id: resource.id,
    deviceId: resource.deviceId ?? null,
    name: resource.name,
    allocatedDraw: resource.allocatedDraw ?? null,
    maximumDraw: resource.maximumDraw ?? null,
    cableId: resource.cableId ?? null,
  };
}

function toOutletInput(resource: Resource): PowerOutletInput {
  return {
    id: resource.id,
    deviceId: resource.deviceId ?? null,
    powerPortId: resource.powerPortId ?? null,
    cableId: resource.cableId ?? null,
  };
}

function chipTone(state: PowerUtilizationState): "positive" | "negative" | "warning" | "neutral" {
  switch (state) {
    case "normal":
      return "positive";
    case "over_limit":
    case "invalid_capacity":
      return "negative";
    case "insufficient_data":
      return "warning";
  }
}

function formatVA(value: number | null, fallback: string): string {
  return value === null ? fallback : `${value.toLocaleString()} VA`;
}

function formatW(value: number | null, fallback: string): string {
  return value === null ? fallback : `${value.toLocaleString()} W`;
}

function formatPct(value: number | null, fallback: string): string {
  return value === null ? fallback : `${value.toFixed(1)}%`;
}

function CapacitySourceLabel({ feed }: { feed: PowerFeedCapacityResult }) {
  const { t } = useTranslation();
  if (feed.source === "available_power") return <>{t("inventory.power.sourceExplicit")}</>;
  if (feed.source === "derived") return <>{t("inventory.power.sourceDerived")}</>;
  return null;
}

export default function PowerUtilizationSection({ kind, resource, raw }: PowerUtilizationProps) {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const location = useLocation();
  const [formulaOpen, setFormulaOpen] = useState(false);

  const canRead = can("READ", "INVENTORY");
  const feedSelf = useMemo(
    () => (kind === "power-feed" ? toFeedInput(resource, raw) : null),
    [kind, resource, raw],
  );
  const rackId = kind === "rack" ? resource.id : feedSelf?.rackId ?? null;
  const returnTo = `${location.pathname}${location.search}${location.hash}`;

  const feedsQuery = useQuery({
    queryKey: ["inventory", "power-utilization", "feeds", rackId],
    queryFn: ({ signal }) => listRackPowerFeeds(rackId!, signal),
    enabled: canRead && Boolean(rackId),
  });

  const devicesQuery = useQuery({
    queryKey: ["inventory", "power-utilization", "devices", rackId],
    queryFn: ({ signal }) => listRackDevices(rackId!, signal),
    enabled: canRead && Boolean(rackId),
  });

  const deviceIds = useMemo(
    () => (devicesQuery.data ?? []).map((device) => device.id),
    [devicesQuery.data],
  );

  const portsQuery = useQuery({
    queryKey: ["inventory", "power-utilization", "ports", rackId, deviceIds],
    queryFn: ({ signal }) => listPowerPortsForDevices(deviceIds, signal),
    enabled: canRead && Boolean(rackId) && devicesQuery.isSuccess,
  });

  const outletsQuery = useQuery({
    queryKey: ["inventory", "power-utilization", "outlets", rackId, deviceIds],
    queryFn: ({ signal }) => listPowerOutletsForDevices(deviceIds, signal),
    enabled: canRead && Boolean(rackId) && devicesQuery.isSuccess,
  });

  const feedCapacity = useMemo(
    () => (feedSelf ? computeFeedCapacity(feedSelf) : null),
    [feedSelf],
  );

  const rackSummary = useMemo(() => {
    if (!rackId) return null;
    const feeds: PowerFeedInput[] = (feedsQuery.data ?? []).map((f) => toFeedInput(f));
    if (feedSelf && !feeds.some((f) => f.id === feedSelf.id)) {
      feeds.push(feedSelf);
    }
    const ports = (portsQuery.data ?? []).map(toPortInput);
    const outlets = (outletsQuery.data ?? []).map(toOutletInput);
    return computeRackPowerSummary(feeds, ports, outlets);
  }, [rackId, feedsQuery.data, feedSelf, portsQuery.data, outletsQuery.data]);

  if (!canRead) return null;

  const isLoading =
    Boolean(rackId) &&
    (feedsQuery.isPending ||
      devicesQuery.isPending ||
      (devicesQuery.isSuccess && (portsQuery.isPending || outletsQuery.isPending)));
  const isError =
    Boolean(rackId) &&
    (feedsQuery.isError || devicesQuery.isError || portsQuery.isError || outletsQuery.isError);

  const retryAll = () => {
    if (feedsQuery.isError) void feedsQuery.refetch();
    if (devicesQuery.isError) void devicesQuery.refetch();
    if (portsQuery.isError) void portsQuery.refetch();
    if (outletsQuery.isError) void outletsQuery.refetch();
  };

  const insufficientLabel = t("inventory.power.insufficientData");
  const invalidLabel = t("inventory.power.invalidCapacity");

  // Determine overall status chip for the section header.
  let sectionState: PowerUtilizationState = "insufficient_data";
  if (kind === "power-feed" && feedCapacity) {
    if (feedCapacity.status === "invalid_capacity") {
      sectionState = "invalid_capacity";
    } else if (feedCapacity.status === "insufficient_data") {
      sectionState = "insufficient_data";
    } else if (
      rackSummary &&
      !feedCapacity.isRedundant &&
      rackSummary.primaryFeeds.length === 1
    ) {
      sectionState = rackSummary.state;
    } else {
      sectionState = "normal";
    }
  } else if (rackSummary) {
    sectionState = rackSummary.state;
  }

  return (
    <FormSection
      title={t("inventory.power.section")}
      description={t("inventory.power.description")}
      action={
        !isLoading && !isError ? (
          <StatusChip
            status={chipTone(sectionState)}
            label={t(`inventory.power.states.${sectionState}`)}
          />
        ) : undefined
      }
      contentClassName="flex flex-col gap-3"
    >
      {isLoading ? (
        <div className="flex items-center gap-2 py-2 text-xs text-muted-foreground" role="status">
          <Loader2 className="h-3.5 w-3.5 animate-spin" />
          <span>{t("loading")}</span>
        </div>
      ) : isError ? (
        <div
          role="alert"
          className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-status-negative/40 bg-status-negative/5 px-3 py-2 text-xs text-status-negative"
        >
          <span className="inline-flex items-center gap-1.5">
            <AlertCircle className="h-3.5 w-3.5 shrink-0" />
            {t("inventory.power.loadError")}
          </span>
          <Button type="button" size="sm" variant="outline" onClick={retryAll}>
            {t("retry")}
          </Button>
        </div>
      ) : kind === "power-feed" && feedCapacity ? (
        <div className="flex flex-col gap-3">
          <dl className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4">
            <div className="rounded-md border border-border bg-background p-2.5">
              <dt className="text-xs text-muted-foreground">{t("inventory.power.feedCapacity")}</dt>
              <dd className="mt-1 font-mono text-sm font-medium tabular-nums text-foreground">
                {feedCapacity.status === "invalid_capacity"
                  ? invalidLabel
                  : formatVA(feedCapacity.effectiveVA, insufficientLabel)}
              </dd>
              {feedCapacity.source !== "none" && (
                <p className="mt-0.5 text-xs text-muted-foreground">
                  <CapacitySourceLabel feed={feedCapacity} />
                </p>
              )}
            </div>
            <div className="rounded-md border border-border bg-background p-2.5">
              <dt className="text-xs text-muted-foreground">{t("inventory.power.nominalCapacity")}</dt>
              <dd className="mt-1 font-mono text-sm font-medium tabular-nums text-foreground">
                {formatVA(feedCapacity.nominalVA, insufficientLabel)}
              </dd>
            </div>
            {rackSummary && !feedCapacity.isRedundant && rackSummary.primaryFeeds.length === 1 && (
              <>
                <div className="rounded-md border border-border bg-background p-2.5">
                  <dt className="text-xs text-muted-foreground">{t("inventory.power.allocatedDraw")}</dt>
                  <dd className="mt-1 font-mono text-sm font-medium tabular-nums text-foreground">
                    {formatW(rackSummary.draw.allocatedDrawW, insufficientLabel)}
                  </dd>
                  <p className="mt-0.5 text-xs text-muted-foreground">
                    {t("inventory.power.allocatedUtilization")}:{" "}
                    {formatPct(rackSummary.allocatedUtilizationPct, insufficientLabel)}
                  </p>
                </div>
                <div className="rounded-md border border-border bg-background p-2.5">
                  <dt className="text-xs text-muted-foreground">{t("inventory.power.maximumDraw")}</dt>
                  <dd className="mt-1 font-mono text-sm font-medium tabular-nums text-foreground">
                    {formatW(rackSummary.draw.maximumDrawW, insufficientLabel)}
                  </dd>
                  <p className="mt-0.5 text-xs text-muted-foreground">
                    {t("inventory.power.maximumUtilization")}:{" "}
                    {formatPct(rackSummary.maximumUtilizationPct, insufficientLabel)}
                  </p>
                </div>
              </>
            )}
          </dl>

          {!rackId && (
            <p className="text-xs text-muted-foreground">{t("inventory.power.unassignedFeed")}</p>
          )}
          {feedCapacity.isRedundant && (
            <p className="text-xs text-muted-foreground">{t("inventory.power.redundantNotice")}</p>
          )}
          {rackId && rackSummary && !feedCapacity.isRedundant && rackSummary.primaryFeeds.length > 1 && (
            <p className="text-xs text-muted-foreground">
              {t("inventory.power.sharedRackNotice", { count: rackSummary.primaryFeeds.length })}
            </p>
          )}
          {rackId && (
            <div>
              <Link
                className="text-xs font-medium text-primary underline underline-offset-2"
                to={inventoryResourceDetailHref("Racks", rackId, returnTo)!}
              >
                {t("inventory.power.openRack")}
                {resource.rackName ? `: ${resource.rackName}` : ""}
              </Link>
            </div>
          )}
        </div>
      ) : rackSummary ? (
        <div className="flex flex-col gap-3">
          <dl className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4">
            <div className="rounded-md border border-border bg-background p-2.5">
              <dt className="text-xs text-muted-foreground">{t("inventory.power.primaryCapacity")}</dt>
              <dd className="mt-1 font-mono text-sm font-medium tabular-nums text-foreground">
                {rackSummary.hasInvalidPrimaryCapacity
                  ? invalidLabel
                  : formatVA(rackSummary.primaryEffectiveVA, insufficientLabel)}
              </dd>
              {rackSummary.redundantFeeds.length > 0 && (
                <p className="mt-0.5 text-xs text-muted-foreground">
                  {t("inventory.power.redundantCapacity")}:{" "}
                  {formatVA(rackSummary.redundantEffectiveVA, insufficientLabel)}
                </p>
              )}
            </div>

            <div className="rounded-md border border-border bg-background p-2.5">
              <dt className="text-xs text-muted-foreground">{t("inventory.power.allocatedDraw")}</dt>
              <dd className="mt-1 font-mono text-sm font-medium tabular-nums text-foreground">
                {formatW(rackSummary.draw.allocatedDrawW, insufficientLabel)}
              </dd>
              <p className="mt-0.5 text-xs text-muted-foreground">
                {t("inventory.power.allocatedUtilization")}:{" "}
                {formatPct(rackSummary.allocatedUtilizationPct, insufficientLabel)}
              </p>
              {rackSummary.draw.allocatedMissingCount > 0 && rackSummary.draw.portCount > 0 && (
                <p className="mt-0.5 text-xs text-status-warning">
                  {t("inventory.power.partialDraw", {
                    known: rackSummary.draw.allocatedKnownCount,
                    total: rackSummary.draw.portCount,
                  })}
                </p>
              )}
            </div>

            <div className="rounded-md border border-border bg-background p-2.5">
              <dt className="text-xs text-muted-foreground">{t("inventory.power.maximumDraw")}</dt>
              <dd className="mt-1 font-mono text-sm font-medium tabular-nums text-foreground">
                {formatW(rackSummary.draw.maximumDrawW, insufficientLabel)}
              </dd>
              <p className="mt-0.5 text-xs text-muted-foreground">
                {t("inventory.power.maximumUtilization")}:{" "}
                {formatPct(rackSummary.maximumUtilizationPct, insufficientLabel)}
              </p>
              {rackSummary.draw.maximumMissingCount > 0 && rackSummary.draw.portCount > 0 && (
                <p className="mt-0.5 text-xs text-status-warning">
                  {t("inventory.power.partialDraw", {
                    known: rackSummary.draw.maximumKnownCount,
                    total: rackSummary.draw.portCount,
                  })}
                </p>
              )}
            </div>
          </dl>

          {rackSummary.primaryFeeds.length === 0 && rackSummary.redundantFeeds.length === 0 && (
            <p className="text-xs text-muted-foreground">{t("inventory.power.noFeeds")}</p>
          )}
          {rackSummary.draw.portCount === 0 && (
            <p className="text-xs text-muted-foreground">{t("inventory.power.noPorts")}</p>
          )}
          {rackSummary.redundantFeeds.length > 0 && (
            <p className="text-xs text-muted-foreground">{t("inventory.power.redundantNotice")}</p>
          )}
          {rackSummary.draw.excludedUpstreamPduPortCount > 0 && (
            <p className="text-xs text-muted-foreground">
              {t("inventory.power.pduExcluded", {
                count: rackSummary.draw.excludedUpstreamPduPortCount,
              })}
            </p>
          )}

          {(rackSummary.primaryFeeds.length > 0 || rackSummary.redundantFeeds.length > 0) && (
            <div className="flex flex-col gap-1.5">
              <h3 className="text-xs font-medium text-muted-foreground">
                {t("inventory.power.feedsHeading")}
              </h3>
              <ul className="flex flex-col gap-1">
                {[...rackSummary.primaryFeeds, ...rackSummary.redundantFeeds].map((feed) => (
                  <li
                    key={feed.feedId}
                    className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-border bg-background px-2.5 py-1.5 text-xs"
                  >
                    <div className="flex min-w-0 items-center gap-2">
                      <Link
                        className="truncate font-medium text-primary underline underline-offset-2"
                        to={inventoryResourceDetailHref("Power Feeds", feed.feedId, returnTo)!}
                      >
                        {feed.feedName || feed.feedId}
                      </Link>
                      <Badge variant="outline" className="h-5 text-xs">
                        {feed.isRedundant
                          ? t("inventory.power.feedRoleRedundant")
                          : t("inventory.power.feedRolePrimary")}
                      </Badge>
                    </div>
                    <span className="font-mono tabular-nums text-muted-foreground">
                      {feed.status === "invalid_capacity"
                        ? invalidLabel
                        : formatVA(feed.effectiveVA, insufficientLabel)}
                    </span>
                  </li>
                ))}
              </ul>
            </div>
          )}
        </div>
      ) : null}

      <Collapsible open={formulaOpen} onOpenChange={setFormulaOpen}>
        <CollapsibleTrigger
          type="button"
          className="inline-flex items-center gap-1 text-xs font-medium text-muted-foreground hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          <ChevronDown
            className={`h-3.5 w-3.5 transition-transform ${formulaOpen ? "rotate-180" : ""}`}
            aria-hidden
          />
          {t("inventory.power.formulaToggle")}
        </CollapsibleTrigger>
        <CollapsibleContent className="pt-2">
          <p className="rounded-md border border-border bg-accent/10 px-3 py-2 text-xs leading-relaxed text-muted-foreground">
            {t("inventory.power.formulaSummary")}
          </p>
        </CollapsibleContent>
      </Collapsible>
    </FormSection>
  );
}
