/**
 * Interactive height of an ordinary form control: 36px, touch-sized below the
 * `md` breakpoint and on coarse pointers.
 *
 * Owned here so a text input, a select trigger and a combo trigger in the same
 * row cannot drift apart. Dense surfaces may still set a smaller desktop height
 * (`h-8`); the touch height from this token keeps applying at narrow widths.
 */
export const CONTROL_HEIGHT = "h-9 max-md:h-11 pointer-coarse:h-11";

/** Square counterpart of {@link CONTROL_HEIGHT} for a control-sized icon box. */
export const CONTROL_BOX = "size-9 max-md:size-11 pointer-coarse:size-11";
