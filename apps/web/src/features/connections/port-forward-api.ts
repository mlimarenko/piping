import { apiClient, unwrap } from "@/shared/api/client";
import { invokeDesktopCommand } from "@/app/desktop/runtime";

export interface PortForward {
  id: string;
  sessionId: string;
  localHost: "127.0.0.1";
  localPort: number;
  remoteHost: string;
  remotePort: number;
  status: "active" | "stopped" | "failed";
  error?: string;
}

function asPortForward(value: unknown): PortForward {
  if (!value || typeof value !== "object") throw new Error("Invalid port forward response");
  const item = value as Record<string, unknown>;
  if (typeof item.id !== "string" || typeof item.sessionId !== "string" ||
      item.localHost !== "127.0.0.1" || !Number.isInteger(item.localPort) ||
      Number(item.localPort) < 1 || Number(item.localPort) > 65535 ||
      typeof item.remoteHost !== "string" || !Number.isInteger(item.remotePort) ||
      Number(item.remotePort) < 1 || Number(item.remotePort) > 65535 ||
      (item.error !== undefined && typeof item.error !== "string") ||
      !["active", "stopped", "failed"].includes(String(item.status))) {
    throw new Error("Invalid port forward response");
  }
  return item as unknown as PortForward;
}

export async function listPortForwards(): Promise<PortForward[]> {
  const result = await invokeDesktopCommand("list_port_forwards");
  if (!Array.isArray(result)) throw new Error("Invalid port forward list");
  return result.map(asPortForward);
}

export async function openPortForward(sessionId: string, host: string, port: number, localPort: number): Promise<PortForward> {
  const ticket = unwrap(await apiClient.POST("/api/v1/connections/sessions/{id}/port-forward-ticket", {
    params: { path: { id: sessionId } }, body: { host, port },
  }));
  const websocket = new URL(ticket.websocket_url, window.location.origin);
  if (websocket.protocol === "ws:") websocket.protocol = "http:";
  if (websocket.protocol === "wss:") websocket.protocol = "https:";
  if (websocket.origin !== window.location.origin || websocket.username || websocket.password ||
      websocket.search || websocket.hash ||
      websocket.pathname !== `/api/v1/ws/ssh/${encodeURIComponent(sessionId)}/forward`) {
    throw new Error("Invalid forwarding endpoint");
  }
  websocket.protocol = websocket.protocol === "https:" ? "wss:" : "ws:";
  return asPortForward(await invokeDesktopCommand("open_port_forward", {
    websocketUrl: websocket.href,
    token: ticket.token,
    sessionId,
    remoteHost: host,
    remotePort: port,
    localPort,
  }));
}

export async function closePortForward(id: string): Promise<void> {
  await invokeDesktopCommand("close_port_forward", { id });
}
