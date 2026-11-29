import type { MonitoringCoverageResponse } from "./api";

/** What the fleet coverage read knows about one stored target rule. */
export interface TargetRuleCoverage {
  /** Visible hosts the rule's profile items scrape. */
  matchedHosts: number;
  /** Materialized targets of this rule before collector grouping. */
  targets: number;
  /** Ordered profile items the rule selected (one coverage row each). */
  profileItems: number;
}

/**
 * Coverage of every target rule in one fleet coverage response.
 *
 * A rule contributes one coverage assignment row per selected profile item,
 * all carrying `scope_type: "rule"` and the rule id as `scope_id`. The rows
 * share the rule predicate, so their host sets are identical: the host count is
 * the maximum row count (never a sum that would multiply one host per item),
 * while targets are additive because distinct profile items emit distinct
 * scrape jobs. Hosts excluded by the discovery status filter are not counted,
 * matching the coverage owner's "worked on" definition.
 */
export function targetRuleCoverageById(
  coverage: MonitoringCoverageResponse | undefined,
): Map<string, TargetRuleCoverage> {
  const byRule = new Map<string, TargetRuleCoverage>();
  if (!coverage) return byRule;
  for (const assignment of coverage.assignments) {
    if (assignment.scope_type !== "rule" || !assignment.scope_id) continue;
    const previous = byRule.get(assignment.scope_id);
    byRule.set(assignment.scope_id, {
      matchedHosts: Math.max(previous?.matchedHosts ?? 0, assignment.matched_hosts),
      targets: (previous?.targets ?? 0) + assignment.targets,
      profileItems: (previous?.profileItems ?? 0) + 1,
    });
  }
  return byRule;
}

/** Coverage of one rule; absent means it currently covers no visible host. */
export function targetRuleCoverageFor(
  byRule: Map<string, TargetRuleCoverage>,
  ruleId: string,
): TargetRuleCoverage {
  return byRule.get(ruleId) ?? { matchedHosts: 0, targets: 0, profileItems: 0 };
}
