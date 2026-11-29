import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import type { DependentReadState } from "./accessCollectionDependency";
import { Hint } from "@/shared/ui-shared/Hint";

export interface AccessDependencyValueProps {
  state: DependentReadState;
  /** Precise explanation of which dependent catalog is missing and why. */
  hint: string;
  /** The value to render once the dependency is readable and loaded. */
  children?: ReactNode;
}

/**
 * The single renderer for a value derived from another access collection.
 *
 * An unreadable dependency publishes an explicit "Unavailable" marker carrying
 * the caller's hint instead of an authoritative-looking `0`, `—` or empty
 * chooser. A genuinely empty, loaded collection still renders its normal
 * known-empty marker through `children`.
 */
export function AccessDependencyValue({ state, hint, children }: Readonly<AccessDependencyValueProps>) {
  const { t } = useTranslation();
  if (state === "ready") return <>{children ?? null}</>;
  if (state === "pending") {
    return (
      <span aria-busy="true" className="text-xs text-muted-foreground">
        …
      </span>
    );
  }
  return (
    <Hint passive content={hint}><span
      role="note"
      aria-label={hint}
      tabIndex={0}
      className="surface-chip rounded px-1.5 py-0.5 text-xs text-muted-foreground"
    >
      {t("accessControl.data.unavailable")}
    </span></Hint>
  );
}
