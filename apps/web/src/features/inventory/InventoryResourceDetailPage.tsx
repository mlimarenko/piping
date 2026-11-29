import type { ReactNode } from "react";
import { Link, useParams, useSearchParams } from "react-router";
import { useTranslation } from "react-i18next";
import { ArrowLeft, Database } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import EntityDetail, { type EntityDetailAction } from "@/shared/ui-shared/EntityDetail";
import PageState from "@/shared/ui-shared/PageState";
import PageChrome from "@/shared/ui-shared/PageChrome";
import { Button } from "@/shared/ui-primitives/button";
import { customFieldEntityKind, type ResourceWithRaw } from "./api";
import { inventoryResourceEditPath, isInventoryEntityKey } from "./resourceLinks";
import { inventoryEntityIsReadOnly, tabConfig } from "./components/inventory/inventoryTypes";
import { isCategorizedInventoryEntity } from "./components/inventory/inventoryCategories";
import { inventoryDetailText, useInventoryDetailFields } from "./components/inventory/InventoryResourceDetails";
import { EntityCustomFieldsRead } from "./components/custom-fields/EntityCustomFieldsSection";
import RenderedConfigContextPanel from "./components/config-contexts/RenderedConfigContextPanel";
import RenderedConfigTemplatePanel from "./components/config-contexts/RenderedConfigTemplatePanel";
import InventoryResourceChildren from "./components/inventory/InventoryResourceChildren";
import PowerUtilizationSection from "./components/inventory/PowerUtilizationSection";
import RackElevationSection from "./components/inventory/RackElevationSection";
import CircuitTraceSection from "./components/inventory/CircuitTraceSection";
import PhysicalTopologySection from "./components/inventory/PhysicalTopologySection";
import BgpSessionsSection from "./components/inventory/BgpSessionsSection";
import DnsRecordsSection from "./components/inventory/DnsRecordsSection";
import ObjectActivityPanel from "./components/inventory/ObjectActivityPanel";
import ObjectResponsibilityPanel from "./components/inventory/ObjectResponsibilityPanel";
import BookmarkButton from "./components/inventory/BookmarkButton";
import FollowButton from "./components/inventory/FollowButton";
import CustomLinksMenu from "./components/inventory/CustomLinksMenu";
import { inventoryOrderingContext } from "./orderingContexts";
import type { InventoryEntityKey } from "@/shared/api/types";
import { inventoryResourceDisplayName } from "./resourceOptions";
import MonitoringSection from "@/features/observability/MonitoringSection";
import CollectedPresenceIndicator from "./CollectedPresenceIndicator";
import CollectedHostFields from "./CollectedHostFields";
import { useInventoryResourceRow } from "./useInventoryResourceRow";
import { inventorySearchTokenForEntity } from "./searchDestinations";
import { useObjectConflictHref } from "./useObjectConflictHref";
import type { MonitoringSubjectKind } from "@/features/observability/coverage";

/** Inventory entities whose monitoring the detail page shows. */
const monitoringSubjectKinds: Partial<Record<InventoryEntityKey, MonitoringSubjectKind>> = {
  Devices: "host",
  "Virtual Machines": "host",
  "Device Roles": "role",
  Sites: "site",
};

function DetailBody({ entity, item, backHref }: { entity: InventoryEntityKey; item: ResourceWithRaw; backHref: string }) {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const fields = useInventoryDetailFields(entity, item);
  const { resource, raw } = item;
  const customKind = customFieldEntityKind(entity);
  const custom = raw.custom_fields ?? raw.custom_field_data ?? resource.customFields;
  const localContext = raw.local_context_data ?? resource.localContextData;
  const monitoringKind = monitoringSubjectKinds[entity];
  const objectType = inventoryOrderingContext(entity);
  const conflictHref = useObjectConflictHref(inventorySearchTokenForEntity(entity), resource.id);
  const actions: EntityDetailAction[] = [
    { key: "edit", label: t("edit"), href: inventoryResourceEditPath(entity, resource.id, backHref), allowed: !inventoryEntityIsReadOnly(entity) && can("UPDATE", "INVENTORY") },
  ];
  if (conflictHref) {
    actions.push({ key: "discrepancies", label: t("inventory.sync.sourceDetail.discrepancies"), href: conflictHref, variant: "outline", allowed: true });
  }
  return <EntityDetail icon={Database} title={inventoryResourceDisplayName(resource)} description={resource.description} backHref={backHref} fields={fields}
    actions={actions}>
    {objectType && <div className="flex flex-wrap items-center gap-2"><BookmarkButton objectType={objectType} objectId={resource.id} entityKey={entity} label={inventoryResourceDisplayName(resource)} /><FollowButton objectType={objectType} objectId={resource.id} /><CustomLinksMenu objectType={objectType} resource={resource} raw={raw} /></div>}
    <CollectedPresenceIndicator presence={resource.collectedPresence} />
    {(entity === "Devices" || entity === "Virtual Machines") && <CollectedHostFields value={raw.collected_host_fields} />}
    {custom && typeof custom === "object" && !Array.isArray(custom) && <section className="flex flex-col gap-2" aria-label={t("customFields.title")}>
      <h2 className="text-base font-semibold">{t("customFields.title")}</h2>
      <EntityCustomFieldsRead key={`${entity}:${resource.id}`} entityKind={customKind ?? null} entityId={resource.id} customFields={custom as Record<string, unknown>} />
    </section>}
    {localContext != null && <section className="flex flex-col gap-2"><h2 className="text-base font-semibold">{t("configContexts.local.label")}</h2>{inventoryDetailText(localContext)}</section>}
    {(entity === "Devices" || entity === "Virtual Machines") && <RenderedConfigContextPanel kind={entity === "Devices" ? "device" : "virtual-machine"} entityId={resource.id} />}
    {(entity === "Devices" || entity === "Virtual Machines") && <RenderedConfigTemplatePanel kind={entity === "Devices" ? "device" : "virtual-machine"} entityId={resource.id} />}
    {entity === "Devices" && <PhysicalTopologySection resource={resource} />}
    <BgpSessionsSection entity={entity} resource={resource} />
    {entity === "IP Addresses" && <DnsRecordsSection resource={resource} />}
    {entity === "Racks" && <RackElevationSection resource={resource} raw={raw} />}
    {entity === "Racks" && <PowerUtilizationSection kind="rack" resource={resource} raw={raw} />}
    {entity === "Power Feeds" && <PowerUtilizationSection kind="power-feed" resource={resource} raw={raw} />}
    {entity === "Circuits" && <CircuitTraceSection kind="circuit" resource={resource} />}
    {entity === "Circuit Terminations" && <CircuitTraceSection kind="circuit-termination" resource={resource} />}
    {monitoringKind && can("READ", "MONITORING") && <MonitoringSection subject={{ kind: monitoringKind, id: resource.id, label: inventoryResourceDisplayName(resource) }} />}
    {objectType && <ObjectResponsibilityPanel objectType={objectType} objectId={resource.id} />}
    {objectType && <ObjectActivityPanel objectType={objectType} objectId={resource.id} />}
    <InventoryResourceChildren entity={entity} parent={resource} />
  </EntityDetail>;
}

export default function InventoryResourceDetailPage() {
  const { entity: entityParam, id } = useParams();
  const [params] = useSearchParams();
  const { t } = useTranslation();
  const entity = isInventoryEntityKey(entityParam) ? entityParam : null;
  const row = useInventoryResourceRow(entity, id);
  const confirmed = row.data && row.idMatches ? row.data : undefined;
  const requestedReturn = params.get("return");
  let url: URL | null = null;
  try { url = requestedReturn ? new URL(requestedReturn, "https://inventory.invalid") : null; }
  catch { /* Invalid user-supplied return destinations use the owning list. */ }
  const backHref = url?.origin === "https://inventory.invalid" && requestedReturn?.startsWith("/")
    ? `${url.pathname}${url.search}${url.hash}` : isCategorizedInventoryEntity(entity)
      ? `/inventory/resources?${new URLSearchParams({ entity: entity ?? "" })}`
      : "/inventory/resources";
  const title = confirmed ? inventoryResourceDisplayName(confirmed.resource) : (entity
    ? t(`inventory.resources.entities.${entity}.one`, { defaultValue: tabConfig.find(config => config.key === entity)?.singular ?? entity })
    : t("inventory.resources.title"));
  const state = (children: ReactNode) => <div className="flex min-w-0 flex-col gap-4">
    <PageChrome title={title} icon={Database} actions={<Button asChild variant="ghost"><Link to={backHref}><ArrowLeft className="size-4" />{t("back")}</Link></Button>} />
    {children}
  </div>;
  if (!row.readable) return state(<PageState kind="error" title={t("accessDenied.title")} />);
  if (!entity || !id || row.errorStatus === 403 || row.errorStatus === 404 || (row.data && !row.idMatches)) return state(<PageState kind="error" title={t("inventory.resources.notFound")} />);
  if (row.isPending) return state(<PageState kind="loading" title={t("loading")} />);
  if (row.isError) return state(<PageState kind="error" title={t("inventory.resources.form.loadFailed")} action={row.retryable ? <Button onClick={row.retry}>{t("retry")}</Button> : undefined} />);
  return <DetailBody key={`${entity}:${confirmed!.resource.id}`} entity={entity} item={confirmed!} backHref={backHref} />;
}
