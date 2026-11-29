import { describe, expect, it } from "vitest";

import { buildSessionWsUrl, isSessionWsConnectable } from "../urls";

describe("buildSessionWsUrl", () => {
  it("prefixes a relative path with wss:// using the current host", () => {
    const url = buildSessionWsUrl("/api/v1/ws/ssh/abc");
    const parsed = new URL(url);
    expect(parsed.protocol).toMatch(/^wss?:$/);
    expect(parsed.host).toBe(window.location.host);
    expect(parsed.pathname).toBe("/api/v1/ws/ssh/abc");
    expect(parsed.searchParams.get("token")).toBeNull();
  });

  it("preserves an existing absolute ws(s) URL", () => {
    const url = buildSessionWsUrl("wss://edge.example/api/v1/ws/rdp/1");
    const parsed = new URL(url);
    expect(parsed.protocol).toBe("wss:");
    expect(parsed.host).toBe("edge.example");
    expect(parsed.pathname).toBe("/api/v1/ws/rdp/1");
  });

  it("preserves existing query params", () => {
    const url = buildSessionWsUrl("wss://edge.example/api/v1/ws/vnc/1?mode=binary");
    const parsed = new URL(url);
    expect(parsed.searchParams.get("mode")).toBe("binary");
    expect(parsed.searchParams.get("token")).toBeNull();
  });
});

describe("isSessionWsConnectable", () => {
  it("accepts a real absolute relay URL", () => {
    expect(isSessionWsConnectable("wss://app.piping.space/api/v1/ws/ssh/abc")).toBe(true);
  });

  it("accepts a relative relay path", () => {
    expect(isSessionWsConnectable("/api/v1/ws/ssh/abc")).toBe(true);
  });

  it("accepts the demo relay URL", () => {
    expect(isSessionWsConnectable("wss://demo.invalid/relay/ssh/linux-host")).toBe(true);
  });

  it("rejects a host-only URL (no relay path)", () => {
    expect(isSessionWsConnectable("wss://app.piping.space")).toBe(false);
    expect(isSessionWsConnectable("wss://app.piping.space/")).toBe(false);
  });

  it("rejects an empty URL", () => {
    expect(isSessionWsConnectable("")).toBe(false);
  });
});
