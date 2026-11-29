import { createContext, useContext } from "react";
import { hashKey } from "@tanstack/react-query";

/** Settings are JSON values: object key order is irrelevant, array order is not. */
export function settingValuesEqual(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (a === undefined || b === undefined) return false;
  return hashKey([a]) === hashKey([b]);
}

export interface SettingDraftAdapter {
  snapshot: () => unknown;
  fresh: () => Promise<unknown>;
  save: (value: unknown) => Promise<boolean>;
  reset: () => Promise<boolean>;
}
export interface SettingDraftEntry { value: unknown; baseline: unknown; reset: boolean }
export interface DraftContextValue {
  entries: Record<string, SettingDraftEntry>;
  pending: boolean;
  register: (key: string, adapter: SettingDraftAdapter) => void;
  stage: (key: string, value: unknown, reset: boolean, currentValue: unknown) => void;
}
export const DraftContext = createContext<DraftContextValue | null>(null);

export function useSectionDraft(key: string, adapter: SettingDraftAdapter, value: unknown) {
  const context = useContext(DraftContext);
  if (!context) throw new Error("Settings draft scope missing");
  context.register(key, adapter);
  const entry = context.entries[key];
  return {
    value: entry ? entry.value : value,
    pending: context.pending,
    change: (next: unknown) => context.stage(key, next, false, value),
    reset: (next: unknown) => context.stage(key, next, true, value),
  };
}
