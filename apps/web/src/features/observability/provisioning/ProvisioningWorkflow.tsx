import { useState } from "react";
import { useTranslation } from "react-i18next";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ApiError } from "@/shared/api/client";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import { Switch } from "@/shared/ui-primitives/switch";
import ConfirmDeleteDialog from "@/shared/ui-shared/ConfirmDeleteDialog";
import EntitySelect from "@/shared/ui-shared/EntitySelect";
import FormField, { FormFieldControl } from "@/shared/ui-shared/FormField";
import FormGrid from "@/shared/ui-shared/FormGrid";
import FormSelect from "@/shared/ui-shared/FormSelect";
import PageState from "@/shared/ui-shared/PageState";
import { PolicyEditor } from "./PolicyEditor";
import { AutomationSecretSelect } from "@/features/automation-secrets/AutomationSecretSelect";
import { useAutomationSecrets } from "@/features/automation-secrets/useAutomationSecrets";
import {
  PROVISIONING_OBJECT_KINDS,
  useProvisioningEntities,
  type ProvisioningObjectKind,
} from "./useProvisioningEntities";
import {
  activatePolicy,
  adoptHost,
  bindingAction,
  deletePolicy,
  getPreview,
  getSummary,
  getWriterCredential,
  listBindings,
  listJournal,
  listPolicies,
  savePolicy,
  setWriterCredential,
  type Catalog,
  type Policy,
  type PolicyInput,
} from "./api";

type Confirmation = { title: string; description: string; action: () => void };

function desiredName(desired: unknown): string | null {
  if (desired && typeof desired === "object" && "name" in desired) {
    const value = (desired as { name?: unknown }).name;
    if (typeof value === "string") return value;
  }
  return null;
}

export function ProvisioningWorkflow({ sourceId, catalog }: { sourceId: string; catalog?: Catalog }) {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const canCreate = can("CREATE", "MONITORING", "entry");
  const canUpdate = can("UPDATE", "MONITORING", "entry");
  const canDelete = can("DELETE", "MONITORING", "entry");
  const entities = useProvisioningEntities();
  const secrets = useAutomationSecrets();
  const qc = useQueryClient();
  const [secret, setSecret] = useState("");
  const [editor, setEditor] = useState<Policy | "new" | null>(null);
  const [policyId, setPolicyId] = useState("");
  const [kind, setKind] = useState<ProvisioningObjectKind>("device");
  const [objectId, setObjectId] = useState("");
  const [hostid, setHostid] = useState("");
  const [includeRetired, setIncludeRetired] = useState(false);
  const [bindingId, setBindingId] = useState("");
  const [confirmation, setConfirmation] = useState<Confirmation | null>(null);
  const [error, setError] = useState(false);

  const policies = useQuery({ queryKey: ["provisioning", "policies", sourceId], queryFn: () => listPolicies(sourceId) });
  const writer = useQuery({ queryKey: ["provisioning", "writer", sourceId], queryFn: () => getWriterCredential(sourceId) });
  const summary = useQuery({ queryKey: ["provisioning", "summary"], queryFn: getSummary });
  const bindings = useQuery({
    queryKey: ["provisioning", "bindings", sourceId, includeRetired],
    queryFn: () => listBindings(sourceId, includeRetired),
  });
  const journal = useQuery({
    queryKey: ["provisioning", "journal", bindingId],
    queryFn: () => listJournal(bindingId),
    enabled: !!bindingId,
  });
  const preview = useMutation({
    mutationFn: ({ objectKind, object }: { objectKind: string; object: string }) =>
      getPreview(sourceId, objectKind, object),
  });
  const mutation = useMutation({
    mutationFn: (action: () => Promise<unknown>) => action(),
    onSuccess: () => {
      setError(false);
      setEditor(null);
      setConfirmation(null);
      void qc.invalidateQueries({ queryKey: ["provisioning"] });
      preview.reset();
    },
    onError: () => {
      setError(true);
      setConfirmation(null);
    },
  });
  const run = (action: () => Promise<unknown>) => {
    setError(false);
    mutation.mutate(action);
  };
  const requestConfirmation = (title: string, description: string, action: () => void) =>
    setConfirmation({ title, description, action });
  const failure = (value: unknown) =>
    value instanceof ApiError && value.status === 403
      ? t("observability.provisioning.forbidden")
      : t("observability.provisioning.operationFailed");
  const result = preview.data;
  const selected = policies.data?.find((policy) => policy.id === policyId);
  const canActivate =
    canUpdate &&
    !!selected &&
    !!result &&
    result.can_activate &&
    result.source_id === sourceId &&
    result.object_id === objectId &&
    result.object_kind === kind &&
    result.matched_policy_ids.includes(selected.id) &&
    result.activation_blockers.length === 0;
  const listState = (pending: boolean, failed: boolean, err: unknown) =>
    pending
      ? <PageState kind="loading" />
      : failed ? <PageState kind="error" title={failure(err)} /> : null;
  const empty = <p className="text-sm text-muted-foreground">{t("observability.provisioning.noEntries")}</p>;

  return (
    <div className="space-y-6">
      <section className="space-y-3 border-t pt-4">
        <h3 className="font-semibold">{t("observability.provisioning.writerCredential")}</h3>
        {listState(writer.isPending, writer.isError, writer.error)}
        {writer.data && (
          <p role="status" className="text-sm">
            <Badge variant={writer.data.writer_bound ? "status-active" : "status-offline"}>
              {t(writer.data.writer_bound
                ? "observability.provisioning.writerBound"
                : "observability.provisioning.writerNotBound")}
            </Badge>
          </p>
        )}
        <div className="max-w-lg">
          <AutomationSecretSelect
            label={t("observability.provisioning.writerSecret")}
            value={secret || null}
            onChange={(value) => setSecret(value ?? "")}
            secrets={secrets}
            noneLabel={t("observability.provisioning.selectSecret")}
            help={t("observability.provisioning.writerSecretHint")}
            disabled={!canUpdate}
          />
        </div>
        <div className="flex flex-wrap gap-2">
          <Button
            disabled={!canUpdate || !secret || mutation.isPending}
            onClick={() =>
              run(async () => {
                const response = await setWriterCredential(sourceId, secret);
                qc.setQueryData(["provisioning", "writer", sourceId], response);
                setSecret("");
              })
            }
          >
            {t("observability.provisioning.bind")}
          </Button>
          <Button
            variant="outline"
            disabled={!canUpdate || mutation.isPending}
            onClick={() =>
              requestConfirmation(
                t("observability.provisioning.clear"),
                t("observability.provisioning.clearHint"),
                () => run(async () => {
                  const response = await setWriterCredential(sourceId, null);
                  qc.setQueryData(["provisioning", "writer", sourceId], response);
                  setSecret("");
                }),
              )
            }
          >
            {t("observability.provisioning.clear")}
          </Button>
        </div>
      </section>

      {error && <PageState kind="error" title={t("observability.provisioning.operationFailed")} />}

      <section className="space-y-3 border-t pt-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 className="font-semibold">{t("observability.provisioning.policies")}</h3>
          {canCreate && <Button variant="outline" onClick={() => setEditor("new")}>{t("observability.provisioning.newPolicy")}</Button>}
        </div>
        {listState(policies.isPending, policies.isError, policies.error)}
        {policies.data && (policies.data.length ? (
          <ul className="divide-y">
            {policies.data.map((policy) => (
              <li key={policy.id} className="flex flex-col gap-2 py-2 min-[720px]:flex-row min-[720px]:items-center">
                <label className="flex min-w-0 flex-1 items-start gap-2 text-sm">
                  <input
                    type="radio"
                    name="provisioning-policy"
                    className="mt-1 shrink-0"
                    checked={policyId === policy.id}
                    onChange={() => setPolicyId(policy.id)}
                  />
                  <span className="min-w-0">
                    <span className="block truncate">{policy.name ?? policy.scope_type}</span>
                    <span className="text-muted-foreground">
                      {t("observability.provisioning.revision")} {policy.revision} · {entities.resolveScopeName(policy.scope_type, policy.scope_id) || policy.scope_type}
                    </span>
                  </span>
                  <Badge variant={policy.writer_enabled ? "status-active" : "status-neutral"}>
                    {t(policy.writer_enabled
                      ? "observability.provisioning.writerActive"
                      : "observability.provisioning.writerInactive")}
                  </Badge>
                </label>
                <div className="flex flex-wrap gap-2 pl-6 min-[720px]:pl-0">
                  {canUpdate && <Button variant="outline" onClick={() => setEditor(policy)}>{t("edit")}</Button>}
                  {canDelete && (
                    <Button
                      variant="outline"
                      onClick={() =>
                        requestConfirmation(
                          t("delete"),
                          t("observability.provisioning.deleteHint"),
                          () => run(() => deletePolicy(policy.id)),
                        )
                      }
                    >
                      {t("delete")}
                    </Button>
                  )}
                </div>
              </li>
            ))}
          </ul>
        ) : empty)}
        {editor && (
          <PolicyEditor
            key={editor === "new" ? "new" : editor.id}
            sourceId={sourceId}
            catalog={catalog}
            policy={editor === "new" ? undefined : editor}
            saving={mutation.isPending}
            canWrite={editor === "new" ? canCreate : canUpdate}
            onCancel={() => setEditor(null)}
            onSave={(input: PolicyInput, id?: string) => {
              const save = () => run(() => savePolicy(input, id));
              if (input.spec?.template_removal === "clear") {
                requestConfirmation(
                  t("save"),
                  t("observability.provisioning.templateClearHint"),
                  save,
                );
              } else {
                save();
              }
            }}
          />
        )}
      </section>

      <section className="space-y-3 border-t pt-4">
        <h3 className="font-semibold">{t("observability.provisioning.preview")}</h3>
        <FormGrid className="max-w-3xl gap-4 sm:grid-cols-2">
          <FormSelect
            label={t("observability.provisioning.objectKind")}
            value={kind}
            onValueChange={(value) => {
              setKind(value);
              setObjectId("");
              preview.reset();
            }}
            options={PROVISIONING_OBJECT_KINDS.map((value) => ({
              value,
              label: t(`observability.provisioning.kind.${value}`),
            }))}
            disabled={!canUpdate && !canCreate}
          />
          <FormField htmlFor="provisioning-object" label={t("observability.provisioning.object")}>
            <FormFieldControl>
              <EntitySelect
                id="provisioning-object"
                value={objectId}
                onValueChange={(value) => {
                  setObjectId(value);
                  preview.reset();
                }}
                placeholder={t("observability.provisioning.pickObject")}
                searchPlaceholder={t("observability.provisioning.searchObject")}
                items={entities.objectOptions[kind].map((option) => ({ id: option.id, label: option.name }))}
              />
            </FormFieldControl>
          </FormField>
        </FormGrid>
        <Button
          variant="outline"
          disabled={!objectId || preview.isPending}
          onClick={() => preview.mutate({ objectKind: kind, object: objectId })}
        >
          {t("observability.provisioning.runPreview")}
        </Button>
        {preview.isPending && <PageState kind="loading" />}
        {preview.isError && <PageState kind="error" title={failure(preview.error)} />}
        {result && (
          <div className="space-y-2 text-sm">
            <p>
              {result.object_name} · {t("observability.provisioning.matchedRevision")}: {result.policy_revision ?? "—"} · {t("observability.provisioning.desiredName")}: {desiredName(result.desired) ?? "—"}
            </p>
            <p>
              {t("observability.provisioning.currentHost")}: {result.current_name ?? "—"} ({result.current_hostid ?? "—"}) · {t("observability.provisioning.ownedByPiping")}: {t(result.owned_by_piping
                ? "observability.provisioning.yes"
                : "observability.provisioning.no")} · {t("observability.provisioning.canActivate")}: {t(result.can_activate
                  ? "observability.provisioning.yes"
                  : "observability.provisioning.no")}
            </p>
            {!result.has_policy && <p>{t("observability.provisioning.noPolicy")}</p>}
            {([
              ["observability.provisioning.changes", result.changes.map((change) => `${change.action}: ${change.target} — ${change.detail}`)],
              ["observability.provisioning.conflicts", result.conflicts],
              ["observability.provisioning.warnings", result.warnings],
              ["observability.provisioning.activationBlockers", result.activation_blockers],
            ] as const).map(([label, entries]) => (
              <div key={label}>
                <h4 className="font-medium">{t(label)}</h4>
                {entries.length ? (
                  <ul className="list-disc pl-5">
                    {entries.map((entry, index) => <li key={index} className="break-words">{entry}</li>)}
                  </ul>
                ) : empty}
              </div>
            ))}
          </div>
        )}
        <p className="text-sm text-muted-foreground">{t("observability.provisioning.activateHint")}</p>
        <Button
          disabled={!canActivate || mutation.isPending}
          onClick={() => {
            if (selected && canActivate) {
              requestConfirmation(
                t("observability.provisioning.confirmActivation"),
                t("observability.provisioning.activationHint"),
                () => run(() => activatePolicy(selected.id, selected.revision)),
              );
            }
          }}
        >
          {t("observability.provisioning.activate")}
        </Button>
      </section>

      <section className="space-y-3 border-t pt-4">
        <h3 className="font-semibold">{t("observability.provisioning.adopt")}</h3>
        <p className="text-sm text-muted-foreground">{t("observability.provisioning.adoptHint")}</p>
        <p className="text-sm">
          {t("observability.provisioning.object")}: {entities.resolveObjectName(kind, objectId) || t("observability.provisioning.pickObject")}
        </p>
        <div className="max-w-lg">
          <FormField htmlFor="provisioning-hostid" label={t("observability.provisioning.hostId")}>
            <FormFieldControl>
              <Input
                id="provisioning-hostid"
                value={hostid}
                inputMode="numeric"
                onChange={(event) => setHostid(event.target.value)}
              />
            </FormFieldControl>
          </FormField>
        </div>
        <Button
          variant="outline"
          disabled={!canCreate || !objectId || !/^\d+$/.test(hostid) || mutation.isPending}
          onClick={() =>
            requestConfirmation(
              t("observability.provisioning.confirmAdoption"),
              t("observability.provisioning.adoptHint"),
              () => run(() => adoptHost(sourceId, kind, objectId, hostid)),
            )
          }
        >
          {t("observability.provisioning.adopt")}
        </Button>
      </section>

      <section className="space-y-3 border-t pt-4">
        <h3 className="font-semibold">{t("observability.provisioning.bindings")}</h3>
        {listState(summary.isPending, summary.isError, summary.error)}
        {summary.data && (
          <p className="break-words text-sm">
            {Object.entries(summary.data).map(([key, value]) => `${key}: ${value}`).join(" · ")}
          </p>
        )}
        <FormField htmlFor="provisioning-include-retired" label={t("observability.provisioning.includeRetired")}>
          <FormFieldControl>
            <Switch
              id="provisioning-include-retired"
              checked={includeRetired}
              onCheckedChange={setIncludeRetired}
            />
          </FormFieldControl>
        </FormField>
        {listState(bindings.isPending, bindings.isError, bindings.error)}
        {bindings.data && (bindings.data.length ? (
          <div className="overflow-x-auto">
            <table className="block w-full text-left text-sm min-[720px]:table">
              <thead className="hidden min-[720px]:table-header-group">
                <tr>
                  <th>{t("observability.provisioning.object")}</th>
                  <th>{t("observability.provisioning.state")}</th>
                  <th>{t("observability.provisioning.hostId")}</th>
                  <th>{t("observability.provisioning.revision")}</th>
                  <th>{t("observability.provisioning.lastSync")}</th>
                  <th>{t("actions")}</th>
                </tr>
              </thead>
              <tbody className="block min-[720px]:table-row-group">
                {bindings.data.map((item) => (
                  <tr key={item.id} className="block border-t py-3 align-top min-[720px]:table-row">
                    <td className="block pr-3 min-[720px]:table-cell min-[720px]:py-3">
                      {item.object_name}
                      {item.last_error && <p>{t("observability.provisioning.operationFailed")}</p>}
                    </td>
                    <td className="block pr-3 min-[720px]:table-cell min-[720px]:py-3">
                      <Badge variant="status-neutral">{item.state}</Badge>
                    </td>
                    <td className="block pr-3 min-[720px]:table-cell min-[720px]:py-3">
                      <span className="min-[720px]:hidden">{t("observability.provisioning.hostId")}: </span>
                      {item.zabbix_hostid ?? "—"}
                    </td>
                    <td className="block pr-3 min-[720px]:table-cell min-[720px]:py-3">
                      <span className="min-[720px]:hidden">{t("observability.provisioning.revision")}: </span>
                      {item.revision}
                    </td>
                    <td className="block pr-3 min-[720px]:table-cell min-[720px]:py-3">
                      <span className="min-[720px]:hidden">{t("observability.provisioning.lastSync")}: </span>
                      {item.last_synced_at ?? "—"}
                    </td>
                    <td className="block py-2 min-[720px]:table-cell min-[720px]:py-3">
                      <div className="flex flex-wrap gap-2">
                        {(["reconcile", "pause", "resume"] as const).map((action) =>
                          canUpdate ? (
                            <Button
                              key={action}
                              variant="outline"
                              disabled={mutation.isPending}
                              onClick={() => run(() => bindingAction(item.id, action))}
                            >
                              {t(`observability.provisioning.${action}`)}
                            </Button>
                          ) : null,
                        )}
                        {canDelete && (
                          <Button
                            variant="outline"
                            disabled={mutation.isPending}
                            onClick={() =>
                              requestConfirmation(
                                t("observability.provisioning.retire"),
                                t("observability.provisioning.retireHint"),
                                () => run(() => bindingAction(item.id, "retire")),
                              )
                            }
                          >
                            {t("observability.provisioning.retire")}
                          </Button>
                        )}
                        <Button variant="outline" onClick={() => setBindingId(item.id)}>
                          {t("observability.provisioning.journal")}
                        </Button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : empty)}
      </section>

      {bindingId && (
        <section className="space-y-3 border-t pt-4">
          <h3 className="font-semibold">{t("observability.provisioning.journal")}</h3>
          {listState(journal.isPending, journal.isError, journal.error)}
          {journal.data && (journal.data.length ? (
            <ul className="divide-y">
              {journal.data.map((entry) => {
                const details = entry.details && typeof entry.details === "object" && !Array.isArray(entry.details)
                  ? entry.details as Record<string, unknown>
                  : {};
                const safeHost = typeof details.hostid === "string" && /^\d+$/.test(details.hostid)
                  ? details.hostid
                  : null;
                return (
                  <li key={entry.id} className="space-y-1 py-2 text-sm">
                    <p>
                      <span className="font-medium">{entry.action}</span> · {entry.outcome} · {entry.created_at}
                      {entry.revision != null && <> · {t("observability.provisioning.revision")} {entry.revision}</>}
                    </p>
                    <p className="break-words text-muted-foreground">{entry.summary}</p>
                    {safeHost && <p>{t("observability.provisioning.hostId")}: {safeHost}</p>}
                    {entry.error_code && <p>{t("observability.provisioning.errorCode")}: {entry.error_code}</p>}
                  </li>
                );
              })}
            </ul>
          ) : empty)}
        </section>
      )}

      <ConfirmDeleteDialog
        open={confirmation !== null}
        onOpenChange={(open) => {
          if (!open && !mutation.isPending) setConfirmation(null);
        }}
        title={confirmation?.title}
        description={confirmation?.description}
        cancelLabel={t("cancel")}
        confirmLabel={t("confirm")}
        cancelDisabled={mutation.isPending}
        confirmProps={{
          disabled: mutation.isPending,
          "aria-busy": mutation.isPending,
          onClick: (event) => {
            event.preventDefault();
            const action = confirmation?.action;
            if (!action || mutation.isPending) return;
            action();
          },
        }}
      />
    </div>
  );
}
