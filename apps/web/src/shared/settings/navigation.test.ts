import { describe, expect, it } from "vitest";

import {
  ACCOUNT_SETTINGS_SECTIONS,
  ACCOUNT_SETTINGS_ROUTE,
  DEFAULT_ACCOUNT_SETTINGS_SECTION,
  DEFAULT_SETTINGS_CATEGORY,
  INSTANCE_SETTINGS_ROUTE,
  accountSettingsSectionForCategory,
  accountSettingsSectionHref,
  adminSettingsCategoryHref,
  parseAccountSettingsSection,
  parseSettingsCategory,
  resolveSettingDestination,
  settingDestinationHref,
  settingsCategoryLabelKey,
  type SettingDestination,
  type SettingsSurfaceAvailability,
} from "./navigation";
import type { SettingDefinition } from "./registry";

const BOTH_SURFACES: SettingsSurfaceAvailability = { instance: true, account: true };

function definition(overrides: Partial<SettingDefinition>): SettingDefinition {
  return {
    key: "test.setting",
    titleKey: "test.title",
    descriptionKey: "test.description",
    category: "data",
    persistence: "server",
    cachePolicy: "none",
    defaultValue: null,
    normalize: (value) => value,
    control: "text",
    ...overrides,
  };
}

describe("settings navigation contract", () => {
  it("names the rendered category and section for each setting category", () => {
    expect(parseSettingsCategory("assistant")).toBe("assistant");
    expect(parseSettingsCategory("no-such-category")).toBeUndefined();
    expect(parseSettingsCategory(null)).toBeUndefined();
    expect(DEFAULT_SETTINGS_CATEGORY).toBe("appearance");
    expect(settingsCategoryLabelKey("data")).toBe("settingsCatalog.category.data");

    expect(accountSettingsSectionForCategory("appearance")?.id).toBe("interface");
    expect(accountSettingsSectionForCategory("connections")?.id).toBe("connections");
    expect(accountSettingsSectionForCategory("data")?.id).toBe("data");
    // The workspace category has no rendered account section.
    expect(accountSettingsSectionForCategory("workspace")).toBeUndefined();

    expect(ACCOUNT_SETTINGS_SECTIONS.map((section) => section.id)).toEqual([
      "profile",
      "interface",
      "connections",
      "data",
      "credentials",
      "tokens",
    ]);
    expect(parseAccountSettingsSection("tokens")).toBe("tokens");
    expect(parseAccountSettingsSection("assistant")).toBeUndefined();
    expect(DEFAULT_ACCOUNT_SETTINGS_SECTION).toBe("profile");
  });

  it("routes an admin setting to the instance catalog only when its page gate passed", () => {
    const admin = definition({
      key: "assistant.instance.model",
      category: "assistant",
      visibility: "admin",
    });

    expect(resolveSettingDestination(admin, BOTH_SURFACES)).toEqual({
      surface: "instance",
      category: "assistant",
      settingKey: "assistant.instance.model",
    });
    expect(resolveSettingDestination(admin, { instance: false, account: true })).toBeUndefined();
  });

  it("does not invent a destination for settings no catalog renders", () => {
    expect(resolveSettingDestination(definition({ internal: true }), BOTH_SURFACES)).toBeUndefined();
    expect(
      resolveSettingDestination(
        definition({ key: "assistant.not-in-instance-catalog", visibility: "admin" }),
        BOTH_SURFACES,
      ),
    ).toBeUndefined();
    expect(
      resolveSettingDestination(definition({ category: "workspace" }), BOTH_SURFACES),
    ).toBeUndefined();
    expect(
      resolveSettingDestination(definition({}), { instance: true, account: false }),
    ).toBeUndefined();
  });

  it("routes everyone settings to the account section that renders them", () => {
    expect(resolveSettingDestination(definition({ key: "table.page_size" }), BOTH_SURFACES)).toEqual({
      surface: "account",
      category: "data",
      section: "data",
      settingKey: "table.page_size",
    });
  });

  it("builds a deep link that selects the rendered group and names the row", () => {
    const account: SettingDestination = {
      surface: "account",
      category: "data",
      section: "data",
      settingKey: "table.page_size",
    };
    const accountHref = settingDestinationHref(account);
    expect(accountHref).toBe(
      `${ACCOUNT_SETTINGS_ROUTE}?section=data&setting=table.page_size`,
    );
    const accountParams = new URLSearchParams(accountHref.split("?")[1]);
    expect(parseAccountSettingsSection(accountParams.get("section"))).toBe("data");
    expect(accountParams.get("setting")).toBe("table.page_size");

    const instance: SettingDestination = {
      surface: "instance",
      category: "assistant",
      settingKey: "assistant.instance.model",
    };
    const instanceHref = settingDestinationHref(instance);
    expect(instanceHref).toBe(
      `${INSTANCE_SETTINGS_ROUTE}?category=assistant&setting=assistant.instance.model`,
    );
    const instanceParams = new URLSearchParams(instanceHref.split("?")[1]);
    expect(parseSettingsCategory(instanceParams.get("category"))).toBe("assistant");
    expect(instanceParams.get("setting")).toBe("assistant.instance.model");
  });

  it("preserves unrelated router state and replaces stale catalog parameters", () => {
    const href = settingDestinationHref(
      { surface: "account", category: "data", section: "data", settingKey: "table.page_size" },
      { search: "?context=fixture&section=tokens&setting=stale", hash: "#row" },
    );
    expect(href).toBe(
      `${ACCOUNT_SETTINGS_ROUTE}?context=fixture&section=data&setting=table.page_size#row`,
    );

    expect(
      adminSettingsCategoryHref("assistant", {
        search: "?context=fixture&category=appearance",
        hash: "#tab",
      }),
    ).toBe(`${INSTANCE_SETTINGS_ROUTE}?context=fixture&category=assistant#tab`);
    expect(adminSettingsCategoryHref(DEFAULT_SETTINGS_CATEGORY)).toBe(INSTANCE_SETTINGS_ROUTE);
    expect(
      accountSettingsSectionHref(DEFAULT_ACCOUNT_SETTINGS_SECTION, {
        search: "?context=fixture&section=tokens",
        hash: "#account",
      }),
    ).toBe(`${ACCOUNT_SETTINGS_ROUTE}?context=fixture#account`);
  });
});
