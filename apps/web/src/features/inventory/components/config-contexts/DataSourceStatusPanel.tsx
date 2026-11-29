import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { GitBranch, RefreshCw, XCircle } from "lucide-react";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import {
  cancelDataSourceRevision,
  listDataSourceRevisions,
  type DataSourceEntry,
} from "../../dataSources";

interface DataSourceStatusPanelProps {
  source: DataSourceEntry;
  onRetry?: (source: DataSourceEntry) => void;
}

export default function DataSourceStatusPanel({
  source,
  onRetry,
}: Readonly<DataSourceStatusPanelProps>) {
  const queryClient = useQueryClient();
  const queryKey = ["inventory-data-source-revisions", source.id];

  const revisionsQuery = useQuery({
    queryKey,
    queryFn: () => listDataSourceRevisions(source.id),
  });

  const cancelMutation = useMutation({
    mutationFn: (revId: string) => cancelDataSourceRevision(source.id, revId),
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey });
    },
  });

  const revisions = revisionsQuery.data ?? [];
  const acceptedRevision = revisions.find(
    (rev) => rev.id === source.active_revision_id,
  );
  const stagedRevision = revisions.find((rev) => rev.status === "staged");

  return (
    <section
      className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4"
      aria-label={`Data source ${source.name}`}
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <GitBranch
            className="size-4 text-muted-foreground"
            aria-hidden="true"
          />
          <h3 className="text-sm font-semibold">{source.name}</h3>
          <Badge variant="outline">{source.source_type}</Badge>
          <Badge
            variant={
              source.last_attempt_status === "failed"
                ? "destructive"
                : "secondary"
            }
          >
            Last attempt: {source.last_attempt_status}
          </Badge>
        </div>
        <div className="flex items-center gap-2">
          {stagedRevision && (
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={cancelMutation.isPending}
              onClick={() => cancelMutation.mutate(stagedRevision.id)}
            >
              <XCircle className="size-3.5" />
              Cancel staged
            </Button>
          )}
          {onRetry && (
            <Button
              type="button"
              size="sm"
              variant="outline"
              onClick={() => onRetry(source)}
            >
              <RefreshCw className="size-3.5" />
              Refresh
            </Button>
          )}
        </div>
      </div>

      <div className="grid grid-cols-1 gap-2 text-xs sm:grid-cols-2">
        <div className="rounded-md border border-border bg-background p-2.5">
          <div className="font-medium text-foreground">Accepted revision</div>
          {acceptedRevision ? (
            <div className="mt-1 flex flex-col gap-0.5 text-muted-foreground">
              <span className="font-mono">
                Manifest: {acceptedRevision.manifest_sha256.slice(0, 16)}...
              </span>
              {acceptedRevision.commit_sha && (
                <span className="font-mono">
                  Commit: {acceptedRevision.commit_sha.slice(0, 12)}
                </span>
              )}
              {acceptedRevision.promoted_at && (
                <span>
                  Promoted:{" "}
                  {new Date(acceptedRevision.promoted_at).toLocaleString()}
                </span>
              )}
            </div>
          ) : (
            <p className="mt-1 text-muted-foreground">
              No revision accepted yet.
            </p>
          )}
        </div>

        <div className="rounded-md border border-border bg-background p-2.5">
          <div className="font-medium text-foreground">Latest attempt</div>
          <div className="mt-1 flex flex-col gap-0.5 text-muted-foreground">
            <span>Status: {source.last_attempt_status}</span>
            {source.last_attempt_request_id && (
              <span className="font-mono">
                Request ID: {source.last_attempt_request_id}
              </span>
            )}
            {source.last_attempt_error && (
              <p role="alert" className="mt-1 text-destructive">
                {source.last_attempt_error}
              </p>
            )}
          </div>
        </div>
      </div>
    </section>
  );
}
