import { beforeEach, describe, expect, it } from "vitest";
import { readConnectionWindowDevice, setConnectionWindowUser, writeConnectionWindowDevice } from "./local-cache";
import { DEFAULT_CONNECTION_WINDOW_DEVICE, normalizeConnectionWindowDevice } from "./registry";
import { QueryClient } from "@tanstack/react-query";
import { resetSessionCache } from "@/features/auth/resetSessionCache";

describe("device-local connection window preferences", () => {
  beforeEach(() => window.localStorage.clear());
  const read = (user: string) => readConnectionWindowDevice(user, DEFAULT_CONNECTION_WINDOW_DEVICE, normalizeConnectionWindowDevice);
  it("isolates users and clears the previous user on switch and logout", () => {
    setConnectionWindowUser("alice");
    writeConnectionWindowDevice("alice", { ...DEFAULT_CONNECTION_WINDOW_DEVICE, layout: { rows: 2, columns: 3 }, x: 42 }, normalizeConnectionWindowDevice);
    expect(read("alice").layout).toEqual({ rows: 2, columns: 3 });
    expect(read("bob")).toEqual(DEFAULT_CONNECTION_WINDOW_DEVICE);
    setConnectionWindowUser("bob");
    expect(read("alice")).toEqual(DEFAULT_CONNECTION_WINDOW_DEVICE);
    writeConnectionWindowDevice("bob", { ...DEFAULT_CONNECTION_WINDOW_DEVICE, x: 7 }, normalizeConnectionWindowDevice);
    setConnectionWindowUser(null);
    expect(read("bob")).toEqual(DEFAULT_CONNECTION_WINDOW_DEVICE);
  });
  it("normalizes untrusted positions and layouts", () => {
    expect(normalizeConnectionWindowDevice({ layout: { rows: 100, columns: 100 }, x: Infinity, y: -32769, monitorId: "x".repeat(257) }))
      .toEqual(DEFAULT_CONNECTION_WINDOW_DEVICE);
  });
  it("clears the authenticated user's device preference during auth cache reset", () => {
    const client = new QueryClient();
    client.setQueryData(["auth", "me"], { id: "alice" });
    writeConnectionWindowDevice("alice", { ...DEFAULT_CONNECTION_WINDOW_DEVICE, x: 50 }, normalizeConnectionWindowDevice);
    resetSessionCache(client);
    expect(read("alice")).toEqual(DEFAULT_CONNECTION_WINDOW_DEVICE);
  });
});
