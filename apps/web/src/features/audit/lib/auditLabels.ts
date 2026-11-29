/** A UUID is an identity, never a readable name. */
export const UUID_PATTERN =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/**
 * The first recorded human-readable label. UUID labels are recorded identities
 * without a name, so they are skipped instead of rendered as display text.
 */
export function recordedName(
  ...labels: (string | null | undefined)[]
): string | undefined {
  return labels.find(
    (label): label is string =>
      typeof label === "string" && !!label.trim() && !UUID_PATTERN.test(label.trim()),
  );
}
