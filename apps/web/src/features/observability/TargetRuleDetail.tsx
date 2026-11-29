import { Link, useParams } from "react-router";
import { useTranslation } from "react-i18next";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Pencil, Target, Trash2 } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import PageState from "@/shared/ui-shared/PageState";
import EntityDetail, { type EntityDetailField } from "@/shared/ui-shared/EntityDetail";
import { Button } from "@/shared/ui-primitives/button";
import { deleteTargetRule, getMonitoringCoverage, getTargetRule } from "./api";
import { invalidateMonitoringTargetRuleCaches } from "./keys";
import { PROFILES_BASE } from "./observabilityRoutes";
import TargetRuleMatchSummary from "./TargetRuleMatchSummary";
import { targetRuleEditorHref, targetRulesHref } from "./observabilityRoutes";
import { TARGET_RULE_COVERAGE_KEY, targetRuleDetailKey } from "./targetRuleQueries";
import { parseTargetRuleMatch } from "./targetRuleMatch";
import { targetRuleCoverageById, targetRuleCoverageFor } from "./targetRuleCoverage";
import { useObservabilityEntityDelete } from "./useObservabilityEntityDelete";
import {
  targetRuleInventoryNameRequests,
  useTargetRuleInventoryNames,
} from "./useTargetRuleInventory";
import { useMonitoringProfileOptions } from "./useMonitoringProfileOptions";

/** Read-only detail route `/observability/rules/:id`. */
export default function TargetRuleDetail() {
  const { id } = useParams();
  const { t } = useTranslation();
  const { can } = usePermissions();
  const qc = useQueryClient();
  const rule = useQuery({
    queryKey: targetRuleDetailKey(id ?? ""),
    queryFn: () => getTargetRule(id!),
    enabled: Boolean(id),
  });
  const profiles = useMonitoringProfileOptions();
  const names = useTargetRuleInventoryNames(
    rule.data ? targetRuleInventoryNameRequests(parseTargetRuleMatch(rule.data.canonical_match)) : [],
  );
  const coverage = useQuery({
    queryKey: TARGET_RULE_COVERAGE_KEY,
    queryFn: () => getMonitoringCoverage({ limit: 1 }),
    staleTime: 60_000,
  });
  const { deleteError, isDeleting, deleteConfirm } = useObservabilityEntityDelete({
    deleteFn: deleteTargetRule,
    invalidate: () => void invalidateMonitoringTargetRuleCaches(qc),
    listHref: targetRulesHref(),
  });

  if (rule.isPending) return <PageState kind="loading" title={t("loading")} />;
  if (rule.isError) {
    return (
      <PageState
        kind="error"
        title={t("observability.entityLoadFailed")}
        action={
          <Button variant="outline" onClick={() => void rule.refetch()}>
            {t("retry")}
          </Button>
        }
      />
    );
  }

  const item = rule.data;
  const match = parseTargetRuleMatch(item.canonical_match);
  const label = t("observability.targetRules.ruleLabel", { id: item.id.slice(0, 8) });

  const coverageValue = coverage.isPending ? (
    t("loading")
  ) : coverage.isError ? (
    <span className="text-muted-foreground">{t("observability.targetRules.coverageUnknown")}</span>
  ) : (
    (() => {
      const summary = targetRuleCoverageFor(targetRuleCoverageById(coverage.data), item.id);
      return t("observability.targetRules.coverage", {
        hosts: summary.matchedHosts,
        targets: summary.targets,
      });
    })()
  );

  const fields: EntityDetailField[] = [
    {
      label: t("observability.targetRules.matchTitle"),
      value: (
        <TargetRuleMatchSummary
          match={match}
          resolveValue={names.resolve}
          emptyLabel={t("observability.targetRules.allHosts")}
        />
      ),
    },
    {
      label: t("observability.targetRules.profilesTitle"),
      value:
        item.profile_ids.length === 0 ? (
          <span className="text-muted-foreground">{t("observability.targetRules.profilesEmpty")}</span>
        ) : (
          <ul className="grid gap-1">
            {item.profile_ids.map((profileId) => {
              const profile = profiles.byId.get(profileId);
              return (
                <li key={profileId} className="min-w-0 break-words">
                  <Link
                    className="text-primary hover:underline"
                    to={`${PROFILES_BASE}/${encodeURIComponent(profileId)}`}
                  >
                    {profile?.name || profileId}
                  </Link>
                </li>
              );
            })}
          </ul>
        ),
    },
    { label: t("observability.targetRules.columns.coverage"), value: coverageValue },
    {
      label: t("observability.targetRules.ruleId"),
      value: <span className="break-all font-mono text-xs">{item.id}</span>,
    },
  ];

  return (
    <EntityDetail
      icon={Target}
      title={label}
      description={t("observability.targetRules.detailDescription")}
      backHref={targetRulesHref()}
      status={{ tone: item.enabled ? "positive" : "neutral", label: t(item.enabled ? "enabled" : "disabled") }}
      error={deleteError}
      fields={fields}
      actions={[
        {
          key: "edit",
          label: t("edit"),
          icon: Pencil,
          href: targetRuleEditorHref(item.id),
          allowed: can("UPDATE", "MONITORING", "entry"),
        },
        {
          key: "delete",
          label: t("delete"),
          icon: Trash2,
          variant: "outline",
          allowed: can("DELETE", "MONITORING", "entry"),
          disabled: isDeleting,
          confirm: deleteConfirm(label, item.id),
        },
      ]}
    />
  );
}
