import { useId, useState, type CSSProperties, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Eye, EyeOff } from "lucide-react";
import { Input } from "@/shared/ui-primitives/input";
import { Textarea } from "@/shared/ui-primitives/textarea";
import FormField from "@/shared/ui-shared/FormField";
import { useFormFieldState } from "@/shared/ui-shared/formFieldContext";

function secretText(value: string | undefined): string {
  return typeof value === "string" ? value : "";
}

export interface SecretFieldProps {
  disabled?: boolean;
  /**
   * Visible label. Omit it when an enclosing `FormField` already renders the
   * field label; pass `ariaLabel` in that case so the control keeps its name.
   */
  label?: string;
  /** Accessible name for the control-only form (`label` omitted). */
  ariaLabel?: string;
  /** Typography override for compact forms; row height and gap stay with FormField. */
  labelClassName?: string;
  value: string | undefined;
  /** Use a resizable textarea instead of a single-line input (e.g. private key). */
  multiline?: boolean;
  onChange: (next: string | undefined) => void;
  placeholder?: string;
  /** Validation message, rendered inside the field's shared help/error row. */
  error?: ReactNode;
  /** False when the field is a secret-ref the caller may not view: hides the eye. */
  canReveal?: boolean;
  /** True while the reveal request is in flight: keep the value masked. */
  loading?: boolean;
}

interface SecretControlProps {
  inputId: string;
  text: string;
  maskedStyle: CSSProperties;
  multiline: boolean;
  disabled?: boolean;
  placeholder?: string;
  ariaLabel?: string;
  revealed: boolean;
  showEye: boolean;
  onToggleReveal: () => void;
  onChange: (raw: string) => void;
}

/** The masked control plus its inset eye. Reads the enclosing FormField state. */
function SecretControl({
  inputId,
  text,
  maskedStyle,
  multiline,
  disabled,
  placeholder,
  ariaLabel,
  revealed,
  showEye,
  onToggleReveal,
  onChange,
}: SecretControlProps) {
  const { t } = useTranslation();
  const field = useFormFieldState();
  // Shared classes for both input variants
  const fieldBase = "w-full pr-10 font-mono text-sm";

  return (
    <div className="relative">
      {multiline ? (
        <Textarea
          disabled={disabled}
          id={inputId}
          aria-label={ariaLabel}
          aria-invalid={field?.invalid || undefined}
          aria-describedby={field?.descriptionId}
          className={`${fieldBase} resize-y`}
          style={maskedStyle}
          value={text}
          placeholder={placeholder}
          onChange={(e) => onChange(e.target.value)}
          spellCheck={false}
          autoComplete="off"
        />
      ) : (
        <Input
          disabled={disabled}
          id={inputId}
          aria-label={ariaLabel}
          aria-invalid={field?.invalid || undefined}
          aria-describedby={field?.descriptionId}
          className={fieldBase}
          style={maskedStyle}
          value={text}
          placeholder={placeholder}
          onChange={(e) => onChange(e.target.value)}
          autoComplete="off"
        />
      )}

      {/* Eye reveal/hide button — hidden when masked-only (loading or no perm) */}
      {showEye && (
        <button
          type="button"
          onClick={onToggleReveal}
          aria-label={revealed
            ? t("connectionConfig.fields.hideSecret")
            : t("connectionConfig.fields.revealSecret")}
          className="absolute right-1 top-1/2 flex size-8 -translate-y-1/2 items-center justify-center rounded-md text-muted-foreground outline-none transition-colors hover:bg-accent hover:text-accent-foreground focus-visible:ring-2 focus-visible:ring-ring"
          style={multiline ? { top: "1rem", transform: "none" } : {}}
        >
          {revealed
            ? <EyeOff className="h-3.5 w-3.5" />
            : <Eye className="h-3.5 w-3.5" />}
        </button>
      )}
    </div>
  );
}

/**
 * A credential field that masks its value with CSS `text-security` and offers an
 * inset eye toggle to reveal it. The value is always entered as plain text; the
 * mask is purely visual (the DOM value is untouched, so typing/paste/select-all
 * work normally).
 *
 * Reveal control:
 * - `canReveal === false` hides the eye and keeps the value permanently masked
 *   (e.g. a secret reference the caller lacks permission to view).
 * - `loading === true` masks the value while an upstream reveal request is in
 *   flight, so a placeholder/UUID is never flashed.
 *
 * Layout: the label row, the label-to-control gap and the help/error row come
 * from the shared {@link FormField}, so a secret field lines up with adjacent
 * text fields in the same grid. Without `label` the component is the bare
 * control for an enclosing `FormField`.
 *
 * Shared between the connection-config record editor (where it renders resolved
 * secret refs), the ad-hoc credentials dialog (where it renders plain literals
 * with `canReveal=true`, `loading=false`) and the managed secret editor (where
 * the enclosing field already owns the visible label).
 */
function SecretField({
  disabled,
  label,
  ariaLabel,
  labelClassName,
  value,
  multiline = false,
  onChange,
  placeholder,
  error,
  canReveal = true,
  loading = false,
}: SecretFieldProps) {
  const inputId = useId();
  const text = secretText(value);
  const [revealed, setRevealed] = useState(false);
  const isEmpty = text.length === 0;
  // The eye is only meaningful when the field has content the user is allowed
  // to unmask. A secret-ref the caller can't view is permanently masked.
  const showEye = !isEmpty && canReveal && !loading;
  const forceMasked = loading || !canReveal;

  // CSS text-security masks glyphs without altering the DOM value, so
  // typing/paste/select-all work normally. Supported in Chrome, Firefox, Safari.
  const maskedStyle: CSSProperties = ((forceMasked || !revealed) && !isEmpty)
    ? { WebkitTextSecurity: "disc", textSecurity: "disc" } as CSSProperties
    : {};

  const handleChange = (raw: string) => {
    onChange(raw.trim() ? raw : undefined);
  };

  const control = (
    <SecretControl
      inputId={inputId}
      text={text}
      maskedStyle={maskedStyle}
      multiline={multiline}
      disabled={disabled}
      placeholder={placeholder}
      ariaLabel={label ? undefined : ariaLabel}
      revealed={revealed}
      showEye={showEye}
      onToggleReveal={() => setRevealed((current) => !current)}
      onChange={handleChange}
    />
  );

  if (!label) return control;

  return (
    <FormField htmlFor={inputId} label={label} labelClassName={labelClassName} error={error}>
      {control}
    </FormField>
  );
}

export default SecretField;
