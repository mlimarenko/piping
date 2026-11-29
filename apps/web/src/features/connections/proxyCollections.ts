/**
 * The two proxy collections, selected by `?collection=`. The section strip
 * renders this list and the GlobalSearch metadata projects it, so an id, its
 * label key and its href have one owner.
 */
export const PROXY_COLLECTIONS = [
  { collection: "nodes", labelKey: "proxyNodes.title" },
  { collection: "assignments", labelKey: "proxyNodes.assignmentsTitle" },
] as const;

export type ProxyCollection = (typeof PROXY_COLLECTIONS)[number]["collection"];
