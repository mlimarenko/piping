import type { ElementType, ReactNode } from "react";
import { Link } from "react-router";
import { FileText } from "lucide-react";
import { CommandItem } from "@/shared/ui-primitives/command";
import { Hint } from "@/shared/ui-shared/Hint";
import { MatchHighlight } from "@/shared/ui-shared/MatchHighlight";

/**
 * One row of the GlobalSearch dialog.
 *
 * Portal pages, settings and backend records render through this single
 * component, so every source has the same geometry: a semantic icon, the title,
 * one short context line and the row's secondary actions. Only the icon and the
 * context text differ between sources; the dialog never grows a second row
 * layout.
 *
 * A row without a canonical `href` keeps the same shape but stays plain text,
 * because the dialog does not guess a route for a result it cannot resolve.
 */

/** 44 px rows on small screens and coarse pointers, dense elsewhere. */
const ROW_CLASS = "flex w-full min-w-0 items-start gap-2.5 rounded-sm px-2 py-2 text-sm max-md:min-h-11 pointer-coarse:min-h-11";
const FOCUS_RING = "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background";

/** Fallback icon for a page whose registry path is unknown. */
export const DEFAULT_PAGE_ICON = FileText;

export interface GlobalSearchRowProps {
  icon: ElementType;
  title: string;
  /** Canonical destination; `null` renders an unavailable, non-navigable row. */
  href: string | null;
  /** Record kind or inventory type caption, shown with the context line. */
  kind?: string | null;
  /** Owned context line: the page's section or the setting's description. */
  context?: string;
  /** Safe match details of a backend row, rendered below the context line. */
  details?: ReactNode;
  /** Host deep link of an inventory row; workspace rows never carry one. */
  action?: { href: string; label: string } | null;
  /** Message replacing the missing destination of an unavailable row. */
  unavailable?: string;
  /** Current query, used only to mark safe matching fragments in the row text. */
  query?: string;
  /** Called before a title or action link navigates, so the palette keeps focus
   *  with the destination instead of restoring its trigger. */
  onNavigate?: () => void;
  /** Stable option value; required for a selectable row. */
  value?: string;
  onSelect?: () => void;
}

export function GlobalSearchRow({
  icon: Icon,
  title,
  href,
  kind,
  context,
  details,
  action,
  unavailable,
  query = "",
  onNavigate,
  value,
  onSelect,
}: GlobalSearchRowProps) {
  const content = <>
    <Icon aria-hidden className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
    <div className="flex min-w-0 flex-1 flex-col gap-0.5">
      {/* The visible title truncates; the full value stays in the DOM text and
          in the shared Piping hint, so it is read and hovered in full. */}
      {href
        ? <Hint content={title}><Link to={href} onClick={(event) => { event.stopPropagation(); onNavigate?.(); }} className={`block min-w-0 truncate font-medium ${FOCUS_RING}`}><MatchHighlight text={title} query={query} /></Link></Hint>
        : <Hint content={title}><span className="block min-w-0 truncate font-medium"><MatchHighlight text={title} query={query} /></span></Hint>}
      {(kind || context || action) && <div className="flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5">
        {kind && <span className="min-w-0 truncate text-xs text-muted-foreground">{kind}</span>}
        {context && <Hint content={context}><span className="min-w-0 truncate text-xs text-muted-foreground"><MatchHighlight text={context} query={query} /></span></Hint>}
        {action && <Link to={action.href} onClick={(event) => { event.stopPropagation(); onNavigate?.(); }} className={`shrink-0 text-xs underline ${FOCUS_RING}`}>{action.label}</Link>}
      </div>}
      {unavailable && <div className="text-xs text-muted-foreground">{unavailable}</div>}
      {details}
    </div>
  </>;

  if (!href || !value || !onSelect) return <div className={ROW_CLASS}>{content}</div>;
  return <CommandItem value={value} onSelect={onSelect} className={ROW_CLASS}>{content}</CommandItem>;
}
