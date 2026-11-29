/**
 * Query-term matching for {@link MatchHighlight}.
 *
 * The terms are the whitespace-separated tokens of the query, matched
 * case-insensitively. Matching runs on folded code points so a case conversion
 * that expands one character (for example `İ` → `i` + combining dot) still
 * compares correctly, while every range maps back to original code-point
 * indices: a surrogate pair or an expansion is never split into two text nodes.
 */

const MAX_TERMS = 8;
const MAX_RANGES = 200;

export interface MatchRange {
  start: number;
  end: number;
}

function searchTerms(query: string): string[][] {
  const seen = new Set<string>();
  const terms: string[][] = [];
  for (const term of (query ?? "").trim().toLowerCase().split(/\s+/)) {
    if (!term || seen.has(term)) continue;
    seen.add(term);
    terms.push(Array.from(term));
    if (terms.length === MAX_TERMS) break;
  }
  return terms;
}

/**
 * Fold every original code point to its lowercase code points, keeping the
 * origin index of each folded point so a match maps back to whole characters.
 */
function foldCase(text: string): { folded: string[]; origin: number[] } {
  const folded: string[] = [];
  const origin: number[] = [];
  Array.from(text).forEach((character, index) => {
    const lower = Array.from(character.toLowerCase());
    if (lower.length === 0) {
      folded.push(character);
      origin.push(index);
      return;
    }
    for (const part of lower) {
      folded.push(part);
      origin.push(index);
    }
  });
  return { folded, origin };
}

function mergeRanges(ranges: MatchRange[]): MatchRange[] {
  const ordered = [...ranges].sort((left, right) => left.start - right.start || left.end - right.end);
  const merged: MatchRange[] = [];
  for (const range of ordered) {
    const last = merged[merged.length - 1];
    if (last && range.start <= last.end) {
      last.end = Math.max(last.end, range.end);
      continue;
    }
    merged.push({ ...range });
  }
  return merged;
}

export function matchRanges(text: string, query: string): MatchRange[] {
  const terms = searchTerms(query);
  if (terms.length === 0 || !text) return [];
  const { folded, origin } = foldCase(text);
  const ranges: MatchRange[] = [];
  for (const term of terms) {
    for (let start = 0; start + term.length <= folded.length; start += 1) {
      let matched = true;
      for (let offset = 0; offset < term.length; offset += 1) {
        if (folded[start + offset] !== term[offset]) {
          matched = false;
          break;
        }
      }
      if (!matched) continue;
      const from = origin[start];
      const to = origin[start + term.length - 1];
      // `folded` and `origin` have the same length, so both indices exist.
      if (from === undefined || to === undefined) continue;
      ranges.push({ start: from, end: to + 1 });
      if (ranges.length >= MAX_RANGES) return mergeRanges(ranges);
    }
  }
  return mergeRanges(ranges);
}
