import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useLocation, useSearchParams } from "react-router";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { usePermissions } from "@/shared/auth/permissionsContext";
import FormSection from "@/shared/ui-shared/FormSection";
import FormField from "@/shared/ui-shared/FormField";
import PageState from "@/shared/ui-shared/PageState";
import { useUnsavedChangesGuard } from "@/shared/ui-shared/useUnsavedChangesGuard";
import { Badge } from "@/shared/ui-primitives/badge";
import { Checkbox } from "@/shared/ui-primitives/checkbox";
import { Input } from "@/shared/ui-primitives/input";
import { Button } from "@/shared/ui-primitives/button";
import { SETTINGS_FOCUS_PARAM } from "@/shared/settings/navigation";
import {
  SD_CUSTOM_FIELD_MAX_COUNT,
  getSdLabelSettings,
  isSdCustomFieldEligible,
  listSdCustomFieldCatalog,
  normalizeSdCustomFieldLabel,
  updateSdLabelSettings,
  type SdLabelGroups,
} from "./api";
import {
  SD_LABEL_GROUP_CONTROLS,
  SD_LABEL_GROUPS,
  SD_LABEL_STATUS_CONTROLS,
  SD_LABEL_STATUS_FIELDS,
  sdLabelSettingControl,
} from "./sdLabelControls";

const KEY = ["monitoring", "sd-label-settings"] as const;
/** Bounded reveal window: 30 ticks of 16ms (~0.5s), then the reveal gives up. */
const REVEAL_MAX_TICKS = 30;
const REVEAL_TICK_MS = 16;
/** Group and filter ids come from the label-control owner; the form only edits them. */
const GROUPS = SD_LABEL_GROUPS;
const STATUSES = SD_LABEL_STATUS_FIELDS;
const normalize = (text: string) => [...new Set(text.split(",").map(value => value.trim().toLowerCase()).filter(Boolean))].sort();
const texts = (groups: SdLabelGroups) => ({ device_statuses: groups.device_statuses.join(", "), site_statuses: groups.site_statuses.join(", ") });

function LabelForm({ initial }: { initial: SdLabelGroups }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const { can } = usePermissions();
  const allowed = can("UPDATE", "MONITORING", "entry");
  const [searchParams] = useSearchParams();
  const location = useLocation();
  const focusControl = searchParams.get(SETTINGS_FOCUS_PARAM);
  // A search destination names one control with `?setting=`; reveal it without
  // changing router state. A click-navigation unmounts the palette after mount
  // and its focus scope can leave focus on `body` once, with no further render
  // to retry from — so the reveal converges over a bounded series of frames and
  // stops on the target, on a user interaction elsewhere, or on unmount. Only the
  // fail-closed owner list can name a control. A disabled control (read-only
  // caller) cannot take focus, so its `-field` wrapper (tabIndex={-1}) carries it.
  useEffect(() => {
    const control = sdLabelSettingControl(focusControl);
    if (!control) return;
    const element = document.getElementById(control.id);
    const wrapper = document.getElementById(`${control.id}-field`);
    const disabled = element instanceof HTMLElement && element.matches(":disabled");
    const target = disabled ? wrapper : (element ?? wrapper);
    if (!target) return;
    let timer = 0;
    let attempts = 0;
    let done = false;
    const stop = () => {
      done = true;
      window.clearTimeout(timer);
    };
    const focusedElsewhere = (event: Event) => {
      if (event.target !== target) stop();
    };
    const interactions: Array<[string, EventListener]> = [
      ["pointerdown", focusedElsewhere],
      ["keydown", focusedElsewhere],
      ["focusin", focusedElsewhere],
    ];
    for (const [type, listener] of interactions) document.addEventListener(type, listener, true);
    // A successful focus is not the end: the palette's own unmount can move
    // focus to `body` a moment later, so the window keeps re-applying focus while
    // focus sits on nothing (never over a user's own choice, which the listeners
    // above cancel) and expires after a bounded number of ticks.
    const reveal = () => {
      if (done) return;
      if (document.activeElement === null || document.activeElement === document.body) {
        target.scrollIntoView?.({ block: "center" });
        target.focus();
      }
      attempts += 1;
      if (attempts >= REVEAL_MAX_TICKS) {
        stop();
        return;
      }
      timer = window.setTimeout(reveal, REVEAL_TICK_MS);
    };
    reveal();
    return () => {
      stop();
      for (const [type, listener] of interactions) document.removeEventListener(type, listener, true);
    };
    // Selecting the same destination twice is a new navigation with an
    // unchanged query string; the router key changes, so the reveal must run
    // again or the second selection would leave focus wherever the palette left it.
  }, [focusControl, location.key]);
  const permission = useRef(allowed);
  const [baseline, setBaseline] = useState(initial);
  const [draft, setDraft] = useState(initial);
  const latest = useRef(initial);
  useLayoutEffect(() => { permission.current = allowed; latest.current = draft; }, [allowed, draft]);
  const [statusTexts, setStatusTexts] = useState(() => texts(initial));
  const [cfSearch, setCfSearch] = useState("");
  const cfCatalogQuery = useQuery({
    queryKey: ["monitoring", "sd-custom-field-catalog"],
    queryFn: listSdCustomFieldCatalog,
    retry: false,
  });
  const selectedCfIds = useMemo(() => draft.custom_field_ids ?? [], [draft.custom_field_ids]);
  const selectedCfSet = useMemo(() => new Set(selectedCfIds), [selectedCfIds]);
  const filteredCustomFields = useMemo(() => {
    const items = cfCatalogQuery.data ?? [];
    const q = cfSearch.trim().toLowerCase();
    if (!q) return items;
    return items.filter(
      (item) =>
        item.name.toLowerCase().includes(q) ||
        item.label.toLowerCase().includes(q) ||
        item.field_type.toLowerCase().includes(q),
    );
  }, [cfCatalogQuery.data, cfSearch]);
  const firstSelectedCfLabel = useMemo(() => {
    const items = cfCatalogQuery.data ?? [];
    const found = items.find((item) => selectedCfSet.has(item.id) && isSdCustomFieldEligible(item));
    return found ? normalizeSdCustomFieldLabel(found.name) : "piping_cf_cost_center";
  }, [cfCatalogQuery.data, selectedCfSet]);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState(false);
  const [saved, setSaved] = useState(false);
  const running = useRef(false);
  const queued = useRef<SdLabelGroups | null>(null);
  const mounted = useRef(false);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; queued.current = null; };
  }, []);
  const dirty = JSON.stringify(draft) !== JSON.stringify(baseline) || STATUSES.some(field => JSON.stringify(normalize(statusTexts[field])) !== JSON.stringify(draft[field]));
  const { discardDialog } = useUnsavedChangesGuard(dirty || error, saving);
  // Clean forms follow refreshed server values. Typed or failed drafts keep
  // their own baseline until a successful write or an explicit exit.
  if (!dirty && !saving && !error && JSON.stringify(initial) !== JSON.stringify(baseline)) {
    setBaseline(initial);
    setDraft(initial);
    setStatusTexts(texts(initial));
  }

  const drain = async () => {
    if (running.current || !permission.current || !mounted.current) return;
    running.current = true;
    setSaving(true);
    setError(false);
    setSaved(false);
    try {
      // Only one request may own the complete groups document at a time.
      // Edits made during that request coalesce into the next document.
      while (queued.current && permission.current && mounted.current) {
        // A cancelled Query ignores late results even when its transport does
        // not consume AbortSignal. Await cancellation before starting a write.
        await qc.cancelQueries({ queryKey: KEY, exact: true });
        if (!permission.current || !mounted.current) break;
        const next = queued.current;
        queued.current = null;
        const response = await updateSdLabelSettings(next);
        // Also cancel reads begun during the PUT before publishing its response.
        // Reads begun after this acknowledgement can reflect legitimate changes.
        await qc.cancelQueries({ queryKey: KEY, exact: true });
        if (mounted.current) setBaseline(next);
        qc.setQueryData(KEY, response);
        void qc.invalidateQueries({ queryKey: ["observability", "service-discovery-preview"] });
      }
      if (mounted.current && !queued.current) setSaved(true);
    } catch {
      if (mounted.current) {
        queued.current = latest.current;
        setError(true);
      }
    } finally {
      running.current = false;
      if (mounted.current) setSaving(false);
    }
  };
  const save = (next: SdLabelGroups) => {
    if (!permission.current) return;
    latest.current = next;
    setDraft(next);
    queued.current = next;
    void drain();
  };
  return <div className="flex min-w-0 flex-col gap-6">
    <FormSection title={t("observability.sd.labelGroups.title")} description={t("observability.sd.labelGroups.intro")} contentClassName="grid gap-4 sm:grid-cols-2">
      {GROUPS.map(key => {
        const control = SD_LABEL_GROUP_CONTROLS[key];
        return <div key={key} id={`${control.id}-field`} tabIndex={-1} className="min-w-0">
          <FormField htmlFor={control.id} label={t(control.titleKey)} help={control.helpKey ? t(control.helpKey) : undefined}>
            <Checkbox id={control.id} disabled={!allowed} checked={draft[key]} onCheckedChange={checked => save({ ...latest.current, [key]: checked === true })} />
          </FormField>
        </div>;
      })}
    </FormSection>
    <FormSection title={t("observability.sd.statusFilters.title")} description={t("observability.sd.statusFilters.helper")} contentClassName="grid gap-4 sm:grid-cols-2">
      {STATUSES.map(field => {
        const control = SD_LABEL_STATUS_CONTROLS[field];
        return <div key={field} id={`${control.id}-field`} tabIndex={-1} className="min-w-0">
        <FormField htmlFor={control.id} label={t(control.titleKey)}>
        <Input id={control.id} disabled={!allowed} value={statusTexts[field]} onChange={event => { setSaved(false); setStatusTexts(current => ({ ...current, [field]: event.target.value })); }} onBlur={() => {
          const normalized = normalize(statusTexts[field]);
          setStatusTexts(current => ({ ...current, [field]: normalized.join(", ") }));
          if (JSON.stringify(normalized) !== JSON.stringify(latest.current[field])) save({ ...latest.current, [field]: normalized });
        }} />
        <div className="flex flex-wrap gap-2">{["active", "offline", "planned"].map(status => <label key={status} className="inline-flex min-h-10 items-center gap-2 rounded-md border border-border px-2 text-sm">
          <Checkbox disabled={!allowed} checked={normalize(statusTexts[field]).includes(status)} onCheckedChange={checked => {
            const next = new Set(normalize(statusTexts[field]));
            if (checked) next.add(status); else next.delete(status);
            const statuses = [...next].sort();
            setStatusTexts(current => ({ ...current, [field]: statuses.join(", ") }));
            save({ ...latest.current, [field]: statuses });
          }} />{t(`statuses.${status}`)}
        </label>)}</div>
        </FormField>
        </div>;
      })}
    </FormSection>
    <FormSection
      title={t("observability.sd.labelGroups.customFields.title")}
      description={t("observability.sd.labelGroups.customFields.intro", { max: SD_CUSTOM_FIELD_MAX_COUNT })}
      contentClassName="flex flex-col gap-3"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <Input
          aria-label={t("observability.sd.labelGroups.customFields.searchPlaceholder")}
          placeholder={t("observability.sd.labelGroups.customFields.searchPlaceholder")}
          value={cfSearch}
          onChange={(e) => setCfSearch(e.target.value)}
          className="h-9 max-w-sm text-sm"
          data-testid="sd-cf-search"
        />
        <Badge variant="secondary" className="tabular-nums" data-testid="sd-cf-budget">
          {t("observability.sd.labelGroups.customFields.budget", {
            count: selectedCfIds.length,
            max: SD_CUSTOM_FIELD_MAX_COUNT,
          })}
        </Badge>
      </div>
      {filteredCustomFields.length === 0 ? (
        <p className="text-sm text-muted-foreground">
          {t("observability.sd.labelGroups.customFields.empty")}
        </p>
      ) : (
        <ul className="grid gap-2 sm:grid-cols-2" data-testid="sd-cf-list">
          {filteredCustomFields.map((field) => {
            const eligible = isSdCustomFieldEligible(field);
            const checked = selectedCfSet.has(field.id);
            const atBudget = !checked && selectedCfIds.length >= SD_CUSTOM_FIELD_MAX_COUNT;
            const disabled = !allowed || !eligible || atBudget;
            const normalizedLabel = normalizeSdCustomFieldLabel(field.name);
            return (
              <li
                key={field.id}
                className="flex items-start justify-between gap-2 rounded-md border border-border px-3 py-2 text-sm"
              >
                <label className="flex min-w-0 flex-1 items-start gap-2 cursor-pointer">
                  <Checkbox
                    disabled={disabled}
                    checked={checked}
                    aria-label={field.label || field.name}
                    onCheckedChange={(nextChecked) => {
                      const next = new Set(latest.current.custom_field_ids ?? []);
                      if (nextChecked === true) next.add(field.id);
                      else next.delete(field.id);
                      save({ ...latest.current, custom_field_ids: [...next].sort() });
                    }}
                  />
                  <span className="flex min-w-0 flex-col gap-0.5">
                    <span className="truncate font-medium">{field.label || field.name}</span>
                    <span className="truncate font-mono text-xs text-muted-foreground">
                      {normalizedLabel} · {field.field_type}
                    </span>
                  </span>
                </label>
                {!eligible && (
                  <Badge variant="outline" className="shrink-0 text-xs">
                    {field.is_secret
                      ? t("observability.sd.labelGroups.customFields.ineligibleSecret")
                      : t("observability.sd.labelGroups.customFields.ineligibleType", {
                          type: field.field_type,
                        })}
                  </Badge>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </FormSection>
    <FormSection
      title={t("observability.sd.labelGroups.relabeling.title")}
      description={t("observability.sd.labelGroups.relabeling.intro")}
      contentClassName="grid gap-4 lg:grid-cols-2"
    >
      <div className="flex flex-col gap-1.5">
        <h3 className="text-xs font-semibold text-muted-foreground">
          {t("observability.sd.labelGroups.relabeling.primaryAddressTitle")}
        </h3>
        <pre
          className="overflow-x-auto rounded-md border border-border bg-muted/40 p-3 font-mono text-xs"
          data-testid="sd-relabel-primary-example"
        >{`- source_labels: [piping_host_address]
  target_label: host_ip
- source_labels: [piping_interface]
  regex: "(.+)"
  target_label: interface`}</pre>
      </div>
      <div className="flex flex-col gap-1.5">
        <h3 className="text-xs font-semibold text-muted-foreground">
          {t("observability.sd.labelGroups.relabeling.customFieldTitle")}
        </h3>
        <pre
          className="overflow-x-auto rounded-md border border-border bg-muted/40 p-3 font-mono text-xs"
          data-testid="sd-relabel-cf-example"
        >{`- source_labels: [${firstSelectedCfLabel}]
  regex: "(.+)"
  target_label: ${firstSelectedCfLabel.replace(/^piping_cf_/, "")}`}</pre>
      </div>
    </FormSection>
    <div role={error ? "alert" : "status"} aria-live="polite">
      {saving ? t("saving") : error ? <div className="flex flex-wrap items-center gap-2 text-destructive">{t("observability.workflow.saveFailed", { defaultValue: "Could not save. Your draft is retained. Try again." })}<Button variant="outline" disabled={!allowed} onClick={() => { queued.current = latest.current; void drain(); }}>{t("retry")}</Button></div> : saved && !dirty ? t("observability.sd.labelGroups.saved") : null}
    </div>
    {discardDialog}
  </div>;
}

export default function SdLabelSettings() {
  const { t } = useTranslation();
  const query = useQuery({ queryKey: KEY, queryFn: getSdLabelSettings, retry: false });
  if (query.isPending) return <PageState kind="loading" title={t("loading")} />;
  if (!query.data) return <PageState kind="error" title={t("observability.entityLoadFailed")} action={<Button variant="outline" onClick={() => { void query.refetch(); }}>{t("retry")}</Button>} />;
  return <>{query.isError && <p role="alert">{t("observability.entityLoadFailed")} <Button variant="outline" onClick={() => { void query.refetch(); }}>{t("retry")}</Button></p>}<LabelForm initial={query.data.groups} /></>;
}
