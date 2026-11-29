import type { InventoryEntityKey } from "@/shared/api/types";
import { inventoryResourceDetailHref } from "@/features/inventory/resourceLinks";
import type { MonitoringCoverageResponse } from "./api";
import type { CollectorTarget } from "./collectorConfig";

/**
 * Coverage payload produced by `GET /api/v1/monitoring/coverage`.
 *
 * The backend computes it from the same discovery read model as
 * `/api/v1/monitoring/sd/preview`, so every target here also appears in the
 * discovery output with the same job and labels.
 */
export type CoverageResponse = MonitoringCoverageResponse;
export type CoverageHost = CoverageResponse["hosts"][number];
export type CoverageTarget = CoverageHost["targets"][number];
export type CoverageAssignmentSummary = CoverageResponse["assignments"][number];
export type CoverageTotals = CoverageResponse["totals"];

export type CoverageState = "covered" | "no_scrape" | "duplicate" | "filtered";

/** Badge styling shared by the fleet coverage table and the per-object section. */
const STATE_BADGE_CLASS: Record<CoverageState, string> = {
  covered: "border-status-positive/40 bg-status-positive/10 text-status-positive",
  no_scrape: "border-border bg-accent text-muted-foreground",
  duplicate: "border-status-warning/40 bg-status-warning/10 text-status-warning",
  filtered: "border-border bg-accent text-muted-foreground",
};

/** Badge class for a coverage state; unknown states fall back to the neutral one. */
export function stateBadgeClass(state: string): string {
  return STATE_BADGE_CLASS[state as CoverageState] ?? STATE_BADGE_CLASS.no_scrape;
}

/**
 * Inventory entity that owns each targetable coverage kind.
 *
 * The kind vocabulary is the API contract; `Services` and `IP Addresses` are the
 * inventory surfaces a service or address candidate is edited on, exactly as
 * `Devices` and `Virtual Machines` are for the other two.
 */
const COVERAGE_KIND_ENTITY = {
  device: "Devices",
  virtual_machine: "Virtual Machines",
  service: "Services",
  ip_address: "IP Addresses",
} as const satisfies Record<string, InventoryEntityKey>;

export type CoverageHostKind = keyof typeof COVERAGE_KIND_ENTITY;

/**
 * Inventory entity for a coverage kind. An unknown kind returns `null` rather
 * than borrowing a device route, so a backend value this build does not know
 * degrades to plain text.
 */
export function coverageKindEntity(kind: string | null | undefined): InventoryEntityKey | null {
  return kind != null && Object.hasOwn(COVERAGE_KIND_ENTITY, kind)
    ? COVERAGE_KIND_ENTITY[kind as CoverageHostKind]
    : null;
}

/**
 * Inventory detail route for a coverage row.
 *
 * `host_id` is the row's own inventory id (a service or address row keeps its
 * own id), and `inventoryResourceDetailHref` owns the route shape, so an
 * unknown kind or a non-navigable entity yields no href.
 */
export function coverageHostHref(host: CoverageHost): string | null {
  return inventoryResourceDetailHref(coverageKindEntity(host.kind), host.host_id);
}

/** Canonical reasons in backend declaration order; the type and rendering share it. */
export const COVERAGE_REASONS = [
  "no_assignment",
  "disabled_assignment",
  "status_filtered",
  "site_status_filtered",
  "no_target",
  "no_metrics_port",
] as const;

export type CoverageReason = (typeof COVERAGE_REASONS)[number];

export type MonitoringSubjectKind = "host" | "role" | "site";

export interface MonitoringSubject {
  kind: MonitoringSubjectKind;
  id: string;
  label: string;
}

export interface CoverageScope {
  scopeType: string;
  params: { host_id?: string; role_id?: string; site_id?: string };
}

/** The inventory entity whose monitoring the section shows. */
export function coverageScope(subject: MonitoringSubject): CoverageScope {
  switch (subject.kind) {
    case "host":
      return { scopeType: "connection_target", params: { host_id: subject.id } };
    case "role":
      return { scopeType: "role", params: { role_id: subject.id } };
    case "site":
      return { scopeType: "site", params: { site_id: subject.id } };
  }
}

/** Assignments bound to exactly this entity; other scopes are shown read-only. */
export function assignmentsForScope(
  response: CoverageResponse,
  subject: MonitoringSubject,
): CoverageAssignmentSummary[] {
  const { scopeType } = coverageScope(subject);
  return response.assignments.filter(
    (assignment) => assignment.scope_type === scopeType && assignment.scope_id === subject.id,
  );
}

/**
 * Manual assignments bound to another scope.
 *
 * Rule-derived rows are excluded: the backend also emits one row per rule
 * profile with the internal `rule` scope, and those are a separate read-only
 * layer rendered through {@link ruleTargetLineage}. Treating them as manual
 * rows would present a profile as if it were the rule and offer a delete for a
 * child association.
 */
export function assignmentsCoveringOtherScopes(
  response: CoverageResponse,
  subject: MonitoringSubject,
): CoverageAssignmentSummary[] {
  const own = new Set(assignmentsForScope(response, subject).map((item) => item.assignment_id));
  return response.assignments.filter(
    (assignment) =>
      assignment.scope_type !== TARGET_RULE_SCOPE_TYPE && !own.has(assignment.assignment_id),
  );
}

// ── Target-rule lineage ──────────────────────────────────
//
// The backend resolves a target rule into per-profile-child `ProfileAssignment`
// rows with the internal `rule` scope: `scope_id` is the rule id, while
// `assignment_id` is the generated child association id. Coverage reports the
// same pair on every target, so the rule is joined from the shared rules list by
// `assignment_scope_id`; the child id only identifies the profile instance.

/** Scope type coverage reports for targets produced by a target rule. */
export const TARGET_RULE_SCOPE_TYPE = "rule";

/** Rules evidenced by targets or matched assignments across the visible scope. */
export function coverageRuleIds(response: CoverageResponse): string[] {
  const ids = new Set<string>();
  for (const host of response.hosts) {
    for (const target of host.targets) {
      if (target.assignment_scope_type === TARGET_RULE_SCOPE_TYPE && target.assignment_scope_id) {
        ids.add(target.assignment_scope_id);
      }
    }
  }
  for (const assignment of response.assignments) {
    if (
      assignment.scope_type === TARGET_RULE_SCOPE_TYPE &&
      assignment.scope_id &&
      assignment.matched_hosts > 0
    ) {
      ids.add(assignment.scope_id);
    }
  }
  return [...ids];
}

/** One scrape a rule profile contributed to one host. */
export interface RuleLineageScrape {
  assignmentId: string;
  exporterSlug: string;
  job: string | null;
  target: string;
}

/** The included profile of a rule and the scrapes it produced on one host. */
export interface RuleLineageProfile {
  assignmentId: string;
  profileName: string | null;
  profileSlug: string | null;
  scrapes: RuleLineageScrape[];
}

/** `rule -> included profile -> scrape` for one host. */
export interface RuleLineageRule {
  ruleId: string;
  profiles: RuleLineageProfile[];
}

export interface RuleTargetLineage {
  hostId: string;
  hostName: string;
  rules: RuleLineageRule[];
}

/**
 * Per-host `rule -> included profile -> scrape` chains from the coverage page.
 *
 * Site and role scopes can contain several hosts, so chains stay grouped by
 * host instead of being flattened. The profile name comes from the target's
 * assignment name, the slug from the matching coverage summary, and the job and
 * target from coverage; nothing is inferred from the rule scope alone.
 */
export function ruleTargetLineage(response: CoverageResponse): RuleTargetLineage[] {
  const summaries = new Map(
    response.assignments.map((assignment) => [assignment.assignment_id, assignment] as const),
  );
  const hosts: RuleTargetLineage[] = [];
  for (const host of response.hosts) {
    const rules = new Map<string, RuleLineageRule>();
    for (const target of host.targets) {
      const ruleId = target.assignment_scope_id;
      if (target.assignment_scope_type !== TARGET_RULE_SCOPE_TYPE || !ruleId) continue;
      let rule = rules.get(ruleId);
      if (!rule) {
        rule = { ruleId, profiles: [] };
        rules.set(ruleId, rule);
      }
      let profile = rule.profiles.find((item) => item.assignmentId === target.assignment_id);
      if (!profile) {
        const summary = summaries.get(target.assignment_id);
        profile = {
          assignmentId: target.assignment_id,
          profileName: target.assignment_name ?? summary?.name ?? null,
          profileSlug: summary?.profile_slug ?? null,
          scrapes: [],
        };
        rule.profiles.push(profile);
      }
      profile.scrapes.push({
        assignmentId: target.assignment_id,
        exporterSlug: target.exporter_slug,
        job: target.job ?? null,
        target: target.target,
      });
    }
    if (rules.size > 0) {
      hosts.push({ hostId: host.host_id, hostName: host.host_name, rules: [...rules.values()] });
    }
  }
  return hosts;
}

/** Every resolved target, deduplicated, in collector-generator form. */
export function collectorTargetsOf(response: CoverageResponse): CollectorTarget[] {
  const seen = new Set<string>();
  const targets: CollectorTarget[] = [];
  for (const host of response.hosts) {
    for (const target of host.targets) {
      const key = `${target.assignment_id}\u0000${target.target}`;
      if (seen.has(key)) continue;
      seen.add(key);
      targets.push({
        assignmentId: target.assignment_id,
        exporterSlug: target.exporter_slug,
        job: target.job ?? null,
        target: target.target,
        labels: target.labels,
      });
    }
  }
  return targets.sort((left, right) =>
    `${left.job ?? ""}\u0000${left.target}`.localeCompare(`${right.job ?? ""}\u0000${right.target}`),
  );
}
