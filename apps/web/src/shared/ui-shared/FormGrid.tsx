import type { ComponentPropsWithoutRef } from "react";
import { cn } from "@/shared/lib/utils";
import { FormRowGridContext } from "@/shared/ui-shared/formGridContext";

export interface FormGridProps extends ComponentPropsWithoutRef<"div"> {
  /** Column list and inter-row spacing, e.g. `grid-cols-1 gap-4 sm:grid-cols-2`. */
  className?: string;
}

/**
 * Row-track owner for ordinary multi-column form fields.
 *
 * Every direct `FormField` child spans the same three row tracks — label row,
 * control row, help/error row — and adopts them as a subgrid. One field's
 * wrapped label, multi-line label accessory or help text therefore moves the
 * whole band's controls by the same amount, instead of leaving the neighbour
 * eight pixels high. Fields without a label, and fields without help, still
 * reserve both outer rows so their control stays in the shared control track.
 *
 * Contract:
 * - Lay the fields out as direct children. A wrapper element becomes a single
 *   whole-band cell, and fields inside it align with that cell, not with the
 *   rest of the band.
 * - A child that is not a field keeps a whole band; it is top-aligned, not
 *   stretched content.
 * - The column list collapses to one column on narrow screens, where every
 *   field owns its own band, i.e. plain stacking.
 * - Row separation is the container's `row-gap`; the label-to-control gap
 *   stays eight pixels inside each field.
 *
 * Row editors, checkbox/inline rows, filter toolbars and read-only definition
 * lists keep their own layout: their cells are not label/control/help bands.
 */
const FormGrid = ({ className, children, ...rest }: FormGridProps) => (
  <FormRowGridContext.Provider value>
    <div
      data-slot="form-grid"
      className={cn("grid [&>*]:row-span-3", className)}
      {...rest}
    >
      {children}
    </div>
  </FormRowGridContext.Provider>
);

export default FormGrid;
