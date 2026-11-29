import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";

export type DataSourceEntry = components["schemas"]["DataSourceEntry"];
export type DataSourceRevisionEntry =
  components["schemas"]["DataSourceRevisionEntry"];

export async function listDataSources(): Promise<DataSourceEntry[]> {
  const res = unwrap(await apiClient.GET("/api/v1/inventory/data-sources"));
  return res.items;
}

export async function listDataSourceRevisions(
  id: string,
): Promise<DataSourceRevisionEntry[]> {
  const res = unwrap(
    await apiClient.GET("/api/v1/inventory/data-sources/{id}/revisions", {
      params: { path: { id } },
    }),
  );
  return res.items;
}

export async function cancelDataSourceRevision(
  id: string,
  revId: string,
): Promise<DataSourceRevisionEntry> {
  return unwrap(
    await apiClient.POST(
      "/api/v1/inventory/data-sources/{id}/revisions/{rev_id}/cancel",
      {
        params: { path: { id, rev_id: revId } },
      },
    ),
  );
}
