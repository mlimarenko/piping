import { useTranslation } from "react-i18next";
import { MatchHighlight } from "@/shared/ui-shared/MatchHighlight";
import { searchHitReasons, type InventorySearchMatch, type ObjectRef, type SearchHitVisibleValues } from "@/shared/api/searchHit";

/**
 * Safe match metadata of one search row.
 *
 * Inventory hits carry a breadcrumb path and the matching fields; record hits
 * carry matches only. Values are rendered as text, never as HTML, and long
 * tokens wrap instead of forcing the dialog wider.
 *
 * The reason projection (`searchHitReasons`) removes a reason that only repeats
 * a value the row already shows and deduplicates lines; the connections
 * workspace passes `showPath={false}`, `title`, `visible` and `maxReasons`
 * because the tree already shows the ancestors and the row already shows the
 * name and possibly the address.
 */
export function SearchHitDetails({ hit, query = "", title, maxReasons, visible, showPath = true }: {
  hit: { path?: readonly ObjectRef[]; matches: readonly InventorySearchMatch[] };
  query?: string;
  title?: string;
  maxReasons?: number;
  visible?: SearchHitVisibleValues;
  showPath?: boolean;
}) {
  const { t } = useTranslation();
  const objectLabel = (part: ObjectRef) => part.label || t(`inventorySearch.types.${part.object_type}`, { defaultValue: part.object_type });
  const reasons = searchHitReasons(hit, { title, maxReasons, visible });
  return <>
    {showPath && hit.path && hit.path.length > 0 && <div className="break-words text-xs text-muted-foreground [overflow-wrap:anywhere]">{hit.path.map(objectLabel).join(" / ")}</div>}
    {reasons.map((reason) => (
      <div key={reason.key} className="flex min-w-0 max-w-full flex-wrap items-baseline gap-x-1 break-words text-xs text-muted-foreground [overflow-wrap:anywhere]">
        {/* A user-defined label or related label can be arbitrarily long: it
            wraps inside the row instead of taking width from the value. */}
        <span className="min-w-0 max-w-full">
          {reason.relatedLabel ? `${reason.relatedLabel} / ` : ""}
          {reason.label || t(reason.labelKey, { defaultValue: reason.field })}:{" "}
        </span>
        {/* The matched value is shown in full: clipping it would hide a match
            that sits at the end of a long custom or monitoring value. */}
        <span className="min-w-0 max-w-full"><MatchHighlight text={reason.value} query={query} /></span>
      </div>
    ))}
  </>;
}
