import { useEffect, useId, useMemo, useRef, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import PageState from "@/shared/ui-shared/PageState";

import { cn } from "@/shared/lib/utils";
import {
  cancelPlaybookRun,
  cancelPlaybookRunGroup,
  getPlaybookRunGroup,
  getProjectRevision,
  type PlaybookRun,
} from "@/features/playbooks/api";
import {
  isTerminalStatus,
  isStopping,
  statusPhase,
  type RunPhase,
} from "@/features/playbooks/runPhase";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { type RunGroupOutputAggregateDisplay } from "./components/run-detail/RunOutputView";
import { RunEventsPanel } from "./components/run-detail/RunEventsPanel";
import { RunGroupEventsPanel } from "./components/run-detail/RunGroupEventsPanel";
import { RunRow } from "./components/run-detail/RunRow";
import { RunStatusBar } from "./components/run-detail/RunStatusBar";
import { RunTargetChip } from "./components/run-detail/RunTargetChip";
import { NativeRunConsole } from "./NativeRunConsole";
import { GitSourceFacts } from "./GitSourceSummary";
import { projectRevisionQueryKey } from "./projectFilesModel";
import { IS_DEMO } from "@/demo/env";
import { SYNTHETIC_RUN_GROUP_ID } from "@/demo/native-run-fixture";

/**
 * What the sheet is bound to:
 *   - `seed`: runs already in hand (post-launch `create_run_group` payload), so
 *     the list renders immediately while the group then refreshes via its own GET.
 *   - `group`: a run group from history — the group + its runs are fetched
 *     through `GET /playbooks/run-groups/{id}`.
 */
export type RunDetailTarget =
  | { kind: "seed"; runs: PlaybookRun[]; groupId?: string | null }
  | { kind: "group"; groupId: string };

export interface RunDetailPanelProps {
  target: RunDetailTarget | null;
  /** Run id from the canonical `?run=` row-selection parameter. */
  selectedRunId?: string | null;
  playbookName?: string | null;
  visible?: boolean;
  compact?: boolean;
  className?: string;
  onClose?: () => void;
}

/** How many targets to show before collapsing behind a "show all" toggle. */
const TARGET_VISIBLE_CAP = 24;
const RUN_GROUP_DETAIL_LIMIT = 50_000;
/** Stable empty seed list so the runs memo below has a referentially stable dep. */
const EMPTY_RUNS: PlaybookRun[] = [];
/** Page size for the run-group event fetch, owned by the accumulator that spends
 *  it; re-exported here so the panel's existing consumers keep one source. */
export { RUN_GROUP_EVENTS_PAGE } from "./components/run-detail/useAccumulatedRunGroupEvents";

// ---------------------------------------------------------------------------
// Elapsed timer — counts from a reference ISO timestamp, stops when not active
// ---------------------------------------------------------------------------

function useElapsedFrom(startIso: string | null | undefined, active: boolean) {
  const [elapsed, setElapsed] = useState(0);

  useEffect(() => {
    if (!active || !startIso) {
      return;
    }
    const origin = new Date(startIso).getTime();
    // Clamp at 0: server timestamps can be a few seconds ahead of the client
    // clock — a negative elapsed ("-7s") must never render.
    const tick = () => setElapsed(Math.max(0, Math.round((Date.now() - origin) / 1000)));
    tick();
    const id = setInterval(tick, 1000);
    return () => {
      clearInterval(id);
      // Reset elapsed when unmounting so it starts fresh next open.
      setElapsed(0);
    };
  }, [active, startIso]);

  return elapsed;
}

// ---------------------------------------------------------------------------
// RunDetailPanel — the shared run-result workspace panel
// ---------------------------------------------------------------------------

/**
 * Inline run-detail panel. It keeps the previous run behavior intact, but does
 * not own placement: Playbooks embeds it as a two-pane run workspace, while
 * Connections embeds it as a compact side rail or bottom dock.
 *
 * Header counters / phase / elapsed all derive from `groupQuery` in both seed
 * and group modes (the group id is always present post-launch), so they
 * automatically update to the terminal state without a manual refresh.
 */
export const RunDetailPanel = ({
  target,
  selectedRunId = null,
  playbookName,
  visible = true,
  compact = false,
  className,
  onClose,
}: RunDetailPanelProps) => {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const { can } = usePermissions();
  const titleId = useId();
  const descriptionId = useId();
  const panelActive = visible && target !== null;
  const canReadGroup = can("READ", "PLAYBOOK_RUN_GROUP");
  const canReadRun = can("READ", "PLAYBOOK_RUN");

  const groupId =
    target?.kind === "group" ? target.groupId : (target?.groupId ?? null);
  const canCancel = can("UPDATE", groupId ? "PLAYBOOK_RUN_GROUP" : "PLAYBOOK_RUN");

  // Group query — single source of truth for aggregate counters, phase and
  // runs list in both seed and group modes.
  const groupQuery = useQuery({
    queryKey: ["playbooks", "run-group", groupId],
    queryFn: () => getPlaybookRunGroup(groupId ?? "", RUN_GROUP_DETAIL_LIMIT),
    enabled: panelActive && groupId !== null && canReadGroup,
    refetchInterval: (query) => {
      const status = query.state.data?.run_group.status;
      return status && isTerminalStatus(status) ? false : 3000;
    },
  });

  // The run's immutable source. The launch spec froze one revision, so the
  // detail reads that revision only; the mutable project is never consulted as
  // a stand-in, nothing is fetched without the existing permission, and an
  // unknown source never claims a Git origin the run may not have.
  const runSource = groupQuery.data?.run_group.launch_spec
    ? { projectId: groupQuery.data.run_group.launch_spec.project_id, revisionId: groupQuery.data.run_group.launch_spec.revision_id }
    : null;
  const canReadRunSource = can("READ", "PLAYBOOK_PROJECT") && can("READ", "PLAYBOOK_PROJECT_REVISION");
  const runSourceQuery = useQuery({
    queryKey: projectRevisionQueryKey(runSource?.projectId ?? "", runSource?.revisionId ?? ""),
    queryFn: () => getProjectRevision(runSource!.projectId, runSource!.revisionId),
    enabled: panelActive && runSource !== null && canReadRunSource,
    staleTime: Infinity,
    retry: false,
  });
  const runRevision = runSourceQuery.data && runSource && runSourceQuery.data.project_id === runSource.projectId && runSourceQuery.data.revision_id === runSource.revisionId ? runSourceQuery.data : undefined;
  const runCommit = runRevision?.source_commit_oid ?? null;
  // `restricted` wins over any retained cache: revoking project/revision READ
  // must mask cached commit/sync detail on the same component, and the existing
  // permission owner already prevents the fetch. `git` is a healthy readable
  // Git revision; `unreadable` is a failed read of the revision the spec names.
  // A manual revision (no commit, no error) renders nothing.
  const runSourceView: "git" | "restricted" | "unreadable" | null =
    runSource === null
      ? null
      : !canReadRunSource
      ? "restricted"
      : runCommit !== null
      ? "git"
      : runSourceQuery.isError
      ? "unreadable"
      : null;

  // Runs list: live group data once available; seed payload during initial load.
  const seedRuns: PlaybookRun[] = target?.kind === "seed" ? target.runs : EMPTY_RUNS;
  const liveRuns = groupQuery.data?.runs ?? null;
  const runs = useMemo<PlaybookRun[]>(
    () => (liveRuns !== null ? liveRuns : seedRuns),
    [liveRuns, seedRuns],
  );
  const loadingGroup = target?.kind === "group" && canReadGroup && groupQuery.isPending;
  const awaitingGroupData = loadingGroup && liveRuns === null && seedRuns.length === 0;

  // No output-scoping selection: the group console is always the full Ansible
  // stream (see RunGroupEventsPanel). Only the legacy single-run path (no group)
  // renders a per-run panel.
  const fallbackRun = groupId === null ? (runs[0] ?? null) : null;

  // Large fan-outs (hundreds of targets) must not let the target list eat the
  // whole panel. Cap the visible targets and reveal the rest on demand.
  const [showAllTargets, setShowAllTargets] = useState(false);
  const loadedRunCount = runs.length;

  // Per-run polling is only meaningful when there is no group driving the list.
  const pollPerRun = groupId === null && canReadRun;

  // Derive overall phase from the live group status when available.
  const groupStatus = groupQuery.data?.run_group.status ?? null;
  const overallPhase: RunPhase = ((): RunPhase => {
    if (groupStatus) return statusPhase(groupStatus);
    if (awaitingGroupData) return "pending";
    const phases = runs.map((r) => statusPhase(r.status));
    if (phases.some((p) => p === "running") || phases.some((p) => p === "pending")) {
      return phases.some((p) => p === "running") ? "running" : "pending";
    }
    return "finished";
  })();

  const countsFromRuns = useMemo(
    () => ({
      failed: runs.filter((r) => r.status === "failed" || r.status === "timed_out").length,
      canceled: runs.filter((r) => r.status === "canceled").length,
      unreported: runs.filter((r) => r.status === "unreported").length,
      done: runs.filter((r) => isTerminalStatus(r.status)).length,
      total: loadedRunCount,
    }),
    [loadedRunCount, runs],
  );

  // Aggregate fields can drift for historical groups created before the current
  // grouped-run storage model. When the fetched run list is below the detail
  // limit, it is complete and therefore the safer source for visible counters.
  const hasCompleteRunList = loadedRunCount > 0 && loadedRunCount < RUN_GROUP_DETAIL_LIMIT;

  // Aggregate counters from complete live runs first, then from live group fields.
  const liveGroup = groupQuery.data?.run_group;
  const failedCount = hasCompleteRunList
    ? countsFromRuns.failed
    : liveGroup
    ? liveGroup.failed_runs + liveGroup.timeout_runs
    : countsFromRuns.failed;
  const canceledCount = hasCompleteRunList
    ? countsFromRuns.canceled
    : liveGroup
    ? liveGroup.canceled_runs
    : countsFromRuns.canceled;
  const unreportedCount = hasCompleteRunList
    ? countsFromRuns.unreported
    : liveGroup
    ? liveGroup.unreported_runs
    : countsFromRuns.unreported;
  const doneCount = hasCompleteRunList
    ? countsFromRuns.done
    : liveGroup
    ? liveGroup.succeeded_runs +
      liveGroup.failed_runs +
      liveGroup.canceled_runs +
      liveGroup.timeout_runs +
      liveGroup.unreported_runs
    : countsFromRuns.done;
  const totalCount = hasCompleteRunList
    ? countsFromRuns.total
    : (liveGroup?.total_runs ?? countsFromRuns.total);
  const visibleRuns = showAllTargets ? runs : runs.slice(0, TARGET_VISIBLE_CAP);
  const hasMoreTargets = totalCount > TARGET_VISIBLE_CAP;
  // The group process status is authoritative: a failed process can have zero
  // per-host failures when every target ended unreported.
  const anyFailed =
    failedCount > 0 || groupStatus === "failed" || groupStatus === "timed_out";
  const anyCanceled = !anyFailed && (groupStatus === "canceled" || canceledCount > 0);
  // A group's process status is authoritative and is never `unreported`. Only
  // the no-group fallback renders run outcomes directly, so only there can a
  // missing host verdict stand in for the aggregate outcome label.
  const anyUnreported =
    groupStatus === null &&
    loadedRunCount > 0 &&
    runs.every((run) => run.status === "unreported");
  const isRunning =
    !awaitingGroupData && (overallPhase === "running" || overallPhase === "pending");

  // Elapsed: count from the group's started_at timestamp; stop when terminal.
  const startedAt = liveGroup?.started_at ?? null;
  const elapsed = useElapsedFrom(startedAt, panelActive && isRunning);

  const stopMutation = useMutation({
    retry: false,
    mutationFn: async () => {
      if (groupId) {
        await cancelPlaybookRunGroup(groupId);
        return;
      }
      const active = runs.filter((run) => !isTerminalStatus(run.status));
      await Promise.all(active.map((run) => cancelPlaybookRun(run.id)));
    },
    onSuccess: () => {
      if (groupId) {
        void queryClient.invalidateQueries({ queryKey: ["playbooks", "run-group", groupId] });
      }
      runs.forEach((run) => {
        void queryClient.invalidateQueries({ queryKey: ["playbooks", "run", run.id] });
      });
      // Sync the runs history table so it stops showing stale «В очереди».
      void queryClient.invalidateQueries({ queryKey: ["playbooks", "run-groups"] });
    },
  });

  // Header enters "all-stopping" state when every active run has cancel_requested_at set.
  // Uses the live runs list from the group query (which carries cancel_requested_at).
  const activeRuns = runs.filter((r) => !isTerminalStatus(r.status));
  const allActiveStopping =
    activeRuns.length > 0 &&
    activeRuns.every((r) => isStopping(r.status, r.cancel_requested_at));
  const aggregateDisplay: RunGroupOutputAggregateDisplay = {
    doneCount,
    totalCount,
    failedCount,
    canceledCount,
    unreportedCount,
    anyCanceled,
    allActiveStopping,
  };

  // Invalidate the runs-list query exactly once when the group reaches terminal
  // so the history table refreshes without a manual reload.
  const prevTerminalRef = useRef(false);
  useEffect(() => {
    const isTerminal = groupStatus !== null && isTerminalStatus(groupStatus);
    if (isTerminal && !prevTerminalRef.current) {
      void queryClient.invalidateQueries({ queryKey: ["playbooks", "run-groups"] });
    }
    prevTerminalRef.current = isTerminal;
  }, [groupStatus, queryClient]);

  const resolvedPlaybookName =
    playbookName ?? t("playbooks.runDetail.unknownPlaybook");

  let eventStreamContent: ReactNode;
  if ((groupId && !canReadGroup) || (!groupId && fallbackRun && !canReadRun)) {
    eventStreamContent = <PageState kind="error" title={t("accessDenied.title")} />;
  } else if (awaitingGroupData) {
    eventStreamContent = (
      <PageState kind="loading" title={t("loading")} />
    );
  } else if (groupId) {
    eventStreamContent = (
      <RunGroupEventsPanel
        key={groupId}
        groupId={groupId}
        groupStatus={groupStatus}
        aggregateDisplay={aggregateDisplay}
        panelActive={panelActive}
      />
    );
  } else if (fallbackRun) {
    eventStreamContent = (
      <RunEventsPanel
        key={fallbackRun.id}
        run={fallbackRun}
        panelActive={panelActive}
        pollPerRun={pollPerRun}
      />
    );
  } else {
    eventStreamContent = (
      <PageState kind="empty" title={t("playbooks.runDetail.selectRun")} />
    );
  }

  if (!visible) {
    return null;
  }

  return (
    <section
      aria-labelledby={titleId}
      aria-describedby={descriptionId}
      className={cn(
        "flex h-full min-h-0 flex-col overflow-hidden rounded-md border border-border bg-card",
        className,
      )}
    >
      <h2 id={titleId} className="sr-only">
        {t("playbooks.runDetail.title")}
      </h2>
      <p id={descriptionId} className="sr-only">
        {t("playbooks.runDetail.description", {
          name: resolvedPlaybookName,
          count: totalCount,
        })}
      </p>

      <RunStatusBar
        playbookName={resolvedPlaybookName}
        phase={overallPhase}
        anyFailed={anyFailed}
        anyCanceled={anyCanceled}
        anyUnreported={anyUnreported}
        failedCount={failedCount}
        unreportedCount={unreportedCount}
        doneCount={doneCount}
        totalCount={totalCount}
        elapsed={elapsed}
        isRunning={isRunning}
        onStop={isRunning && canCancel ? () => stopMutation.mutate() : undefined}
        stopping={stopMutation.isPending}
        allStopping={allActiveStopping}
        onClose={onClose}
        t={t}
      />
      {stopMutation.isError && <p role="alert" className="px-3 py-2 text-sm text-destructive">{t("playbooks.runDetail.stopFailed", { defaultValue: "Could not request cancellation. The run has not been marked as stopped." })}</p>}

      {target ? (
        <div
          className={cn(
            "grid min-h-0 flex-1 grid-rows-[auto_minmax(0,1fr)] gap-0",
            !compact && "md:grid-cols-[minmax(0,11rem)_minmax(0,1fr)] md:grid-rows-1",
          )}
        >
            {/* Target selector — chips (compact) or rows (wide), capped so a
                large fan-out never pushes the log out of reach. */}
            <div className={cn("flex min-h-0 flex-col gap-0", !compact && "md:border-r md:border-border/30")}>
              <p className="px-3 py-2 text-xs font-medium text-muted-foreground">
                {t("playbooks.runDetail.targets")}
                {totalCount > 0 ? (
                  <span className="ml-1 tabular-nums text-muted-foreground/60">{totalCount}</span>
                ) : null}
              </p>
              {loadingGroup ? (
                <PageState kind="loading" title={t("loading")} />
              ) : runs.length === 0 ? (
                <PageState kind="empty" title={t("playbooks.runDetail.noRuns")} />
              ) : compact ? (
                <div className="min-h-0 shrink-0">
                  <div className="flex max-h-[22vh] flex-wrap gap-1.5 overflow-y-auto px-3 pb-1.5">
                    {visibleRuns.map((run) => (
                      <RunTargetChip
                        key={run.id}
                        run={run}
                        panelActive={panelActive}
                        pollPerRun={pollPerRun}
                      />
                    ))}
                  </div>
                  {hasMoreTargets ? (
                    <div className="px-3 pb-2 pt-1">
                      <button
                        type="button"
                        onClick={() => setShowAllTargets((v) => !v)}
                        className="min-h-9 rounded-md px-2 text-sm font-medium text-primary hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                      >
                        {showAllTargets
                          ? t("playbooks.runDetail.showFewerTargets")
                          : t("playbooks.runDetail.showAllTargets", { count: totalCount })}
                      </button>
                    </div>
                  ) : null}
                </div>
              ) : (
                <div className="min-h-0 flex-1 overflow-y-auto p-1.5 space-y-0.5">
                  {visibleRuns.map((run) => (
                    <RunRow
                      key={run.id}
                      run={run}
                      selected={run.id === selectedRunId}
                      panelActive={panelActive}
                      pollPerRun={pollPerRun}
                      groupId={groupId}
                      groupedExecution={Boolean(groupId && totalCount > 1)}
                    />
                  ))}
                  {hasMoreTargets ? (
                    <button
                      type="button"
                      onClick={() => setShowAllTargets((v) => !v)}
                      className="min-h-9 w-full rounded-md px-2 py-2 text-left text-sm font-medium text-primary hover:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                    >
                      {showAllTargets
                        ? t("playbooks.runDetail.showFewerTargets")
                        : t("playbooks.runDetail.showAllTargets", { count: totalCount })}
                    </button>
                  ) : null}
                </div>
              )}
            </div>

            <div className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto p-3">
              {runSource && runSourceView !== null ? (
                <section aria-label={t(runSourceView === "git" ? "playbooks.gitSource.title" : "playbooks.runDetail.sourceTitle")} className="flex min-w-0 flex-col gap-2 rounded-md border border-border/60 p-3 text-sm">
                  <p className="text-xs font-medium text-muted-foreground">{t(runSourceView === "git" ? "playbooks.gitSource.title" : "playbooks.runDetail.sourceTitle")}</p>
                  {runSourceView === "git" ? <>
                    <GitSourceFacts
                      mode="fixed"
                      commit={runCommit}
                      revisionId={runSource.revisionId}
                      treeSha256={groupQuery.data?.run_group.launch_spec?.tree_sha256}
                      imageDigest={groupQuery.data?.run_group.launch_spec?.image_digest}
                      syncedAt={runRevision?.created_at ?? null}
                    />
                    <p className="text-muted-foreground">{t("playbooks.gitSource.pinHint")}</p>
                  </> : <>
                    <dl className="grid min-w-0 gap-2 sm:grid-cols-2">
                      <div className="min-w-0 sm:col-span-2"><dt className="text-muted-foreground">{t("playbooks.launchDraft.revision")}</dt><dd className="break-all font-mono">{runSource.revisionId}</dd></div>
                    </dl>
                    {runSourceView === "restricted" ? <p className="text-muted-foreground">{t("playbooks.runDetail.sourceRestricted")}</p> : <div className="flex flex-wrap items-center gap-2">
                      <p role="alert" className="text-status-warning">{t("playbooks.runDetail.sourceUnavailable")}</p>
                      <button type="button" onClick={() => void runSourceQuery.refetch()} className="min-h-9 rounded-md px-2 text-sm font-medium text-primary hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring">{t("retry")}</button>
                    </div>}
                  </>}
                </section>
              ) : null}
              {groupId && canReadGroup ? (
                IS_DEMO && groupId === SYNTHETIC_RUN_GROUP_ID ? (
                  <div>
                    <p className="pb-2 text-sm font-medium">{t("playbooks.nativeConsole.simulated", { defaultValue: "Simulated demo console — not a live run" })}</p>
                    <NativeRunConsole key={`console:${groupId}`} groupId={groupId} demo label={t("playbooks.nativeConsole.label", { defaultValue: "Native run console" })} />
                  </div>
                ) : (
                  <NativeRunConsole key={`console:${groupId}`} groupId={groupId} label={t("playbooks.nativeConsole.label", { defaultValue: "Native run console" })} />
                )
              ) : !groupId && fallbackRun && canReadRun ? <p className="rounded-md border border-border p-3 text-sm text-muted-foreground">{t("playbooks.nativeConsole.noIdentity", { defaultValue: "Native output is unavailable without a run group." })}</p> : null}
              {eventStreamContent}
            </div>
          </div>
      ) : (
        <div className="flex min-h-0 flex-1 items-center justify-center p-6">
          <div className="max-w-sm rounded-md border border-border bg-background px-4 py-6 text-center text-sm text-muted-foreground">
            {t("playbooks.runDetail.selectRun")}
          </div>
        </div>
      )}
    </section>
  );
};
