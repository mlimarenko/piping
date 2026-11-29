import { describe, expect, it } from "vitest";
import type { GlobalSearchResult } from "@/features/search/types";
import { GLOBAL_SEARCH_SECTION_KEYS, resolveGlobalSearchDestination } from "./destinations";

/**
 * The resolver is the only place that turns a semantic `SearchResult` into a
 * URL, so these cases pin each published section key to its real route owner
 * and record the `null` outcomes. `null` means the surface renders the row as
 * unavailable — never a guessed route.
 */

const CONTEXT = { pathname: "/connections", search: "?tab=active", hash: "#session" };
const RETURN_HREF = "/connections?tab=active#session";

type Destination = GlobalSearchResult["destination"];
type Identity = GlobalSearchResult["identity"];

function record(record_type: string, record_id: string, label: string): Identity {
  return { kind: "record", record_type, record_id, label };
}

function inventory(object_type: string, object_id: string): Identity {
  return { kind: "inventory", object: { object_type, object_id }, path: [] };
}

function resolve(
  destination: Destination,
  identity: Identity,
  category: GlobalSearchResult["category"] = "access",
) {
  return resolveGlobalSearchDestination({ category, destination, identity, matches: [] }, CONTEXT);
}

describe("resolveGlobalSearchDestination", () => {
  it("links an inventory token through the matrix with the dialog return target", () => {
    expect(resolve(
      { kind: "inventory_resource", entity: "dcim.device" },
      inventory("dcim.device", "device-1"),
      "inventory",
    )).toBe(`/inventory/resources/Devices/device-1?return=${encodeURIComponent(RETURN_HREF)}`);
  });

  it("returns null for an unknown inventory token or a result without a record id", () => {
    expect(resolve(
      { kind: "inventory_resource", entity: "dcim.warpcore" },
      inventory("dcim.warpcore", "id-1"),
      "inventory",
    )).toBeNull();
    expect(resolve(
      { kind: "inventory_resource", entity: "ipam.role" },
      inventory("ipam.role", "id-1"),
      "inventory",
    )).toBe(`/inventory/resources/${encodeURIComponent("IPAM Roles")}/id-1?return=${encodeURIComponent(RETURN_HREF)}`);
    expect(resolve(
      { kind: "inventory_resource", entity: "dcim.consoleport" },
      inventory("dcim.consoleport", "port-1"),
      "inventory",
    )).toBe(`/inventory/resources/${encodeURIComponent("Console Ports")}/port-1?return=${encodeURIComponent(RETURN_HREF)}`);
    expect(resolve(
      { kind: "inventory_resource", entity: "dcim.device" },
      inventory("dcim.device", ""),
      "inventory",
    )).toBeNull();
    // A record identity cannot address an inventory resource.
    expect(resolve(
      { kind: "inventory_resource", entity: "dcim.device" },
      record("dcim.device", "device-1", "srv-01"),
      "inventory",
    )).toBeNull();
  });

  it("seeds an access directory list with the focus, falling back to the record label", () => {
    expect(resolve(
      { kind: "section", section: "access.users", focus: null },
      record("access.user", "user-1", "Ops Admin"),
    )).toBe("/access-control?tab=directory&section=users&search=Ops+Admin");
    expect(resolve(
      { kind: "section", section: "access.roles", focus: "operators" },
      record("access.role", "role-1", "Ops Admins"),
    )).toBe("/access-control?tab=directory&section=roles&search=operators");
  });

  it("opens run history with the group id and selects the run row by its own id", () => {
    expect(resolve(
      { kind: "section", section: "automation.run-groups", focus: "group-1" },
      record("automation.run_group", "group-1", "group-1"),
      "automation",
    )).toBe("/playbooks/runs?group=group-1&name=group-1");
    expect(resolve(
      { kind: "section", section: "automation.runs", focus: "group-1" },
      record("automation.run", "run-1", "group-1"),
      "automation",
    )).toBe("/playbooks/runs?group=group-1&name=group-1&run=run-1");
    // The backend guarantees a non-null group; a missing focus is malformed.
    expect(resolve(
      { kind: "section", section: "automation.runs", focus: null },
      record("automation.run", "run-1", "group-1"),
      "automation",
    )).toBeNull();
    // Service principals open the read-only settings list seeded with the hit.
    expect(resolve(
      { kind: "section", section: "automation.service-principals", focus: "svc" },
      record("automation.service_principal", "svc-1", "svc"),
      "automation",
    )).toBe("/playbooks/settings/service-principals?search=svc");
  });

  it("maps only the explicit grants key to the grants surface", () => {
    expect(resolve(
      { kind: "section", section: "access.grants", focus: null },
      record("access.role_assignment", "grant-1", "Ops grant"),
    )).toBe("/access-control?tab=directory&section=grants&search=Ops+grant");
    // A record type alone selects no route: the grants path is never guessed
    // from `access.role_assignment`.
    expect(resolve(
      { kind: "section", section: null },
      record("access.role_assignment", "grant-1", "Ops grant"),
    )).toBeNull();
  });

  it("opens the policy, webhook and secret lists with the seed term", () => {
    expect(resolve(
      { kind: "section", section: "access.policies", focus: "read devices" },
      record("access.policy", "policy-1", "Device readers"),
    )).toBe("/access-control?tab=access&search=read+devices");
    expect(resolve(
      { kind: "section", section: "integrations.webhooks", focus: null },
      record("integration.webhook", "hook-1", "Inventory listener"),
    )).toBe("/administration/webhooks?search=Inventory+listener");
    expect(resolve(
      { kind: "section", section: "automation.secrets", focus: "grad" },
      record("automation.secret", "secret-1", "GRAD API token"),
    )).toBe("/automation/secrets?search=grad");
  });

  it("uses the record detail route and renders no route without an id", () => {
    expect(resolve(
      { kind: "section", section: "integrations.proxies", focus: null },
      record("integration.proxy_node", "proxy-1", "edge-1"),
    )).toBe("/connections/proxies/proxy-1");
    expect(resolve(
      { kind: "section", section: "integrations.proxies", focus: null },
      record("integration.proxy_node", "", "edge-1"),
    )).toBeNull();
    expect(resolve(
      { kind: "section", section: "monitoring.profiles", focus: null },
      record("monitoring.profile", "profile-1", "SNMP"),
      "monitoring",
    )).toBe("/observability/profiles/profile-1");
    // A missing detail id is unavailable, never a list that may not contain it.
    expect(resolve(
      { kind: "section", section: "monitoring.profiles", focus: null },
      record("monitoring.profile", "", "SNMP"),
      "monitoring",
    )).toBeNull();
  });

  it("opens a named connection config profile by its own id without a fallback list", () => {
    expect(resolve(
      { kind: "section", section: "integrations.connection-configs", focus: null },
      record("integrations.connection_config", "cc-1", "Linux root"),
      "integrations",
    )).toBe("/connections/config/cc-1");
    // A provider that names only the record type lands on no route: the
    // connection-config detail path is never guessed from the identity.
    expect(resolve(
      { kind: "section", section: null },
      record("integrations.connection_config", "cc-1", "Linux root"),
      "integrations",
    )).toBeNull();
    // A missing id makes the row unavailable: never the configuration list and
    // never a device or connection view.
    expect(resolve(
      { kind: "section", section: "integrations.connection-configs", focus: "Linux root" },
      record("integrations.connection_config", "", "Linux root"),
      "integrations",
    )).toBeNull();
    // An id the backend would reject still addresses that record's own detail,
    // which renders its generic not-found state; no other record is opened.
    expect(resolve(
      { kind: "section", section: "integrations.connection-configs", focus: null },
      record("integrations.connection_config", "linux ssh", "Linux root"),
      "integrations",
    )).toBe("/connections/config/linux%20ssh");
  });

  it("opens the project files editor for a project record", () => {
    expect(resolve(
      { kind: "section", section: "automation.projects", focus: null },
      record("automation.project", "project-1", "Site deploy"),
    )).toBe("/playbooks/projects/project-1/files");
    expect(resolve(
      { kind: "section", section: "automation.projects", focus: null },
      record("automation.project", "", "Site deploy"),
    )).toBeNull();
  });

  it("opens the automation lists that own each published key", () => {
    expect(resolve(
      { kind: "section", section: "automation.jobs", focus: "patch" },
      record("automation.job_template", "job-1", "Patch hosts"),
    )).toBe("/playbooks/jobs?search=patch");
    expect(resolve(
      { kind: "section", section: "automation.schedules", focus: "nightly" },
      record("automation.schedule", "schedule-1", "Nightly"),
    )).toBe("/playbooks/schedules?search=nightly");
    expect(resolve(
      { kind: "section", section: "automation.environments", focus: "prod" },
      record("automation.execution_environment", "env-1", "Production"),
    )).toBe("/playbooks/settings/execution-environments?search=prod");
    expect(resolve(
      { kind: "section", section: "automation.targets", focus: "web" },
      record("automation.target_set", "set-1", "Web tier"),
    )).toBe("/playbooks/settings/target-sets?search=web");
    expect(resolve(
      { kind: "section", section: "automation.assignments", focus: "nightly" },
      record("automation.assignment", "assignment-1", "Nightly patch"),
    )).toBe("/playbooks/settings/assignments?search=nightly");
    expect(resolve(
      { kind: "section", section: "integrations.sync", focus: "netbox" },
      record("integrations.sync_provider", "provider-1", "NetBox"),
    )).toBe("/inventory/sync?provider=provider-1&search=netbox");
    // A renamed provider still opens by its id; the label seeds the filter.
    expect(resolve(
      { kind: "section", section: "integrations.sync", focus: null },
      record("integrations.sync_provider", "provider-1", "NetBox"),
    )).toBe("/inventory/sync?provider=provider-1&search=NetBox");
    // Without an id there is no provider to select; the row is unavailable.
    expect(resolve(
      { kind: "section", section: "integrations.sync", focus: "netbox" },
      record("integrations.sync_provider", "", "NetBox"),
    )).toBeNull();
  });

  it("opens the mapping version named by the focus reference, read-only", () => {
    const MAPPING_REF = "00000000-0000-4000-8000-0000000000A1:003";
    const MAPPING_LOGICAL = "00000000-0000-4000-8000-0000000000a1";
    expect(resolve(
      { kind: "section", section: "integrations.mappings", focus: MAPPING_REF },
      record("integrations.mapping_config", MAPPING_LOGICAL, "Inventory pull"),
      "integrations",
    )).toBe(`/inventory/sync/mappings/${MAPPING_LOGICAL}:3/readonly`);
    // A record type without an explicit section key lands on no route.
    expect(resolve(
      { kind: "section", section: null, focus: `${MAPPING_LOGICAL}:1` },
      record("integrations.mapping_config", MAPPING_LOGICAL, "Inventory pull"),
      "integrations",
    )).toBeNull();
    // A logical id, a missing reference or a malformed version is not a route:
    // the row is unavailable, never a name-filtered provider list.
    for (const focus of [null, "", MAPPING_LOGICAL, `${MAPPING_LOGICAL}:x`, `${MAPPING_LOGICAL}:0`, `${MAPPING_LOGICAL}:2147483648`]) {
      expect(resolve(
        { kind: "section", section: "integrations.mappings", focus },
        record("integrations.mapping_config", MAPPING_LOGICAL, "Inventory pull"),
        "integrations",
      )).toBeNull();
    }
  });

  it("opens the read-only pull-schedule detail from its own id", () => {
    expect(resolve(
      { kind: "section", section: "integrations.pull-schedules", focus: "NetBox 0 * * * *" },
      record("integrations.pull_schedule", "00000000-0000-4000-8000-000000000010", "NetBox 0 * * * *"),
      "integrations",
    )).toBe("/inventory/sync/pull-schedules/00000000-0000-4000-8000-000000000010");
    expect(resolve(
      { kind: "section", section: "integrations.pull-schedules", focus: null },
      record("integrations.pull_schedule", "", "NetBox 0 * * * *"),
      "integrations",
    )).toBeNull();
  });

  it("opens every monitoring detail route from the observability route owner", () => {
    expect(resolve(
      { kind: "section", section: "monitoring.query-sources", focus: null },
      record("monitoring.query_source", "source-1", "Prometheus"),
      "monitoring",
    )).toBe("/observability/sources/source-1");
    expect(resolve(
      { kind: "section", section: "monitoring.alert-sources", focus: null },
      record("monitoring.alert_source", "alert-1", "Alertmanager"),
      "monitoring",
    )).toBe("/observability/alert-sources/alert-1");
    expect(resolve(
      { kind: "section", section: "monitoring.metric-sets", focus: null },
      record("monitoring.metric_set", "set-1", "Uplink traffic"),
      "monitoring",
    )).toBe("/observability/sets/set-1");
    expect(resolve(
      { kind: "section", section: "monitoring.queries", focus: null },
      record("monitoring.metric_query", "query-1", "Interface traffic"),
      "monitoring",
    )).toBe("/observability/metrics/query-1");
    expect(resolve(
      { kind: "section", section: "monitoring.target-rules", focus: null },
      record("monitoring.target_rule", "rule-1", "Uplink rule"),
      "monitoring",
    )).toBe("/observability/rules/rule-1");
    // A monitoring record without an id has no list fallback in the contract.
    expect(resolve(
      { kind: "section", section: "monitoring.query-sources", focus: null },
      record("monitoring.query_source", "", "Prometheus"),
      "monitoring",
    )).toBeNull();
  });

  it("resolves the reference catalogues as pages without an instance route", () => {
    expect(resolve(
      { kind: "page", section: "monitoring.exporters", focus: "node" },
      record("monitoring.exporter", "node", "node_exporter"),
      "monitoring",
    )).toBe("/observability?tab=profiles");
    expect(resolve(
      { kind: "page", section: "monitoring.presets", focus: null },
      record("monitoring.preset", "snmp", "SNMP"),
      "monitoring",
    )).toBe("/observability?tab=profiles");
  });

  it("opens the named Custom Fields catalogs on the tab that renders the record", () => {
    expect(resolve(
      { kind: "section", section: "integrations.custom-fields", focus: "Owner" },
      record("integrations.custom_field", "def-1", "Owner"),
      "integrations",
    )).toBe("/inventory/custom-fields?tab=definitions&search=Owner");
    expect(resolve(
      { kind: "section", section: "integrations.custom-field-choice-sets", focus: null },
      record("integrations.custom_field_choice_set", "cs-1", "Priority"),
      "integrations",
    )).toBe("/inventory/custom-fields?tab=choice-sets&search=Priority");
    // The record type alone lands on its own catalog tab; a record type no row
    // names stays unavailable instead of inheriting the definitions tab.
    expect(resolve(
      { kind: "section", section: null },
      record("integrations.custom_field", "def-1", "Owner"),
      "integrations",
    )).toBeNull();
    expect(resolve(
      { kind: "section", section: null, focus: "Owner" },
      record("integrations.unknown", "group-1", "Owner"),
      "integrations",
    )).toBeNull();
  });

  it("returns null for a section key no route owner implements", () => {
    // Not published by record-destinations.md; there is no alias row for them.
    for (const section of [
      "integrations.sso",
      "integrations.sync_provider",
      "automation.templates",
      "automation.history",
      "monitoring.alerts",
      "monitoring.querysources",
    ]) {
      expect(resolve(
        { kind: "section", section, focus: null },
        record("unknown.record", "id-1", "Ops"),
      )).toBeNull();
    }
    expect(resolve(
      { kind: "page", section: "integrations.dns" },
      record("integration.dns", "dns-1", "Zone"),
    )).toBeNull();
    expect(resolve(
      { kind: "section", section: null, focus: "ops" },
      record("access.unknown", "id-1", "Ops"),
    )).toBeNull();
  });

  it("publishes exactly the authoritative section keys", () => {
    expect([...GLOBAL_SEARCH_SECTION_KEYS].sort()).toEqual([
      "access.grants",
      "access.groups",
      "access.policies",
      "access.roles",
      "access.users",
      "automation.assignments",
      "automation.environments",
      "automation.jobs",
      "automation.projects",
      "automation.run-groups",
      "automation.runs",
      "automation.schedules",
      "automation.secrets",
      "automation.service-principals",
      "automation.targets",
      "integrations.connection-configs",
      "integrations.custom-field-choice-sets",
      "integrations.custom-fields",
      "integrations.mappings",
      "integrations.proxies",
      "integrations.pull-schedules",
      "integrations.sync",
      "integrations.webhooks",
      "monitoring.alert-sources",
      "monitoring.exporters",
      "monitoring.metric-sets",
      "monitoring.presets",
      "monitoring.profiles",
      "monitoring.queries",
      "monitoring.query-sources",
      "monitoring.target-rules",
    ]);
  });
});
