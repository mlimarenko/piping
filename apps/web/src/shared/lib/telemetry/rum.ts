/**
 * Browser RUM and product analytics.
 *
 * Every report goes to the same-origin relay `POST /api/v1/rum/report`. The
 * browser never holds a collector endpoint or write credentials; the backend
 * validates the payload and records it in the existing scraped metrics
 * registry. This is the only browser telemetry path: there is no vendor SDK
 * and no second consent gate.
 *
 * Nothing is queued or sent unless `isTelemetryAllowed()` is true at the moment
 * of the call AND at flush time. Withdrawing consent clears the queue and tears
 * down every listener.
 *
 * Values are projected before they enter the queue: a route is one path
 * segment, events come from a fixed union, and error frames are limited to the
 * built asset manifest. Messages, function names, query strings, storage and
 * form values are never read.
 */
import { isTelemetryAllowed, subscribeTelemetryConsent } from "./consent";
import { projectClientError } from "./events";
import type { TelemetryEvent, WebVitalMetric } from "./events";
import {
  cancelTelemetryManifest,
  loadTelemetryManifest,
  trustedAssets,
} from "./manifest";
import { canonicalRelease } from "./release";

const ENDPOINT = "/api/v1/rum/report";
const PAYLOAD_VERSION = 1;
const MAX_QUEUE = 60;
const MAX_BATCH = 20;
const FLUSH_INTERVAL_MS = 15_000;
const MAX_REPORT_CHARS = 7_500;

/** Longest interaction list kept for the INP percentile estimate. */
const MAX_TRACKED_INTERACTIONS = 10;

interface Interaction {
  id: number;
  /** Longest duration seen for this interaction id, in ms. */
  duration: number;
}

interface Observed {
  observer: PerformanceObserver;
  /** The same callback the observer delivers to, reused for `takeRecords()`. */
  callback: (entries: PerformanceEntry[]) => void;
}

interface Instruments {
  /** Last largest-contentful-paint candidate seen, in ms. */
  lcp: number;
  /** Largest layout-shift session-window score. */
  cls: number;
  clsWindow: number;
  /** First shift of the current window; `null` before any shift. */
  clsWindowStart: number | null;
  clsWindowLast: number;
  clsRegistered: boolean;
  /** Worst interactions seen, descending; the tracker keeps a bounded prefix. */
  worstInteractions: Interaction[];
  /** Distinct interactions observed; the denominator when the native count is absent. */
  observedInteractions: number;
  /** Highest interaction id seen; browser ids increase, so this counts new ones. */
  lastInteractionId: number;
  observers: Observed[];
  reported: Set<WebVitalMetric>;
  finalized: boolean;
}

let started = false;
let queue: TelemetryEvent[] = [];
let instruments: Instruments | null = null;
let flushTimer: number | undefined;
let unsubscribeConsent: (() => void) | undefined;
let onError: ((event: ErrorEvent) => void) | undefined;
let onRejection: ((event: PromiseRejectionEvent) => void) | undefined;
let onHidden: (() => void) | undefined;
let onVisibility: (() => void) | undefined;
const reportRequests = new Set<AbortController>();

/** Append to the bounded queue after checking deployment policy and preference. */
function enqueue(events: TelemetryEvent[]): void {
  if (!isTelemetryAllowed()) return;
  for (const event of events) {
    if (queue.length >= MAX_QUEUE) break;
    queue.push(event);
  }
  if (queue.length >= MAX_BATCH) flush();
}

function sendBatch(events: TelemetryEvent[]): void {
  if (events.length === 0) return;
  const release = canonicalRelease();
  const body = JSON.stringify({
    version: PAYLOAD_VERSION,
    ...(release === undefined ? {} : { release }),
    events,
  });
  if (body.length > MAX_REPORT_CHARS) {
    // Oversized reports are not split: dropping one batch is cheaper than
    // letting a hostile stack stretch the relay's body limit.
    return;
  }
  try {
    // `fetch` with `credentials: "omit"` is the only transport: it keeps the
    // session cookie off the telemetry request by contract, which a beacon
    // cannot express. `keepalive` covers the page-hide flush.
    const abort = new AbortController();
    reportRequests.add(abort);
    void fetch(ENDPOINT, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body,
      keepalive: true,
      credentials: "omit",
      // The document URL can carry a private query; never let it travel as a
      // Referer, whatever the deployment's default policy is.
      referrerPolicy: "no-referrer",
      signal: abort.signal,
    })
      .catch(() => {
        // Telemetry is best-effort; a failed report must never affect the app.
      })
      .finally(() => {
        reportRequests.delete(abort);
      });
  } catch {
    // A blocked request drops the batch; reporting never affects the app.
  }
}

/** Send queued events now. Used by the timer, by page-hide and by tests. */
export function flush(): void {
  if (!isTelemetryAllowed()) {
    queue = [];
    stopTelemetry();
    return;
  }
  while (queue.length > 0) {
    sendBatch(queue.splice(0, MAX_BATCH));
  }
}

/** Accept already-projected events from the facade; `false` means "buffer me". */
export function submitEvents(events: TelemetryEvent[]): boolean {
  if (!started || !isTelemetryAllowed()) return false;
  enqueue(events);
  return true;
}

function recordVital(metric: WebVitalMetric, value: number): void {
  const current = instruments;
  if (
    current === null ||
    current.reported.has(metric) ||
    !Number.isFinite(value) ||
    value < 0
  ) {
    return;
  }
  current.reported.add(metric);
  enqueue([{ type: "vital", metric, value }]);
}

// WebKit can silently accept an unsupported type. Native support metadata is
// required before treating the absence of entries as a measured zero.
function supportsEntryType(type: string): boolean {
  try {
    const supported = PerformanceObserver.supportedEntryTypes;
    return Array.isArray(supported) && supported.includes(type);
  } catch {
    return false;
  }
}

function observe(
  type: string,
  callback: (entries: PerformanceEntry[]) => void,
  durationThreshold?: number,
): boolean {
  if (typeof PerformanceObserver === "undefined" || instruments === null) {
    return false;
  }
  try {
    const observer = new PerformanceObserver((list) => callback(list.getEntries()));
    // `durationThreshold` belongs to the Event Timing extension of the observer
    // init dictionary; it is not in every TypeScript DOM lib. Build the value
    // as a typed variable so the standard properties stay checked.
    const init: PerformanceObserverInit & { durationThreshold?: number } = {
      type,
      buffered: true,
    };
    if (durationThreshold !== undefined) init.durationThreshold = durationThreshold;
    observer.observe(init);
    instruments.observers.push({ observer, callback });
    return true;
  } catch {
    // The browser rejected the type or the registration; the vital stays absent.
    return false;
  }
}

/**
 * Deliver entries the observer has buffered but not dispatched yet. At
 * finalisation the page may be hidden before the callback turn runs; without
 * this drain the last shifts, interactions and LCP candidate would be lost.
 */
function drainPendingEntries(): void {
  const current = instruments;
  if (current === null) return;
  for (const { observer, callback } of current.observers) {
    try {
      const pending = observer.takeRecords();
      if (pending.length > 0) callback(pending);
    } catch {
      // An observer that cannot drain just keeps its already-delivered state.
    }
  }
}

function recordNavigationTimings(): void {
  const fcp = performance.getEntriesByName("first-contentful-paint")[0];
  if (fcp) recordVital("fcp", fcp.startTime);
  const navigation = performance.getEntriesByType("navigation")[0] as
    | PerformanceNavigationTiming
    | undefined;
  if (navigation) {
    recordVital("ttfb", navigation.responseStart - navigation.startTime);
  }
}

/**
 * Vitals stay observed for the whole document lifecycle. They are reported
 * once, at finalisation, because a histogram cannot replace a previous sample:
 * an intermediate snapshot would both freeze later shifts/interactions and, if
 * repeated, count the same page view more than once.
 */
function installWebVitals(): void {
  instruments = {
    lcp: 0,
    cls: 0,
    clsWindow: 0,
    clsWindowStart: null,
    clsWindowLast: 0,
    clsRegistered: false,
    worstInteractions: [],
    observedInteractions: 0,
    lastInteractionId: 0,
    observers: [],
    reported: new Set(),
    finalized: false,
  };

  observe("largest-contentful-paint", (entries) => {
    const last = entries[entries.length - 1];
    if (last && instruments) instruments.lcp = last.startTime;
  });
  const layoutShiftRegistered =
    supportsEntryType("layout-shift") &&
    observe("layout-shift", (entries) => {
      for (const entry of entries) {
        const shift = entry as PerformanceEntry & {
          value?: number;
          hadRecentInput?: boolean;
        };
        if (typeof shift.value !== "number" || shift.hadRecentInput === true) {
          continue;
        }
        recordLayoutShift(shift.value, shift.startTime);
      }
    });
  if (instruments !== null) {
    instruments.clsRegistered = layoutShiftRegistered;
  }
  // Interaction entries below the default 104 ms threshold would otherwise be
  // invisible; INP is judged against 200 ms.
  observe("event", (entries) => {
    for (const entry of entries) recordInteraction(entry);
  }, 40);
}

/**
 * CLS is the largest session window, not the sum of every shift. The first
 * shift opens the window at its own timestamp (never at document time zero), so
 * a late first shift does not lose the rest of its five-second window. A window
 * ends after a one-second gap or five seconds in total, matching Core Web
 * Vitals, so a long session cannot accumulate an unbounded score.
 */
function recordLayoutShift(value: number, startTime: number): void {
  const current = instruments;
  if (current === null) return;
  if (current.clsWindowStart === null) {
    current.clsWindowStart = startTime;
  } else if (
    startTime - current.clsWindowLast > 1_000 ||
    startTime - current.clsWindowStart > 5_000
  ) {
    current.clsWindow = 0;
    current.clsWindowStart = startTime;
  }
  current.clsWindowLast = startTime;
  current.clsWindow += value;
  if (current.clsWindow > current.cls) current.cls = current.clsWindow;
}

/**
 * INP considers input interactions only: an `event` entry without an
 * `interactionId` is not a user interaction, and several entries can describe
 * the same interaction, so the longest duration per id is kept once.
 *
 * The whole-lifecycle denominator is the browser's `performance.interactionCount`
 * when exposed and the monotonic distinct-id count otherwise. Only the worst
 * interactions are retained, so a long page never forgets its slowest input.
 */
function recordInteraction(entry: PerformanceEntry): void {
  const current = instruments;
  if (current === null) return;
  const { interactionId, duration } = entry as PerformanceEntry & {
    interactionId?: number;
    duration?: number;
  };
  if (
    typeof interactionId !== "number" ||
    interactionId <= 0 ||
    typeof duration !== "number" ||
    !Number.isFinite(duration) ||
    duration < 0
  ) {
    return;
  }

  if (interactionId > current.lastInteractionId) {
    current.lastInteractionId = interactionId;
    current.observedInteractions += 1;
  }

  const worst = current.worstInteractions;
  const tracked = worst.find((item) => item.id === interactionId);
  if (tracked !== undefined) {
    if (duration <= tracked.duration) return;
    tracked.duration = duration;
  } else {
    const smallest = worst[worst.length - 1];
    if (worst.length < MAX_TRACKED_INTERACTIONS) {
      worst.push({ id: interactionId, duration });
    } else if (smallest !== undefined && duration > smallest.duration) {
      worst[worst.length - 1] = { id: interactionId, duration };
    } else {
      return;
    }
  }
  worst.sort((a, b) => b.duration - a.duration);
}

/** Whole-lifecycle interaction denominator for the INP estimate. */
function totalInteractions(current: Instruments): number {
  const native = (performance as Performance & { interactionCount?: unknown })
    .interactionCount;
  const estimated =
    typeof native === "number" &&
    Number.isFinite(native) &&
    native > 0 &&
    Math.floor(native) === native
      ? native
      : current.observedInteractions;
  return Math.max(estimated, current.observedInteractions, current.worstInteractions.length, 1);
}

/**
 * p98 of interaction latencies from the bounded worst list.
 *
 * Rank is counted from the smallest interaction (`ceil(total * 0.98)`); the
 * value is read from the descending worst list. Exactly 50 interactions
 * therefore select the second-largest, not the maximum. When the tracked list
 * is shorter than the p98 rank distance (very many interactions), the estimate
 * is clamped to the smallest tracked interaction: an upper bound, never a
 * fabricated value.
 */
function finalInp(): number | undefined {
  const current = instruments;
  if (current === null || current.worstInteractions.length === 0) {
    return undefined;
  }
  const total = totalInteractions(current);
  const rankFromSmallest = Math.max(1, Math.ceil(total * 0.98));
  const fromTop = Math.max(0, total - rankFromSmallest);
  const worst = current.worstInteractions;
  const chosen = worst[Math.min(fromTop, worst.length - 1)];
  return chosen?.duration;
}

/** Record the final lifecycle values and flush the queue. */
function finalizeLifecycle(): void {
  const current = instruments;
  if (current === null || current.finalized) return;
  // Deliver entries still pending in the native observer queue before reading
  // the final values; page-hide can precede the callback turn.
  drainPendingEntries();
  current.finalized = true;
  recordNavigationTimings();
  if (current.lcp > 0) recordVital("lcp", current.lcp);
  if (current.clsRegistered) recordVital("cls", current.cls);
  const inp = finalInp();
  if (inp !== undefined) recordVital("inp", inp);
  flush();
}

function installErrorCapture(): void {
  onError = (event: ErrorEvent) => {
    enqueue([projectClientError("uncaught", event.error, trustedAssets())]);
  };
  onRejection = (event: PromiseRejectionEvent) => {
    enqueue([
      projectClientError("unhandled_rejection", event.reason, trustedAssets()),
    ]);
  };
  window.addEventListener("error", onError);
  window.addEventListener("unhandledrejection", onRejection);
}

/**
 * Start collection once. Safe to call repeatedly; a withheld consent or a
 * previous shutdown keeps it inert.
 */
export function startTelemetry(): void {
  if (started || !isTelemetryAllowed()) return;
  started = true;
  queue = [];

  installWebVitals();
  installErrorCapture();
  flushTimer = window.setInterval(flush, FLUSH_INTERVAL_MS);
  // The manifest is fetched only while consent is active; its absence removes
  // stack frames and never blocks a report.
  void loadTelemetryManifest();

  onHidden = () => {
    finalizeLifecycle();
  };
  window.addEventListener("pagehide", onHidden);
  onVisibility = () => {
    if (document.visibilityState === "hidden") finalizeLifecycle();
  };
  document.addEventListener("visibilitychange", onVisibility);

  unsubscribeConsent = subscribeTelemetryConsent(() => {
    if (!isTelemetryAllowed()) stopTelemetry();
  });

  enqueue([{ type: "product_event", event: "app_opened" }]);
}

/** Tear down every listener and drop unsent data. */
export function stopTelemetry(): void {
  if (!started) return;
  started = false;
  queue = [];
  if (flushTimer !== undefined) window.clearInterval(flushTimer);
  flushTimer = undefined;
  unsubscribeConsent?.();
  unsubscribeConsent = undefined;
  if (onError) window.removeEventListener("error", onError);
  if (onRejection) window.removeEventListener("unhandledrejection", onRejection);
  if (onHidden) window.removeEventListener("pagehide", onHidden);
  if (onVisibility) document.removeEventListener("visibilitychange", onVisibility);
  onError = undefined;
  onRejection = undefined;
  onHidden = undefined;
  onVisibility = undefined;
  for (const request of reportRequests) request.abort();
  reportRequests.clear();
  for (const { observer } of instruments?.observers ?? []) observer.disconnect();
  instruments = null;
  cancelTelemetryManifest();
}

/** Test-only reset: stops collection and forgets module state. */
export function resetTelemetryForTests(): void {
  stopTelemetry();
  started = false;
  queue = [];
  instruments = null;
  cancelTelemetryManifest();
}
