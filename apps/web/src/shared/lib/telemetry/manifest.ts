/**
 * Build asset manifest: the finite list of JavaScript files this bundle may
 * report stack frames from.
 *
 * `vite.config.ts` emits `/telemetry-manifest.json` next to the bundle with
 * `{ release, assets: [{ path, sha256 }] }`. The client loads it only while
 * consent is active, and accepts it only when its release equals this bundle's
 * own `__APP_VERSION__`. A missing, stale or malformed manifest yields no
 * trusted assets, which means no frames — never a raw stack fallback.
 *
 * Size, count, path shape and hash are bounded here. A frame is trusted only if
 * its URL is same-origin, has no userinfo, query or fragment, and its pathname
 * appears verbatim in that finite set.
 */
import { canonicalRelease } from "./release";

export type ReadonlyAssetSet = ReadonlySet<string>;

const MANIFEST_PATH = "/telemetry-manifest.json";

const MAX_MANIFEST_BYTES = 256 * 1024;
const MAX_ASSETS = 512;
const MAX_ASSET_PATH_CHARS = 180;
const MAX_STACK_FRAMES = 10;

/** Built JS chunk paths only: `/assets/<name>.js`. */
const ASSET_PATH = /^\/assets\/[A-Za-z0-9][A-Za-z0-9._-]*\.js$/;
const SHA256 = /^[0-9a-f]{64}$/;
/** `path.js:line:column`, the whole frame this client may emit. */
const FRAME = /^(\/assets\/[A-Za-z0-9][A-Za-z0-9._-]*\.js):(\d{1,6}):(\d{1,6})$/;

let trusted: ReadonlyAssetSet | null = null;
let inFlight: Promise<void> | null = null;
let controller: AbortController | null = null;

/** The trusted set, or `null` while no valid manifest for this release is loaded. */
export function trustedAssets(): ReadonlyAssetSet | null {
  return trusted;
}

/**
 * Load and validate the manifest for this build. Callers must already have
 * consent; a revocation aborts the request and forgets the set.
 */
export function loadTelemetryManifest(): Promise<void> {
  if (trusted !== null) return Promise.resolve();
  if (inFlight !== null) return inFlight;
  const release = canonicalRelease();
  if (release === undefined) return Promise.resolve();

  const abort = new AbortController();
  controller = abort;
  inFlight = (async () => {
    try {
      const response = await fetch(MANIFEST_PATH, {
        credentials: "omit",
        cache: "no-store",
        headers: { Accept: "application/json" },
        // The document URL may carry a private query; do not leak it as a
        // Referer even when the deployment does not set a page-wide policy.
        referrerPolicy: "no-referrer",
        signal: abort.signal,
      });
      if (!response.ok || abort.signal.aborted) return;
      const text = await readBounded(response, MAX_MANIFEST_BYTES);
      if (text === null || abort.signal.aborted) return;
      trusted = parseManifest(text, release);
    } catch {
      // An absent or blocked manifest only removes frames.
    } finally {
      if (controller === abort) controller = null;
      inFlight = null;
    }
  })();
  return inFlight;
}

/** Abort any load and drop the set: called when collection stops or is revoked. */
export function cancelTelemetryManifest(): void {
  controller?.abort();
  controller = null;
  inFlight = null;
  trusted = null;
}

function parseManifest(
  text: string,
  release: string,
): ReadonlyAssetSet | null {
  let data: unknown;
  try {
    data = JSON.parse(text);
  } catch {
    return null;
  }
  if (typeof data !== "object" || data === null) return null;
  const candidate = data as { release?: unknown; assets?: unknown };
  if (candidate.release !== release) return null;
  const rawAssets = candidate.assets;
  if (
    !Array.isArray(rawAssets) ||
    rawAssets.length === 0 ||
    rawAssets.length > MAX_ASSETS
  ) {
    return null;
  }

  const paths = new Set<string>();
  for (const entry of rawAssets) {
    if (typeof entry !== "object" || entry === null) return null;
    const { path, sha256 } = entry as { path?: unknown; sha256?: unknown };
    if (
      typeof path !== "string" ||
      path.length > MAX_ASSET_PATH_CHARS ||
      !ASSET_PATH.test(path)
    ) {
      return null;
    }
    if (typeof sha256 !== "string" || !SHA256.test(sha256)) return null;
    paths.add(path);
  }
  return paths;
}

/** Read at most `limit` bytes; anything larger is rejected, not truncated. */
async function readBounded(
  response: Response,
  limit: number,
): Promise<string | null> {
  if (response.body === null) return null;
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let bytes = 0;
  let text = "";
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      bytes += value.byteLength;
      if (bytes > limit) {
        await reader.cancel();
        return null;
      }
      text += decoder.decode(value, { stream: true });
    }
  } catch {
    return null;
  }
  return text + decoder.decode();
}

/**
 * Reduce a V8/Firefox stack to `file:line:column` frames of this build.
 *
 * Only the trailing location token is read. Function names, messages, origins,
 * queries and fragments are discarded, and a location that is not one of the
 * finite manifest assets is dropped. `undefined` means "no trustworthy frame",
 * never "send the raw stack".
 */
export function trustedStack(
  stack: string | undefined,
  trustedAssets: ReadonlyAssetSet | null,
): string | undefined {
  if (stack === undefined || stack === "") return undefined;
  if (trustedAssets === null || trustedAssets.size === 0) return undefined;

  const frames: string[] = [];
  for (const line of stack.split("\n")) {
    if (frames.length >= MAX_STACK_FRAMES) break;
    const location = frameLocation(line);
    if (location === null) continue;
    const match = FRAME.exec(location);
    if (match === null) continue;
    const path = match[1];
    const lineNumber = match[2];
    const column = match[3];
    if (path === undefined || lineNumber === undefined || column === undefined) {
      continue;
    }
    if (!trustedAssets.has(path)) continue;
    frames.push(`${path}:${lineNumber}:${column}`);
  }
  return frames.length === 0 ? undefined : frames.join("\n");
}

/** Extract the same-origin location token from one stack line. */
function frameLocation(line: string): string | null {
  let candidate = line.trim();
  if (candidate === "") return null;
  if (candidate.startsWith("at ")) candidate = candidate.slice(3).trim();
  // `at fn (url:1:2)` keeps what is inside the last parentheses.
  const open = candidate.lastIndexOf("(");
  if (open !== -1 && candidate.endsWith(")")) {
    candidate = candidate.slice(open + 1, -1).trim();
  }
  // Firefox uses `fn@url:1:2`.
  const at = candidate.lastIndexOf("@");
  if (at !== -1) candidate = candidate.slice(at + 1).trim();
  if (candidate.startsWith("async ")) candidate = candidate.slice(6).trim();
  if (candidate === "") return null;

  if (candidate.includes("://")) {
    let url: URL;
    try {
      url = new URL(candidate);
    } catch {
      return null;
    }
    if (url.origin !== window.location.origin) return null;
    if (url.username !== "" || url.password !== "") return null;
    if (url.search !== "" || url.hash !== "") return null;
    return url.pathname;
  }
  if (!candidate.startsWith("/")) return null;
  if (candidate.includes("?") || candidate.includes("#")) return null;
  return candidate;
}
