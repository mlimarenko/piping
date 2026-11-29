import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  isTelemetryAllowed,
  loadTelemetryPolicy,
  resetTelemetryConsentForTests,
  setTelemetryConsent,
  telemetryConsent,
} from "./consent";
import { resetTelemetryForTests, flush } from "./rum";
import { captureClientError, initTelemetry, startTelemetryIfAllowed, trackApiFailure, trackProductEvent } from "./index";
import { loadRouteModule } from "../routeLazy";
import TelemetryConsentBanner from "@/app/layout/TelemetryConsentBanner";
import TelemetryConsentSetting from "@/features/user-settings/TelemetryConsentSetting";

const fetchMock = vi.fn<(input: RequestInfo | URL, init?: RequestInit) => Promise<Response>>(
  () => Promise.resolve(new Response(null, { status: 202 })),
);

function policyResponse(enabled: boolean, defaultEnabled: boolean): Response {
  return Response.json({ enabled, default_enabled: defaultEnabled });
}

/** Bodies of every report POST, in call order. */
function reportBodies(): Array<{ version: number; release?: string; events: Array<Record<string, unknown>> }> {
  return fetchMock.mock.calls
    .filter(([input]) => input === "/api/v1/rum/report")
    .map(([, init]) => {
      if (typeof init?.body !== "string") throw new Error("report body is not a string");
      return JSON.parse(init.body) as { version: number; events: Array<Record<string, unknown>> };
    });
}

function reportedEvents(): Array<Record<string, unknown>> {
  return reportBodies().flatMap((body) => body.events);
}

beforeEach(async () => {
  window.localStorage.clear();
  window.history.replaceState({}, "", "/");
  resetTelemetryForTests();
  resetTelemetryConsentForTests();
  vi.unstubAllGlobals();
  fetchMock.mockReset();
  vi.stubGlobal("fetch", fetchMock);
  fetchMock.mockResolvedValueOnce(policyResponse(true, false));
  await loadTelemetryPolicy();
  fetchMock.mockClear();
  fetchMock.mockResolvedValue(new Response(null, { status: 202 }));
});

afterEach(() => {
  resetTelemetryForTests();
  vi.unstubAllGlobals();
});

describe("telemetry consent", () => {
  it("starts unset and stays inert without consent", () => {
    expect(telemetryConsent()).toBe("unset");
    expect(isTelemetryAllowed()).toBe(false);

    startTelemetryIfAllowed();
    trackProductEvent("app_opened");
    trackApiFailure("/api/v1/connections/sessions?token=secret", 503);
    flush();

    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("sends nothing after an explicit denial", () => {
    setTelemetryConsent("denied");
    startTelemetryIfAllowed();
    trackProductEvent("playbook_job_created");
    flush();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("sends only the bounded vocabulary after consent", async () => {
    setTelemetryConsent("granted");
    startTelemetryIfAllowed();
    trackProductEvent("connection_session_created");
    trackApiFailure("/api/v1/connections/sessions?token=secret", 503);
    trackApiFailure("/api/v1/connections", 404);
    await waitFor(() => {
      flush();
      expect(reportBodies()).not.toHaveLength(0);
    });

    const bodies = reportBodies();
    expect(bodies.every((body) => body.version === 1)).toBe(true);
    expect(bodies.flatMap((body) => body.events)).toEqual([
      { type: "product_event", event: "app_opened" },
      { type: "product_event", event: "connection_session_created" },
      { type: "api_failure", route: "connections", status: 503 },
    ]);
    expect(JSON.stringify(bodies)).not.toContain("secret");
    expect(JSON.stringify(bodies)).not.toContain("/api/v1/connections");
  });

  it("clears unsent data when consent is withdrawn", async () => {
    setTelemetryConsent("granted");
    startTelemetryIfAllowed();
    await waitFor(() => {
      flush();
      expect(reportBodies()).not.toHaveLength(0);
    });
    trackProductEvent("playbook_job_created");
    setTelemetryConsent("denied");
    flush();
    expect(reportedEvents()).not.toContainEqual({
      type: "product_event",
      event: "playbook_job_created",
    });
  });

  it("stops collection when another tab revokes the stored choice", async () => {
    setTelemetryConsent("granted");
    startTelemetryIfAllowed();
    await waitFor(() => {
      flush();
      expect(reportBodies()).not.toHaveLength(0);
    });

    act(() => {
      window.localStorage.setItem("piping.telemetry.consent", "denied");
      window.dispatchEvent(
        new StorageEvent("storage", {
          key: "piping.telemetry.consent",
          newValue: "denied",
        }),
      );
    });
    expect(telemetryConsent()).toBe("denied");
    expect(isTelemetryAllowed()).toBe(false);

    trackProductEvent("playbook_job_created");
    flush();
    expect(reportedEvents()).not.toContainEqual({
      type: "product_event",
      event: "playbook_job_created",
    });
  });
});

describe("client projection", () => {
  it("never sends a thrown message, URL or error context", async () => {
    window.history.pushState({}, "", "/connections/host-1?token=secret");
    setTelemetryConsent("granted");
    captureClientError(
      "react",
      new Error("SECRET_MARKER failed at https://app.example/connections/42?token=abc"),
    );
    startTelemetryIfAllowed();
    await waitFor(() => {
      flush();
      expect(reportBodies()).not.toHaveLength(0);
    });

    const events = reportedEvents();
    expect(events).toContainEqual({
      type: "js_error",
      source: "react",
      route: "connections",
    });
    const serialised = JSON.stringify(reportBodies());
    expect(serialised).not.toContain("SECRET_MARKER");
    expect(serialised).not.toContain("token");
    expect(serialised).not.toContain("host-1");
    expect(serialised).not.toContain("app.example");
  });

  it("counts a network rejection as the zero-status API class", async () => {
    setTelemetryConsent("granted");
    trackApiFailure("/api/v1/inventory/sites?page=2", 0);
    startTelemetryIfAllowed();
    await waitFor(() => {
      flush();
      expect(reportedEvents()).toContainEqual({
        type: "api_failure",
        route: "inventory",
        status: 0,
      });
    });
  });

  it("sends no boundary or fault attribution without consent", () => {
    window.history.replaceState({}, "", "/playbooks/runs?token=secret");
    captureClientError("react", new Error("boom"), { boundary: "page" });
    startTelemetryIfAllowed();
    flush();

    expect(reportBodies()).toHaveLength(0);
  });

  it("reports the workspace boundary and its owning route while off-route", async () => {
    window.history.replaceState({}, "", "/playbooks/runs?token=secret");
    setTelemetryConsent("granted");
    captureClientError(
      "react",
      new Error("SECRET_MARKER background workspace failure"),
      { boundary: "workspace", route: "connections" },
    );
    startTelemetryIfAllowed();
    await waitFor(() => {
      flush();
      expect(reportBodies()).not.toHaveLength(0);
    });

    expect(reportedEvents()).toContainEqual({
      type: "js_error",
      source: "react",
      route: "connections",
      boundary: "workspace",
    });
    const serialised = JSON.stringify(reportBodies());
    expect(serialised).not.toContain("SECRET_MARKER");
    expect(serialised).not.toContain("playbooks/runs");
  });

  it("reports a failed route chunk as a module_load fault", async () => {
    window.history.replaceState({}, "", "/observability?token=secret");
    setTelemetryConsent("granted");
    const failure: unknown = await loadRouteModule(() =>
      Promise.reject(new Error("chunk SECRET_MARKER failed to evaluate")),
    ).catch((error: unknown) => error);
    captureClientError("react", failure, { boundary: "page" });
    startTelemetryIfAllowed();
    await waitFor(() => {
      flush();
      expect(reportedEvents()).toContainEqual({
        type: "js_error",
        source: "react",
        route: "observability",
        boundary: "page",
        fault: "module_load",
      });
    });

    expect(JSON.stringify(reportBodies())).not.toContain("SECRET_MARKER");
  });
});

describe("consent banner", () => {
  it("shows a first-run choice and records a denial", () => {
    render(<TelemetryConsentBanner />);
    expect(screen.getByRole("region", { name: /usage data/i })).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /not now/i }));
    expect(telemetryConsent()).toBe("denied");
    expect(screen.queryByRole("region", { name: /usage data/i })).not.toBeInTheDocument();
  });

  it("records an allowance", async () => {
    render(<TelemetryConsentBanner />);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: /^allow$/i }));
      await Promise.resolve();
    });
    expect(telemetryConsent()).toBe("granted");
    expect(screen.queryByRole("region", { name: /usage data/i })).not.toBeInTheDocument();
  });
});

describe("deployment policy", () => {
  it("requests the policy without credentials or a referrer", async () => {
    resetTelemetryConsentForTests();
    fetchMock.mockClear();
    fetchMock.mockResolvedValueOnce(policyResponse(true, false));
    await loadTelemetryPolicy();

    const call = fetchMock.mock.calls.find(([url]) => url === "/api/v1/rum/config");
    expect(call?.[1]).toMatchObject({
      credentials: "omit",
      cache: "no-store",
      referrerPolicy: "no-referrer",
    });
  });

  it("starts default-on users without writing a choice and hides the banner", async () => {
    resetTelemetryConsentForTests();
    fetchMock.mockResolvedValueOnce(policyResponse(true, true));
    render(<><TelemetryConsentBanner /><TelemetryConsentSetting /></>);
    expect(screen.queryByRole("region", { name: /usage data/i })).not.toBeInTheDocument();
    await act(async () => { initTelemetry(); await loadTelemetryPolicy(); });
    expect(screen.queryByRole("region", { name: /usage data/i })).not.toBeInTheDocument();
    expect(telemetryConsent()).toBe("unset");
    expect(window.localStorage.getItem("piping.telemetry.consent")).toBeNull();
    expect(screen.getByText("Allowed")).toBeInTheDocument();
    await waitFor(() => {
      flush();
      expect(reportBodies()).not.toHaveLength(0);
    });
    expect(fetchMock.mock.calls.filter(([url]) => url === "/api/v1/rum/config")).toHaveLength(1);
  });

  it("keeps a saved denial despite a default-on policy", async () => {
    window.localStorage.setItem("piping.telemetry.consent", "denied");
    resetTelemetryConsentForTests();
    fetchMock.mockResolvedValueOnce(policyResponse(true, true));
    await act(async () => { initTelemetry(); await loadTelemetryPolicy(); });
    render(<TelemetryConsentBanner />);
    expect(telemetryConsent()).toBe("denied");
    expect(isTelemetryAllowed()).toBe(false);
    expect(screen.queryByRole("region", { name: /usage data/i })).not.toBeInTheDocument();
    expect(reportBodies()).toHaveLength(0);
  });

  it("overrides a stored grant when deployment disables telemetry", async () => {
    window.localStorage.setItem("piping.telemetry.consent", "granted");
    resetTelemetryConsentForTests();
    fetchMock.mockResolvedValueOnce(policyResponse(false, true));
    await act(async () => { initTelemetry(); await loadTelemetryPolicy(); });
    render(<><TelemetryConsentBanner /><TelemetryConsentSetting /></>);
    expect(telemetryConsent()).toBe("granted");
    expect(isTelemetryAllowed()).toBe(false);
    expect(screen.queryByRole("region", { name: /usage data/i })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /allow/i })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: /turn off/i }));
    expect(telemetryConsent()).toBe("denied");
    expect(screen.getByRole("button", { name: /turn off/i })).toBeDisabled();
    expect(reportBodies()).toHaveLength(0);
  });

  it.each([
    ["network failure", () => Promise.reject(new Error("offline"))],
    ["invalid response", () => Promise.resolve(Response.json({ enabled: true }))],
    ["server error", () => Promise.resolve(new Response(null, { status: 503 }))],
  ])("keeps collection off on %s", async (_label, response) => {
    window.localStorage.setItem("piping.telemetry.consent", "granted");
    resetTelemetryConsentForTests();
    fetchMock.mockImplementationOnce(response);
    await act(async () => { initTelemetry(); await loadTelemetryPolicy(); });
    expect(isTelemetryAllowed()).toBe(false);
    expect(reportBodies()).toHaveLength(0);
  });

  it("lets default-on users opt out and discards pending reports", async () => {
    resetTelemetryConsentForTests();
    fetchMock.mockResolvedValueOnce(policyResponse(true, true));
    await act(async () => { initTelemetry(); await loadTelemetryPolicy(); });
    render(<TelemetryConsentSetting />);
    await waitFor(() => {
      flush();
      expect(reportBodies()).not.toHaveLength(0);
    });
    trackProductEvent("playbook_job_created");
    fireEvent.click(screen.getByRole("button", { name: /turn off/i }));
    flush();
    expect(telemetryConsent()).toBe("denied");
    expect(reportedEvents()).not.toContainEqual({
      type: "product_event",
      event: "playbook_job_created",
    });
    fireEvent.click(screen.getByRole("button", { name: /allow usage data/i }));
    await waitFor(() => {
      flush();
      expect(reportBodies()).toHaveLength(2);
    });
    expect(reportBodies()[1]?.events).not.toContainEqual({
      type: "product_event",
      event: "playbook_job_created",
    });
  });
});
