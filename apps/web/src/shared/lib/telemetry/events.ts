/**
 * Closed browser report vocabulary and the canonical client projection.
 *
 * Every value that leaves the tab is built here from a fixed vocabulary, a
 * validated route segment and — for JavaScript errors — frames that belong to
 * this build's own asset manifest. A call site may add only a closed boundary
 * and a route that is collapsed through the same allow-list; it never supplies
 * free-form text. A new product event, boundary or route is a paired change in
 * the backend allow-list, not a string argument.
 */
import { routeModuleFailure } from "../routeLazy";
import { trustedStack, type ReadonlyAssetSet } from "./manifest";

export const PRODUCT_EVENTS = [
  "app_opened",
  "connection_session_created",
  "playbook_job_created",
] as const;

export type ProductEvent = (typeof PRODUCT_EVENTS)[number];

export type WebVitalMetric = "lcp" | "cls" | "inp" | "fcp" | "ttfb";

/**
 * Error classification. `react` covers anything reported from application code
 * (error boundaries, mutation handlers); `uncaught` and `unhandled_rejection`
 * are browser-global events. Mirrors the relay's closed source list.
 */
export const CLIENT_ERROR_SOURCES = [
  "uncaught",
  "unhandled_rejection",
  "react",
] as const;

export type ClientErrorSource = (typeof CLIENT_ERROR_SOURCES)[number];

/**
 * Shell boundary that caught the error. A closed vocabulary, deliberately
 * separate from the free-form `scope` label a fallback may render: the label is
 * copy, this value is the report.
 */
export const CLIENT_BOUNDARIES = ["app", "page", "workspace"] as const;

export type ClientBoundary = (typeof CLIENT_BOUNDARIES)[number];

/**
 * Why the code failed, not how. `module_load` means a routed chunk never
 * arrived or failed to evaluate; an ordinary exception has no fault at all.
 */
export const CLIENT_ERROR_FAULTS = ["module_load"] as const;

export type ClientErrorFault = (typeof CLIENT_ERROR_FAULTS)[number];

/**
 * Route segments the relay accepts. Anything else leaves the browser as
 * `other`, so an identifier, a slug or an attacker-chosen path never becomes a
 * report value. Mirrors the closed list in the backend `metrics/web.rs`; a new
 * route is a paired code change, not a free-form string.
 */
export const ROUTE_SEGMENTS = [
  "access-control",
  "admin",
  "administration",
  "api-docs",
  "assistant",
  "audit",
  "audit-logs",
  "auth",
  "automation-secrets",
  "backup",
  "config-contexts",
  "connections",
  "custom-fields",
  "device-dashboard",
  "health",
  "inventory",
  "license",
  "licensing",
  "mcp",
  "metrics",
  "monitoring",
  "observability",
  "playbooks",
  "providers",
  "proxy-nodes",
  "secrets",
  "settings",
  "sources",
  "sync-jobs",
  "user-settings",
  "webhooks",
  "instance-branding",
] as const;

const OTHER_ROUTE = "other";

/**
 * Collapse a path to one allow-listed segment; query and ids never survive.
 *
 * The account settings catalog is the only `user` subtree with a category, so
 * exactly `/user/settings` (and deeper) folds onto `user-settings`; any other
 * `user` path is `other` rather than a lower-cased identifier.
 */
export function routeSegment(raw: string): string {
  const [path = ""] = raw.split(/[?#]/, 1);
  const [segment = "", second = ""] = path
    .replace(/^\/api\/v1\//, "")
    .replace(/^\/+/, "")
    .split("/");
  if (segment === "user") {
    return second === "settings" ? "user-settings" : OTHER_ROUTE;
  }
  return (ROUTE_SEGMENTS as readonly string[]).includes(segment)
    ? segment
    : OTHER_ROUTE;
}

/**
 * One browser report. The relay validates every field again; this shape only
 * keeps call sites honest. No message, user id, form value, header or raw URL
 * exists in the contract. `stack` is never an original stack: it is the
 * `path:line:column` projection of manifest-trusted frames.
 */
export type TelemetryEvent =
  | { type: "vital"; metric: WebVitalMetric; value: number }
  | {
      type: "js_error";
      source: ClientErrorSource;
      route: string;
      /** Shell boundary that caught the error; absent when not boundary-scoped. */
      boundary?: ClientBoundary;
      /** Present only for a route chunk failure; absent for ordinary exceptions. */
      fault?: ClientErrorFault;
      stack?: string;
    }
  | { type: "api_failure"; route: string; status: number }
  | { type: "product_event"; event: ProductEvent };

/**
 * Closed attribution a shell boundary may add. `route` names the surface that
 * owns the failure (a retained workspace stays `connections` while another
 * route is visible) and is collapsed through the same allow-list, so an
 * identifier never becomes a report value.
 */
export interface ClientErrorAttribution {
  boundary?: ClientBoundary;
  route?: string;
}

/** Route of the document that produced the report. */
function currentRoute(): string {
  return routeSegment(
    typeof window === "undefined" ? "" : window.location.pathname,
  );
}

function errorStack(error: unknown): string | undefined {
  if (typeof error !== "object" || error === null) return undefined;
  try {
    const stack = (error as { stack?: unknown }).stack;
    return typeof stack === "string" ? stack : undefined;
  } catch {
    return undefined;
  }
}

/**
 * Project an error to the report contract.
 *
 * The thrown value never crosses this boundary: only the internal module-load
 * marker, a trusted stack (the error's own, or its cause for a wrapped chunk
 * rejection) and the boundary attribution are read. A message, function name,
 * origin, argument list, query, fragment, HTTP status or component stack is not
 * representable, so a hostile error object cannot choose a report value.
 */
export function projectClientError(
  source: ClientErrorSource,
  error: unknown,
  trustedAssets: ReadonlyAssetSet | null,
  attribution: ClientErrorAttribution = {},
): TelemetryEvent {
  const moduleLoad = routeModuleFailure(error);
  const stack =
    trustedStack(errorStack(error), trustedAssets) ??
    (moduleLoad
      ? trustedStack(errorStack(moduleLoad.cause), trustedAssets)
      : undefined);
  const event: Extract<TelemetryEvent, { type: "js_error" }> = {
    type: "js_error",
    source,
    route:
      attribution.route === undefined
        ? currentRoute()
        : routeSegment(attribution.route),
  };
  if (attribution.boundary !== undefined) event.boundary = attribution.boundary;
  if (moduleLoad) event.fault = "module_load";
  if (stack !== undefined) event.stack = stack;
  return event;
}

/**
 * Project a failed API call. `0` is the network class (the request never
 * produced a response); only server failures and that class are reportable.
 * A 4xx is an expected answer to user input and stays out.
 */
export function projectApiFailure(
  path: string,
  status: number,
): TelemetryEvent | null {
  if (status !== 0 && (status < 500 || status > 599)) return null;
  return { type: "api_failure", route: routeSegment(path), status };
}
