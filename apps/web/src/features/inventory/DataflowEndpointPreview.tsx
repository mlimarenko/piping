import { useTranslation } from "react-i18next";
import { Link, useLocation } from "react-router";
import { Button } from "@/shared/ui-primitives/button";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/shared/ui-primitives/sheet";
import type { DataflowAddressMode, DataflowEndpointResponse, DataflowEndpointResolution } from "./dataflows-api";
import { dataflowEndpointInput, endpointDisplayName, endpointTypeLabel } from "./dataflowEndpoints";
import DataflowEndpointMembers from "./DataflowEndpointMembers";
import { useDataflowEndpointDetailLink } from "./useDataflowEndpointDetailLink";

function addressModeLabel(mode: DataflowAddressMode, t: ReturnType<typeof useTranslation>["t"]) {
  return mode === "oob" ? t("dataflows.addressModeOob") : t(`dataflows.addressModes.${mode}`);
}

/** The resolver's echoed selector is the applied mode; concrete and aggregate previews share it. */
function AppliedAddressMode({ data }: Readonly<{ data: DataflowEndpointResolution }>) {
  const { t } = useTranslation();
  return <dl className="grid min-w-0 gap-2 text-sm">
    <div className="flex min-w-0 flex-wrap items-baseline justify-between gap-2">
      <dt className="text-muted-foreground">{t("dataflows.appliedAddressMode")}</dt>
      <dd className="min-w-0 break-words text-right">{addressModeLabel(data.endpoint.address_mode, t)}</dd>
    </div>
  </dl>;
}

function EndpointSelector({ endpoint, label }: Readonly<{ endpoint: DataflowEndpointResponse; label: string }>) {
  const { t } = useTranslation();
  return <dl className="grid min-w-0 gap-2 text-sm">
    <div className="flex min-w-0 flex-wrap items-baseline justify-between gap-2">
      <dt className="text-muted-foreground">{t("dataflows.selector")}</dt>
      <dd className="min-w-0 break-words text-right">{endpointTypeLabel(endpoint, t)} · {label}</dd>
    </div>
    <div className="flex min-w-0 flex-wrap items-baseline justify-between gap-2">
      <dt className="text-muted-foreground">{t("dataflows.requestedAddressMode")}</dt>
      <dd className="min-w-0 break-words text-right">{addressModeLabel(endpoint.address_mode, t)}</dd>
    </div>
    {endpoint.address_mode === "selected" && <div className="flex min-w-0 flex-wrap items-baseline justify-between gap-2">
      <dt className="text-muted-foreground">{t("dataflows.selectorAddresses")}</dt>
      <dd className="min-w-0 break-words text-right tabular-nums">{t("dataflows.selectedAddressCount", { count: endpoint.ipaddresses?.length ?? 0 })}</dd>
    </div>}
  </dl>;
}

/**
 * Read-only resolution of one graph endpoint selector.
 *
 * A concrete device, VM, service or IP is shown only after the canonical
 * persisted detail read confirms the current row: its title, selector name,
 * address modes, member block and persisted link share that confirmation.
 * Pending and denied states are one neutral, no-name panel. Aggregate selectors
 * keep the existing resolver output and never link to a guessed member.
 */
export default function DataflowEndpointPreview({ endpoint, open, onClose, onCloseAutoFocus }: Readonly<{
  endpoint: DataflowEndpointResponse;
  open: boolean;
  onClose: () => void;
  onCloseAutoFocus: (event: Event) => void;
}>) {
  const { t } = useTranslation();
  const location = useLocation();
  const returnTo = `${location.pathname}${location.search}${location.hash}`;
  const link = useDataflowEndpointDetailLink(endpoint, returnTo, open);
  const aggregate = link.status === "aggregate";
  const label = aggregate
    ? endpointDisplayName(endpoint, t)
    : link.status === "ready" ? link.name : t("dataflows.endpointPreviewNeutralTitle");
  return <Sheet open={open} onOpenChange={next => { if (!next) onClose(); }}>
    <SheetContent className="flex w-full flex-col gap-6 overflow-y-auto text-foreground sm:max-w-xl" onCloseAutoFocus={onCloseAutoFocus}>
      {open && <>
        <SheetHeader>
          <SheetTitle className="break-words">{label}</SheetTitle>
          <SheetDescription>{t("dataflows.endpointPreviewHint")}</SheetDescription>
        </SheetHeader>
        {aggregate && <>
          <p className="text-xs text-muted-foreground">{t("dataflows.aggregateEndpointNoMemberLink")}</p>
          <EndpointSelector endpoint={endpoint} label={endpointDisplayName(endpoint, t)} />
          <DataflowEndpointMembers
            value={dataflowEndpointInput(endpoint)}
            label={endpointDisplayName(endpoint, t)}
            fresh
            details={data => <AppliedAddressMode data={data} />}
          />
        </>}
        {link.status === "ready" && <>
          <Button asChild variant="outline" size="sm" className="w-fit">
            <Link to={link.href} aria-label={t("dataflows.openInventoryRecordFor", { name: link.name })}>{t("dataflows.openInventoryRecord")}</Link>
          </Button>
          <EndpointSelector endpoint={endpoint} label={link.name} />
          <DataflowEndpointMembers
            value={dataflowEndpointInput(endpoint)}
            label={link.name}
            fresh
            details={data => <AppliedAddressMode data={data} />}
          />
        </>}
        {(link.status === "pending" || link.status === "unavailable") && <p role="status" className="text-sm text-muted-foreground">
          {link.status === "pending" ? t("dataflows.inventoryRecordChecking") : t("dataflows.inventoryRecordUnavailable")}
        </p>}
      </>}
    </SheetContent>
  </Sheet>;
}
