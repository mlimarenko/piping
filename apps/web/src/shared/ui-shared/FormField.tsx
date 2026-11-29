import { cloneElement, forwardRef, isValidElement, useContext, useId, type AriaAttributes, type ComponentPropsWithoutRef, type ReactNode } from "react";
import { Slot } from "@radix-ui/react-slot";
import { cn } from "@/shared/lib/utils";
import FieldLabel from "@/shared/ui-shared/FieldLabel";
import { FormRowGridContext, useFormRowGrid } from "@/shared/ui-shared/formGridContext";
import { FormFieldContext } from "@/shared/ui-shared/formFieldContext";

export interface FormFieldProps {
  /** DOM id of the field root, for anchors and row lookups. */
  id?: string;
  label?: ReactNode;
  htmlFor?: string;
  required?: boolean;
  help?: ReactNode;
  error?: ReactNode;
  children: ReactNode;
  className?: string;
  labelClassName?: string;
  /**
   * Actions that belong to the label row but must stay outside the `<label>`
   * element (reset, clear, null toggles, help popovers). The row geometry stays
   * here so those fields line up with plain ones.
   */
  labelAccessory?: ReactNode;
  /**
   * Expose the field as a labelled group instead of labelling one control.
   * Use it when the field holds several controls (row editors, pick-a-value
   * plus extras); the visible label names the group.
   */
  group?: boolean;
}

/** Slot only the actual control (or an explicitly labelled group), never its layout. */
export const FormFieldControl = forwardRef<HTMLElement, ComponentPropsWithoutRef<typeof Slot>>(
  ({ children, "aria-describedby": describedBy, ...props }, ref) => {
    const field = useContext(FormFieldContext);
    if (!field) throw new Error("FormFieldControl must be used within FormField");
    if (!isValidElement<AriaAttributes>(children)) {
      throw new Error("FormFieldControl requires one control element");
    }
    const description = [...new Set(
      [children.props["aria-describedby"], describedBy, field.descriptionId]
        .filter(Boolean).join(" ").split(/\s+/).filter(Boolean),
    )].join(" ") || undefined;

    return (
      <Slot ref={ref} aria-invalid={field.invalid || undefined} {...props}>
        {cloneElement(children, {
          "aria-describedby": description,
          "aria-invalid": children.props["aria-invalid"] ?? props["aria-invalid"] ?? (field.invalid || undefined),
        })}
      </Slot>
    );
  },
);
FormFieldControl.displayName = "FormFieldControl";

const FormField = ({
  id,
  label,
  htmlFor,
  required,
  help,
  error,
  children,
  className,
  labelClassName,
  labelAccessory,
  group = false,
}: FormFieldProps) => {
  const generatedId = useId();
  const rowGrid = useFormRowGrid();
  const helpId = `${generatedId}-help`;
  const errorId = `${generatedId}-error`;
  const labelId = `${generatedId}-label`;
  const descriptionId = error ? errorId : help ? helpId : undefined;
  return (
    <FormFieldContext.Provider value={{ descriptionId, invalid: !!error }}>
      <div
        id={id}
        data-slot="form-field"
        {...(group && label ? { role: "group", "aria-labelledby": labelId } : {})}
        className={cn(
          "min-w-0",
          // In a FormGrid the field adopts the band's label/control/help tracks,
          // so a wrapped label moves every control in the band, not just its own.
          rowGrid ? "grid grid-rows-subgrid gap-y-2" : "flex flex-col gap-2",
          className,
        )}
      >
        {label ? (
          <div className="flex min-w-0 flex-wrap items-start gap-2">
            <FieldLabel
              id={labelId}
              htmlFor={htmlFor}
              required={required}
              className={cn("text-sm font-medium", labelClassName)}
            >
              {label}
            </FieldLabel>
            {labelAccessory}
          </div>
        ) : rowGrid ? (
          // Labels are optional, but a label-less field must still start in the
          // shared control track rather than the label track.
          <div aria-hidden="true" />
        ) : null}
        <FormRowGridContext.Provider value={false}>
          {rowGrid ? <div data-slot="form-field-control" className="min-w-0 space-y-2">{children}</div> : children}
        </FormRowGridContext.Provider>
        {error ? (
          <p id={errorId} role="alert" className="text-xs leading-snug text-status-negative">{error}</p>
        ) : help ? (
          <p id={helpId} className="text-xs leading-snug text-muted-foreground">{help}</p>
        ) : rowGrid ? <div aria-hidden="true" /> : null}
      </div>
    </FormFieldContext.Provider>
  );
};

export default FormField;
