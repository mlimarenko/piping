import { apiRequest, expect, test, expectRoutedPage } from "./fixtures";

test.describe("playbooks UX", () => {
  test("keeps setup pages focused on the current resource", async ({
    appPage: page,
  }) => {
    await page.goto("/playbooks/settings/execution-environments");
    await page.waitForLoadState("networkidle");
    await expectRoutedPage(page);

    await expect(page.getByTestId("playbooks-workflow")).toHaveCount(0);
    await expect(page.getByRole("button", { name: /New playbook|Новый плейбук/i })).toHaveCount(0);
    await expect(page.getByRole("button", { name: /Run playbook|Запустить плейбук/i })).toHaveCount(0);
    await expect(
      page.getByRole("button", {
        name: /^(Create|Создать)$/i,
      }),
    ).toBeVisible();

    const setupNavigation = page.getByRole("navigation", {
      name: /^Settings sections$|^Разделы настроек$/i,
    });
    const executionEnvironmentsLink = setupNavigation.getByRole("link", {
      name: /^Execution Environments$|^Среды выполнения$/i,
    });
    const targetSetsLink = setupNavigation.getByRole("link", {
      name: /^Target Sets$|^Наборы целей$/i,
    });
    await expect(executionEnvironmentsLink).toHaveAttribute("aria-current", "page");
    await expect(targetSetsLink).toHaveAttribute("href", /\/playbooks\/settings\/target-sets$/);
    await expect(targetSetsLink).not.toHaveAttribute("aria-current", "page");
    await targetSetsLink.focus();
    await targetSetsLink.press("Enter");
    await expect(page).toHaveURL(/\/playbooks\/settings\/target-sets$/);
    await expectRoutedPage(page);
    await expect(page.getByRole("heading", { name: /Target sets|Наборы целей/i })).toBeVisible();
    await expect(targetSetsLink).toHaveAttribute("aria-current", "page");
    await expect(executionEnvironmentsLink).not.toHaveAttribute("aria-current", "page");
    await expect(page.getByTestId("playbooks-workflow")).toHaveCount(0);
    await expect(page.getByRole("button", { name: /Run playbook|Запустить плейбук/i })).toHaveCount(0);
    await expect(
      page.getByRole("button", { name: /^(Create|Создать)$/i }),
    ).toBeVisible();
  });

  test("opens execution environment details from the row", async ({
    appPage: page,
  }) => {
    await page.goto("/playbooks/settings/execution-environments");
    await page.waitForLoadState("networkidle");
    await expectRoutedPage(page);

    const row = page.locator("tr", { hasText: "Synthetic demo environment" }).first();
    await expect(row).toBeVisible();
    await expect(row).toHaveAttribute("role", "button");
    const actions = row.getByRole("button", { name: /Actions: Synthetic demo environment|Действия: Synthetic demo environment/i });
    await expect(actions).toBeVisible();

    await row.focus();
    await row.press("Enter");

    const dialog = page.getByRole("dialog", { name: "Synthetic demo environment" });
    await expect(dialog).toBeVisible();
    await expect(dialog.getByText("piping-ansible-runner:local")).toBeVisible();

    await dialog.press("Escape");
    await expect(dialog).toHaveCount(0);
    await expect(row).toBeFocused();
    await page.keyboard.press("Tab");
    await expect(actions).toBeFocused();
    await actions.click();
    await expect(dialog).toHaveCount(0);
    await page.getByRole("menuitem", { name: /^(Details|Детали)$/i }).click();
    await expect(dialog).toBeVisible();
    await expect(dialog.getByText("piping-ansible-runner:local")).toBeVisible();
    await dialog.getByRole("button", { name: /^(Close|Закрыть)$/i }).last().click();
    await expect(actions).toBeFocused();
  });

  test("keeps a stable collection anchor when a refetch removes the preview row", async ({ appPage: page }) => {
    await page.goto("/playbooks/settings/execution-environments?lang=en");
    const row = page.locator("tr", { hasText: "Synthetic demo environment" });
    await expect(row).toBeVisible();
    const response = await apiRequest(page, "GET", "/api/v1/playbooks/execution-environments");
    const data = await response.json() as { items: { id: string }[] };
    expect(data.items).toHaveLength(1);
    await row.focus();
    await row.press("Enter");
    const dialog = page.getByRole("dialog", { name: "Synthetic demo environment" });
    await expect(dialog).toBeVisible();
    await page.evaluate(() => {
      const original = window.fetch.bind(window);
      window.fetch = async (input, init) => {
        const request = new Request(input, init);
        const url = new URL(request.url);
        if (request.method === "GET" && url.pathname === "/api/v1/playbooks/execution-environments") {
          return Response.json({
            items: [{
              id: "00000000-0000-4000-8000-000000000999",
              name: "Surviving runner",
              description: "Synthetic surviving runner",
              image: "piping-ansible-runner:local",
              pull_policy: "if_not_present",
              runner_group: "default",
              enabled: true,
              env: {},
              settings: {},
              metadata: {},
              created_at: "2026-06-01T00:00:00Z",
              updated_at: "2026-06-01T00:00:00Z",
            }],
            total: 1,
            limit: 100,
            offset: 0,
          });
        }
        return original(request);
      };
    });
    await page.getByRole("button", { name: "Refresh", includeHidden: true }).evaluate(button => {
      if (!(button instanceof HTMLButtonElement)) throw new Error("Refresh must be a button");
      button.click();
    });
    await expect(row).toHaveCount(0);
    await expect(page.locator("tr", { hasText: "Surviving runner" })).toBeVisible();
    await expect(dialog).toBeVisible();
    await dialog.press("Escape");
    await expect(page.getByRole("region", { name: "Execution environments", exact: true })).toBeFocused();
    await page.keyboard.press("Tab");
    await expect(page.locator(":focus")).not.toHaveText(/Skip to content/);
  });
});
