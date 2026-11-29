import { useCallback, useEffect, useId, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { ApiError } from "@/shared/api/client";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import DataTable, { type Column } from "@/shared/ui-shared/DataTable";
import {
  previewBoundSelection,
  type BoundSelectionPage,
} from "@/features/inventory/sync-mapping-api";

/**
 * Pilot preview of the visible bound virtual machines a saved mapping version
 * covers. The parent owns the decision to mount this surface: only for a valid
 * read of an exact, clean, active saved version, and it remounts (a new `key`)
 * when the actor, scope, draft or version changes. Mounting reads nothing;
 * every page is an explicit user request.
 *
 * The response contract pins `scope` to `visible_bound_virtual_machines`, and
 * an answer of another scope or another saved version is treated as stale and
 * never rendered. This component sends no filter list, no credentials and reads
 * no detail.
 */
interface BoundSelectionPreviewProps {
  mappingId: string;
}

/** The page the user asked for. The server echoes both numbers in its answer. */
type PreviewRequest = { limit: number; offset: number };
type BoundPreviewRow = BoundSelectionPage["items"][number];
type PreviewFailure = "session" | "denied" | "unsupported" | "stale" | "failed";
type PreviewState =
  | { kind: "idle" }
  | { kind: "loading"; request: PreviewRequest }
  | { kind: "ready"; request: PreviewRequest; page: BoundSelectionPage }
  | { kind: "failure"; request: PreviewRequest; reason: PreviewFailure };

const FIRST_PAGE_SIZE = 25;
const PAGE_SIZE_OPTIONS = [25, 50, 100] as const;
const EXPECTED_SCOPE: BoundSelectionPage["scope"] =
  "visible_bound_virtual_machines";

export default function BoundSelectionPreview({
  mappingId,
}: Readonly<BoundSelectionPreviewProps>) {
  // State, pagination and the in-flight read belong to one saved version; a new
  // version starts from an empty idle surface instead of showing old rows.
  return <BoundSelectionPreviewBody key={mappingId} mappingId={mappingId} />;
}

function BoundSelectionPreviewBody({
  mappingId,
}: Readonly<BoundSelectionPreviewProps>) {
  const { t } = useTranslation();
  const headingId = useId();
  const [state, setState] = useState<PreviewState>({ kind: "idle" });
  const requestSeq = useRef(0);
  const inFlight = useRef<AbortController | null>(null);

  const load = useCallback(
    (request: PreviewRequest) => {
      requestSeq.current += 1;
      const seq = requestSeq.current;
      inFlight.current?.abort();
      const controller = new AbortController();
      inFlight.current = controller;
      setState({ kind: "loading", request });
      void (async () => {
        try {
          const page = await previewBoundSelection(
            mappingId,
            request,
            controller.signal,
          );
          // A late answer from an earlier or aborted request never lands.
          if (seq !== requestSeq.current || controller.signal.aborted) return;
          // The wire is untrusted at this boundary: a page of another scope or
          // another saved version is stale, never this surface's list.
          if (
            page.scope !== EXPECTED_SCOPE ||
            page.mapping_version !== mappingId
          ) {
            setState({ kind: "failure", request, reason: "stale" });
            return;
          }
          setState({ kind: "ready", request, page });
        } catch (error) {
          if (seq !== requestSeq.current || controller.signal.aborted) return;
          setState({
            kind: "failure",
            request,
            reason: previewFailure(error),
          });
        }
      })();
    },
    [mappingId],
  );

  // The parent may unmount before the read settles; cancel it so no response is
  // applied after the surface is gone.
  useEffect(
    () => () => {
      requestSeq.current += 1;
      inFlight.current?.abort();
    },
    [],
  );

  return (
    <section aria-labelledby={headingId} className="min-w-0 space-y-3">
      <div className="space-y-1">
        <h2 id={headingId} className="text-sm font-medium">
          {t("sync.mapping.boundPreview.title")}
        </h2>
        <p className="text-sm text-muted-foreground">
          {t("sync.mapping.boundPreview.scope")}
        </p>
      </div>

      {state.kind === "idle" ? (
        <Button
          type="button"
          size="sm"
          variant="outline"
          onClick={() => load({ limit: FIRST_PAGE_SIZE, offset: 0 })}
        >
          {t("sync.mapping.boundPreview.load")}
        </Button>
      ) : null}

      {state.kind === "loading" ? (
        <p role="status" className="text-sm text-muted-foreground">
          {t("sync.mapping.boundPreview.loading")}
        </p>
      ) : null}

      {state.kind === "failure" ? (
        <div className="flex flex-wrap items-center gap-2">
          <p role="status" className="text-sm text-muted-foreground">
            {t(`sync.mapping.boundPreview.${state.reason}`)}
          </p>
          <Button
            type="button"
            size="sm"
            variant="outline"
            onClick={() => load(state.request)}
          >
            {t("retry")}
          </Button>
        </div>
      ) : null}

      {state.kind === "ready" ? (
        <PreviewPage page={state.page} onRequest={load} />
      ) : null}
    </section>
  );
}

function PreviewPage({
  page,
  onRequest,
}: Readonly<{
  page: BoundSelectionPage;
  onRequest: (request: PreviewRequest) => void;
}>) {
  const { t } = useTranslation();
  const columns: Column<BoundPreviewRow>[] = [
    {
      key: "local_id",
      label: t("sync.mapping.boundPreview.column.localId"),
      sortable: false,
      render: (row) => <span className="font-mono text-xs">{row.local_id}</span>,
    },
    {
      key: "outcome",
      label: t("sync.mapping.boundPreview.column.outcome"),
      sortable: false,
      render: (row) => <OutcomeBadge outcome={row.outcome} />,
    },
    {
      key: "reason",
      label: t("sync.mapping.boundPreview.column.reason"),
      sortable: false,
      render: ({ reason }) => (
        <span className="text-sm [overflow-wrap:anywhere]">
          {"field" in reason
            ? t(`sync.mapping.boundPreview.reason.${reason.reason}`, { field: reason.field })
            : t(`sync.mapping.boundPreview.reason.${reason.reason}`)}
        </span>
      ),
    },
  ];

  if (page.items.length === 0) {
    const emptyIsZero = page.total === 0;
    return (
      <div className="space-y-2">
        <p role="status" className="text-sm text-muted-foreground">
          {emptyIsZero
            ? t("sync.mapping.boundPreview.zero", { total: page.total })
            : t("sync.mapping.boundPreview.emptyPage")}
        </p>
        <Button
          type="button"
          size="sm"
          variant="outline"
          onClick={() => onRequest({ limit: page.limit, offset: 0 })}
        >
          {emptyIsZero
            ? t("sync.mapping.boundPreview.refresh")
            : t("sync.mapping.boundPreview.firstPage")}
        </Button>
      </div>
    );
  }

  // The footer is built from the server's own page numbers, never from the
  // request the component sent.
  const pageIndex = page.limit > 0 ? Math.floor(page.offset / page.limit) : 0;

  return (
    <div className="min-w-0 space-y-2">
      <p className="text-sm text-muted-foreground">
        {t("sync.mapping.boundPreview.total", { total: page.total })}
      </p>
      <DataTable
        columns={columns}
        data={page.items}
        getRowKey={(row) => row.local_id}
        pagination={
          page.limit > 0
            ? {
                page: pageIndex,
                pageSize: page.limit,
                total: page.total,
                pageSizeOptions: PAGE_SIZE_OPTIONS,
                onPageChange: (next) =>
                  onRequest({ limit: page.limit, offset: next * page.limit }),
                onPageSizeChange: (size) =>
                  onRequest({ limit: size, offset: 0 }),
              }
            : undefined
        }
      />
      <p className="text-xs text-muted-foreground">
        {t("sync.mapping.boundPreview.excludedNote")}
      </p>
    </div>
  );
}

function OutcomeBadge({
  outcome,
}: Readonly<{ outcome: BoundPreviewRow["outcome"] }>) {
  const { t } = useTranslation();
  const variant = outcome === "included" ? "status-active"
    : outcome === "excluded" ? "status-neutral" : "status-staging";
  return <Badge variant={variant}>{t(`sync.mapping.boundPreview.outcome.${outcome}`)}</Badge>;
}

function previewFailure(error: unknown): PreviewFailure {
  if (!(error instanceof ApiError)) return "failed";
  if (error.status === 401) return "session";
  if (error.status === 403) return "denied";
  if (error.status === 404 || error.status === 409) return "stale";
  if (error.status === 400) return "unsupported";
  return "failed";
}
