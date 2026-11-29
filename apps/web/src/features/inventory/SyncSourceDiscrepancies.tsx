import { type InfiniteData, useInfiniteQuery, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Inbox } from "lucide-react";
import { Trigger as AlertDialogTrigger } from "@radix-ui/react-alert-dialog";
import { useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useSearchParams } from "react-router";
import { ApiError } from "@/shared/api/client";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { formatAbsoluteTime } from "@/shared/lib/format";
import { cn } from "@/shared/lib/utils";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/shared/ui-primitives/alert-dialog";
import { Button } from "@/shared/ui-primitives/button";
import { RadioGroup, RadioGroupItem } from "@/shared/ui-primitives/radio-group";
import DefinitionGrid from "@/shared/ui-shared/DefinitionGrid";
import EmptyState from "@/shared/ui-shared/EmptyState";
import { InspectorCopyButton } from "@/shared/ui-shared/InspectorAction";
import PageState from "@/shared/ui-shared/PageState";
import StatusChip from "@/shared/ui-shared/StatusChip";
import SurfaceCard, { SurfaceCardContent, SurfaceCardHeader } from "@/shared/ui-shared/SurfaceCard";
import { isSyncId, SYNC_CONFLICT_PARAM } from "./syncSections";
import {
  decideSyncConflict,
  getSyncConflict,
  isCanonicalNotFound,
  listSyncConflicts,
  previewSyncConflict,
  type SyncConflictDecision,
  type SyncConflictDetail,
  type SyncConflictPreview,
  type SyncConflictRefusal,
  type SyncConflictSummary,
} from "./sync-api";

const CONFLICT_PAGE_SIZE = 25;

const DECISION_LABEL: Record<SyncConflictDecision, string> = {
  rebaseline: "inventory.sync.discrepancy.decisionRebaseline",
  keep_local: "inventory.sync.discrepancy.decisionKeepLocal",
  keep_remote: "inventory.sync.discrepancy.decisionKeepRemote",
  unlink: "inventory.sync.discrepancy.decisionUnlink",
  confirm_delete: "inventory.sync.discrepancy.decisionConfirmDelete",
};

const DECISION_CONSEQUENCE: Record<SyncConflictDecision, string> = {
  rebaseline: "inventory.sync.discrepancy.consequenceRebaseline",
  keep_local: "inventory.sync.discrepancy.consequenceKeepLocal",
  keep_remote: "inventory.sync.discrepancy.consequenceKeepRemote",
  unlink: "inventory.sync.discrepancy.consequenceUnlink",
  confirm_delete: "inventory.sync.discrepancy.consequenceConfirmDelete",
};

const DECISION_OUTCOME_LABEL = {
  applied: "inventory.sync.discrepancy.applied",
  queued: "inventory.sync.discrepancy.queued",
  refused: "inventory.sync.discrepancy.refused",
} as const;

type DecisionOutcome = keyof typeof DECISION_OUTCOME_LABEL;

const REASON_LABEL: Record<string, string> = {
  baseline_unknown: "inventory.sync.discrepancy.reasonBaselineUnknown",
  mapping_changed: "inventory.sync.discrepancy.reasonMappingChanged",
  manual_conflict: "inventory.sync.discrepancy.reasonManualConflict",
  timestamp_ambiguous: "inventory.sync.discrepancy.reasonTimestampAmbiguous",
  direction_unavailable: "inventory.sync.discrepancy.reasonDirectionUnavailable",
  delete_versus_update: "inventory.sync.discrepancy.reasonDeleteVersusUpdate",
  observation_missing: "inventory.sync.discrepancy.reasonObservationMissing",
  conditional_delete_unavailable: "inventory.sync.discrepancy.reasonConditionalDeleteUnavailable",
};

/** Closed refusal vocabulary; a code this build does not know falls back to generic copy. */
const REFUSAL_LABEL: Record<string, string> = {
  CONDITIONAL_DELETE_UNAVAILABLE: "inventory.sync.discrepancy.refusedConditionalDelete",
  CANONICAL_LOCAL_APPLY_NOT_IN_SCOPE: "inventory.sync.discrepancy.refusedLocalOwner",
  DECISION_NOT_APPLICABLE: "inventory.sync.discrepancy.refusedNotApplicable",
  LOCAL_ROW_MISSING: "inventory.sync.discrepancy.refusedLocalMissing",
  MAPPING_UNAVAILABLE: "inventory.sync.discrepancy.refusedMappingUnavailable",
  LINK_AUTHORITY_REQUIRED: "inventory.sync.discrepancy.refusedLinkAuthority",
  WRITE_AUTHORITY_REQUIRED: "inventory.sync.discrepancy.refusedWriteAuthority",
  DELETE_AUTHORITY_REQUIRED: "inventory.sync.discrepancy.refusedDeleteAuthority",
};

type SideState = "value" | "null" | "missing" | "cleared" | "masked" | "unknown";

function statusOf(error: unknown): number | undefined {
  return error instanceof ApiError ? error.status : undefined;
}

function isForbidden(error: unknown): boolean {
  return statusOf(error) === 401 || statusOf(error) === 403;
}

/**
 * The observed side of one field, compared with the acknowledged baseline.
 *
 * `missing` (never present) and `cleared` (present in the baseline, absent now)
 * are different user-facing states even though the wire stores both as
 * `present: false`. A value the API masks is `masked`, never its raw value.
 */
function sideState(
  present: boolean | null,
  value: unknown,
  masked: boolean,
  baselinePresent: boolean | null | undefined,
): SideState {
  if (masked) return "masked";
  if (present !== true && present !== false) return "unknown";
  if (!present) {
    if (baselinePresent === true) return "cleared";
    if (baselinePresent === null) return "unknown";
    return "missing";
  }
  if (value === undefined) return "unknown";
  if (value === null) return "null";
  return "value";
}

function formatFieldValue(value: unknown): string {
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean" || typeof value === "bigint") {
    return String(value);
  }
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

function FieldSide({
  present,
  value,
  masked,
  baselinePresent,
  label,
}: Readonly<{
  present: boolean | null;
  value: unknown;
  masked: boolean;
  baselinePresent?: boolean | null;
  label: string;
}>) {
  const { t } = useTranslation();
  const state = sideState(present, value, masked, baselinePresent);
  if (state === "unknown") {
    return <span className="text-sm text-muted-foreground">{t("inventory.sync.discrepancy.fieldUnknown")}</span>;
  }
  if (state === "missing") {
    return <span className="text-sm text-muted-foreground">{t("inventory.sync.discrepancy.fieldMissing")}</span>;
  }
  if (state === "cleared") {
    return <span className="text-sm text-muted-foreground">{t("inventory.sync.discrepancy.fieldCleared")}</span>;
  }
  if (state === "masked") {
    return <span className="text-sm text-muted-foreground">{t("inventory.sync.discrepancy.fieldMasked")}</span>;
  }
  if (state === "null") {
    return <code className="font-mono text-xs text-muted-foreground">null</code>;
  }
  const text = formatFieldValue(value);
  if (text.length === 0) {
    return <code className="font-mono text-xs text-muted-foreground">""</code>;
  }
  return (
    <span className="group/inspector-row flex min-w-0 items-start gap-1">
      <span className="min-w-0 whitespace-pre-wrap break-all font-mono text-xs text-foreground">{text}</span>
      <InspectorCopyButton label={label} value={text} />
    </span>
  );
}

function DecisionRefusals({ refusals }: Readonly<{ refusals: SyncConflictRefusal[] }>) {
  const { t } = useTranslation();
  if (refusals.length === 0) return null;
  return (
    <details className="rounded-md border border-border px-3 py-2">
      <summary className="cursor-pointer text-sm font-medium text-foreground">
        {t("inventory.sync.discrepancy.refusalTitle")}
      </summary>
      <ul className="mt-2 flex flex-col gap-1">
        {refusals.map((refusal) => (
          <li key={refusal.decision} className="text-sm text-muted-foreground">
            <span className="font-medium text-foreground">{t(DECISION_LABEL[refusal.decision])}</span>
            {" — "}
            {t(REFUSAL_LABEL[refusal.code] ?? "inventory.sync.discrepancy.refusedUnknown")}
          </li>
        ))}
      </ul>
    </details>
  );
}

function ConflictDetailPanel({
  detail,
  preview,
  previewPending,
  previewError,
  writeBlocked,
  selectedDecision,
  onSelectDecision,
  onApply,
  onNewPreview,
  onClose,
}: Readonly<{
  detail: SyncConflictDetail;
  preview: SyncConflictPreview | undefined;
  previewPending: boolean;
  previewError: unknown;
  writeBlocked: "stale" | "forbidden" | "failed" | null;
  selectedDecision: SyncConflictDecision | null;
  onSelectDecision: (decision: SyncConflictDecision) => void;
  onApply: (decision: SyncConflictDecision) => void;
  onNewPreview: () => void;
  onClose: () => void;
}>) {
  const { t, i18n } = useTranslation();
  const { conflict } = detail;
  const [confirmOpen, setConfirmOpen] = useState(false);
  const headingRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    headingRef.current?.focus();
  }, [conflict.id, conflict.observation_revision]);

  useEffect(() => {
    if (!selectedDecision || !preview?.allowed_decisions.includes(selectedDecision)) {
      setConfirmOpen(false);
    }
  }, [preview, selectedDecision]);

  const rows = detail.observation.map((field) => ({
    field,
    baseline: detail.baseline.find((entry) => entry.field === field.field),
  }));

  const allowed = preview?.allowed_decisions ?? [];
  const refused = preview?.refused_decisions ?? detail.refused_decisions;
  const unsupported = preview?.unsupportedDecision ?? detail.unsupportedDecision;
  const decisionsReady = Boolean(
    preview
    && !previewPending
    && !previewError
    && !unsupported
    && writeBlocked === null,
  );
  const selectedAllowed = selectedDecision !== null && allowed.includes(selectedDecision);
  const writeReady = decisionsReady && selectedAllowed;
  const selectedConsequence = selectedDecision ? t(DECISION_CONSEQUENCE[selectedDecision]) : "";

  return (
    <AlertDialog open={confirmOpen} onOpenChange={setConfirmOpen}>
    <div
      ref={headingRef}
      tabIndex={-1}
      role="region"
      aria-label={t("inventory.sync.discrepancy.selectedTitle")}
      className="min-w-0 outline-none"
    >
      <SurfaceCard>
        <SurfaceCardHeader
          headingLevel={3}
          title={t("inventory.sync.discrepancy.selectedTitle")}
          description={t(REASON_LABEL[conflict.reason] ?? "inventory.sync.discrepancy.reasonOther")}
          actions={(
            <Button size="sm" variant="ghost" onClick={onClose}>
              {t("inventory.sync.discrepancy.close")}
            </Button>
          )}
        />
        <SurfaceCardContent className="flex flex-col gap-4">
          <DefinitionGrid fields={[
            { label: t("inventory.sync.discrepancy.source"), value: conflict.provider_name || t("inventory.sync.sourceDetail.unknown") },
            { label: t("inventory.sync.discrepancy.sourceEntity"), value: (
              <span className="font-mono text-xs break-all">{conflict.source_entity}</span>
            ) },
            { label: t("inventory.sync.discrepancy.localObject"), value: (
              <span className="group/inspector-row inline-flex min-w-0 items-center gap-1">
                <span className="min-w-0 break-all font-mono text-xs text-muted-foreground">{conflict.local_id}</span>
                <InspectorCopyButton label={t("inventory.sync.discrepancy.localObject")} value={conflict.local_id} />
              </span>
            ) },
            { label: t("inventory.sync.discrepancy.observationRevision"), value: String(conflict.observation_revision) },
            { label: t("inventory.sync.discrepancy.detectedAt"), value: formatAbsoluteTime(conflict.created_at, i18n.language) },
            { label: t("inventory.sync.discrepancy.mapping"), value: detail.active_mapping ? (
              <span className="font-mono text-xs break-all">{detail.active_mapping}</span>
            ) : t("inventory.sync.sourceDetail.unknown") },
            { label: t("inventory.sync.discrepancy.binding"), value: detail.bindingExists
              ? t("inventory.sync.discrepancy.bindingPresent")
              : t("inventory.sync.discrepancy.bindingAbsent") },
            ...(detail.externalId ? [{
              label: t("inventory.sync.discrepancy.externalId"),
              value: (
                <span className="group/inspector-row inline-flex min-w-0 items-center gap-1">
                  <span className="min-w-0 break-all font-mono text-xs text-muted-foreground">{detail.externalId}</span>
                  <InspectorCopyButton label={t("inventory.sync.discrepancy.externalId")} value={detail.externalId} />
                </span>
              ),
            }] : []),
            { label: t("inventory.sync.discrepancy.run"), value: t("inventory.sync.discrepancy.runNotRecorded") },
          ]} />

          <div className="flex flex-col gap-2">
            <div className="flex flex-wrap items-center gap-2">
              <h4 className="text-sm font-semibold text-foreground">{t("inventory.sync.discrepancy.fieldsTitle")}</h4>
              <StatusChip
                status={conflict.resolved ? "positive" : "warning"}
                label={t(conflict.resolved ? "inventory.sync.discrepancy.resolved" : "inventory.sync.discrepancy.unresolved")}
              />
            </div>
            {rows.length === 0 ? (
              <p className="text-sm text-muted-foreground">{t("inventory.sync.discrepancy.fieldsEmpty")}</p>
            ) : (
              <div className="flex min-w-0 flex-col">
                {rows.map(({ field, baseline }) => {
                  const masked = field.masked || Boolean(baseline?.masked);
                  const sides = [
                    { label: t("inventory.sync.discrepancy.baseLocalColumn"), present: baseline?.localPresent ?? null, value: baseline?.local, masked },
                    { label: t("inventory.sync.discrepancy.baseRemoteColumn"), present: baseline?.remotePresent ?? null, value: baseline?.remote, masked },
                    { label: t("inventory.sync.discrepancy.localColumn"), present: field.localPresent, value: field.local, masked, baselinePresent: baseline?.localPresent ?? null },
                    { label: t("inventory.sync.discrepancy.remoteColumn"), present: field.remotePresent, value: field.remote, masked, baselinePresent: baseline?.remotePresent ?? null },
                  ];
                  return (
                    <section key={field.field} aria-label={field.field} className="min-w-0 border-b border-border/60 py-3">
                      <h5 className="break-all font-mono text-xs text-foreground">{field.field}</h5>
                      <dl className="mt-2 grid min-w-0 grid-cols-1 gap-3 sm:grid-cols-2">
                        {sides.map((side) => (
                          <div key={side.label} className="min-w-0">
                            <dt className="text-xs font-medium text-muted-foreground">{side.label}</dt>
                            <dd className="mt-1 min-w-0">
                              <FieldSide {...side} label={`${field.field} ${side.label}`} />
                            </dd>
                          </div>
                        ))}
                      </dl>
                    </section>
                  );
                })}
              </div>
            )}
            <p className="text-xs leading-relaxed text-muted-foreground">{t("inventory.sync.discrepancy.fieldLegend")}</p>
          </div>

          {conflict.resolved ? (
            <div className="rounded-md border border-border px-3 py-2">
              <p className="text-sm text-foreground">{t("inventory.sync.discrepancy.resolvedNotice")}</p>
            </div>
          ) : (
            <div className="flex flex-col gap-3 rounded-md border border-border px-3 py-3">
              <h4 className="text-sm font-semibold text-foreground">{t("inventory.sync.discrepancy.decisionsTitle")}</h4>
              <p className="text-sm text-muted-foreground">{t("inventory.sync.discrepancy.decisionsDescription")}</p>
              {previewPending ? (
                <p role="status" className="text-sm text-muted-foreground">{t("inventory.sync.discrepancy.decisionsPending")}</p>
              ) : previewError ? (
                <div className="flex flex-col gap-2">
                  <p role="status" className="text-sm text-muted-foreground">
                    {t(isForbidden(previewError)
                      ? "inventory.sync.discrepancy.decisionsDenied"
                      : "inventory.sync.discrepancy.decisionsLoadFailed")}
                  </p>
                  <Button size="sm" variant="outline" onClick={onNewPreview} className="self-start">
                    {t("inventory.sync.discrepancy.newPreview")}
                  </Button>
                </div>
              ) : unsupported ? (
                <p role="status" className="text-sm text-muted-foreground">{t("inventory.sync.discrepancy.decisionsUnsupported")}</p>
              ) : allowed.length === 0 ? (
                <p className="text-sm text-muted-foreground">{t("inventory.sync.discrepancy.decisionsNone")}</p>
              ) : (
                <RadioGroup
                  value={selectedDecision ?? ""}
                  onValueChange={(value) => onSelectDecision(value as SyncConflictDecision)}
                  disabled={!decisionsReady}
                  aria-label={t("inventory.sync.discrepancy.decisionsTitle")}
                >
                  {allowed.map((decision) => (
                    <div key={decision} className="flex flex-col gap-1">
                      <div className="flex items-start gap-2">
                        <RadioGroupItem value={decision} id={`conflict-decision-${decision}`} className="mt-0.5" />
                        <label htmlFor={`conflict-decision-${decision}`} className="text-sm font-medium text-foreground">
                          {t(DECISION_LABEL[decision])}
                        </label>
                      </div>
                      <p className="pl-6 text-xs leading-relaxed text-muted-foreground">
                        {t(DECISION_CONSEQUENCE[decision])}
                      </p>
                    </div>
                  ))}
                </RadioGroup>
              )}
              {writeBlocked && (
                <p role="status" className="text-sm text-muted-foreground">
                  {t(writeBlocked === "stale"
                    ? "inventory.sync.discrepancy.stale"
                    : writeBlocked === "forbidden"
                      ? "inventory.sync.discrepancy.forbidden"
                      : "inventory.sync.discrepancy.applyFailed")}
                </p>
              )}
              {writeBlocked && (
                <Button size="sm" variant="outline" onClick={onNewPreview} className="self-start">
                  {t("inventory.sync.discrepancy.newPreview")}
                </Button>
              )}
              <div className="flex flex-wrap items-center gap-2">
                <AlertDialogTrigger asChild>
                  <Button
                    size="sm"
                    variant={selectedDecision === "unlink" ? "destructive" : "default"}
                    disabled={!writeReady || selectedDecision === null}
                  >
                    {t("inventory.sync.discrepancy.apply")}
                  </Button>
                </AlertDialogTrigger>
              </div>
              <DecisionRefusals refusals={refused} />
            </div>
          )}
        </SurfaceCardContent>
      </SurfaceCard>

        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{t("inventory.sync.discrepancy.applyConfirmTitle")}</AlertDialogTitle>
            <AlertDialogDescription>
              {selectedConsequence} {t("inventory.sync.discrepancy.applyConfirmDescription")}
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>{t("inventory.sync.discrepancy.cancel")}</AlertDialogCancel>
            <AlertDialogAction
              className={selectedDecision === "unlink" ? "bg-destructive text-destructive-foreground hover:bg-destructive/90" : undefined}
              onClick={() => {
                if (selectedDecision && allowed.includes(selectedDecision)) onApply(selectedDecision);
              }}
            >
              {t("inventory.sync.discrepancy.apply")}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
    </div>
    </AlertDialog>
  );
}

export default function SyncSourceDiscrepancies({ providerId }: Readonly<{ providerId: string }>) {
  const { t, i18n } = useTranslation();
  const { scopeKey } = usePermissions();
  const queryClient = useQueryClient();
  const [searchParams, setSearchParams] = useSearchParams();
  const [resolvedFilter, setResolvedFilter] = useState(false);
  const [previewEpoch, setPreviewEpoch] = useState(0);
  const [decisionState, setDecisionState] = useState<{
    activationKey: string;
    conflictId: string;
    decision: SyncConflictDecision | null;
    blocked: "stale" | "forbidden" | "failed" | null;
    blockedAt: number;
    result: DecisionOutcome | null;
  } | null>(null);
  const rowRefs = useRef(new Map<string, HTMLButtonElement>());
  const focusRowRef = useRef<string | null>(null);

  const rawSelected = searchParams.get(SYNC_CONFLICT_PARAM);
  const selectedId = rawSelected && isSyncId(rawSelected) ? rawSelected : null;
  const conflictKeyPrefix = ["sync", "conflict", providerId] as const;
  const previewKeyPrefix = ["sync", "conflict-preview", providerId] as const;
  // The same conflict id can be entered again after another selection. Bind
  // command state to this activation, not to reusable history keyed by id alone.
  const selectionSignature = `${providerId}\u0000${scopeKey ?? ""}\u0000${selectedId ?? ""}`;
  const activationSequence = useRef(0);
  const activationRef = useRef({ signature: "", key: "" });
  if (activationRef.current.signature !== selectionSignature) {
    activationSequence.current += 1;
    activationRef.current = {
      signature: selectionSignature,
      key: `${selectionSignature}\u0000${activationSequence.current}`,
    };
  }
  const activationKey = activationRef.current.key;

  const select = (id: string | null) => {
    const next = new URLSearchParams(searchParams);
    if (id) next.set(SYNC_CONFLICT_PARAM, id);
    else next.delete(SYNC_CONFLICT_PARAM);
    setSearchParams(next);
  };

  const closeDetail = () => {
    focusRowRef.current = selectedId;
    select(null);
  };

  useEffect(() => {
    if (!selectedId && focusRowRef.current) {
      rowRefs.current.get(focusRowRef.current)?.focus();
      focusRowRef.current = null;
    }
  }, [selectedId]);

  // The server derives the durable domain from this transport and applies the
  // caller's typed object visibility before it projects or paginates.
  const conflictListKey = useMemo(
    () => ["sync", "conflicts", providerId, resolvedFilter, scopeKey] as const,
    [providerId, resolvedFilter, scopeKey],
  );
  const conflicts = useInfiniteQuery({
    queryKey: conflictListKey,
    queryFn: ({ pageParam, signal }) => listSyncConflicts({
      providerId,
      resolved: resolvedFilter,
      limit: CONFLICT_PAGE_SIZE,
      offset: pageParam,
    }, signal),
    initialPageParam: 0,
    getNextPageParam: (lastPage, _pages, lastOffset) => (
      lastPage.length === CONFLICT_PAGE_SIZE ? lastOffset + lastPage.length : undefined
    ),
    enabled: providerId.length > 0,
    retry: false,
  });

  const detailQuery = useQuery({
    queryKey: [...conflictKeyPrefix, activationKey],
    queryFn: ({ signal }) => getSyncConflict(providerId, selectedId ?? "", signal),
    enabled: Boolean(selectedId),
    retry: false,
    staleTime: 0,
    refetchOnMount: "always",
  });
  const detailChecking = detailQuery.fetchStatus !== "idle";
  const detailError = Boolean(selectedId) && detailQuery.isError && !detailChecking;
  const detailPending = Boolean(selectedId) && !detailError
    && (detailQuery.isPending || detailChecking || !detailQuery.isFetchedAfterMount);
  const detail = Boolean(selectedId) && detailQuery.isSuccess && !detailPending
    ? detailQuery.data
    : undefined;

  const deniedSelection = detailError && detailQuery.isFetchedAfterMount
    && (isForbidden(detailQuery.error) || isCanonicalNotFound(detailQuery.error))
    ? selectedId
    : null;

  useEffect(() => {
    if (!deniedSelection) return;
    const list = queryClient.getQueryState<InfiniteData<SyncConflictSummary[]>>(conflictListKey);
    if (list && (list.fetchStatus !== "idle"
      || list.data?.pages.some((page) => page.some((row) => row.id === deniedSelection)))) {
      // An in-flight page started before the denial must not refill the cache.
      void queryClient.resetQueries({ queryKey: conflictListKey, exact: true });
    }
  }, [conflictListKey, deniedSelection, queryClient]);

  const rows = useMemo(() => {
    const seen = new Set<string>();
    const list: SyncConflictSummary[] = [];
    for (const page of conflicts.data?.pages ?? []) {
      for (const row of page) {
        if (row.id === deniedSelection || seen.has(row.id)) continue;
        seen.add(row.id);
        list.push(row);
      }
    }
    return list;
  }, [conflicts.data, deniedSelection]);

  const previewQuery = useQuery({
    queryKey: [
      ...previewKeyPrefix, activationKey, previewEpoch,
      detail?.conflict.observation_revision ?? -1,
      detail?.conflict.mapping_fingerprint ?? "",
    ],
    queryFn: ({ signal }) => previewSyncConflict(providerId, selectedId ?? "", signal),
    enabled: Boolean(selectedId) && Boolean(detail) && detail?.conflict.resolved === false,
    retry: false,
    staleTime: 0,
    refetchOnMount: "always",
  });
  const previewChecking = previewQuery.fetchStatus !== "idle";
  const previewError = previewQuery.isError && !previewChecking ? previewQuery.error : null;
  const previewPending = Boolean(detail) && detail?.conflict.resolved === false
    && !previewError
    && (previewQuery.isPending || previewChecking || !previewQuery.isFetchedAfterMount);
  const confirmedPreview = previewQuery.isSuccess && !previewPending ? previewQuery.data : undefined;

  const activeState = decisionState?.activationKey === activationKey ? decisionState : null;
  const selectedDecision = activeState?.decision ?? null;
  const result = activeState?.result ?? null;
  // A hold lifts only after a preview fetched after it succeeded. Deriving the
  // comparison keeps the hold closed without an effect that clears state.
  const writeBlocked = activeState?.blocked && previewQuery.dataUpdatedAt <= activeState.blockedAt
    ? activeState.blocked
    : null;

  const updateDecisionState = (ownerActivation: string, patch: Partial<{
    decision: SyncConflictDecision | null;
    blocked: "stale" | "forbidden" | "failed" | null;
    blockedAt: number;
    result: DecisionOutcome | null;
  }>) => {
    if (activationRef.current.key !== ownerActivation) return;
    setDecisionState((previous) => {
      const base = previous && previous.activationKey === ownerActivation
        ? previous
        : { activationKey: ownerActivation, conflictId: selectedId ?? "", decision: null, blocked: null, blockedAt: 0, result: null };
      return { ...base, ...patch };
    });
  };

  // A fresh preview is the authority for what may be applied now. Clear a
  // selection the server no longer allows instead of resurrecting it later.
  useEffect(() => {
    if (!confirmedPreview || !selectedDecision) return;
    if (confirmedPreview.allowed_decisions.includes(selectedDecision)) return;
    setDecisionState((previous) => (
      previous && previous.activationKey === activationKey
        ? { ...previous, decision: null }
        : previous
    ));
  }, [activationKey, confirmedPreview, selectedDecision]);

  const decide = useMutation({
    mutationFn: (request: Parameters<typeof decideSyncConflict>[2]) => (
      decideSyncConflict(providerId, selectedId ?? "", request)
    ),
  });

  const applyDecision = async (decision: SyncConflictDecision) => {
    const ownerActivation = activationKey;
    if (!selectedId
      || !confirmedPreview
      || decision !== selectedDecision
      || writeBlocked !== null
      || confirmedPreview.unsupportedDecision
      || !confirmedPreview.allowed_decisions.includes(decision)
      || decide.isPending) return;
    try {
      const receipt = await decide.mutateAsync({
        command_id: crypto.randomUUID(),
        decision,
        expected_revision: confirmedPreview.observation_revision,
        expected_fingerprint: confirmedPreview.mapping_fingerprint,
        preview_token: confirmedPreview.preview_token,
      });
      if (activationRef.current.key === ownerActivation) {
        const { outcome } = receipt;
        updateDecisionState(ownerActivation, {
          decision: null,
          blocked: null,
          blockedAt: 0,
          result: outcome === "applied" || outcome === "queued" ? outcome : "refused",
        });
      }
      // The command can change server state after its panel has closed.
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: ["sync", "conflicts"] }),
        queryClient.invalidateQueries({ queryKey: conflictKeyPrefix }),
        queryClient.invalidateQueries({ queryKey: previewKeyPrefix }),
      ]);
    } catch (error) {
      if (activationRef.current.key !== ownerActivation) return;
      const status = statusOf(error);
      const blocked = status === 409 ? "stale" : status === 401 || status === 403 ? "forbidden" : "failed";
      updateDecisionState(ownerActivation, { blocked, blockedAt: Date.now(), result: null });
      // Re-read the conflict and ask for a fresh preview; the hold stays until it succeeds.
      await queryClient.invalidateQueries({ queryKey: conflictKeyPrefix });
      if (activationRef.current.key === ownerActivation) {
        setPreviewEpoch((epoch) => epoch + 1);
      }
    }
  };

  const refreshPreview = () => {
    const ownerActivation = activationKey;
    void (async () => {
      const fresh = await detailQuery.refetch();
      if (fresh.isSuccess && activationRef.current.key === ownerActivation) {
        setPreviewEpoch((epoch) => epoch + 1);
      }
    })();
  };

  const changeFilter = (next: boolean) => {
    if (resolvedFilter === next) return;
    setResolvedFilter(next);
    if (selectedId) select(null);
  };

  let content: React.ReactNode;
  if (conflicts.isPending) {
    content = <PageState kind="loading" />;
  } else if (conflicts.isError) {
    const forbidden = isForbidden(conflicts.error);
    const missing = isCanonicalNotFound(conflicts.error);
    content = (
      <PageState
        kind="error"
        title={t(forbidden
          ? "inventory.sync.discrepancy.readForbidden"
          : missing
            ? "inventory.sync.discrepancy.notFound"
            : "inventory.sync.discrepancy.loadFailed")}
        description={missing ? t("inventory.sync.discrepancy.notFoundDescription") : undefined}
        action={forbidden ? undefined : (
          <Button variant="outline" onClick={() => void conflicts.refetch()}>{t("retry")}</Button>
        )}
      />
    );
  } else if (rows.length === 0) {
    content = (
      <EmptyState
        icon={Inbox}
        title={t("inventory.sync.discrepancy.emptyTitle")}
        description={t("inventory.sync.discrepancy.emptyDescription")}
      />
    );
  } else {
    content = (
      <div className="flex flex-col gap-3">
        <ul className="flex flex-col gap-2">
          {rows.map((row) => {
            const active = row.id === selectedId;
            return (
              <li key={row.id}>
                <button
                  type="button"
                  ref={(node) => {
                    if (node) rowRefs.current.set(row.id, node);
                    else rowRefs.current.delete(row.id);
                  }}
                  aria-current={active ? "true" : undefined}
                  onClick={() => select(row.id)}
                  className={cn(
                    "flex w-full flex-col gap-1 rounded-md border border-border px-3 py-2 text-left transition-colors",
                    "hover:border-primary/40 hover:bg-surface-2 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2",
                    active && "selection-ring",
                  )}
                >
                  <span className="flex flex-wrap items-center gap-2">
                    <span className="min-w-0 break-all font-mono text-xs text-foreground">{row.source_entity}</span>
                    <StatusChip
                      status={row.resolved ? "positive" : "warning"}
                      label={t(row.resolved ? "inventory.sync.discrepancy.resolved" : "inventory.sync.discrepancy.unresolved")}
                    />
                  </span>
                  <span className="text-sm text-foreground">
                    {t(REASON_LABEL[row.reason] ?? "inventory.sync.discrepancy.reasonOther")}
                  </span>
                  <span className="text-xs text-muted-foreground">
                    {formatAbsoluteTime(row.created_at, i18n.language)}
                    {" · "}
                    {t("inventory.sync.discrepancy.observationRevisionValue", { revision: row.observation_revision })}
                  </span>
                </button>
              </li>
            );
          })}
        </ul>
        {conflicts.hasNextPage && (
          <Button
            size="sm"
            variant="outline"
            className="self-start"
            disabled={conflicts.isFetchingNextPage}
            onClick={() => void conflicts.fetchNextPage()}
          >
            {t("inventory.sync.discrepancy.loadMore")}
          </Button>
        )}
      </div>
    );
  }

  const detailContent = (() => {
    if (!selectedId) {
      return (
        <div className="flex min-h-40 items-center justify-center rounded-lg border border-dashed border-border px-4 py-8">
          <p className="max-w-prose text-center text-sm text-muted-foreground">
            {t("inventory.sync.discrepancy.selectHint")}
          </p>
        </div>
      );
    }
    if (detailPending) return <PageState kind="loading" />;
    if (detailError) {
      return (
        <PageState
          kind="error"
          title={t(isCanonicalNotFound(detailQuery.error)
            ? "inventory.sync.discrepancy.notFound"
            : isForbidden(detailQuery.error)
              ? "inventory.sync.discrepancy.readForbidden"
              : "inventory.sync.discrepancy.loadFailed")}
          action={<Button variant="outline" onClick={closeDetail}>{t("inventory.sync.discrepancy.close")}</Button>}
        />
      );
    }
    if (!detail) {
      return (
        <PageState
          kind="error"
          title={t("inventory.sync.discrepancy.notFound")}
          description={t("inventory.sync.discrepancy.notFoundDescription")}
          action={<Button variant="outline" onClick={closeDetail}>{t("inventory.sync.discrepancy.close")}</Button>}
        />
      );
    }
    return (
      <ConflictDetailPanel
        key={detail.conflict.id}
        detail={detail}
        preview={confirmedPreview}
        previewPending={previewPending}
        previewError={previewError}
        writeBlocked={writeBlocked}
        selectedDecision={selectedDecision}
        onSelectDecision={(decision) => {
          if (selectedId) updateDecisionState(activationKey, { decision });
        }}
        onApply={(decision) => void applyDecision(decision)}
        onNewPreview={refreshPreview}
        onClose={closeDetail}
      />
    );
  })();

  return (
    <div className="grid min-w-0 gap-4 xl:grid-cols-[minmax(0,2fr)_minmax(0,3fr)]">
      <SurfaceCard className="min-w-0">
        <SurfaceCardHeader
          title={t("inventory.sync.discrepancy.title")}
          description={t("inventory.sync.discrepancy.description")}
          actions={(
            <div className="flex flex-wrap items-center gap-2">
              <Button
                size="sm"
                variant={resolvedFilter ? "outline" : "secondary"}
                aria-pressed={!resolvedFilter}
                onClick={() => changeFilter(false)}
              >
                {t("inventory.sync.discrepancy.activeFilter")}
              </Button>
              <Button
                size="sm"
                variant={resolvedFilter ? "secondary" : "outline"}
                aria-pressed={resolvedFilter}
                onClick={() => changeFilter(true)}
              >
                {t("inventory.sync.discrepancy.resolvedFilter")}
              </Button>
              <Button
                size="sm"
                variant="ghost"
                disabled={conflicts.isFetching}
                onClick={() => void conflicts.refetch()}
              >
                {t("inventory.sync.discrepancy.refresh")}
              </Button>
            </div>
          )}
        />
        <SurfaceCardContent>{content}</SurfaceCardContent>
      </SurfaceCard>
      <div className="min-w-0">{detailContent}</div>
      {result && (
        <p role="status" className="text-sm text-muted-foreground xl:col-span-2">
          {t(DECISION_OUTCOME_LABEL[result])}
        </p>
      )}
    </div>
  );
}
