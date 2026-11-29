import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";
/* eslint-disable react-refresh/only-export-components -- the credential field and its fail-closed submit gate are one owner; this only limits dev Fast Refresh, not production. */
import { useTranslation } from "react-i18next";
import { useQuery } from "@tanstack/react-query";
import { ApiError } from "@/shared/api/client";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import FormField, { FormFieldControl } from "@/shared/ui-shared/FormField";
import SearchableSelect from "@/shared/ui-shared/SearchableSelect";
import {
  AUTOMATION_SECRETS_QUERY_KEY,
  listAutomationSecrets,
} from "@/features/automation-secrets/api";

/** Fail-closed outcome of the pre-submit credential binding check. */
export type CredentialBindingVerdict =
  | "unchanged"
  | "allowed"
  | "denied"
  | "missing"
  | "unavailable";

type CredentialBindingFailureKey =
  | "observability.source.secretCatalogDenied"
  | "playbooks.page.secrets.unknownSecret"
  | "observability.entityLoadFailed";

/** Localized message key for a rejected staged credential change. */
export function credentialBindingFailureKey(
  verdict: CredentialBindingVerdict,
): CredentialBindingFailureKey | null {
  switch (verdict) {
    case "denied":
      return "observability.source.secretCatalogDenied";
    case "missing":
      return "playbooks.page.secrets.unknownSecret";
    case "unavailable":
      return "observability.entityLoadFailed";
    default:
      return null;
  }
}

function isForbidden(error: unknown): boolean {
  return error instanceof ApiError && error.status === 403;
}

/**
 * The named-secret catalog behind every monitoring source credential. The query
 * is deliberately not stale-cached: mounting a field or detail revalidates the
 * metadata, and only a read confirmed after this mount may render names. The
 * list endpoint returns metadata only (key, description, value presence); the
 * secret value is never fetched here.
 */
function useNamedSecrets(enabled = true) {
  const { can } = usePermissions();
  const canRead = can("READ", "SECRET_VARIABLE");
  const catalog = useQuery({
    queryKey: AUTOMATION_SECRETS_QUERY_KEY,
    queryFn: listAutomationSecrets,
    enabled: enabled && canRead,
    retry: false,
    staleTime: 0,
    refetchOnMount: "always",
  });
  const denied = !canRead || isForbidden(catalog.error);
  const fetchFailed = catalog.isError || catalog.isRefetchError;
  // A warm cache from an earlier mount must not stand in for this mount's read.
  const confirmed =
    canRead && catalog.isSuccess && catalog.isFetchedAfterMount && !fetchFailed;
  return { catalog, canRead, denied, fetchFailed, confirmed };
}

/**
 * Fail-closed gate for a staged credential change. Callers invoke it directly
 * before submitting a mutate that would write a different `credential_ref`.
 *
 * - An unchanged reference is allowed without read access: edits to other
 *   fields never depend on resolving the secret name.
 * - A changed reference starts its own canonical `listAutomationSecrets()`
 *   request. It must not join the field's in-flight catalog read through the
 *   React Query cache: a request started before a revocation would otherwise
 *   authorize the write. A warm cache cannot authorize anything either.
 * - The read only authorizes a write while the editor is mounted in the same
 *   authorization scope.
 * - Loss of client READ, a 403, a failed read, or a replacement that is no
 *   longer in the catalog rejects the save. The caller keeps the draft and
 *   surfaces the failure instead of silently writing the baseline.
 */
export function useCredentialBindingGate() {
  const { can, scopeKey } = usePermissions();
  const canRead = can("READ", "SECRET_VARIABLE");
  const authorization = useRef<{ scopeKey: string; canRead: boolean } | null>(null);
  useLayoutEffect(() => {
    // A new object invalidates pending reads even if the same scope returns.
    authorization.current = { scopeKey, canRead };
    return () => { authorization.current = null; };
  }, [scopeKey, canRead]);

  return useCallback(
    async (baselineRef: string, nextRef: string): Promise<CredentialBindingVerdict> => {
      const baseline = baselineRef.trim();
      const next = nextRef.trim();
      const started = authorization.current;
      if (!started) return "denied";
      if (next === baseline) return "unchanged";
      if (!started.canRead) return "denied";
      try {
        const secrets = await listAutomationSecrets();
        if (authorization.current !== started) return "denied";
        if (next && !secrets.some((secret) => secret.id === next)) return "missing";
        return "allowed";
      } catch (error) {
        if (authorization.current !== started) return "denied";
        return isForbidden(error) ? "denied" : "unavailable";
      }
    },
    [],
  );
}

/**
 * Read-only credential cell for the source detail pages. Resolves the stored
 * `credential_ref` UUID to the secret's key; an unresolvable reference renders
 * as "Unknown secret" instead of leaking the raw identifier. Entering the
 * detail revalidates the catalog and never falls back to a warm cached name.
 */
export const NamedSecretValue = ({
  credentialRef,
}: Readonly<{ credentialRef?: string | null }>) => {
  const { t } = useTranslation();
  const { catalog, denied, fetchFailed } = useNamedSecrets(Boolean(credentialRef));

  if (!credentialRef) return null;
  if (denied) {
    return <span className="text-muted-foreground">{t("observability.source.secretCatalogDenied")}</span>;
  }
  if (catalog.isPending || (!catalog.isFetchedAfterMount && !fetchFailed)) {
    return <span className="text-muted-foreground">{t("loading")}</span>;
  }
  if (fetchFailed) {
    return <span className="text-muted-foreground">{t("observability.entityLoadFailed")}</span>;
  }
  const secret = catalog.data?.find((candidate) => candidate.id === credentialRef);
  if (!secret) {
    return <span className="text-muted-foreground">{t("playbooks.page.secrets.unknownSecret")}</span>;
  }
  return <span className="break-all font-mono">{secret.key}</span>;
};

interface NamedSecretFieldProps {
  id: string;
  value: string;
  onChange: (next: string) => void;
  disabled?: boolean;
}

/**
 * The single credential authoring surface for monitoring sources (query, alert
 * and the quick-start wizard). The user picks an authorized named secret from
 * the catalog; the API receives the selected UUID as `credential_ref`, and no
 * secret value or raw reference is displayed or typed.
 *
 * Every mount and every chooser open revalidates the metadata. The cached list
 * is hidden until that read is confirmed, and client capability loss or a 403
 * locks the picker. Failure states preserve the stored binding: the existing
 * reference stays in the draft, removal is hidden, and the pre-submit gate in
 * `useCredentialBindingGate` rejects a staged change that can no longer be
 * authorized.
 */
const NamedSecretField = ({
  id,
  value,
  onChange,
  disabled,
}: NamedSecretFieldProps) => {
  const { t } = useTranslation();
  const { catalog, canRead, denied, fetchFailed, confirmed } = useNamedSecrets();
  const [revalidating, setRevalidating] = useState(false);
  const { refetch } = catalog;

  const loading =
    canRead && (catalog.isPending || !catalog.isFetchedAfterMount || revalidating);
  const unavailable = !canRead || denied || fetchFailed;
  const secrets = useMemo(
    () => (confirmed && !revalidating ? catalog.data ?? [] : []),
    [confirmed, revalidating, catalog.data],
  );

  const items = useMemo(
    () =>
      secrets.map((secret) => ({
        id: secret.id,
        label: secret.description
          ? `${secret.key} — ${secret.description}`
          : secret.key,
        searchText: [secret.key, secret.description].filter(Boolean).join(" "),
      })),
    [secrets],
  );

  const selected = value
    ? secrets.find((secret) => secret.id === value)
    : undefined;
  const locked = Boolean(disabled) || loading || unavailable;

  // Never fall through to SearchableSelect's UUID fallback: a reference whose
  // name cannot be resolved is described as unknown (or loading).
  const selectedLabel = selected
    ? undefined
    : value
      ? loading
        ? t("loading")
        : t("playbooks.page.secrets.unknownSecret")
      : undefined;

  const revalidateOnOpen = useCallback((open: boolean) => {
    if (!open || !canRead) return;
    setRevalidating(true);
    void refetch().finally(() => setRevalidating(false));
  }, [canRead, refetch]);

  const emptyText = !canRead || denied
    ? t("observability.source.secretCatalogDenied")
    : fetchFailed
      ? t("observability.entityLoadFailed")
      : t("playbooks.page.secrets.noSecrets");

  return (
    <FormField
      label={t("observability.source.credentialRef")}
      htmlFor={id}
      help={t("observability.source.credentialRefHint")}
    >
      <div className="flex items-start gap-2">
        <div className="min-w-0 flex-1">
          <FormFieldControl>
            <SearchableSelect
              id={id}
              value={value}
              disabled={locked}
              isLoading={loading}
              onValueChange={onChange}
              onOpenChange={revalidateOnOpen}
              items={items}
              placeholder={t("playbooks.page.secrets.selectSecret")}
              selectedLabel={selectedLabel ?? null}
              searchPlaceholder={t("search")}
              emptyText={emptyText}
              loadingText={t("loading")}
            />
          </FormFieldControl>
        </div>
        {value && !unavailable ? (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            className="h-9 shrink-0 text-muted-foreground"
            disabled={locked}
            onClick={() => onChange("")}
          >
            {t("playbooks.page.secrets.removeSecret")}
          </Button>
        ) : null}
      </div>
      {unavailable ? (
        <Badge variant="status-failed" className="self-start rounded-md">
          {t(!canRead || denied ? "observability.source.secretCatalogDenied" : "observability.entityLoadFailed")}
        </Badge>
      ) : null}
      {selected?.has_value === false ? (
        <Badge variant="status-staging" className="self-start rounded-md">
          {t("playbooks.page.secrets.noValue")}
        </Badge>
      ) : null}
    </FormField>
  );
};

export default NamedSecretField;
