import { useState, type ReactNode } from "react";
import { Link, useNavigate, useParams, useSearchParams } from "react-router";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { ArrowLeft, Network, Pencil, Trash2 } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { useApiMutation } from "@/shared/api/hooks";
import { ApiError } from "@/shared/api/client";
import { Button } from "@/shared/ui-primitives/button";
import { Tabs, TabsContent } from "@/shared/ui-primitives/tabs";
import { notify } from "@/shared/lib/notifications";
import PageState from "@/shared/ui-shared/PageState";
import PageChrome from "@/shared/ui-shared/PageChrome";
import SectionTabs from "@/shared/ui-shared/SectionTabs";
import StatusChip from "@/shared/ui-shared/StatusChip";
import EntityDetail from "@/shared/ui-shared/EntityDetail";
import { asParams, deleteRecord, getRecord, type ConnConfRecord } from "./api";
import AssignmentsPanel from "./AssignmentsPanel";
import EffectivePreview from "./EffectivePreview";
import { CONNECTION_CONFIG_ROUTE, connectionConfigRecordHref } from "./recordRoutes";

/** Ids this record names: its base record and every SSH jump hop. */
function referencedRecordIds(record: ConnConfRecord): string[] {
  const jump = asParams(record.params).jump;
  const hopIds = Array.isArray(jump)
    ? jump.flatMap(hop => hop && typeof hop === "object" && typeof hop.connconf_record_id === "string" && hop.connconf_record_id ? [hop.connconf_record_id] : [])
    : [];
  return [...new Set([...(record.base_record_id ? [record.base_record_id] : []), ...hopIds])];
}

export default function ConnectionConfigDetail() {
  const { id } = useParams();
  const { t } = useTranslation();
  const { can } = usePermissions();
  const navigate = useNavigate();
  const qc = useQueryClient();
  const [params, setParams] = useSearchParams();
  const [error, setError] = useState("");
  // One bounded read of the addressed record: the route id is the identity, so
  // the page no longer downloads the list and searches it for a global hit.
  const query = useQuery({
    queryKey: ["connection-config", "records", "detail", id],
    queryFn: () => getRecord(id!),
    enabled: Boolean(id),
  });
  const referenceIds = query.data ? referencedRecordIds(query.data) : [];
  // Only the ids this record names are read; a reference that is gone renders
  // as unresolved instead of failing the page.
  const references = useQuery({
    queryKey: ["connection-config", "records", "references", referenceIds],
    queryFn: async () => {
      const loaded = await Promise.all(referenceIds.map(recordId => getRecord(recordId).catch(() => null)));
      return new Map(loaded.flatMap(item => item ? [[item.id, item] as const] : []));
    },
    enabled: referenceIds.length > 0,
  });
  const mutation = useApiMutation({ mutationFn: (recordId: string) => deleteRecord(recordId),
    onSuccess: () => { void qc.invalidateQueries({ queryKey: ["connection-config", "records"] }); notify("success", t("connectionConfig.recordDeleted")); void navigate(CONNECTION_CONFIG_ROUTE); },
    onError: () => setError(t("connectionConfig.deleteFailed")),
  });
  const renderState = (content: ReactNode) => <><PageChrome title={t("connectionConfig.title")} icon={Network} actions={<Button asChild variant="ghost"><Link to={CONNECTION_CONFIG_ROUTE}><ArrowLeft className="size-4" />{t("connectionConfig.backToList")}</Link></Button>} />{content}</>;
  if (query.isPending) return renderState(<PageState kind="loading" title={t("loading")} />);
  if (query.isError && query.error instanceof ApiError && query.error.status === 404) return renderState(<PageState kind="empty" title={t("connectionConfig.notFound")} />);
  if (query.isError) return renderState(<PageState kind="error" title={t("connectionConfig.loadFailed")} action={<Button variant="outline" onClick={() => { void query.refetch(); }}>{t("retry")}</Button>} />);
  const record = query.data;
  if (!record) return renderState(<PageState kind="empty" title={t("connectionConfig.notFound")} />);
  const config = asParams(record.params);
  const tab = ["assignments", "preview"].includes(params.get("tab") ?? "") ? params.get("tab")! : "overview";
  const items = [
    { value: "overview", label: t("connectionConfig.overview") },
    { value: "assignments", label: t("connectionConfig.records.tabs.assignments") },
    { value: "preview", label: t("connectionConfig.records.tabs.preview") },
  ];
  const baseRecordName = record.base_record_id
    ? references.data?.get(record.base_record_id)?.name ?? t("connectionConfig.notFound")
    : null;
  const sshOptions = config.options?.openssh;
  const sshEntries = record.protocol === "ssh" && sshOptions && typeof sshOptions === "object" && !Array.isArray(sshOptions)
    ? Object.entries(sshOptions).filter(entry => typeof entry[1] === "string")
    : [];
  const jumpValid = config.jump === undefined || (Array.isArray(config.jump) &&
    config.jump.every(hop => hop && typeof hop === "object" && typeof hop.connconf_record_id === "string"));
  return <EntityDetail
    icon={Network}
    title={record.name}
    description={record.description || undefined}
    backHref={CONNECTION_CONFIG_ROUTE}
    backLabel={t("connectionConfig.backToList")}
    error={error || undefined}
    fields={[
      { label: t("connectionConfig.fields.protocol"), value: <span className="font-medium uppercase">{record.protocol}</span> },
      { label: t("connectionConfig.assignments.configurationStatus"), value: <StatusChip status={record.enabled ? "positive" : "neutral"} label={t(record.enabled ? "enabled" : "disabled")} /> },
      { label: t("connectionConfig.fields.baseRecord"), value: record.base_record_id && baseRecordName ? <Link className="text-primary hover:underline" to={connectionConfigRecordHref(record.base_record_id)}>{baseRecordName}</Link> : t("connectionConfig.fields.baseRecordNone") },
      { label: t(record.protocol === "app" ? "connectionConfig.fields.uri" : "connectionConfig.fields.host"), value: <span className="break-all font-mono text-[11px]">{(record.protocol === "app" ? config.url : config.host) || t(record.base_record_id ? "connectionConfig.inherited" : "connectionConfig.targetAddress")}</span> },
      ...(config.port != null ? [{ label: t("connectionConfig.fields.port"), value: String(config.port) }] : []),
      { label: t("connectionConfig.section.presentation"), value: config.ui?.label || record.name },
    ]}
    actions={[
      { key: "edit", label: t("edit"), icon: Pencil, href: `${connectionConfigRecordHref(record.id)}/edit`, allowed: can("UPDATE", "CONFIG_CONTEXT") },
      { key: "delete", label: t("delete"), icon: Trash2, variant: "outline", allowed: can("DELETE", "CONFIG_CONTEXT"), disabled: mutation.isPending, confirm: { title: t("connectionConfig.deleteTitle"), description: t("connectionConfig.deleteConfirm", { name: record.name }), onConfirm: () => mutation.mutate(record.id) } },
    ]}
  >
    <Tabs value={tab} onValueChange={next => setParams(next === "overview" ? {} : { tab: next }, { replace: true })}>
      <SectionTabs items={items} />
      <TabsContent value="overview">
        {record.protocol === "ssh" && <div className="mt-4 min-w-0 space-y-4 border-t border-border pt-4">
          <section aria-label={t("connectionConfig.ssh.route")}>
            <h3 className="mb-2 text-sm font-medium">{t("connectionConfig.ssh.route")}</h3>
            {!jumpValid ? <p role="alert" className="text-sm text-destructive">{t("connectionConfig.fields.jumpInvalid")}</p>
              : Array.isArray(config.jump) && config.jump.length > 0 ? <ol className="space-y-1 text-sm">
              {config.jump.map((hop, index) => {
                const target = references.data?.get(hop.connconf_record_id);
                return <li key={`${hop.connconf_record_id}-${index}`} className="break-words">
                  {index + 1}. {target ? <Link className="text-primary hover:underline" to={connectionConfigRecordHref(target.id)}>{target.name}</Link>
                    : t("connectionConfig.fields.jumpUnavailable", { id: hop.connconf_record_id })}
                </li>;
              })}
            </ol> : <p className="text-sm text-muted-foreground">{t(config.jump === undefined && record.base_record_id
              ? "connectionConfig.inherited" : "connectionConfig.ssh.direct")}</p>}
          </section>
          {sshEntries.length > 0 && <section aria-label={t("connectionConfig.ssh.title")}>
            <h3 className="mb-2 text-sm font-medium">{t("connectionConfig.ssh.title")}</h3>
            <dl className="grid min-w-0 gap-2 text-sm sm:grid-cols-[minmax(0,1fr)_minmax(0,2fr)]">
              {sshEntries.map(([keyword, value]) => <div key={keyword} className="contents">
                <dt className="break-all font-medium">{keyword}</dt>
                <dd className="min-w-0 whitespace-pre-wrap break-all text-muted-foreground">{value}</dd>
              </div>)}
            </dl>
          </section>}
        </div>}
        <p className="mt-4 border-t border-border pt-4 text-sm text-muted-foreground">{t("connectionConfig.detailHint")}</p>
        <Button variant="outline" className="mt-3" onClick={() => setParams({ tab: "assignments" }, { replace: true })}>{t("connectionConfig.records.tabs.assignments")}</Button>
      </TabsContent>
      <TabsContent value="assignments"><AssignmentsPanel recordId={record.id} /></TabsContent>
      <TabsContent value="preview"><EffectivePreview /></TabsContent>
    </Tabs>
  </EntityDetail>;
}
