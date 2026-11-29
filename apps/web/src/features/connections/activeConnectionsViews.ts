/**
 * Canonical views of the active-connections list, selected by `?view=`. The
 * rendered switch and the GlobalSearch metadata both read this list, so a view
 * id and its label key have one owner.
 */
export const ACTIVE_CONNECTIONS_ROUTE = "/connections/active";

export const ACTIVE_CONNECTION_VIEWS = [
  { view: "active", labelKey: "activeConnections.views.active" },
  { view: "history", labelKey: "activeConnections.views.history" },
] as const;

export type ActiveConnectionView = (typeof ACTIVE_CONNECTION_VIEWS)[number]["view"];

/** Resolves `?view=`; anything else is the live list. */
export function activeConnectionView(value: string | null | undefined): ActiveConnectionView {
  return ACTIVE_CONNECTION_VIEWS.find((candidate) => candidate.view === value)?.view ?? "active";
}

/**
 * Canonical href of one view, carrying the caller's other query parameters.
 * Search rows and in-page links both build their destination here.
 */
export function activeConnectionViewHref(
  view: ActiveConnectionView,
  params: URLSearchParams = new URLSearchParams(),
): string {
  const next = new URLSearchParams(params);
  next.set("view", view);
  return `${ACTIVE_CONNECTIONS_ROUTE}?${next.toString()}`;
}
