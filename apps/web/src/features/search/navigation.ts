import { visibleNavigation } from "@/app/navigation";
import type { PermissionsValue } from "@/shared/auth/permissionsContext";
import { PAGE_LOCAL_SETTING_DEFINITIONS, SETTING_DEFINITIONS } from "@/shared/settings/registry";
import type { SettingCategory, SettingDefinition } from "@/shared/settings/registry";
import {
  normalizeSearchLabel,
  searchQueryTokens,
} from "@/shared/search/query";
import {
  resolveSettingDestination,
  settingsCategoryLabelKey,
  type SettingDestination,
  type SettingsSurface,
} from "@/shared/settings/navigation";
import { buildSearchSections } from "./sections";

/**
 * Static, request-free search metadata for the portal's own destinations.
 *
 * The single GlobalSearch surface merges these entries with backend category
 * hits. This module never ranks, sorts or reorders backend data: entries keep
 * the canonical registry order and the caller appends backend hits separately.
 *
 * Sources are the registries the product already renders:
 * - pages: `visibleNavigation(permissions)` owns visibility, ordering and paths;
 * - sections: `buildSearchSections` indexes the named tabs and inner views each
 *   page selects from its own parameter, under the same gate as that page;
 * - settings: `SETTING_DEFINITIONS` title/description/visibility metadata only.
 *
 * Settings values, defaults, secrets and provider configuration are never read,
 * indexed or returned. A destination that cannot be resolved from the visible
 * navigation registry is dropped instead of falling back to another route.
 */

export type SearchMetadataCategory = "navigation" | "settings";

/** Portal surface that renders a setting catalog, owned by the shared settings contract. */
export type { SettingsSurface };

export interface SearchMetadataDestination {
  /**
   * Canonical page path, taken from the visible navigation registry. Settings
   * entries build their URL with `settingDestinationHref` from the shared
   * settings owner, which adds the category/section and focus parameters.
   */
  path: string;
  /** Settings surface that renders the entry. */
  surface?: SettingsSurface;
  /** Catalog category the destination page renders. */
  category?: SettingCategory;
  /** Account section id; the account settings page selects it by `?section=`. */
  section?: string;
  /** Registry key of the setting to reveal after navigation; never its value. */
  settingKey?: string;
}

export interface SearchMetadataEntry {
  category: SearchMetadataCategory;
  /** Stable, language-independent identity (`page:…`, `tab:…` or `setting:…`). */
  id: string;
  title: string;
  description: string;
  destination: SearchMetadataDestination;
  /** Extra searchable labels (section, subheader, catalog group) plus the setting key. */
  keywords: readonly string[];
}

export interface SearchMetadataInput {
  permissions: PermissionsValue;
  /**
   * The existing i18n translate function (`useTranslation().t` or an
   * `i18n.t` wrapper) bound to the active language. Titles and descriptions are
   * resolved here so the contract carries display labels, not translation keys.
   */
  translate: (key: string) => string;
}

/**
 * Filters static metadata by the normalized query, preserving registry order.
 *
 * An empty or whitespace-only query returns every entry (clearing the query
 * restores the canonical list); an unknown query returns none. The query bounds
 * and tokenization come from the shared search query owner, so static matching
 * accepts the same 256-character/16-term query the unified dialog sends.
 * Backend hits are not passed through this function and keep their server
 * ranking.
 */
export function matchSearchMetadata(
  entries: readonly SearchMetadataEntry[],
  query: string,
  language: string,
): SearchMetadataEntry[] {
  const tokens = searchQueryTokens(query, language);
  if (tokens.length === 0) return [...entries];
  const matched = entries.filter((entry) => {
    const haystack = normalizeSearchLabel(
      [entry.title, entry.description, ...entry.keywords].join(" "),
      language,
    );
    return tokens.every((token) => haystack.includes(token));
  });
  // A local row whose title is exactly what the caller typed is the intended
  // destination; a neighbour that only shares help text must not come first.
  // Equal-relevance rows keep the registry order they were emitted in.
  const requested = normalizeSearchLabel(query.trim(), language);
  const exact = matched.filter((entry) => normalizeSearchLabel(entry.title, language) === requested);
  return exact.length > 0 && exact.length < matched.length
    ? [...exact, ...matched.filter((entry) => !exact.includes(entry))]
    : matched;
}

/**
 * Deliberate abbreviations for page rows whose rendered title is short or
 * branded. Static tokens only: a key here is an owner page that has no inner
 * section row of its own for this vocabulary.
 */
const NAV_ITEM_SYNONYMS: Readonly<Record<string, readonly string[]>> = {
  "navItems.observability": ["observability", "monitoring", "service discovery", "sd", "prometheus", "inspector"],
  "navItems.sync": ["providers", "sync", "integration"],
  "navItems.mcp": ["mcp", "model context protocol"],
  "navItems.sso": ["sso", "keycloak", "oidc", "saml"],
  "navItems.settings": ["ui", "preferences", "appearance", "pat"],
  "navItems.instanceSettings": ["administration", "configuration", "catalog"],
};

function navigationEntries(
  sections: ReturnType<typeof visibleNavigation>,
  translate: (key: string) => string,
): SearchMetadataEntry[] {
  return sections.flatMap((section) => {
    const sectionLabel = translate(section.labelKey);
    return section.items.map((item) => {
      const title = translate(item.labelKey);
      const keywords = [sectionLabel];
      if (item.subheaderKey) keywords.push(translate(item.subheaderKey));
      const synonyms = NAV_ITEM_SYNONYMS[item.labelKey];
      if (synonyms) keywords.push(...synonyms);
      return {
        category: "navigation" as const,
        id: `page:${section.labelKey}:${item.labelKey}`,
        title,
        description: sectionLabel,
        destination: { path: item.path },
        keywords,
      };
    });
  });
}

function settingEntry(
  definition: SettingDefinition,
  destination: SettingDestination,
  path: string,
  translate: (key: string) => string,
): SearchMetadataEntry {
  const title = translate(definition.titleKey);
  const description = translate(definition.descriptionKey);
  const categoryLabel = translate(settingsCategoryLabelKey(definition.category));
  return {
    category: "settings",
    id: `setting:${destination.surface}:${definition.key}`,
    title,
    description,
    destination: {
      path,
      surface: destination.surface,
      category: destination.category,
      ...(destination.section ? { section: destination.section } : {}),
      settingKey: destination.settingKey,
    },
    keywords: [definition.key, categoryLabel],
  };
}

function settingEntries(
  sections: ReturnType<typeof visibleNavigation>,
  translate: (key: string) => string,
): SearchMetadataEntry[] {
  const navItems = sections.flatMap((section) => section.items);
  const surfacePaths = new Map<SettingsSurface, string>();
  for (const item of navItems) {
    if (item.settingsSurface && !surfacePaths.has(item.settingsSurface)) {
      surfacePaths.set(item.settingsSurface, item.path);
    }
  }
  const availability = {
    instance: surfacePaths.has("instance"),
    account: surfacePaths.has("account"),
  };

  const catalog = SETTING_DEFINITIONS.flatMap((definition) => {
    // The shared settings owner decides the surface from the definition's own
    // visibility and the same page gate the catalog uses; no catalog row means
    // no destination rather than another route.
    const destination = resolveSettingDestination(definition, availability);
    if (!destination) return [];
    const path = surfacePaths.get(destination.surface);
    return path ? [settingEntry(definition, destination, path, translate)] : [];
  });

  // Settings a page owner renders itself, outside the generic server catalog.
  // Only their static title and description are searchable; the value, default
  // and secret target are never read. The reveal destination is the same
  // `?setting=` parameter the catalog row already honours.
  const instancePath = surfacePaths.get("instance");
  const pageLocal = !availability.instance || !instancePath ? [] :
    PAGE_LOCAL_SETTING_DEFINITIONS.flatMap((definition) => {
      if (definition.internal || definition.visibility !== "admin") return [];
      return [settingEntry(definition, {
        surface: "instance" as const,
        category: definition.category,
        settingKey: definition.key,
      }, instancePath, translate)];
    });

  return [...catalog, ...pageLocal];
}

/**
 * Builds the static metadata the GlobalSearch dialog searches alongside backend
 * hits. Page visibility and destinations come from `visibleNavigation`; section
 * rows come from the page owners' own tab and route registries; setting entries
 * come from the registry metadata that the same catalogs render.
 *
 * Every row is recomputed from `permissions`, so a capability change drops the
 * destinations the caller may no longer open on the next build.
 */
/**
 * Collapse local rows that open the exact same destination.
 *
 * A page row and its own default-tab projection can point at one path: keeping
 * both would offer two identical choices. Only an identical destination is
 * collapsed — the path plus the settings focus/section identity — so different
 * tabs, focused settings and account/instance surfaces stay separate. The page
 * row wins; the other row's static title and description survive as searchable
 * aliases rather than as a second choice.
 */
function collapseEquivalentDestinations(entries: SearchMetadataEntry[]): SearchMetadataEntry[] {
  const groups = new Map<string, SearchMetadataEntry[]>();
  for (const entry of entries) {
    const destination = entry.destination;
    const identity = [
      destination.path,
      destination.settingKey ?? "",
      destination.section ?? "",
      destination.surface ?? "",
      destination.category ?? "",
    ].join("\u0000");
    const group = groups.get(identity);
    if (group) group.push(entry);
    else groups.set(identity, [entry]);
  }
  const collapsed: SearchMetadataEntry[] = [];
  for (const entry of entries) {
    const destination = entry.destination;
    const identity = [
      destination.path,
      destination.settingKey ?? "",
      destination.section ?? "",
      destination.surface ?? "",
      destination.category ?? "",
    ].join("\u0000");
    const group = groups.get(identity) ?? [entry];
    if (group.length === 1) {
      collapsed.push(entry);
      continue;
    }
    const primary = group.find((row) => row.id.startsWith("page:")) ?? group[0];
    if (entry !== primary) continue;
    const aliases = group
      .filter((row) => row !== primary)
      .flatMap((row) => [row.title, row.description])
      .filter((value) => value.length > 0);
    collapsed.push({
      ...primary,
      keywords: Array.from(new Set([...primary.keywords, ...aliases])),
    });
  }
  return collapsed;
}

export function buildSearchMetadata({
  permissions,
  translate,
}: SearchMetadataInput): SearchMetadataEntry[] {
  const navigation = visibleNavigation(permissions);
  return collapseEquivalentDestinations([
    ...navigationEntries(navigation, translate),
    ...buildSearchSections({ permissions, translate }),
    ...settingEntries(navigation, translate),
  ]);
}
