import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";

export type Policy = components["schemas"]["ProvisioningPolicyItem"];
export type PolicyInput = components["schemas"]["ProvisioningPolicyRequest"];
export type PolicySpec = components["schemas"]["PolicySpec"];
export type Catalog = components["schemas"]["CatalogResponse"];
export type CatalogEntry = components["schemas"]["CatalogEntryItem"];
export type Preview = components["schemas"]["ProvisioningPreviewResponse"];
export type Binding = components["schemas"]["ProvisioningBindingItem"];
export type Summary = components["schemas"]["ProvisioningSummaryResponse"];
export type WriterCredential = components["schemas"]["WriterCredentialResponse"];
export type BindingAction = "reconcile" | "pause" | "resume" | "retire";

const root = "/api/v1/monitoring/zabbix/provisioning";
const sourcePath = (id: string) => ({ path: { id } });

/** Zabbix 7+ is required for host provisioning; activation stays blocked below it. */
export function supportsProvisioning(version: string): boolean {
  const match = /^(\d+)\.(\d+)(?:\.|$)/.exec(version);
  return match !== null && Number(match[1]) >= 7;
}

/** Read the cached remote catalog. A missing catalog is a 404 the caller retries after refresh. */
export async function getCatalog(sourceId: string): Promise<Catalog> {
  return unwrap(
    await apiClient.GET(`${root}/sources/{id}/catalog`, {
      params: sourcePath(sourceId),
    }),
  );
}

export async function refreshCatalog(sourceId: string): Promise<Catalog> {
  return unwrap(
    await apiClient.POST(`${root}/sources/{id}/catalog/refresh`, {
      params: sourcePath(sourceId),
    }),
  );
}

export async function getWriterCredential(sourceId: string): Promise<WriterCredential> {
  const result = unwrap(
    await apiClient.GET(`${root}/sources/{id}/writer-credential`, {
      params: sourcePath(sourceId),
    }),
  );
  if (result.query_source_id !== sourceId) throw new Error("Writer credential source mismatch");
  return result;
}

export async function setWriterCredential(
  sourceId: string,
  secretId: string | null,
): Promise<WriterCredential> {
  const result = unwrap(
    await apiClient.PUT(`${root}/sources/{id}/writer-credential`, {
      params: sourcePath(sourceId),
      body: { secret_id: secretId },
    }),
  );
  if (result.query_source_id !== sourceId) throw new Error("Writer credential source mismatch");
  return result;
}

export async function listPolicies(sourceId: string): Promise<Policy[]> {
  const response = unwrap(
    await apiClient.GET(`${root}/policies`, { params: { query: { source_id: sourceId } } }),
  );
  return response.items;
}

export async function savePolicy(input: PolicyInput, id?: string): Promise<Policy> {
  if (id) {
    return unwrap(
      await apiClient.PUT(`${root}/policies/{id}`, {
        params: { path: { id } },
        body: input,
      }),
    );
  }
  return unwrap(await apiClient.POST(`${root}/policies`, { body: input }));
}

export async function deletePolicy(id: string): Promise<void> {
  await apiClient.DELETE(`${root}/policies/{id}`, { params: { path: { id } } });
}

export async function getPreview(
  sourceId: string,
  objectKind: string,
  objectId: string,
): Promise<Preview> {
  return unwrap(
    await apiClient.GET(`${root}/sources/{id}/preview`, {
      params: {
        path: { id: sourceId },
        query: { object_kind: objectKind, object_id: objectId },
      },
    }),
  );
}

export async function activatePolicy(id: string, revision: number): Promise<Policy> {
  return unwrap(
    await apiClient.POST(`${root}/policies/{id}/activate`, {
      params: { path: { id } },
      body: { preview_revision: revision, confirm: true },
    }),
  );
}

export async function adoptHost(
  sourceId: string,
  objectKind: string,
  objectId: string,
  hostid: string,
): Promise<Binding> {
  return unwrap(
    await apiClient.POST(`${root}/bindings/adopt`, {
      body: {
        query_source_id: sourceId,
        object_kind: objectKind,
        object_id: objectId,
        hostid,
        confirm: true,
      },
    }),
  );
}

export async function getSummary(): Promise<Summary> {
  return unwrap(await apiClient.GET(`${root}/summary`));
}

export async function listBindings(sourceId: string, includeRetired: boolean): Promise<Binding[]> {
  const response = unwrap(
    await apiClient.GET(`${root}/bindings`, {
      params: { query: { source_id: sourceId, include_retired: includeRetired } },
    }),
  );
  return response.items;
}

export async function listJournal(bindingId: string) {
  const response = unwrap(
    await apiClient.GET(`${root}/journal`, {
      params: { query: { binding_id: bindingId, limit: 100 } },
    }),
  );
  return response.items;
}

export async function bindingAction(id: string, action: BindingAction): Promise<void> {
  await apiClient.POST(`${root}/bindings/{id}/{action}`, {
    params: { path: { id, action } },
  });
}
