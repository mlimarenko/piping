/**
 * Small, statically imported telemetry facade.
 *
 * The RUM implementation is a lazy chunk so it never grows the initial bundle.
 * This module is the only import call sites need; it loads and starts collection
 * only when deployment policy and the browser choice allow it, and it projects
 * every report to the closed contract before buffering it.
 */
import {
  isTelemetryAllowed,
  loadTelemetryPolicy,
  subscribeTelemetryConsent,
} from "./consent";
import { projectApiFailure, projectClientError } from "./events";
import type {
  ClientErrorAttribution,
  ClientErrorSource,
  ProductEvent,
  TelemetryEvent,
} from "./events";
import { trustedAssets } from "./manifest";
import type * as RumModule from "./rum";

let rum: typeof RumModule | null = null;
let loading: Promise<typeof RumModule> | null = null;
let pending: TelemetryEvent[] = [];
let subscribed = false;

const MAX_PENDING = 40;

/** Load policy without delaying the app; reconcile changes while the chunk loads. */
export function initTelemetry(): void {
  if (!subscribed) {
    subscribeTelemetryConsent(() => startTelemetryIfAllowed());
    subscribed = true;
  }
  void loadTelemetryPolicy();
}

function loadRum(): Promise<typeof RumModule> {
  loading ??= import("./rum").then((module) => {
    rum = module;
    return module;
  });
  return loading;
}

/** Start collection when allowed; a withheld choice leaves it unloaded. */
export function startTelemetryIfAllowed(): void {
  if (!isTelemetryAllowed()) {
    rum?.stopTelemetry();
    pending = [];
    return;
  }
  void loadRum()
    .then((module) => {
      if (!isTelemetryAllowed()) return;
      module.startTelemetry();
      if (pending.length > 0) {
        const buffered = pending;
        pending = [];
        module.submitEvents(buffered);
      }
    })
    .catch(() => {
      // An unavailable telemetry chunk must never affect the application.
    });
}

/** Queue one already-projected report, or hand it to the loaded chunk. */
function emit(event: TelemetryEvent): void {
  if (!isTelemetryAllowed()) return;
  if (rum !== null && rum.submitEvents([event])) return;
  if (pending.length < MAX_PENDING) pending.push(event);
}

/** Record one allow-listed product event when collection is enabled. */
export function trackProductEvent(event: ProductEvent): void {
  emit({ type: "product_event", event });
}

/** Count a browser-observed server failure or a network rejection (`0`). */
export function trackApiFailure(path: string, status: number): void {
  const event = projectApiFailure(path, status);
  if (event !== null) emit(event);
}

/**
 * Report an error from application code. The thrown value is read here, not by
 * the call site's consumer: only its classification, the owning route, the
 * closed boundary attribution and manifest-trusted frames become an event.
 * Messages and context never leave; nothing is projected or queued before the
 * visitor has allowed collection.
 */
export function captureClientError(
  source: ClientErrorSource,
  error: unknown,
  attribution?: ClientErrorAttribution,
): void {
  if (!isTelemetryAllowed()) return;
  emit(projectClientError(source, error, trustedAssets(), attribution));
}
