import { useEffect } from "react";
import { useQueryClient, type QueryClient } from "@tanstack/react-query";
import { INVENTORY_ORDERING_SETTING } from "./inventoryOrdering";

type SettingNotice =
  | { version: 1; scope: "user"; userId: string; key: string }
  | { version: 1; scope: "instance"; key: string };

const channels = new WeakMap<QueryClient, { channel: BroadcastChannel; users: number }>();
const validKey = (key: unknown): key is string =>
  typeof key === "string" && key.length <= 256 && /^[a-zA-Z0-9_.-]+$/.test(key);

function invalidateDependencies(client: QueryClient, key: string) {
  if (key !== INVENTORY_ORDERING_SETTING) return;
  void client.invalidateQueries({ queryKey: ["inventory", "list-fields"] });
}

function isNotice(value: unknown): value is SettingNotice {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return false;
  const notice = value as Record<string, unknown>;
  if (notice.version !== 1 || !validKey(notice.key)) return false;
  if (notice.scope === "instance") return true;
  return notice.scope === "user" && typeof notice.userId === "string" && notice.userId.length > 0 && notice.userId.length <= 256;
}

function receive(client: QueryClient, value: unknown) {
  if (!isNotice(value)) return;
  if (value.scope === "user" && client.getQueryData<{ id?: string }>(["auth", "me"])?.id !== value.userId) return;
  invalidateDependencies(client, value.key);
  void client.invalidateQueries({
    predicate: ({ queryKey }) => {
      if (queryKey[0] !== "settings" || queryKey[1] !== "effective") return false;
      const selected = queryKey[2];
      return selected === value.key || selected === "all" || (Array.isArray(selected) && selected.includes(value.key));
    },
  });
  if (value.scope === "instance") {
    void client.invalidateQueries({ queryKey: ["settings", "admin-defaults"] });
    if (value.key.startsWith("assistant.instance.")) void client.invalidateQueries({ queryKey: ["assistant", "bootstrap"] });
  }
}

/** One origin-scoped channel per mounted QueryClient; messages contain no values. */
export function useSettingsSync() {
  const client = useQueryClient();
  useEffect(() => {
    if (typeof BroadcastChannel === "undefined") return;
    const existing = channels.get(client);
    if (existing) {
      existing.users += 1;
      return () => { if (--existing.users === 0) { existing.channel.close(); channels.delete(client); } };
    }
    const channel = new BroadcastChannel("piping.settings.changed.v1");
    const entry = { channel, users: 1 };
    channels.set(client, entry);
    channel.onmessage = (event: MessageEvent<unknown>) => receive(client, event.data);
    return () => { if (--entry.users === 0) { channel.close(); channels.delete(client); } };
  }, [client]);
}

export function publishSettingChange(client: QueryClient, key: string, scope: "user" | "instance", userId?: string) {
  if (!validKey(key)) return;
  invalidateDependencies(client, key);
  if (scope === "user" && (typeof userId !== "string" || !userId || userId.length > 256)) return;
  const notice: SettingNotice = scope === "user"
    ? { version: 1, scope, key, userId: userId! }
    : { version: 1, scope, key };
  channels.get(client)?.channel.postMessage(notice);
}
