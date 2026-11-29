import { useEffect, useRef, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { notify } from "@/shared/lib/notifications";
import {
  normalizeLanguageSetting,
  readRetiredLocalValue,
  retireLocalKey,
  useSetting,
  type LanguageSettingValue,
} from "@/shared/settings";
import i18n, { cancelPendingLanguageChange, changeAppLanguage } from "./index";

const KEY = "app.language";
const QUERY_KEY = ["settings", "effective", KEY] as const;
const RETIRED_KEY = "i18nextLng";

export function useLanguagePreference(userId: string | undefined): void {
  const client = useQueryClient();
  const [readyUser, setReadyUser] = useState<string>();
  const migrationUser = useRef<string | undefined>(undefined);
  const migrationPending = useRef(false);
  const identity = useRef(0);
  const preference = useSetting<LanguageSettingValue>(KEY, { lng: "en" }, {
    enabled: Boolean(userId && readyUser === userId),
    normalize: normalizeLanguageSetting,
  });
  const { value, source, isLoading, isFetching, setValue } = preference;

  useEffect(() => {
    let current = true;
    cancelPendingLanguageChange();
    migrationUser.current = undefined;
    migrationPending.current = false;
    identity.current += 1;
    if (userId) {
      void client.cancelQueries({ queryKey: QUERY_KEY, exact: true }).then(() => {
        if (!current) return;
        client.removeQueries({ queryKey: QUERY_KEY, exact: true });
        setReadyUser(userId);
      });
    }
    return () => {
      current = false;
      identity.current += 1;
      cancelPendingLanguageChange();
    };
  }, [client, userId]);

  useEffect(() => {
    if (!userId || readyUser !== userId || isLoading || source === "default") return;
    let active = true;
    void changeAppLanguage(value.lng).catch(() => {
      if (active) notify("error", i18n.t("unknownError"));
    });
    return () => { active = false; cancelPendingLanguageChange(); };
  }, [userId, readyUser, isLoading, source, value.lng]);

  useEffect(() => {
    if (!userId || readyUser !== userId || isLoading || isFetching || source === "default") return;
    if (source !== "unset") {
      if (!migrationPending.current) retireLocalKey(RETIRED_KEY);
      return;
    }
    if (migrationUser.current === userId) return;
    const retired = readRetiredLocalValue(RETIRED_KEY, normalizeLanguageSetting);
    if (!retired) return;
    migrationUser.current = userId;
    migrationPending.current = true;
    const generation = identity.current;
    void setValue(retired).then((saved) => {
      if (identity.current !== generation) return;
      migrationPending.current = false;
      if (saved) retireLocalKey(RETIRED_KEY);
    }).catch(() => {
      // Keep the retired preference for a later migration attempt.
      if (identity.current === generation) migrationPending.current = false;
    });
  }, [userId, readyUser, isLoading, isFetching, source, setValue]);
}
