import { eventKey } from "@/features/audit/lib/auditKeys";

export type Translate = (key: string, options?: Record<string, unknown>) => string;
export type KeyExists = (key: string) => boolean;

export interface ResolvedAuditAction {
  /** Readable primary label (localized when known, humanized otherwise). */
  label: string;
  /** The recorded technical code, kept as secondary context for unknown actions. */
  secondary?: string;
  /** Whether the action has a frontend-owned semantic label. */
  known: boolean;
}

/**
 * Readable fallback for an action without a localized label: the recorded
 * segments are humanized (`inventory.sites.notes.consolidated` →
 * `Inventory sites notes consolidated`). This is the code's own wording, not an
 * invented event meaning, and the raw code stays available as secondary text.
 */
export function humanizeAuditAction(action: string): string {
  const words = action
    .split(/[._-]+/)
    .filter(Boolean)
    .map((part) => part.toLowerCase());
  if (words.length === 0) return "";
  const [first, ...rest] = words;
  return [first, ...rest].join(" ").replace(/^./, (char) => char.toUpperCase());
}

/**
 * The one action resolver for table rows, filter options, search and chips.
 * Localized labels live in `auditLog.events.<event_key>.action`; an action
 * recorded before that label existed still renders readable text and keeps its
 * exact wire code as secondary/inspectable context.
 */
export function resolveAuditAction(
  action: string,
  t: Translate,
  exists: KeyExists,
): ResolvedAuditAction {
  const key = `auditLog.events.${eventKey(action)}.action`;
  if (action && exists(key)) {
    return { label: t(key), known: true };
  }
  return {
    label: humanizeAuditAction(action) || t("auditLog.events.default.action"),
    secondary: action || undefined,
    known: false,
  };
}
