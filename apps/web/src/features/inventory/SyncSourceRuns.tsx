/* eslint-disable react-refresh/only-export-components -- the runs panel, its two shared run-value components and the run query identity are one owner; this only limits dev Fast Refresh, not production. */
import { queryOptions, useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Link, useLocation, useNavigate } from "react-router";
import type { ReactNode } from "react";

import { ApiError } from "@/shared/api/client";
import type { SyncJobStatus } from "@/shared/api/types";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { useTablePageSize } from "@/shared/hooks/useTablePageSize";
import { formatAbsoluteTime } from "@/shared/lib/format";
import { Button } from "@/shared/ui-primitives/button";
import DataTable, { type Column } from "@/shared/ui-shared/DataTable";
import DefinitionGrid, { type DefinitionGridField } from "@/shared/ui-shared/DefinitionGrid";
import { InspectorCopyButton } from "@/shared/ui-shared/InspectorAction";
import PageState from "@/shared/ui-shared/PageState";
import StatusChip from "@/shared/ui-shared/StatusChip";
import SurfaceCard, { SurfaceCardContent, SurfaceCardHeader } from "@/shared/ui-shared/SurfaceCard";
import { tablePageSizeOptions } from "@/shared/ui-shared/tableState";

import { getLatestSyncJob, getSyncJob, isCanonicalNotFound, listSyncJobs } from "./sync-api";
import { SYNC_RUN_PAGE_PARAM } from "./syncSections";
import type {
  SyncJobListRow,
  SyncRunCensus,
  SyncRunCoverage,
  SyncRunCoverageReason,
  SyncRunCoverageState,
  SyncRunDetail,
} from "./sync-api";

/**
 * Bounded latest-run read for one source.
 *
 * `scopeKey` is the authorization revision from `usePermissions`, so an entry
 * written for another principal or capability grid is never served here. The
 * `["sync", "latest-job"]` prefix the sync page invalidates still matches.
 */
export const latestSyncJobQuery = (providerId: string, scopeKey: string) =>
  queryOptions({
    queryKey: ["sync", "latest-job", providerId, scopeKey],
    queryFn: () => getLatestSyncJob(providerId),
    enabled: providerId.length > 0,
    retry: false,
  });

/** One addressed run; the by-id read includes the owning provider and coverage. */
export const syncRunQuery = (runId: string, scopeKey: string) =>
  queryOptions({
    queryKey: ["sync", "job", runId, scopeKey],
    queryFn: () => getSyncJob(runId),
    enabled: runId.length > 0,
    retry: false,
  });

export function syncRunHistoryKey(providerId: string) {
  return ["sync", "jobs", providerId] as const;
}

const MAX_HISTORY_PAGE_SIZE = 100;

type Translate = ReturnType<typeof useTranslation>["t"];

const RUN_STATUS_TONE: Record<SyncJobStatus, "neutral" | "info" | "positive" | "negative"> = {
  queued: "neutral",
  running: "info",
  completed: "positive",
  failed: "negative",
};

const RUN_STATUS_LABEL: Record<SyncJobStatus, string> = {
  queued: "inventory.sync.jobStatusQueued",
  running: "inventory.sync.jobStatusRunning",
  completed: "inventory.sync.jobStatusCompleted",
  failed: "inventory.sync.jobStatusFailed",
};

/** One run phase chip, shared so no surface invents its own status tone. */
export function SyncRunStatus({ status }: { status: SyncJobStatus }) {
  const { t } = useTranslation();
  return <StatusChip status={RUN_STATUS_TONE[status]} label={t(RUN_STATUS_LABEL[status])} />;
}

const COVERAGE_TONE: Record<SyncRunCoverageState, "neutral" | "positive" | "warning"> = {
  complete: "positive",
  partial: "warning",
  // `unknown` is a reported state, not a failure and not an absence of data, so
  // it never borrows the error tone.
  unknown: "neutral",
};

const COVERAGE_LABEL: Record<SyncRunCoverageState, string> = {
  complete: "inventory.sync.runCoverageComplete",
  partial: "inventory.sync.runCoveragePartial",
  unknown: "inventory.sync.runCoverageUnknown",
};

const COVERAGE_REASON_LABEL: Record<SyncRunCoverageReason, string> = {
  optional_namespace_withheld: "inventory.sync.runCoverageReasonOptionalNamespaceWithheld",
  read_not_completed: "inventory.sync.runCoverageReasonReadNotCompleted",
  access_denied: "inventory.sync.runCoverageReasonAccessDenied",
  offline_or_unverified_receipt: "inventory.sync.runCoverageReasonOfflineOrUnverifiedReceipt",
  traversal_receipt_missing: "inventory.sync.runCoverageReasonTraversalReceiptMissing",
};

/**
 * One run's read completeness, shared with every surface that shows coverage.
 *
 * A run that reported no coverage at all stays "not reported": it is not
 * rendered as `unknown`, as `complete`, or as a zero count.
 */
export function SyncRunCoverageValue({ coverage }: { coverage?: SyncRunCoverage | null }) {
  const { t } = useTranslation();
  if (!coverage) {
    return <span data-coverage-state="not-reported">{t("inventory.sync.runCoverageNotReported")}</span>;
  }
  return (
    <span
      className="flex flex-wrap items-center gap-2"
      data-coverage-state={coverage.state}
      data-coverage-reasons={coverage.reasons.join(" ")}
    >
      <StatusChip status={COVERAGE_TONE[coverage.state]} label={t(COVERAGE_LABEL[coverage.state])} />
      {coverage.reasons.length > 0 && (
        <span className="text-sm font-normal text-muted-foreground">
          {coverage.reasons.map((reason) => t(COVERAGE_REASON_LABEL[reason])).join(" · ")}
        </span>
      )}
    </span>
  );
}

export function SyncRunCensusValue({ census, runHref, displayedRunId, showArea = false }: Readonly<{
  census?: SyncRunCensus;
  runHref: (id: string) => string;
  displayedRunId?: string;
  showArea?: boolean;
}>) {
  const { t, i18n } = useTranslation();
  if (census?.state !== "confirmed") {
    return <span>{t(census?.state === "none" ? "inventory.sync.runCensusNone" : "inventory.sync.sourceDetail.unknown")}</span>;
  }
  return (
    <span className="flex min-w-0 flex-col gap-1">
      <time dateTime={census.observedAt}>{formatAbsoluteTime(census.observedAt, i18n.resolvedLanguage ?? "en")}</time>
      {showArea && <span className="break-all font-mono text-xs text-muted-foreground">{census.mappingVersion}</span>}
      {census.runId.toLowerCase() === displayedRunId?.toLowerCase() ? (
        <span>{t("inventory.sync.runCensusThisRun")}</span>
      ) : (
        <Button asChild variant="link" className="h-auto w-fit max-w-full whitespace-normal p-0 text-left">
          <Link to={runHref(census.runId)}>{t("inventory.sync.runCensusOpenRun")}</Link>
        </Button>
      )}
    </span>
  );
}

const RUN_COUNTER_KEYS = [
  { key: "extracted", label: "inventory.sync.runEntitiesExtracted" },
  { key: "committed", label: "inventory.sync.runEntitiesCommitted" },
  { key: "tag_memberships_committed", label: "inventory.sync.runTagMembershipsCommitted" },
] as const;

function runFields(
  run: SyncRunDetail,
  t: Translate,
  locale: string,
  runHref: (id: string) => string,
): DefinitionGridField[] {
  const idLabel = t("inventory.sync.runId");
  return [
    { label: idLabel, value: (
      <span className="group/inspector-row inline-flex min-w-0 items-center gap-1">
        <span className="min-w-0 break-all font-mono text-xs text-muted-foreground">{run.id}</span>
        <InspectorCopyButton label={idLabel} value={run.id} />
      </span>
    ) },
    ...(run.mappingVersion ? [{ label: t("inventory.sync.runMappingVersion"), value: run.mappingVersion }] : []),
    { label: t("status"), value: <SyncRunStatus status={run.status} /> },
    { label: t("inventory.sync.runCoverage"), value: <SyncRunCoverageValue coverage={run.coverage} /> },
    { label: t("inventory.sync.runCensus"), value: <SyncRunCensusValue census={run.census} runHref={runHref} displayedRunId={run.id} /> },
    { label: t("inventory.sync.runStartedAt"), value: formatAbsoluteTime(run.startedAt, locale) },
    { label: t("inventory.sync.runFinishedAt"), value: formatAbsoluteTime(run.finishedAt, locale) },
    ...RUN_COUNTER_KEYS.map(({ key, label }) => {
      const count = run.stats[key];
      // Only a number the wire actually carried is printed — a real 0 included;
      // a missing counter is never shown as 0.
      return { label: t(label), value: typeof count === "number" && Number.isSafeInteger(count) && count >= 0 ? String(count) : "—" };
    }),
  ];
}

type RunViewState =
  | "pending"
  | "empty"
  | "ready"
  | "denied"
  | "not-found"
  | "failed"
  | "provider-mismatch";

/**
 * The state a run read is in, from the query alone.
 *
 * A failed refetch renders its own state even though React Query may still hold
 * the previous page in `data`: an unmarked cached run is never presented as
 * current, and 401/403/404 never fall back to it. A 404 counts as "not found"
 * only with the API's canonical envelope — a bare 404 means this runtime has no
 * such route, which is a failure, not a missing run.
 */
function readState({
  isPending,
  isError,
  error,
  hasData,
}: {
  isPending: boolean;
  isError: boolean;
  error: unknown;
  hasData: boolean;
}): Exclude<RunViewState, "provider-mismatch"> {
  if (isPending) return "pending";
  if (isError) {
    const status = error instanceof ApiError ? error.status : undefined;
    if (status === 403 || status === 401) return "denied";
    return isCanonicalNotFound(error) ? "not-found" : "failed";
  }
  return hasData ? "ready" : "empty";
}

/** Read failure inside the panel: the API's own message is never rendered. */
function RunLoadFailure({ state, onRetry, history = false }: {
  state: RunViewState;
  onRetry: () => void;
  history?: boolean;
}) {
  const { t } = useTranslation();
  if (state === "denied") {
    return <PageState kind="error" title={t("inventory.sync.runDenied")} />;
  }
  if (state === "not-found") {
    return (
      <PageState
        kind="error"
        title={t(history ? "inventory.sync.sourceDetail.notFound" : "inventory.sync.runNotFound")}
        description={history ? undefined : t("inventory.sync.runNotFoundDescription")}
      />
    );
  }
  return (
    <PageState
      kind="error"
      title={t(history ? "inventory.sync.runHistoryLoadFailed" : "inventory.sync.runLoadFailed")}
      action={
        <Button size="sm" variant="outline" onClick={onRetry}>
          {t("retry")}
        </Button>
      }
    />
  );
}

type HistoryRow = SyncJobListRow & { position: number };

function SyncRunHistory({
  providerId,
  runHref,
  scopeKey,
}: {
  providerId: string;
  runHref: (id: string) => string;
  scopeKey: string;
}) {
  const { t, i18n } = useTranslation();
  const location = useLocation();
  const navigate = useNavigate();
  const locale = i18n.resolvedLanguage ?? "en";
  const pageSizeSetting = useTablePageSize();
  const pageSize = Math.min(pageSizeSetting.value, MAX_HISTORY_PAGE_SIZE);
  const pageParam = new URLSearchParams(location.search).get(SYNC_RUN_PAGE_PARAM);
  const requestedPage = pageParam && /^\d+$/.test(pageParam) ? Number(pageParam) - 1 : 0;
  const page = requestedPage >= 0 && Number.isSafeInteger(requestedPage * pageSize) ? requestedPage : 0;
  const offset = page * pageSize;
  const query = useQuery({
    queryKey: [...syncRunHistoryKey(providerId), scopeKey, pageSize, offset],
    queryFn: () => listSyncJobs(providerId, pageSize, offset),
    retry: false,
  });
  const history = query.data;
  const read = readState({
    isPending: query.isPending,
    isError: query.isError,
    error: query.error,
    hasData: history != null && history.total > 0,
  });
  const state = read === "ready" && history?.items.length === 0 ? "empty-page" : read;
  const navigatePage = (next: number, replace = false) => {
    const search = new URLSearchParams(location.search);
    if (next > 0) search.set(SYNC_RUN_PAGE_PARAM, String(next + 1));
    else search.delete(SYNC_RUN_PAGE_PARAM);
    void navigate({ pathname: location.pathname, search: search.toString(), hash: location.hash }, { replace });
  };

  let body: ReactNode;
  if (state === "pending") {
    body = <PageState kind="loading" title={t("inventory.sync.runLoading")} />;
  } else if (state === "empty") {
    body = (
      <PageState
        kind="empty"
        title={t("inventory.sync.runNone")}
        description={t("inventory.sync.runNoneDescription")}
      />
    );
  } else if (state === "empty-page" && history) {
    body = (
      <PageState
        kind="empty"
        title={t("inventory.sync.runHistoryEmptyPage")}
        description={t("inventory.sync.runHistoryTotal", { count: history.total })}
        action={<Button variant="outline" onClick={() => navigatePage(Math.ceil(history.total / history.limit) - 1)}>
          {t("inventory.sync.runHistoryLastPage")}
        </Button>}
      />
    );
  } else if (state === "ready" && history) {
    const columns: Column<HistoryRow>[] = [
      { key: "position", label: "#", sortable: false, render: (row) => (
        <Button variant="link" size="sm" asChild>
          <Link to={runHref(row.id)} aria-label={t("inventory.sync.runOpenPosition", { number: row.position })}>
            {row.position}
          </Link>
        </Button>
      ) },
      { key: "status", label: t("status"), sortable: false, render: ({ status }) => <SyncRunStatus status={status} /> },
      { key: "startedAt", label: t("inventory.sync.runStartedAt"), sortable: false, render: ({ startedAt }) => formatAbsoluteTime(startedAt, locale) },
      { key: "finishedAt", label: t("inventory.sync.runFinishedAt"), sortable: false, render: ({ finishedAt }) => formatAbsoluteTime(finishedAt, locale) },
    ];
    body = <DataTable
      columns={columns}
      data={history.items.map((item, index) => ({ ...item, position: history.offset + index + 1 }))}
      getRowKey={(row) => row.id}
      pagination={{
        page,
        pageSize: history.limit,
        pageSizeOptions: tablePageSizeOptions(history.limit).filter((size) => size <= MAX_HISTORY_PAGE_SIZE),
        total: history.total,
        onPageChange: navigatePage,
        onPageSizeChange: (size) => {
          pageSizeSetting.setValue(size);
          navigatePage(0, true);
        },
      }}
    />;
  } else {
    body = <RunLoadFailure history state={read} onRetry={() => void query.refetch()} />;
  }

  return (
    <section aria-label={t("inventory.sync.runsTitle")} data-slot="sync-source-runs" data-run-state={state} className="min-w-0">
      {body}
    </section>
  );
}

function SelectedSyncRun({
  providerId,
  runId,
  runHref,
  runsHref,
  scopeKey,
}: {
  providerId: string;
  runId: string;
  runHref: (id: string) => string;
  runsHref: string;
  scopeKey: string;
}) {
  const { t, i18n } = useTranslation();
  const locale = i18n.resolvedLanguage ?? "en";
  const query = useQuery(syncRunQuery(runId, scopeKey));
  const run = query.data;
  const read = readState({
    isPending: query.isPending,
    isError: query.isError,
    error: query.error,
    hasData: run != null,
  });
  // The by-id read names its owning provider; a run addressed from another
  // source page is not displayed, so a mistyped or copied id cannot expose a
  // different source's run.
  const state: RunViewState =
    read === "ready" && run != null && run.providerId !== providerId
      ? "provider-mismatch"
      : read;

  let body: ReactNode;
  if (state === "pending") {
    body = <PageState kind="loading" title={t("inventory.sync.runLoading")} />;
  } else if (state === "provider-mismatch") {
    body = (
      <PageState
        kind="error"
        title={t("inventory.sync.runProviderMismatch")}
        description={t("inventory.sync.runProviderMismatchDescription")}
      />
    );
  } else if (state === "ready" && run != null) {
    body = <DefinitionGrid fields={runFields(run, t, locale, runHref)} />;
  } else {
    body = <RunLoadFailure state={state} onRetry={() => void query.refetch()} />;
  }

  return (
    <SurfaceCard data-slot="sync-source-runs" data-run-state={state}>
      <SurfaceCardHeader
        title={t("inventory.sync.runTitle")}
        actions={
          <Button asChild size="sm" variant="ghost">
            <Link to={runsHref}>{t("inventory.sync.runsBack")}</Link>
          </Button>
        }
      />
      <SurfaceCardContent>{body}</SurfaceCardContent>
    </SurfaceCard>
  );
}

export interface SyncSourceRunsProps {
  providerId: string;
  /** Set when the route addresses one run; absent for the source's history. */
  runId?: string;
  /** Runs index of this source, shown as the back link of an addressed run. */
  runsHref: string;
  /** Builds the route of one run; the owning route lives outside this panel. */
  runHref: (id: string) => string;
}

export default function SyncSourceRuns({
  providerId,
  runId,
  runsHref,
  runHref,
}: SyncSourceRunsProps) {
  const { scopeKey } = usePermissions();
  return runId ? (
    <SelectedSyncRun providerId={providerId} runId={runId} runHref={runHref} runsHref={runsHref} scopeKey={scopeKey} />
  ) : (
    <SyncRunHistory providerId={providerId} runHref={runHref} scopeKey={scopeKey} />
  );
}
