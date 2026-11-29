import { useId } from "react";
import { useTranslation } from "react-i18next";
import { RefreshCw } from "lucide-react";
import type { ApiError } from "@/shared/api/client";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import { Checkbox } from "@/shared/ui-primitives/checkbox";
import { Label } from "@/shared/ui-primitives/label";
import FormSection from "@/shared/ui-shared/FormSection";
import {
  TARGET_RULE_FIELD_LABEL_KEY,
  TARGET_RULE_MATCH_FIELDS,
  targetRuleKindKey,
  targetRulePreviewReasonKey,
  type TargetRuleMatchField,
} from "./targetRuleMatch";
import type { TargetRuleDraftPreview } from "./useTargetRuleDraftPreview";

interface TargetRulePreviewPanelProps {
  preview: TargetRuleDraftPreview;
  /** Name resolver for explain values; the stored id stays visible otherwise. */
  resolveValue?: (field: TargetRuleMatchField, value: string) => string | undefined;
  /** Confirmation of an authoritative zero-match preview, owned by the editor. */
  zeroConfirmation: {
    checked: boolean;
    onCheckedChange: (checked: boolean) => void;
  };
  /** True when the current preview matches no visible host. */
  canConfirmEmpty: boolean;
}

/** Map a preview failure to safe copy; the raw backend message is never shown. */
function previewErrorMessageKey(error: ApiError | null): string {
  if (error?.status === 403) return "observability.targetRules.errors.permission";
  if (error?.status === 400) return "observability.targetRules.errors.validation";
  return "observability.targetRules.errors.network";
}

function isKnownField(field: string): field is TargetRuleMatchField {
  return TARGET_RULE_MATCH_FIELDS.includes(field as TargetRuleMatchField);
}

/**
 * Live, server-computed preview of the exact draft, shown before saving.
 *
 * Counts come from the API response as-is: matched hosts, scrape-eligible hosts
 * and targets before collector grouping are three different numbers, and a
 * failed request shows an error instead of zeroes. Nothing here evaluates the
 * predicate locally.
 */
export function TargetRulePreviewPanel({
  preview,
  resolveValue,
  zeroConfirmation,
  canConfirmEmpty,
}: TargetRulePreviewPanelProps) {
  const { t } = useTranslation();
  const confirmId = useId();
  const status = preview.status;
  const copy = preview.preview;

  const counts = copy
    ? [
        {
          key: "matchedHosts",
          label: t("observability.targetRules.preview.matchedHosts"),
          value: copy.matched_host_count,
        },
        {
          key: "eligibleHosts",
          label: t("observability.targetRules.preview.eligibleHosts"),
          value: copy.scrape_eligible_host_count,
        },
        {
          key: "targetCount",
          label: t("observability.targetRules.preview.targetCount"),
          value: copy.target_count,
        },
      ]
    : [];

  const statusLabel =
    status === "ready"
      ? t("observability.targetRules.preview.ready")
      : status === "error"
        ? t("observability.targetRules.preview.failed")
        : status === "incomplete"
          ? t("observability.targetRules.preview.incomplete")
          : status === "stale"
            ? t("observability.targetRules.preview.staleBadge")
            : t("observability.targetRules.preview.pendingBadge");

  return (
    <FormSection
      title={t("observability.targetRules.preview.title")}
      description={t("observability.targetRules.preview.hint")}
      action={
        <Badge variant="outline" data-status={status}>
          {statusLabel}
        </Badge>
      }
    >
      <div className="grid min-w-0 gap-4" aria-live="polite">
        {status === "incomplete" && (
          <p className="text-sm text-muted-foreground">
            {t("observability.targetRules.preview.incompleteHint")}
          </p>
        )}

        {status === "pending" && (
          <p className="text-sm text-muted-foreground">
            {t("observability.targetRules.preview.pending")}
          </p>
        )}

        {status === "stale" && (
          <p className="text-sm text-status-warning">
            {t("observability.targetRules.preview.stale")}
          </p>
        )}

        {status === "error" && (
          <div role="alert" className="grid gap-3">
            <p className="text-sm text-status-warning">
              {t(previewErrorMessageKey(preview.error))}
            </p>
            <Button type="button" variant="outline" size="sm" className="justify-self-start" onClick={preview.refetch}>
              <RefreshCw className="size-4" />
              {t("observability.targetRules.preview.retry")}
            </Button>
          </div>
        )}

        {status === "ready" && copy && (
          <>
            <dl className="grid min-w-0 gap-3 sm:grid-cols-3">
              {counts.map((count) => (
                <div key={count.key} className="surface-inset min-w-0 rounded-md px-3 py-2">
                  <dt className="text-xs text-muted-foreground">{count.label}</dt>
                  <dd className="text-lg font-semibold tabular-nums">{count.value}</dd>
                </div>
              ))}
            </dl>

            <p className="text-xs text-muted-foreground">
              {t("observability.targetRules.preview.bounds", {
                scan: copy.scan_limit,
                budget: copy.target_budget,
              })}
            </p>

            {copy.matched_host_count === 0 ? (
              <div className="grid gap-3 rounded-md border border-status-warning/40 bg-status-warning/10 px-3 py-3">
                <p className="text-sm text-status-warning">
                  {t("observability.targetRules.preview.zeroMatches")}
                </p>
                <div className="flex items-start gap-2">
                  <Checkbox
                    id={confirmId}
                    checked={zeroConfirmation.checked}
                    onCheckedChange={(checked) => zeroConfirmation.onCheckedChange(checked === true)}
                    disabled={!canConfirmEmpty}
                  />
                  <Label htmlFor={confirmId} className="text-sm font-normal leading-relaxed">
                    {t("observability.targetRules.preview.zeroConfirm")}
                  </Label>
                </div>
                <p className="text-xs text-muted-foreground">
                  {t("observability.targetRules.preview.zeroConfirmHint")}
                </p>
              </div>
            ) : (
              <div className="grid min-w-0 gap-2">
                <p className="text-xs text-muted-foreground">
                  {t("observability.monitoring.hostsShown", {
                    shown: copy.hosts.length,
                    total: copy.matched_host_count,
                  })}
                </p>
                <ul className="grid min-w-0 gap-2">
                  {copy.hosts.map((host) => {
                    const reasonKey = targetRulePreviewReasonKey(host.reason);
                    const kindKey = targetRuleKindKey(host.kind);
                    return (
                      <li key={host.host_id} className="surface-inset grid min-w-0 gap-2 rounded-md px-3 py-2">
                        <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
                          <span className="min-w-0 break-words text-sm font-medium">{host.host_name}</span>
                          <span className="text-xs text-muted-foreground">
                            {kindKey ? t(kindKey) : host.kind}
                            {host.status ? ` · ${host.status}` : ""}
                          </span>
                          <Badge variant="outline" className="text-xs">
                            {reasonKey ? t(reasonKey) : t("observability.monitoring.state.covered")}
                          </Badge>
                          <span className="text-xs text-muted-foreground tabular-nums">
                            {t("observability.targetRules.preview.targetsCount", {
                              count: host.target_count,
                            })}
                          </span>
                        </div>
                        {host.explain.fields.length > 0 && (
                          <p className="flex min-w-0 flex-wrap gap-x-3 gap-y-1 text-xs">
                            {host.explain.fields.map((field) => (
                              <span key={field.field} className="min-w-0">
                                <span className="text-muted-foreground">
                                  {isKnownField(field.field)
                                    ? t(TARGET_RULE_FIELD_LABEL_KEY[field.field])
                                    : field.field}
                                  {": "}
                                </span>
                                <span className="break-all text-foreground">
                                  {field.matched_values
                                    .map((value) =>
                                      isKnownField(field.field)
                                        ? (resolveValue?.(field.field, value) ?? value)
                                        : value,
                                    )
                                    .join(", ")}
                                </span>
                              </span>
                            ))}
                          </p>
                        )}
                      </li>
                    );
                  })}
                </ul>
                {copy.has_more && (
                  <p className="text-xs text-muted-foreground">
                    {t("observability.targetRules.preview.moreHosts")}
                  </p>
                )}
              </div>
            )}
          </>
        )}
      </div>
    </FormSection>
  );
}

export default TargetRulePreviewPanel;
