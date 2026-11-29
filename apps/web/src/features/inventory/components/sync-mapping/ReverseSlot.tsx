import { useApiMutation } from "@/shared/api/hooks";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Undo2, ChevronDown, ChevronRight, X } from "lucide-react";
import { Button } from "@/shared/ui-primitives/button";
import { Hint } from "@/shared/ui-shared/Hint";
import { cn } from "@/shared/lib/utils";
import type { EntityMapping, FieldMapping, Transform } from "@/shared/api/types";
import { suggestReverse } from "@/features/inventory/sync-mapping-api";
import TransformForm from "./TransformForm";

/**
 * Reverse-transform editor with read-only badge when reverse_transform is null.
 *
 * - When reverse is null and forward.invertibility_hint === "invertible":
 *   shows [↩ Suggest reverse] button.
 * - When reverse is null: read-only badge in muted styling.
 * - When reverse is authored: full operator picker + args form.
 *
 * Follow-up: aria-live="polite" announce when reverse is materialized
 * Follow-up: wire invertibility_hint from operator registry to show/hide suggest button
 */

interface ReverseSlotProps {
  fieldMapping: FieldMapping;
  entityMapping: EntityMapping;
  readonly?: boolean;
  onUpdate: (reverse: Transform | null) => void;
}

const ReverseSlot = ({
  fieldMapping,
  entityMapping,
  readonly = false,
  onUpdate,
}: ReverseSlotProps) => {
  const { t } = useTranslation();
  const [expanded, setExpanded] = useState(true);

  const suggestMutation = useApiMutation({
    mutationFn: () =>
      suggestReverse({
        forward_transform: fieldMapping.forward_transform,
        source_entity: entityMapping.source_entity,
        source_field: fieldMapping.source_field,
      }),
    // Keep the originating authoring callback: a pending mutation's live
    // options may otherwise replace it after Save or Discard advances scope.
    onSuccess: (res, applyResult: ReverseSlotProps["onUpdate"]) => {
      if (res.reverse_transform) {
        applyResult(res.reverse_transform);
      }
    },
  });

  const hasReverse = fieldMapping.reverse_transform !== null;

  return (
    <section className="flex flex-col gap-4 border-t border-border pt-4">
      {/* Section header */}
      <div className="flex min-w-0 flex-wrap items-center gap-2">
        <Button variant="ghost"
          type="button"
          className="flex h-auto min-h-9 min-w-0 max-w-full flex-wrap justify-start gap-1.5 whitespace-normal text-left text-sm font-semibold text-foreground hover:text-foreground/80 transition-colors"
          onClick={() => setExpanded((v) => !v)}
          aria-expanded={expanded}
        >
          {expanded ? (
            <ChevronDown className="h-3 w-3" />
          ) : (
            <ChevronRight className="h-3 w-3" />
          )}
          <span className="min-w-0 [overflow-wrap:anywhere]">{t("sync.mapping.reverseTransform", "Reverse transform")}</span>
          <span className="ml-1 min-w-0 font-mono text-[11px] font-normal text-muted-foreground [overflow-wrap:anywhere]">
            {entityMapping.target_entity} → {entityMapping.source_entity}
          </span>
        </Button>

        {/* Read-only badge when reverse is null */}
        {!hasReverse && (
          <Hint passive content={t(
            "sync.mapping.readOnlyBadgeTooltip",
            "This field is forward-only. Reverse direction is not authored. Target→source writes for this field will be blocked.",
          )}><span
            tabIndex={0}
            className="max-w-full px-1.5 py-0.5 rounded text-xs font-medium bg-muted text-muted-foreground [overflow-wrap:anywhere]"
          >
            {t("sync.mapping.readOnlyBadge", "← read-only")}
          </span></Hint>
        )}

        {/* Suggest reverse button */}
        {!hasReverse && !readonly && (
          <Button
            variant="outline"
            size="sm"
            className="ml-auto h-auto min-h-9 max-w-full whitespace-normal px-2 text-left text-sm gap-1 [overflow-wrap:anywhere]"
            onClick={() => suggestMutation.mutate(onUpdate)}
            disabled={suggestMutation.isPending}
          >
            <Undo2 className="h-3 w-3" />
            {t("sync.mapping.suggestReverse", "Suggest reverse")}
          </Button>
        )}

        {/* Clear reverse button */}
        {hasReverse && !readonly && (
          <Button
            variant="ghost"
            size="sm"
            className="ml-auto h-auto min-h-9 max-w-full whitespace-normal px-2 text-left text-sm gap-1 text-muted-foreground [overflow-wrap:anywhere]"
            onClick={() => onUpdate(null)}
          >
            <X className="h-3 w-3" />
            {t("sync.mapping.clearReverse", "Clear reverse")}
          </Button>
        )}
      </div>

      {/* Reverse form */}
      {expanded && (
        <div
          className={cn(
            "space-y-2 pl-3 border-l-2 border-border",
            !hasReverse && "opacity-60",
          )}
        >
          {hasReverse && fieldMapping.reverse_transform ? (
            <TransformForm
              value={fieldMapping.reverse_transform}
              onChange={onUpdate}
              disabled={readonly}
              slot="reverse"
              sourceEntity={entityMapping.target_entity}
            />
          ) : (
            <p className="text-xs text-muted-foreground italic py-1">
              {t(
                "sync.mapping.noReverseHint",
                "No automatic reverse — author manually if needed, or leave null for read-only direction.",
              )}
            </p>
          )}
        </div>
      )}

      {/* Suggest reverse note */}
      {suggestMutation.data?.note && (
        <p className="text-xs text-muted-foreground">
          {suggestMutation.data.note}
        </p>
      )}

      {/* aria-live region for screen reader announcement */}
      <div aria-live="polite" className="sr-only">
        {suggestMutation.isSuccess && hasReverse
          ? t(
              "sync.mapping.reverseSuggested",
              "Reverse expression suggested. Review before saving.",
            )
          : ""}
      </div>
    </section>
  );
};

export default ReverseSlot;
