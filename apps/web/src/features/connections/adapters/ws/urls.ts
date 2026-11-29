/**
 * Build the absolute URL the browser should use to connect to a session.
 *
 * The backend's `proxy.websocketUrl` is either:
 *   - a path like `/api/v1/ws/ssh/{session_id}` — in which case we fill
 *     it out with `wss://${location.host}`, or
 *   - an absolute `ws(s)://…` URL — in which case we respect the scheme
 *     and host the backend chose.
 *
 * The socket authenticates with the session cookie and the API keeps its
 * proxy credential to itself, so nothing is appended to the URL.
 */
/**
 * Guard against opening a session WebSocket with degraded/stale inputs.
 *
 * A live session needs a `websocketUrl` that resolves to a real relay path
 * (e.g. `/api/v1/ws/ssh/{id}` for production, `/relay/ssh/{host}` for demo).
 * When a stale `sessionStorage` handoff or a restored-but-unhydrated tab
 * carries a host-only URL (no path), the browser tries — and fails — to open
 * `wss://host/`, spamming the console with "can't establish connection"
 * errors.
 *
 * Returns true only when the resolved pathname is something more specific than
 * the root `/`.
 */
export function isSessionWsConnectable(websocketUrl: string): boolean {
  if (!websocketUrl) return false;
  try {
    const base = typeof window !== "undefined" ? window.location.origin : "http://localhost";
    const { pathname } = new URL(websocketUrl, base);
    // Reject host-only/root URLs (pathname "" or "/"); a real relay path is longer.
    return pathname.length > 1;
  } catch {
    // Malformed URL — definitely not connectable.
    return false;
  }
}

export function buildSessionWsUrl(websocketUrl: string): string {
  const isAbsolute = /^wss?:\/\//i.test(websocketUrl);
  if (isAbsolute) {
    return new URL(websocketUrl).toString();
  }
  if (typeof window === "undefined") {
    throw new Error(
      "buildSessionWsUrl: relative websocketUrl requires a browser window to resolve the host",
    );
  }
  const scheme = window.location.protocol === "https:" ? "wss:" : "ws:";
  return new URL(`${scheme}//${window.location.host}${websocketUrl}`).toString();
}
