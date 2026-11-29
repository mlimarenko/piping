/**
 * One frontend query policy for the GlobalSearch input and its static
 * navigation/settings metadata matcher.
 *
 * The bounds mirror the canonical search contract (256 characters, 16 terms);
 * the backend remains the authority and rejects anything outside them. Static
 * matching applies the same bounds so a query the dialog accepts never makes
 * settings or page labels silently disappear.
 */

/** Maximum query length accepted by the canonical search request. */
export const SEARCH_QUERY_MAX_CHARS = 256;

/** Maximum number of whitespace-separated terms accepted by the canonical request. */
export const SEARCH_QUERY_MAX_TERMS = 16;

/** Case/width/whitespace normalization shared by metadata lookup and tokenization. */
export function normalizeSearchLabel(value: string, language: string): string {
  return value
    .normalize("NFKC")
    .toLocaleLowerCase(language)
    .replace(/\s+/g, " ")
    .trim();
}

/**
 * Bounded local query tokenization.
 *
 * Mirrors the canonical request's term grammar: each whitespace-separated atom
 * is split into alphanumeric terms, duplicates are dropped, and at most 16
 * terms are used. The backend has no quoted-phrase operator, so quotes and
 * other punctuation are separators rather than syntax; a quoted name matches
 * the same terms as the unquoted one.
 */
export function searchQueryTokens(query: string, language: string): string[] {
  const terms: string[] = [];
  const seen = new Set<string>();
  for (const atom of normalizeSearchLabel(query.slice(0, SEARCH_QUERY_MAX_CHARS), language).split(" ")) {
    if (!atom) continue;
    for (const term of atom.split(/[^\p{L}\p{N}]+/u)) {
      if (!term || seen.has(term)) continue;
      seen.add(term);
      terms.push(term);
      if (terms.length === SEARCH_QUERY_MAX_TERMS) return terms;
    }
  }
  return terms;
}
