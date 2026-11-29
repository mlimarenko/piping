import { useCallback, useMemo, useSyncExternalStore } from "react";
import { useQuery } from "@tanstack/react-query";
import { me } from "@/features/auth/api";
import { clearConnectionWindowDevice, readConnectionWindowDevice, writeConnectionWindowDevice } from "./local-cache";
import { DEFAULT_CONNECTION_WINDOW_DEVICE, normalizeConnectionWindowDevice, type ConnectionWindowDeviceSetting } from "./registry";

export function useConnectionWindowDevice() {
  const { data: user } = useQuery({ queryKey: ["auth", "me"], queryFn: me, retry: false });
  const userId = user?.id;
  const subscribe = useCallback((listener: () => void) => {
    window.addEventListener("storage", listener);
    window.addEventListener("piping:connection-window-setting", listener);
    return () => { window.removeEventListener("storage", listener); window.removeEventListener("piping:connection-window-setting", listener); };
  }, []);
  const snapshot = useCallback(() => JSON.stringify(userId
    ? readConnectionWindowDevice(userId, DEFAULT_CONNECTION_WINDOW_DEVICE, normalizeConnectionWindowDevice)
    : DEFAULT_CONNECTION_WINDOW_DEVICE), [userId]);
  const serialized = useSyncExternalStore(subscribe, snapshot, () => JSON.stringify(DEFAULT_CONNECTION_WINDOW_DEVICE));
  const value = useMemo(() => normalizeConnectionWindowDevice(JSON.parse(serialized) as unknown), [serialized]);
  const save = useCallback((next: ConnectionWindowDeviceSetting) => {
    if (userId) writeConnectionWindowDevice(userId, next, normalizeConnectionWindowDevice);
  }, [userId]);
  const reset = useCallback(() => { if (userId) clearConnectionWindowDevice(userId); }, [userId]);
  return { value, save, reset, userId };
}
