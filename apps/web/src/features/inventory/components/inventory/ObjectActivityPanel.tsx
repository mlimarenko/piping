import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { History, MessageSquarePlus, Pencil, Trash2 } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import {
  createJournalEntry,
  deleteJournalEntry,
  formatDiffValue,
  formatFieldLabel,
  getObjectActivity,
  updateJournalEntry,
  type ActivityFilter,
  type JournalEntry,
  type JournalKind,
  type ObjectChangeEntry,
} from "../../objectActivity";

interface ObjectActivityPanelProps {
  objectType: string;
  objectId: string;
}

function ChangeDiffRows({ change }: Readonly<{ change: ObjectChangeEntry }>) {
  const pre =
    change.prechange_data &&
    typeof change.prechange_data === "object" &&
    !Array.isArray(change.prechange_data)
      ? (change.prechange_data as Record<string, unknown>)
      : {};
  const post =
    change.postchange_data &&
    typeof change.postchange_data === "object" &&
    !Array.isArray(change.postchange_data)
      ? (change.postchange_data as Record<string, unknown>)
      : {};

  if (change.changed_fields.length === 0) {
    return null;
  }

  return (
    <dl className="mt-2 grid grid-cols-1 gap-1.5 rounded-md bg-muted/40 p-2 text-xs sm:grid-cols-2">
      {change.changed_fields.slice(0, 12).map((field) => (
        <div key={field} className="flex flex-col gap-0.5 break-words">
          <dt className="font-medium text-foreground">
            {formatFieldLabel(field)}
          </dt>
          <dd className="text-muted-foreground">
            {change.action === "update" ? (
              <span>
                {formatDiffValue(pre[field])} {"->"}{" "}
                <span className="text-foreground">
                  {formatDiffValue(post[field])}
                </span>
              </span>
            ) : change.action === "create" ? (
              <span className="text-foreground">
                {formatDiffValue(post[field])}
              </span>
            ) : (
              <span>{formatDiffValue(pre[field])}</span>
            )}
          </dd>
        </div>
      ))}
    </dl>
  );
}

export default function ObjectActivityPanel({
  objectType,
  objectId,
}: Readonly<ObjectActivityPanelProps>) {
  const { can } = usePermissions();
  const queryClient = useQueryClient();
  const canCreateJournal = can("CREATE", "INVENTORY");
  const canEditJournal = can("UPDATE", "INVENTORY");

  const [filter, setFilter] = useState<ActivityFilter>("all");
  const [composerOpen, setComposerOpen] = useState(false);
  const [kind, setKind] = useState<JournalKind>("info");
  const [comments, setComments] = useState("");
  const [editingEntry, setEditingEntry] = useState<JournalEntry | null>(null);

  const queryKey = ["inventory-object-activity", objectType, objectId, filter];
  const activityQuery = useQuery({
    queryKey,
    queryFn: () => getObjectActivity({ objectType, objectId, filter }),
  });

  const invalidate = () =>
    queryClient.invalidateQueries({
      queryKey: ["inventory-object-activity", objectType, objectId],
    });

  const createMutation = useMutation({
    mutationFn: () =>
      createJournalEntry({
        object_type: objectType,
        object_id: objectId,
        kind,
        comments: comments.trim(),
      }),
    onSuccess: async () => {
      setComments("");
      setKind("info");
      setComposerOpen(false);
      await invalidate();
    },
  });

  const updateMutation = useMutation({
    mutationFn: () => {
      if (!editingEntry) throw new Error("No entry selected");
      return updateJournalEntry(editingEntry.id, {
        kind,
        comments: comments.trim(),
      });
    },
    onSuccess: async () => {
      setEditingEntry(null);
      setComments("");
      setKind("info");
      await invalidate();
    },
  });

  const deleteMutation = useMutation({
    mutationFn: (id: string) => deleteJournalEntry(id),
    onSuccess: async () => {
      await invalidate();
    },
  });

  const changes = activityQuery.data?.changes ?? [];
  const entries = activityQuery.data?.entries ?? [];
  const totalCount = changes.length + entries.length;

  const startEdit = (entry: JournalEntry) => {
    setEditingEntry(entry);
    setComposerOpen(false);
    setKind(
      entry.kind === "success" ||
        entry.kind === "warning" ||
        entry.kind === "danger"
        ? entry.kind
        : "info",
    );
    setComments(entry.comments);
  };

  const handleSubmit = (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!comments.trim()) return;
    if (editingEntry) {
      updateMutation.mutate();
    } else {
      createMutation.mutate();
    }
  };

  return (
    <section
      className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4"
      aria-label="Activity"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <History className="size-4 text-muted-foreground" aria-hidden="true" />
          <h2 className="text-base font-semibold">Activity</h2>
          <Badge variant="secondary">{totalCount}</Badge>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <div
            role="group"
            aria-label="Filter activity"
            className="inline-flex overflow-hidden rounded-md border border-border"
          >
            {(["all", "changes", "entries"] as const).map((tab) => (
              <button
                key={tab}
                type="button"
                onClick={() => setFilter(tab)}
                className={`px-2.5 py-1 text-xs font-medium capitalize ${
                  filter === tab
                    ? "bg-primary text-primary-foreground"
                    : "bg-background text-muted-foreground hover:text-foreground"
                }`}
              >
                {tab}
              </button>
            ))}
          </div>
          {canCreateJournal && !composerOpen && !editingEntry && (
            <Button
              type="button"
              size="sm"
              variant="outline"
              onClick={() => {
                setComposerOpen(true);
                setComments("");
                setKind("info");
              }}
            >
              <MessageSquarePlus className="size-3.5" />
              Add journal entry
            </Button>
          )}
        </div>
      </div>

      {(composerOpen || editingEntry) && (
        <form
          onSubmit={handleSubmit}
          className="flex flex-col gap-2.5 rounded-md border border-border bg-muted/30 p-3"
          aria-label="Journal entry editor"
        >
          <div className="flex flex-wrap items-center gap-2">
            <label className="flex items-center gap-1.5 text-xs font-medium">
              <span>Kind</span>
              <select
                aria-label="Journal entry kind"
                className="h-8 rounded-md border border-input bg-background px-2 text-xs text-foreground"
                value={kind}
                onChange={(event) => setKind(event.target.value as JournalKind)}
              >
                <option value="info">Info</option>
                <option value="success">Success</option>
                <option value="warning">Warning</option>
                <option value="danger">Danger</option>
              </select>
            </label>
          </div>
          <textarea
            aria-label="Journal entry comments"
            rows={3}
            className="w-full rounded-md border border-input bg-background px-3 py-2 text-sm text-foreground"
            placeholder="Record an operational note or maintenance entry..."
            value={comments}
            onChange={(event) => setComments(event.target.value)}
            required
          />
          {(createMutation.isError || updateMutation.isError) && (
            <div
              role="alert"
              className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive"
            >
              Failed to save journal entry.
            </div>
          )}
          <div className="flex justify-end gap-2">
            <Button
              type="button"
              size="sm"
              variant="ghost"
              onClick={() => {
                setComposerOpen(false);
                setEditingEntry(null);
                setComments("");
              }}
            >
              Cancel
            </Button>
            <Button
              type="submit"
              size="sm"
              disabled={createMutation.isPending || updateMutation.isPending}
            >
              {editingEntry ? "Save entry" : "Post entry"}
            </Button>
          </div>
        </form>
      )}

      {activityQuery.isPending && (
        <p className="text-xs text-muted-foreground">Loading activity...</p>
      )}
      {activityQuery.isError && (
        <div
          role="alert"
          className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive"
        >
          Failed to load activity history.
        </div>
      )}
      {!activityQuery.isPending &&
        !activityQuery.isError &&
        totalCount === 0 && (
          <p className="text-xs text-muted-foreground">
            No activity recorded yet.
          </p>
        )}

      {entries.length > 0 && (
        <div className="flex flex-col gap-2">
          <h3 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
            Journal entries
          </h3>
          <ul className="flex flex-col gap-2">
            {entries.map((entry) => (
              <li
                key={entry.id}
                className="flex flex-col gap-1.5 rounded-md border border-border bg-background p-3"
              >
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-1.5 text-xs">
                    <Badge variant="outline">{entry.kind}</Badge>
                    <span className="font-medium text-foreground">
                      {entry.author_name || entry.author_id}
                    </span>
                    <span className="text-muted-foreground">
                      {new Date(entry.created_at).toLocaleString()}
                    </span>
                  </div>
                  {canEditJournal && (
                    <div className="flex items-center gap-1">
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        aria-label="Edit journal entry"
                        onClick={() => startEdit(entry)}
                      >
                        <Pencil className="size-3.5" />
                      </Button>
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        aria-label="Delete journal entry"
                        disabled={deleteMutation.isPending}
                        onClick={() => deleteMutation.mutate(entry.id)}
                      >
                        <Trash2 className="size-3.5" />
                      </Button>
                    </div>
                  )}
                </div>
                <p className="whitespace-pre-wrap text-sm text-foreground">
                  {entry.comments}
                </p>
              </li>
            ))}
          </ul>
        </div>
      )}

      {changes.length > 0 && (
        <div className="flex flex-col gap-2">
          <h3 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
            Change history
          </h3>
          <ul className="flex flex-col gap-2">
            {changes.map((change) => (
              <li
                key={change.id}
                className="flex flex-col rounded-md border border-border bg-background p-3"
              >
                <div className="flex flex-wrap items-center gap-2 text-xs">
                  <Badge variant="secondary">{change.action}</Badge>
                  <span className="font-medium text-foreground">
                    {change.object_repr}
                  </span>
                  {change.actor_id && (
                    <span className="text-muted-foreground">
                      by {change.actor_id}
                    </span>
                  )}
                  <span className="text-muted-foreground">
                    {new Date(change.created_at).toLocaleString()}
                  </span>
                </div>
                <ChangeDiffRows change={change} />
              </li>
            ))}
          </ul>
        </div>
      )}
    </section>
  );
}
