import { useMemo, useState } from "react";
import { useNavigate, useParams } from "react-router";
import { useTranslation } from "react-i18next";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Eye, Plus, Trash2 } from "lucide-react";

import { useApiMutation } from "@/shared/api/hooks";
import type { ApiError } from "@/shared/api/client";
import { RequireCapability } from "@/shared/auth/permissions";
import { notify } from "@/shared/lib/notifications";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import { Switch } from "@/shared/ui-primitives/switch";
import EntityEditorPage from "@/shared/ui-shared/EntityEditorPage";
import FormField, { FormFieldControl } from "@/shared/ui-shared/FormField";
import FormSection from "@/shared/ui-shared/FormSection";
import FormSelect from "@/shared/ui-shared/FormSelect";
import PageState from "@/shared/ui-shared/PageState";
import {
  createStaticTargetGroup,
  getStaticTargetGroup,
  listExporters,
  previewStaticTargetGroup,
  updateStaticTargetGroup,
  type ExporterCatalogItem,
  type StaticTargetGroupDetail,
  type StaticTargetGroupPreviewResponse,
  type StaticTargetGroupRequest,
  type StaticTargetRequest,
} from "@/features/observability/api";
import SdTargetGroups from "./SdTargetGroups";
import {
  EXPORTERS_KEY,
  STATIC_TARGET_GROUPS_KEY,
  SERVICE_DISCOVERY_PREVIEW_KEY,
  staticTargetGroupKey,
} from "./keys";
import {
  OBSERVABILITY_ENTITY_ROUTES,
  observabilityListHref,
  observabilityRecordHref,
} from "./observabilityRoutes";

function slugify(value: string): string {
  return value
    .toLowerCase()
    .trim()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

interface TargetDraft {
  key: string;
  address: string;
  labels: string;
  enabled: boolean;
}

interface DraftState {
  name: string;
  slug: string;
  slugTouched: boolean;
  exporterId: string;
  owner: string;
  description: string;
  scheme: string;
  defaultPort: string;
  metricsPath: string;
  job: string;
  labels: string;
  enabled: boolean;
  targets: TargetDraft[];
}

function labelsText(labels: unknown): string {
  return labels && typeof labels === "object" && Object.keys(labels).length
    ? JSON.stringify(labels, null, 2)
    : "";
}

function newTarget(): TargetDraft {
  return { key: crypto.randomUUID(), address: "", labels: "", enabled: true };
}

const EMPTY_DRAFT: DraftState = {
  name: "",
  slug: "",
  slugTouched: false,
  exporterId: "",
  owner: "",
  description: "",
  scheme: "http",
  defaultPort: "",
  metricsPath: "/metrics",
  job: "",
  labels: "",
  enabled: true,
  targets: [newTarget()],
};

function draftFromDetail(detail: StaticTargetGroupDetail): DraftState {
  const group = detail.group;
  return {
    name: group.name,
    slug: group.slug,
    slugTouched: true,
    exporterId: group.exporter_id,
    owner: group.owner ?? "",
    description: group.description ?? "",
    scheme: group.scheme,
    defaultPort: group.default_port != null ? String(group.default_port) : "",
    metricsPath: group.metrics_path,
    job: group.job ?? "",
    labels: labelsText(group.labels),
    enabled: group.enabled,
    targets: [...detail.targets]
      .sort((left, right) => left.sort_order - right.sort_order)
      .map((target) => ({
        key: target.id,
        address: target.address,
        labels: labelsText(target.labels),
        enabled: target.enabled,
      })),
  };
}

const { base, view } = OBSERVABILITY_ENTITY_ROUTES.externalTargets;

interface ExternalTargetFormProps {
  detail: StaticTargetGroupDetail | null;
  exporters: ExporterCatalogItem[];
}

const ExternalTargetForm = ({ detail, exporters }: ExternalTargetFormProps) => {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const qc = useQueryClient();
  const [baseline] = useState<DraftState>(() =>
    detail ? draftFromDetail(detail) : EMPTY_DRAFT,
  );
  const [draft, setDraft] = useState<DraftState>(baseline);
  const [fieldErrors, setFieldErrors] = useState<Record<string, string>>({});
  const [saveError, setSaveError] = useState<string | null>(null);
  const [previewError, setPreviewError] = useState<string | null>(null);

  const effectiveSlug = draft.slugTouched ? draft.slug : slugify(draft.name);
  const back = () => {
    if (mutation.isPending) return;
    void navigate(
      detail ? observabilityRecordHref(base, detail.group.id) : observabilityListHref(view),
    );
  };

  // Every draft edit clears a previous validation/preview result so the operator
  // never acts on a preview that no longer matches the fields.
  const edit = (mutator: (prev: DraftState) => DraftState) => {
    if (mutation.isPending) return;
    preview.reset();
    if (previewError) setPreviewError(null);
    if (saveError) setSaveError(null);
    setDraft(mutator);
  };

  const set = <K extends keyof DraftState>(key: K, value: DraftState[K]) => {
    edit((prev) => ({ ...prev, [key]: value }));
  };

  const selectedExporter = useMemo(
    () => exporters.find((exporter) => exporter.id === draft.exporterId),
    [exporters, draft.exporterId],
  );

  const exporterOptions = useMemo(() => {
    const options = exporters.map((exporter) => ({
      value: exporter.id,
      label: (
        <>
          {exporter.name}
          <span className="ml-1 font-mono text-xs text-muted-foreground">
            ({exporter.slug})
          </span>
        </>
      ),
    }));
    if (detail && !options.some((option) => option.value === detail.group.exporter_id)) {
      options.push({
        value: detail.group.exporter_id,
        label: <>{detail.group.exporter_name}</>,
      });
    }
    return options;
  }, [detail, exporters]);

  const invalidate = () => {
    void qc.invalidateQueries({ queryKey: STATIC_TARGET_GROUPS_KEY });
    void qc.invalidateQueries({ queryKey: SERVICE_DISCOVERY_PREVIEW_KEY });
    if (detail) void qc.invalidateQueries({ queryKey: staticTargetGroupKey(detail.group.id) });
  };

  const mutation = useApiMutation<StaticTargetGroupDetail, StaticTargetGroupRequest>({
    mutationFn: (body) =>
      detail ? updateStaticTargetGroup(detail.group.id, body) : createStaticTargetGroup(body),
    onSuccess: (saved) => {
      invalidate();
      notify(
        "success",
        detail
          ? t("observability.externalTargets.updated", { defaultValue: "Target group updated" })
          : t("observability.externalTargets.created", { defaultValue: "Target group created" }),
      );
      void navigate(observabilityRecordHref(base, saved.group.id));
    },
    onError: (err: ApiError) => {
      // The backend answers validation failures with `details.fields`; keep the
      // message and the per-field text so the operator sees what to fix without
      // losing the draft.
      setSaveError(err.message);
      if (err.fields) {
        setFieldErrors((current) => ({ ...current, ...err.fields }));
      }
    },
  });

  const preview = useApiMutation<StaticTargetGroupPreviewResponse, StaticTargetGroupRequest>({
    mutationFn: (body) => previewStaticTargetGroup(body),
    onError: (err: ApiError) => setPreviewError(err.message),
  });

  type ParsedLabels =
    | { ok: true; labels: Record<string, unknown> | null }
    | { ok: false };

  const parseLabels = (raw: string): ParsedLabels => {
    const trimmed = raw.trim();
    if (!trimmed) return { ok: true, labels: null };
    try {
      const parsed: unknown = JSON.parse(trimmed);
      if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
        return { ok: false };
      }
      return { ok: true, labels: parsed as Record<string, unknown> };
    } catch {
      return { ok: false };
    }
  };

  const buildBody = (): StaticTargetGroupRequest | null => {
    const errors: Record<string, string> = {};
    const labelsInvalid = t("observability.sd.labelsInvalid", {
      defaultValue: "Labels must be a JSON object.",
    });
    const name = draft.name.trim();
    if (!name) {
      errors.name = t("observability.externalTargets.nameRequired", {
        defaultValue: "Name is required.",
      });
    }
    if (!effectiveSlug) {
      errors.slug = t("observability.externalTargets.slugRequired", {
        defaultValue: "Slug must contain letters or digits.",
      });
    }
    if (!draft.exporterId) {
      errors.exporter_id = t("observability.externalTargets.exporterRequired", {
        defaultValue: "Select an exporter profile.",
      });
    }

    let defaultPort: number | null = null;
    if (draft.defaultPort.trim()) {
      const parsed = Number(draft.defaultPort);
      if (!Number.isInteger(parsed) || parsed < 1 || parsed > 65535) {
        errors.default_port = t("observability.externalTargets.defaultPortInvalid", {
          defaultValue: "Port must be a whole number between 1 and 65535.",
        });
      } else {
        defaultPort = parsed;
      }
    }

    const groupLabels = parseLabels(draft.labels);
    if (!groupLabels.ok) errors.labels = labelsInvalid;

    const targets: StaticTargetRequest[] = [];
    const seen = new Set<string>();
    draft.targets.forEach((target, index) => {
      const address = target.address.trim();
      if (!address) {
        errors.targets ??= t("observability.externalTargets.addressRequired", {
          defaultValue: "Every target needs an address.",
        });
        return;
      }
      const identity = address.toLocaleLowerCase();
      if (seen.has(identity)) {
        errors.targets = t("observability.externalTargets.duplicateAddress", {
          address,
          defaultValue:
            "Duplicate address `{{address}}` in this group. Each target must be listed once.",
        });
        return;
      }
      seen.add(identity);
      const targetLabels = parseLabels(target.labels);
      if (!targetLabels.ok) {
        errors[`targets.${index}.labels`] = labelsInvalid;
        return;
      }
      targets.push({
        address,
        labels: targetLabels.labels ?? undefined,
        enabled: target.enabled,
      });
    });
    if (draft.targets.length === 0) {
      errors.targets ??= t("observability.externalTargets.targetsRequired", {
        defaultValue: "Add at least one target address.",
      });
    }

    setFieldErrors(errors);
    if (Object.keys(errors).length > 0) return null;
    setSaveError(null);
    setPreviewError(null);
    return {
      name,
      slug: effectiveSlug,
      exporter_id: draft.exporterId,
      description: draft.description.trim() || null,
      owner: draft.owner.trim() || null,
      scheme: draft.scheme,
      default_port: defaultPort,
      metrics_path: draft.metricsPath.trim() || null,
      job: draft.job.trim() || null,
      labels: groupLabels.ok ? (groupLabels.labels ?? {}) : {},
      enabled: draft.enabled,
      targets,
    };
  };

  const submit = () => {
    if (!canSubmit) return;
    setSaveError(null);
    const body = buildBody();
    if (!body) return;
    mutation.mutate(body);
  };

  const runPreview = () => {
    if (mutation.isPending || preview.isPending) return;
    const body = buildBody();
    if (!body) return;
    preview.mutate(body);
  };

  const canSubmit =
    !!draft.name.trim() &&
    !!effectiveSlug &&
    !!draft.exporterId &&
    draft.targets.length > 0 &&
    draft.targets.every((target) => !!target.address.trim()) &&
    !mutation.isPending;

  const addTarget = () => {
    edit((prev) => ({ ...prev, targets: [...prev.targets, newTarget()] }));
  };

  const removeTarget = (key: string) => {
    edit((prev) => ({
      ...prev,
      targets: prev.targets.filter((target) => target.key !== key),
    }));
  };

  const updateTarget = <K extends keyof TargetDraft>(key: string, field: K, value: TargetDraft[K]) => {
    edit((prev) => ({
      ...prev,
      targets: prev.targets.map((target) =>
        target.key === key ? { ...target, [field]: value } : target,
      ),
    }));
  };

  const saving = mutation.isPending;
  const errorBanner = saveError || Object.keys(fieldErrors).length > 0
    ? (
        <div
          role="alert"
          className="grid gap-1 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-sm text-destructive"
        >
          <span className="font-medium">
            {saveError
              ? t("observability.workflow.saveFailed", {
                  defaultValue: "Could not save. Your draft is retained. Try again.",
                })
              : t("observability.externalTargets.validationFailed", {
                  defaultValue: "Fix the highlighted fields. Your draft is retained.",
                })}
          </span>
          {saveError && <span className="break-words text-xs">{saveError}</span>}
          {Object.entries(fieldErrors).map(([field, message]) => (
            <span key={field} className="break-words text-xs">
              {field}: {message}
            </span>
          ))}
        </div>
      )
    : undefined;

  return (
    <EntityEditorPage
      scope="routed"
      title={t(
        detail
          ? "observability.externalTargets.editTitle"
          : "observability.externalTargets.createTitle",
        {
          defaultValue: detail
            ? "Edit external target group"
            : "New external target group",
        },
      )}
      description={t("observability.externalTargets.dialogDescription", {
        defaultValue:
          "Prometheus endpoints that are not inventory hosts. No host labels are added.",
      })}
      onBack={back}
      backLabel={t("back")}
      onCancel={back}
      cancelLabel={t("cancel")}
      onSave={submit}
      saveLabel={t(detail ? "save" : "create")}
      saving={saving}
      saveDisabled={!canSubmit}
      dirty={JSON.stringify(draft) !== JSON.stringify(baseline)}
      dirtyMessage={t("editor.unsavedChanges")}
      error={errorBanner}
    >
      <fieldset disabled={saving} className="grid min-w-0 gap-4">
        <div className="grid gap-4 sm:grid-cols-2">
          <FormField
            htmlFor="external-target-name"
            label={t("observability.externalTargets.name", { defaultValue: "Name" })}
            required
            error={fieldErrors.name}
            className="grid gap-1.5"
          >
            <FormFieldControl>
              <Input
                id="external-target-name"
                className="text-sm"
                value={draft.name}
                onChange={(event) => set("name", event.target.value)}
              />
            </FormFieldControl>
          </FormField>
          <FormField
            htmlFor="external-target-slug"
            label={t("observability.source.slug", { defaultValue: "Slug" })}
            required
            error={fieldErrors.slug}
            className="grid gap-1.5"
          >
            <FormFieldControl>
              <Input
                id="external-target-slug"
                className="text-sm font-mono"
                value={effectiveSlug}
                onChange={(event) => {
                  set("slug", event.target.value);
                  set("slugTouched", true);
                }}
              />
            </FormFieldControl>
          </FormField>
        </div>

        <FormSelect
          id="external-target-exporter"
          label={t("observability.sd.exporter", { defaultValue: "Exporter" })}
          required
          value={draft.exporterId}
          disabled={saving}
          onValueChange={(value) => set("exporterId", value)}
          options={exporterOptions}
          help={t("observability.externalTargets.exporterHint", {
            defaultValue:
              "The exporter profile supplies its labels and default job; it is not applied to inventory hosts.",
          })}
          className="grid gap-1.5"
        />
        {fieldErrors.exporter_id && (
          <p role="alert" className="text-xs text-status-negative">
            {fieldErrors.exporter_id}
          </p>
        )}

        <div className="grid gap-4 sm:grid-cols-2">
          <FormField
            htmlFor="external-target-owner"
            label={t("observability.externalTargets.owner", { defaultValue: "Owner" })}
            className="grid gap-1.5"
          >
            <FormFieldControl>
              <Input
                id="external-target-owner"
                className="text-sm"
                value={draft.owner}
                onChange={(event) => set("owner", event.target.value)}
                placeholder={t("observability.externalTargets.ownerPlaceholder", {
                  defaultValue: "Team or person responsible for these endpoints",
                })}
              />
            </FormFieldControl>
          </FormField>
          <FormField
            htmlFor="external-target-description"
            label={t("description", { defaultValue: "Description" })}
            className="grid gap-1.5"
          >
            <FormFieldControl>
              <textarea
                id="external-target-description"
                className="control-surface min-h-[38px] rounded-md px-3 py-2 text-sm"
                value={draft.description}
                onChange={(event) => set("description", event.target.value)}
                rows={2}
              />
            </FormFieldControl>
          </FormField>
        </div>

        <FormSection
          title={t("observability.externalTargets.scrape", { defaultValue: "Scrape settings" })}
          contentClassName="grid gap-4 sm:grid-cols-2"
        >
          <FormSelect
            id="external-target-scheme"
            label={t("observability.sd.scheme", { defaultValue: "Scheme" })}
            value={draft.scheme}
            disabled={saving}
            onValueChange={(value) => set("scheme", value)}
            options={[
              { value: "http", label: "http" },
              { value: "https", label: "https" },
            ]}
            className="grid gap-1.5"
          />
          <FormField
            htmlFor="external-target-default-port"
            label={t("observability.externalTargets.defaultPort", {
              defaultValue: "Default port (optional)",
            })}
            error={fieldErrors.default_port}
            help={t("observability.externalTargets.defaultPortHint", {
              defaultValue:
                "Appended to addresses that carry no port. Targets with their own port keep it.",
            })}
            className="grid gap-1.5"
          >
            <FormFieldControl>
              <Input
                id="external-target-default-port"
                type="number"
                min={1}
                max={65535}
                className="text-sm text-center font-mono"
                value={draft.defaultPort}
                onChange={(event) => set("defaultPort", event.target.value)}
                placeholder={
                  selectedExporter?.default_port != null
                    ? String(selectedExporter.default_port)
                    : undefined
                }
              />
            </FormFieldControl>
          </FormField>
          <FormField
            htmlFor="external-target-metrics-path"
            label={t("observability.sd.metricsPath", { defaultValue: "Metrics path" })}
            className="grid gap-1.5"
          >
            <FormFieldControl>
              <Input
                id="external-target-metrics-path"
                className="text-sm font-mono"
                value={draft.metricsPath}
                onChange={(event) => set("metricsPath", event.target.value)}
                placeholder={selectedExporter?.default_metrics_path ?? "/metrics"}
              />
            </FormFieldControl>
          </FormField>
          <FormField
            htmlFor="external-target-job"
            label={t("observability.externalTargets.job", {
              defaultValue: "Job (optional)",
            })}
            error={fieldErrors.job}
            help={t("observability.externalTargets.jobHint", {
              defaultValue: "Overrides the exporter default job for this group.",
            })}
            className="grid gap-1.5"
          >
            <FormFieldControl>
              <Input
                id="external-target-job"
                className="text-sm"
                value={draft.job}
                onChange={(event) => set("job", event.target.value)}
                placeholder={selectedExporter?.default_job}
              />
            </FormFieldControl>
          </FormField>
          <FormField
            htmlFor="external-target-labels"
            label={t("observability.sd.labels", { defaultValue: "Labels (JSON object)" })}
            error={fieldErrors.labels}
            className="sm:col-span-2"
          >
            <FormFieldControl>
              <textarea
                id="external-target-labels"
                className="control-surface min-h-[64px] rounded-md px-2 py-1.5 font-mono text-xs"
                value={draft.labels}
                onChange={(event) => set("labels", event.target.value)}
                placeholder={'{ "environment": "production" }'}
                spellCheck={false}
              />
            </FormFieldControl>
          </FormField>
        </FormSection>

        <FormSection
          title={t("observability.externalTargets.targets", { defaultValue: "Targets" })}
          description={t("observability.externalTargets.targetsHint", {
            defaultValue:
              "Bare host or host:port — no scheme, path, credentials or query string. IPv6 literals are bracketed.",
          })}
          action={
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="gap-1.5"
              onClick={addTarget}
              disabled={saving}
            >
              <Plus className="size-4" />
              {t("observability.externalTargets.addTarget", { defaultValue: "Add target" })}
            </Button>
          }
          contentClassName="grid gap-3"
        >
          {draft.targets.map((target, index) => (
            <div
              key={target.key}
              data-testid="external-target-row"
              className="grid gap-2 rounded-md border border-border p-3 sm:grid-cols-[minmax(0,1fr)_minmax(0,1fr)_auto] sm:items-end"
            >
              <FormField
                htmlFor={`external-target-address-${index}`}
                label={t("observability.externalTargets.address", { defaultValue: "Address" })}
                className="grid gap-1.5"
              >
                <FormFieldControl>
                  <Input
                    id={`external-target-address-${index}`}
                    className="text-sm font-mono"
                    value={target.address}
                    onChange={(event) => updateTarget(target.key, "address", event.target.value)}
                    placeholder="10.0.0.10:9100"
                  />
                </FormFieldControl>
              </FormField>
              <FormField
                htmlFor={`external-target-labels-${index}`}
                label={t("observability.externalTargets.targetLabels", {
                  defaultValue: "Labels (JSON)",
                })}
                error={fieldErrors[`targets.${index}.labels`]}
                className="grid gap-1.5"
              >
                <FormFieldControl>
                  <Input
                    id={`external-target-labels-${index}`}
                    className="text-sm font-mono"
                    value={target.labels}
                    onChange={(event) => updateTarget(target.key, "labels", event.target.value)}
                    placeholder={'{"cluster":"eu-west"}'}
                  />
                </FormFieldControl>
              </FormField>
              <div className="flex items-center justify-between gap-2 sm:pb-2">
                <label className="flex items-center gap-2 text-xs font-medium">
                  <span>{t("enabled", { defaultValue: "Enabled" })}</span>
                  <Switch
                    checked={target.enabled}
                    onCheckedChange={(value) => updateTarget(target.key, "enabled", value)}
                  />
                </label>
                <Button
                  type="button"
                  variant="ghost"
                  size="icon-sm"
                  aria-label={t("observability.externalTargets.removeTarget", {
                    defaultValue: "Remove target",
                  })}
                  onClick={() => removeTarget(target.key)}
                >
                  <Trash2 className="size-4" />
                </Button>
              </div>
            </div>
          ))}
          {fieldErrors.targets && (
            <p role="alert" className="text-xs text-status-negative">
              {fieldErrors.targets}
            </p>
          )}
        </FormSection>

        <label className="flex items-center justify-between gap-4 py-2">
          <span className="text-sm font-medium">
            {t("observability.sd.enabled", { defaultValue: "Enabled" })}
          </span>
          <Switch checked={draft.enabled} onCheckedChange={(value) => set("enabled", value)} />
        </label>

        <FormSection
          title={t("observability.externalTargets.previewTitle", {
            defaultValue: "Preview rendered targets",
          })}
          description={t("observability.externalTargets.previewHint", {
            defaultValue:
              "Validates the draft and shows exactly what service discovery would emit. Nothing is saved.",
          })}
          action={
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="gap-1.5"
              onClick={runPreview}
              disabled={saving || preview.isPending}
            >
              <Eye className="size-4" />
              {t("observability.externalTargets.preview", { defaultValue: "Preview" })}
            </Button>
          }
          contentClassName="grid gap-3"
        >
          {previewError && (
            <p role="alert" className="text-xs text-status-negative">
              {t("observability.externalTargets.previewFailed", {
                defaultValue: "Preview failed",
              })}
              : {previewError}
            </p>
          )}
          {preview.data ? (
            <>
              <p className="text-xs text-muted-foreground">
                {t("observability.targetsCount", {
                  count: preview.data.targets_count,
                  defaultValue: `${preview.data.targets_count} targets`,
                })}
              </p>
              {preview.data.groups.length === 0 ? (
                <p className="rounded-md border border-dashed border-border bg-background p-3 text-xs text-muted-foreground">
                  {t("observability.externalTargets.previewEmpty", {
                    defaultValue: "The draft renders no targets.",
                  })}
                </p>
              ) : (
                <div
                  data-testid="external-target-preview"
                  className="max-h-[26rem] overflow-auto rounded-md border border-border"
                >
                  <SdTargetGroups groups={preview.data.groups} />
                </div>
              )}
            </>
          ) : (
            !previewError && (
              <p className="text-xs text-muted-foreground">
                {t("observability.externalTargets.previewIdle", {
                  defaultValue: "Run the preview to check the emitted labels and targets.",
                })}
              </p>
            )
          )}
        </FormSection>
      </fieldset>
    </EntityEditorPage>
  );
};

/**
 * Routed create/edit page for a static (external) target group:
 * `/observability/external-targets/new` and `/:id/edit`.
 */
const ExternalTargetEditor = () => {
  const { id } = useParams();
  const { t } = useTranslation();
  const navigate = useNavigate();
  const groupQuery = useQuery({
    queryKey: staticTargetGroupKey(id ?? "new"),
    queryFn: () => getStaticTargetGroup(id!),
    enabled: !!id,
  });
  const detail = groupQuery.data?.group ? groupQuery.data : null;
  const exportersQuery = useQuery({
    queryKey: EXPORTERS_KEY,
    queryFn: () => listExporters(),
    staleTime: 60_000,
    enabled: !id || !!detail,
  });
  const pending = (!!id && groupQuery.isPending) || exportersQuery.isPending;
  const failed =
    (!!id && groupQuery.isError) || (exportersQuery.isError && !exportersQuery.data);
  const title = t(
    id
      ? "observability.externalTargets.editTitle"
      : "observability.externalTargets.createTitle",
    { defaultValue: id ? "Edit external target group" : "New external target group" },
  );

  if (pending || failed || (!!id && !detail)) {
    return (
      <EntityEditorPage
        scope="routed"
        title={title}
        onBack={() => {
          void navigate(observabilityListHref(view));
        }}
        backLabel={t("back")}
        cancelLabel={t("cancel")}
      >
        <PageState
          kind={pending ? "loading" : failed ? "error" : "empty"}
          title={t(
            pending
              ? "loading"
              : failed
                ? "observability.entityLoadFailed"
                : "observability.entityNotFound",
          )}
          action={
            failed ? (
              <Button
                variant="outline"
                onClick={() => {
                  void groupQuery.refetch();
                  void exportersQuery.refetch();
                }}
              >
                {t("retry")}
              </Button>
            ) : undefined
          }
        />
      </EntityEditorPage>
    );
  }

  return (
    <RequireCapability check={(permissions) => permissions.can(id ? "UPDATE" : "CREATE", "MONITORING")}>
      <ExternalTargetForm
        key={id ?? "new"}
        detail={detail}
        exporters={exportersQuery.data?.items ?? []}
      />
    </RequireCapability>
  );
};

export default ExternalTargetEditor;
