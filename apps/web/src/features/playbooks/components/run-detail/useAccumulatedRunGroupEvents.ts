import { useEffect, useRef } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";

import {
  listPlaybookRunGroupEvents,
  listPlaybookRunEvents,
  type PlaybookRunEvent,
} from "@/features/playbooks/api";

/** Page size for the run-group event fetch. Large so a finished run's whole
 *  backlog lands in ONE request instead of a serial `after_sequence` cursor walk
 *  (a 17k-event run was ~9 sequential round-trips at 2_000). The server caps a
 *  page at PLAYBOOK_RUN_MAX_TARGET_LIMIT (50_000), so this stays well within it.
 *  On the LIVE path the cursor already bounds each poll to only-new events, so a
 *  big limit only caps a burst — it never enlarges a steady-state poll. Exported
 *  so the test asserts against a single source of truth. */
export const RUN_GROUP_EVENTS_PAGE = 20_000;
const RUN_EVENTS_PAGE = 500;

// Both endpoints produce ordered events, but use different pagination: group
// events use a sequence cursor, while run events use a row offset. Accumulate
// both in one owner so completion refreshes do not discard earlier pages.
function useAccumulatedEvents(
  kind: "group" | "run",
  id: string,
  panelActive: boolean,
  terminal: boolean,
): { events: PlaybookRunEvent[]; isPending: boolean; isError: boolean } {
  const accRef = useRef<PlaybookRunEvent[]>([]);
  const seenRef = useRef<Set<number>>(new Set());
  const cursorRef = useRef<number | null>(null);
  const offsetRef = useRef(0);
  const activeSourceRef = useRef<string | null>(null);
  // After the group goes terminal, keep polling until two consecutive drains add
  // nothing (the final flush has landed), then stop.
  const settledPollsRef = useRef(0);
  const queryClient = useQueryClient();

  useEffect(() => {
    if (panelActive && terminal) {
      void queryClient.invalidateQueries({ queryKey: ["playbooks", kind === "group" ? "run-group-events" : "run-events", id] });
    }
  }, [id, kind, panelActive, terminal, queryClient]);

  const query = useQuery({
    // Keep one cache entry per source rather than one per page.
    queryKey: ["playbooks", kind === "group" ? "run-group-events" : "run-events", id],
    enabled: panelActive,
    refetchInterval: () => (!terminal || settledPollsRef.current < 2 ? 2500 : false),
    queryFn: async ({ signal }) => {
      // Refs persist across source changes; the query keys do not.
      const source = `${kind}:${id}`;
      if (activeSourceRef.current !== source) {
        activeSourceRef.current = source;
        accRef.current = [];
        seenRef.current = new Set();
        cursorRef.current = null;
        offsetRef.current = 0;
        settledPollsRef.current = 0;
      }
      let addedThisCall = 0;
      // Freeze the first response's total for offset pagination. A live run can
      // keep growing; later polls pick up rows committed after this snapshot.
      let snapshotTotal: number | undefined;
      for (let page = 0; ; page += 1) {
        const response = kind === "group"
          ? await listPlaybookRunGroupEvents(id, { afterSequence: cursorRef.current ?? undefined, limit: RUN_GROUP_EVENTS_PAGE, signal })
          : await listPlaybookRunEvents(id, { offset: offsetRef.current, limit: RUN_EVENTS_PAGE, signal });
        signal.throwIfAborted();
        const items = response.items ?? [];
        if (kind === "run") {
          snapshotTotal ??= response.total;
          offsetRef.current += items.length;
        }
        for (const event of items) {
          if (seenRef.current.has(event.event_sequence)) continue;
          seenRef.current.add(event.event_sequence);
          accRef.current.push(event);
          addedThisCall += 1;
          if (cursorRef.current === null || event.event_sequence > cursorRef.current) {
            cursorRef.current = event.event_sequence;
          }
        }
        // Both endpoints order by sequence. The run endpoint uses row offsets,
        // not a sequence cursor; advance by rows received even when deduplicated.
        if (kind === "run") {
          if (items.length === 0 || (snapshotTotal !== undefined && offsetRef.current >= snapshotTotal) || (snapshotTotal === undefined && items.length < RUN_EVENTS_PAGE)) break;
        } else if (items.length < RUN_GROUP_EVENTS_PAGE || page >= 99) break;
      }
      if (terminal) {
        settledPollsRef.current = addedThisCall === 0 ? settledPollsRef.current + 1 : 0;
      }
      // New array reference each poll so consumers re-render as the log grows.
      return accRef.current.slice();
    },
  });

  return {
    events: query.data ?? [],
    isPending: query.isPending,
    isError: query.isError,
  };
}

export function useAccumulatedRunGroupEvents(groupId: string, panelActive: boolean, terminal: boolean) {
  return useAccumulatedEvents("group", groupId, panelActive, terminal);
}

export function useAccumulatedRunEvents(runId: string, panelActive: boolean, terminal: boolean) {
  return useAccumulatedEvents("run", runId, panelActive, terminal);
}
