import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { cn } from "@/shared/lib/utils";
import FormGrid from "./FormGrid";
import SurfaceCard, { SurfaceCardContent, SurfaceCardHeader } from "./SurfaceCard";

export interface FormSectionProps {
  title?: ReactNode;
  description?: ReactNode;
  /** Right-aligned slot on the title row (count badge + clear-all, Add button…). */
  action?: ReactNode;
  /** Appends the shared required asterisk to the title. */
  required?: boolean;
  className?: string;
  /**
   * Columns and gaps for `fieldGrid` sections; otherwise classes for the plain
   * content block, as before.
   */
  contentClassName?: string;
  /**
   * Lay the direct children out as one `FormGrid` row grid — use it when they
   * are ordinary `FormField`s sharing columns. The card content keeps its own
   * padding; `contentClassName` describes the grid.
   */
  fieldGrid?: boolean;
  children: ReactNode;
}

/**
 * Form groups use the same surface and header as other page sections.
 */
const FormSection = ({
  title,
  description,
  action,
  required,
  className,
  contentClassName,
  fieldGrid = false,
  children,
}: FormSectionProps) => {
  const { t } = useTranslation();

  return (
    <SurfaceCard data-slot="form-section" className={cn("min-w-0", className)}>
      {(title || description || action) && (
        <SurfaceCardHeader data-slot="form-section-header" description={description} actions={action}
          title={title ? <>
                {title}
                {required && (
                  <>
                    <span aria-hidden="true" className="ml-0.5 text-destructive">
                      *
                    </span>
                    <span className="sr-only"> ({t("required")})</span>
                  </>
                )}
          </> : undefined} />
      )}
      <SurfaceCardContent data-slot="form-section-content" className={fieldGrid ? undefined : contentClassName}>
        {fieldGrid ? <FormGrid className={contentClassName}>{children}</FormGrid> : children}
      </SurfaceCardContent>
    </SurfaceCard>
  );
};

export default FormSection;
