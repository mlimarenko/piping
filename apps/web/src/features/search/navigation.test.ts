import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { visibleNavigation } from "@/app/navigation";
import { proxyCollectionHref } from "@/features/connections/proxyRecordRoutes";
import { DATAFLOW_CATALOG_ROUTES } from "@/features/inventory/dataflowCatalogRoutes";
import {
  INVENTORY_RESOURCES_PATH,
  inventoryEntityParams,
} from "@/features/inventory/resourceLinks";
import { SYNC_MAPPINGS_ROUTE } from "@/features/inventory/syncSections";
import {
  INSPECTOR_VIEWS,
  coverageExplanationsHref,
  observabilityListHref,
  targetRulesHref,
} from "@/features/observability/observabilityRoutes";
import { PLAYBOOK_TAB_ROUTES, playbooksTabFromPath, visiblePlaybookTabs } from "@/features/playbooks/playbookNavigation";
import { PROJECT_WORKSPACE_SECTIONS } from "@/features/playbooks/projectRoutes";
import {
  observabilityTab,
  visibleObservabilityTabs,
} from "@/features/observability/observabilityRoutes";
import { SD_LABEL_SETTING_CONTROLS } from "@/features/observability/sdLabelControls";
import {
  accessDirectorySection,
  visibleAccessDirectorySections,
} from "@/features/access-control/accessDirectorySections";
import { railEntityLabelKey } from "@/features/inventory/components/inventory/inventoryCategories";
import type { PermissionsValue } from "@/shared/auth/permissionsContext";
import i18n, { changeAppLanguage } from "@/shared/i18n";
import { SETTING_DEFINITIONS } from "@/shared/settings/registry";
import { accountSettingsSectionHref } from "@/shared/settings/navigation";

import { buildSearchMetadata, matchSearchMetadata, type SearchMetadataEntry } from "./navigation";

const translate = (key: string) => i18n.t(key);

/** Capability grid stub: the adapter must consume permissions, never rebuild the policy. */
function permissions(allowed: readonly string[], isAdmin = false): PermissionsValue {
  const grid = new Set(allowed);
  return {
    roles: [],
    isAdmin,
    can: (action, resourceType) => grid.has(`${action}:${resourceType}`),
    canAny: (resourceType, actions) =>
      actions.some((action) => grid.has(`${action}:${resourceType}`)),
    hasRole: () => false,
    userId: null,
    scopeKey: `test:grid:${[...grid].sort().join(",")}:${isAdmin}`,
  };
}

function coversPath(entries: SearchMetadataEntry[], path: string): boolean {
  return entries.some((entry) => entry.destination.path === path);
}

function destinationPaths(permissionsValue: PermissionsValue): string[] {
  return visibleNavigation(permissionsValue).flatMap((section) =>
    section.items.map((item) => item.path),
  );
}

function findSetting(entries: readonly SearchMetadataEntry[], key: string) {
  return entries.find((entry) => entry.destination.settingKey === key);
}

beforeAll(async () => {
  await changeAppLanguage("en");
});

afterAll(async () => {
  await changeAppLanguage("en");
});

describe("search metadata provider", () => {
  it("indexes exactly the visible navigation pages with their canonical destinations", () => {
    const user = permissions(["READ:INVENTORY"]);
    const entries = buildSearchMetadata({ permissions: user, translate });

    const pageEntries = entries.filter((entry) => entry.id.startsWith("page:"));
    expect(pageEntries.map((entry) => entry.category)).toEqual(
      pageEntries.map(() => "navigation"),
    );
    expect(pageEntries.map((entry) => entry.destination.path)).toEqual(destinationPaths(user));

    const resources = visibleNavigation(user)
      .flatMap((section) => section.items)
      .find((item) => item.labelKey === "navItems.resources");
    expect(resources).toBeDefined();

    const hits = matchSearchMetadata(entries, translate(resources!.labelKey), "en");
    expect(hits.map((entry) => entry.destination.path)).toContain("/inventory/resources");
  });

  it("points an account setting label at its canonical section and key", () => {
    const user = permissions(["READ:INVENTORY"]);
    const entries = buildSearchMetadata({ permissions: user, translate });
    const pageSize = SETTING_DEFINITIONS.find((definition) => definition.key === "table.page_size");
    expect(pageSize).toBeDefined();

    const hits = matchSearchMetadata(entries, translate(pageSize!.titleKey), "en");
    expect(hits).toHaveLength(1);
    expect(hits[0]?.destination).toEqual({
      path: "/user/settings",
      surface: "account",
      category: "data",
      section: "data",
      settingKey: "table.page_size",
    });
    expect(hits[0]?.id).toBe("setting:account:table.page_size");
  });

  it("points an admin-only setting label at the instance settings tab", () => {
    const admin = permissions(["READ:SETTINGS"]);
    const entries = buildSearchMetadata({ permissions: admin, translate });
    const model = SETTING_DEFINITIONS.find(
      (definition) => definition.key === "assistant.instance.model",
    );
    expect(model).toBeDefined();

    const hits = matchSearchMetadata(entries, translate(model!.titleKey), "en");
    expect(hits).toHaveLength(1);
    expect(hits[0]?.destination).toEqual({
      path: "/administration/settings",
      surface: "instance",
      category: "assistant",
      settingKey: "assistant.instance.model",
    });
  });

  it("omits the admin surface and its settings without READ SETTINGS", () => {
    const user = permissions(["READ:INVENTORY"]);
    const entries = buildSearchMetadata({ permissions: user, translate });

    expect(entries.some((entry) => entry.destination.surface === "instance")).toBe(false);
    expect(entries.some((entry) => entry.destination.path === "/administration/settings")).toBe(
      false,
    );
    expect(findSetting(entries, "assistant.instance.provider")).toBeUndefined();
    expect(
      matchSearchMetadata(entries, translate("settingsRegistry.assistantProvider.title"), "en"),
    ).toEqual([]);
  });

  it("never indexes setting values, defaults, secrets or provider configuration", () => {
    const admin = permissions(["READ:SETTINGS"]);
    const entries = buildSearchMetadata({ permissions: admin, translate });

    // `connections.window.width` defaults to 1280; `assistant.instance.provider`
    // offers "openrouter". Both are values, not labels, so neither is matchable.
    expect(matchSearchMetadata(entries, "1280", "en")).toEqual([]);
    expect(matchSearchMetadata(entries, "openrouter", "en")).toEqual([]);
    // A settings row names where the setting lives, never what it holds: either a
    // shared-catalog destination (surface + category + settingKey, optionally a
    // section) or a page-owned destination (path + settingKey). No destination
    // may carry a value, a default, a current status, a token or fetched config.
    for (const entry of entries.filter((candidate) => candidate.category === "settings")) {
      const keys = Object.keys(entry.destination);
      expect(keys).toContain("path");
      expect(keys).toContain("settingKey");
      expect(keys.filter((key) => !["path", "surface", "category", "section", "settingKey"].includes(key))).toEqual([]);
      expect(keys.includes("surface")).toBe(keys.includes("category"));
      expect(entry.keywords).not.toContain("1280");
      expect(entry.keywords).not.toContain("openrouter");
    }
    // The assistant API key stays an inline secret: only its label may be
    // indexed, and the row never gains a value, a default or a token field.
    const apiKey = findSetting(entries, "assistant.instance.api_key");
    expect(JSON.stringify(apiKey ?? null)).not.toContain("sk-");
    for (const entry of entries) {
      expect(entry.keywords).not.toContain("1280");
      expect(entry.keywords).not.toContain("openrouter");
    }
  });

  it("returns the canonical list for a cleared query and nothing for an unknown one", () => {
    const admin = permissions(["READ:SETTINGS"]);
    const entries = buildSearchMetadata({ permissions: admin, translate });

    expect(matchSearchMetadata(entries, "", "en")).toEqual(entries);
    expect(matchSearchMetadata(entries, "   ", "en")).toEqual(entries);
    expect(matchSearchMetadata(entries, "no-such-portal-destination-xyz", "en")).toEqual([]);
  });

  it("accepts the same 256-character and 16-term bounds as the unified request", () => {
    const longKeyword = "x".repeat(140);
    const keywords = Array.from({ length: 16 }, (_, index) => `term${index}`);
    const entry: SearchMetadataEntry = {
      category: "navigation",
      id: "page:synthetic-bounds",
      title: "Synthetic bounds",
      description: "",
      destination: { path: "/synthetic-bounds" },
      keywords: [longKeyword, ...keywords],
    };

    // 140 characters exceeded the old 120-character local cut-off.
    expect(matchSearchMetadata([entry], longKeyword, "en")).toHaveLength(1);
    // Nine to sixteen terms are accepted by the backend and must stay visible.
    expect(matchSearchMetadata([entry], keywords.slice(0, 9).join(" "), "en")).toHaveLength(1);
    expect(matchSearchMetadata([entry], keywords.join(" "), "en")).toHaveLength(1);
    // The canonical grammar has no quoted-phrase operator: quotes are punctuation
    // separators, so a quoted name matches the same terms as the unquoted one.
    expect(matchSearchMetadata([entry], `"${keywords[0]} ${keywords[1]}"`, "en")).toHaveLength(1);
  });

  it("matches the same labels in the active language without changing identity", () => {
    const admin = permissions(["READ:SETTINGS"]);
    const english = buildSearchMetadata({ permissions: admin, translate });
    const englishHits = matchSearchMetadata(
      english,
      translate("settingsRegistry.tablePageSize.title"),
      "en",
    );

    return changeAppLanguage("ru").then(() => {
      const russian = buildSearchMetadata({ permissions: admin, translate });
      const russianHits = matchSearchMetadata(
        russian,
        translate("settingsRegistry.tablePageSize.title"),
        "ru",
      );

      expect(englishHits.map((entry) => entry.id)).toEqual(
        russianHits.map((entry) => entry.id),
      );
      expect(russianHits.map((entry) => entry.id)).toContain("setting:account:table.page_size");
      expect(russianHits[0]?.title).not.toBe(englishHits[0]?.title);
      expect(
        matchSearchMetadata(russian, translate("navItems.instanceSettings"), "ru").length,
      ).toBeGreaterThan(0);
    });
  });
});

/** Every capability the sidebar and the section rows gate on. */
const ALL_CAPABILITIES = [
  "READ:CONNECTION_TARGET",
  "READ:CONFIG_CONTEXT",
  "READ:CONNECTION_SESSION",
  "READ:INVENTORY",
  "READ:SECRET_VARIABLE",
  "READ:PLAYBOOK_PROJECT",
  "READ:PLAYBOOK_JOB_TEMPLATE",
  "READ:PLAYBOOK_EXECUTION_ENVIRONMENT",
  "READ:PLAYBOOK_RUN_GROUP",
  "READ:PLAYBOOK_TARGET_SET",
  "READ:PLAYBOOK_ASSIGNMENT",
  "READ:PLAYBOOK_SCHEDULE",
  "READ:SERVICE_PRINCIPAL",
  "READ:MONITORING",
  "READ:POLICY",
  "READ:USER",
  "READ:GROUP",
  "READ:ROLE",
  "READ:KEYCLOAK",
  "VIEW_AUDIT:AUDIT_EVENT",
  "READ:WEBHOOK",
  "READ:PROXY_NODE",
  "READ:SETTINGS",
  "READ:BACKUP",
  "READ:LICENSE",
  "READ:BRANDING",
] as const;

function fullyPermitted(): PermissionsValue {
  return permissions(ALL_CAPABILITIES);
}

function entryPath(entries: readonly SearchMetadataEntry[], id: string): string | undefined {
  return entries.find((entry) => entry.id === id)?.destination.path;
}

function matchedPaths(entries: readonly SearchMetadataEntry[], query: string): string[] {
  return matchSearchMetadata(entries, query, "en").map((entry) => entry.destination.path);
}

describe("equivalent local destinations", () => {
  it("keeps one page row and folds the default-tab alias into its keywords", () => {
    const entries = buildSearchMetadata({
      permissions: permissions(["READ:MONITORING"]),
      translate: (key: string) => key,
    });
    const observability = entries.filter((entry) => entry.destination.path === "/observability");
    expect(observability).toHaveLength(1);
    const [row] = observability;
    expect(row?.id.startsWith("page:")).toBe(true);
    // The tab's own static title survives as an alias, not as a second choice.
    expect(row?.keywords.length ?? 0).toBeGreaterThan(1);
  });

  it("does not collapse rows whose destination differs by focus or section", () => {
    const entries = buildSearchMetadata({
      permissions: fullyPermitted(),
      translate: (key: string) => key,
    });
    const samePath = entries.filter((entry) => entry.destination.path.startsWith("/observability"));
    const focused = samePath.filter((entry) => entry.destination.settingKey);
    expect(focused.length).toBeGreaterThan(0);
    expect(focused.length).toBeGreaterThan(0);
    const accountSections = entries.filter((entry) => entry.destination.path === "/user/settings");
    expect(accountSections.length).toBeGreaterThan(0);
  });
});

describe("SSO form labels", () => {
  it("finds a localized SSO field label on the SSO page and hides it when denied", () => {
    const allowed = buildSearchMetadata({ permissions: permissions(["READ:KEYCLOAK"]), translate });
    expect(matchedPaths(allowed, "Client ID")).toContain("/access-control?tab=sso");

    const denied = buildSearchMetadata({ permissions: permissions([]), translate });
    expect(matchedPaths(denied, "Client ID")).toEqual([]);
  });
});

describe("local metadata ordering", () => {
  const entry = (id: string, title: string, description: string): SearchMetadataEntry => ({
    category: "settings",
    id,
    title,
    description,
    destination: { path: `/x?setting=${id}` },
    // Both rows share the section keyword, so both match `site`/`statuses`.
    keywords: ["site labels"],
  });
  // Device first in registry order; both share the descriptive text.
  const rows = [
    entry("device", "Device statuses", "Statuses emitted by service discovery"),
    entry("site", "Site statuses", "Statuses emitted by service discovery"),
  ];

  it("puts an exact title match before a neighbour that only shares help text", () => {
    const result = matchSearchMetadata(rows, "Site statuses", "en");
    expect(result.map((row) => row.id)).toEqual(["site", "device"]);
  });

  it("keeps registry order for equal-relevance matches", () => {
    const result = matchSearchMetadata(rows, "statuses", "en");
    expect(result.map((row) => row.id)).toEqual(["device", "site"]);
  });

  it("does not reorder when the query names no title exactly", () => {
    const result = matchSearchMetadata(rows, "emitted discovery", "en");
    expect(result.map((row) => row.id)).toEqual(["device", "site"]);
  });
});

describe("search metadata sections", () => {
  beforeAll(async () => {
    await changeAppLanguage("en");
  });

  afterAll(async () => {
    await changeAppLanguage("en");
  });

  it("indexes the named destination inside every area with its owner's href", () => {
    const entries = buildSearchMetadata({ permissions: fullyPermitted(), translate });

    const expected: ReadonlyArray<readonly [string, string]> = [
      ["tab:playbooks:runs", PLAYBOOK_TAB_ROUTES.runs],
      ["tab:playbooks:settings", PLAYBOOK_TAB_ROUTES.settings],
      ["tab:observability:discovery-settings", "/observability?tab=discovery-settings"],
      ["tab:observability:rules", targetRulesHref()],
      ["tab:observability:coverage", coverageExplanationsHref()],
      [
        "tab:observability:inspector-metrics:cards",
        observabilityListHref("cards"),
      ],
      [
        "tab:access-control:directory:groups",
        "/access-control?tab=directory&section=groups",
      ],
      ["tab:proxies:collection:assignments", proxyCollectionHref("assignments")],
      ["tab:sync:mappings", SYNC_MAPPINGS_ROUTE],
      ["tab:dataflow:addressGroups", DATAFLOW_CATALOG_ROUTES.addressGroups],
      ["tab:active-connections:view:history", "/connections/active?view=history"],
      [
        "tab:account-settings:section:interface",
        accountSettingsSectionHref("interface"),
      ],
      [
        "tab:inventory-resources:entity:Devices",
        `${INVENTORY_RESOURCES_PATH}?${inventoryEntityParams("Devices")}`,
      ],
    ];

    for (const [id, path] of expected) {
      expect(entryPath(entries, id), id).toBe(path);
    }
    for (const id of expected.map(([id]) => id)) {
      expect(entries.find((entry) => entry.id === id)?.category, id).toBe("navigation");
    }
    // Every inspector view and every playbooks tab is present, not just a sample.
    for (const view of INSPECTOR_VIEWS) {
      expect(entryPath(entries, `tab:observability:inspector-metrics:${view}`)).toBe(
        observabilityListHref(view),
      );
    }
    for (const [tab, route] of Object.entries(PLAYBOOK_TAB_ROUTES)) {
      // A default tab can collapse into the page row that opens the same route.
      expect(
        entryPath(entries, `tab:playbooks:${tab}`) ?? (coversPath(entries, route) ? route : undefined),
        tab,
      ).toBeDefined();
    }
  });

  it("drops a section the page's own gate denies and keeps the readable sibling", () => {
    const entries = buildSearchMetadata({
      permissions: permissions(["READ:USER", "READ:MONITORING"]),
      translate,
    });

    // Directory: only the collection this caller may read.
    expect(entryPath(entries, "tab:access-control:directory:users")).toBe(
      "/access-control?tab=directory&section=users",
    );
    expect(entries.some((entry) => entry.id === "tab:access-control:directory:groups")).toBe(false);
    expect(entries.some((entry) => entry.id === "tab:access-control:directory:roles")).toBe(false);
    expect(entries.some((entry) => entry.id === "tab:access-control:directory:grants")).toBe(false);

    // Monitoring is readable, so its tabs and views stay.
    expect(entryPath(entries, "tab:observability:inspector-metrics:alerts")).toBe(
      observabilityListHref("alerts"),
    );

    // Domains this caller cannot open at all contribute nothing.
    expect(entries.filter((entry) => entry.id.startsWith("tab:playbooks:")).length).toBe(0);
    expect(entries.filter((entry) => entry.id.startsWith("tab:proxies:")).length).toBe(0);
    expect(entries.filter((entry) => entry.id.startsWith("tab:sync:")).length).toBe(0);
    expect(entries.filter((entry) => entry.id.startsWith("tab:dataflow:")).length).toBe(0);
    expect(
      entries.filter((entry) => entry.id.startsWith("tab:inventory-resources:")).length,
    ).toBe(0);
    expect(
      entries.filter((entry) => entry.id.startsWith("tab:active-connections:")).length,
    ).toBe(0);
  });

  it("keeps one playbooks tab readable without the settings section", () => {
    const entries = buildSearchMetadata({
      permissions: permissions(["READ:PLAYBOOK_RUN_GROUP"]),
      translate,
    });

    expect(
      entryPath(entries, "tab:playbooks:runs") ?? (coversPath(entries, PLAYBOOK_TAB_ROUTES.runs) ? PLAYBOOK_TAB_ROUTES.runs : undefined),
    ).toBe(PLAYBOOK_TAB_ROUTES.runs);
    expect(entries.some((entry) => entry.id === "tab:playbooks:settings")).toBe(false);
    // The default projects tab is represented by the page row, not twice.
    expect(entries.some((entry) => entry.id === "tab:playbooks:projects")).toBe(false);
    // The page row resolves to the first readable tab, which is runs here.
    expect(coversPath(entries, PLAYBOOK_TAB_ROUTES.runs)).toBe(true);
  });

  it("finds service discovery, interface settings and the MCP page by abbreviation", () => {
    const entries = buildSearchMetadata({ permissions: fullyPermitted(), translate });

    expect(matchedPaths(entries, "sd")).toContain("/observability?tab=discovery-settings");
    expect(matchedPaths(entries, "sd")).toContain("/observability");
    expect(matchedPaths(entries, "ui")).toContain(
      accountSettingsSectionHref("interface"),
    );
    expect(matchedPaths(entries, "mcp")).toContain("/mcp");
    expect(matchedPaths(entries, "insp")).toContain(
      observabilityListHref("profiles"),
    );
    expect(matchedPaths(entries, "prom")).toContain(observabilityListHref("cards"));
    expect(matchedPaths(entries, "sso")).toContain("/access-control?tab=sso");
    expect(matchedPaths(entries, "pat")).toContain(accountSettingsSectionHref("tokens"));
  });

  it("carries no setting value, default or secret on a section row", () => {
    const entries = buildSearchMetadata({ permissions: fullyPermitted(), translate });
    const sectionEntries = entries.filter((entry) => entry.id.startsWith("tab:"));

    expect(sectionEntries.length).toBeGreaterThan(0);
    for (const entry of sectionEntries) {
      // A section row is a plain destination: no setting key, category or
      // surface, so the palette cannot resolve it into a catalog reveal.
      expect(Object.keys(entry.destination)).toEqual(["path"]);
      expect(entry.keywords).not.toContain("1280");
      expect(entry.keywords).not.toContain("openrouter");
      expect(JSON.stringify(entry)).not.toContain("api_key");
    }
    expect(matchedPaths(entries, "openrouter")).toEqual([]);
  });

  it("keeps section identity stable across languages", () => {
    const admin = fullyPermitted();
    const english = buildSearchMetadata({ permissions: admin, translate });

    return changeAppLanguage("ru").then(() => {
      const russian = buildSearchMetadata({ permissions: admin, translate });
      const sectionIds = (entries: readonly SearchMetadataEntry[]) =>
        entries.filter((entry) => entry.id.startsWith("tab:")).map((entry) => entry.id);

      expect(sectionIds(russian)).toEqual(sectionIds(english));
      const russianInterface = russian.find(
        (entry) => entry.id === "tab:account-settings:section:interface",
      );
      const englishInterface = english.find(
        (entry) => entry.id === "tab:account-settings:section:interface",
      );
      expect(russianInterface?.title).not.toBe(englishInterface?.title);
    });
  });

  it("recomputes the section rows when permissions change", () => {
    const admin = buildSearchMetadata({ permissions: fullyPermitted(), translate });
    const reader = buildSearchMetadata({
      permissions: permissions(["READ:INVENTORY"]),
      translate,
    });

    const monitorId = "tab:observability:inspector-metrics:alerts";
    expect(admin.some((entry) => entry.id === monitorId)).toBe(true);
    expect(reader.some((entry) => entry.id === monitorId)).toBe(false);
    // The same permissions value still yields the same rows: the build is a
    // pure function of the authorization grid, not cached state.
    expect(
      buildSearchMetadata({ permissions: permissions(["READ:INVENTORY"]), translate })
        .filter((entry) => entry.id.startsWith("tab:"))
        .map((entry) => entry.id),
    ).toEqual(reader.filter((entry) => entry.id.startsWith("tab:")).map((entry) => entry.id));
    expect(admin.some((entry) => entry.id === monitorId)).toBe(true);
  });
});

describe("search metadata parity with the rendering owners", () => {
  beforeAll(async () => {
    await changeAppLanguage("en");
  });

  afterAll(async () => {
    await changeAppLanguage("en");
  });

  /** Entry-scoped grants only: a partial admin, not a superuser. */
  function scopedPersona(): PermissionsValue {
    return permissions([
      "READ:PLAYBOOK_RUN_GROUP",
      "READ:PLAYBOOK_TARGET_SET",
      "READ:MONITORING",
      "READ:GROUP",
    ]);
  }

  it("emits the playbook tabs, observability tabs and directory sections the page offers", () => {
    const persona = scopedPersona();
    const entries = buildSearchMetadata({ permissions: persona, translate });
    const ids = entries.map((entry) => entry.id);

    const visiblePlaybookRoutes = visiblePlaybookTabs(persona).map((definition) => definition.route);
    const emittedPlaybookRoutes = ids
      .filter((id) => id.startsWith("tab:playbooks:"))
      .map((id) => entries.find((entry) => entry.id === id)!.destination.path);
    for (const route of visiblePlaybookRoutes) {
      expect(emittedPlaybookRoutes.includes(route) || coversPath(entries, route), route).toBe(true);
    }
    for (const route of emittedPlaybookRoutes) {
      expect(visiblePlaybookRoutes, route).toContain(route);
    }
    const visibleObservabilityRoutes = visibleObservabilityTabs(persona).map((definition) => definition.href);
    const emittedObservabilityRoutes = ids
      .filter((id) => id.startsWith("tab:observability:") && !id.includes(":inspector-metrics:"))
      .map((id) => entries.find((entry) => entry.id === id)!.destination.path);
    for (const route of visibleObservabilityRoutes) {
      expect(emittedObservabilityRoutes.includes(route) || coversPath(entries, route), route).toBe(true);
    }
    for (const route of emittedObservabilityRoutes) {
      expect(visibleObservabilityRoutes, route).toContain(route);
    }
    expect(ids.filter((id) => id.startsWith("tab:access-control:directory:"))).toEqual(
      visibleAccessDirectorySections(persona).map(
        (definition) => `tab:access-control:directory:${definition.id}`,
      ),
    );
  });

  it("opens every section through the parameter its page parses", () => {
    const entries = buildSearchMetadata({ permissions: fullyPermitted(), translate });
    const sectionEntries = entries.filter((entry) => entry.id.startsWith("tab:"));

    for (const entry of sectionEntries) {
      const url = new URL(entry.destination.path, "https://example.test");
      if (entry.id.startsWith("tab:playbooks:")) {
        // The shell selects a tab by path.
        expect(playbooksTabFromPath(url.pathname), entry.id).toBe(
          entry.id.slice("tab:playbooks:".length),
        );
        continue;
      }
      if (entry.id.startsWith("tab:observability:") && !entry.id.includes(":inspector-metrics:")) {
        expect(observabilityTab(url.searchParams.get("tab")).id, entry.id).toBe(
          entry.id.slice("tab:observability:".length),
        );
        continue;
      }
      if (entry.id.startsWith("tab:access-control:directory:")) {
        expect(accessDirectorySection(url.searchParams.get("section"))?.id, entry.id).toBe(
          entry.id.slice("tab:access-control:directory:".length),
        );
      }
    }
  });

  it("indexes the rail workspaces and the dataflow views by their owner labels", () => {
    const entries = buildSearchMetadata({ permissions: fullyPermitted(), translate });
    const byId = (id: string) => entries.find((entry) => entry.id === id);

    // A page row covers the rail root, never these entries; each one is its own
    // `?entity=` destination with the title the rail renders.
    for (const workspace of ["config-contexts", "ipam-workspace", "cabling-workstation"] as const) {
      const entry = byId(`tab:inventory-resources:entity:${workspace}`);
      expect(entry?.destination.path, workspace).toBe(
        `/inventory/resources?entity=${workspace}`,
      );
      expect(entry?.title, workspace).toBe(translate(railEntityLabelKey(workspace)));
    }

    // The two inner views of the flows list select `?view=` on the same route.
    for (const view of ["topology", "list"]) {
      const entry = byId(`tab:dataflow:view:${view}`);
      expect(new URL(String(entry?.destination.path), "https://example.test").searchParams.get("view"), view).toBe(view);
    }

    // Project workspace sections are need-id destinations: `projectSectionHref`
    // carries a concrete project and the route has no parameterised form, so the
    // matrix records them as context-limited instead of indexing a guess.
    expect(PROJECT_WORKSPACE_SECTIONS).toHaveLength(4);
    expect(entries.some((entry) => entry.id.startsWith("tab:project-workspace"))).toBe(false);
  });

  it("reaches the discovery label controls as settings rows", () => {
    const entries = buildSearchMetadata({ permissions: fullyPermitted(), translate });
    const statuses = entries.find((entry) => entry.id === "setting:discovery:sd-site_statuses");

    expect(statuses?.category).toBe("settings");
    expect(statuses?.destination).toEqual({
      path: "/observability?tab=discovery-settings&setting=sd-site_statuses",
      settingKey: "sd-site_statuses",
    });
    expect(entries.filter((entry) => entry.id.startsWith("setting:discovery:"))).toHaveLength(
      SD_LABEL_SETTING_CONTROLS.length,
    );
    expect(matchSearchMetadata(entries, "site statuses", "en").map((entry) => entry.id)).toContain(
      "setting:discovery:sd-site_statuses",
    );
    // The labels stay readable without the update capability; only the tab gate
    // decides whether the rows exist at all.
    expect(
      buildSearchMetadata({ permissions: permissions(["READ:INVENTORY"]), translate }).some(
        (entry) => entry.id.startsWith("setting:discovery:"),
      ),
    ).toBe(false);
  });
});
