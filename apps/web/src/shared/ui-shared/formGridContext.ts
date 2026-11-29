import { createContext, useContext } from "react";

/** True inside a `FormGrid`, whose row tracks the field adopts as a subgrid. */
export const FormRowGridContext = createContext(false);

/**
 * Whether the nearest `FormField` is an item of a
 * {@link import("@/shared/ui-shared/FormGrid").default} row track, and must
 * therefore contribute its label, control and help rows to the shared tracks
 * instead of stacking them privately.
 */
export function useFormRowGrid(): boolean {
  return useContext(FormRowGridContext);
}
