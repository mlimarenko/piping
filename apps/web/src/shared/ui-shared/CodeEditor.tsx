import { lazy, Suspense } from "react";
import { Loader2 } from "lucide-react";

export type CodeEditorLanguage = "yaml" | "json" | "text";

export interface CodeEditorProps {
  /** The current document text. The component is fully controlled. */
  value: string;
  /** Receives the new document text on every edit. */
  onChange: (value: string) => void;
  /** Stable identity for independent undo history and selection. Defaults to one document. */
  documentId?: string;
  /** Explicit language mode; when omitted, inferred from `fileName` (defaulting to YAML). */
  language?: CodeEditorLanguage;
  /** File path used to infer language mode (.yaml/.yml -> yaml, .json -> json, else text). */
  fileName?: string;
  /** Called on Mod-s when provided. */
  onSave?: () => void;
  /** Render the editor non-editable (history / diff / read-only view). */
  readOnly?: boolean;
  /** CSS min-height for the editor body (default `14rem`). */
  minHeight?: string;
  /** Definite canvas height; omit for natural-height form editors. */
  height?: string;
  /** Accessible label for the editor region. */
  "aria-label"?: string;
  /** Marks the editor region as invalid for assistive technology. */
  "aria-invalid"?: boolean;
  /** Programmatic focus/jump request to a 0-based character offset in the document. */
  focusTarget?: { offset: number; token: number } | null;
}

// The heavy CodeMirror implementation is code-split into its own async chunk:
// React.lazy emits a separate bundle so `@codemirror/*` never enters the main
// entry. Only a `import type` link exists between this wrapper and the inner
// module, which is erased at build time.
const CodeEditorInner = lazy(() => import("@/shared/ui-shared/CodeEditorInner"));

const EDITOR_FALLBACK_CLASS =
  "flex items-center justify-center rounded-md border border-border bg-background text-sm text-muted-foreground";

/**
 * Shared lazy-loaded CodeMirror 6 editor primitive for playbooks, config
 * contexts, and structured text templates. Supports YAML, JSON (object layer),
 * and plain text with line numbers, monospace tokens, and theme-aware surfaces.
 */
function CodeEditor({ minHeight = "14rem", height, ...props }: CodeEditorProps) {
  return (
    <Suspense
      fallback={
        <div className={EDITOR_FALLBACK_CLASS} style={{ minHeight, height }}>
          <Loader2 className="h-4 w-4 animate-spin" />
        </div>
      }
    >
      <CodeEditorInner minHeight={minHeight} height={height} {...props} />
    </Suspense>
  );
}

export default CodeEditor;
