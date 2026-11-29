import { useEffect, useRef, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { useQueryClient } from "@tanstack/react-query";
import { useBlocker } from "react-router";
import { Button } from "@/shared/ui-primitives/button";
import ConfirmDeleteDialog from "@/shared/ui-shared/ConfirmDeleteDialog";
import { DraftContext, settingValuesEqual, type SettingDraftAdapter, type SettingDraftEntry } from "./SettingsDraftContext";

export function SettingsDraft({ children, onDirtyChange }: { children: ReactNode; onDirtyChange?: (dirty: boolean) => void }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const adapters = useRef(new Map<string, SettingDraftAdapter>());
  const [entries, setEntries] = useState<Record<string, SettingDraftEntry>>({});
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<"conflict" | "failed" | null>(null);
  const saving = useRef(false);
  const dirty = Object.keys(entries).length > 0;
  const blocker = useBlocker(({ currentLocation, nextLocation }) =>
    dirty && (currentLocation.pathname !== nextLocation.pathname || currentLocation.search !== nextLocation.search),
  );

  useEffect(() => { onDirtyChange?.(dirty); return () => onDirtyChange?.(false); }, [dirty, onDirtyChange]);
  useEffect(() => {
    if (!dirty && blocker.state === "blocked") blocker.reset();
  }, [dirty, blocker]);
  useEffect(() => {
    if (!dirty) return;
    const unload = (event: BeforeUnloadEvent) => { event.preventDefault(); event.returnValue = ""; };
    window.addEventListener("beforeunload", unload);
    return () => window.removeEventListener("beforeunload", unload);
  }, [dirty]);

  const stage = (key: string, value: unknown, reset: boolean, currentValue: unknown) => {
    if (saving.current) return;
    const adapter = adapters.current.get(key);
    if (!adapter) return;
    setError(null);
    setEntries((current) => {
      const previous = current[key];
      const baseline = previous ? previous.baseline : adapter.snapshot();
      if (!reset && settingValuesEqual(value, currentValue)) {
        const next = { ...current }; delete next[key]; return next;
      }
      return { ...current, [key]: { value, baseline, reset } };
    });
  };
  const save = async () => {
    if (saving.current) return;
    saving.current = true; setPending(true); setError(null);
    try {
      for (const [key, entry] of Object.entries(entries)) {
        const adapter = adapters.current.get(key);
        if (!adapter) { setError("failed"); break; }
        let fresh: unknown;
        try { fresh = await adapter.fresh(); } catch { setError("failed"); break; }
        if (!settingValuesEqual(fresh, entry.baseline)) { setError("conflict"); break; }
        let saved = false;
        try { saved = await (entry.reset ? adapter.reset() : adapter.save(entry.value)); } catch { /* retain draft for retry */ }
        if (!saved) { setError("failed"); break; }
        setEntries((current) => { const next = { ...current }; delete next[key]; return next; });
      }
    } finally { saving.current = false; setPending(false); }
  };

  return <DraftContext.Provider value={{ entries, pending, register: (key, adapter) => { adapters.current.set(key, adapter); }, stage }}>
    {children}
    {dirty && <div className="flex flex-wrap items-center gap-2 border-t border-border pt-4" aria-busy={pending}>
      {error && <p role="alert" className="w-full text-sm text-destructive">{t(`settingsCatalog.draft${error === "conflict" ? "Conflict" : "Failed"}`)}</p>}
      <Button type="button" disabled={pending} onClick={() => { void save(); }}>{t("save")}</Button>
      <Button type="button" variant="outline" disabled={pending} onClick={() => { setEntries({}); setError(null); void qc.invalidateQueries({ queryKey: ["settings"] }); }}>{t("cancel")}</Button>
      <span className="text-xs text-muted-foreground">{t("settingsCatalog.independentWrites")}</span>
    </div>}
    <ConfirmDeleteDialog open={blocker.state === "blocked" && !pending} onOpenChange={(open) => { if (!open && blocker.state === "blocked") blocker.reset(); }}
      title={t("settingsCatalog.leaveDirty")} description={t("settingsCatalog.leaveDirtyDescription")}
      cancelLabel={t("cancel")} confirmLabel={t("settingsCatalog.discard")}
      confirmProps={{ onClick: () => { if (blocker.state === "blocked") { setEntries({}); setError(null); blocker.proceed(); } } }} />
  </DraftContext.Provider>;
}
