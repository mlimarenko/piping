import { lazy, Suspense, useCallback, useEffect, useRef, useState, type ComponentType } from "react";
import { useSearchParams } from "react-router";
import { useTranslation } from "react-i18next";
import { Button } from "@/shared/ui-primitives/button";
import { Dialog, DialogContent, DialogTitle, DialogTrigger } from "@/shared/ui-primitives/dialog";
import { ErrorBoundary } from "@/shared/ui-shared/ErrorBoundary";
import { GLOBAL_SEARCH_KEYS, GLOBAL_SEARCH_PARAMS } from "./params";
import { GlobalSearchTrigger } from "./GlobalSearchTrigger";
import type { GlobalSearchDialogContract } from "./GlobalSearchDialog";

const DefaultSearchDialog = lazy(() => import("./GlobalSearchConnected"));

/**
 * The dialog is open but its module is still in flight. It uses the same
 * DialogContent primitive and the controller's close-focus callback as the
 * loaded surface, so Escape, the close control and focus restoration have one
 * owner in both states.
 */
function GlobalSearchPending({ onCloseAutoFocus }: { onCloseAutoFocus: (event: Event) => void }) {
  const { t } = useTranslation();
  return (
    <DialogContent description={t("globalSearch.description")} className="max-w-xl" onCloseAutoFocus={onCloseAutoFocus}>
      <DialogTitle className="pr-8 text-base leading-tight">{t("globalSearch.title")}</DialogTitle>
      <p role="status" aria-live="polite" className="text-sm text-muted-foreground">{t("globalSearch.opening")}</p>
    </DialogContent>
  );
}

interface GlobalSearchProps {
  /**
   * A caller that already owns the dialog surface can pass it directly.
   * Production uses the default lazy app composition below.
   */
  dialogComponent?: ComponentType<GlobalSearchDialogContract>;
}

/**
 * Eager first-screen owner of the global-search entry point.
 *
 * It keeps the trigger, Ctrl/Meta+K and the `globalSearchOpen` URL contract in
 * the initial graph, and mounts the dialog content only on first use or when
 * the URL already asks for it. The dialog module receives the same open,
 * close-focus and navigate-away contract, so there is exactly one shortcut
 * listener and one writer of the dialog's open state at any time.
 */
export function GlobalSearch({ dialogComponent }: GlobalSearchProps) {
  const { t } = useTranslation();
  const [params, setParams] = useSearchParams();
  const open = params.get(GLOBAL_SEARCH_PARAMS.open) === "1";
  const [activated, setActivated] = useState(false);
  const [errorClosed, setErrorClosed] = useState(false);
  const mounted = activated || open;
  const previousFocus = useRef<HTMLElement | null>(null);
  const openRef = useRef(open);
  const navigatedAway = useRef(false);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const DialogSurface = dialogComponent ?? DefaultSearchDialog;

  useEffect(() => {
    openRef.current = open;
  }, [open]);

  const updateOpen = useCallback((next: boolean) => {
    openRef.current = next;
    if (next) {
      // A control inside a closing dialog is not an opener: it unmounts with
      // that surface (the exit animation keeps it focusable for a moment). Keep
      // the last outside opener instead, so a later Escape cannot fall back to
      // the trigger because the recorded control detached. Nothing focused means
      // the body, which is not an opener either.
      const active = document.activeElement;
      const insideClosingSurface = active instanceof HTMLElement
        && active.closest('[data-slot="dialog-content"][data-state="closed"]') !== null;
      if (!insideClosingSurface) {
        previousFocus.current = active instanceof HTMLElement && active !== document.body ? active : null;
      } else if (!previousFocus.current?.isConnected) {
        previousFocus.current = null;
      }
      navigatedAway.current = false;
      setActivated(true);
      setErrorClosed(false);
    }
    const nextParams = new URLSearchParams(params);
    if (next) nextParams.set(GLOBAL_SEARCH_PARAMS.open, "1");
    else for (const key of GLOBAL_SEARCH_KEYS) nextParams.delete(key);
    setParams(nextParams);
  }, [params, setParams]);

  useEffect(() => {
    if (!errorClosed) return;
    triggerRef.current?.focus({ preventScroll: true });
  }, [errorClosed]);

  useEffect(() => {
    if (open) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.repeat) return;
      if (!(event.metaKey || event.ctrlKey) || event.altKey || event.shiftKey) return;
      if (event.key.toLowerCase() !== "k") return;
      event.preventDefault();
      updateOpen(true);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [open, updateOpen]);

  const onCloseAutoFocus = useCallback((event: Event) => {
    // The held module replacing the pending surface unmounts that surface while
    // the dialog stays open. That is not a close: returning focus there would
    // pull it out of the loaded dialog and consume the opener kept for the real
    // close.
    if (openRef.current) {
      event.preventDefault();
      return;
    }
    // A row navigated to its own destination, which owns focus after mount
    // (for example the `?setting=` reveal). Restoring the palette trigger there
    // would pull focus back out of the destination, so focus restoration is
    // limited to a close that did not change location, such as Escape.
    const navigated = navigatedAway.current;
    navigatedAway.current = false;
    const target = previousFocus.current;
    previousFocus.current = null;
    if (navigated) {
      // Stop the dialog's own focus scope from pulling focus back to the
      // trigger; the destination owns focus after its reveal runs.
      event.preventDefault();
      return;
    }
    if (!target || !target.isConnected) return;
    event.preventDefault();
    target.focus({ preventScroll: true });
  }, []);

  const onNavigateAway = useCallback(() => {
    navigatedAway.current = true;
  }, []);

  const dismissError = useCallback(() => {
    setErrorClosed(true);
    setActivated(false);
    updateOpen(false);
  }, [updateOpen]);

  return <Dialog open={open} onOpenChange={updateOpen}>
    <DialogTrigger asChild>
      <GlobalSearchTrigger ref={triggerRef} aria-haspopup="dialog" />
    </DialogTrigger>
    {mounted && !errorClosed && (
      <ErrorBoundary
        scope="Global search"
        fallback={() => (
          <div role="alert" className="flex items-center gap-2 text-xs text-destructive">
            <span>{t("globalSearch.error")}</span>
            <Button type="button" variant="outline" size="sm" onClick={dismissError}>
              {t("close")}
            </Button>
            <Button type="button" variant="outline" size="sm" onClick={() => window.location.reload()}>
              {t("globalSearch.reload")}
            </Button>
          </div>
        )}
      >
        <Suspense fallback={open ? <GlobalSearchPending onCloseAutoFocus={onCloseAutoFocus} /> : null}>
          <DialogSurface open={open} onCloseAutoFocus={onCloseAutoFocus} onNavigateAway={onNavigateAway} />
        </Suspense>
      </ErrorBoundary>
    )}
  </Dialog>;
}
