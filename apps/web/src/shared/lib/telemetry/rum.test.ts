import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  loadTelemetryPolicy,
  resetTelemetryConsentForTests,
  setTelemetryConsent,
} from "./consent";
import {
  flush,
  resetTelemetryForTests,
  startTelemetry,
  submitEvents,
} from "./rum";

/**
 * Web Vitals are observed for the whole document lifecycle and reported once at
 * finalisation. These tests pin the three corrections: a later LCP candidate
 * replaces an early one, CLS is a bounded session window rather than an
 * unbounded sum, and INP counts distinct interactions rather than the maximum
 * of every event entry.
 */

type Entry = Record<string, unknown>;

class FakeObserver {
  static byType = new Map<string, FakeObserver>();
  static supportedEntryTypes: readonly string[] = [
    "largest-contentful-paint",
    "layout-shift",
    "event",
  ];

  readonly disconnected = { value: false };
  private readonly callback: (list: { getEntries: () => Entry[] }) => void;
  private queued: Entry[] = [];

  constructor(callback: (list: { getEntries: () => Entry[] }) => void) {
    this.callback = callback;
  }

  observe({ type }: { type: string }): void {
    FakeObserver.byType.set(type, this);
  }

  disconnect(): void {
    this.disconnected.value = true;
  }

  emit(entries: Entry[]): void {
    this.callback({ getEntries: () => entries });
  }

  /** Native entries buffered but not dispatched before page-hide. */
  queue(entries: Entry[]): void {
    this.queued.push(...entries);
  }

  takeRecords(): Entry[] {
    const pending = this.queued;
    this.queued = [];
    return pending;
  }
}

const fetchMock = vi.fn<(input: RequestInfo | URL, init?: RequestInit) => Promise<Response>>(
  () => Promise.resolve(new Response(null, { status: 202 })),
);

function reportBodies(): Array<{ version: number; events: Entry[] }> {
  return fetchMock.mock.calls
    .filter(([input]) => input === "/api/v1/rum/report")
    .map(([, init]) => {
      const body = init?.body;
      if (typeof body !== "string") throw new Error("report body is not a string");
      return JSON.parse(body) as { version: number; events: Entry[] };
    });
}

function vitalEvents(): Entry[] {
  return reportBodies()
    .flatMap((body) => body.events)
    .filter((event) => event.type === "vital");
}

beforeEach(async () => {
  FakeObserver.byType.clear();
  FakeObserver.supportedEntryTypes = [
    "largest-contentful-paint",
    "layout-shift",
    "event",
  ];
  window.localStorage.clear();
  resetTelemetryForTests();
  resetTelemetryConsentForTests();
  vi.unstubAllGlobals();
  fetchMock.mockReset();
  vi.stubGlobal("fetch", fetchMock);
  vi.stubGlobal("PerformanceObserver", FakeObserver);
  fetchMock.mockResolvedValueOnce(
    Response.json({ enabled: true, default_enabled: false }),
  );
  await loadTelemetryPolicy();
  fetchMock.mockClear();
  fetchMock.mockResolvedValue(new Response(null, { status: 202 }));
  setTelemetryConsent("granted");
});

afterEach(() => {
  resetTelemetryForTests();
  vi.unstubAllGlobals();
});

describe("vitals lifecycle", () => {
  it("reports final values once, including observations after the first seconds", () => {
    startTelemetry();

    const lcp = FakeObserver.byType.get("largest-contentful-paint");
    const layoutShift = FakeObserver.byType.get("layout-shift");
    const event = FakeObserver.byType.get("event");
    expect(lcp && layoutShift && event).toBeTruthy();

    lcp?.emit([{ startTime: 1_200 }]);
    layoutShift?.emit([
      { startTime: 100, value: 0.1, hadRecentInput: false },
      { startTime: 900, value: 0.1, hadRecentInput: false },
    ]);
    event?.emit([
      { interactionId: 1, duration: 50 },
      { interactionId: 1, duration: 80 },
      { interactionId: 2, duration: 60 },
      // A long non-interaction event must not become INP.
      { duration: 5_000 },
    ]);

    // A periodic flush sends only already-queued events, never a snapshot.
    flush();
    expect(vitalEvents()).toEqual([]);

    // Late lifecycle entries still count: a bigger LCP candidate and a new CLS
    // session window (more than one second after the previous shift).
    lcp?.emit([{ startTime: 2_600 }]);
    layoutShift?.emit([{ startTime: 3_000, value: 0.3, hadRecentInput: false }]);

    window.dispatchEvent(new Event("pagehide"));

    expect(vitalEvents()).toEqual([
      { type: "vital", metric: "lcp", value: 2_600 },
      { type: "vital", metric: "cls", value: 0.3 },
      { type: "vital", metric: "inp", value: 80 },
    ]);

    // A second finalisation of the same document must not add histogram samples.
    window.dispatchEvent(new Event("pagehide"));
    flush();
    expect(vitalEvents()).toHaveLength(3);
  });

  it("records a measured zero when a supported layout-shift observer saw no shifts", () => {
    startTelemetry();
    window.dispatchEvent(new Event("pagehide"));

    expect(vitalEvents()).toContainEqual({ type: "vital", metric: "cls", value: 0 });
  });

  it("omits CLS when the engine silently ignores an unsupported layout-shift type", () => {
    FakeObserver.supportedEntryTypes = ["largest-contentful-paint", "event"];

    startTelemetry();
    expect(FakeObserver.byType.has("layout-shift")).toBe(false);
    FakeObserver.byType.get("largest-contentful-paint")?.emit([{ startTime: 900 }]);

    window.dispatchEvent(new Event("pagehide"));

    expect(vitalEvents()).toContainEqual({ type: "vital", metric: "lcp", value: 900 });
    expect(vitalEvents().some((event) => event.metric === "cls")).toBe(false);
  });

  it("omits CLS when support metadata is unavailable but keeps supported observations", () => {
    delete (FakeObserver as { supportedEntryTypes?: readonly string[] })
      .supportedEntryTypes;

    startTelemetry();
    expect(FakeObserver.byType.has("layout-shift")).toBe(false);
    expect(FakeObserver.byType.has("largest-contentful-paint")).toBe(true);

    window.dispatchEvent(new Event("pagehide"));

    expect(vitalEvents().some((event) => event.metric === "cls")).toBe(false);
  });

  it("posts with omitted credentials and never through a beacon", () => {
    const beacon = vi.fn();
    Object.defineProperty(navigator, "sendBeacon", {
      configurable: true,
      value: beacon,
    });
    try {
      startTelemetry();
      window.dispatchEvent(new Event("pagehide"));

      const report = fetchMock.mock.calls.find(([input]) => input === "/api/v1/rum/report");
      expect(report?.[1]).toMatchObject({
        method: "POST",
        credentials: "omit",
        keepalive: true,
        referrerPolicy: "no-referrer",
      });
      expect(beacon).not.toHaveBeenCalled();
    } finally {
      Object.defineProperty(navigator, "sendBeacon", {
        configurable: true,
        value: undefined,
      });
    }
  });
});

describe("vitals boundaries", () => {
  function interactionEntries(
    pairs: ReadonlyArray<readonly [number, number]>,
  ): Entry[] {
    return pairs.map(([interactionId, duration]) => ({ interactionId, duration }));
  }

  it("drains entries queued in the native observer before finalising", () => {
    startTelemetry();
    FakeObserver.byType.get("largest-contentful-paint")?.queue([{ startTime: 2_400 }]);
    FakeObserver.byType.get("layout-shift")?.queue([
      { startTime: 200, value: 0.25, hadRecentInput: false },
    ]);
    FakeObserver.byType.get("event")?.queue(interactionEntries([[7, 320]]));

    window.dispatchEvent(new Event("pagehide"));

    expect(vitalEvents()).toEqual([
      { type: "vital", metric: "lcp", value: 2_400 },
      { type: "vital", metric: "cls", value: 0.25 },
      { type: "vital", metric: "inp", value: 320 },
    ]);
  });

  it("drops the maximum at exactly 50 interactions", () => {
    startTelemetry();
    const pairs: Array<[number, number]> = Array.from(
      { length: 50 },
      (_, index) => [index + 1, index === 49 ? 5_000 : index === 48 ? 4_000 : 10],
    );
    FakeObserver.byType.get("event")?.emit(interactionEntries(pairs));

    window.dispatchEvent(new Event("pagehide"));

    expect(vitalEvents()).toContainEqual({ type: "vital", metric: "inp", value: 4_000 });
  });

  it("keeps an early slow interaction after more than 200 interactions", () => {
    startTelemetry();
    const slow: Array<[number, number]> = Array.from(
      { length: 10 },
      (_, index) => [index + 1, 5_000 - index * 100],
    );
    const fast: Array<[number, number]> = Array.from(
      { length: 240 },
      (_, index) => [index + 11, 10],
    );
    FakeObserver.byType.get("event")?.emit(interactionEntries([...slow, ...fast]));

    window.dispatchEvent(new Event("pagehide"));

    // 250 interactions: p98 is the 245th smallest, i.e. the 6th largest.
    expect(vitalEvents()).toContainEqual({ type: "vital", metric: "inp", value: 4_500 });
  });

  it("uses performance.interactionCount as the whole-lifecycle denominator", () => {
    Object.defineProperty(performance, "interactionCount", {
      configurable: true,
      value: 100,
    });
    try {
      startTelemetry();
      FakeObserver.byType.get("event")?.emit(
        interactionEntries([
          [1, 5_000],
          [2, 4_000],
          [3, 3_000],
          [4, 10],
        ]),
      );

      window.dispatchEvent(new Event("pagehide"));

      // total 100 -> p98 rank 98 -> third largest of the tracked sample.
      expect(vitalEvents()).toContainEqual({ type: "vital", metric: "inp", value: 3_000 });
    } finally {
      delete (performance as Performance & { interactionCount?: number }).interactionCount;
    }
  });

  it("starts the first CLS window at the first shift, not at time zero", () => {
    startTelemetry();
    FakeObserver.byType.get("layout-shift")?.emit([
      { startTime: 4_900, value: 0.1, hadRecentInput: false },
      { startTime: 5_500, value: 0.2, hadRecentInput: false },
    ]);

    window.dispatchEvent(new Event("pagehide"));

    const cls = vitalEvents().find((event) => event.metric === "cls")?.value;
    expect(cls).toBeCloseTo(0.3, 10);
  });
});

describe("report envelope", () => {
  it("names the report with the canonical build release", () => {
    vi.stubGlobal("__APP_VERSION__", "1.2.3");
    startTelemetry();
    flush();

    expect(reportBodies()[0]).toMatchObject({ version: 1, release: "1.2.3" });
  });

  it("omits a non-canonical release instead of risking a rejected report", () => {
    vi.stubGlobal("__APP_VERSION__", "dev-build");
    startTelemetry();
    flush();

    const body = reportBodies()[0];
    expect(body).toBeDefined();
    expect(body).not.toHaveProperty("release");
  });
});

describe("revocation", () => {  it("aborts an in-flight report, clears the queue and disconnects observers", () => {
    let reportSignal: AbortSignal | undefined;
    fetchMock.mockImplementation((input, init) => {
      if (input === "/api/v1/rum/config") {
        return Promise.resolve(Response.json({ enabled: true, default_enabled: false }));
      }
      reportSignal = init?.signal ?? undefined;
      return new Promise<Response>(() => {
        // Never settles: the request stays in flight until revoked.
      });
    });
    startTelemetry();
    submitEvents([{ type: "product_event", event: "playbook_job_created" }]);
    flush();
    expect(reportSignal?.aborted).toBe(false);

    setTelemetryConsent("denied");

    expect(reportSignal?.aborted).toBe(true);
    for (const observer of FakeObserver.byType.values()) {
      expect(observer.disconnected.value).toBe(true);
    }
    expect(submitEvents([{ type: "product_event", event: "app_opened" }])).toBe(false);
    flush();
    expect(reportBodies()).toHaveLength(1);
  });
});
