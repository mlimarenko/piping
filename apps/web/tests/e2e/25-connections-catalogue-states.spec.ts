import { captureLayoutThemes, expect, expectRoutedPage, test } from "./fixtures";

declare global {
  interface Window {
    catalogueProbe: {
      limits: number[];
      orderingSettingReads: number;
      releaseFull: () => void;
    };
  }
}

test("saved table is ready before the full catalogue", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.addInitScript(() => {
    const fetch = window.fetch.bind(window);
    const probe = window.catalogueProbe = { limits: [] as number[], orderingSettingReads: 0, releaseFull: () => {} };
    const full = new Promise<void>(resolve => { probe.releaseFull = resolve; });
    const json = (body: unknown) => new Response(JSON.stringify(body), { headers: { "Content-Type": "application/json" } });
    window.fetch = async (input, init) => {
      const url = new URL(input instanceof Request ? input.url : String(input), window.location.href);
      if (url.origin !== window.location.origin) return fetch(input, init);
      if (url.pathname === "/api/v1/settings/effective/inventory.display.ordering") probe.orderingSettingReads++;
      if (url.pathname === "/api/v1/settings/effective/connections.workspace.filters") {
        return json({ key: "connections.workspace.filters", value: { viewMode: "table" }, source: "user" });
      }
      if (url.pathname !== "/api/v1/connections/targets") return fetch(input, init);
      const limit = Number(url.searchParams.get("limit"));
      probe.limits.push(limit);
      if (limit > 1000) await full;
      return json({
        items: [{ id: "00000000-0000-4000-8000-000000000001", name: "fixture-router", target_kind: "device", status: "active" }],
        total: 1,
        limit,
        offset: 0,
      });
    };
  });
  await page.goto("/connections?lang=en");
  await expect(page.getByText("fixture-router", { exact: true }).first()).toBeVisible({ timeout: 15_000 });
  const firstRead = await page.evaluate(() => ({
    limit: window.catalogueProbe.limits[0],
    orderingSettingReads: window.catalogueProbe.orderingSettingReads,
  }));
  console.log("Initial table request:", firstRead);
  expect(firstRead.limit).toBe(50);
  expect(firstRead.orderingSettingReads).toBe(0);
  await expect(page.getByText("Loading connection targets…", { exact: true })).toHaveCount(0);
  await page.evaluate(() => window.catalogueProbe.releaseFull());
});

test("catalogue refresh pauses while connections is hidden and resumes on return", async ({ page }) => {
  const pathname = "/api/v1/connections/targets";
  let targetRequests = 0;
  page.on("request", request => {
    if (new URL(request.url()).pathname === pathname) targetRequests++;
  });
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.clock.install();
  await page.goto("/connections?lang=en&view=tree");
  await expectRoutedPage(page);
  await expect.poll(() => targetRequests).toBeGreaterThan(0);
  const beforeVisibleRefresh = targetRequests;
  await page.clock.fastForward(11_000);
  await expect.poll(() => targetRequests).toBeGreaterThan(beforeVisibleRefresh);
  await page.getByRole("button", { name: "Inventory", exact: true }).click();
  const resources = page.getByRole("link", { name: "Resources", exact: true });
  await resources.click();
  await expect(page).toHaveURL(/\/inventory\/resources/);
  await expect(resources).toHaveAttribute("aria-current", "page");
  const beforeHiddenRefresh = targetRequests;
  await page.clock.fastForward(31_000);
  await expect(resources).toHaveAttribute("aria-current", "page");
  console.log("Catalogue requests with inventory active:", { before: beforeHiddenRefresh, after: targetRequests });
  expect(targetRequests).toBe(beforeHiddenRefresh);
  await page.goBack();
  await expect(page).toHaveURL(/\/connections/);
  await page.clock.fastForward(11_000);
  await expect.poll(() => targetRequests).toBeGreaterThan(beforeHiddenRefresh);
});

test("a failed workspace chunk leaves navigation usable and sends a bounded report", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const reports: string[] = [];
  await page.exposeFunction("recordFixtureRum", (body: string) => { reports.push(body); });
  await page.addInitScript(() => {
    localStorage.setItem("piping.telemetry.consent", "granted");
    const fetchOriginal = window.fetch.bind(window);
    window.fetch = (input, init) => {
      const { origin, pathname } = new URL(input instanceof Request ? input.url : String(input), location.href);
      if (origin === location.origin && pathname === "/api/v1/rum/config") {
        return Promise.resolve(Response.json({ enabled: true, default_enabled: false }));
      }
      if (origin === location.origin && pathname === "/api/v1/rum/report") {
        if (typeof init?.body !== "string") throw new Error("Expected a JSON report body");
        void (window as unknown as { recordFixtureRum: (body: string) => Promise<void> })
          .recordFixtureRum(init.body);
        return Promise.resolve(new Response(null, { status: 202 }));
      }
      return fetchOriginal(input, init);
    };
  });
  let failedChunks = 0;
  await page.context().route(/\/assets\/ConnectionsWorkspace-[^/]+\.js$/, route => {
    failedChunks++;
    return route.abort("failed");
  });
  await page.goto("/inventory/resources?lang=en&private=fixture-private-query");
  await expectRoutedPage(page);
  await page.waitForFunction(() => performance.getEntriesByType("resource")
    .some(entry => /\/assets\/rum-[^/]+\.js$/.test(new URL(entry.name).pathname)));
  const navigation = page.getByRole("navigation").first();
  await navigation.getByRole("button", { name: "Connections", exact: true }).click();
  await navigation.locator('a[href="/connections"]').click();
  await expect(page).toHaveURL(/\/connections/);
  await expect(page.getByRole("alert")).toContainText("Unknown error");
  expect(failedChunks).toBeGreaterThan(0);
  await expect(navigation).toBeVisible();
  await expect(page.getByText("Something went wrong", { exact: true })).toHaveCount(0);
  await page.evaluate(() => window.dispatchEvent(new Event("pagehide")));
  await expect.poll(() => reports.flatMap(body => JSON.parse(body).events as unknown[])).toContainEqual({
    type: "js_error", source: "react", route: "connections", boundary: "workspace", fault: "module_load",
  });
  expect(reports.join("")).not.toMatch(/fixture-private-query|ConnectionsWorkspace-|https?:\/\//);
  await captureLayoutThemes(page, process.env.PWA114_SCREENSHOTS, "workspace-chunk-error");
  await navigation.getByRole("link", { name: "Resources", exact: true }).click();
  await expect(page).toHaveURL(/\/inventory\/resources/);
  await expectRoutedPage(page);
  await expect(page.getByRole("alert")).toHaveCount(0);
});

test("whitespace and padded searches retain loaded targets across catalogue views", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.addInitScript(() => {
    const originalFetch = window.fetch.bind(window);
    window.fetch = (input, init) => {
      const url = new URL(input instanceof Request ? input.url : String(input), window.location.href);
      if (url.origin === window.location.origin && url.pathname === "/api/v1/connections/targets") {
        const query = url.searchParams.get("search") || "";
        const items = query === "" || query === "router-1"
          ? [{ id: "00000000-0000-4000-8000-000000000001", name: "router-1", target_kind: "device", status: "active" }]
          : [];
        return Promise.resolve(new Response(JSON.stringify({ items, total: items.length, limit: 100, offset: 0 }), {
          headers: { "Content-Type": "application/json" },
        }));
      }
      return originalFetch(input, init);
    };
  });
  await page.goto("/connections?lang=en");
  await expectRoutedPage(page);
  const views = page.getByRole("group", { name: "Workspace view" });
  for (const mode of ["Tree", "Cards", "Table"]) {
    await views.getByRole("button", { name: mode, exact: true }).click();
    await expect(page.getByText("router-1", { exact: true }).first()).toBeVisible();
    const search = page.getByRole("textbox").first();
    for (const term of [" ", " router-1 "]) {
      await search.fill("missing-target");
      await expect(page.getByText("No targets match your search or filters", { exact: true })).toBeVisible();
      await search.fill(term);
      await expect(page.getByText("router-1", { exact: true }).first()).toBeVisible();
      await expect(search).toHaveValue(term);
      await expect(page.getByText("No connection targets available", { exact: true })).toHaveCount(0);
      await expect(page.getByRole("link", { name: "Add device" })).toHaveCount(0);
    }
    await search.fill("");
    await captureLayoutThemes(page, process.env.PWA114_SCREENSHOTS, `whitespace-${mode.toLowerCase()}`);
  }
});

for (const viewport of [
  { name: "desktop-en", width: 1440, height: 900, language: "en" },
  { name: "mobile-ru", width: 390, height: 844, language: "ru" },
]) {
  test(`catalogue errors, empty setup and existing editors: ${viewport.name}`, async ({ page }) => {
    await page.setViewportSize(viewport);
    await page.addInitScript(language => {
      localStorage.setItem("i18nextLng", language);
      const originalFetch = window.fetch.bind(window);
      let failed = true;
      document.addEventListener("click", event => {
        if ((event.target as HTMLElement).closest("button")?.textContent?.match(/Retry|Повторить/)) failed = false;
      }, true);
      window.fetch = (input, init) => {
        const url = new URL(input instanceof Request ? input.url : String(input), window.location.href);
        if (url.origin === window.location.origin && url.pathname === "/api/v1/connections/targets") {
          const status = failed ? (language === "ru" ? 403 : 500) : 200;
          return Promise.resolve(new Response(JSON.stringify(status !== 200
            ? { message: "private fixture detail" }
            : { items: [], total: 0, limit: 100, offset: 0 }), {
            status, headers: { "Content-Type": "application/json" },
          }));
        }
        return originalFetch(input, init);
      };
    }, viewport.language);
    await page.goto(`/connections?lang=${viewport.language}`);
    await expectRoutedPage(page);
    await expect(page.getByRole("alert")).toContainText(/Could not load connection targets|Не удалось загрузить хосты/);
    await captureLayoutThemes(page, process.env.PWA114_SCREENSHOTS, `${viewport.name}-error`);
    await page.getByRole("button", { name: /Retry|Повторить/ }).click();
    const empty = page.getByText(/No connection targets available|Нет доступных хостов/, { exact: true });
    await expect(empty).toBeVisible();
    await expect(page.locator("html")).toHaveAttribute("lang", viewport.language);
    await expect(page.getByText("private fixture detail")).toHaveCount(0);
    await expect(page.getByRole("heading", { level: 1 })).toHaveCount(1);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
    await captureLayoutThemes(page, process.env.PWA114_SCREENSHOTS, viewport.name);
    const views = page.getByRole("group", { name: /^(Workspace view|Представление Workspace)$/ });
    for (const mode of [/Table|Таблица/, /Cards|Карточки/, /Tree|Дерево/]) {
      await views.getByRole("button", { name: mode, exact: true }).click();
      await expect(empty).toBeVisible();
      const search = page.getByRole("textbox").first();
      await search.fill("missing fixture target");
      await expect(page.getByText(/No targets match your search or filters|Нет хостов по вашему запросу или фильтрам/, { exact: true })).toBeVisible();
      await page.getByRole("button", { name: /Reset search and filters|Сбросить поиск и фильтры/ }).click();
      await expect(search).toBeFocused();
      await expect(search).toHaveValue("");
      await expect(empty).toBeVisible();
    }
    for (const name of [/Add device|Добавить устройство/, /Add virtual machine|Добавить виртуальную машину/]) {
      const link = page.getByRole("link", { name });
      await expect(link).toBeVisible();
      await link.focus();
      await expect(link).toBeFocused();
      await page.keyboard.press("Enter");
      await expect(page).toHaveURL(/\/inventory\/resources\/.+\/new\?return=%2Fconnections/);
      await expect(page.getByRole("heading", { level: 1 })).toHaveCount(1);
      await page.getByRole("button", { name: /Back to connections|К подключениям/ }).click();
      await expect(page).toHaveURL(/\/connections$/);
      await expect(empty).toBeVisible();
    }
  });
}
