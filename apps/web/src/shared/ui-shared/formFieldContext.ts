import { createContext, useContext } from "react";

/** Accessibility wiring published by the nearest `FormField`. */
interface FormFieldState {
  /** Id of the help or error text, when the field has one. */
  descriptionId?: string;
  /** True when the field carries a validation error. */
  invalid: boolean;
}

export const FormFieldContext = createContext<FormFieldState | null>(null);

/**
 * Description id and invalid state of the nearest `FormField`. A control that
 * cannot be wrapped in `FormFieldControl` (because it owns its own layout, e.g.
 * a masked input with an inset action) still wires `aria-invalid` and
 * `aria-describedby` through this hook.
 */
export function useFormFieldState() {
  return useContext(FormFieldContext);
}
