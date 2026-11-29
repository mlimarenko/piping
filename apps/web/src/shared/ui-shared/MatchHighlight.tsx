import { Fragment } from "react";
import { cn } from "@/shared/lib/utils";
import { matchRanges } from "./matchHighlight";

/**
 * Highlights the search terms inside plain text.
 *
 * The output is ordinary React text: the component cannot inject markup and
 * needs no escaping. Matching lives in {@link matchRanges}.
 */

const MARK_CLASS = "rounded-sm bg-primary/15 px-0.5 text-foreground";

export function MatchHighlight({ text, query, className }: {
  text: string;
  query: string;
  className?: string;
}) {
  const ranges = matchRanges(text, query);
  if (ranges.length === 0) return <>{text}</>;
  const characters = Array.from(text);
  const segments: { text: string; matched: boolean }[] = [];
  let cursor = 0;
  for (const range of ranges) {
    if (range.start > cursor) segments.push({ text: characters.slice(cursor, range.start).join(""), matched: false });
    segments.push({ text: characters.slice(range.start, range.end).join(""), matched: true });
    cursor = range.end;
  }
  if (cursor < characters.length) segments.push({ text: characters.slice(cursor).join(""), matched: false });
  return (
    <>
      {segments.map((segment, index) => segment.matched
        ? <mark key={index} className={cn(MARK_CLASS, className)}>{segment.text}</mark>
        : <Fragment key={index}>{segment.text}</Fragment>)}
    </>
  );
}
