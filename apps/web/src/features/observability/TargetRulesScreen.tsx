import { useState } from "react";
import { Link } from "react-router";
import { useTranslation } from "react-i18next";
import { useQuery } from "@tanstack/react-query";
import { Plus } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { useTablePageSize } from "@/shared/hooks/useTablePageSize";
import DataTable, { type Column } from "@/shared/ui-shared/DataTable";
import { Button } from "@/shared/ui-primitives/button";
import { getMonitoringCoverage, listTargetRules, type TargetRule } from "./api";
import { PROFILES_BASE } from "./observabilityRoutes";
import TargetRuleMatchSummary from "./TargetRuleMatchSummary";
import {
  targetRuleCreateHref,
  targetRuleDetailHref,
} from "./observabilityRoutes";
import { TARGET_RULE_COVERAGE_KEY, targetRuleListKey } from "./targetRuleQueries";
import { parseTargetRuleMatch } from "./targetRuleMatch";
import { targetRuleCoverageById, targetRuleCoverageFor } from "./targetRuleCoverage";
import { useMonitoringProfileOptions } from "./useMonitoringProfileOptions";

/**
 * Rules workbench tab: every stored rule with its canonical chips, its ordered
 * profiles and the fleet coverage the coverage owner already computed.
 *
 * The list is server-paginated: the API page and its `total` are rendered
 * as-is, so a page never claims to be the whole rule set. Coverage comes from
 * one fleet coverage read (assignment rows with the `rule` scope), never from
 * one draft preview per row.
 */
export default function TargetRulesScreen() {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const [requestedPage, setPage] = useState(0);
  const pageSize = useTablePageSize();
  const listKey = targetRuleListKey(pageSize.value, requestedPage * pageSize.value);
  const rules = useQuery({
    queryKey: listKey,
    queryFn: async () => {
      const result = await listTargetRules({
        limit: pageSize.value,
        offset: requestedPage * pageSize.value,
      });
      if (result.offset > 0 && result.offset >= result.total) {
        const offset = Math.max(0, Math.ceil(result.total / result.limit) - 1) * result.limit;
        return listTargetRules({ limit: result.limit, offset });
      }
      return result;
    },
    placeholderData: (previous) => previous,
  });
  const profiles = useMonitoringProfileOptions();
  const coverage = useQuery({
    queryKey: TARGET_RULE_COVERAGE_KEY,
    queryFn: () => getMonitoringCoverage({ limit: 1 }),
    staleTime: 60_000,
  });

  const total = rules.data?.total ?? 0;
  const page = Math.floor((rules.data?.offset ?? 0) / (rules.data?.limit ?? pageSize.value));
  const coverageByRule = targetRuleCoverageById(coverage.data);

  const columns: Column<TargetRule>[] = [
    {
      key: "rule",
      label: t("observability.targetRules.columns.rule"),
      render: (rule) => (
        <div className="grid min-w-0 gap-1">
          <Link
            className="text-primary hover:underline"
            to={targetRuleDetailHref(rule.id)}
          >
            {t("observability.targetRules.ruleLabel", { id: rule.id.slice(0, 8) })}
          </Link>
          <TargetRuleMatchSummary
            match={parseTargetRuleMatch(rule.canonical_match)}
            emptyLabel={t("observability.targetRules.allHosts")}
            variant="compact"
          />
        </div>
      ),
    },
    {
      key: "profiles",
      label: t("observability.targetRules.columns.profiles"),
      render: (rule) =>
        rule.profile_ids.length === 0 ? (
          <span className="text-xs text-muted-foreground">
            {t("observability.targetRules.profilesEmpty")}
          </span>
        ) : (
          <ul className="grid min-w-0 gap-0.5">
            {rule.profile_ids.map((profileId) => {
              const profile = profiles.byId.get(profileId);
              return (
                <li key={profileId} className="min-w-0 break-words text-sm">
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
    {
      key: "coverage",
      label: t("observability.targetRules.columns.coverage"),
      render: (rule) => {
        if (coverage.isPending) return <span className="text-muted-foreground">{t("loading")}</span>;
        if (coverage.isError) {
          return (
            <span className="text-xs text-muted-foreground">
              {t("observability.targetRules.coverageUnknown")}
            </span>
          );
        }
        const summary = targetRuleCoverageFor(coverageByRule, rule.id);
        return (
          <span className="text-sm tabular-nums">
            {t("observability.targetRules.coverage", {
              hosts: summary.matchedHosts,
              targets: summary.targets,
            })}
          </span>
        );
      },
    },
    {
      key: "enabled",
      label: t("enabled"),
      render: (rule) => t(rule.enabled ? "enabled" : "disabled"),
    },
  ];

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <p className="min-w-0 max-w-prose text-sm text-muted-foreground">
          {t("observability.targetRules.listHint")}
        </p>
        {can("CREATE", "MONITORING", "entry") && (
          <Button asChild>
            <Link to={targetRuleCreateHref()}>
              <Plus className="size-4" />
              {t("observability.targetRules.new")}
            </Link>
          </Button>
        )}
      </div>
      <DataTable
        tableId="observability.target-rules"
        columns={columns}
        data={rules.data?.items ?? []}
        getRowKey={(rule) => rule.id}
        loading={rules.isPending || rules.isFetching}
        error={rules.isError ? t("observability.targetRules.loadFailed") : undefined}
        onRetry={() => rules.refetch()}
        emptyState={
          <p className="p-4 text-sm text-muted-foreground">{t("observability.targetRules.empty")}</p>
        }
        pagination={{
          page,
          pageSize: pageSize.value,
          total,
          onPageChange: setPage,
          onPageSizeChange: (value) => {
            pageSize.setValue(value);
            setPage(0);
          },
        }}
      />
    </div>
  );
}
