import { useEffect, useId, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { diffChars } from "diff";
import { Button } from "@/shared/ui-primitives/button";
import { Textarea } from "@/shared/ui-primitives/textarea";
import { ApiError } from "@/shared/api/client";
import type { EntityMapping, FieldMapping, MappingConfiguration } from "@/shared/api/types";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { isCanonicalNotFound } from "@/features/inventory/sync-api";
import {
  getSampleRecord, isSampleRecord, previewMapping, sampleMappingDraft,
  type PreviewResponse,
} from "@/features/inventory/sync-mapping-api";

interface PreviewDiffProps {
  config: MappingConfiguration;
  entityMapping: EntityMapping;
  fieldMapping: FieldMapping;
}

type RecordValue = Record<string, unknown>;
type SampleChoice = { kind: "source" } | { kind: "pasted"; value: RecordValue };
type PreviewInput = {
  draft: ReturnType<typeof sampleMappingDraft>;
  choice: SampleChoice;
  model: string;
  field: FieldMapping;
};
type PreviewReply = { input: PreviewInput } & (
  | { ok: true; source: unknown; data: PreviewResponse }
  | { ok: false; stage: "sample" | "evaluation"; error: unknown }
);

function denied(error: unknown) {
  return error instanceof ApiError && (error.status === 401 || error.status === 403);
}

export default function PreviewDiff(props: Readonly<PreviewDiffProps>) {
  const { t } = useTranslation();
  const { scopeKey, can } = usePermissions();
  if (!can("READ", "INVENTORY", "entry")) return <p role="status">{t("sync.mapping.previewDenied")}</p>;
  if (!props.config.provider_id) return <p role="status">{t("sync.mapping.previewChooseProvider")}</p>;
  const canExecute = can("EXECUTE", "INVENTORY", "entry");
  const key = JSON.stringify([scopeKey, props.config.id, props.config.provider_id, props.config.direction,
    props.entityMapping.id, props.entityMapping.source_entity]);
  return <SamplePreview key={key} {...props} canExecute={canExecute} />;
}

function SamplePreview({ config, entityMapping, fieldMapping, canExecute }: Readonly<PreviewDiffProps & { canExecute: boolean }>) {
  const { t } = useTranslation();
  const inputId = useId();
  const [choice, setChoice] = useState<SampleChoice>({ kind: "source" });
  const [pasting, setPasting] = useState(false);
  const [text, setText] = useState("");
  const [invalid, setInvalid] = useState(false);
  const { name, target, direction, conflict_mode, provider_id } = config;
  const input = useMemo<PreviewInput | null>(() => pasting || (choice.kind === "source" && !canExecute) ? null : ({
    draft: sampleMappingDraft({ name, target, direction, conflict_mode, provider_id }, entityMapping),
    choice, model: entityMapping.source_entity, field: fieldMapping,
  }), [pasting, choice, canExecute, name, target, direction, conflict_mode, provider_id, entityMapping, fieldMapping]);
  const [reply, setReply] = useState<PreviewReply | null>(null);

  useEffect(() => {
    if (!input) return;
    const controller = new AbortController();
    const { signal } = controller;
    const evaluate = async () => {
      let stage: "sample" | "evaluation" = "sample";
      try {
        // An edited live rule must not reuse data read before a source grant changed.
        const record = input.choice.kind === "pasted" ? input.choice.value
          : await getSampleRecord(input.draft.source_provider_id, input.model, signal);
        if (signal.aborted) return;
        stage = "evaluation";
        const data = await previewMapping(input.draft, record, signal);
        if (!signal.aborted) setReply({ input, ok: true, source: sourceValue(record, input.field.source_field), data });
      } catch (error) {
        if (!signal.aborted) setReply({ input, ok: false, stage, error });
      }
    };
    const timer = setTimeout(() => void evaluate(), 300);
    return () => { clearTimeout(timer); controller.abort(); };
  }, [input]);

  const current = input && reply?.input === input ? reply : null;

  if (pasting) return (
    <form className="space-y-2" onSubmit={event => {
      event.preventDefault();
      let record: unknown;
      try { record = JSON.parse(text); } catch { setInvalid(true); return; }
      if (!isSampleRecord(record)) { setInvalid(true); return; }
      setChoice({ kind: "pasted", value: record });
      setText("");
      setPasting(false);
    }}>
      <label htmlFor={inputId} className="text-sm font-medium">{t("sync.mapping.pasteSampleJson")}</label>
      <Textarea id={inputId} className="min-h-32 font-mono" placeholder='{ "name": "sw-01" }' value={text}
        aria-invalid={invalid} aria-describedby={invalid ? inputId + "-error" : undefined}
        onChange={event => { setText(event.target.value); setInvalid(false); }} />
      {invalid && <p id={inputId + "-error"} role="alert" className="text-sm text-destructive">{t("sync.mapping.sampleObjectRequired")}</p>}
      <div className="flex flex-wrap gap-2">
        <Button type="submit" size="sm" disabled={!text.trim()}>{t("sync.mapping.useSample")}</Button>
        <Button type="button" size="sm" variant="ghost" onClick={() => { setPasting(false); setInvalid(false); }}>{t("cancel")}</Button>
      </div>
    </form>
  );

  return (
    <div className="min-w-0 space-y-3">
      <p className="text-sm text-muted-foreground">{t("sync.mapping.samplePreviewScope")}</p>
      <div className="flex flex-wrap items-center gap-2">
        {canExecute && <Button type="button" size="sm" variant="outline" disabled={input?.choice.kind === "source" && !current}
          onClick={() => setChoice({ kind: "source" })}>{t("sync.mapping.fetchFromNetBox")}</Button>}
        <Button type="button" size="sm" variant="outline" onClick={() => setPasting(true)}>{t("sync.mapping.pasteSampleJson")}</Button>
      </div>
      {current ? <PreviewResult reply={current} entity={entityMapping} onRetry={() => setChoice({ ...choice })} />
        : <p role="status" className="text-sm text-muted-foreground">{t(input ? "loading" : "sync.mapping.sampleDenied")}</p>}
    </div>
  );
}

function sourceValue(record: RecordValue, path: string): unknown {
  return path.split(".").filter(Boolean).reduce<unknown>((value, key) =>
    isSampleRecord(value) && Object.hasOwn(value, key) ? value[key] : undefined, record);
}

function PreviewResult({ reply, entity, onRetry }: Readonly<{
  reply: PreviewReply; entity: EntityMapping; onRetry: () => void;
}>) {
  const { t } = useTranslation();
  if (!reply.ok) {
    const forbidden = denied(reply.error);
    if (reply.stage === "sample") {
      const message = forbidden ? "sync.mapping.sampleDenied"
        : isCanonicalNotFound(reply.error) ? "sync.mapping.noSampleAvailable" : "sync.mapping.sampleFailed";
      return <p role="status" className="text-sm text-muted-foreground">{t(message)}</p>;
    }
    const invalid = reply.error instanceof ApiError && reply.error.status === 422;
    return <div role="alert" className="space-y-2 text-sm">
      <p>{t(forbidden ? "sync.mapping.previewDenied" : invalid ? "sync.mapping.previewInvalid" : "sync.mapping.previewError")}</p>
      {!forbidden && !invalid && <Button size="sm" variant="outline" onClick={onRetry}>{t("retry")}</Button>}
    </div>;
  }

  const { field } = reply.input;
  const raw = reply.source;
  const values: unknown = reply.data.result[entity.target_entity];
  const hasOutput = isSampleRecord(values) && Object.hasOwn(values, field.target_field);
  const failed = reply.data.errors.some(diagnostic => diagnostic.path === entity.target_entity + "." + field.target_field);
  const source = raw === undefined ? undefined : JSON.stringify(raw);
  const output = hasOutput && !failed ? JSON.stringify(values[field.target_field]) : undefined;

  return <dl className="grid min-w-0 gap-3 sm:grid-cols-2" aria-live="polite">
    <div className="min-w-0">
      <dt className="mb-1 text-sm font-medium">{t("sync.mapping.sourceColumn")} · {field.source_field}</dt>
      <dd className="whitespace-pre-wrap break-all font-mono text-sm">{source ?? t("sync.mapping.sampleMissingField")}</dd>
    </div>
    <div className="min-w-0">
      <dt className="mb-1 text-sm font-medium">{t("sync.mapping.forwardColumn")} · {field.target_field}</dt>
      <dd className="whitespace-pre-wrap break-all font-mono text-sm">
        {output === undefined ? t(failed ? "sync.mapping.sampleFieldFailed" : "sync.mapping.sampleNoResult")
          : source !== undefined && source !== output && source.length + output.length < 2048
            ? diffChars(source, output).filter(part => !part.removed).map((part, index) => part.added
              ? <mark key={index} className="bg-status-positive/15 text-foreground">{part.value}</mark> : part.value)
            : output}
      </dd>
    </div>
  </dl>;
}
