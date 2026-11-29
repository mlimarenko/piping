/**
 * Canonical browser build identity.
 *
 * The build embeds `__APP_VERSION__` (see `vite.config.ts`), which is the
 * release string the images ship with. That exact string is the only release
 * this tab may claim: the report envelope and the telemetry manifest must agree
 * on it, so an old bundle can never be attributed to a newer release.
 *
 * The grammar mirrors the relay's `is_canonical_release`: `X.Y.Z` or
 * `X.Y.Z-rc.N`, no `v` prefix, no build metadata. A value outside it is
 * `unknown` and is omitted from the envelope: the relay rejects a report whose
 * release claim it cannot parse, and dropping the label is safer than dropping
 * the whole report. An unknown release also disables trusted stack frames.
 */
const MAX_RELEASE_CHARS = 80;

const CANONICAL_RELEASE =
  /^(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)(?:-rc\.(?:0|[1-9][0-9]*))?$/;

export function canonicalRelease(): string | undefined {
  const value =
    typeof __APP_VERSION__ === "string" ? __APP_VERSION__.trim() : "";
  if (value === "" || value.length > MAX_RELEASE_CHARS) return undefined;
  if (!CANONICAL_RELEASE.test(value)) return undefined;
  const [core = ""] = value.split("-");
  if (core.split(".").some((part) => BigInt(part) > 18_446_744_073_709_551_615n)) {
    return undefined;
  }
  return value;
}
