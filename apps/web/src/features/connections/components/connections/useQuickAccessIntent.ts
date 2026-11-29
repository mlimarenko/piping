import { useCallback, useRef, useState } from "react";
import type { DOMAttributes } from "react";

type Input = "pointer" | "focus";

/**
 * One intent on one row. `startedAt` is the wall-clock anchor used for data
 * freshness (compared with React Query's `dataUpdatedAt`); `startedMono` and
 * `token` are the monotonic settle clock and stable identity. Keeping the three
 * separate means a clock correction cannot age another intent, and a synthetic
 * identity cannot reject a genuinely fresh response.
 */
export interface QuickAccessIntent {
  hostId: string;
  row: HTMLElement;
  startedAt: number;
  startedMono: number;
  token: number;
}

const other = (input: Input) => input === "pointer" ? "focus" : "pointer";

// Only one row drives launch queries. Remember the other input so ending a
// hover restores the row still focused by the keyboard (and conversely).
export function useQuickAccessIntent() {
  const [intents, setIntents] = useState<{ active: Input } & Record<Input, QuickAccessIntent | null>>(
    { active: "pointer", pointer: null, focus: null },
  );
  const nextTokenRef = useRef(0);
  const markIntent = useCallback((input: Input, hostId: string, row: HTMLElement) => {
    // A pointer entry must never inherit the age of a focus entry on the same
    // row, so the two inputs keep separate entries; only a repeated mark from
    // the same input reuses its own identity.
    const startedAt = Date.now();
    const startedMono = performance.now();
    const token = nextTokenRef.current + 1;
    nextTokenRef.current = token;
    setIntents((current) => {
      const previous = current[input];
      const existing = previous?.row === row && previous.hostId === hostId ? previous : null;
      const next = existing ?? { hostId, row, startedAt, startedMono, token };
      return current.active === input && current[input] === next
        ? current
        : { ...current, [input]: next, active: input };
    });
  }, []);
  const clearIntent = useCallback((input: Input, row: HTMLElement) => {
    setIntents((current) => current[input]?.row === row
      ? { ...current, [input]: null, active: current.active === input ? other(input) : current.active }
      : current);
  }, []);
  const recent = intents[intents.active];
  const intent = recent?.row.isConnected ? recent : intents[other(intents.active)];
  const focused = intents.focus;
  const intentFor = useCallback(
    (hostId: string) => intent?.hostId === hostId && intent.row.isConnected ? intent : null,
    [intent],
  );
  /** Wall-clock start of the active intent; the freshness anchor only. */
  const intentStartedAt = useCallback(
    (hostId: string) => intentFor(hostId)?.startedAt ?? null,
    [intentFor],
  );
  /** True when the active row is still the keyboard's focus. Explicit intent
   *  (keyboard) is deliberate and must not wait for the pointer settle window;
   *  it is derived from the current focus entry, never latched onto a pointer
   *  entry that happened to start while the row was focused. */
  const intentExplicit = useCallback(
    (hostId: string) => Boolean(
      intent?.hostId === hostId && intent.row.isConnected
      && focused?.hostId === hostId && focused.row === intent.row && focused.row.isConnected,
    ),
    [focused, intent],
  );
  const rowIntentHandlers = useCallback((hostId: string): DOMAttributes<HTMLElement> => ({
    onPointerEnter: (event) => {
      if (event.currentTarget.contains(event.target as Node)) markIntent("pointer", hostId, event.currentTarget);
    },
    onPointerLeave: (event) => {
      if (event.currentTarget.contains(event.target as Node)) clearIntent("pointer", event.currentTarget);
    },
    onFocusCapture: (event) => {
      if (!event.currentTarget.contains(event.target)) return;
      if (event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget)) return;
      markIntent("focus", hostId, event.currentTarget);
    },
    onBlurCapture: (event) => {
      if (!event.currentTarget.contains(event.target)) return;
      if (event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget)) return;
      clearIntent("focus", event.currentTarget);
    },
  }), [clearIntent, markIntent]);
  return { intentFor, intentStartedAt, intentExplicit, rowIntentHandlers };
}

/**
 * How long a fresh intent must be held before the row's launch data is read.
 *
 * `pointerenter` fires for every row the pointer crosses — including rows that
 * scroll under a stationary pointer — so reading launch options and playbook
 * assignments on the first frame turns a sweep or a scroll into one request
 * pair per crossed row. The controls still appear at once; only the reads wait
 * for the pointer to rest. Opening the menu or focusing the controls skips the
 * wait, and an intent older than this window is already settled.
 */
export const QUICK_ACCESS_DATA_SETTLE_MS = 200;
