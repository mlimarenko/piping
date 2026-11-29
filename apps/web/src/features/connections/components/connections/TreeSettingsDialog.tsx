import { useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Dialog, DialogContent, DialogHeader, DialogTitle, DialogDescription, DialogFooter } from "@/shared/ui-primitives/dialog";
import { Button } from "@/shared/ui-primitives/button";
import { ConnectionTreeEditor } from "@/shared/ui-shared/ConnectionTreeEditor";
import { normalizeTreeConfig, type TreeConfig, type TreeGroupKey } from "@/shared/settings/treeConfig";

type Props = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  config: TreeConfig;
  autoOrder: TreeGroupKey[];
  setConfig: (value: TreeConfig) => Promise<boolean>;
  resetConfig: () => Promise<boolean>;
};
type Draft = { base: TreeConfig; value: TreeConfig; reset: boolean };

export default function TreeSettingsDialog(props: Props) {
  return props.open ? <DraftDialog {...props} /> : null;
}

function DraftDialog({ config, autoOrder, setConfig, resetConfig, onOpenChange }: Props) {
  const { t } = useTranslation();
  const [draft, setDraft] = useState<Draft | null>(null);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState(false);
  const inFlight = useRef(false);
  const dirty = draft !== null && (draft.reset || JSON.stringify(draft.value) !== JSON.stringify(draft.base));
  const activeDraft = dirty ? draft : null;
  const conflict = dirty && draft !== null && JSON.stringify(draft.base) !== JSON.stringify(config);
  const save = async () => {
    if (inFlight.current || conflict || !dirty || draft === null) return;
    inFlight.current = true;
    setPending(true);
    setError(false);
    try {
      const saved = await (draft.reset ? resetConfig() : setConfig(draft.value));
      if (saved) onOpenChange(false);
      else setError(true);
    } catch {
      setError(true);
    } finally {
      inFlight.current = false;
      setPending(false);
    }
  };
  const reload = () => { setDraft(null); setError(false); };
  return <Dialog open onOpenChange={(next) => { if (!inFlight.current) onOpenChange(next); }}>
    <DialogContent className="surface sm:max-w-md max-h-[90dvh] overflow-y-auto">
      <DialogHeader><DialogTitle>{t("connections.treeSettings.title")}</DialogTitle><DialogDescription>{t("connections.treeSettings.description")}</DialogDescription></DialogHeader>
      {conflict && !pending && <div role="alert" className="text-sm text-destructive">{t("connections.treeSettings.conflict", { defaultValue: "Settings changed elsewhere. Reload or cancel before saving." })} <Button type="button" variant="outline" size="sm" onClick={reload}>{t("connections.treeSettings.reload", { defaultValue: "Reload" })}</Button></div>}
      {error && <p role="alert" className="text-sm text-destructive">{t("connections.treeSettings.saveError", { defaultValue: "Could not save settings. Your changes are still here." })}</p>}
      {draft?.reset && <p role="status" className="text-sm text-muted-foreground">{t("connections.treeSettings.resetPending", { defaultValue: "Your override will be removed when you save." })}</p>}
      <ConnectionTreeEditor value={activeDraft?.value ?? config} onChange={(value) => { setDraft({ base: activeDraft?.base ?? config, value: normalizeTreeConfig(value), reset: false }); setError(false); }} autoOrder={autoOrder} disabled={pending || conflict || Boolean(draft?.reset)} />
      <DialogFooter className="gap-2">
        <Button type="button" variant="outline" disabled={pending || conflict} onClick={() => { if (draft?.reset) reload(); else setDraft({ base: activeDraft?.base ?? config, value: activeDraft?.value ?? config, reset: true }); }}>{draft?.reset ? t("connections.treeSettings.undoReset", { defaultValue: "Undo reset" }) : t("connections.treeSettings.reset")}</Button>
        <Button type="button" variant="outline" disabled={pending} onClick={() => onOpenChange(false)}>{t("cancel")}</Button>
        <Button type="button" disabled={pending || conflict || !dirty} onClick={() => { void save(); }}>{t("save")}</Button>
      </DialogFooter>
    </DialogContent>
  </Dialog>;
}
