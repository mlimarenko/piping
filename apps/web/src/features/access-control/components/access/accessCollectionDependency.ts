import type { AccessCollectionState } from "./AccessDataContext";

/**
 * How far a dependent access collection can be trusted for metadata derived
 * from it (a role list, a policy-use count, a subject catalog).
 *
 * `ready` means the collection is permitted, loaded and holds a trustworthy
 * value — including a genuinely empty one. `pending` is a first load in
 * progress. `unavailable` covers every state that cannot prove the absence of
 * rows: no entry decision, a server 403, or any other failed read.
 */
export type DependentReadState = "ready" | "pending" | "unavailable";

export function dependentReadState(state: AccessCollectionState): DependentReadState {
  if (state.isPending) return "pending";
  if (!state.permitted || state.isDenied || state.isError) return "unavailable";
  return "ready";
}

/** One unavailable prerequisite makes the whole derivation unavailable. */
export function combineDependentReadStates(
  ...states: DependentReadState[]
): DependentReadState {
  if (states.includes("unavailable")) return "unavailable";
  if (states.includes("pending")) return "pending";
  return "ready";
}
