import { useMemo } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { listAllResources } from "@/features/inventory/api";
import { useScopeEntities, type ScopeEntities } from "@/features/observability/useScopeEntities";

export const PROVISIONING_SCOPE_TYPES = [
  "global",
  "tenant",
  "site",
  "role",
  "device",
  "virtual_machine",
] as const;

export type ProvisioningScopeType = (typeof PROVISIONING_SCOPE_TYPES)[number];

export const PROVISIONING_OBJECT_KINDS = ["device", "virtual_machine"] as const;

export type ProvisioningObjectKind = (typeof PROVISIONING_OBJECT_KINDS)[number];

export interface ProvisioningOption {
  id: string;
  name: string;
}

export interface ProvisioningEntities {
  /** Shared inventory dictionaries for tenant/site/role scope targets. */
  scopeEntities: ScopeEntities;
  /** Scope targets owned by the object itself rather than the scope dictionary. */
  scopeTargets: Partial<Record<ProvisioningScopeType, ProvisioningOption[]>>;
  objectOptions: Record<ProvisioningObjectKind, ProvisioningOption[]>;
  resolveScopeName: (scope: string, id: string | null | undefined) => string;
  resolveObjectName: (kind: string, id: string | null | undefined) => string;
  isPending: boolean;
}

/**
 * Scope and object dictionaries for provisioning policies. Tenant/site/role
 * reuse the shared monitoring scope cache; devices and virtual machines are the
 * canonical inventory entities a policy may target, so they load through the
 * same inventory list API and query-key convention instead of a raw UUID entry.
 */
export function useProvisioningEntities(): ProvisioningEntities {
  const { t } = useTranslation();
  const scopeEntities = useScopeEntities(
    t("observability.scope.global", { defaultValue: "Global" }),
  );
  const devices = useQuery({
    queryKey: ["observability", "scope-entity", "Devices"],
    queryFn: () => listAllResources("Devices"),
    staleTime: 60_000,
  });
  const virtualMachines = useQuery({
    queryKey: ["observability", "scope-entity", "Virtual Machines"],
    queryFn: () => listAllResources("Virtual Machines"),
    staleTime: 60_000,
  });

  const objectOptions = useMemo<ProvisioningEntities["objectOptions"]>(() => ({
    device: (devices.data ?? []).map((row) => ({ id: row.id, name: row.name })),
    virtual_machine: (virtualMachines.data ?? []).map((row) => ({ id: row.id, name: row.name })),
  }), [devices.data, virtualMachines.data]);

  const scopeTargets = useMemo<ProvisioningEntities["scopeTargets"]>(() => ({
    device: objectOptions.device,
    virtual_machine: objectOptions.virtual_machine,
  }), [objectOptions]);

  const resolveScopeName = useMemo(
    () => (scope: string, id: string | null | undefined): string => {
      if (scope === "device" || scope === "virtual_machine") {
        return resolveFrom(objectOptions[scope], id, t("observability.workflow.nameUnavailable", { defaultValue: "Name unavailable" }));
      }
      return scopeEntities.resolveName(scope, id);
    },
    [objectOptions, scopeEntities, t],
  );

  const resolveObjectName = useMemo(
    () => (kind: string, id: string | null | undefined): string => {
      const options = kind === "device" || kind === "virtual_machine" ? objectOptions[kind] : [];
      return resolveFrom(options, id, t("observability.workflow.nameUnavailable", { defaultValue: "Name unavailable" }));
    },
    [objectOptions, t],
  );

  return {
    scopeEntities,
    scopeTargets,
    objectOptions,
    resolveScopeName,
    resolveObjectName,
    isPending: scopeEntities.isPending || devices.isPending || virtualMachines.isPending,
  };
}

function resolveFrom(
  options: ProvisioningOption[],
  id: string | null | undefined,
  unavailable: string,
): string {
  if (!id) return "";
  return options.find((option) => option.id === id)?.name ?? `${unavailable} · ${id}`;
}
