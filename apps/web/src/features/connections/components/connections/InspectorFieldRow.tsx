import { Hint } from "@/shared/ui-shared/Hint";
import type { ElementType } from "react";
import { Link } from "react-router";
import { cn } from "@/shared/lib/utils";
import { InspectorCopyButton } from "@/shared/ui-shared/InspectorAction";
import InspectorFieldLabel from "@/shared/ui-shared/InspectorFieldLabel";
import { hostValue } from "./hostPresentation";

/** Simplified `TFunction` shape threaded through the inspector's read-only rows. */
type Translate = (k: string, opts?: Record<string, unknown>) => string;

export interface InspectorFieldRowProps {
  icon?: ElementType;
  label: string;
  help?: string;
  value?: string | null;
  mono?: boolean;
  /** Renders the value as an inventory edit deep-link (read-only operators). */
  href?: string | null;
  /** When set, the value is a button opening the in-workspace edit form. */
  onActivate?: () => void;
  t: Translate;
}

/**
 * Read-only field row: `icon + label + help` on the left (via the shared
 * {@link InspectorFieldLabel}) and the value (link/button/text) plus a copy
 * affordance on the right. Replaces the parallel `InfoRow` (ConnectionInspector)
 * and `LinkedRow` (TreeNodeInspector) renderers.
 */
export const InspectorFieldRow = ({ icon: Icon, label, help, value, mono, href, onActivate, t }: InspectorFieldRowProps) => (
  <div className="group/inspector-row grid grid-cols-[minmax(0,42%)_minmax(0,1fr)] items-start gap-2 text-sm py-1">
    <div className="min-w-0 text-muted-foreground">
      <InspectorFieldLabel icon={Icon} label={label} help={help} iconClassName="h-2.5 w-2.5" />
    </div>
    <div className="flex min-w-0 items-start justify-end gap-1.5">
      {onActivate ? (
        <Hint content={t("connections.inspector.openEdit")}><button
          type="button"
          onClick={onActivate}
          className={cn("min-w-0 min-h-6 whitespace-pre-wrap [overflow-wrap:anywhere] rounded-sm text-right text-primary hover:underline focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", mono && "font-mono text-xs")}
        >
          {hostValue(value)}
        </button></Hint>
      ) : href ? (
        <Hint content={t("connections.inspector.openInInventory")}><Link
          to={href}
          className={cn("min-w-0 whitespace-pre-wrap [overflow-wrap:anywhere] text-right text-primary hover:underline", mono && "font-mono text-xs")}
        >
          {hostValue(value)}
        </Link></Hint>
      ) : (
        <span className={cn("min-w-0 whitespace-pre-wrap [overflow-wrap:anywhere] text-right text-foreground", mono && "font-mono text-xs")}>{hostValue(value)}</span>
      )}
      <InspectorCopyButton label={label} value={value} />
    </div>
  </div>
);
