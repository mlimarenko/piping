import { expect, it } from "vitest";
import {
  assignmentsCoveringOtherScopes,
  coverageRuleIds,
  ruleTargetLineage,
  type CoverageResponse,
} from "./coverage";

const emptyTotals = { hosts_total: 1, covered: 1, no_scrape: 0, duplicate: 0, filtered: 0 };

const coverage: CoverageResponse = {
  hosts: [
    {
      host_id: "host-1",
      host_name: "db-01",
      kind: "device",
      status: "active",
      state: "covered",
      reason: null,
      scrapes: 2,
      targets: [
        {
          assignment_id: "child-1",
          assignment_name: "Linux baseline",
          exporter_slug: "node",
          assignment_scope_type: "rule",
          assignment_scope_id: "rule-1",
          job: "node",
          target: "10.0.0.10:9100",
          labels: {},
        },
        {
          assignment_id: "child-2",
          assignment_name: "Postgres",
          exporter_slug: "postgres",
          assignment_scope_type: "rule",
          assignment_scope_id: "rule-1",
          job: "postgres",
          target: "10.0.0.10:9187",
          labels: {},
        },
        {
          assignment_id: "manual-1",
          assignment_name: "Manual node",
          exporter_slug: "node",
          assignment_scope_type: "connection_target",
          assignment_scope_id: "host-1",
          job: "node",
          target: "10.0.0.10:9100",
          labels: {},
        },
      ],
    },
    {
      host_id: "host-2",
      host_name: "db-02",
      kind: "device",
      status: "active",
      state: "covered",
      reason: null,
      scrapes: 1,
      targets: [
        {
          assignment_id: "child-3",
          assignment_name: "Linux baseline",
          exporter_slug: "node",
          assignment_scope_type: "rule",
          assignment_scope_id: "rule-1",
          job: "node",
          target: "10.0.0.11:9100",
          labels: {},
        },
      ],
    },
  ],
  totals: emptyTotals,
  assignments: [
    {
      assignment_id: "child-1",
      name: "Linux baseline",
      profile_slug: "linux-baseline",
      scope_type: "rule",
      scope_id: "rule-1",
      matched_hosts: 2,
      targets: 2,
      duplicates: 0,
    },
    {
      assignment_id: "child-2",
      name: "Postgres",
      profile_slug: "postgres",
      scope_type: "rule",
      scope_id: "rule-1",
      matched_hosts: 1,
      targets: 1,
      duplicates: 0,
    },
    {
      assignment_id: "child-4",
      name: "Unmatched profile",
      profile_slug: "unmatched",
      scope_type: "rule",
      scope_id: "rule-2",
      matched_hosts: 0,
      targets: 0,
      duplicates: 0,
    },
    {
      assignment_id: "manual-2",
      name: null,
      profile_slug: "manual-global",
      scope_type: "global",
      scope_id: null,
      matched_hosts: 2,
      targets: 2,
      duplicates: 0,
    },
  ],
  duplicates: [],
  total: 2,
  limit: 200,
  offset: 0,
};

it("joins a target to its rule by the rule id, never by the child association id", () => {
  const lineage = ruleTargetLineage(coverage);

  expect(lineage.map((host) => host.hostId)).toEqual(["host-1", "host-2"]);
  expect(lineage[0]?.rules).toHaveLength(1);
  expect(lineage[0]?.rules[0]?.ruleId).toBe("rule-1");
  const [baseline, postgres] = lineage[0]?.rules[0]?.profiles ?? [];
  expect(baseline).toMatchObject({
    assignmentId: "child-1",
    profileName: "Linux baseline",
    profileSlug: "linux-baseline",
  });
  expect(postgres).toMatchObject({ assignmentId: "child-2", profileSlug: "postgres" });
  expect(baseline?.scrapes).toEqual([
    { assignmentId: "child-1", exporterSlug: "node", job: "node", target: "10.0.0.10:9100" },
  ]);
});

it("keeps a site or role chain per host instead of flattening hosts together", () => {
  const lineage = ruleTargetLineage(coverage);
  const second = lineage[1];

  expect(second?.hostName).toBe("db-02");
  expect(second?.rules[0]?.profiles).toEqual([
    {
      assignmentId: "child-3",
      profileName: "Linux baseline",
      profileSlug: null,
      scrapes: [
        { assignmentId: "child-3", exporterSlug: "node", job: "node", target: "10.0.0.11:9100" },
      ],
    },
  ]);
});

it("drops manual targets from rule lineage and reports only real rule ids", () => {
  expect(coverageRuleIds(coverage)).toEqual(["rule-1"]);
  const scrapes = ruleTargetLineage(coverage).flatMap((host) =>
    host.rules.flatMap((rule) => rule.profiles.flatMap((profile) => profile.scrapes)),
  );
  expect(scrapes.map((scrape) => scrape.assignmentId)).not.toContain("manual-1");
});

it("treats rule rows as a read-only layer, not as manual assignments", () => {
  const other = assignmentsCoveringOtherScopes(coverage, {
    kind: "host",
    id: "host-1",
    label: "db-01",
  });

  expect(other.map((assignment) => assignment.assignment_id)).toEqual(["manual-2"]);
});
