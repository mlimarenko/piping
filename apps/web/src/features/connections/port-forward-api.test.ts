import { beforeEach, expect, it, vi } from "vitest";
import { listPortForwards, openPortForward } from "./port-forward-api";

const mocks = vi.hoisted(() => ({ POST: vi.fn(), invoke: vi.fn() }));
vi.mock("@/shared/api/client", () => ({
  apiClient: { POST: mocks.POST },
  unwrap: (result: { data: unknown }) => result.data,
}));
vi.mock("@/app/desktop/runtime", () => ({ invokeDesktopCommand: mocks.invoke }));

const forward = {
  id: "forward-1", sessionId: "session-1", localHost: "127.0.0.1", localPort: 34567,
  remoteHost: "127.0.0.1", remotePort: 5432, status: "active",
};

beforeEach(() => {
  mocks.POST.mockReset().mockResolvedValue({ data: {
    websocket_url: "/api/v1/ws/ssh/session-1/forward", token: "opaque-test-ticket", token_ttl_seconds: 120,
  } });
  mocks.invoke.mockReset().mockResolvedValue(forward);
});

it("hands a scoped same-origin websocket ticket to Desktop without persisting it", async () => {
  expect(await openPortForward("session-1", "127.0.0.1", 5432, 0)).toEqual(forward);
  expect(mocks.invoke).toHaveBeenCalledOnce();
  expect(mocks.invoke).toHaveBeenCalledWith("open_port_forward", {
    websocketUrl: window.location.origin.replace(/^http/, "ws") + "/api/v1/ws/ssh/session-1/forward",
    token: "opaque-test-ticket", sessionId: "session-1", remoteHost: "127.0.0.1", remotePort: 5432, localPort: 0,
  });
});

it.each([
  "wss://foreign.example.test/api/v1/ws/ssh/session-1/forward",
  "/api/v1/ws/ssh/other-session/forward",
  "/api/v1/ws/ssh/session-1/forward?token=unexpected",
  "/api/v1/ws/ssh/session-1/forward#fragment",
])("rejects an unexpected ticket endpoint before invoking Desktop: %s", async websocket_url => {
  mocks.POST.mockResolvedValue({ data: { websocket_url, token: "opaque-test-ticket" } });
  await expect(openPortForward("session-1", "127.0.0.1", 5432, 0)).rejects.toThrow("Invalid forwarding endpoint");
  expect(mocks.invoke).not.toHaveBeenCalled();
});

it("refuses to present a non-loopback native listener as a local-only tunnel", async () => {
  mocks.invoke.mockResolvedValue([{ ...forward, localHost: "0.0.0.0" }]);
  await expect(listPortForwards()).rejects.toThrow("Invalid port forward response");
});
