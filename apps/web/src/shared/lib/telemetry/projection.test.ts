import { afterEach, describe, expect, it, vi } from "vitest";

import { projectApiFailure, projectClientError, routeSegment } from "./events";
import { loadRouteModule, routeModuleFailure } from "../routeLazy";
import { canonicalRelease } from "./release";

/**
 * The manifest is the trust boundary for stack frames: a frame is reported only
 * when its file is one of this build's chunks. These tests pin the refusal
 * paths — stale release, malformed entry, oversized body, foreign URL — because
 * every one of them must degrade to "no frames", never to a raw stack.
 */

const ASSET = "/assets/index-abc123.js";
const HASH = "a".repeat(64);

function manifest(release: string, assets: unknown = [{ path: ASSET, sha256: HASH }]): unknown {
  return { release, assets };
}

let manifestFetch: ReturnType<typeof vi.fn> | null = null;

async function loadManifestModule(response: Response | (() => Response)) {
  vi.resetModules();
  const fetch = vi.fn(() =>
    Promise.resolve(typeof response === "function" ? response() : response),
  );
  manifestFetch = fetch;
  vi.stubGlobal("fetch", fetch);
  return import("./manifest");
}

async function loaded(release = "1.2.3") {
  vi.stubGlobal("__APP_VERSION__", release);
  const module = await loadManifestModule(Response.json(manifest(release)));
  await module.loadTelemetryManifest();
  return module;
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("telemetry manifest", () => {
  it("accepts the current release and keeps only frames of built assets", async () => {
    const module = await loaded();
    const assets = module.trustedAssets();
    expect(assets).not.toBeNull();

    const stack = [
      "Error: SECRET_MARKER failed for host-1 via https://app.example/connections/1?token=abc",
      "    at login (http://localhost:3000/assets/index-abc123.js:10:20)",
      "    at https://evil.example/assets/index-abc123.js:11:2",
      "    at https://user:pass@localhost:3000/assets/index-abc123.js:12:2",
      "    at fn (http://localhost:3000/assets/index-abc123.js:13:4?token=abc)",
      "    at fn (http://localhost:3000/assets/other-999.js:14:6)",
      "    at Object.<anonymous> (/assets/index-abc123.js:15:7)",
    ].join("\n");

    expect(module.trustedStack(stack, assets)).toBe(
      "/assets/index-abc123.js:10:20\n/assets/index-abc123.js:15:7",
    );
    const projected = module.trustedStack(stack, assets) ?? "";
    expect(projected).not.toContain("SECRET_MARKER");
    expect(projected).not.toContain("login");
    expect(projected).not.toContain("token");
    expect(projected).not.toContain("evil.example");
    expect(projected).not.toContain("localhost");
  });

  it("refuses a manifest produced by a different release", async () => {
    vi.stubGlobal("__APP_VERSION__", "1.2.3");
    const module = await loadManifestModule(Response.json(manifest("9.9.9")));
    await module.loadTelemetryManifest();

    expect(module.trustedAssets()).toBeNull();
    expect(
      module.trustedStack(`    at fn (${ASSET}:1:2)`, module.trustedAssets()),
    ).toBeUndefined();
  });

  it("refuses an unknown build release even when the manifest agrees", async () => {
    vi.stubGlobal("__APP_VERSION__", "");
    const module = await loadManifestModule(Response.json(manifest("")));
    await module.loadTelemetryManifest();

    expect(module.trustedAssets()).toBeNull();
  });

  it.each([
    ["a non-chunk path", [{ path: "/index.html", sha256: HASH }]],
    ["an invalid hash", [{ path: ASSET, sha256: "not-a-hash" }]],
    ["an extra field that is not an asset", [null]],
    ["a missing asset list", []],
  ])("refuses a malformed manifest: %s", async (_label, assets) => {
    vi.stubGlobal("__APP_VERSION__", "1.2.3");
    const fresh = await loadManifestModule(
      Response.json({ release: "1.2.3", assets }),
    );
    await fresh.loadTelemetryManifest();
    expect(fresh.trustedAssets()).toBeNull();
  });

  it("loads the manifest same-origin without credentials", async () => {
    await loaded();
    expect(manifestFetch?.mock.calls[0]?.[0]).toBe("/telemetry-manifest.json");
    expect(manifestFetch?.mock.calls[0]?.[1]).toMatchObject({
      credentials: "omit",
      cache: "no-store",
      referrerPolicy: "no-referrer",
    });
  });

  it("refuses an oversized manifest body instead of truncating it", async () => {
    vi.stubGlobal("__APP_VERSION__", "1.2.3");
    const oversized = `{"release":"1.2.3","assets":[],"padding":"${"a".repeat(300_000)}"}`;
    const module = await loadManifestModule(() => new Response(oversized));
    await module.loadTelemetryManifest();
    expect(module.trustedAssets()).toBeNull();
  });

  it("degrades a failed manifest request to no frames without blocking reporting", async () => {
    vi.stubGlobal("__APP_VERSION__", "1.2.3");
    const module = await loadManifestModule(() => new Response(null, { status: 404 }));
    await module.loadTelemetryManifest();

    expect(module.trustedAssets()).toBeNull();
    expect(module.trustedStack(`    at fn (${ASSET}:1:2)`, null)).toBeUndefined();
  });
});

describe("release claim", () => {
  it.each(["1.0.0", "1.0.129", "2.10.123", "1.0.0-rc.7", "1.0.0-rc.0", "1.0.0-rc.99999999999999999999999"])(
    "accepts the relay's canonical release grammar: %s",
    (value) => {
      vi.stubGlobal("__APP_VERSION__", value);
      expect(canonicalRelease()).toBe(value);
    },
  );

  it.each(["", "v1.0.0", "1.0", "1.0.0.0", "01.0.0", "1.0.0-beta.1", "1.0.0+build", " dev ", "18446744073709551616.0.0"])(
    "omits a release outside the relay grammar: %j",
    (value) => {
      vi.stubGlobal("__APP_VERSION__", value);
      expect(canonicalRelease()).toBeUndefined();
    },
  );

  it("omits an oversized release instead of truncating it", () => {
    vi.stubGlobal("__APP_VERSION__", `1.0.0-rc.${"1".repeat(80)}`);
    expect(canonicalRelease()).toBeUndefined();
  });
});

describe("client projection", () => {
  it("drops the thrown message, function name and URL when no manifest is trusted", () => {
    window.history.replaceState({}, "", "/inventory/device-42?token=abc");
    const error = new Error("SECRET_MARKER https://app.example/inventory/device-42?token=abc");
    const event = projectClientError("react", error, null);

    expect(event).toEqual({ type: "js_error", source: "react", route: "inventory" });
    expect(JSON.stringify(event)).not.toContain("SECRET_MARKER");
    expect(JSON.stringify(event)).not.toContain("token");
    window.history.replaceState({}, "", "/");
  });

  it("keeps only one allowed route segment", () => {
    expect(routeSegment("/connections/host-1?token=secret")).toBe("connections");
    expect(routeSegment("/api/v1/playbooks/runs/123")).toBe("playbooks");
    expect(routeSegment("/")).toBe("other");
    expect(routeSegment("")).toBe("other");
    expect(routeSegment("/tenant-550e8400e29b41d4/inventory")).toBe("other");
    expect(routeSegment("https://evil.example/connections")).toBe("other");
  });

  it("attributes the administration and audit-log routes", () => {
    expect(routeSegment("/administration/settings?category=data")).toBe("administration");
    expect(routeSegment("/administration/backup")).toBe("administration");
    expect(routeSegment("/audit-logs?search=listener&token=secret")).toBe("audit-logs");
  });

  it("maps only the exact /user/settings subtree to user-settings", () => {
    expect(routeSegment("/user/settings")).toBe("user-settings");
    expect(routeSegment("/user/settings/credentials/42/edit?token=secret")).toBe(
      "user-settings",
    );
    // No arbitrary `user` segment becomes a report value.
    expect(routeSegment("/user/profile")).toBe("other");
    expect(routeSegment("/user/settingsfoo")).toBe("other");
    expect(routeSegment("/users/settings")).toBe("other");
    expect(routeSegment("/user")).toBe("other");
  });

  it("reports server failures and the network class only", () => {
    expect(projectApiFailure("/api/v1/inventory/sites?page=2", 503)).toEqual({
      type: "api_failure",
      route: "inventory",
      status: 503,
    });
    expect(projectApiFailure("/api/v1/inventory/sites", 0)).toEqual({
      type: "api_failure",
      route: "inventory",
      status: 0,
    });
    expect(projectApiFailure("/api/v1/inventory/sites", 404)).toBeNull();
    expect(projectApiFailure("/api/v1/inventory/sites", 200)).toBeNull();
  });
});

describe("error attribution", () => {
  afterEach(() => {
    window.history.replaceState({}, "", "/");
  });

  it("tags the failing boundary while keeping the allow-listed route", () => {
    window.history.replaceState({}, "", "/inventory/device-42?token=abc");
    const event = projectClientError("react", new Error("boom"), null, {
      boundary: "page",
    });

    expect(event).toEqual({
      type: "js_error",
      source: "react",
      route: "inventory",
      boundary: "page",
    });
    expect(JSON.stringify(event)).not.toContain("token");
  });

  it("carries no fault for an ordinary exception", () => {
    window.history.replaceState({}, "", "/");
    const event = projectClientError("react", new Error("boom"), null, {
      boundary: "app",
    });

    expect(event).not.toHaveProperty("fault");
  });

  it("records a boundary error even if reading the thrown stack fails", () => {
    window.history.replaceState({}, "", "/inventory/resources");
    const error = new Proxy({}, { get: () => { throw new Error("private fixture value"); } });
    expect(projectClientError("react", error, null, { boundary: "page" })).toEqual({
      type: "js_error", source: "react", route: "inventory", boundary: "page",
    });
  });

  it("marks a rejected route chunk as module_load, not a render failure", async () => {
    window.history.replaceState({}, "", "/user/settings?section=tokens");
    const failure: unknown = await loadRouteModule(() =>
      Promise.reject(
        new TypeError(
          "Failed to fetch dynamically imported module https://cdn.example/assets/user-settings-abc.js?token=secret",
        ),
      ),
    ).catch((error: unknown) => error);

    expect(routeModuleFailure(failure)).toBeDefined();

    const event = projectClientError("react", failure, null, { boundary: "page" });
    expect(event).toEqual({
      type: "js_error",
      source: "react",
      route: "user-settings",
      boundary: "page",
      fault: "module_load",
    });
    const serialised = JSON.stringify(event);
    expect(serialised).not.toContain("Failed to fetch");
    expect(serialised).not.toContain("cdn.example");
    expect(serialised).not.toContain("token");
  });

  it("keeps the owning surface route when a retained workspace fails off-route", () => {
    window.history.replaceState({}, "", "/playbooks/runs?token=abc");
    const event = projectClientError("react", new Error("workspace boom"), null, {
      boundary: "workspace",
      route: "connections",
    });

    expect(event).toEqual({
      type: "js_error",
      source: "react",
      route: "connections",
      boundary: "workspace",
    });
  });

  it("collapses an unrecognised owner route to other instead of the current route", () => {
    window.history.replaceState({}, "", "/playbooks/runs");
    const event = projectClientError("react", new Error("boom"), null, {
      route: "/tenant-550e8400e29b41d4/inventory",
    });

    expect(event).toMatchObject({ route: "other" });
  });
});
