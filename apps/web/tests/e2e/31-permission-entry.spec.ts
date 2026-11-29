import { expect, test, type Page } from "@playwright/test";
import en from "../../src/shared/i18n/locales/en";
import ru from "../../src/shared/i18n/locales/ru";
import type { components } from "../../src/shared/api/schema.gen";

type Capability = components["schemas"]["CapabilityDto"];

interface Persona {
  name: string;
  capabilities: Capability[];
  entries: Capability[];
  landing: string;
  section?: keyof typeof en.nav;
}

const personas: Persona[] = [
  { name: "account", capabilities: [], entries: [], landing: "/user/settings" },
  { name: "backup-unadmitted", capabilities: [{ action: "UPDATE", resource_type: "BACKUP" }], entries: [],
    landing: "/user/settings" },
  { name: "proxy-unadmitted", capabilities: [
    { action: "READ", resource_type: "PROXY_NODE" },
    { action: "CREATE", resource_type: "PROXY_NODE" },
    { action: "UPDATE", resource_type: "PROXY_NODE" },
  ], entries: [], landing: "/user/settings" },
  { name: "inventory-reader", capabilities: [{ action: "READ", resource_type: "INVENTORY" }], entries: [],
    landing: "/inventory/resources", section: "inventory" },
  { name: "monitoring-reader",
    capabilities: (["READ", "CREATE", "UPDATE", "DELETE"] as const).map(action => ({ action, resource_type: "MONITORING" })),
    entries: [{ action: "READ", resource_type: "MONITORING" }], landing: "/observability", section: "monitoring" },
  { name: "sso-reader", capabilities: [{ action: "READ", resource_type: "KEYCLOAK" }],
    entries: [{ action: "READ", resource_type: "KEYCLOAK" }], landing: "/access-control?tab=sso", section: "administration" },
  { name: "restore-operator", capabilities: [
    { action: "UPDATE", resource_type: "BACKUP" },
    { action: "MANAGE_POLICIES", resource_type: "POLICY" },
    { action: "MANAGE_ROLES", resource_type: "ROLE" },
  ],
    entries: [{ action: "UPDATE", resource_type: "BACKUP" }], landing: "/administration/backup", section: "administration" },
  { name: "user-directory-reader", capabilities: [{ action: "READ", resource_type: "USER" }],
    entries: [{ action: "READ", resource_type: "USER" }], landing: "/access-control?tab=directory", section: "accessControl" },
  { name: "directory-role-reader", capabilities: [
    { action: "READ", resource_type: "USER" },
    { action: "READ", resource_type: "ROLE" },
  ], entries: [
    { action: "READ", resource_type: "USER" },
    { action: "READ", resource_type: "ROLE" },
  ], landing: "/access-control?tab=directory", section: "accessControl" },
  { name: "group-directory-reader", capabilities: [{ action: "READ", resource_type: "GROUP" }],
    entries: [{ action: "READ", resource_type: "GROUP" }], landing: "/access-control?tab=directory", section: "accessControl" },
  { name: "role-directory-reader", capabilities: [{ action: "READ", resource_type: "ROLE" }],
    entries: [{ action: "READ", resource_type: "ROLE" }], landing: "/access-control?tab=directory", section: "accessControl" },
];

async function requests(page: Page) {
  return page.evaluate(() => (window as unknown as {
    permissionFixtureRequests: Array<{ path: string; method: string }>;
  }).permissionFixtureRequests);
}

for (const viewport of [
  { width: 1440, height: 1000, language: "en" },
  { width: 390, height: 844, language: "ru" },
] as const) {
  for (const persona of personas) {
    test(`${persona.name} ${viewport.language} ${viewport.width}`, async ({ page }, info) => {
      const strings = viewport.language === "en" ? en : ru;
      await page.setViewportSize({ width: viewport.width, height: viewport.height });
      await page.addInitScript(({ persona, language }) => {
        Object.defineProperty(navigator, "language", { value: language });
        Object.defineProperty(navigator, "languages", { value: [language] });
        const original = window.fetch.bind(window);
        const calls: Array<{ path: string; method: string }> = [];
        Object.assign(window, { permissionFixtureRequests: calls });
        window.fetch = async (input, init) => {
          const url = new URL(input instanceof Request ? input.url : String(input), location.href);
          const method = init?.method ?? (input instanceof Request ? input.method : "GET");
          if (url.pathname.startsWith("/api/")) calls.push({ path: url.pathname, method });
          if (url.pathname === "/api/v1/admin/auth/oidc/settings" && method === "GET") {
            return Response.json({
              enabled: true, issuer_url: "https://identity.example.test", client_id: "control-plane",
              redirect_url: `${location.origin}/api/v1/auth/sso/callback`, scopes: ["openid", "profile"],
              group_claim: "groups", provisioning_mode: "jit", client_secret_state: { enabled: true, has_value: true },
              can_test_connection: false,
            });
          }
          const response = await original(input, init);
          if (url.pathname !== "/api/v1/auth/me" || !response.ok) return response;
          const body = await response.json();
          body.roles = ["admin"];
          body.capabilities = persona.capabilities;
          body.ui_capabilities = persona.entries;
          return Response.json(body, { status: response.status, headers: response.headers });
        };
      }, { persona, language: viewport.language });

      await page.goto("/");
      await expect(page).toHaveURL(url => `${url.pathname}${url.search}` === persona.landing);
      await expect(page.locator("#main-content [data-slot='page-layout']")).toHaveCount(1);
      await expect(page.getByRole("heading", { level: 1 })).toHaveCount(1);

      if (persona.name === "sso-reader") {
        await expect(page.getByRole("textbox", { name: strings.accessControl.sso.issuerUrl })).toHaveValue("https://identity.example.test");
        await expect(page.getByRole("textbox", { name: strings.accessControl.sso.issuerUrl })).toHaveAttribute("readonly");
        await expect(page.getByRole("switch", { name: strings.accessControl.sso.enabled })).toBeDisabled();
        await expect(page.getByRole("button", { name: strings.save, exact: true })).toHaveCount(0);
        await expect(page.getByRole("button", { name: strings.inventory.sync.testConnection })).toBeDisabled();
        expect((await requests(page)).some(call => /\/access-control\/(users|groups|roles|policies|role-assignments)$/.test(call.path))).toBe(false);
      }
      if (persona.name === "restore-operator") {
        await expect(page.getByRole("tab", { name: strings.backup.importTab })).toHaveAttribute("aria-selected", "true");
        await expect(page.getByRole("tab", { name: strings.backup.exportTab })).toHaveCount(0);
      }
      if (persona.name === "user-directory-reader") {
        await expect(page.getByRole("link", { name: strings.accessControl.tabs.users, exact: true })).toBeVisible();
        await expect(page.getByRole("link", { name: strings.accessControl.tabs.roles, exact: true })).toHaveCount(0);
        await expect.poll(async () => (await requests(page)).some(call => call.path.endsWith("/access-control/users"))).toBe(true);
        expect((await requests(page)).some(call => /\/access-control\/(groups|roles|policies|role-assignments)$/.test(call.path))).toBe(false);
        await expect(page.getByRole("note", { name: strings.accessControl.users.rolesUnknown }).first()).toBeVisible();
      }
      if (persona.name === "group-directory-reader") {
        await expect(page.getByRole("link", { name: strings.accessControl.tabs.groups, exact: true })).toBeVisible();
        await expect(page.getByRole("note", { name: strings.accessControl.groups.assignmentsUnknown }).first()).toBeVisible();
        expect((await requests(page)).some(call => /\/access-control\/(users|roles|policies|role-assignments)$/.test(call.path))).toBe(false);
      }
      if (persona.name === "directory-role-reader") {
        const administrator = page.getByRole("row").filter({ hasText: "admin@piping.demo" });
        await expect(administrator).toContainText("Platform Admin");
        await expect(administrator.getByRole("note")).toHaveCount(0);
      }
      if (persona.name === "role-directory-reader") {
        await expect(page.getByRole("link", { name: strings.accessControl.tabs.roles, exact: true })).toBeVisible();
        await expect(page.getByRole("note", { name: strings.accessControl.roles.policiesUnknown }).first()).toBeVisible();
        expect((await requests(page)).some(call => /\/access-control\/(users|groups|policies)$/.test(call.path))).toBe(false);
      }
      if (persona.name === "monitoring-reader") {
        await page.goto("/observability?tab=inspector-metrics");
        await expect(page.getByRole("heading", { level: 1 })).toHaveCount(1);
        await expect(page.getByRole("button", { name: strings.observability.quickStart.title })).toHaveCount(0);
        await expect(page.locator("#main-content a[href$='/new']")).toHaveCount(0);
        await expect(page.locator("#inspector-preview-target")).toBeDisabled();
        expect((await requests(page)).some(call => call.path.startsWith("/api/v1/inventory/")
          || call.path === "/api/v1/connections/targets")).toBe(false);
      }

      expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1)).toBe(true);
      await page.screenshot({ path: info.outputPath("workspace.png"), animations: "disabled" });
      if (viewport.width < 768) {
        await page.locator("#mobile-navigation-toggle").click();
      } else {
        const sidebar = page.locator('[data-slot="app-sidebar"]');
        if ((await sidebar.boundingBox())!.width < 100) {
          await sidebar.getByRole("button", { name: strings.topBar.toggleSidebar }).click();
        }
      }
      const sidebar = page.locator('[data-slot="app-sidebar"]');
      await expect(sidebar).toBeVisible();
      await expect(sidebar.getByRole("button", { name: strings.nav.integrations, exact: true })).toBeVisible();
      const shouldSeeAdministration = persona.section === "administration";
      await expect(sidebar.getByRole("button", { name: strings.nav.administration, exact: true })).toHaveCount(shouldSeeAdministration ? 1 : 0);
      if (persona.section) {
        await expect(sidebar.getByRole("button", { name: strings.nav[persona.section], exact: true })).toBeVisible();
        await expect(sidebar.locator(`a[href="${persona.landing}"]`)).toHaveAttribute("aria-current", "page");
      }
      await sidebar.getByRole("button", { name: strings.topBar.toggleSidebar }).focus();
      await page.keyboard.press("Tab");
      await expect(page.getByRole("tooltip")).toHaveCount(0);
      await page.screenshot({ path: info.outputPath("navigation.png"), animations: "disabled" });
      if (viewport.width < 768) {
        await page.keyboard.press("Escape");
        await expect(sidebar).toHaveCount(0);
        await expect(page.locator("#mobile-navigation-toggle")).toBeFocused();
      }

      if (["inventory-reader", "monitoring-reader", "backup-unadmitted", "proxy-unadmitted"].includes(persona.name)) {
        const deniedPath = persona.name === "inventory-reader" ? "/inventory/resources/Sites/new"
          : persona.name === "monitoring-reader" ? "/observability/sources/new"
          : persona.name === "backup-unadmitted" ? "/administration/backup"
          : "/connections/proxies/new";
        await page.goto(deniedPath);
        await expect(page.getByText(strings.accessDenied.body)).toBeVisible();
        await expect(page.getByTestId("entity-editor-page")).toHaveCount(0);
        expect((await requests(page)).some(call => call.path === "/api/v1/monitoring/query-sources")).toBe(false);
        if (persona.name === "proxy-unadmitted") {
          expect((await requests(page)).some(call => call.path.includes("proxy-nodes"))).toBe(false);
        }
        await page.screenshot({ path: info.outputPath("editor-denied.png"), animations: "disabled" });
      }
      expect((await requests(page)).filter(call => ["POST", "PUT", "PATCH", "DELETE"].includes(call.method)
        && !call.path.startsWith("/api/v1/settings/user/")
        && call.path !== "/api/v1/auth/session-refresh")).toEqual([]);
    });
  }
}
