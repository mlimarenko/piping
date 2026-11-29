import {
  SERVER_SETTING_DEFINITIONS,
  type SettingCategory,
  type SettingDefinition,
} from "./registry";

/**
 * Canonical settings destinations: routes, query parameters, account sections
 * and setting-level hrefs.
 *
 * The two catalogs and the GlobalSearch metadata all read this module instead
 * of restating a category map, a section id list or a query key. Account
 * section ids and their rendered categories are pure data here; icons and
 * layout stay in the pages that render them.
 */

/** Route of the instance settings catalog, gated by `READ SETTINGS`. */
export const INSTANCE_SETTINGS_ROUTE = "/administration/settings";

/** Route of the account settings catalog, open to every signed-in user. */
export const ACCOUNT_SETTINGS_ROUTE = "/user/settings";

/** Portal surface that renders a settings catalog. */
export type SettingsSurface = "instance" | "account";

/**
 * Catalog categories in render order. The instance catalog orders its groups
 * by this list and validates `?category=` against it; an account section
 * renders only the categories it declares below.
 */
export const SETTINGS_CATEGORY_ORDER = [
  "appearance",
  "connections",
  "workspace",
  "assistant",
  "data",
] as const satisfies readonly SettingCategory[];

/** Category shown when the URL names none or an unknown one. */
export const DEFAULT_SETTINGS_CATEGORY: SettingCategory = SETTINGS_CATEGORY_ORDER[0];

/** Query parameter naming the active instance catalog category. */
export const SETTINGS_CATEGORY_PARAM = "category";

/** Query parameter naming the active account catalog section. */
export const ACCOUNT_SETTINGS_SECTION_PARAM = "section";

/** Query parameter naming the setting row to reveal after navigation. */
export const SETTINGS_FOCUS_PARAM = "setting";

export function settingsCategoryLabelKey(category: SettingCategory): string {
  return `settingsCatalog.category.${category}`;
}

/** Resolves `?category=`; an unknown name stays unresolved instead of guessing. */
export function parseSettingsCategory(
  value: string | null | undefined,
): SettingCategory | undefined {
  return SETTINGS_CATEGORY_ORDER.find((category) => category === value);
}

export type AccountSettingsSectionId =
  | "profile"
  | "interface"
  | "connections"
  | "data"
  | "credentials"
  | "tokens";

export interface AccountSettingsSection {
  id: AccountSettingsSectionId;
  labelKey: string;
  /** Catalog categories the section renders; empty for sections with their own content. */
  categories: readonly SettingCategory[];
}

/** Account sections in navigation order; `/user/settings?section=` selects one. */
export const ACCOUNT_SETTINGS_SECTIONS: readonly AccountSettingsSection[] = [
  { id: "profile", labelKey: "userSettings.profileSection", categories: [] },
  { id: "interface", labelKey: "userSettings.interfaceSection", categories: ["appearance"] },
  {
    id: "connections",
    labelKey: "userSettings.connectionPreferences",
    categories: ["connections"],
  },
  { id: "data", labelKey: "settingsCatalog.category.data", categories: ["data"] },
  { id: "credentials", labelKey: "userSettings.personalCredentialSets", categories: [] },
  { id: "tokens", labelKey: "userSettings.apiTokens", categories: [] },
];

export const DEFAULT_ACCOUNT_SETTINGS_SECTION: AccountSettingsSectionId = "profile";

/** Resolves `?section=`; an unknown id stays unresolved instead of guessing. */
export function parseAccountSettingsSection(
  value: string | null | undefined,
): AccountSettingsSectionId | undefined {
  return ACCOUNT_SETTINGS_SECTIONS.find((section) => section.id === value)?.id;
}

/** The account section that renders a catalog category, if any. */
export function accountSettingsSectionForCategory(
  category: SettingCategory,
): AccountSettingsSection | undefined {
  return ACCOUNT_SETTINGS_SECTIONS.find((section) => section.categories.includes(category));
}

export interface SettingsHrefContext {
  search?: string;
  hash?: string;
}

function hrefParams(context?: SettingsHrefContext): URLSearchParams {
  const params = new URLSearchParams(context?.search);
  params.delete(SETTINGS_CATEGORY_PARAM);
  params.delete(ACCOUNT_SETTINGS_SECTION_PARAM);
  params.delete(SETTINGS_FOCUS_PARAM);
  return params;
}

function settingsHref(
  path: string,
  params: URLSearchParams,
  context?: SettingsHrefContext,
): string {
  const search = params.toString();
  return `${path}${search ? `?${search}` : ""}${context?.hash ?? ""}`;
}

/**
 * Instance catalog tab href. The default category keeps its current URL free
 * of `?category=`; other keys of the incoming location survive.
 */
export function adminSettingsCategoryHref(
  category: SettingCategory,
  context?: SettingsHrefContext,
): string {
  const params = hrefParams(context);
  if (category !== DEFAULT_SETTINGS_CATEGORY) {
    params.set(SETTINGS_CATEGORY_PARAM, category);
  }
  return settingsHref(INSTANCE_SETTINGS_ROUTE, params, context);
}

/**
 * Account catalog section href. The default section keeps its current URL free
 * of `?section=`; other keys of the incoming location survive.
 */
export function accountSettingsSectionHref(
  section: AccountSettingsSectionId,
  context?: SettingsHrefContext,
): string {
  const params = hrefParams(context);
  if (section !== DEFAULT_ACCOUNT_SETTINGS_SECTION) {
    params.set(ACCOUNT_SETTINGS_SECTION_PARAM, section);
  }
  return settingsHref(ACCOUNT_SETTINGS_ROUTE, params, context);
}

/** Semantic destination of one setting; {@link settingDestinationHref} turns it into a URL. */
export interface SettingDestination {
  surface: SettingsSurface;
  category: SettingCategory;
  /** Account section rendering the category; absent on the instance surface. */
  section?: AccountSettingsSectionId;
  settingKey: string;
}

export interface SettingsSurfaceAvailability {
  /** Instance settings nav item is visible, i.e. the page gate `READ SETTINGS` passed. */
  instance: boolean;
  /** Account settings nav item is visible. */
  account: boolean;
}

/** Keys the instance catalog renders, so a link never points at a missing row. */
const INSTANCE_CATALOG_KEYS = new Set(SERVER_SETTING_DEFINITIONS.map((definition) => definition.key));

/**
 * Resolves where a setting definition is edited, or nothing when no rendered
 * catalog would show it. `internal` settings have no catalog row; admin-only
 * settings need the visible instance surface; everyone settings need the
 * account section that renders their category.
 */
export function resolveSettingDestination(
  definition: SettingDefinition,
  availability: SettingsSurfaceAvailability,
): SettingDestination | undefined {
  if (definition.internal) return undefined;
  if (!SETTINGS_CATEGORY_ORDER.includes(definition.category)) return undefined;

  if (definition.visibility === "admin") {
    if (!availability.instance || !INSTANCE_CATALOG_KEYS.has(definition.key)) return undefined;
    return {
      surface: "instance",
      category: definition.category,
      settingKey: definition.key,
    };
  }

  const section = accountSettingsSectionForCategory(definition.category);
  if (!availability.account || !section) return undefined;
  return {
    surface: "account",
    category: definition.category,
    section: section.id,
    settingKey: definition.key,
  };
}

/**
 * Canonical URL of a setting destination. The category/section parameter
 * selects the rendered group and `?setting=` identifies the row to reveal;
 * arbitrary router state in the incoming location is preserved.
 */
export function settingDestinationHref(
  destination: SettingDestination,
  context?: SettingsHrefContext,
): string {
  const params = hrefParams(context);
  let fallbackPath: string;
  if (destination.surface === "instance") {
    fallbackPath = INSTANCE_SETTINGS_ROUTE;
    if (destination.category !== DEFAULT_SETTINGS_CATEGORY) {
      params.set(SETTINGS_CATEGORY_PARAM, destination.category);
    }
  } else {
    fallbackPath = ACCOUNT_SETTINGS_ROUTE;
    const section = destination.section ?? DEFAULT_ACCOUNT_SETTINGS_SECTION;
    if (section !== DEFAULT_ACCOUNT_SETTINGS_SECTION) {
      params.set(ACCOUNT_SETTINGS_SECTION_PARAM, section);
    }
  }
  params.set(SETTINGS_FOCUS_PARAM, destination.settingKey);
  return settingsHref(fallbackPath, params, context);
}
